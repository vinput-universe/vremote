//! Clap command definitions for the `vremote` CLI.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

/// Command-line interface for `vremote`.
#[derive(Debug, Parser)]
#[command(
    name = "vremote",
    version,
    about = "Multi-device Linux voice remote manager"
)]
pub struct Cli {
    /// Output machine-readable JSON.
    #[arg(short = 'j', long = "json", global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: TopCommand,
}

#[derive(Debug, Subcommand)]
pub enum TopCommand {
    /// Inspect or control `vremote-daemon`.
    Daemon {
        #[command(subcommand)]
        action: DaemonCommand,
    },
    /// Manage connected physical remote instances.
    Device {
        #[command(subcommand)]
        action: DeviceCommand,
    },
    /// Manage upstream and local device profiles.
    Profile {
        #[command(subcommand)]
        action: ProfileCommand,
    },
    /// Generate or install least-privilege `udev` uaccess rules.
    Udev {
        #[command(subcommand)]
        action: UdevCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Show daemon status, virtual microphone node, and active capture state.
    Status,
    /// Reload profiles, i18n catalogs, and instance overrides.
    Reload,
}

#[derive(Debug, Subcommand)]
pub enum DeviceCommand {
    /// List all discovered remote instances.
    List,
    /// Show details for a single remote instance (omits `<id>` when only one is connected).
    Info {
        /// Instance ID or unique suffix (e.g. `12:2d`).
        id: Option<String>,
    },
    /// Override the profile for a remote instance, or pass `--auto` to restore auto-matching.
    SetProfile {
        /// Target profile ID (omit when using `--auto`).
        profile: Option<String>,
        /// Restore automatic hardware matching.
        #[arg(long)]
        auto: bool,
        /// Instance ID or unique suffix (optional when only one remote exists).
        #[arg(long)]
        id: Option<String>,
    },
    /// Adjust per-instance microphone gain in dB.
    SetGain {
        /// Gain in dB (e.g. `3.0` or `-2.5`).
        #[arg(allow_hyphen_values = true)]
        gain_db: f64,
        /// Instance ID or unique suffix (optional when only one remote exists).
        #[arg(long)]
        id: Option<String>,
    },
    /// Manually start or stop microphone capture for a remote instance.
    Mic {
        action: MicAction,
        /// Instance ID or unique suffix (optional when only one remote exists).
        id: Option<String>,
    },
    /// Enter interactive button learn mode and print raw `evdev` keycodes until Ctrl+C.
    Learn {
        /// Instance ID or unique suffix (optional when only one remote exists).
        id: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MicAction {
    Start,
    Stop,
}

#[derive(Debug, Subcommand)]
pub enum ProfileCommand {
    /// List locally synced remote profiles.
    List,
    /// Sync profiles, SVG layouts, and i18n catalogs from `vinput-registry`.
    Sync,
    /// Show details for a single profile by `id` or `short_id`.
    Info {
        /// Profile `id` (e.g. `remote.xiaomi.rc001_ms`) or `short_id` (e.g. `xiaomi-rc001-ms`).
        query: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum UdevCommand {
    /// Generate `99-vremote.rules` from all whitelisted local profiles.
    Generate {
        /// Write output to file instead of stdout.
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
    },
    /// Write or print instructions to install `/etc/udev/rules.d/99-vremote.rules`.
    Install,
}
