//! Command-line tool for syncing profiles from `vinput-registry`, generating
//! `udev` rules, inspecting remote instances, and controlling the daemon.

fn main() {
    println!(
        "vinput-remote CLI (schema v{})",
        vinput_remote_core::PROFILE_SCHEMA_VERSION,
    );
}
