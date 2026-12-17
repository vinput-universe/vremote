//! Load synced profiles from `~/.local/share/vremote/registry/resources/remotes/`
//! with built-in offline baseline profiles as fallback.

use std::collections::BTreeMap;
use std::path::PathBuf;

use tracing::{info, warn};
use vremote_core::profile::Profile;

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
id = "tv"
evdev = "KEY_GRAVE"

[[input.bindings]]
on = "voice"
gesture = "hold"
action = { type = "mic", op = "push_to_talk" }

[[input.bindings]]
on = "up"
gesture = "tap"
action = { type = "key", keys = ["KEY_UP"] }

[[input.bindings]]
on = "down"
gesture = "tap"
action = { type = "key", keys = ["KEY_DOWN"] }

[[input.bindings]]
on = "left"
gesture = "tap"
action = { type = "key", keys = ["KEY_LEFT"] }

[[input.bindings]]
on = "right"
gesture = "tap"
action = { type = "key", keys = ["KEY_RIGHT"] }

[[input.bindings]]
on = "ok"
gesture = "tap"
action = { type = "key", keys = ["KEY_ENTER"] }

[[input.bindings]]
on = "back"
gesture = "tap"
action = { type = "key", keys = ["KEY_BACKSPACE"] }

[[input.bindings]]
on = "home"
gesture = "tap"
action = { type = "key", keys = ["KEY_ESC"] }

[[input.bindings]]
on = "vol_up"
gesture = "tap"
action = { type = "key", keys = ["KEY_VOLUMEUP"] }

[[input.bindings]]
on = "vol_down"
gesture = "tap"
action = { type = "key", keys = ["KEY_VOLUMEDOWN"] }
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

/// Load synced profiles from `~/.local/share/vremote/registry/resources/remotes/`
/// and merge built-in offline baseline profiles as fallback.
pub fn load_baseline_profiles() -> Vec<Profile> {
    let mut by_id = BTreeMap::new();

    for (name, raw) in [
        ("xiaomi/rc001_ms", XIAOMI_RC001_MS_TOML),
        ("generic/atvv", GENERIC_ATVV_TOML),
    ] {
        match Profile::from_toml_str(raw) {
            Ok(p) => {
                by_id.insert(p.meta.id.clone(), p);
            }
            Err(err) => warn!("Failed to parse built-in profile {name}: {err}"),
        }
    }

    // Override with any locally synced upstream registry profiles.
    let remotes_root = registry_cache_dir().join("resources/remotes");
    if let Ok(vendors) = std::fs::read_dir(&remotes_root) {
        for vendor in vendors.flatten() {
            let Ok(models) = std::fs::read_dir(vendor.path()) else {
                continue;
            };
            for model in models.flatten() {
                let path = model.path().join("profile.toml");
                if let Ok(text) = std::fs::read_to_string(&path) {
                    match Profile::from_toml_str(&text) {
                        Ok(p) => {
                            info!(id = %p.meta.id, path = %path.display(), "Loaded synced remote profile");
                            by_id.insert(p.meta.id.clone(), p);
                        }
                        Err(err) => {
                            warn!(path = %path.display(), "Ignoring invalid synced profile: {err}");
                        }
                    }
                }
            }
        }
    }

    by_id.into_values().collect()
}

fn registry_cache_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(xdg).join("vremote/registry");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".local/share/vremote/registry");
    }
    PathBuf::from(".vremote/registry")
}
