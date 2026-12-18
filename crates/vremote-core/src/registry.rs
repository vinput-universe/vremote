//! Remote registry metadata and cross-checks shared by all consumers.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::profile::Profile;
use crate::{ConfigSchemaVersion, CoreError};

/// Top-level `registry/remotes.json` index document.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemotesIndex {
    pub version: u32,
    pub items: Vec<RemoteIndexItem>,
}

/// Single remote entry in `registry/remotes.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteIndexItem {
    pub id: String,
    pub short_id: String,
    pub profile_urls: Vec<String>,
    pub profile_sha256: String,
    pub layout_urls: Vec<String>,
    pub layout_sha256: String,
    pub readme_url: String,
    pub version: String,
    pub schema_version: ConfigSchemaVersion,
}

impl RemotesIndex {
    /// Validate every entry before using any part of the index.
    ///
    /// # Errors
    /// Returns an error for incompatible schemas, invalid paths or duplicate IDs.
    pub fn from_json(bytes: &[u8]) -> Result<Self, CoreError> {
        let index: Self = serde_json::from_slice(bytes)?;
        let mut ids = HashSet::new();
        for item in &index.items {
            let parts: Vec<_> = item.id.split('.').collect();
            if parts.len() != 3
                || parts[0] != "remote"
                || parts.iter().any(|part| {
                    part.is_empty()
                        || !part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                })
                || !ids.insert(&item.id)
            {
                return Err(CoreError::InvalidProfile {
                    profile_id: item.id.clone(),
                    reason: "invalid or duplicate registry ID".into(),
                });
            }
        }
        Ok(index)
    }
}

impl RemoteIndexItem {
    /// Directory under the registry cache for a validated index entry.
    pub fn resource_dir(&self) -> PathBuf {
        let mut path = PathBuf::from("resources/remotes");
        path.extend(self.id.split('.').skip(1));
        path
    }

    /// Parse the referenced profile using the same exact schema as the index.
    ///
    /// # Errors
    /// Returns an error for invalid profiles or mismatched identifiers.
    pub fn parse_profile(&self, text: &str) -> Result<Profile, CoreError> {
        let profile = Profile::from_toml_str(text)?;
        if profile.meta.id != self.id {
            return Err(CoreError::InvalidProfile {
                profile_id: self.id.clone(),
                reason: format!("unexpected profile ID '{}'", profile.meta.id),
            });
        }
        Ok(profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CONFIG_SCHEMA_VERSION;

    #[test]
    fn resource_revision_is_independent_and_schema_must_match() -> Result<(), CoreError> {
        let mut index = serde_json::json!({"version": 1, "items": [{
            "id": "remote.generic.atvv", "short_id": "generic-atvv",
            "version":"1.1.0", "schema_version": CONFIG_SCHEMA_VERSION,
            "profile_urls": [], "profile_sha256": "", "layout_urls": [], "layout_sha256": "", "readme_url": ""
        }]});
        let parsed = RemotesIndex::from_json(&serde_json::to_vec(&index)?)?;
        assert_eq!(parsed.items[0].version, "1.1.0");
        for bad in [
            serde_json::json!(3),
            serde_json::json!(">= 0.2.0"),
            serde_json::json!("0.3.0"),
        ] {
            index["items"][0]["schema_version"] = bad;
            assert!(RemotesIndex::from_json(&serde_json::to_vec(&index)?).is_err());
        }
        Ok(())
    }
}
