//! One schema for the remote index entries, hardware profiles and instance overrides.

use serde::{Deserialize, Serialize};

use crate::CoreError;

/// First vremote release using this configuration format. Change only with the format.
pub const CONFIG_SCHEMA_VERSION: &str = "0.2.0";

/// The current schema, checked on input for registry entries and device profiles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ConfigSchemaVersion;

impl ConfigSchemaVersion {
    pub(crate) fn for_instance<'de, D: serde::Deserializer<'de>>(
        input: D,
    ) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(input)?;
        Ok(Self)
    }
}

impl TryFrom<String> for ConfigSchemaVersion {
    type Error = CoreError;

    fn try_from(found: String) -> Result<Self, Self::Error> {
        if found == CONFIG_SCHEMA_VERSION {
            Ok(Self)
        } else {
            Err(CoreError::UnsupportedSchemaVersion {
                found,
                expected: CONFIG_SCHEMA_VERSION,
            })
        }
    }
}

impl From<ConfigSchemaVersion> for String {
    fn from(_: ConfigSchemaVersion) -> Self {
        CONFIG_SCHEMA_VERSION.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::InstanceOverride;

    #[test]
    fn new_overrides_round_trip_with_an_explicit_version() -> Result<(), Box<dyn std::error::Error>>
    {
        let settings = InstanceOverride {
            gain_db: Some(4.0),
            ..Default::default()
        };
        let text = toml::to_string(&settings)?;
        assert!(text.contains(&format!("schema_version = \"{CONFIG_SCHEMA_VERSION}\"")));
        assert_eq!(toml::from_str::<InstanceOverride>(&text)?, settings);
        Ok(())
    }

    #[test]
    fn instance_version_is_informational() -> Result<(), toml::de::Error> {
        for version in [
            "",
            "schema_version = 3",
            "schema_version = '0.1.0'",
            "schema_version = '0.3.0'",
        ] {
            let settings: InstanceOverride = toml::from_str(&format!("{version}\ngain_db = 4.0"))?;
            assert_eq!(settings.gain_db, Some(4.0));
        }
        Ok(())
    }
}
