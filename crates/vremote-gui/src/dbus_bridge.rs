//! Background Tokio thread bridging `org.vremote.Daemon` Session D-Bus events
//! and commands with the GPUI main thread.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::mpsc as tokio_mpsc;
use vremote_core::profile::{Action, Binding, GestureKind};
use vremote_dbus::{ButtonEventPayload, DaemonStatus, RemoteInstanceInfo, VremoteDaemonProxy};
use zbus::Connection;

/// Events pushed from D-Bus to the GPUI view.
#[derive(Debug, Clone)]
pub enum GuiBackendEvent {
    Snapshot {
        status: DaemonStatus,
        instances: Vec<RemoteInstanceInfo>,
    },
    BindingOverrides {
        instance_id: String,
        bindings: Vec<Binding>,
    },
    Disconnected,
    InstanceChanged(RemoteInstanceInfo),
    ButtonEvent(ButtonEventPayload),
    AudioLevel {
        active: bool,
        rms_db: f64,
    },
    VinputSyncChanged(bool),
    RegistrySynced,
}

/// Commands sent from GPUI user interactions to `org.vremote.Daemon`.
#[derive(Debug, Clone)]
pub enum GuiCommand {
    InstanceGain {
        instance_id: String,
        gain_db: f64,
    },
    VinputSync(bool),
    SetBinding {
        instance_id: String,
        target: String,
        gesture: GestureKind,
        action: Action,
    },
    ResetBindings {
        instance_id: String,
    },
    SetProfile {
        instance_id: String,
        profile_id: String,
    },
    SyncRegistry,
}

/// Handle held by the GPUI root view to poll backend events and dispatch commands.
pub struct DbusBridge {
    pub events_rx: mpsc::Receiver<GuiBackendEvent>,
    cmd_tx: tokio_mpsc::UnboundedSender<GuiCommand>,
}

impl std::fmt::Debug for DbusBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbusBridge").finish_non_exhaustive()
    }
}

impl DbusBridge {
    /// Spawn the background D-Bus Tokio runtime thread.
    pub fn spawn() -> Self {
        let (events_tx, events_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();

        let _ = thread::Builder::new()
            .name("vremote-gui-dbus".into())
            .spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    rt.block_on(run_dbus_loop(events_tx, cmd_rx));
                }
            });

        Self { events_rx, cmd_tx }
    }

    /// Send an asynchronous command to `vremote-daemon`.
    pub fn send(&self, cmd: GuiCommand) {
        let _ = self.cmd_tx.send(cmd);
    }
}

async fn run_dbus_loop(
    events_tx: mpsc::Sender<GuiBackendEvent>,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<GuiCommand>,
) {
    loop {
        if let Ok(conn) = Connection::session().await
            && let Ok(proxy) = VremoteDaemonProxy::new(&conn).await
            && let (Ok(status), Ok(instances)) =
                (proxy.get_status().await, proxy.list_instances().await)
        {
            let instance_ids: Vec<String> =
                instances.iter().map(|i| i.instance_id.clone()).collect();
            let _ = events_tx.send(GuiBackendEvent::Snapshot { status, instances });
            for instance_id in instance_ids {
                if let Ok(json) = proxy.get_instance_bindings(&instance_id).await
                    && let Ok(bindings) = serde_json::from_str::<Vec<Binding>>(&json)
                {
                    let _ = events_tx.send(GuiBackendEvent::BindingOverrides {
                        instance_id,
                        bindings,
                    });
                }
            }
            pump_connected_session(&proxy, &events_tx, &mut cmd_rx).await;
            let _ = events_tx.send(GuiBackendEvent::Disconnected);
        } else {
            let _ = events_tx.send(GuiBackendEvent::Disconnected);
        }

        tokio::select! {
            _ = cmd_rx.recv() => {}
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

async fn pump_connected_session(
    proxy: &VremoteDaemonProxy<'_>,
    events_tx: &mpsc::Sender<GuiBackendEvent>,
    cmd_rx: &mut tokio_mpsc::UnboundedReceiver<GuiCommand>,
) {
    let Ok(mut inst_stream) = proxy.receive_instance_changed().await else {
        return;
    };
    let Ok(mut btn_stream) = proxy.receive_button_event().await else {
        return;
    };
    let Ok(mut audio_stream) = proxy.receive_audio_level().await else {
        return;
    };
    let Ok(mut sync_stream) = proxy.receive_vinput_sync_changed().await else {
        return;
    };

    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else { return };
                execute_gui_command(proxy, events_tx, cmd).await;
            }
            maybe_sig = inst_stream.next() => {
                let Some(sig) = maybe_sig else { return };
                if let Ok(args) = sig.args() {
                    let _ = events_tx.send(GuiBackendEvent::InstanceChanged(args.info));
                }
            }
            maybe_sig = btn_stream.next() => {
                let Some(sig) = maybe_sig else { return };
                if let Ok(args) = sig.args() {
                    let _ = events_tx.send(GuiBackendEvent::ButtonEvent(args.event));
                }
            }
            maybe_sig = audio_stream.next() => {
                let Some(sig) = maybe_sig else { return };
                if let Ok(args) = sig.args() {
                    let _ = events_tx.send(GuiBackendEvent::AudioLevel {
                        active: args.active,
                        rms_db: args.rms_db,
                    });
                }
            }
            maybe_sig = sync_stream.next() => {
                let Some(sig) = maybe_sig else { return };
                if let Ok(args) = sig.args() {
                    let _ = events_tx.send(GuiBackendEvent::VinputSyncChanged(args.enabled));
                }
            }
        }
    }
}

async fn execute_gui_command(
    proxy: &VremoteDaemonProxy<'_>,
    events_tx: &mpsc::Sender<GuiBackendEvent>,
    cmd: GuiCommand,
) {
    match cmd {
        GuiCommand::InstanceGain {
            instance_id,
            gain_db,
        } => {
            let _ = proxy.set_instance_gain(&instance_id, gain_db).await;
        }
        GuiCommand::VinputSync(enabled) => {
            let _ = proxy.set_vinput_sync(enabled).await;
        }
        GuiCommand::SetBinding {
            instance_id,
            target,
            gesture,
            action,
        } => {
            let gesture_str = match gesture {
                GestureKind::Tap => "tap",
                GestureKind::DoubleTap => "double_tap",
                GestureKind::Hold => "hold",
            };
            if let Ok(action_json) = serde_json::to_string(&action) {
                let _ = proxy
                    .set_instance_binding(&instance_id, &target, gesture_str, &action_json)
                    .await;
            }
        }
        GuiCommand::ResetBindings { instance_id } => {
            let _ = proxy.reset_instance_bindings(&instance_id).await;
        }
        GuiCommand::SetProfile {
            instance_id,
            profile_id,
        } => {
            let _ = proxy.set_instance_profile(&instance_id, &profile_id).await;
        }
        GuiCommand::SyncRegistry => {
            let cli_bin = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("vremote")))
                .filter(|p| p.exists())
                .unwrap_or_else(|| std::path::PathBuf::from("vremote"));
            let _ = tokio::process::Command::new(cli_bin)
                .args(["profile", "sync"])
                .status()
                .await;
            let _ = events_tx.send(GuiBackendEvent::RegistrySynced);
        }
    }
}
