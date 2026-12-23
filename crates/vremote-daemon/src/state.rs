//! Thread-safe runtime state shared between BLE, evdev, PipeWire, and D-Bus.

use std::collections::{BTreeMap, HashSet};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::warn;
use vremote_core::profile::{Action, Binding, GestureKind, InstanceId, InteractionModelConfig};
use vremote_core::store::LocalStore;
use vremote_dbus::{ButtonEventPayload, DaemonStatus, RemoteInstanceInfo};

const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Host-initiated microphone command routed to an active remote transport session.
#[derive(Debug)]
pub enum MicControlCommand {
    SetActive {
        active: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    ToggleCapture {
        reply: oneshot::Sender<Result<bool, String>>,
    },
}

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
    store: LocalStore,
    instances: RwLock<BTreeMap<String, RemoteInstanceInfo>>,
    binding_overrides: RwLock<BTreeMap<String, Vec<Binding>>>,
    mic_controllers: RwLock<BTreeMap<String, mpsc::Sender<MicControlCommand>>>,
    learn_instance: RwLock<Option<String>>,
    last_status: RwLock<String>,
    vinput_sync: AtomicBool,
    audio_level_listeners: RwLock<HashSet<String>>,
    events_tx: broadcast::Sender<DaemonEvent>,
}

impl DaemonState {
    /// Create a fresh runtime state store backed by default XDG directories.
    #[cfg(test)]
    pub fn new(version: &str, pipewire_node: &str) -> Self {
        Self::with_store(version, pipewire_node, LocalStore::from_xdg())
    }

    /// Create a fresh runtime state store backed by an explicit [`LocalStore`].
    pub fn with_store(version: &str, pipewire_node: &str, store: LocalStore) -> Self {
        let (events_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            version: version.to_owned(),
            pipewire_node: pipewire_node.to_owned(),
            store,
            instances: RwLock::new(BTreeMap::new()),
            binding_overrides: RwLock::new(BTreeMap::new()),
            mic_controllers: RwLock::new(BTreeMap::new()),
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
        let loaded_override = if info.instance_id.is_empty() {
            None
        } else {
            match self.store.load_instance_override(&info.instance_id) {
                Ok(ov) => Some(ov),
                Err(err) => {
                    warn!("Instance settings unavailable: {err}");
                    None
                }
            }
        };

        if let Ok(mut map) = self.instances.write() {
            let is_new = !map.contains_key(&info.instance_id);
            if let Some(prev) = map.get(&info.instance_id) {
                info.evdev_grabbed = info.evdev_grabbed || prev.evdev_grabbed;
                info.muted = prev.muted;
                if prev.profile_overridden {
                    info.profile_id.clone_from(&prev.profile_id);
                    info.profile_overridden = true;
                }
                info.gain_db = prev.gain_db;
            }
            if is_new && let Some(ov) = &loaded_override {
                if let Some(gain) = ov.gain_db {
                    info.gain_db = f64::from(gain);
                }
                if let Some(pid) = &ov.profile_override
                    && !pid.is_empty()
                {
                    info.profile_id.clone_from(pid);
                    info.profile_overridden = true;
                }
            }
            map.insert(info.instance_id.clone(), info.clone());
        }
        if let Some(ov) = loaded_override
            && let Ok(mut map) = self.binding_overrides.write()
        {
            map.entry(info.instance_id.clone())
                .or_insert_with(|| ov.bindings.unwrap_or_default());
        }
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(info));
        self.maybe_emit_status_change();
    }

    /// Reload local `User Override` files from disk for all known instances.
    pub fn reload_config(&self) {
        let instance_ids: Vec<String> = self
            .instances
            .read()
            .ok()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();

        for id in instance_ids {
            let ov = match self.store.load_instance_override(&id) {
                Ok(ov) => ov,
                Err(err) => {
                    warn!(instance_id = %id, "Failed to reload instance override: {err}");
                    continue;
                }
            };
            if let Ok(mut bmap) = self.binding_overrides.write() {
                bmap.insert(id.clone(), ov.bindings.unwrap_or_default());
            }
            let updated = self.instances.write().ok().and_then(|mut imap| {
                let info = imap.get_mut(&id)?;
                let mut changed = false;
                if let Some(gain) = ov.gain_db {
                    let gain_f64 = f64::from(gain);
                    if info.gain_db.to_bits() != gain_f64.to_bits() {
                        info.gain_db = gain_f64;
                        changed = true;
                    }
                }
                if let Some(pid) = ov.profile_override
                    && !pid.is_empty()
                    && (info.profile_id != pid || !info.profile_overridden)
                {
                    info.profile_id = pid;
                    info.profile_overridden = true;
                    changed = true;
                }
                changed.then(|| info.clone())
            });
            if let Some(info) = updated {
                let _ = self.events_tx.send(DaemonEvent::InstanceChanged(info));
            }
        }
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
                    muted: false,
                    battery: -1,
                    gain_db: 0.0,
                    protocol_version: String::new(),
                    interaction_model: "unknown".into(),
                    supports_toggle_capture: false,
                });
            entry.evdev_grabbed = grabbed;
            entry.clone()
        };
        if let Err(err) = self.ensure_override_loaded(instance_id.as_str()) {
            warn!("Instance settings unavailable: {err}");
        }
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
    }

    /// Return local binding overrides for `instance_id` (loading from disk on first access).
    pub fn get_binding_overrides(&self, instance_id: &str) -> Result<Vec<Binding>, String> {
        self.ensure_override_loaded(instance_id)?;
        self.binding_overrides
            .read()
            .map_err(|_| "override lock poisoned".to_owned())
            .map(|map| map.get(instance_id).cloned().unwrap_or_default())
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
        self.update_bindings(instance_id, |bindings| {
            let list = bindings.get_or_insert_with(Vec::new);
            if let Some(slot) = list
                .iter_mut()
                .find(|b| b.on == binding.on && b.gesture == binding.gesture)
            {
                slot.action = binding.action;
            } else {
                list.push(binding);
            }
        })
    }

    pub fn reset_binding_overrides(&self, instance_id: &str) -> Result<(), String> {
        self.update_bindings(instance_id, |bindings| *bindings = None)
    }

    fn update_bindings(
        &self,
        instance_id: &str,
        update: impl FnOnce(&mut Option<Vec<Binding>>),
    ) -> Result<(), String> {
        let mut map = self
            .binding_overrides
            .write()
            .map_err(|_| "override lock poisoned".to_owned())?;
        let ov = self
            .store
            .update_instance_override(instance_id, |ov| update(&mut ov.bindings))?;
        map.insert(instance_id.to_owned(), ov.bindings.unwrap_or_default());
        Ok(())
    }

    fn ensure_override_loaded(&self, instance_id: &str) -> Result<(), String> {
        if instance_id.is_empty()
            || self
                .binding_overrides
                .read()
                .is_ok_and(|map| map.contains_key(instance_id))
        {
            return Ok(());
        }
        let loaded = self
            .store
            .load_instance_override(instance_id)?
            .bindings
            .unwrap_or_default();
        let mut map = self
            .binding_overrides
            .write()
            .map_err(|_| "override lock poisoned".to_owned())?;
        map.entry(instance_id.to_owned()).or_insert(loaded);
        Ok(())
    }

    /// Register the active microphone control channel for an audio transport session.
    pub fn register_mic_controller(
        &self,
        instance_id: &InstanceId,
        tx: mpsc::Sender<MicControlCommand>,
    ) {
        if let Ok(mut map) = self.mic_controllers.write() {
            map.insert(instance_id.as_str().to_owned(), tx);
        }
    }

    /// Unregister the active microphone control channel when the session ends.
    pub fn unregister_mic_controller(&self, instance_id: &InstanceId) {
        if let Ok(mut map) = self.mic_controllers.write() {
            map.remove(instance_id.as_str());
        }
    }

    /// Route a host `SetMicActive` request to the active transport session.
    pub async fn request_mic_active(&self, instance_id: &str, active: bool) -> Result<(), String> {
        let tx = self
            .mic_controllers
            .read()
            .ok()
            .and_then(|map| map.get(instance_id).cloned())
            .ok_or_else(|| {
                format!("instance not connected or has no active mic session: {instance_id}")
            })?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(MicControlCommand::SetActive {
            active,
            reply: reply_tx,
        })
        .await
        .map_err(|_| format!("mic session closed for {instance_id}"))?;
        reply_rx
            .await
            .map_err(|_| format!("mic session dropped reply for {instance_id}"))?
    }

    /// Route a `ToggleCapture` gesture to the active transport session.
    pub async fn request_toggle_capture(&self, instance_id: &InstanceId) -> Result<bool, String> {
        let tx = self
            .mic_controllers
            .read()
            .ok()
            .and_then(|map| map.get(instance_id.as_str()).cloned())
            .ok_or_else(|| format!("instance has no active mic session: {instance_id}"))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(MicControlCommand::ToggleCapture { reply: reply_tx })
            .await
            .map_err(|_| format!("mic session closed for {instance_id}"))?;
        reply_rx
            .await
            .map_err(|_| format!("mic session dropped reply for {instance_id}"))?
    }

    /// Check whether host-side mute gating is active for `instance_id`.
    pub fn is_muted(&self, instance_id: &InstanceId) -> bool {
        self.instances
            .read()
            .ok()
            .and_then(|map| map.get(instance_id.as_str()).map(|i| i.muted))
            .unwrap_or(false)
    }

    /// Set host-side microphone mute gating for `instance_id`.
    pub fn set_mic_muted(&self, instance_id: &str, muted: bool) -> bool {
        let updated = {
            let Ok(mut map) = self.instances.write() else {
                return false;
            };
            let Some(info) = map.get_mut(instance_id) else {
                return false;
            };
            info.muted = muted;
            info.clone()
        };
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
        true
    }

    /// Toggle host-side microphone mute gating for `instance_id`, returning the new state.
    pub fn toggle_mic_muted(&self, instance_id: &InstanceId) -> Option<bool> {
        let (next, updated) = {
            let mut map = self.instances.write().ok()?;
            let info = map.get_mut(instance_id.as_str())?;
            info.muted = !info.muted;
            (info.muted, info.clone())
        };
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
        Some(next)
    }

    /// Resolve effective interaction model configuration after applying local instance override.
    pub fn effective_interaction_model(
        &self,
        instance_id: &InstanceId,
        profile_default: InteractionModelConfig,
    ) -> InteractionModelConfig {
        self.store
            .load_instance_override(instance_id.as_str())
            .ok()
            .and_then(|ov| ov.interaction_model)
            .unwrap_or(profile_default)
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

    /// Update per-instance gain in memory and persist to local `User Override`.
    /// Returns `false` if instance does not exist.
    #[allow(clippy::cast_possible_truncation)]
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
        if let Err(err) = self
            .store
            .update_instance_override(instance_id, |ov| ov.gain_db = Some(gain_db as f32))
        {
            warn!(instance_id, "Failed to persist instance gain: {err}");
        }
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
        true
    }

    /// Update per-instance profile override in memory and persist to local `User Override`.
    /// Returns `false` if instance does not exist.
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
        let persisted = (!profile_id.is_empty()).then(|| profile_id.to_owned());
        if let Err(err) = self
            .store
            .update_instance_override(instance_id, |ov| ov.profile_override = persisted)
        {
            warn!(instance_id, "Failed to persist instance profile: {err}");
        }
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

fn compute_status(active_audio: &str, learn_instance: &str) -> String {
    if !learn_instance.is_empty() {
        "learning".into()
    } else if !active_audio.is_empty() {
        "capturing".into()
    } else {
        "idle".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_instance(id: &str) -> RemoteInstanceInfo {
        RemoteInstanceInfo {
            instance_id: id.into(),
            profile_id: "remote.generic.atvv".into(),
            profile_overridden: false,
            bus: "bluetooth".into(),
            vid: "2717".into(),
            pid: "32b8".into(),
            version: String::new(),
            model_number: String::new(),
            connected: true,
            evdev_grabbed: true,
            active_audio: false,
            muted: false,
            battery: 80,
            gain_db: 0.0,
            protocol_version: "1.0".into(),
            interaction_model: "hold_to_talk".into(),
            supports_toggle_capture: false,
        }
    }

    #[test]
    fn public_interface_persists_bindings_gain_profile_and_reloads() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let store = LocalStore::new(dir.path().join("data"), dir.path().join("config"));
        let state = DaemonState::with_store("test", "vremote", store.clone());
        let id = "bluetooth:2717:32b8:aa:bb:cc";
        state.upsert_instance(sample_instance(id));

        assert!(state.set_instance_gain(id, 3.0));
        assert!(state.set_instance_profile(id, "remote.xiaomi.rc001_ms"));
        state.set_binding_override(
            id,
            Binding {
                on: "menu".into(),
                gesture: GestureKind::Tap,
                action: Action::Key {
                    keys: vec!["KEY_RIGHTSHIFT".into()],
                },
            },
        )?;

        // Fresh DaemonState pointing at the same store loads persisted gain, profile, and bindings.
        let restarted = DaemonState::with_store("test", "vremote", store.clone());
        restarted.upsert_instance(sample_instance(id));
        let inst = restarted.list_instances().into_iter().next();
        assert_eq!(inst.as_ref().map(|i| i.gain_db), Some(3.0));
        assert_eq!(
            inst.as_ref().map(|i| i.profile_id.as_str()),
            Some("remote.xiaomi.rc001_ms")
        );
        assert_eq!(inst.as_ref().map(|i| i.profile_overridden), Some(true));
        assert_eq!(restarted.get_binding_overrides(id)?.len(), 1);

        // Resetting bindings preserves persisted gain and profile_override.
        restarted.reset_binding_overrides(id)?;
        let reloaded = store.load_instance_override(id)?;
        assert_eq!(reloaded.gain_db, Some(3.0));
        assert_eq!(
            reloaded.profile_override.as_deref(),
            Some("remote.xiaomi.rc001_ms")
        );
        assert_eq!(reloaded.bindings, None);

        // External disk edit is picked up by reload_config().
        store.update_instance_override(id, |ov| ov.gain_db = Some(6.0))?;
        restarted.reload_config();
        let after_reload = restarted.list_instances().into_iter().next();
        assert_eq!(after_reload.as_ref().map(|i| i.gain_db), Some(6.0));
        Ok(())
    }

    #[test]
    fn malformed_toml_is_not_overwritten_by_binding_reset() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let store = LocalStore::new(dir.path().join("data"), dir.path().join("config"));
        let id = "bluetooth:2717:32b8:bad";
        let path = store.instance_override_path(id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, "invalid").map_err(|e| e.to_string())?;

        let state = DaemonState::with_store("test", "vremote", store);
        assert!(state.reset_binding_overrides(id).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).map_err(|e| e.to_string())?,
            "invalid"
        );
        Ok(())
    }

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
