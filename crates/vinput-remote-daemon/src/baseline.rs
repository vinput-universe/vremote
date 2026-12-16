//! Built-in offline baseline profiles (fallback before `vinput-registry` sync).

use tracing::warn;
use vinput_remote_core::profile::Profile;

const XIAOMI_RC001_MS_TOML: &str = r#"
schema_version = 3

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
deframer = { kind = "atvv_6b" }
codec = { kind = "ima_adpcm", preferred_sample_rate = 16000 }
mic_trigger = "push_to_talk"
default_gain_db = 0.0

[input]
grab = true
double_tap_ms = 280
hold_ms = 400
chord_window_ms = 80

[[input.buttons]]
id = "power"
evdev = "KEY_POWER"

[[input.buttons]]
id = "voice"
evdev = "KEY_F5"

[[input.buttons]]
id = "up"
evdev = "KEY_UP"

[[input.buttons]]
id = "down"
evdev = "KEY_DOWN"

[[input.buttons]]
id = "left"
evdev = "KEY_LEFT"

[[input.buttons]]
id = "right"
evdev = "KEY_RIGHT"

[[input.buttons]]
id = "ok"
evdev = "KEY_ENTER"

[[input.buttons]]
id = "back"
evdev = "KEY_BACK"

[[input.buttons]]
id = "home"
evdev = "KEY_HOME"

[[input.buttons]]
id = "menu"
evdev = "KEY_COMPOSE"

[[input.buttons]]
id = "vol_up"
evdev = "KEY_VOLUMEUP"

[[input.buttons]]
id = "vol_down"
evdev = "KEY_VOLUMEDOWN"

[[input.buttons]]
id = "mute"
evdev = "KEY_GRAVE"

[[input.bindings]]
on = "voice"
gesture = "hold"
action = { type = "vinput", cmd = "start", mode = "normal", ime = true }

[[input.bindings]]
on = "voice"
gesture = "double_tap"
action = { type = "vinput", cmd = "start", mode = "command", ime = true }

[[input.bindings]]
on = "home+right"
gesture = "tap"
action = { type = "key", keys = ["KEY_LEFTALT", "KEY_TAB"] }
"#;

const GENERIC_ATVV_TOML: &str = r#"
schema_version = 3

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
codec = { kind = "ima_adpcm", preferred_sample_rate = 16000 }

[input]
grab = true
"#;

/// Load the built-in offline baseline profiles.
pub fn load_baseline_profiles() -> Vec<Profile> {
    let mut profiles = Vec::new();
    for (name, raw) in [
        ("xiaomi/rc001_ms", XIAOMI_RC001_MS_TOML),
        ("generic/atvv", GENERIC_ATVV_TOML),
    ] {
        match Profile::from_toml_str(raw) {
            Ok(p) => profiles.push(p),
            Err(err) => warn!("Failed to parse built-in profile {name}: {err}"),
        }
    }
    profiles
}
