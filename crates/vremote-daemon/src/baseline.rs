//! Load synced remote profiles from `~/.local/share/vremote/registry/resources/remotes/`.

use std::path::PathBuf;

use tracing::{info, warn};
use vremote_core::profile::Profile;

/// Load all locally synced remote profiles from the registry cache directory.
pub fn load_baseline_profiles() -> Vec<Profile> {
    let mut profiles = Vec::new();
    let remotes_root = registry_cache_dir().join("resources/remotes");

    let Ok(vendors) = std::fs::read_dir(&remotes_root) else {
        warn!(
            path = %remotes_root.display(),
            "No synced remote profiles found; run `vremote profile sync` to download upstream profiles"
        );
        return profiles;
    };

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
                        profiles.push(p);
                    }
                    Err(err) => {
                        warn!(path = %path.display(), "Ignoring invalid synced profile: {err}");
                    }
                }
            }
        }
    }

    if profiles.is_empty() {
        warn!(
            path = %remotes_root.display(),
            "Registry cache contains 0 valid profiles; run `vremote profile sync`"
        );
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
