//! Local registry cache management and 3-mirror HTTPS sync from `vinput-registry`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::Serialize;
use sha2::{Digest, Sha256};
use vremote_core::i18n::{I18nCatalog, normalize_locale};
use vremote_core::profile::Profile;
use vremote_core::registry::{RemoteIndexItem, RemotesIndex};

const MIRROR_PREFIXES: &[&str] = &[
    "https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/",
    "https://gh-proxy.com/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/",
    "https://ghfast.top/https://raw.githubusercontent.com/vinput-universe/vinput-registry/main/",
];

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
    let index = RemotesIndex::from_json(&index_bytes)
        .map_err(|e| format!("invalid registry/remotes.json: {e}"))?;
    let parent = cache_dir.parent().ok_or("missing registry parent")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("create registry parent: {e}"))?;
    let stage = tempfile::tempdir_in(parent).map_err(|e| format!("stage registry: {e}"))?;
    let staged = stage.path().join("registry");
    write_file(&staged.join("registry/remotes.json"), &index_bytes)?;

    let mut synced_locales = Vec::new();
    for locale in ["en_US", "zh_CN"] {
        let rel = format!("i18n/{locale}.json");
        let urls = mirror_urls(&rel);
        let bytes = fetch_with_fallback(&client, &urls).await?;
        I18nCatalog::new()
            .merge_json_str(std::str::from_utf8(&bytes).map_err(|e| format!("{rel}: {e}"))?)
            .map_err(|e| format!("{rel}: {e}"))?;
        write_file(&staged.join(&rel), &bytes)?;
        synced_locales.push(locale.to_owned());
    }

    let mut synced_remotes = Vec::new();
    for item in &index.items {
        sync_remote_item(&client, &staged, item).await?;
        synced_remotes.push(item.id.clone());
    }

    publish_registry(&staged, &cache_dir)?;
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
    let profile_bytes = fetch_with_fallback(client, &item.profile_urls).await?;
    verify_sha256(
        &item.id,
        "profile.toml",
        &profile_bytes,
        &item.profile_sha256,
    )?;
    let profile_text = std::str::from_utf8(&profile_bytes)
        .map_err(|e| format!("[{}] profile.toml is not UTF-8: {e}", item.id))?;
    item.parse_profile(profile_text)
        .map_err(|e| format!("[{}] invalid profile.toml: {e}", item.id))?;

    let layout_bytes = fetch_with_fallback(client, &item.layout_urls).await?;
    verify_sha256(&item.id, "layout.svg", &layout_bytes, &item.layout_sha256)?;

    let base = cache_dir.join(item.resource_dir());
    write_file(&base.join("profile.toml"), &profile_bytes)?;
    write_file(&base.join("layout.svg"), &layout_bytes)?;
    Ok(())
}

/// Load all cached profiles from `~/.local/share/vremote/registry`.
pub fn load_local_profiles() -> Result<Vec<(RemoteIndexItem, Profile)>, String> {
    let cache = registry_cache_dir();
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
            let text =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let profile = item
                .parse_profile(&text)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            Ok((item, profile))
        })
        .collect()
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

fn write_file(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    std::fs::write(dest, bytes).map_err(|e| format!("write {}: {e}", dest.display()))
}

// Both directories are on the same filesystem. The staging guard removes the
// previous cache after exchange, or the incomplete download on failure.
fn publish_registry(staged: &Path, live: &Path) -> Result<(), String> {
    let flags = if live.is_dir() {
        RenameFlags::EXCHANGE
    } else {
        RenameFlags::NOREPLACE
    };
    renameat_with(CWD, staged, CWD, live, flags)
        .map_err(|e| format!("publish registry {}: {e}", live.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_replaces_the_complete_cache_or_preserves_it_on_error() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let live = root.path().join("live");
        let staged = root.path().join("staged");
        write_file(&staged.join("previous"), b"old")?;
        publish_registry(&staged, &live)?;
        assert!(publish_registry(&staged, &live).is_err());
        assert!(live.join("previous").exists());
        write_file(&staged.join("current"), b"new")?;
        publish_registry(&staged, &live)?;
        assert!(live.join("current").exists());
        assert!(!live.join("previous").exists());
        assert!(staged.join("previous").exists());
        Ok(())
    }
}
