//! Structured error types for `vremote-core`.

use thiserror::Error;

/// Unified error type returned by `vremote-core` operations.
#[derive(Debug, Error)]
pub enum CoreError {
    /// Unsupported configuration schema version.
    #[error("unsupported configuration schema version {found} (expected {expected})")]
    UnsupportedSchemaVersion {
        found: String,
        expected: &'static str,
    },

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

    /// Voice protocol transport is not yet implemented.
    #[error("unsupported voice protocol transport: {0}")]
    UnsupportedProtocol(&'static str),

    /// Host-initiated microphone control rejected by the active protocol or interaction model.
    #[error("voice control rejected: {0}")]
    VoiceControlRejected(String),
}
