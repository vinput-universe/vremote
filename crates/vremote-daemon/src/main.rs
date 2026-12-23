//! Background daemon managing Bluetooth/USB remotes, PipeWire virtual mic,
//! evdev/uinput gesture translation, and the `org.vremote.Daemon` D-Bus service.

mod async_fd;
mod atvv;
mod dbus_server;
mod input;
mod pipewire_mic;
mod state;
mod voice_session;

use std::sync::Arc;

use tokio::sync::watch;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use vremote_core::store::LocalStore;

use crate::pipewire_mic::VirtualMicHandle;
use crate::state::DaemonState;

const PIPEWIRE_NODE_NAME: &str = "vremote";

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let store = LocalStore::from_xdg();
    let (loaded_profiles, load_warnings) = store.load_profiles_lenient();
    for msg in load_warnings {
        warn!("{msg}");
    }
    let profiles = Arc::new(loaded_profiles);
    let daemon_state = Arc::new(DaemonState::with_store(
        env!("CARGO_PKG_VERSION"),
        PIPEWIRE_NODE_NAME,
        store,
    ));

    info!(
        profile_count = profiles.len(),
        schema = vremote_core::CONFIG_SCHEMA_VERSION,
        bus = vremote_dbus::BUS_NAME,
        "Starting vremote-daemon"
    );

    let mic_handle = match VirtualMicHandle::spawn(PIPEWIRE_NODE_NAME, "Vremote Virtual Microphone")
    {
        Ok(h) => h,
        Err(err) => {
            error!("Failed to start PipeWire virtual microphone: {err}");
            std::process::exit(1);
        }
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let dbus_task = tokio::spawn(dbus_server::run_dbus_server(
        Arc::clone(&daemon_state),
        shutdown_rx.clone(),
    ));

    let ble_task = tokio::spawn(atvv::run_ble_manager(
        Arc::clone(&profiles),
        mic_handle.writer(),
        Arc::clone(&daemon_state),
        shutdown_rx.clone(),
    ));

    let input_task = tokio::spawn(input::run_input_manager(
        Arc::clone(&profiles),
        Arc::clone(&daemon_state),
        shutdown_rx,
    ));

    if let Err(err) = tokio::signal::ctrl_c().await {
        error!("Failed to listen for Ctrl+C: {err}");
    }

    info!("Shutting down vremote-daemon...");
    let _ = shutdown_tx.send(true);
    let _ = tokio::join!(dbus_task, ble_task, input_task);
    mic_handle.shutdown();
    info!("vremote-daemon exited cleanly");
}
