//! Command-line tool (`vremote`) for syncing profiles from `vinput-registry`,
//! generating `udev` rules, inspecting remote instances, and controlling `vremote-daemon`.

mod cli;
mod commands;
mod registry;

use clap::Parser;

use crate::cli::Cli;

#[tokio::main]
async fn main() {
    let parsed = Cli::parse();
    if let Err(err) = commands::run(parsed.command, parsed.json).await {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}
