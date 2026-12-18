//! Load synced remote profiles from `~/.local/share/vremote/registry/resources/remotes/`.

use std::path::PathBuf;

use tracing::warn;
use vremote_core::profile::Profile;
use vremote_core::registry::RemotesIndex;

/// Load all locally synced remote profiles from the registry cache directory.
pub fn load_baseline_profiles() -> Vec<Profile> {
    let mut profiles = Vec::new();
    let cache = registry_cache_dir();
    let path = cache.join("registry/remotes.json");
    let index = match std::fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| RemotesIndex::from_json(&bytes).map_err(|e| e.to_string()))
    {
        Ok(index) => index,
        Err(err) => {
            warn!(path = %path.display(), "Cannot load registry: {err}. Run vremote profile sync");
            return profiles;
        }
    };
    for item in index.items {
        let path = cache.join(item.resource_dir()).join("profile.toml");
        match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| item.parse_profile(&text).map_err(|e| e.to_string()))
        {
            Ok(profile) => profiles.push(profile),
            Err(err) => warn!(path = %path.display(), "Ignoring invalid synced profile: {err}"),
        }
    }
    profiles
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
