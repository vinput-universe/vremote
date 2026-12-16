//! Core domain types, profile schema, i18n resolution, gesture state machine,
//! audio codecs (e.g. ATVV IMA-ADPCM), and udev rule generation.

pub mod audio;
pub mod error;
pub mod gesture;
pub mod i18n;
pub mod profile;
pub mod udev;

pub use error::CoreError;

/// Current supported `profile.toml` schema version.
pub const PROFILE_SCHEMA_VERSION: u32 = 3;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_version_is_v3() {
        assert_eq!(PROFILE_SCHEMA_VERSION, 3);
    }
}
