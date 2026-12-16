//! Local registry cache management and 3-mirror HTTPS sync from `vinput-registry`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vremote_core::i18n::{I18nCatalog, normalize_locale};
use vremote_core::profile::Profile;

const MIRROR_PREFIXES: &[&str] = &[
    "https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/",
    "https://gh-proxy.com/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/",
    "https://ghfast.top/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/",
];

/// Top-level `registry/remotes.json` index document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemotesIndex {
    pub version: u32,
    pub items: Vec<RemoteIndexItem>,
}

/// Single remote entry in `registry/remotes.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteIndexItem {
    pub id: String,
    pub short_id: String,
    pub profile_urls: Vec<String>,
    pub profile_sha256: String,
    pub layout_urls: Vec<String>,
    pub layout_sha256: String,
    pub readme_url: String,
    pub version: String,
    pub vremote_version: String,
}

/// Summary of a completed `vremote profile sync` operation.
#[derive(Debug, Clone, Serialize)]
pub struct SyncReport {
    pub registry_dir: String,
    pub synced_remotes: Vec<String>,
    pub synced_locales: Vec<String>,
}

/// Resolve `~/.local/share/vremote/registry` (honoring `XDG_DATA_HOME`).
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

/// Resolve `~/.config/vremote` (honoring `XDG_CONFIG_HOME`).
pub fn user_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("vremote");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config").join("vremote")
}

/// Sync `registry/remotes.json`, `i18n/{en_US,zh_CN}.json`, and all remote assets
/// from `vinput-universe/vinput-registry` with 3-mirror fallback and SHA-256 verification.
///
/// # Errors
/// Returns an error string if network download, SHA-256 verification, or filesystem write fails.
pub async fn sync_registry() -> Result<SyncReport, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent(concat!("vremote/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))?;

    let cache_dir = registry_cache_dir();
    let index_urls = mirror_urls("registry/remotes.json");
    let index_bytes = fetch_with_fallback(&client, &index_urls).await?;
    let index: RemotesIndex = serde_json::from_slice(&index_bytes)
        .map_err(|e| format!("invalid registry/remotes.json: {e}"))?;

    write_file_atomic(&cache_dir.join("registry/remotes.json"), &index_bytes)?;

    let mut synced_locales = Vec::new();
    for locale in ["en_US", "zh_CN"] {
        let rel = format!("i18n/{locale}.json");
        let urls = mirror_urls(&rel);
        let bytes = fetch_with_fallback(&client, &urls).await?;
        write_file_atomic(&cache_dir.join(&rel), &bytes)?;
        synced_locales.push(locale.to_owned());
    }

    let mut synced_remotes = Vec::new();
    for item in &index.items {
        sync_remote_item(&client, &cache_dir, item).await?;
        synced_remotes.push(item.id.clone());
    }

    Ok(SyncReport {
        registry_dir: cache_dir.display().to_string(),
        synced_remotes,
        synced_locales,
    })
}

async fn sync_remote_item(
    client: &reqwest::Client,
    cache_dir: &Path,
    item: &RemoteIndexItem,
) -> Result<(), String> {
    let rel_dir = remote_rel_dir(&item.id)?;

    let profile_bytes = fetch_with_fallback(client, &item.profile_urls).await?;
    verify_sha256(
        &item.id,
        "profile.toml",
        &profile_bytes,
        &item.profile_sha256,
    )?;
    let profile_text = std::str::from_utf8(&profile_bytes)
        .map_err(|e| format!("[{}] profile.toml is not UTF-8: {e}", item.id))?;
    Profile::from_toml_str(profile_text)
        .map_err(|e| format!("[{}] invalid profile.toml: {e}", item.id))?;

    let layout_bytes = fetch_with_fallback(client, &item.layout_urls).await?;
    verify_sha256(&item.id, "layout.svg", &layout_bytes, &item.layout_sha256)?;

    let base = cache_dir.join("resources/remotes").join(rel_dir);
    write_file_atomic(&base.join("profile.toml"), &profile_bytes)?;
    write_file_atomic(&base.join("layout.svg"), &layout_bytes)?;
    Ok(())
}

/// Load all cached profiles from `~/.local/share/vremote/registry`.
pub fn load_local_profiles() -> Vec<(RemoteIndexItem, Profile)> {
    let cache_dir = registry_cache_dir();
    let index_path = cache_dir.join("registry/remotes.json");
    let Ok(raw_index) = std::fs::read_to_string(&index_path) else {
        return Vec::new();
    };
    let Ok(index) = serde_json::from_str::<RemotesIndex>(&raw_index) else {
        return Vec::new();
    };

    let mut loaded = Vec::new();
    for item in index.items {
        let Ok(rel_dir) = remote_rel_dir(&item.id) else {
            continue;
        };
        let profile_path = cache_dir
            .join("resources/remotes")
            .join(rel_dir)
            .join("profile.toml");
        if let Ok(text) = std::fs::read_to_string(&profile_path)
            && let Ok(profile) = Profile::from_toml_str(&text)
        {
            loaded.push((item, profile));
        }
    }
    loaded
}

/// Load the merged i18n catalog (`en_US` -> system locale -> user local override).
pub fn load_i18n_catalog() -> I18nCatalog {
    let mut catalog = I18nCatalog::new();
    let cache_i18n = registry_cache_dir().join("i18n");
    let user_i18n = user_config_dir().join("i18n");

    merge_if_exists(&mut catalog, &cache_i18n.join("en_US.json"));

    let locale = detect_system_locale();
    if let Some(loc) = locale.as_deref() {
        if loc != "en_US" {
            merge_if_exists(&mut catalog, &cache_i18n.join(format!("{loc}.json")));
        }
        merge_if_exists(&mut catalog, &user_i18n.join(format!("{loc}.json")));
    }

    catalog
}

fn detect_system_locale() -> Option<String> {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var)
            && let Some(norm) = normalize_locale(&val)
        {
            return Some(norm);
        }
    }
    None
}

fn merge_if_exists(catalog: &mut I18nCatalog, path: &Path) {
    if let Ok(text) = std::fs::read_to_string(path) {
        let _ = catalog.merge_json_str(&text);
    }
}

fn mirror_urls(rel_path: &str) -> Vec<String> {
    MIRROR_PREFIXES
        .iter()
        .map(|prefix| format!("{prefix}{rel_path}"))
        .collect()
}

async fn fetch_with_fallback(client: &reqwest::Client, urls: &[String]) -> Result<Vec<u8>, String> {
    let mut last_err = String::from("no download URLs provided");
    for url in urls {
        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) => return Ok(bytes.to_vec()),
                Err(err) => last_err = format!("{url}: read body failed: {err}"),
            },
            Ok(resp) => last_err = format!("{url}: HTTP {}", resp.status()),
            Err(err) => last_err = format!("{url}: {err}"),
        }
    }
    Err(format!("all mirrors failed ({last_err})"))
}

fn verify_sha256(item_id: &str, name: &str, bytes: &[u8], expected: &str) -> Result<(), String> {
    let actual = hex::encode(Sha256::digest(bytes));
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(format!(
            "[{item_id}] {name} sha256 mismatch: expected {expected}, got {actual}"
        ))
    }
}

fn remote_rel_dir(item_id: &str) -> Result<PathBuf, String> {
    let parts: Vec<&str> = item_id.split('.').collect();
    if parts.len() < 3 || parts[0] != "remote" {
        return Err(format!("invalid remote id '{item_id}'"));
    }
    let mut path = PathBuf::new();
    for seg in &parts[1..] {
        path.push(seg);
    }
    Ok(path)
}

fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    let tmp = dest.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, dest).map_err(|e| {
        format!(
            "failed to rename {} -> {}: {e}",
            tmp.display(),
            dest.display()
        )
    })?;
    Ok(())
}
