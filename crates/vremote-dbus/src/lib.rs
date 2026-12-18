//! Shared Session D-Bus contract (`org.vremote.Daemon` / `/org/vremote/Daemon`)
//! between `vremote-daemon`, `vremote` CLI, and `vremote-gui`.

use serde::{Deserialize, Serialize};
use zbus::zvariant::Type;

/// Well-known Session D-Bus service name.
pub const BUS_NAME: &str = "org.vremote.Daemon";

/// Primary D-Bus object path.
pub const OBJECT_PATH: &str = "/org/vremote/Daemon";

/// Primary D-Bus interface name.
pub const INTERFACE_NAME: &str = "org.vremote.Daemon";

/// Overall daemon runtime status returned by `GetStatus()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct DaemonStatus {
    /// `"idle"` | `"capturing"` | `"learning"` | `"error"`
    pub status: String,
    /// Daemon semantic version.
    pub version: String,
    /// Persistent PipeWire virtual microphone node name.
    pub pipewire_node: String,
    /// Active audio owner `instance_id` (`""` when idle).
    pub active_audio_instance: String,
    /// Number of currently connected remote instances.
    pub connected_count: u32,
    /// Instance currently in button learn mode (`""` when inactive).
    pub learn_instance: String,
    /// Optional D-Bus linkage with `org.vinput.Daemon` on voice start/stop.
    pub vinput_sync: bool,
}

/// Live state of a discovered physical remote instance.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
pub struct RemoteInstanceInfo {
    pub instance_id: String,
    pub profile_id: String,
    pub profile_overridden: bool,
    pub bus: String,
    pub vid: String,
    pub pid: String,
    pub version: String,
    pub model_number: String,
    pub connected: bool,
    pub evdev_grabbed: bool,
    pub active_audio: bool,
    pub muted: bool,
    /// Battery percentage `0..=100`, or `-1` when unknown.
    pub battery: i16,
    pub gain_db: f64,
    /// Negotiated audio protocol version (e.g. `"0.4"`, `"1.0"`, or `""`).
    pub protocol_version: String,
    /// Effective voice interaction model: `"on_request"` | `"press_to_talk"` | `"hold_to_talk"` | `"unknown"`.
    pub interaction_model: String,
    /// Whether this device supports host-initiated toggle capture (`MIC_OPEN`/`MIC_CLOSE`).
    pub supports_toggle_capture: bool,
}

/// Real-time physical button or recognized gesture event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ButtonEventPayload {
    pub instance_id: String,
    pub button_id: String,
    pub raw_code: String,
    /// `"down"` | `"up"` | `"gesture"`
    pub phase: String,
    /// `""` | `"tap"` | `"double_tap"` | `"hold"`
    pub gesture: String,
    /// Single button ID or chord (`"home+right"`).
    pub target: String,
    pub timestamp_ms: u64,
}

/// Typed `zbus` client proxy for `org.vremote.Daemon`.
#[zbus::proxy(
    interface = "org.vremote.Daemon",
    default_service = "org.vremote.Daemon",
    default_path = "/org/vremote/Daemon"
)]
pub trait VremoteDaemon {
    /// Query overall daemon status.
    fn get_status(&self) -> zbus::Result<DaemonStatus>;

    /// List all discovered/paired remote instances.
    fn list_instances(&self) -> zbus::Result<Vec<RemoteInstanceInfo>>;

    /// Reload local profiles, i18n catalogs, and instance overrides.
    fn reload_config(&self) -> zbus::Result<()>;

    /// Toggle button learn mode for an instance (empty string = global).
    fn set_learn_mode(&self, instance_id: &str, enabled: bool) -> zbus::Result<()>;

    /// Manually activate or deactivate microphone capture for an instance.
    fn set_mic_active(&self, instance_id: &str, active: bool) -> zbus::Result<()>;

    /// Set or clear host-side microphone mute gating for an instance.
    fn set_mic_muted(&self, instance_id: &str, muted: bool) -> zbus::Result<()>;

    /// Override the profile for an instance (empty string restores auto-match).
    fn set_instance_profile(&self, instance_id: &str, profile_id: &str) -> zbus::Result<()>;

    /// Adjust and persist per-instance microphone gain in dB.
    fn set_instance_gain(&self, instance_id: &str, gain_db: f64) -> zbus::Result<()>;

    /// Toggle optional `org.vinput.Daemon` voice-capture linkage.
    fn set_vinput_sync(&self, enabled: bool) -> zbus::Result<()>;

    /// Register the caller's unique bus name for real-time audio level signals.
    /// `unique_name` must be the caller's own bus name; invalid names are rejected.
    /// The daemon stops sending levels automatically when that peer disconnects.
    fn set_audio_level_listener(&self, unique_name: &str) -> zbus::Result<()>;

    /// Get JSON-encoded per-instance binding overrides (`Vec<Binding>`).
    fn get_instance_bindings(&self, instance_id: &str) -> zbus::Result<String>;

    /// Set or override a single `(target, gesture)` binding for an instance and persist it.
    fn set_instance_binding(
        &self,
        instance_id: &str,
        target: &str,
        gesture: &str,
        action_json: &str,
    ) -> zbus::Result<()>;

    /// Clear all local binding overrides for an instance, restoring profile defaults.
    fn reset_instance_bindings(&self, instance_id: &str) -> zbus::Result<()>;

    /// Emitted when overall daemon status transitions.
    #[zbus(signal)]
    fn status_changed(&self, status: String) -> zbus::Result<()>;

    /// Emitted when any remote instance changes connection, battery, or audio state.
    #[zbus(signal)]
    fn instance_changed(&self, info: RemoteInstanceInfo) -> zbus::Result<()>;

    /// Emitted on physical button press/release and recognized gestures.
    #[zbus(signal)]
    fn button_event(&self, event: ButtonEventPayload) -> zbus::Result<()>;

    /// Emitted at ~15 Hz during voice capture to registered GUI listeners
    /// (and once with `active=false` on stop).
    #[zbus(signal)]
    fn audio_level(&self, instance_id: String, active: bool, rms_db: f64) -> zbus::Result<()>;

    /// Emitted when `vinput_sync` changes (from GUI, CLI, or a bound remote button).
    #[zbus(signal)]
    fn vinput_sync_changed(&self, enabled: bool) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_roundtrip_json() -> Result<(), serde_json::Error> {
        let status = DaemonStatus {
            status: "idle".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            pipewire_node: "vremote".into(),
            active_audio_instance: String::new(),
            connected_count: 1,
            learn_instance: String::new(),
            vinput_sync: false,
        };
        let encoded = serde_json::to_string(&status)?;
        let decoded: DaemonStatus = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, status);

        let evt = ButtonEventPayload {
            instance_id: "bluetooth:2717:32b8:e8:55:40:e1:12:2d".into(),
            button_id: "voice".into(),
            raw_code: "KEY_F5".into(),
            phase: "gesture".into(),
            gesture: "hold".into(),
            target: "voice".into(),
            timestamp_ms: 1234,
        };
        let encoded_evt = serde_json::to_string(&evt)?;
        let decoded_evt: ButtonEventPayload = serde_json::from_str(&encoded_evt)?;
        assert_eq!(decoded_evt, evt);
        Ok(())
    }
}
