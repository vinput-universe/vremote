//! Declarative `profile.toml` schema, runtime `InstanceId`, user overrides,
//! and deterministic hardware profile matching.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ConfigSchemaVersion;
use crate::CoreError;

/// Top-level hardware profile (`profile.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub schema_version: ConfigSchemaVersion,
    pub meta: ProfileMeta,
    #[serde(rename = "match")]
    pub match_rule: MatchRule,
    pub audio: AudioConfig,
    pub input: InputConfig,
}

/// Stable machine metadata for a hardware profile (no hardcoded localized text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileMeta {
    pub id: String,
    pub vendor: String,
    pub model: String,
}

/// Hardware fingerprint matching rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchRule {
    pub bus: BusType,
    pub bustype: String,
    #[serde(default)]
    pub vid: Option<String>,
    #[serde(default)]
    pub pid: Option<String>,
    /// Optional `PnP` / `evdev` `id/version` (4-digit lowercase hex, e.g. `"00a4"`).
    #[serde(default)]
    pub version: Option<String>,
    /// Optional BLE Device Information Service `Model Number` (`0x2a24`, e.g. `"RC001"`).
    #[serde(default)]
    pub model_number: Option<String>,
    /// Optional device broadcast/input name.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub service_uuid: Option<String>,
}

/// Physical transport bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusType {
    Bluetooth,
    Usb,
}

impl fmt::Display for BusType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bluetooth => f.write_str("bluetooth"),
            Self::Usb => f.write_str("usb"),
        }
    }
}

/// Orthogonal three-stage audio pipeline (`transport` × `deframer` × `codec`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioConfig {
    pub transport: TransportConfig,
    #[serde(default)]
    pub deframer: DeframerConfig,
    #[serde(default)]
    pub codec: CodecConfig,
    #[serde(default)]
    pub interaction_model: InteractionModelConfig,
    #[serde(default)]
    pub default_gain_db: f32,
}

/// Stage 1: How raw audio bytes are transported from the remote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TransportConfig {
    Atvv {
        tx_uuid: String,
        rx_uuid: String,
        ctl_uuid: String,
    },
    HidrawReport {
        report_id: u8,
        #[serde(default)]
        start_cmd: Vec<u8>,
        #[serde(default)]
        stop_cmd: Vec<u8>,
    },
    PipewireCapture,
    AppleSiri,
    None,
}

/// Stage 2: How transport packets are stripped/reframed into codec frames.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeframerConfig {
    #[serde(rename = "atvv_6b")]
    Atvv6b,
    HeaderStrip {
        offset: usize,
    },
    #[serde(rename = "apple_siri_101b")]
    AppleSiri101b,
    #[default]
    Passthrough,
}

/// Stage 3: How codec frames are decoded into linear PCM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CodecConfig {
    ImaAdpcm {
        #[serde(default = "default_sample_rate")]
        preferred_sample_rate: u32,
    },
    Opus {
        #[serde(default = "default_sample_rate")]
        sample_rate: u32,
    },
    PcmS16le {
        #[serde(default = "default_sample_rate")]
        sample_rate: u32,
    },
    Msbc,
}

impl Default for CodecConfig {
    fn default() -> Self {
        Self::PcmS16le {
            sample_rate: default_sample_rate(),
        }
    }
}

const fn default_sample_rate() -> u32 {
    16_000
}

/// Desired voice interaction model configured in a profile or instance override.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionModelConfig {
    /// Automatically negotiate from protocol handshake (e.g. ATVV `CAPS_RESP`).
    #[default]
    Auto,
    /// Host-controlled capture initiated after `START_SEARCH` (supports tap toggle).
    OnRequest,
    /// Remote starts stream on button press; stays open until host `MIC_CLOSE` or timeout.
    PressToTalk,
    /// Remote starts stream on press and stops on release in firmware.
    HoldToTalk,
}

/// Input grab, gesture timing, physical button map, and default bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputConfig {
    #[serde(default = "default_true")]
    pub grab: bool,
    #[serde(default = "default_double_tap_ms")]
    pub double_tap_ms: u64,
    #[serde(default = "default_hold_ms")]
    pub hold_ms: u64,
    #[serde(default = "default_chord_window_ms")]
    pub chord_window_ms: u64,
    #[serde(default)]
    pub buttons: Vec<ButtonSpec>,
    #[serde(default)]
    pub bindings: Vec<Binding>,
}

const fn default_true() -> bool {
    true
}

const fn default_double_tap_ms() -> u64 {
    280
}

const fn default_hold_ms() -> u64 {
    400
}

const fn default_chord_window_ms() -> u64 {
    80
}

/// Mapping from an `evdev` key name to a semantic button ID (matches `btn-<id>` in SVG).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ButtonSpec {
    pub id: String,
    pub evdev: String,
}

/// Gesture-to-action binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    /// Single button ID (`"voice"`) or chord (`"home+right"`).
    pub on: String,
    pub gesture: GestureKind,
    pub action: Action,
}

/// Supported button gestures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GestureKind {
    Tap,
    DoubleTap,
    Hold,
}

impl GestureKind {
    /// Canonical wire string representation (`"tap"`, `"double_tap"`, `"hold"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tap => "tap",
            Self::DoubleTap => "double_tap",
            Self::Hold => "hold",
        }
    }
}

impl std::str::FromStr for GestureKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tap" => Ok(Self::Tap),
            "double_tap" => Ok(Self::DoubleTap),
            "hold" => Ok(Self::Hold),
            other => Err(format!("unknown gesture: {other}")),
        }
    }
}

/// Microphone control operation for [`Action::Mic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicActionOp {
    HoldToTalk,
    ToggleCapture,
    ToggleMute,
    ToggleVinputSync,
}

/// Action executed when a binding triggers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Mic { op: MicActionOp },
    Key { keys: Vec<String> },
    Shell { command: Vec<String> },
    None,
}

/// Unique runtime identity of a physical remote (`<bus>:<vid>:<pid>:<uniq_or_serial>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstanceId(String);

impl InstanceId {
    /// Build a normalized lowercase `InstanceId`.
    pub fn new(bus: BusType, vid: &str, pid: &str, uniq: &str) -> Self {
        Self(format!(
            "{}:{}:{}:{}",
            bus,
            vid.to_ascii_lowercase(),
            pid.to_ascii_lowercase(),
            uniq.to_ascii_lowercase(),
        ))
    }

    /// Borrow the canonical string form.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Filesystem-safe filename stem for `~/.config/vremote/instances/<stem>.toml`.
    pub fn sanitized_filename(&self) -> String {
        Self::sanitize_id(&self.0)
    }

    /// Sanitize any raw instance ID string into a filesystem-safe filename stem.
    pub fn sanitize_id(raw: &str) -> String {
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Per-instance local user override (`~/.config/vremote/instances/<id>.toml`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceOverride {
    /// Record the writer's schema without gating local settings on its version.
    #[serde(default, deserialize_with = "ConfigSchemaVersion::for_instance")]
    pub schema_version: ConfigSchemaVersion,
    /// Manual profile override when hardware descriptors are identical across shells.
    #[serde(default)]
    pub profile_override: Option<String>,
    #[serde(default)]
    pub gain_db: Option<f32>,
    #[serde(default)]
    pub interaction_model: Option<InteractionModelConfig>,
    #[serde(default)]
    pub bindings: Option<Vec<Binding>>,
}

/// Observed hardware properties of a discovered device for profile matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceFingerprint {
    pub bus: BusType,
    pub bustype: String,
    pub vid: String,
    pub pid: String,
    pub version: Option<String>,
    pub model_number: Option<String>,
    pub name: Option<String>,
    pub service_uuids: Vec<String>,
}

impl Profile {
    /// Parse and validate a `profile.toml` document.
    ///
    /// # Errors
    /// Returns [`CoreError`] if TOML parsing fails, `schema_version` mismatches,
    /// or button/binding invariants are violated.
    pub fn from_toml_str(input: &str) -> Result<Self, CoreError> {
        let profile: Self = toml::from_str(input)?;
        profile.validate()?;
        Ok(profile)
    }

    /// Validate structural invariants of the profile.
    ///
    /// # Errors
    /// Returns [`CoreError`] when button IDs or references are invalid.
    pub fn validate(&self) -> Result<(), CoreError> {
        let mut seen_ids = HashSet::new();
        for btn in &self.input.buttons {
            if btn.id.is_empty() || btn.id.contains('+') {
                return Err(CoreError::InvalidProfile {
                    profile_id: self.meta.id.clone(),
                    reason: format!("invalid button id '{}'", btn.id),
                });
            }
            if !seen_ids.insert(btn.id.as_str()) {
                return Err(CoreError::InvalidProfile {
                    profile_id: self.meta.id.clone(),
                    reason: format!("duplicate button id '{}'", btn.id),
                });
            }
        }

        for binding in &self.input.bindings {
            for part in binding.on.split('+') {
                if !seen_ids.contains(part) {
                    return Err(CoreError::InvalidProfile {
                        profile_id: self.meta.id.clone(),
                        reason: format!(
                            "binding '{}' references unknown button '{}'",
                            binding.on, part
                        ),
                    });
                }
            }
        }

        Ok(())
    }

    /// Score how specifically this profile matches a discovered hardware device.
    /// Returns `None` if it does not match; higher score wins (exact VID+PID > UUID fallback).
    pub fn match_score(&self, fp: &DeviceFingerprint) -> Option<u32> {
        if self.match_rule.bus != fp.bus
            || !self.match_rule.bustype.eq_ignore_ascii_case(&fp.bustype)
        {
            return None;
        }

        let mut score = 1_u32;

        if let Some(vid) = &self.match_rule.vid {
            if !vid.eq_ignore_ascii_case(&fp.vid) {
                return None;
            }
            score += 10;
        }

        if let Some(pid) = &self.match_rule.pid {
            if !pid.eq_ignore_ascii_case(&fp.pid) {
                return None;
            }
            score += 10;
        }

        if let Some(model_number) = &self.match_rule.model_number {
            let matches_model = fp
                .model_number
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case(model_number));
            if !matches_model {
                return None;
            }
            score += 20;
        }

        if let Some(version) = &self.match_rule.version {
            let matches_version = fp
                .version
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case(version));
            if !matches_version {
                return None;
            }
            score += 8;
        }

        if let Some(name) = &self.match_rule.name {
            let matches_name = fp.name.as_deref().is_some_and(|n| n == name);
            if !matches_name {
                return None;
            }
            score += 4;
        }

        if let Some(uuid) = &self.match_rule.service_uuid {
            let has_uuid = fp
                .service_uuids
                .iter()
                .any(|u| u.eq_ignore_ascii_case(uuid));
            if !has_uuid {
                return None;
            }
            score += 5;
        }

        Some(score)
    }

    /// Compute match specificity for an `evdev`-only node (requiring explicit VID/PID
    /// and ignoring BLE-only `model_number` / `service_uuid` constraints).
    pub fn match_score_evdev(&self, fp: &DeviceFingerprint) -> Option<u32> {
        if self.match_rule.bus != fp.bus
            || !self.match_rule.bustype.eq_ignore_ascii_case(&fp.bustype)
        {
            return None;
        }
        let vid = self.match_rule.vid.as_deref()?;
        let pid = self.match_rule.pid.as_deref()?;
        if !vid.eq_ignore_ascii_case(&fp.vid) || !pid.eq_ignore_ascii_case(&fp.pid) {
            return None;
        }
        let mut score = 20_u32;
        if let Some(version) = &self.match_rule.version {
            if !fp
                .version
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case(version))
            {
                return None;
            }
            score += 8;
        }
        if let Some(name) = &self.match_rule.name {
            if fp.name.as_deref().is_none_or(|n| n != name) {
                return None;
            }
            score += 4;
        }
        Some(score)
    }

    /// Effective gain in dB after applying an optional user instance override.
    pub fn effective_gain_db(&self, user: Option<&InstanceOverride>) -> f32 {
        user.and_then(|o| o.gain_db)
            .unwrap_or(self.audio.default_gain_db)
    }

    /// Effective bindings after applying an optional user instance override.
    pub fn effective_bindings<'a>(&'a self, user: Option<&'a InstanceOverride>) -> &'a [Binding] {
        user.and_then(|o| o.bindings.as_deref())
            .unwrap_or(&self.input.bindings)
    }
}

/// Select the most specific matching profile for an `evdev` input node
/// (requires explicit VID/PID so generic keyboards are never grabbed).
pub fn select_best_evdev_profile<'a>(
    profiles: &'a [Profile],
    fp: &DeviceFingerprint,
) -> Option<&'a Profile> {
    profiles
        .iter()
        .filter_map(|p| p.match_score_evdev(fp).map(|score| (score, p)))
        .max_by_key(|(score, _)| *score)
        .map(|(_, p)| p)
}

/// Select the most specific matching profile for a discovered device.
pub fn select_best_profile<'a>(
    profiles: &'a [Profile],
    fp: &DeviceFingerprint,
) -> Option<&'a Profile> {
    profiles
        .iter()
        .filter_map(|p| p.match_score(fp).map(|score| (score, p)))
        .max_by_key(|(score, _)| *score)
        .map(|(_, p)| p)
}

/// Select the active profile for a runtime instance, honoring `profile_override` first.
pub fn select_profile_for_instance<'a>(
    profiles: &'a [Profile],
    fp: &DeviceFingerprint,
    user: Option<&InstanceOverride>,
) -> Option<&'a Profile> {
    if let Some(override_id) = user.and_then(|u| u.profile_override.as_deref())
        && let Some(profile) = profiles.iter().find(|p| p.meta.id == override_id)
    {
        return Some(profile);
    }
    select_best_profile(profiles, fp)
}

#[cfg(test)]
mod tests {
    use super::*;

    const XIAOMI_RC001_TOML: &str = r#"
schema_version = "0.2.0"

[meta]
id = "remote.xiaomi.rc001_ms"
vendor = "xiaomi"
model = "RC001-MS"

[match]
bus = "bluetooth"
bustype = "0005"
vid = "2717"
pid = "32b8"
version = "00a4"
model_number = "RC001"
service_uuid = "ab5e0001-5a21-4f05-bc7d-af01f617b664"

[audio]
transport = { kind = "atvv", tx_uuid = "ab5e0002-5a21-4f05-bc7d-af01f617b664", rx_uuid = "ab5e0003-5a21-4f05-bc7d-af01f617b664", ctl_uuid = "ab5e0004-5a21-4f05-bc7d-af01f617b664" }
codec = { kind = "ima_adpcm", preferred_sample_rate = 16000 }
interaction_model = "hold_to_talk"
default_gain_db = 3.0

[input]
grab = true

[[input.buttons]]
id = "voice"
evdev = "KEY_SEARCH"

[[input.buttons]]
id = "home"
evdev = "KEY_HOMEPAGE"

[[input.buttons]]
id = "right"
evdev = "KEY_RIGHT"

[[input.bindings]]
on = "voice"
gesture = "hold"
action = { type = "mic", op = "hold_to_talk" }

[[input.bindings]]
on = "home+right"
gesture = "tap"
action = { type = "key", keys = ["KEY_LEFTALT", "KEY_TAB"] }
"#;

    const XIAOMI_RC003_TOML: &str = r#"
schema_version = "0.2.0"

[meta]
id = "remote.xiaomi.rc003_ms"
vendor = "xiaomi"
model = "RC003-MS"

[match]
bus = "bluetooth"
bustype = "0005"
vid = "2717"
pid = "32b8"
model_number = "RC003-MS"
service_uuid = "ab5e0001-5a21-4f05-bc7d-af01f617b664"

[audio]
transport = { kind = "atvv", tx_uuid = "ab5e0002-5a21-4f05-bc7d-af01f617b664", rx_uuid = "ab5e0003-5a21-4f05-bc7d-af01f617b664", ctl_uuid = "ab5e0004-5a21-4f05-bc7d-af01f617b664" }
deframer = { kind = "atvv_6b" }
codec = { kind = "ima_adpcm" }

[input]
grab = true
"#;

    const GENERIC_ATVV_TOML: &str = r#"
schema_version = "0.2.0"

[meta]
id = "remote.generic.atvv"
vendor = "generic"
model = "atvv"

[match]
bus = "bluetooth"
bustype = "0005"
service_uuid = "ab5e0001-5a21-4f05-bc7d-af01f617b664"

[audio]
transport = { kind = "atvv", tx_uuid = "ab5e0002-5a21-4f05-bc7d-af01f617b664", rx_uuid = "ab5e0003-5a21-4f05-bc7d-af01f617b664", ctl_uuid = "ab5e0004-5a21-4f05-bc7d-af01f617b664" }
deframer = { kind = "atvv_6b" }
codec = { kind = "ima_adpcm" }

[input]
grab = true
"#;

    #[test]
    fn disambiguates_shared_vid_pid_by_model_number_and_supports_override() -> Result<(), CoreError>
    {
        let rc001 = Profile::from_toml_str(XIAOMI_RC001_TOML)?;
        let rc003 = Profile::from_toml_str(XIAOMI_RC003_TOML)?;
        let generic = Profile::from_toml_str(GENERIC_ATVV_TOML)?;

        let fp = DeviceFingerprint {
            bus: BusType::Bluetooth,
            bustype: "0005".into(),
            vid: "2717".into(),
            pid: "32b8".into(),
            version: Some("00a4".into()),
            model_number: Some("RC001".into()),
            name: Some("小米蓝牙语音遥控器".into()),
            service_uuids: vec!["ab5e0001-5a21-4f05-bc7d-af01f617b664".into()],
        };

        let profiles = [generic, rc003, rc001];
        let matched = select_best_profile(&profiles, &fp);
        assert_eq!(
            matched.map(|p| p.meta.id.as_str()),
            Some("remote.xiaomi.rc001_ms"),
        );

        let user = InstanceOverride {
            profile_override: Some("remote.xiaomi.rc003_ms".into()),
            ..InstanceOverride::default()
        };
        let overridden = select_profile_for_instance(&profiles, &fp, Some(&user));
        assert_eq!(
            overridden.map(|p| p.meta.id.as_str()),
            Some("remote.xiaomi.rc003_ms"),
        );
        Ok(())
    }

    #[test]
    fn requires_exact_profile_schema_and_known_fields() {
        for replacement in [
            "",
            "schema_version = 3",
            "schema_version = '0.2.1'",
            "schema_version = '>= 0.2.0'",
        ] {
            let text = GENERIC_ATVV_TOML.replace("schema_version = \"0.2.0\"", replacement);
            assert!(Profile::from_toml_str(&text).is_err());
        }
        let unknown = GENERIC_ATVV_TOML.replace("[audio]", "[audio]\nunknown_option = true");
        assert!(Profile::from_toml_str(&unknown).is_err());
    }

    #[test]
    fn rejects_unknown_button_in_binding() {
        let bad = GENERIC_ATVV_TOML.to_owned()
            + r#"
[[input.bindings]]
on = "nonexistent"
gesture = "tap"
action = { type = "none" }
"#;
        assert!(matches!(
            Profile::from_toml_str(&bad),
            Err(CoreError::InvalidProfile { .. })
        ));
    }

    #[test]
    fn instance_id_normalizes_and_sanitizes() {
        let id = InstanceId::new(BusType::Bluetooth, "2717", "32B8", "E8:55:40:E1:12:2D");
        assert_eq!(id.as_str(), "bluetooth:2717:32b8:e8:55:40:e1:12:2d");
        assert_eq!(
            id.sanitized_filename(),
            "bluetooth_2717_32b8_e8_55_40_e1_12_2d"
        );
    }
}
