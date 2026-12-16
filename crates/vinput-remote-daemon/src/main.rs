//! Background daemon managing Bluetooth/USB remotes, PipeWire virtual mic,
//! evdev/uinput gesture translation, and the `org.vinput.Remote1` D-Bus service.

mod atvv;
mod baseline;
mod input;
mod pipewire_mic;

use std::sync::Arc;

use tokio::sync::watch;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use crate::baseline::load_baseline_profiles;
use crate::pipewire_mic::VirtualMicHandle;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let profiles = Arc::new(load_baseline_profiles());
    info!(
        profile_count = profiles.len(),
        schema = vinput_remote_core::PROFILE_SCHEMA_VERSION,
        bus = vinput_remote_dbus::BUS_NAME,
        "Starting vinput-remote-daemon"
    );

    let mic_handle = match VirtualMicHandle::spawn("vinput_remote", "vinput Remote Microphone") {
        Ok(h) => h,
        Err(err) => {
            error!("Failed to start PipeWire virtual microphone: {err}");
            std::process::exit(1);
        }
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let ble_task = tokio::spawn(atvv::run_ble_manager(
        Arc::clone(&profiles),
        mic_handle.writer(),
        shutdown_rx.clone(),
    ));

    let input_task = tokio::spawn(input::run_input_manager(Arc::clone(&profiles), shutdown_rx));

    if let Err(err) = tokio::signal::ctrl_c().await {
        error!("Failed to listen for Ctrl+C: {err}");
    }

    info!("Shutting down vinput-remote-daemon...");
    let _ = shutdown_tx.send(true);
    let _ = tokio::join!(ble_task, input_task);
    mic_handle.shutdown();
    info!("vinput-remote-daemon exited cleanly");
}
