//! Command-line tool for syncing profiles from `vinput-registry`, generating
//! `udev` rules, inspecting remote instances, and controlling the daemon.

fn main() {
    println!(
        "vremote CLI (schema v{})",
        vremote_core::PROFILE_SCHEMA_VERSION,
    );
}
