//! `vinput-registry`-compatible flat JSON i18n catalog with layered fallback:
//! `en_US` base -> system locale -> user local override.

use std::collections::BTreeMap;

use crate::CoreError;

/// Merged flat string catalog (`key -> localized text`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct I18nCatalog {
    entries: BTreeMap<String, String>,
}

impl I18nCatalog {
    /// Create an empty catalog.
    pub fn new() -> Self {
        Self::default()
    }

    /// Merge a flat JSON dictionary (`{"key": "value"}`) on top of existing entries.
    ///
    /// # Errors
    /// Returns [`CoreError::JsonParse`] if `json_str` is not a valid flat string map.
    pub fn merge_json_str(&mut self, json_str: &str) -> Result<(), CoreError> {
        let map: BTreeMap<String, String> = serde_json::from_str(json_str)?;
        self.entries.extend(map);
        Ok(())
    }

    /// Look up a raw key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    /// Resolve a remote profile title: `<profile_id>.title` -> `<profile_id>`.
    pub fn remote_title<'a>(&'a self, profile_id: &'a str) -> &'a str {
        let key = format!("{profile_id}.title");
        self.entries.get(&key).map_or(profile_id, String::as_str)
    }

    /// Resolve a remote profile description: `<profile_id>.description` -> `""`.
    pub fn remote_description(&self, profile_id: &str) -> &str {
        let key = format!("{profile_id}.description");
        self.entries.get(&key).map_or("", String::as_str)
    }

    /// Resolve a button label:
    /// `<profile_id>.button.<button_id>` -> `remote.button.<button_id>` -> `<button_id>`.
    pub fn button_label<'a>(&'a self, profile_id: &str, button_id: &'a str) -> &'a str {
        let device_key = format!("{profile_id}.button.{button_id}");
        if let Some(label) = self.entries.get(&device_key) {
            return label.as_str();
        }
        let shared_key = format!("remote.button.{button_id}");
        if let Some(label) = self.entries.get(&shared_key) {
            return label.as_str();
        }
        button_id
    }
}

/// Normalize POSIX locale strings like `"zh_CN.UTF-8"` into `"zh_CN"`.
pub fn normalize_locale(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "C" || trimmed == "POSIX" {
        return None;
    }
    let without_encoding = trimmed.split('.').next().unwrap_or(trimmed);
    let without_modifier = without_encoding
        .split('@')
        .next()
        .unwrap_or(without_encoding);
    if without_modifier.is_empty() {
        None
    } else {
        Some(without_modifier.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_layered_fallback_for_titles_and_buttons() -> Result<(), CoreError> {
        let en = r#"{
            "remote.button.voice": "Voice",
            "remote.xiaomi.ble_voice_2717_32b8.title": "Xiaomi Bluetooth Voice Remote",
            "remote.xiaomi.ble_voice_2717_32b8.button.mi_key": "Xiaomi Key"
        }"#;
        let zh = r#"{
            "remote.button.voice": "语音",
            "remote.xiaomi.ble_voice_2717_32b8.title": "小米蓝牙语音遥控器"
        }"#;

        let mut catalog = I18nCatalog::new();
        catalog.merge_json_str(en)?;
        catalog.merge_json_str(zh)?;

        let id = "remote.xiaomi.ble_voice_2717_32b8";
        assert_eq!(catalog.remote_title(id), "小米蓝牙语音遥控器");
        assert_eq!(catalog.button_label(id, "voice"), "语音");
        assert_eq!(catalog.button_label(id, "mi_key"), "Xiaomi Key");
        assert_eq!(catalog.button_label(id, "unknown_btn"), "unknown_btn");
        Ok(())
    }

    #[test]
    fn normalizes_posix_locale() {
        assert_eq!(normalize_locale("zh_CN.UTF-8").as_deref(), Some("zh_CN"));
        assert_eq!(normalize_locale("en_US@euro").as_deref(), Some("en_US"));
        assert_eq!(normalize_locale("C"), None);
    }
}
