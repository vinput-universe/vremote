//! Thread-safe runtime state shared between BLE, evdev, PipeWire, and D-Bus.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::broadcast;
use vremote_core::profile::{
    Action, Binding, GestureKind, InstanceId, InstanceOverride, MicTriggerMode,
};
use vremote_dbus::{ButtonEventPayload, DaemonStatus, RemoteInstanceInfo};

const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Internal daemon events broadcast to the D-Bus signal emitter.
#[derive(Debug, Clone)]
pub enum DaemonEvent {
    StatusChanged(String),
    InstanceChanged(RemoteInstanceInfo),
    ButtonEvent(ButtonEventPayload),
    AudioLevel {
        instance_id: String,
        active: bool,
        rms_db: f64,
    },
    VinputSyncChanged(bool),
}

/// Shared runtime state of `vremote-daemon`.
#[derive(Debug)]
pub struct DaemonState {
    version: String,
    pipewire_node: String,
    instances: RwLock<BTreeMap<String, RemoteInstanceInfo>>,
    binding_overrides: RwLock<BTreeMap<String, Vec<Binding>>>,
    learn_instance: RwLock<Option<String>>,
    last_status: RwLock<String>,
    vinput_sync: AtomicBool,
    audio_level_listeners: RwLock<HashSet<String>>,
    events_tx: broadcast::Sender<DaemonEvent>,
}

impl DaemonState {
    /// Create a fresh runtime state store.
    pub fn new(version: &str, pipewire_node: &str) -> Self {
        let (events_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            version: version.to_owned(),
            pipewire_node: pipewire_node.to_owned(),
            instances: RwLock::new(BTreeMap::new()),
            binding_overrides: RwLock::new(BTreeMap::new()),
            learn_instance: RwLock::new(None),
            last_status: RwLock::new("idle".into()),
            vinput_sync: AtomicBool::new(false),
            audio_level_listeners: RwLock::new(HashSet::new()),
            events_tx,
        }
    }

    /// Subscribe to real-time daemon events.
    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }

    /// Build a snapshot of overall daemon status.
    pub fn status_snapshot(&self) -> DaemonStatus {
        let instances = self.instances.read().ok();
        let (active_audio_instance, connected_count) = instances.as_ref().map_or_else(
            || (String::new(), 0),
            |map| {
                let active = map
                    .values()
                    .find(|i| i.active_audio)
                    .map(|i| i.instance_id.clone())
                    .unwrap_or_default();
                let count =
                    u32::try_from(map.values().filter(|i| i.connected).count()).unwrap_or(u32::MAX);
                (active, count)
            },
        );

        let learn_instance = self
            .learn_instance
            .read()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_default();

        let status = compute_status(&active_audio_instance, &learn_instance);

        DaemonStatus {
            status,
            version: self.version.clone(),
            pipewire_node: self.pipewire_node.clone(),
            active_audio_instance,
            connected_count,
            learn_instance,
            vinput_sync: self.vinput_sync(),
        }
    }

    /// Return whether optional `org.vinput.Daemon` linkage is enabled.
    pub fn vinput_sync(&self) -> bool {
        self.vinput_sync.load(Ordering::Relaxed)
    }

    /// Toggle optional `org.vinput.Daemon` linkage and broadcast the change.
    pub fn set_vinput_sync(&self, enabled: bool) {
        let prev = self.vinput_sync.swap(enabled, Ordering::Relaxed);
        if prev != enabled {
            let _ = self.events_tx.send(DaemonEvent::VinputSyncChanged(enabled));
        }
    }

    /// Snapshot all known remote instances sorted by `instance_id`.
    pub fn list_instances(&self) -> Vec<RemoteInstanceInfo> {
        self.instances
            .read()
            .ok()
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Upsert or update a remote instance and emit `InstanceChanged` + `StatusChanged`.
    pub fn upsert_instance(&self, mut info: RemoteInstanceInfo) {
        if let Ok(mut map) = self.instances.write() {
            if let Some(prev) = map.get(&info.instance_id) {
                info.evdev_grabbed = info.evdev_grabbed || prev.evdev_grabbed;
            }
            map.insert(info.instance_id.clone(), info.clone());
        }
        self.ensure_override_loaded(&info.instance_id);
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(info));
        self.maybe_emit_status_change();
    }

    /// Update an existing instance in place (if present) and broadcast changes.
    pub fn update_instance<F>(&self, instance_id: &InstanceId, f: F) -> bool
    where
        F: FnOnce(&mut RemoteInstanceInfo),
    {
        let updated = {
            let Ok(mut map) = self.instances.write() else {
                return false;
            };
            let Some(info) = map.get_mut(instance_id.as_str()) else {
                return false;
            };
            f(info);
            info.clone()
        };
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
        self.maybe_emit_status_change();
        true
    }

    /// Update the `evdev_grabbed` flag for an instance (creating a minimal entry if needed).
    pub fn set_evdev_grabbed(&self, instance_id: &InstanceId, profile_id: &str, grabbed: bool) {
        let updated = {
            let Ok(mut map) = self.instances.write() else {
                return;
            };
            let entry = map
                .entry(instance_id.as_str().to_owned())
                .or_insert_with(|| RemoteInstanceInfo {
                    instance_id: instance_id.as_str().to_owned(),
                    profile_id: profile_id.to_owned(),
                    profile_overridden: false,
                    bus: "bluetooth".into(),
                    vid: String::new(),
                    pid: String::new(),
                    version: String::new(),
                    model_number: String::new(),
                    connected: true,
                    evdev_grabbed: grabbed,
                    active_audio: false,
                    battery: -1,
                    gain_db: 0.0,
                    mic_trigger: mic_trigger_str(MicTriggerMode::PushToTalk).into(),
                });
            entry.evdev_grabbed = grabbed;
            entry.clone()
        };
        self.ensure_override_loaded(instance_id.as_str());
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
    }

    /// Return local binding overrides for `instance_id` (loading from disk on first access).
    pub fn get_binding_overrides(&self, instance_id: &str) -> Vec<Binding> {
        self.ensure_override_loaded(instance_id);
        self.binding_overrides
            .read()
            .ok()
            .and_then(|map| map.get(instance_id).cloned())
            .unwrap_or_default()
    }

    /// Resolve effective action for `(target, gesture)`, prioritizing local overrides.
    pub fn resolve_action(
        &self,
        instance_id: &InstanceId,
        target: &str,
        gesture: GestureKind,
        profile_bindings: &[Binding],
    ) -> Option<Action> {
        if let Ok(map) = self.binding_overrides.read()
            && let Some(overrides) = map.get(instance_id.as_str())
            && let Some(found) = overrides
                .iter()
                .find(|b| b.on == target && b.gesture == gesture)
        {
            return Some(found.action.clone());
        }
        profile_bindings
            .iter()
            .find(|b| b.on == target && b.gesture == gesture)
            .map(|b| b.action.clone())
    }

    /// Upsert a single binding override and persist to `~/.config/vremote/instances/<id>.toml`.
    pub fn set_binding_override(&self, instance_id: &str, binding: Binding) -> Result<(), String> {
        self.ensure_override_loaded(instance_id);
        let updated_list = {
            let mut map = self
                .binding_overrides
                .write()
                .map_err(|_| "override lock poisoned".to_owned())?;
            let list = map.entry(instance_id.to_owned()).or_default();
            if let Some(slot) = list
                .iter_mut()
                .find(|b| b.on == binding.on && b.gesture == binding.gesture)
            {
                slot.action = binding.action;
            } else {
                list.push(binding);
            }
            list.clone()
        };
        save_instance_bindings(instance_id, Some(updated_list))
    }

    /// Clear all binding overrides for `instance_id` and persist.
    pub fn reset_binding_overrides(&self, instance_id: &str) -> Result<(), String> {
        if let Ok(mut map) = self.binding_overrides.write() {
            map.insert(instance_id.to_owned(), Vec::new());
        }
        save_instance_bindings(instance_id, None)
    }

    fn ensure_override_loaded(&self, instance_id: &str) {
        if instance_id.is_empty() {
            return;
        }
        if self
            .binding_overrides
            .read()
            .is_ok_and(|map| map.contains_key(instance_id))
        {
            return;
        }
        let loaded = load_instance_override(instance_id)
            .and_then(|ov| ov.bindings)
            .unwrap_or_default();
        if let Ok(mut map) = self.binding_overrides.write() {
            map.entry(instance_id.to_owned()).or_insert(loaded);
        }
    }

    /// Read current effective gain (in dB) for an instance.
    pub fn effective_gain_db(&self, instance_id: &InstanceId, fallback: f32) -> f32 {
        #[allow(clippy::cast_possible_truncation)]
        self.instances
            .read()
            .ok()
            .and_then(|map| map.get(instance_id.as_str()).map(|i| i.gain_db as f32))
            .unwrap_or(fallback)
    }

    /// Enable or disable learn mode for a specific instance (or globally if empty).
    pub fn set_learn_mode(&self, instance_id: &str, enabled: bool) {
        if let Ok(mut guard) = self.learn_instance.write() {
            if enabled {
                *guard = Some(instance_id.to_owned());
            } else if instance_id.is_empty() || guard.as_deref() == Some(instance_id) {
                *guard = None;
            }
        }
        self.maybe_emit_status_change();
    }

    /// Check whether `instance_id` is currently in button learn mode.
    pub fn is_learning(&self, instance_id: &InstanceId) -> bool {
        self.learn_instance
            .read()
            .is_ok_and(|guard| match guard.as_deref() {
                Some("") => true,
                Some(target) => target == instance_id.as_str(),
                None => false,
            })
    }

    /// Update per-instance gain in memory. Returns `false` if instance does not exist.
    pub fn set_instance_gain(&self, instance_id: &str, gain_db: f64) -> bool {
        let updated = {
            let Ok(mut map) = self.instances.write() else {
                return false;
            };
            let Some(info) = map.get_mut(instance_id) else {
                return false;
            };
            info.gain_db = gain_db;
            info.clone()
        };
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
        true
    }

    /// Update per-instance profile override in memory. Returns `false` if instance does not exist.
    pub fn set_instance_profile(&self, instance_id: &str, profile_id: &str) -> bool {
        let updated = {
            let Ok(mut map) = self.instances.write() else {
                return false;
            };
            let Some(info) = map.get_mut(instance_id) else {
                return false;
            };
            if profile_id.is_empty() {
                info.profile_overridden = false;
            } else {
                profile_id.clone_into(&mut info.profile_id);
                info.profile_overridden = true;
            }
            info.clone()
        };
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
        true
    }

    /// Emit a real-time button/gesture event.
    pub fn emit_button_event(&self, event: ButtonEventPayload) {
        let _ = self.events_tx.send(DaemonEvent::ButtonEvent(event));
    }

    /// Register a connected peer that wants real-time audio level updates.
    /// Returns true when this peer was newly added.
    pub fn add_audio_listener(&self, unique_name: &str) -> bool {
        if unique_name.is_empty() {
            return false;
        }
        self.audio_level_listeners
            .write()
            .is_ok_and(|mut listeners| listeners.insert(unique_name.to_owned()))
    }

    /// Remove a peer whose bus connection closed or unregistered.
    pub fn remove_audio_listener(&self, unique_name: &str) {
        if let Ok(mut listeners) = self.audio_level_listeners.write() {
            listeners.remove(unique_name);
        }
    }

    /// Whether at least one peer currently consumes audio level events.
    pub fn has_audio_listeners(&self) -> bool {
        self.audio_level_listeners
            .read()
            .is_ok_and(|listeners| !listeners.is_empty())
    }

    /// Emit a real-time audio RMS level event to connected listeners.
    pub fn emit_audio_level(&self, instance_id: &InstanceId, active: bool, rms_db: f32) {
        if !self.has_audio_listeners() {
            return;
        }
        let _ = self.events_tx.send(DaemonEvent::AudioLevel {
            instance_id: instance_id.as_str().to_owned(),
            active,
            rms_db: f64::from(rms_db),
        });
    }

    fn maybe_emit_status_change(&self) {
        let next = self.status_snapshot().status;
        let changed = self.last_status.write().is_ok_and(|mut guard| {
            if *guard == next {
                false
            } else {
                (*guard).clone_from(&next);
                true
            }
        });
        if changed {
            let _ = self.events_tx.send(DaemonEvent::StatusChanged(next));
        }
    }
}

/// Convert [`MicTriggerMode`] into its D-Bus wire string.
pub const fn mic_trigger_str(mode: MicTriggerMode) -> &'static str {
    match mode {
        MicTriggerMode::PushToTalk => "push_to_talk",
        MicTriggerMode::Toggle => "toggle",
    }
}

fn compute_status(active_audio: &str, learn_instance: &str) -> String {
    if !learn_instance.is_empty() {
        "learning".into()
    } else if !active_audio.is_empty() {
        "capturing".into()
    } else {
        "idle".into()
    }
}

fn instance_override_path(instance_id: &str) -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME").map_or_else(
        || {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".config")
        },
        PathBuf::from,
    );
    let sanitized: String = instance_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    base.join("vremote")
        .join("instances")
        .join(format!("{sanitized}.toml"))
}

fn load_instance_override(instance_id: &str) -> Option<InstanceOverride> {
    let path = instance_override_path(instance_id);
    let text = std::fs::read_to_string(path).ok()?;
    toml::from_str(&text).ok()
}

fn save_instance_bindings(instance_id: &str, bindings: Option<Vec<Binding>>) -> Result<(), String> {
    let path = instance_override_path(instance_id);
    let mut ov = load_instance_override(instance_id).unwrap_or_default();
    ov.bindings = bindings;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
    }
    let body = toml::to_string_pretty(&ov).map_err(|e| format!("serialize override: {e}"))?;
    std::fs::write(&path, body).map_err(|e| format!("write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_level_events_require_a_connected_listener() {
        let state = DaemonState::new("test", "vremote");
        let mut rx = state.subscribe();
        let id = InstanceId::new(
            vremote_core::profile::BusType::Bluetooth,
            "2717",
            "32b8",
            "00:11",
        );

        state.emit_audio_level(&id, true, -12.0);
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));

        assert!(state.add_audio_listener(":1.42"));
        assert!(!state.add_audio_listener(":1.42"));
        assert!(!state.add_audio_listener(""));
        assert!(state.has_audio_listeners());
        state.emit_audio_level(&id, true, -12.0);
        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonEvent::AudioLevel {
                active: true,
                rms_db,
                ..
            }) if (rms_db + 12.0).abs() < 0.001
        ));

        state.remove_audio_listener(":1.42");
        assert!(!state.has_audio_listeners());
        state.emit_audio_level(&id, false, -96.0);
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}
