//! Thread-safe runtime state shared between BLE, evdev, PipeWire, and D-Bus.
//!
//! All coupled runtime fields live behind a single `RwLock<RuntimeState>` so
//! status snapshots and `StatusChanged` / `InstanceChanged` event diffs are
//! always computed atomically.

use std::collections::{BTreeMap, HashSet};
use std::sync::RwLock;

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

#[derive(Debug)]
struct RuntimeState {
    instances: BTreeMap<String, RemoteInstanceInfo>,
    binding_overrides: BTreeMap<String, Vec<Binding>>,
    mic_controllers: BTreeMap<String, mpsc::Sender<MicControlCommand>>,
    learn_instance: Option<String>,
    last_status: String,
    vinput_sync: bool,
    audio_level_listeners: HashSet<String>,
}

impl RuntimeState {
    fn new() -> Self {
        Self {
            instances: BTreeMap::new(),
            binding_overrides: BTreeMap::new(),
            mic_controllers: BTreeMap::new(),
            learn_instance: None,
            last_status: "idle".into(),
            vinput_sync: false,
            audio_level_listeners: HashSet::new(),
        }
    }

    fn status_snapshot(&self, version: &str, pipewire_node: &str) -> DaemonStatus {
        let active_audio_instance = self
            .instances
            .values()
            .find(|i| i.active_audio)
            .map(|i| i.instance_id.clone())
            .unwrap_or_default();
        let connected_count =
            u32::try_from(self.instances.values().filter(|i| i.connected).count())
                .unwrap_or(u32::MAX);
        let learn_instance = self.learn_instance.clone().unwrap_or_default();
        let status = compute_status(&active_audio_instance, &learn_instance);

        DaemonStatus {
            status,
            version: version.to_owned(),
            pipewire_node: pipewire_node.to_owned(),
            active_audio_instance,
            connected_count,
            learn_instance,
            vinput_sync: self.vinput_sync,
        }
    }

    fn take_status_change(&mut self) -> Option<String> {
        let active_audio = self
            .instances
            .values()
            .find(|i| i.active_audio)
            .map(|i| i.instance_id.as_str())
            .unwrap_or_default();
        let learn = self.learn_instance.as_deref().unwrap_or_default();
        let next = compute_status(active_audio, learn);
        if self.last_status == next {
            None
        } else {
            self.last_status.clone_from(&next);
            Some(next)
        }
    }
}

/// Shared runtime state of `vremote-daemon`.
#[derive(Debug)]
pub struct DaemonState {
    version: String,
    pipewire_node: String,
    store: LocalStore,
    inner: RwLock<RuntimeState>,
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
            inner: RwLock::new(RuntimeState::new()),
            events_tx,
        }
    }

    /// Subscribe to real-time daemon events.
    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }

    /// Build an atomic snapshot of overall daemon status.
    pub fn status_snapshot(&self) -> DaemonStatus {
        self.inner.read().map_or_else(
            |_| DaemonStatus {
                status: "error".into(),
                version: self.version.clone(),
                pipewire_node: self.pipewire_node.clone(),
                active_audio_instance: String::new(),
                connected_count: 0,
                learn_instance: String::new(),
                vinput_sync: false,
            },
            |guard| guard.status_snapshot(&self.version, &self.pipewire_node),
        )
    }

    /// Return whether optional `org.vinput.Daemon` linkage is enabled.
    pub fn vinput_sync(&self) -> bool {
        self.inner.read().is_ok_and(|guard| guard.vinput_sync)
    }

    /// Toggle optional `org.vinput.Daemon` linkage and broadcast the change.
    pub fn set_vinput_sync(&self, enabled: bool) {
        let changed = self.inner.write().is_ok_and(|mut guard| {
            let prev = guard.vinput_sync;
            guard.vinput_sync = enabled;
            prev != enabled
        });
        if changed {
            let _ = self.events_tx.send(DaemonEvent::VinputSyncChanged(enabled));
        }
    }

    /// Snapshot all known remote instances sorted by `instance_id`.
    pub fn list_instances(&self) -> Vec<RemoteInstanceInfo> {
        self.inner
            .read()
            .ok()
            .map(|guard| guard.instances.values().cloned().collect())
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

        let events = self.inner.write().ok().map(|mut guard| {
            let is_new = !guard.instances.contains_key(&info.instance_id);
            if let Some(prev) = guard.instances.get(&info.instance_id) {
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
            guard
                .instances
                .insert(info.instance_id.clone(), info.clone());
            if let Some(ov) = loaded_override {
                guard
                    .binding_overrides
                    .entry(info.instance_id.clone())
                    .or_insert_with(|| ov.bindings.unwrap_or_default());
            }
            let status_evt = guard.take_status_change();
            (info, status_evt)
        });

        if let Some((updated, status_evt)) = events {
            let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
            if let Some(status) = status_evt {
                let _ = self.events_tx.send(DaemonEvent::StatusChanged(status));
            }
        }
    }

    /// Reload local `User Override` files from disk for all known instances.
    pub fn reload_config(&self) {
        let instance_ids: Vec<String> = self
            .inner
            .read()
            .ok()
            .map(|guard| guard.instances.keys().cloned().collect())
            .unwrap_or_default();

        for id in instance_ids {
            let ov = match self.store.load_instance_override(&id) {
                Ok(ov) => ov,
                Err(err) => {
                    warn!(instance_id = %id, "Failed to reload instance override: {err}");
                    continue;
                }
            };
            let updated = self.inner.write().ok().and_then(|mut guard| {
                guard
                    .binding_overrides
                    .insert(id.clone(), ov.bindings.unwrap_or_default());
                let info = guard.instances.get_mut(&id)?;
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
        let result = self.inner.write().ok().and_then(|mut guard| {
            let info = guard.instances.get_mut(instance_id.as_str())?;
            f(info);
            let updated = info.clone();
            let status_evt = guard.take_status_change();
            Some((updated, status_evt))
        });
        let Some((updated, status_evt)) = result else {
            return false;
        };
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
        if let Some(status) = status_evt {
            let _ = self.events_tx.send(DaemonEvent::StatusChanged(status));
        }
        true
    }

    /// Update the `evdev_grabbed` flag for an instance (populating parsed bus/vid/pid if new).
    pub fn set_evdev_grabbed(&self, instance_id: &InstanceId, profile_id: &str, grabbed: bool) {
        let loaded_override = match self.store.load_instance_override(instance_id.as_str()) {
            Ok(ov) => Some(ov),
            Err(err) => {
                warn!("Instance settings unavailable: {err}");
                None
            }
        };

        let result = self.inner.write().ok().map(|mut guard| {
            let (bus, vid, pid) = parse_instance_id_parts(instance_id.as_str());
            let entry = guard
                .instances
                .entry(instance_id.as_str().to_owned())
                .or_insert_with(|| {
                    let mut info = RemoteInstanceInfo {
                        instance_id: instance_id.as_str().to_owned(),
                        profile_id: profile_id.to_owned(),
                        profile_overridden: false,
                        bus,
                        vid,
                        pid,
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
                    };
                    if let Some(ov) = &loaded_override {
                        if let Some(gain) = ov.gain_db {
                            info.gain_db = f64::from(gain);
                        }
                        if let Some(override_pid) = &ov.profile_override
                            && !override_pid.is_empty()
                        {
                            info.profile_id.clone_from(override_pid);
                            info.profile_overridden = true;
                        }
                    }
                    info
                });
            entry.evdev_grabbed = grabbed;
            let updated = entry.clone();
            if let Some(ov) = loaded_override {
                guard
                    .binding_overrides
                    .entry(instance_id.as_str().to_owned())
                    .or_insert_with(|| ov.bindings.unwrap_or_default());
            }
            let status_evt = guard.take_status_change();
            (updated, status_evt)
        });

        if let Some((updated, status_evt)) = result {
            let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
            if let Some(status) = status_evt {
                let _ = self.events_tx.send(DaemonEvent::StatusChanged(status));
            }
        }
    }

    /// Return local binding overrides for `instance_id` (loading from disk on first access).
    pub fn get_binding_overrides(&self, instance_id: &str) -> Result<Vec<Binding>, String> {
        self.ensure_override_loaded(instance_id)?;
        self.inner
            .read()
            .map_err(|_| "state lock poisoned".to_owned())
            .map(|guard| {
                guard
                    .binding_overrides
                    .get(instance_id)
                    .cloned()
                    .unwrap_or_default()
            })
    }

    /// Resolve effective action for `(target, gesture)`, prioritizing local overrides.
    pub fn resolve_action(
        &self,
        instance_id: &InstanceId,
        target: &str,
        gesture: GestureKind,
        profile_bindings: &[Binding],
    ) -> Option<Action> {
        if let Ok(guard) = self.inner.read()
            && let Some(overrides) = guard.binding_overrides.get(instance_id.as_str())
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
        let mut guard = self
            .inner
            .write()
            .map_err(|_| "state lock poisoned".to_owned())?;
        let ov = self
            .store
            .update_instance_override(instance_id, |ov| update(&mut ov.bindings))?;
        guard
            .binding_overrides
            .insert(instance_id.to_owned(), ov.bindings.unwrap_or_default());
        Ok(())
    }

    fn ensure_override_loaded(&self, instance_id: &str) -> Result<(), String> {
        if instance_id.is_empty()
            || self
                .inner
                .read()
                .is_ok_and(|guard| guard.binding_overrides.contains_key(instance_id))
        {
            return Ok(());
        }
        let loaded = self
            .store
            .load_instance_override(instance_id)?
            .bindings
            .unwrap_or_default();
        let mut guard = self
            .inner
            .write()
            .map_err(|_| "state lock poisoned".to_owned())?;
        guard
            .binding_overrides
            .entry(instance_id.to_owned())
            .or_insert(loaded);
        Ok(())
    }

    /// Register the active microphone control channel for an audio transport session.
    pub fn register_mic_controller(
        &self,
        instance_id: &InstanceId,
        tx: mpsc::Sender<MicControlCommand>,
    ) {
        if let Ok(mut guard) = self.inner.write() {
            guard
                .mic_controllers
                .insert(instance_id.as_str().to_owned(), tx);
        }
    }

    /// Unregister the active microphone control channel when the session ends.
    pub fn unregister_mic_controller(&self, instance_id: &InstanceId) {
        if let Ok(mut guard) = self.inner.write() {
            guard.mic_controllers.remove(instance_id.as_str());
        }
    }

    /// Route a host `SetMicActive` request to the active transport session.
    pub async fn request_mic_active(&self, instance_id: &str, active: bool) -> Result<(), String> {
        let tx = self
            .inner
            .read()
            .ok()
            .and_then(|guard| guard.mic_controllers.get(instance_id).cloned())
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
            .inner
            .read()
            .ok()
            .and_then(|guard| guard.mic_controllers.get(instance_id.as_str()).cloned())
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
        self.inner
            .read()
            .ok()
            .and_then(|guard| guard.instances.get(instance_id.as_str()).map(|i| i.muted))
            .unwrap_or(false)
    }

    /// Set host-side microphone mute gating for `instance_id`.
    pub fn set_mic_muted(&self, instance_id: &str, muted: bool) -> bool {
        let updated = self.inner.write().ok().and_then(|mut guard| {
            let info = guard.instances.get_mut(instance_id)?;
            info.muted = muted;
            Some(info.clone())
        });
        let Some(updated) = updated else {
            return false;
        };
        let _ = self.events_tx.send(DaemonEvent::InstanceChanged(updated));
        true
    }

    /// Toggle host-side microphone mute gating for `instance_id`, returning the new state.
    pub fn toggle_mic_muted(&self, instance_id: &InstanceId) -> Option<bool> {
        let (next, updated) = self.inner.write().ok().and_then(|mut guard| {
            let info = guard.instances.get_mut(instance_id.as_str())?;
            info.muted = !info.muted;
            Some((info.muted, info.clone()))
        })?;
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
        self.inner
            .read()
            .ok()
            .and_then(|guard| {
                guard
                    .instances
                    .get(instance_id.as_str())
                    .map(|i| i.gain_db as f32)
            })
            .unwrap_or(fallback)
    }

    /// Enable or disable learn mode for a specific instance (or globally if empty).
    pub fn set_learn_mode(&self, instance_id: &str, enabled: bool) {
        let status_evt = self.inner.write().ok().and_then(|mut guard| {
            if enabled {
                guard.learn_instance = Some(instance_id.to_owned());
            } else if instance_id.is_empty() || guard.learn_instance.as_deref() == Some(instance_id)
            {
                guard.learn_instance = None;
            }
            guard.take_status_change()
        });
        if let Some(status) = status_evt {
            let _ = self.events_tx.send(DaemonEvent::StatusChanged(status));
        }
    }

    /// Check whether `instance_id` is currently in button learn mode.
    pub fn is_learning(&self, instance_id: &InstanceId) -> bool {
        self.inner
            .read()
            .is_ok_and(|guard| match guard.learn_instance.as_deref() {
                Some("") => true,
                Some(target) => target == instance_id.as_str(),
                None => false,
            })
    }

    /// Update per-instance gain in memory and persist to local `User Override`.
    /// Returns `false` if instance does not exist.
    #[allow(clippy::cast_possible_truncation)]
    pub fn set_instance_gain(&self, instance_id: &str, gain_db: f64) -> bool {
        let updated = self.inner.write().ok().and_then(|mut guard| {
            let info = guard.instances.get_mut(instance_id)?;
            info.gain_db = gain_db;
            Some(info.clone())
        });
        let Some(updated) = updated else {
            return false;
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
        let updated = self.inner.write().ok().and_then(|mut guard| {
            let info = guard.instances.get_mut(instance_id)?;
            if profile_id.is_empty() {
                info.profile_overridden = false;
            } else {
                profile_id.clone_into(&mut info.profile_id);
                info.profile_overridden = true;
            }
            Some(info.clone())
        });
        let Some(updated) = updated else {
            return false;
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
        self.inner
            .write()
            .is_ok_and(|mut guard| guard.audio_level_listeners.insert(unique_name.to_owned()))
    }

    /// Remove a peer whose bus connection closed or unregistered.
    pub fn remove_audio_listener(&self, unique_name: &str) {
        if let Ok(mut guard) = self.inner.write() {
            guard.audio_level_listeners.remove(unique_name);
        }
    }

    /// Whether at least one peer currently consumes audio level events.
    pub fn has_audio_listeners(&self) -> bool {
        self.inner
            .read()
            .is_ok_and(|guard| !guard.audio_level_listeners.is_empty())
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

fn parse_instance_id_parts(instance_id: &str) -> (String, String, String) {
    let mut parts = instance_id.splitn(4, ':');
    let bus = parts.next().unwrap_or("bluetooth").to_owned();
    let vid = parts.next().unwrap_or_default().to_owned();
    let pid = parts.next().unwrap_or_default().to_owned();
    (bus, vid, pid)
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

        restarted.reset_binding_overrides(id)?;
        let reloaded = store.load_instance_override(id)?;
        assert_eq!(reloaded.gain_db, Some(3.0));
        assert_eq!(
            reloaded.profile_override.as_deref(),
            Some("remote.xiaomi.rc001_ms")
        );
        assert_eq!(reloaded.bindings, None);

        store.update_instance_override(id, |ov| ov.gain_db = Some(6.0))?;
        restarted.reload_config();
        let after_reload = restarted.list_instances().into_iter().next();
        assert_eq!(after_reload.as_ref().map(|i| i.gain_db), Some(6.0));
        Ok(())
    }

    #[test]
    fn evdev_grab_populates_parsed_vid_pid_without_empty_stub() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let store = LocalStore::new(dir.path().join("data"), dir.path().join("config"));
        let state = DaemonState::with_store("test", "vremote", store);
        let id = InstanceId::new(
            vremote_core::profile::BusType::Bluetooth,
            "2717",
            "32b8",
            "aa:bb:cc",
        );
        state.set_evdev_grabbed(&id, "remote.xiaomi.rc001_ms", true);
        let inst = state.list_instances().into_iter().next();
        assert_eq!(inst.as_ref().map(|i| i.bus.as_str()), Some("bluetooth"));
        assert_eq!(inst.as_ref().map(|i| i.vid.as_str()), Some("2717"));
        assert_eq!(inst.as_ref().map(|i| i.pid.as_str()), Some("32b8"));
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
            "aa:bb:cc",
        );

        state.emit_audio_level(&id, true, -24.0);
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));

        assert!(state.add_audio_listener(":1.42"));
        assert!(!state.add_audio_listener(":1.42"));
        state.emit_audio_level(&id, true, -24.0);
        assert!(matches!(
            rx.try_recv(),
            Ok(DaemonEvent::AudioLevel { active: true, .. })
        ));

        state.remove_audio_listener(":1.42");
        state.emit_audio_level(&id, false, -96.0);
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}
