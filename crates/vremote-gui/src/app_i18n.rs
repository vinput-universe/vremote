//! Application and upstream registry i18n loader for `vremote-gui`.
//! Reuses `vremote_core::i18n::I18nCatalog` so GUI strings and `vinput-registry`
//! device/button strings follow the exact same flat JSON convention.

use vremote_core::i18n::I18nCatalog;
use vremote_core::store::{LocalStore, detect_system_locale};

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
        if detect_system_locale().is_some_and(|loc| loc.starts_with("zh")) {
            Self::ZhCn
        } else {
            Self::EnUs
        }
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
    /// Load both app and registry catalogs for `locale` from default XDG directories.
    pub fn load(locale: AppLocale) -> Self {
        Self::load_from_store(locale, &LocalStore::from_xdg())
    }

    /// Load both app and registry catalogs for `locale` from an explicit [`LocalStore`].
    pub fn load_from_store(locale: AppLocale, store: &LocalStore) -> Self {
        let mut app = I18nCatalog::new();
        let _ = app.merge_json_str(APP_EN_US);
        if locale == AppLocale::ZhCn {
            let _ = app.merge_json_str(APP_ZH_CN);
        }
        let registry = store.load_i18n_catalog(Some(locale.code()));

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
