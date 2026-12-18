//! BlueZ BLE discovery, Device Information Service (`0x2a24`) fingerprinting,
//! and Google Android TV Voice (ATVV v0.4/v1.0) audio streaming over GATT.

use std::collections::HashSet;
use std::io::{PipeWriter, Write};
use std::os::fd::OwnedFd as StdOwnedFd;
use std::sync::Arc;
use std::time::Duration;

use bluer::gatt::remote::Characteristic;
use bluer::{Adapter, AdapterEvent, Address, Device, DeviceEvent, DeviceProperty, Session, Uuid};
use futures::{StreamExt, pin_mut};
use tokio::sync::watch;
use tracing::{debug, info, warn};
use vremote_core::audio::{
    ImaAdpcmDecoder, apply_gain_db, deframe_atvv_6b, rms_db, upsample_8k_to_16k,
};
use vremote_core::profile::{
    BusType, CodecConfig, DeviceFingerprint, InstanceId, MicTriggerMode, Profile, TransportConfig,
    select_best_profile,
};
use vremote_dbus::RemoteInstanceInfo;

use crate::pipewire_mic::VirtualMicWriter;
use crate::state::{DaemonState, mic_trigger_str};

const DIS_SERVICE_UUID: Uuid = Uuid::from_u128(0x0000_180a_0000_1000_8000_0080_5f9b_34fb);
const DIS_MODEL_NUMBER_UUID: Uuid = Uuid::from_u128(0x0000_2a24_0000_1000_8000_0080_5f9b_34fb);

const CMD_GET_CAPS: u8 = 0x0A;
const CMD_MIC_OPEN: u8 = 0x0C;
const CMD_MIC_CLOSE: u8 = 0x0D;

const CTL_AUDIO_STOP: u8 = 0x00;
const CTL_AUDIO_START: u8 = 0x04;
const CTL_START_SEARCH: u8 = 0x08;
const CTL_GET_CAPS_RESP: u8 = 0x0B;
const CTL_MIC_OPEN_ERROR: u8 = 0x0C;

const CODEC_ADPCM_8K: u16 = 0x0001;
const CODEC_ADPCM_16K: u16 = 0x0002;

const RECONNECT_MIN_DELAY: Duration = Duration::from_secs(2);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(60);

/// Monitor BlueZ adapters and spawn per-device ATVV workers as remotes connect.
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
            let result = run_atvv_session(
                &device,
                &instance_id,
                &profile,
                tx_uuid,
                rx_uuid,
                ctl_uuid,
                &mic,
                &daemon_state,
                &mut shutdown_rx,
            )
            .await;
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
        debug!(%addr, "BLE device state changed; re-checking ATVV services");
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
        battery,
        gain_db: f64::from(matched.audio.default_gain_db),
        mic_trigger: mic_trigger_str(matched.audio.mic_trigger).into(),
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

struct AtvvSessionState {
    protocol_major: u8,
    sample_rate: u32,
    bytes_per_frame: usize,
    mic_active: bool,
    decoder: ImaAdpcmDecoder,
    rx_accum: Vec<u8>,
    frame_buf: Vec<u8>,
    pcm_buf: Vec<i16>,
    upsample_buf: Vec<i16>,
    pcm_bytes: Vec<u8>,
    vinput_pipe: Option<PipeWriter>,
    frame_count: u64,
}

#[allow(clippy::too_many_arguments)]
async fn run_atvv_session(
    device: &Device,
    instance_id: &InstanceId,
    profile: &Profile,
    tx_uuid_str: &str,
    rx_uuid_str: &str,
    ctl_uuid_str: &str,
    mic: &Arc<VirtualMicWriter>,
    daemon_state: &Arc<DaemonState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let tx_uuid = Uuid::parse_str(tx_uuid_str).map_err(|e| format!("invalid tx_uuid: {e}"))?;
    let rx_uuid = Uuid::parse_str(rx_uuid_str).map_err(|e| format!("invalid rx_uuid: {e}"))?;
    let ctl_uuid = Uuid::parse_str(ctl_uuid_str).map_err(|e| format!("invalid ctl_uuid: {e}"))?;

    let (tx_ch, rx_ch, ctl_ch) = find_atvv_chars(device, tx_uuid, rx_uuid, ctl_uuid).await?;

    let rx_stream = rx_ch
        .notify()
        .await
        .map_err(|e| format!("subscribe RX notify: {e}"))?;
    let ctl_stream = ctl_ch
        .notify()
        .await
        .map_err(|e| format!("subscribe CTL notify: {e}"))?;

    pin_mut!(rx_stream);
    pin_mut!(ctl_stream);

    // ATVV GET_CAPS handshake (request v1.0 + 8kHz/16kHz ADPCM)
    let _ = tx_ch.write(&[CMD_GET_CAPS, 0x01, 0x00, 0x00, 0x03]).await;

    let preferred_rate = match profile.audio.codec {
        CodecConfig::ImaAdpcm {
            preferred_sample_rate,
        } => preferred_sample_rate,
        _ => 16_000,
    };

    let mut state = AtvvSessionState {
        protocol_major: 0,
        sample_rate: preferred_rate,
        bytes_per_frame: 134,
        mic_active: false,
        decoder: ImaAdpcmDecoder::new(),
        rx_accum: Vec::with_capacity(256),
        frame_buf: Vec::with_capacity(256),
        pcm_buf: Vec::with_capacity(512),
        upsample_buf: Vec::with_capacity(512),
        pcm_bytes: Vec::with_capacity(1024),
        vinput_pipe: None,
        frame_count: 0,
    };

    info!(instance = %instance_id, "ATVV notifications armed; press Voice button to speak");

    loop {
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
                handle_ctl_packet(&pkt, &tx_ch, instance_id, profile, mic, daemon_state, &mut state).await;
            }
            rx_pkt = rx_stream.next() => {
                let Some(pkt) = rx_pkt else {
                    break;
                };
                handle_rx_packet(&pkt, instance_id, profile, mic, daemon_state, &mut state);
            }
        }
    }

    Ok(())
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

#[allow(clippy::too_many_arguments)]
async fn handle_ctl_packet(
    pkt: &[u8],
    tx_ch: &Characteristic,
    instance_id: &InstanceId,
    profile: &Profile,
    mic: &Arc<VirtualMicWriter>,
    daemon_state: &Arc<DaemonState>,
    state: &mut AtvvSessionState,
) {
    let Some(&cmd) = pkt.first() else {
        return;
    };

    match cmd {
        CTL_GET_CAPS_RESP => handle_caps_resp(pkt, instance_id, state),
        CTL_START_SEARCH => {
            handle_start_search(tx_ch, instance_id, profile, mic, daemon_state, state).await;
        }
        CTL_AUDIO_START => {
            if mic.acquire(instance_id) {
                info!(instance = %instance_id, "ATVV AUDIO_START (mic acquired)");
                state.mic_active = true;
                state.rx_accum.clear();
                state.decoder.reset(0, 0);
                state.frame_count = 0;
                state.vinput_pipe = start_vinput_stream(daemon_state.vinput_sync());
                daemon_state.update_instance(instance_id, |i| i.active_audio = true);
            } else {
                warn!(instance = %instance_id, "ATVV AUDIO_START ignored: virtual mic busy");
            }
        }
        CTL_AUDIO_STOP => {
            info!(instance = %instance_id, frames = state.frame_count, "ATVV AUDIO_STOP");
            state.mic_active = false;
            state.rx_accum.clear();
            // Dropping the pipe writer sends EOF to `org.vinput.Daemon.TranscribeStream`.
            state.vinput_pipe = None;
            mic.release(instance_id);
            daemon_state.update_instance(instance_id, |i| i.active_audio = false);
            daemon_state.emit_audio_level(instance_id, false, -96.0);
        }
        CTL_MIC_OPEN_ERROR => {
            warn!(instance = %instance_id, raw = ?pkt, "ATVV MIC_OPEN_ERROR");
            state.mic_active = false;
            state.vinput_pipe = None;
            mic.release(instance_id);
            daemon_state.update_instance(instance_id, |i| i.active_audio = false);
            daemon_state.emit_audio_level(instance_id, false, -96.0);
        }
        other => {
            debug!(instance = %instance_id, cmd = format!("0x{other:02x}"), raw = ?pkt, "ATVV CTL");
        }
    }
}

fn handle_caps_resp(pkt: &[u8], instance_id: &InstanceId, state: &mut AtvvSessionState) {
    if pkt.len() < 5 {
        return;
    }
    state.protocol_major = pkt[1];
    // ATVV v1.0 uses a 1-byte codec mask at pkt[3] (pkt[4] is interaction model);
    // ATVV v0.4 uses a 2-byte big-endian codec mask at pkt[3..5].
    let codecs = if state.protocol_major >= 1 {
        u16::from(pkt[3])
    } else {
        u16::from_be_bytes([pkt[3], pkt[4]])
    };
    state.sample_rate = if (codecs & CODEC_ADPCM_16K) != 0 {
        16_000
    } else if (codecs & CODEC_ADPCM_8K) != 0 {
        8_000
    } else {
        16_000
    };
    let bytes_per_frame = if pkt.len() >= 7 {
        usize::from(u16::from_be_bytes([pkt[5], pkt[6]]))
    } else {
        134
    };
    if bytes_per_frame > 6 {
        state.bytes_per_frame = bytes_per_frame;
    }
    let bytes_per_char = if pkt.len() >= 9 {
        usize::from(u16::from_be_bytes([pkt[7], pkt[8]]))
    } else {
        0
    };
    info!(
        instance = %instance_id,
        ver_major = pkt[1],
        ver_minor = pkt[2],
        codecs = format!("0x{codecs:04x}"),
        sample_rate = state.sample_rate,
        bytes_per_frame = state.bytes_per_frame,
        bytes_per_char,
        "ATVV GET_CAPS negotiated"
    );
}

async fn handle_start_search(
    tx_ch: &Characteristic,
    instance_id: &InstanceId,
    profile: &Profile,
    mic: &Arc<VirtualMicWriter>,
    daemon_state: &Arc<DaemonState>,
    state: &mut AtvvSessionState,
) {
    if state.mic_active && profile.audio.mic_trigger == MicTriggerMode::Toggle {
        info!(instance = %instance_id, "ATVV toggle stop via START_SEARCH");
        let close_cmd: &[u8] = if state.protocol_major >= 1 {
            &[CMD_MIC_CLOSE, 0x00]
        } else {
            &[CMD_MIC_CLOSE]
        };
        let _ = tx_ch.write(close_cmd).await;
        state.mic_active = false;
        mic.release(instance_id);
        daemon_state.update_instance(instance_id, |i| i.active_audio = false);
        daemon_state.emit_audio_level(instance_id, false, -96.0);
        return;
    }

    if !mic.acquire(instance_id) {
        warn!(instance = %instance_id, "Virtual mic busy with another remote");
        return;
    }

    info!(instance = %instance_id, "ATVV START_SEARCH -> opening mic");
    let codec_byte: u8 = if state.sample_rate == 16_000 {
        0x02
    } else {
        0x01
    };
    let open_cmd: &[u8] = if state.protocol_major >= 1 {
        &[CMD_MIC_OPEN, 0x00]
    } else {
        &[CMD_MIC_OPEN, 0x00, codec_byte]
    };
    if let Err(err) = tx_ch.write(open_cmd).await {
        warn!(instance = %instance_id, "ATVV MIC_OPEN write failed: {err}");
        mic.release(instance_id);
    } else {
        state.mic_active = true;
        state.frame_count = 0;
        daemon_state.update_instance(instance_id, |i| i.active_audio = true);
    }
}

fn handle_rx_packet(
    pkt: &[u8],
    instance_id: &InstanceId,
    profile: &Profile,
    mic: &Arc<VirtualMicWriter>,
    daemon_state: &Arc<DaemonState>,
    state: &mut AtvvSessionState,
) {
    if state.frame_count == 0 && state.rx_accum.is_empty() {
        debug!(
            instance = %instance_id,
            pkt_len = pkt.len(),
            expected_frame = state.bytes_per_frame,
            "First ATVV RX notification"
        );
    }

    state.rx_accum.extend_from_slice(pkt);
    let frame_len = state.bytes_per_frame;
    let mut consumed = 0;

    while state.rx_accum.len() - consumed >= frame_len {
        let mut frame = std::mem::take(&mut state.frame_buf);
        frame.clear();
        frame.extend_from_slice(&state.rx_accum[consumed..consumed + frame_len]);
        consumed += frame_len;
        decode_and_push_frame(&frame, instance_id, profile, mic, daemon_state, state);
        state.frame_buf = frame;
    }
    if consumed == state.rx_accum.len() {
        state.rx_accum.clear();
    } else if consumed > 0 {
        state.rx_accum.drain(..consumed);
    }
}

fn decode_and_push_frame(
    frame_bytes: &[u8],
    instance_id: &InstanceId,
    profile: &Profile,
    mic: &Arc<VirtualMicWriter>,
    daemon_state: &Arc<DaemonState>,
    state: &mut AtvvSessionState,
) {
    state.pcm_buf.clear();
    let seq = if state.protocol_major >= 1 {
        // ATVV v1.0 streams headerless IMA-ADPCM frames with continuous decoder state.
        state
            .decoder
            .decode_raw_bytes(frame_bytes, &mut state.pcm_buf);
        u16::try_from(state.frame_count & 0xffff).unwrap_or(0)
    } else {
        let Ok(frame) = deframe_atvv_6b(frame_bytes) else {
            debug!(instance = %instance_id, len = frame_bytes.len(), "Ignoring malformed ATVV v0.4 frame");
            return;
        };
        state.decoder.decode_atvv_frame(&frame, &mut state.pcm_buf);
        frame.sequence
    };

    let out_samples: &mut [i16] = if state.sample_rate == 8_000 {
        state.upsample_buf.clear();
        upsample_8k_to_16k(&state.pcm_buf, &mut state.upsample_buf);
        &mut state.upsample_buf
    } else {
        &mut state.pcm_buf
    };

    let gain_db = daemon_state.effective_gain_db(instance_id, profile.audio.default_gain_db);
    apply_gain_db(out_samples, gain_db);
    let pushed = mic.push_samples(instance_id, out_samples);
    if let Some(writer) = state.vinput_pipe.as_mut() {
        state.pcm_bytes.clear();
        state.pcm_bytes.reserve(out_samples.len() * 2);
        for &s in out_samples.iter() {
            state.pcm_bytes.extend_from_slice(&s.to_le_bytes());
        }
        if let Err(err) = writer.write_all(&state.pcm_bytes) {
            warn!(instance = %instance_id, "vinput_sync PCM pipe closed: {err}");
            state.vinput_pipe = None;
        }
    }
    state.frame_count += 1;

    // The meter is a visual indicator; ~15 Hz is smooth while avoiding a full
    // D-Bus delivery and GUI repaint for every other decoded frame.
    let emit_level = state.frame_count % 4 == 1;
    let level_db = emit_level.then(|| rms_db(out_samples));
    if let Some(level_db) = level_db {
        daemon_state.emit_audio_level(instance_id, true, level_db);
        if state.frame_count == 1 {
            info!(
                instance = %instance_id,
                seq,
                pushed,
                rms_db = %format_args!("{level_db:.1}"),
                "ATVV first audio frame decoded"
            );
        }
    }
}

fn next_reconnect_delay(current: Duration) -> Duration {
    current.saturating_mul(2).min(RECONNECT_MAX_DELAY)
}

fn start_vinput_stream(enabled: bool) -> Option<PipeWriter> {
    if !enabled {
        return None;
    }
    let (reader, writer) = match std::io::pipe() {
        Ok(pair) => pair,
        Err(err) => {
            warn!("vinput_sync: failed to create PCM pipe: {err}");
            return None;
        }
    };
    let read_fd = zbus::zvariant::OwnedFd::from(StdOwnedFd::from(reader));
    tokio::spawn(async move {
        let Ok(conn) = zbus::Connection::session().await else {
            warn!("vinput_sync: session D-Bus unavailable");
            return;
        };
        // `org.vinput.Daemon.TranscribeStream(fd: h, scene_id: s, ime: b) -> s`
        // consumes raw 16 kHz mono S16_LE PCM directly from `fd` and commits via IME on EOF.
        if let Err(err) = conn
            .call_method(
                Some("org.vinput.Daemon"),
                "/org/vinput/Daemon",
                Some("org.vinput.Daemon"),
                "TranscribeStream",
                &(read_fd, "", true),
            )
            .await
        {
            warn!("vinput_sync TranscribeStream failed: {err}");
        }
    });
    Some(writer)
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
