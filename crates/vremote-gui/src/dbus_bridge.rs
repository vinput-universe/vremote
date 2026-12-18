//! Background Tokio thread bridging `org.vremote.Daemon` Session D-Bus events
//! and commands with the GPUI main thread.

use std::thread;
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::mpsc;
use vremote_core::profile::{Action, Binding, GestureKind};
use vremote_dbus::{ButtonEventPayload, DaemonStatus, RemoteInstanceInfo, VremoteDaemonProxy};
use zbus::Connection;

use crate::service::{ServiceAction, ServiceStatus};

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
    Service(ServiceStatus),
    Disconnected,
    InstanceChanged(RemoteInstanceInfo),
    ButtonEvent(ButtonEventPayload),
    AudioLevel {
        active: bool,
        rms_db: f64,
    },
    VinputSyncChanged(bool),
    RegistrySynced(Result<(), String>),
    BindingError(String),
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

/// Handle held by the GPUI root view to dispatch commands.
pub struct DbusBridge {
    cmd_tx: mpsc::UnboundedSender<GuiCommand>,
    service_tx: mpsc::UnboundedSender<ServiceAction>,
}

impl std::fmt::Debug for DbusBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbusBridge").finish_non_exhaustive()
    }
}

impl DbusBridge {
    /// Spawn the background D-Bus Tokio runtime thread.
    pub fn spawn() -> (Self, mpsc::UnboundedReceiver<GuiBackendEvent>) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (service_tx, mut service_rx) = mpsc::unbounded_channel();

        let _ = thread::Builder::new()
            .name("vremote-gui-dbus".into())
            .spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    // Service controls must work even before the daemon owns its bus name.
                    let tx = events_tx.clone();
                    rt.spawn(async move {
                        while let Some(action) = service_rx.recv().await {
                            let status = crate::service::execute(action).await;
                            if tx.send(GuiBackendEvent::Service(status)).is_err() {
                                break;
                            }
                        }
                    });
                    rt.block_on(run_dbus_loop(events_tx, cmd_rx));
                }
            });

        (Self { cmd_tx, service_tx }, events_rx)
    }

    pub fn service(&self, action: ServiceAction) -> bool {
        self.service_tx.send(action).is_ok()
    }

    /// Send an asynchronous command to `vremote-daemon`.
    pub fn send(&self, cmd: GuiCommand) {
        let _ = self.cmd_tx.send(cmd);
    }
}

async fn run_dbus_loop(
    events_tx: mpsc::UnboundedSender<GuiBackendEvent>,
    mut cmd_rx: mpsc::UnboundedReceiver<GuiCommand>,
) {
    loop {
        if let Ok(conn) = Connection::session().await
            && let Ok(proxy) = VremoteDaemonProxy::new(&conn).await
            && let (Ok(status), Ok(instances)) =
                (proxy.get_status().await, proxy.list_instances().await)
        {
            if let Some(name) = conn.unique_name() {
                // Older daemons ignore this unknown method and keep broadcasting levels.
                let _ = proxy.set_audio_level_listener(name).await;
            }
            let instance_ids: Vec<String> =
                instances.iter().map(|i| i.instance_id.clone()).collect();
            let _ = events_tx.send(GuiBackendEvent::Snapshot { status, instances });
            for instance_id in instance_ids {
                refresh_bindings(&proxy, &events_tx, instance_id).await;
            }
            pump_connected_session(&proxy, &events_tx, &mut cmd_rx).await;
            // The view starts offline. Only report losing an established session.
            let _ = events_tx.send(GuiBackendEvent::Disconnected);
        }

        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                None => return,
                Some(GuiCommand::SyncRegistry) => sync_registry(events_tx.clone()),
                Some(_) => {}
            },
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

async fn pump_connected_session(
    proxy: &VremoteDaemonProxy<'_>,
    events_tx: &mpsc::UnboundedSender<GuiBackendEvent>,
    cmd_rx: &mut mpsc::UnboundedReceiver<GuiCommand>,
) {
    let Ok(mut owner_stream) = proxy.inner().receive_owner_changed().await else {
        return;
    };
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
            _ = owner_stream.next() => return,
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
    events_tx: &mpsc::UnboundedSender<GuiBackendEvent>,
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
                if proxy
                    .set_instance_binding(&instance_id, &target, gesture_str, &action_json)
                    .await
                    .is_ok()
                {
                    refresh_bindings(proxy, events_tx, instance_id).await;
                } else {
                    let _ = events_tx.send(GuiBackendEvent::BindingError(instance_id));
                }
            }
        }
        GuiCommand::ResetBindings { instance_id } => {
            if proxy.reset_instance_bindings(&instance_id).await.is_ok() {
                refresh_bindings(proxy, events_tx, instance_id).await;
            } else {
                let _ = events_tx.send(GuiBackendEvent::BindingError(instance_id));
            }
        }
        GuiCommand::SetProfile {
            instance_id,
            profile_id,
        } => {
            let _ = proxy.set_instance_profile(&instance_id, &profile_id).await;
        }
        GuiCommand::SyncRegistry => sync_registry(events_tx.clone()),
    }
}

async fn refresh_bindings(
    proxy: &VremoteDaemonProxy<'_>,
    events: &mpsc::UnboundedSender<GuiBackendEvent>,
    instance_id: String,
) {
    let result = proxy.get_instance_bindings(&instance_id).await;
    let event = match result
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
    {
        Some(bindings) => GuiBackendEvent::BindingOverrides {
            instance_id,
            bindings,
        },
        None => GuiBackendEvent::BindingError(instance_id),
    };
    let _ = events.send(event);
}

// The library remains usable even when a previous daemon speaks a different D-Bus contract.
fn sync_registry(events: mpsc::UnboundedSender<GuiBackendEvent>) {
    tokio::spawn(async move {
        let cli_bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("vremote")))
            .filter(|p| p.exists())
            .unwrap_or_else(|| std::path::PathBuf::from("vremote"));
        let result = tokio::process::Command::new(cli_bin)
            .args(["profile", "sync"])
            .output()
            .await
            .map_err(|err| err.to_string())
            .and_then(|output| {
                if output.status.success() {
                    Ok(())
                } else {
                    Err(String::from_utf8_lossy(&output.stderr)
                        .trim()
                        .chars()
                        .take(240)
                        .collect())
                }
            });
        let _ = events.send(GuiBackendEvent::RegistrySynced(result));
    });
}
