//! Core domain types, profile schema, i18n resolution, gesture state machine,
//! audio codecs (e.g. ATVV IMA-ADPCM), and udev rule generation.

pub mod audio;
pub mod error;
pub mod gesture;
pub mod i18n;
pub mod profile;
pub mod protocol;
pub mod registry;
mod schema;
pub mod store;
pub mod udev;

pub use error::CoreError;

pub use schema::{CONFIG_SCHEMA_VERSION, ConfigSchemaVersion};
