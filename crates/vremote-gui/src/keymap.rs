//! Format Linux evdev `KEY_*` identifiers into compact human-readable labels.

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
        "KEY_CAPSLOCK" => "CapsLock".into(),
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
    fn formats_pretty_combo() {
        let keys = vec![
            "KEY_RIGHTCTRL".into(),
            "KEY_LEFTSHIFT".into(),
            "KEY_V".into(),
        ];
        assert_eq!(format_evdev_keys(&keys), "R-Ctrl + L-Shift + V");
    }
}
