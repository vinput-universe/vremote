//! BlueZ BLE discovery, Device Information Service (`0x2a24`) fingerprinting,
//! and thin GATT transport driver feeding `VoiceSession` (`VoiceProtocol`).

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bluer::gatt::CharacteristicReader;
use bluer::gatt::remote::Characteristic;
use bluer::{Adapter, AdapterEvent, Address, Device, DeviceEvent, DeviceProperty, Session, Uuid};
use futures::{Stream, StreamExt, pin_mut};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};
use vremote_core::profile::{
    BusType, DeviceFingerprint, InstanceId, Profile, TransportConfig, select_best_profile,
};
use vremote_core::protocol::{InteractionModel, ProtocolCommand, create_voice_protocol};
use vremote_dbus::RemoteInstanceInfo;

use crate::pipewire_mic::VirtualMicWriter;
use crate::state::DaemonState;
use crate::voice_session::VoiceSession;

const DIS_SERVICE_UUID: Uuid = Uuid::from_u128(0x0000_180a_0000_1000_8000_0080_5f9b_34fb);
const DIS_MODEL_NUMBER_UUID: Uuid = Uuid::from_u128(0x0000_2a24_0000_1000_8000_0080_5f9b_34fb);

const RECONNECT_MIN_DELAY: Duration = Duration::from_secs(2);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(60);

struct AtvvCharUuids<'a> {
    tx: &'a str,
    rx: &'a str,
    ctl: &'a str,
}

/// Monitor BlueZ adapters and spawn per-device BLE voice workers as remotes connect.
pub async fn run_ble_manager(
    profiles: Arc<Vec<Profile>>,
    mic: Arc<VirtualMicWriter>,
    daemon_state: Arc<DaemonState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let session = match Session::new().await {
        Ok(s) => s,
        Err(err) => {
            warn!("BlueZ session unavailable (BLE remotes disabled): {err}");
            return;
        }
    };

    let adapter = match session.default_adapter().await {
        Ok(a) => a,
        Err(err) => {
            warn!("No default Bluetooth adapter found: {err}");
            return;
        }
    };

    info!(adapter = adapter.name(), "BlueZ BLE manager started");

    let mut tracked = HashSet::<Address>::new();

    if let Ok(addrs) = adapter.device_addresses().await {
        for addr in addrs {
            spawn_device_watcher(
                &adapter,
                addr,
                &mut tracked,
                &profiles,
                &mic,
                &daemon_state,
                &shutdown_rx,
            );
        }
    }

    let Ok(events) = adapter.events().await else {
        warn!("Failed to subscribe to BlueZ adapter events");
        let _ = shutdown_rx.changed().await;
        return;
    };
    pump_adapter_events(
        &adapter,
        events,
        &mut tracked,
        &profiles,
        &mic,
        &daemon_state,
        &mut shutdown_rx,
    )
    .await;

    info!("BlueZ BLE manager stopped");
}

async fn pump_adapter_events<S>(
    adapter: &Adapter,
    events: S,
    tracked: &mut HashSet<Address>,
    profiles: &Arc<Vec<Profile>>,
    mic: &Arc<VirtualMicWriter>,
    daemon_state: &Arc<DaemonState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) where
    S: futures::Stream<Item = AdapterEvent>,
{
    pin_mut!(events);
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            maybe_evt = events.next() => {
                match maybe_evt {
                    Some(AdapterEvent::DeviceAdded(addr)) => {
                        spawn_device_watcher(
                            adapter,
                            addr,
                            tracked,
                            profiles,
                            mic,
                            daemon_state,
                            shutdown_rx,
                        );
                    }
                    Some(AdapterEvent::DeviceRemoved(addr)) => {
                        tracked.remove(&addr);
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        }
    }
}

fn spawn_device_watcher(
    adapter: &Adapter,
    addr: Address,
    tracked: &mut HashSet<Address>,
    profiles: &Arc<Vec<Profile>>,
    mic: &Arc<VirtualMicWriter>,
    daemon_state: &Arc<DaemonState>,
    shutdown_rx: &watch::Receiver<bool>,
) {
    if !tracked.insert(addr) {
        return;
    }

    let Ok(device) = adapter.device(addr) else {
        tracked.remove(&addr);
        return;
    };

    let profiles = Arc::clone(profiles);
    let mic = Arc::clone(mic);
    let daemon_state = Arc::clone(daemon_state);
    let shutdown_rx = shutdown_rx.clone();

    tokio::spawn(async move {
        watch_device_lifecycle(device, profiles, mic, daemon_state, shutdown_rx).await;
    });
}

async fn watch_device_lifecycle(
    device: Device,
    profiles: Arc<Vec<Profile>>,
    mic: Arc<VirtualMicWriter>,
    daemon_state: Arc<DaemonState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let addr = device.address();
    let mut reconnect_delay = RECONNECT_MIN_DELAY;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let connected = device.is_connected().await.unwrap_or(false);
        let resolved = device.is_services_resolved().await.unwrap_or(false);

        if connected
            && resolved
            && let Some((instance_id, profile, info)) = match_ble_device(&device, &profiles).await
            && let TransportConfig::Atvv {
                tx_uuid,
                rx_uuid,
                ctl_uuid,
            } = &profile.audio.transport
        {
            info!(
                instance = %instance_id,
                profile = %profile.meta.id,
                "Matched BLE ATVV remote"
            );
            daemon_state.upsert_instance(info);
            let uuids = AtvvCharUuids {
                tx: tx_uuid,
                rx: rx_uuid,
                ctl: ctl_uuid,
            };
            let result = run_atvv_transport(
                &device,
                &instance_id,
                &profile,
                uuids,
                &mic,
                &daemon_state,
                &mut shutdown_rx,
            )
            .await;
            daemon_state.unregister_mic_controller(&instance_id);
            mic.release(&instance_id);
            daemon_state.update_instance(&instance_id, |i| {
                i.connected = false;
                i.active_audio = false;
            });
            daemon_state.emit_audio_level(&instance_id, false, -96.0);
            if let Err(err) = result {
                warn!(instance = %instance_id, "ATVV session ended: {err}");
            }
        }

        if wait_for_reconnect(&device, &mut shutdown_rx, &mut reconnect_delay).await {
            break;
        }
        debug!(%addr, "BLE device state changed; re-checking voice services");
    }
}

async fn wait_for_reconnect(
    device: &Device,
    shutdown_rx: &mut watch::Receiver<bool>,
    reconnect_delay: &mut Duration,
) -> bool {
    let Ok(events) = device.events().await else {
        let delay = *reconnect_delay;
        *reconnect_delay = next_reconnect_delay(delay);
        tokio::select! {
            _ = shutdown_rx.changed() => return *shutdown_rx.borrow(),
            () = tokio::time::sleep(delay) => return false,
        }
    };
    *reconnect_delay = RECONNECT_MIN_DELAY;
    pin_mut!(events);

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    return true;
                }
            }
            maybe_evt = events.next() => {
                match maybe_evt {
                    Some(DeviceEvent::PropertyChanged(
                        DeviceProperty::Connected(true) | DeviceProperty::ServicesResolved(true),
                    )) => return false,
                    Some(_) => {}
                    None => return true,
                }
            }
        }
    }
}

async fn match_ble_device(
    device: &Device,
    profiles: &[Profile],
) -> Option<(InstanceId, Profile, RemoteInstanceInfo)> {
    let uuids: Vec<String> = device
        .uuids()
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .map(|u| u.to_string())
        .collect();

    let (vid, pid, version) = device.modalias().await.ok().flatten().map_or_else(
        || ("0000".into(), "0000".into(), None),
        |m| {
            (
                format!("{:04x}", m.vendor),
                format!("{:04x}", m.product),
                Some(format!("{:04x}", m.device)),
            )
        },
    );

    let name = device.name().await.ok().flatten();
    let model_number = read_dis_model_number(device).await;
    let battery = device
        .battery_percentage()
        .await
        .ok()
        .flatten()
        .map_or(-1_i16, i16::from);

    let fp = DeviceFingerprint {
        bus: BusType::Bluetooth,
        bustype: "0005".into(),
        vid: vid.clone(),
        pid: pid.clone(),
        version: version.clone(),
        model_number: model_number.clone(),
        name,
        service_uuids: uuids,
    };

    let matched = select_best_profile(profiles, &fp)?;
    let uniq = device.address().to_string();
    let instance_id = InstanceId::new(BusType::Bluetooth, &vid, &pid, &uniq);
    let seeded_model = InteractionModel::from_config(matched.audio.interaction_model);
    let info = RemoteInstanceInfo {
        instance_id: instance_id.as_str().to_owned(),
        profile_id: matched.meta.id.clone(),
        profile_overridden: false,
        bus: BusType::Bluetooth.to_string(),
        vid,
        pid,
        version: version.unwrap_or_default(),
        model_number: model_number.unwrap_or_default(),
        connected: true,
        evdev_grabbed: false,
        active_audio: false,
        muted: false,
        battery,
        gain_db: f64::from(matched.audio.default_gain_db),
        protocol_version: String::new(),
        interaction_model: seeded_model
            .map_or("unknown", InteractionModel::as_str)
            .into(),
        supports_toggle_capture: seeded_model
            .is_some_and(InteractionModel::supports_toggle_capture),
    };
    Some((instance_id, matched.clone(), info))
}

async fn read_dis_model_number(device: &Device) -> Option<String> {
    let services = device.services().await.ok()?;
    for svc in services {
        if svc.uuid().await.ok() != Some(DIS_SERVICE_UUID) {
            continue;
        }
        let chars = svc.characteristics().await.ok()?;
        for ch in chars {
            if ch.uuid().await.ok() == Some(DIS_MODEL_NUMBER_UUID)
                && let Ok(bytes) = ch.read().await
            {
                let text = String::from_utf8_lossy(&bytes)
                    .trim_matches(char::from(0))
                    .trim()
                    .to_owned();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
    }
    None
}

async fn run_atvv_transport(
    device: &Device,
    instance_id: &InstanceId,
    profile: &Profile,
    uuids: AtvvCharUuids<'_>,
    mic: &Arc<VirtualMicWriter>,
    daemon_state: &Arc<DaemonState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let tx_uuid = Uuid::parse_str(uuids.tx).map_err(|e| format!("invalid tx_uuid: {e}"))?;
    let rx_uuid = Uuid::parse_str(uuids.rx).map_err(|e| format!("invalid rx_uuid: {e}"))?;
    let ctl_uuid = Uuid::parse_str(uuids.ctl).map_err(|e| format!("invalid ctl_uuid: {e}"))?;

    let (tx_ch, rx_ch, ctl_ch) = find_atvv_chars(device, tx_uuid, rx_uuid, ctl_uuid).await?;

    let mut rx_stream = NotifyStream::subscribe(&rx_ch, "RX", instance_id).await?;
    let mut ctl_stream = NotifyStream::subscribe(&ctl_ch, "CTL", instance_id).await?;

    let interaction_override =
        daemon_state.effective_interaction_model(instance_id, profile.audio.interaction_model);
    let protocol = create_voice_protocol(&profile.audio, Some(interaction_override))
        .map_err(|e| format!("create voice protocol: {e}"))?;

    let mut session = VoiceSession::new(instance_id, profile, mic, daemon_state, protocol);
    let init_cmds = session.initial_commands();
    send_commands(&tx_ch, instance_id, init_cmds).await;

    let (cmd_tx, mut cmd_rx) = mpsc::channel(16);
    daemon_state.register_mic_controller(instance_id, cmd_tx);

    info!(instance = %instance_id, "ATVV notifications armed; press Voice button to speak");

    loop {
        let keepalive = wait_keepalive(session.keepalive_deadline());
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            ctl_pkt = ctl_stream.next() => {
                let Some(pkt) = ctl_pkt else {
                    break;
                };
                let cmds = session.on_control_packet(&pkt);
                send_commands(&tx_ch, instance_id, cmds).await;
            }
            rx_pkt = rx_stream.next() => {
                let Some(pkt) = rx_pkt else {
                    break;
                };
                let cmds = session.on_audio_packet(&pkt);
                send_commands(&tx_ch, instance_id, cmds).await;
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                let cmds = session.on_host_command(cmd);
                send_commands(&tx_ch, instance_id, cmds).await;
            }
            () = keepalive => {
                if let Some(cmd) = session.on_keepalive_tick() {
                    debug!(instance = %instance_id, "Sending ATVV keepalive");
                    send_commands(&tx_ch, instance_id, vec![cmd]).await;
                }
            }
        }
    }

    Ok(())
}

enum NotifyStream {
    Io(CharacteristicReader),
    Dbus(Pin<Box<dyn Stream<Item = Vec<u8>> + Send>>),
}

impl NotifyStream {
    async fn subscribe(
        ch: &Characteristic,
        label: &str,
        instance_id: &InstanceId,
    ) -> Result<Self, String> {
        match ch.notify_io().await {
            Ok(reader) => {
                debug!(
                    instance = %instance_id,
                    channel = label,
                    mtu = reader.mtu(),
                    "Subscribed via BlueZ AcquireNotify socket"
                );
                Ok(Self::Io(reader))
            }
            Err(io_err) => {
                debug!(
                    instance = %instance_id,
                    channel = label,
                    "AcquireNotify unavailable ({io_err}); falling back to D-Bus StartNotify"
                );
                let stream = ch
                    .notify()
                    .await
                    .map_err(|e| format!("subscribe {label} notify: {e}"))?;
                Ok(Self::Dbus(Box::pin(stream)))
            }
        }
    }

    async fn next(&mut self) -> Option<Vec<u8>> {
        match self {
            Self::Io(reader) => match reader.recv().await {
                Ok(pkt) if !pkt.is_empty() => Some(pkt),
                Ok(_) | Err(_) => None,
            },
            Self::Dbus(stream) => stream.next().await,
        }
    }
}

async fn send_commands(
    tx_ch: &Characteristic,
    instance_id: &InstanceId,
    commands: Vec<ProtocolCommand>,
) {
    for cmd in commands {
        let ProtocolCommand::SendControl(bytes) = cmd;
        if let Err(err) = tx_ch.write(&bytes).await {
            warn!(instance = %instance_id, raw = ?bytes, "ATVV TX write failed: {err}");
        }
    }
}

async fn wait_keepalive(deadline: Option<Instant>) {
    match deadline {
        Some(target) => tokio::time::sleep_until(target).await,
        None => std::future::pending().await,
    }
}

async fn find_atvv_chars(
    device: &Device,
    tx_uuid: Uuid,
    rx_uuid: Uuid,
    ctl_uuid: Uuid,
) -> Result<(Characteristic, Characteristic, Characteristic), String> {
    let services = device
        .services()
        .await
        .map_err(|e| format!("list GATT services: {e}"))?;

    let mut tx = None;
    let mut rx = None;
    let mut ctl = None;

    for svc in services {
        let Ok(chars) = svc.characteristics().await else {
            continue;
        };
        for ch in chars {
            let Ok(uuid) = ch.uuid().await else {
                continue;
            };
            if uuid == tx_uuid {
                tx = Some(ch);
            } else if uuid == rx_uuid {
                rx = Some(ch);
            } else if uuid == ctl_uuid {
                ctl = Some(ch);
            }
        }
    }

    match (tx, rx, ctl) {
        (Some(t), Some(r), Some(c)) => Ok((t, r, c)),
        _ => Err("ATVV TX/RX/CTL characteristics not found on device".into()),
    }
}

fn next_reconnect_delay(current: Duration) -> Duration {
    current.saturating_mul(2).min(RECONNECT_MAX_DELAY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_delay_doubles_and_caps() {
        let mut delay = RECONNECT_MIN_DELAY;
        assert_eq!(delay, Duration::from_secs(2));
        delay = next_reconnect_delay(delay);
        assert_eq!(delay, Duration::from_secs(4));
        delay = next_reconnect_delay(delay);
        assert_eq!(delay, Duration::from_secs(8));
        let mut capped = Duration::from_secs(40);
        capped = next_reconnect_delay(capped);
        assert_eq!(capped, RECONNECT_MAX_DELAY);
        assert_eq!(next_reconnect_delay(capped), RECONNECT_MAX_DELAY);
    }
}
