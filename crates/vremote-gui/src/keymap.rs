//! Convert GPUI `Keystroke` events into Linux evdev `KEY_*` names and friendly labels.

use gpui::{Keystroke, Modifiers};

/// Convert GPUI modifier flags into ordered Linux evdev `KEY_*` names.
pub fn modifiers_to_evdev(mods: Modifiers) -> Vec<String> {
    let mut out = Vec::new();
    if mods.control {
        out.push("KEY_LEFTCTRL".into());
    }
    if mods.alt {
        out.push("KEY_LEFTALT".into());
    }
    if mods.shift {
        out.push("KEY_LEFTSHIFT".into());
    }
    if mods.platform {
        out.push("KEY_LEFTMETA".into());
    }
    out
}

/// Map a GPUI `Keystroke` into an ordered list of Linux evdev `KEY_*` names.
pub fn keystroke_to_evdev(ks: &Keystroke) -> Vec<String> {
    let mut out = modifiers_to_evdev(ks.modifiers);

    if let Some(main_key) = gpui_key_to_evdev(&ks.key)
        && !out.iter().any(|k| k == &main_key)
    {
        out.push(main_key);
    }
    out
}

/// Convert a single GPUI key name into an evdev `KEY_*` identifier.
pub fn gpui_key_to_evdev(key: &str) -> Option<String> {
    let lower = key.to_ascii_lowercase();
    if lower.len() == 1 {
        let ch = lower.as_bytes()[0];
        if ch.is_ascii_lowercase() {
            return Some(format!("KEY_{}", (ch as char).to_ascii_uppercase()));
        }
        if ch.is_ascii_digit() {
            return Some(format!("KEY_{}", ch as char));
        }
    }
    if let Some(num) = lower.strip_prefix('f')
        && let Ok(n) = num.parse::<u8>()
        && (1..=24).contains(&n)
    {
        return Some(format!("KEY_F{n}"));
    }

    let mapped = match lower.as_str() {
        "enter" | "return" => "KEY_ENTER",
        "backspace" => "KEY_BACKSPACE",
        "escape" | "esc" => "KEY_ESC",
        "tab" => "KEY_TAB",
        "space" | " " => "KEY_SPACE",
        "up" => "KEY_UP",
        "down" => "KEY_DOWN",
        "left" => "KEY_LEFT",
        "right" => "KEY_RIGHT",
        "home" => "KEY_HOME",
        "end" => "KEY_END",
        "pageup" => "KEY_PAGEUP",
        "pagedown" => "KEY_PAGEDOWN",
        "delete" => "KEY_DELETE",
        "insert" => "KEY_INSERT",
        "-" | "minus" => "KEY_MINUS",
        "=" | "equal" => "KEY_EQUAL",
        "[" => "KEY_LEFTBRACE",
        "]" => "KEY_RIGHTBRACE",
        "\\" => "KEY_BACKSLASH",
        ";" => "KEY_SEMICOLON",
        "'" => "KEY_APOSTROPHE",
        "`" => "KEY_GRAVE",
        "," => "KEY_COMMA",
        "." => "KEY_DOT",
        "/" => "KEY_SLASH",
        _ => return None,
    };
    Some(mapped.to_owned())
}

/// Toggle a modifier key code between its left and right evdev variants.
/// Returns `None` for non-modifier keys.
pub fn toggle_modifier_side(code: &str) -> Option<&'static str> {
    match code {
        "KEY_LEFTCTRL" => Some("KEY_RIGHTCTRL"),
        "KEY_RIGHTCTRL" => Some("KEY_LEFTCTRL"),
        "KEY_LEFTALT" => Some("KEY_RIGHTALT"),
        "KEY_RIGHTALT" => Some("KEY_LEFTALT"),
        "KEY_LEFTSHIFT" => Some("KEY_RIGHTSHIFT"),
        "KEY_RIGHTSHIFT" => Some("KEY_LEFTSHIFT"),
        "KEY_LEFTMETA" => Some("KEY_RIGHTMETA"),
        "KEY_RIGHTMETA" => Some("KEY_LEFTMETA"),
        _ => None,
    }
}

/// Format a single evdev `KEY_*` name into a compact human-readable label.
pub fn pretty_key_name(code: &str) -> String {
    match code {
        "KEY_LEFTCTRL" => "L-Ctrl".into(),
        "KEY_RIGHTCTRL" => "R-Ctrl".into(),
        "KEY_LEFTALT" => "L-Alt".into(),
        "KEY_RIGHTALT" => "R-Alt".into(),
        "KEY_LEFTSHIFT" => "L-Shift".into(),
        "KEY_RIGHTSHIFT" => "R-Shift".into(),
        "KEY_LEFTMETA" => "L-Super".into(),
        "KEY_RIGHTMETA" => "R-Super".into(),
        "KEY_ENTER" => "Enter".into(),
        "KEY_BACKSPACE" => "Backspace".into(),
        "KEY_ESC" => "Esc".into(),
        "KEY_SPACE" => "Space".into(),
        "KEY_TAB" => "Tab".into(),
        "KEY_UP" => "↑".into(),
        "KEY_DOWN" => "↓".into(),
        "KEY_LEFT" => "←".into(),
        "KEY_RIGHT" => "→".into(),
        "KEY_VOLUMEUP" => "Vol+".into(),
        "KEY_VOLUMEDOWN" => "Vol-".into(),
        other => other.strip_prefix("KEY_").unwrap_or(other).to_owned(),
    }
}

/// Format a list of evdev `KEY_*` names into a compact human-readable shortcut label.
pub fn format_evdev_keys(keys: &[String]) -> String {
    keys.iter()
        .map(|k| pretty_key_name(k))
        .collect::<Vec<_>>()
        .join(" + ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_keys() {
        assert_eq!(gpui_key_to_evdev("a").as_deref(), Some("KEY_A"));
        assert_eq!(gpui_key_to_evdev("f5").as_deref(), Some("KEY_F5"));
        assert_eq!(gpui_key_to_evdev("enter").as_deref(), Some("KEY_ENTER"));
        assert_eq!(
            gpui_key_to_evdev("backspace").as_deref(),
            Some("KEY_BACKSPACE")
        );
        assert_eq!(gpui_key_to_evdev("escape").as_deref(), Some("KEY_ESC"));
    }

    #[test]
    fn formats_pretty_combo() {
        let keys = vec!["KEY_LEFTCTRL".into(), "KEY_RIGHTALT".into(), "KEY_V".into()];
        assert_eq!(format_evdev_keys(&keys), "L-Ctrl + R-Alt + V");
        assert_eq!(
            toggle_modifier_side("KEY_LEFTSHIFT"),
            Some("KEY_RIGHTSHIFT")
        );
        assert_eq!(
            toggle_modifier_side("KEY_RIGHTSHIFT"),
            Some("KEY_LEFTSHIFT")
        );
        assert_eq!(toggle_modifier_side("KEY_A"), None);
    }
}
