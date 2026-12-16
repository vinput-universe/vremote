//! Structured error types for `vinput-remote-core`.

use thiserror::Error;

/// Unified error type returned by `vinput-remote-core` operations.
#[derive(Debug, Error)]
pub enum CoreError {
    /// Unsupported `profile.toml` schema version.
    #[error("unsupported profile schema version {found} (expected {expected})")]
    UnsupportedSchemaVersion { found: u32, expected: u32 },

    /// TOML deserialization failure.
    #[error("failed to parse TOML profile: {0}")]
    TomlParse(#[from] toml::de::Error),

    /// JSON deserialization failure (i18n dictionaries or registry index).
    #[error("failed to parse JSON document: {0}")]
    JsonParse(#[from] serde_json::Error),

    /// Profile validation error (duplicate button IDs, unknown button refs, etc.).
    #[error("invalid profile '{profile_id}': {reason}")]
    InvalidProfile { profile_id: String, reason: String },

    /// Audio frame is malformed or truncated.
    #[error("malformed audio packet: {0}")]
    MalformedAudioPacket(&'static str),
}
