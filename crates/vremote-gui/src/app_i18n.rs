//! Application and upstream registry i18n loader for `vremote-gui`.
//! Reuses `vremote_core::i18n::I18nCatalog` so GUI strings and `vinput-registry`
//! device/button strings follow the exact same flat JSON convention.

use std::path::{Path, PathBuf};

use vremote_core::i18n::{I18nCatalog, normalize_locale};

const APP_EN_US: &str = include_str!("../i18n/en_US.json");
const APP_ZH_CN: &str = include_str!("../i18n/zh_CN.json");

/// Supported GUI display locales.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppLocale {
    EnUs,
    ZhCn,
}

impl AppLocale {
    /// Detect initial locale from POSIX environment (`LC_ALL`, `LC_MESSAGES`, `LANG`).
    pub fn detect() -> Self {
        for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(raw) = std::env::var(var)
                && let Some(norm) = normalize_locale(&raw)
            {
                if norm.starts_with("zh") {
                    return Self::ZhCn;
                }
                return Self::EnUs;
            }
        }
        Self::EnUs
    }

    /// Toggle between Chinese and English.
    pub const fn toggled(self) -> Self {
        match self {
            Self::EnUs => Self::ZhCn,
            Self::ZhCn => Self::EnUs,
        }
    }

    /// Canonical locale code matching `vinput-registry/i18n/<code >.json`.
    pub const fn code(self) -> &'static str {
        match self {
            Self::EnUs => "en_US",
            Self::ZhCn => "zh_CN",
        }
    }
}

/// Combined catalog holding both GUI UI strings and `vinput-registry` device strings.
#[derive(Debug, Clone)]
pub struct GuiI18n {
    locale: AppLocale,
    app: I18nCatalog,
    registry: I18nCatalog,
}

impl GuiI18n {
    /// Load both app and registry catalogs for `locale`.
    pub fn load(locale: AppLocale) -> Self {
        let mut app = I18nCatalog::new();
        let _ = app.merge_json_str(APP_EN_US);
        if locale == AppLocale::ZhCn {
            let _ = app.merge_json_str(APP_ZH_CN);
        }

        let mut registry = I18nCatalog::new();
        let cache_i18n = registry_cache_dir().join("i18n");
        merge_if_exists(&mut registry, &cache_i18n.join("en_US.json"));
        if locale != AppLocale::EnUs {
            merge_if_exists(
                &mut registry,
                &cache_i18n.join(format!("{}.json", locale.code())),
            );
        }

        Self {
            locale,
            app,
            registry,
        }
    }

    /// Active locale.
    pub const fn locale(&self) -> AppLocale {
        self.locale
    }

    /// Translate a GUI UI key (falls back to key name if missing).
    pub fn t<'a>(&'a self, key: &'a str) -> &'a str {
        self.app.get(key).unwrap_or(key)
    }

    /// Translate a remote profile title from `vinput-registry`.
    pub fn remote_title<'a>(&'a self, profile_id: &'a str) -> &'a str {
        self.registry.remote_title(profile_id)
    }

    /// Translate a button label from `vinput-registry`.
    pub fn button_label<'a>(&'a self, profile_id: &str, button_id: &'a str) -> &'a str {
        self.registry.button_label(profile_id, button_id)
    }
}

/// Resolve `~/.local/share/vremote/registry`.
pub fn registry_cache_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("vremote").join("registry");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("vremote")
        .join("registry")
}

fn merge_if_exists(catalog: &mut I18nCatalog, path: &Path) {
    if let Ok(text) = std::fs::read_to_string(path) {
        let _ = catalog.merge_json_str(&text);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn app_i18n_en_and_zh_keys_match_exactly() -> Result<(), serde_json::Error> {
        let en: serde_json::Map<String, serde_json::Value> = serde_json::from_str(APP_EN_US)?;
        let zh: serde_json::Map<String, serde_json::Value> = serde_json::from_str(APP_ZH_CN)?;

        let en_keys: BTreeSet<&str> = en.keys().map(String::as_str).collect();
        let zh_keys: BTreeSet<&str> = zh.keys().map(String::as_str).collect();
        assert_eq!(
            en_keys, zh_keys,
            "en_US.json and zh_CN.json key sets must match"
        );
        Ok(())
    }
}
