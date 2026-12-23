//! Session D-Bus service (`org.vremote.Daemon` / `/org/vremote/Daemon`).

use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};
use vremote_core::profile::{Action, Binding, GestureKind};
use vremote_dbus::{BUS_NAME, ButtonEventPayload, DaemonStatus, OBJECT_PATH, RemoteInstanceInfo};
use zbus::connection::Builder;
use zbus::object_server::SignalEmitter;
use zbus::{fdo, interface};

use crate::state::{DaemonEvent, DaemonState};

struct VremoteDbusService {
    state: Arc<DaemonState>,
}

#[interface(name = "org.vremote.Daemon")]
impl VremoteDbusService {
    fn get_status(&self) -> DaemonStatus {
        self.state.status_snapshot()
    }

    fn list_instances(&self) -> Vec<RemoteInstanceInfo> {
        self.state.list_instances()
    }

    fn reload_config(&self) {
        info!("D-Bus ReloadConfig requested");
        self.state.reload_config();
    }

    fn set_learn_mode(&self, instance_id: &str, enabled: bool) {
        info!(instance_id, enabled, "D-Bus SetLearnMode");
        self.state.set_learn_mode(instance_id, enabled);
    }

    async fn set_mic_active(&self, instance_id: &str, active: bool) -> fdo::Result<()> {
        info!(instance_id, active, "D-Bus SetMicActive");
        self.state
            .request_mic_active(instance_id, active)
            .await
            .map_err(fdo::Error::Failed)
    }

    fn set_mic_muted(&self, instance_id: &str, muted: bool) -> fdo::Result<()> {
        info!(instance_id, muted, "D-Bus SetMicMuted");
        if self.state.set_mic_muted(instance_id, muted) {
            Ok(())
        } else {
            Err(fdo::Error::Failed(format!(
                "instance not found: {instance_id}"
            )))
        }
    }

    fn set_instance_profile(&self, instance_id: &str, profile_id: &str) -> fdo::Result<()> {
        info!(instance_id, profile_id, "D-Bus SetInstanceProfile");
        if self.state.set_instance_profile(instance_id, profile_id) {
            Ok(())
        } else {
            Err(fdo::Error::Failed(format!(
                "instance not found: {instance_id}"
            )))
        }
    }

    fn set_instance_gain(&self, instance_id: &str, gain_db: f64) -> fdo::Result<()> {
        info!(instance_id, gain_db, "D-Bus SetInstanceGain");
        if self.state.set_instance_gain(instance_id, gain_db) {
            Ok(())
        } else {
            Err(fdo::Error::Failed(format!(
                "instance not found: {instance_id}"
            )))
        }
    }

    fn set_vinput_sync(&self, enabled: bool) {
        info!(enabled, "D-Bus SetVinputSync");
        self.state.set_vinput_sync(enabled);
    }

    async fn set_audio_level_listener(
        &self,
        unique_name: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> fdo::Result<()> {
        let sender = header
            .sender()
            .ok_or_else(|| fdo::Error::Failed("missing caller".into()))?;
        if sender.as_str() != unique_name {
            return Err(fdo::Error::InvalidArgs("expected caller name".into()));
        }
        info!(unique_name, "D-Bus SetAudioLevelListener");
        let bus = fdo::DBusProxy::builder(connection)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        let mut changes = bus
            .receive_name_owner_changed_with_args(&[(0, unique_name)])
            .await?;
        if !bus.name_has_owner(sender.clone().into()).await? {
            return Ok(());
        }
        if self.state.add_audio_listener(unique_name) {
            let state = Arc::clone(&self.state);
            let peer = unique_name.to_owned();
            connection
                .executor()
                .spawn(
                    async move {
                        let _ = changes.next().await;
                        state.remove_audio_listener(&peer);
                    },
                    "audio-level-listener",
                )
                .detach();
        }
        Ok(())
    }

    fn get_instance_bindings(&self, instance_id: &str) -> fdo::Result<String> {
        let bindings = self
            .state
            .get_binding_overrides(instance_id)
            .map_err(fdo::Error::Failed)?;
        serde_json::to_string(&bindings)
            .map_err(|e| fdo::Error::Failed(format!("serialize bindings: {e}")))
    }

    fn set_instance_binding(
        &self,
        instance_id: &str,
        target: &str,
        gesture: &str,
        action_json: &str,
    ) -> fdo::Result<()> {
        let gesture_kind: GestureKind = gesture.parse().map_err(fdo::Error::InvalidArgs)?;
        let action: Action = serde_json::from_str(action_json)
            .map_err(|e| fdo::Error::InvalidArgs(format!("invalid action JSON: {e}")))?;
        info!(
            instance_id,
            target,
            gesture,
            ?action,
            "D-Bus SetInstanceBinding"
        );
        self.state
            .set_binding_override(
                instance_id,
                Binding {
                    on: target.to_owned(),
                    gesture: gesture_kind,
                    action,
                },
            )
            .map_err(fdo::Error::Failed)
    }

    fn reset_instance_bindings(&self, instance_id: &str) -> fdo::Result<()> {
        info!(instance_id, "D-Bus ResetInstanceBindings");
        self.state
            .reset_binding_overrides(instance_id)
            .map_err(fdo::Error::Failed)
    }

    #[zbus(signal)]
    async fn status_changed(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn instance_changed(
        emitter: &SignalEmitter<'_>,
        info: RemoteInstanceInfo,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn button_event(
        emitter: &SignalEmitter<'_>,
        event: ButtonEventPayload,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn audio_level(
        emitter: &SignalEmitter<'_>,
        instance_id: &str,
        active: bool,
        rms_db: f64,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn vinput_sync_changed(emitter: &SignalEmitter<'_>, enabled: bool) -> zbus::Result<()>;
}

async fn connect_dbus(state: Arc<DaemonState>) -> Option<zbus::Connection> {
    let service = VremoteDbusService { state };
    let builder = Builder::session()
        .and_then(|b| b.name(BUS_NAME))
        .and_then(|b| b.serve_at(OBJECT_PATH, service));
    let Ok(builder) = builder else {
        warn!("Failed to configure Session D-Bus server {BUS_NAME}");
        return None;
    };
    match builder.build().await {
        Ok(connection) => Some(connection),
        Err(err) => {
            warn!("Failed to start Session D-Bus server {BUS_NAME}: {err}");
            None
        }
    }
}

/// Serve `org.vremote.Daemon` on the Session D-Bus until shutdown.
pub async fn run_dbus_server(state: Arc<DaemonState>, mut shutdown_rx: watch::Receiver<bool>) {
    let Some(connection) = connect_dbus(Arc::clone(&state)).await else {
        return;
    };

    info!(
        bus = BUS_NAME,
        path = OBJECT_PATH,
        "Session D-Bus server ready"
    );

    let Ok(iface_ref) = connection
        .object_server()
        .interface::<_, VremoteDbusService>(OBJECT_PATH)
        .await
    else {
        warn!("Failed to obtain D-Bus interface reference for signal emission");
        return;
    };

    let mut events_rx = state.subscribe();
    pump_dbus_signals(iface_ref.signal_emitter(), &mut events_rx, &mut shutdown_rx).await;

    info!("Session D-Bus server stopped");
}

async fn pump_dbus_signals(
    emitter: &SignalEmitter<'_>,
    events_rx: &mut broadcast::Receiver<DaemonEvent>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            evt = events_rx.recv() => {
                match evt {
                    Ok(daemon_evt) => emit_signal(emitter, daemon_evt).await,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "D-Bus signal emitter lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

async fn emit_signal(emitter: &SignalEmitter<'_>, evt: DaemonEvent) {
    let result = match evt {
        DaemonEvent::StatusChanged(status) => {
            VremoteDbusService::status_changed(emitter, &status).await
        }
        DaemonEvent::InstanceChanged(info) => {
            VremoteDbusService::instance_changed(emitter, info).await
        }
        DaemonEvent::ButtonEvent(event) => VremoteDbusService::button_event(emitter, event).await,
        DaemonEvent::AudioLevel {
            instance_id,
            active,
            rms_db,
        } => VremoteDbusService::audio_level(emitter, &instance_id, active, rms_db).await,
        DaemonEvent::VinputSyncChanged(enabled) => {
            VremoteDbusService::vinput_sync_changed(emitter, enabled).await
        }
    };

    if let Err(err) = result {
        warn!("Failed to emit D-Bus signal: {err}");
    }
}

#[cfg(test)]
mod tests {
    use vremote_core::store::LocalStore;

    use super::*;

    #[test]
    fn dbus_handlers_validate_gesture_json_and_roundtrip_bindings() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let store = LocalStore::new(dir.path().join("data"), dir.path().join("config"));
        let state = Arc::new(DaemonState::with_store("0.2.2", "vremote", store));
        let svc = VremoteDbusService {
            state: Arc::clone(&state),
        };
        let id = "bluetooth:2717:32b8:aa:bb:cc";

        // Unknown gesture and invalid JSON are rejected with InvalidArgs.
        assert!(
            svc.set_instance_binding(id, "ok", "triple_tap", r#"{"type":"none"}"#)
                .is_err()
        );
        assert!(
            svc.set_instance_binding(id, "ok", "tap", "not json")
                .is_err()
        );

        // Valid binding persists and round-trips through JSON.
        svc.set_instance_binding(id, "ok", "double_tap", r#"{"type":"key","keys":["KEY_A"]}"#)
            .map_err(|e| e.to_string())?;
        let json = svc.get_instance_bindings(id).map_err(|e| e.to_string())?;
        let parsed: Vec<Binding> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].gesture, GestureKind::DoubleTap);

        // Learn mode updates DaemonStatus atomically.
        svc.set_learn_mode(id, true);
        let status = svc.get_status();
        assert_eq!(status.status, "learning");
        assert_eq!(status.learn_instance, id);

        svc.reset_instance_bindings(id).map_err(|e| e.to_string())?;
        let cleared = svc.get_instance_bindings(id).map_err(|e| e.to_string())?;
        assert_eq!(cleared, "[]");
        Ok(())
    }
}
