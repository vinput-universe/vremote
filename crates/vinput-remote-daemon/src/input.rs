//! `evdev` hotplug discovery, optional `EVIOCGRAB`, `GestureFsm` execution,
//! and action dispatch (`uinput` virtual keyboard, `vinput` CLI, `shell`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, Device, EventSummary, InputEvent, KeyCode};
use tokio::process::Command;
use tokio::sync::{Mutex, watch};
use tracing::{debug, info, warn};
use vinput_remote_core::gesture::{GestureEvent, GestureFsm, GestureTiming};
use vinput_remote_core::profile::{
    Action, Binding, BusType, DeviceFingerprint, InstanceId, Profile, select_best_profile,
};

/// Periodically scan `/dev/input/event*` for matching remotes and spawn per-node workers.
pub async fn run_input_manager(
    profiles: Arc<Vec<Profile>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let uinput = match create_virtual_keyboard() {
        Ok(dev) => Some(Arc::new(Mutex::new(dev))),
        Err(err) => {
            warn!("Virtual /dev/uinput keyboard unavailable (key actions disabled): {err}");
            None
        }
    };

    let active_paths = Arc::new(Mutex::new(HashSet::<PathBuf>::new()));
    let mut permission_warned = false;

    loop {
        scan_evdev_nodes(
            &profiles,
            &active_paths,
            uinput.as_ref(),
            &shutdown_rx,
            &mut permission_warned,
        )
        .await;

        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }

    info!("evdev input manager stopped");
}

async fn scan_evdev_nodes(
    profiles: &Arc<Vec<Profile>>,
    active_paths: &Arc<Mutex<HashSet<PathBuf>>>,
    uinput: Option<&Arc<Mutex<VirtualDevice>>>,
    shutdown_rx: &watch::Receiver<bool>,
    permission_warned: &mut bool,
) {
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.starts_with("event") {
            continue;
        }
        if active_paths.lock().await.contains(&path) {
            continue;
        }

        let dev = match Device::open(&path) {
            Ok(d) => d,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                if !*permission_warned {
                    *permission_warned = true;
                    debug!(
                        "Skipping unreadable /dev/input/event* nodes (install udev TAG+=\"uaccess\" rules for whitelisted remotes)"
                    );
                }
                continue;
            }
            Err(_) => continue,
        };

        let Some((instance_id, profile)) = match_evdev_device(&dev, profiles) else {
            continue;
        };

        active_paths.lock().await.insert(path.clone());
        let active_paths_clone = Arc::clone(active_paths);
        let uinput_clone = uinput.map(Arc::clone);
        let shutdown_clone = shutdown_rx.clone();

        tokio::spawn(async move {
            run_evdev_device(
                path.clone(),
                dev,
                instance_id,
                profile,
                uinput_clone,
                shutdown_clone,
            )
            .await;
            active_paths_clone.lock().await.remove(&path);
        });
    }
}

fn match_evdev_device(dev: &Device, profiles: &[Profile]) -> Option<(InstanceId, Profile)> {
    let input_id = dev.input_id();
    let bustype_raw = input_id.bus_type().0;
    let bus = match bustype_raw {
        0x0005 => BusType::Bluetooth,
        0x0003 => BusType::Usb,
        _ => return None,
    };

    let vid = format!("{:04x}", input_id.vendor());
    let pid = format!("{:04x}", input_id.product());
    let version = format!("{:04x}", input_id.version());
    let bustype = format!("{bustype_raw:04x}");
    let name = dev.name().map(ToOwned::to_owned);

    let fp = DeviceFingerprint {
        bus,
        bustype,
        vid: vid.clone(),
        pid: pid.clone(),
        version: Some(version),
        model_number: None,
        name,
        service_uuids: Vec::new(),
    };

    // Require explicit VID/PID match for evdev nodes (never grab generic keyboards).
    let matched = profiles
        .iter()
        .filter(|p| p.match_rule.vid.is_some() && p.match_rule.pid.is_some())
        .filter_map(|p| {
            // Ignore BLE-only model_number/service_uuid when matching on evdev alone.
            let mut relaxed = p.clone();
            relaxed.match_rule.model_number = None;
            relaxed.match_rule.service_uuid = None;
            relaxed.match_score(&fp).map(|score| (score, p))
        })
        .max_by_key(|(score, _)| *score)
        .map(|(_, p)| p)
        .or_else(|| select_best_profile(profiles, &fp).filter(|p| p.match_rule.vid.is_some()))?;

    let uniq = dev
        .unique_name()
        .or_else(|| dev.physical_path())
        .unwrap_or("unknown");
    let instance_id = InstanceId::new(bus, &vid, &pid, uniq);
    Some((instance_id, matched.clone()))
}

fn try_grab_device(
    dev: &mut Device,
    profile: &Profile,
    instance_id: &InstanceId,
    path: &std::path::Path,
) {
    if !profile.input.grab {
        return;
    }
    if let Err(err) = dev.grab() {
        warn!(instance = %instance_id, path = %path.display(), "EVIOCGRAB failed: {err}");
    } else {
        info!(
            instance = %instance_id,
            profile = %profile.meta.id,
            path = %path.display(),
            "Grabbed evdev remote"
        );
    }
}

async fn run_evdev_device(
    path: PathBuf,
    mut dev: Device,
    instance_id: InstanceId,
    profile: Profile,
    uinput: Option<Arc<Mutex<VirtualDevice>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    try_grab_device(&mut dev, &profile, &instance_id, &path);

    let key_map: HashMap<KeyCode, String> = profile
        .input
        .buttons
        .iter()
        .filter_map(|b| KeyCode::from_str(&b.evdev).ok().map(|k| (k, b.id.clone())))
        .collect();

    let timing = GestureTiming {
        double_tap_ms: profile.input.double_tap_ms,
        hold_ms: profile.input.hold_ms,
        chord_window_ms: profile.input.chord_window_ms,
    };
    let mut fsm = GestureFsm::new(timing, &profile.input.bindings);
    let epoch = Instant::now();

    let mut stream = match dev.into_event_stream() {
        Ok(s) => s,
        Err(err) => {
            warn!(instance = %instance_id, "Failed to create async evdev stream: {err}");
            return;
        }
    };

    loop {
        let now_ms = elapsed_ms(epoch);
        let sleep_dur = fsm
            .next_deadline_ms()
            .map_or(Duration::from_secs(3600), |deadline| {
                Duration::from_millis(deadline.saturating_sub(now_ms))
            });

        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            () = tokio::time::sleep(sleep_dur) => {
                let events = fsm.poll_timeouts(elapsed_ms(epoch));
                dispatch_gestures(&events, &profile.input.bindings, &instance_id, uinput.as_ref()).await;
            }
            maybe_evt = stream.next_event() => {
                match maybe_evt {
                    Ok(evt) => {
                        handle_evdev_event(
                            evt,
                            &key_map,
                            &mut fsm,
                            epoch,
                            &profile.input.bindings,
                            &instance_id,
                            uinput.as_ref(),
                        )
                        .await;
                    }
                    Err(err) => {
                        info!(instance = %instance_id, path = %path.display(), "evdev stream closed: {err}");
                        break;
                    }
                }
            }
        }
    }
}

async fn handle_evdev_event(
    evt: InputEvent,
    key_map: &HashMap<KeyCode, String>,
    fsm: &mut GestureFsm,
    epoch: Instant,
    bindings: &[Binding],
    instance_id: &InstanceId,
    uinput: Option<&Arc<Mutex<VirtualDevice>>>,
) {
    let EventSummary::Key(_, code, val) = evt.destructure() else {
        return;
    };
    if val == 2 {
        return; // ignore kernel auto-repeat
    }
    let down = val == 1;
    if let Some(btn_id) = key_map.get(&code) {
        debug!(instance = %instance_id, button = btn_id, down, "Button event");
        let events = fsm.on_button(btn_id, down, elapsed_ms(epoch));
        dispatch_gestures(&events, bindings, instance_id, uinput).await;
    } else {
        debug!(instance = %instance_id, ?code, down, "Unmapped evdev key");
    }
}

fn elapsed_ms(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn dispatch_gestures(
    events: &[GestureEvent],
    bindings: &[Binding],
    instance_id: &InstanceId,
    uinput: Option<&Arc<Mutex<VirtualDevice>>>,
) {
    for evt in events {
        info!(
            instance = %instance_id,
            target = %evt.target,
            gesture = ?evt.kind,
            "Gesture triggered"
        );
        for binding in bindings {
            if binding.on == evt.target && binding.gesture == evt.kind {
                execute_action(&binding.action, uinput).await;
            }
        }
    }
}

async fn execute_action(action: &Action, uinput: Option<&Arc<Mutex<VirtualDevice>>>) {
    match action {
        Action::Vinput { cmd, mode, ime } => {
            let mut args = vec![cmd.clone()];
            if let Some(m) = mode {
                args.push("--mode".into());
                args.push(m.clone());
            }
            if *ime {
                args.push("--ime".into());
            }
            if let Err(err) = Command::new("vinput").args(&args).spawn() {
                warn!("Failed to invoke vinput {:?}: {err}", args);
            }
        }
        Action::Key { keys } => {
            let Some(uinput_dev) = uinput else {
                warn!("Skipping key action {:?}: /dev/uinput unavailable", keys);
                return;
            };
            let codes: Vec<KeyCode> = keys
                .iter()
                .filter_map(|k| KeyCode::from_str(k).ok())
                .collect();
            if codes.is_empty() {
                return;
            }
            let mut dev = uinput_dev.lock().await;
            let press: Vec<InputEvent> =
                codes.iter().map(|&c| InputEvent::new(1, c.0, 1)).collect();
            let release: Vec<InputEvent> = codes
                .iter()
                .rev()
                .map(|&c| InputEvent::new(1, c.0, 0))
                .collect();
            let _ = dev.emit(&press);
            let _ = dev.emit(&release);
        }
        Action::Shell { command } => {
            if let Some((prog, args)) = command.split_first()
                && let Err(err) = Command::new(prog).args(args).spawn()
            {
                warn!("Failed to spawn shell action '{prog}': {err}");
            }
        }
        Action::None => {}
    }
}

fn create_virtual_keyboard() -> std::io::Result<VirtualDevice> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for code in 1..=248_u16 {
        keys.insert(KeyCode::new(code));
    }
    VirtualDevice::builder()?
        .name("vinput-remote Virtual Keyboard")
        .with_keys(&keys)?
        .build()
}
