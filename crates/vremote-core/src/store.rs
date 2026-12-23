//! Unified local store for synced `Registry` assets (`Profile`, `Layout SVG`, i18n)
//! and per-`Instance` `User Override` persistence.
//!
//! Parameterized by explicit `(data_dir, config_dir)` roots so every caller and test
//! crosses one `local-substitutable` seam without mutating process environment variables.

use std::path::{Path, PathBuf};

use crate::i18n::{I18nCatalog, normalize_locale};
use crate::profile::{InstanceId, InstanceOverride, Profile};
use crate::registry::{RemoteIndexItem, RemotesIndex};

/// Local filesystem store rooted at `(data_dir, config_dir)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalStore {
    data_dir: PathBuf,
    config_dir: PathBuf,
}

impl LocalStore {
    /// Construct a store rooted at explicit `data_dir` and `config_dir` paths.
    pub fn new(data_dir: impl Into<PathBuf>, config_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            config_dir: config_dir.into(),
        }
    }

    /// Construct a store from standard POSIX/XDG user directories
    /// (`$XDG_DATA_HOME/vremote` and `$XDG_CONFIG_HOME/vremote`).
    pub fn from_xdg() -> Self {
        let data_dir = xdg_subdir("XDG_DATA_HOME", ".local/share");
        let config_dir = xdg_subdir("XDG_CONFIG_HOME", ".config");
        Self::new(data_dir, config_dir)
    }

    /// Directory holding the synced `Registry` (`<data_dir>/registry`).
    pub fn registry_dir(&self) -> PathBuf {
        self.data_dir.join("registry")
    }

    /// Directory holding user configuration (`<config_dir>`).
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Load all synced `Profile` definitions strictly, returning `Ok(Vec::new())` if
    /// `registry/remotes.json` does not exist yet.
    ///
    /// # Errors
    /// Returns an error string if the registry index or any synced `profile.toml` is unreadable or invalid.
    pub fn load_profiles(&self) -> Result<Vec<(RemoteIndexItem, Profile)>, String> {
        let cache = self.registry_dir();
        let bytes = match std::fs::read(cache.join("registry/remotes.json")) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(format!("read registry: {err}")),
        };
        let index = RemotesIndex::from_json(&bytes)
            .map_err(|e| format!("cached registry: {e}. Run vremote profile sync"))?;
        index
            .items
            .into_iter()
            .map(|item| {
                let path = cache.join(item.resource_dir()).join("profile.toml");
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                let profile = item
                    .parse_profile(&text)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                Ok((item, profile))
            })
            .collect()
    }

    /// Load all valid synced `Profile` definitions, collecting non-fatal warnings for corrupt items.
    pub fn load_profiles_lenient(&self) -> (Vec<Profile>, Vec<String>) {
        let cache = self.registry_dir();
        let index_path = cache.join("registry/remotes.json");
        let mut profiles = Vec::new();
        let mut warnings = Vec::new();

        let index = match std::fs::read(&index_path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| RemotesIndex::from_json(&bytes).map_err(|e| e.to_string()))
        {
            Ok(index) => index,
            Err(err) => {
                warnings.push(format!(
                    "Cannot load registry ({}): {err}. Run vremote profile sync",
                    index_path.display()
                ));
                return (profiles, warnings);
            }
        };

        for item in index.items {
            let path = cache.join(item.resource_dir()).join("profile.toml");
            match std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| item.parse_profile(&text).map_err(|e| e.to_string()))
            {
                Ok(profile) => profiles.push(profile),
                Err(err) => warnings.push(format!(
                    "Ignoring invalid synced profile ({}): {err}",
                    path.display()
                )),
            }
        }
        (profiles, warnings)
    }

    /// Read the synced `Layout SVG` source for a `RemoteIndexItem`, if present.
    pub fn load_layout_svg(&self, item: &RemoteIndexItem) -> Option<String> {
        let path = self
            .registry_dir()
            .join(item.resource_dir())
            .join("layout.svg");
        std::fs::read_to_string(path).ok()
    }

    /// Load the merged `Registry` + user-local i18n catalog (`en_US` -> `locale` -> user override).
    pub fn load_i18n_catalog(&self, locale: Option<&str>) -> I18nCatalog {
        let mut catalog = I18nCatalog::new();
        let cache_i18n = self.registry_dir().join("i18n");
        let user_i18n = self.config_dir.join("i18n");

        merge_if_exists(&mut catalog, &cache_i18n.join("en_US.json"));
        merge_if_exists(&mut catalog, &user_i18n.join("en_US.json"));

        if let Some(loc) = locale {
            if loc != "en_US" {
                merge_if_exists(&mut catalog, &cache_i18n.join(format!("{loc}.json")));
            }
            merge_if_exists(&mut catalog, &user_i18n.join(format!("{loc}.json")));
        }
        catalog
    }

    /// Resolve the canonical path for an `Instance`'s `User Override` file.
    pub fn instance_override_path(&self, instance_id: &str) -> PathBuf {
        let stem = InstanceId::sanitize_id(instance_id);
        self.config_dir
            .join("instances")
            .join(format!("{stem}.toml"))
    }

    /// Load a per-`Instance` `User Override`, returning `InstanceOverride::default()` if absent.
    ///
    /// # Errors
    /// Returns an error string if the file exists but cannot be read or parsed as TOML.
    pub fn load_instance_override(&self, instance_id: &str) -> Result<InstanceOverride, String> {
        let path = self.instance_override_path(instance_id);
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| format!("invalid settings {}: {}", path.display(), e.message())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Ok(InstanceOverride::default())
            }
            Err(err) => Err(format!("read {}: {err}", path.display())),
        }
    }

    /// Atomically load, mutate, and persist a per-`Instance` `User Override`.
    /// Never overwrites an existing malformed TOML file.
    ///
    /// # Errors
    /// Returns an error string if the existing file is malformed or filesystem writes fail.
    pub fn update_instance_override(
        &self,
        instance_id: &str,
        update: impl FnOnce(&mut InstanceOverride),
    ) -> Result<InstanceOverride, String> {
        let path = self.instance_override_path(instance_id);
        let mut ov = self.load_instance_override(instance_id)?;
        update(&mut ov);

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
        }
        let body = toml::to_string_pretty(&ov).map_err(|e| format!("serialize override: {e}"))?;
        let tmp_path = path.with_extension(format!("toml.tmp.{}", std::process::id()));
        std::fs::write(&tmp_path, body)
            .map_err(|e| format!("write {}: {e}", tmp_path.display()))?;
        std::fs::rename(&tmp_path, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("replace {}: {e}", path.display())
        })?;
        Ok(ov)
    }
}

/// Detect the active normalized POSIX locale (`LC_ALL`, `LC_MESSAGES`, `LANG`).
pub fn detect_system_locale() -> Option<String> {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var)
            && let Some(norm) = normalize_locale(&val)
        {
            return Some(norm);
        }
    }
    None
}

fn xdg_subdir(env_var: &str, home_fallback: &str) -> PathBuf {
    if let Ok(xdg) = std::env::var(env_var)
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("vremote");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(home_fallback).join("vremote")
}

fn merge_if_exists(catalog: &mut I18nCatalog, path: &Path) {
    if let Ok(text) = std::fs::read_to_string(path) {
        let _ = catalog.merge_json_str(&text);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::profile::{Action, Binding, GestureKind};

    struct TestRoot {
        dir: PathBuf,
    }

    impl TestRoot {
        fn new(label: &str) -> Result<Self, String> {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "vremote-core-store-{label}-{}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            Ok(Self { dir })
        }

        fn store(&self) -> LocalStore {
            LocalStore::new(self.dir.join("data"), self.dir.join("config"))
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn instance_override_roundtrip_preserves_fields_and_rejects_malformed() -> Result<(), String> {
        let root = TestRoot::new("override")?;
        let store = root.store();
        let id = "bluetooth:2717:32b8:aa:bb:cc";

        // Absent file yields default.
        assert_eq!(
            store.load_instance_override(id)?,
            InstanceOverride::default()
        );

        // Persist gain + profile + bindings atomically.
        store.update_instance_override(id, |ov| {
            ov.gain_db = Some(4.5);
            ov.profile_override = Some("remote.xiaomi.rc001_ms".into());
            ov.bindings = Some(vec![Binding {
                on: "menu".into(),
                gesture: GestureKind::Tap,
                action: Action::Key {
                    keys: vec!["KEY_RIGHTSHIFT".into()],
                },
            }]);
        })?;

        // Resetting bindings preserves gain and profile_override.
        store.update_instance_override(id, |ov| ov.bindings = None)?;
        let loaded = store.load_instance_override(id)?;
        assert_eq!(loaded.gain_db, Some(4.5));
        assert_eq!(
            loaded.profile_override.as_deref(),
            Some("remote.xiaomi.rc001_ms")
        );
        assert_eq!(loaded.bindings, None);

        // Malformed file is never overwritten.
        let path = store.instance_override_path(id);
        std::fs::write(&path, "not valid toml = [").map_err(|e| e.to_string())?;
        assert!(
            store
                .update_instance_override(id, |ov| ov.gain_db = Some(0.0))
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(&path).map_err(|e| e.to_string())?,
            "not valid toml = ["
        );
        Ok(())
    }

    #[test]
    fn i18n_catalog_merges_registry_and_user_overrides() -> Result<(), String> {
        let root = TestRoot::new("i18n")?;
        let store = root.store();

        let reg_i18n = store.registry_dir().join("i18n");
        let user_i18n = store.config_dir().join("i18n");
        std::fs::create_dir_all(&reg_i18n).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&user_i18n).map_err(|e| e.to_string())?;

        std::fs::write(
            reg_i18n.join("en_US.json"),
            r#"{"remote.a.title":"Remote A","remote.button.ok":"OK"}"#,
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(
            reg_i18n.join("zh_CN.json"),
            r#"{"remote.a.title":"遥控器 A"}"#,
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(
            user_i18n.join("zh_CN.json"),
            r#"{"remote.button.ok":"确认"}"#,
        )
        .map_err(|e| e.to_string())?;

        let catalog = store.load_i18n_catalog(Some("zh_CN"));
        assert_eq!(catalog.remote_title("remote.a"), "遥控器 A");
        assert_eq!(catalog.button_label("remote.a", "ok"), "确认");
        Ok(())
    }
}
