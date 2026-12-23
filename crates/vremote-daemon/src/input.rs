//! `evdev` hotplug discovery, optional `EVIOCGRAB`, `GestureFsm` execution,
//! and action dispatch (`uinput` virtual keyboard, `vinput` CLI, `shell`).

use std::collections::{HashMap, HashSet};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, Device, EventSummary, InputEvent, KeyCode};
use rustix::fs::inotify;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::process::Command;
use tokio::sync::{Mutex, watch};
use tracing::{debug, info, warn};
use vremote_core::gesture::{GestureEvent, GestureFsm, GestureTiming};
use vremote_core::profile::{
    Action, Binding, BusType, DeviceFingerprint, GestureKind, InstanceId, MicActionOp, Profile,
    select_best_evdev_profile,
};
use vremote_dbus::ButtonEventPayload;

use crate::state::DaemonState;

const INPUT_DIR: &str = "/dev/input";
const WATCH_RETRY_MIN: Duration = Duration::from_millis(200);
const WATCH_RETRY_MAX: Duration = Duration::from_secs(5);

type InputWatcher = AsyncFd<OwnedFd>;

#[allow(unsafe_code)]
fn register_readable(fd: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: `OwnedFd` uniquely owns a valid open descriptor and keeps it open
    // for the entire lifetime of the returned `AsyncFd`, which takes ownership
    // and always observes that same descriptor.
    Ok(unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?)
}

fn create_input_watcher() -> io::Result<InputWatcher> {
    let inotify_fd = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)?;
    let mask = inotify::WatchFlags::CREATE
        | inotify::WatchFlags::DELETE
        | inotify::WatchFlags::ATTRIB
        | inotify::WatchFlags::MOVED_FROM
        | inotify::WatchFlags::MOVED_TO
        | inotify::WatchFlags::DELETE_SELF
        | inotify::WatchFlags::MOVE_SELF;
    inotify::add_watch(&inotify_fd, INPUT_DIR, mask)?;
    register_readable(inotify_fd)
}

async fn next_input_change(watcher: &InputWatcher) -> io::Result<()> {
    let mut buf = [MaybeUninit::uninit(); 4096];
    let mut relevant = false;
    loop {
        let mut guard = watcher.readable().await?;
        match guard.try_io(|inner| drain_inotify_events(inner.get_ref(), &mut buf, &mut relevant)) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(_would_block) => {
                if relevant {
                    return Ok(());
                }
            }
        }
    }
}

fn drain_inotify_events(
    inotify_fd: &OwnedFd,
    buf: &mut [MaybeUninit<u8>],
    relevant: &mut bool,
) -> io::Result<()> {
    let mut reader = inotify::Reader::new(inotify_fd, buf);
    loop {
        match reader.next() {
            Ok(event) => {
                let flags = event.events();
                if flags.intersects(
                    inotify::ReadFlags::IGNORED
                        | inotify::ReadFlags::UNMOUNT
                        | inotify::ReadFlags::DELETE_SELF
                        | inotify::ReadFlags::MOVE_SELF,
                ) {
                    return Err(io::ErrorKind::NotFound.into());
                }
                if flags.contains(inotify::ReadFlags::QUEUE_OVERFLOW)
                    || event
                        .file_name()
                        .is_some_and(|name| name.to_bytes().starts_with(b"event"))
                {
                    *relevant = true;
                }
            }
            Err(rustix::io::Errno::WOULDBLOCK) => {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Err(err) => return Err(err.into()),
        }
    }
}

async fn wait_for_input_watcher(
    wake_rx: &mut tokio::sync::mpsc::Receiver<()>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Option<InputWatcher> {
    let mut retry_delay = WATCH_RETRY_MIN;
    loop {
        match create_input_watcher() {
            Ok(watcher) => return Some(watcher),
            Err(err) => debug!(error = %err, "evdev watcher unavailable; retrying"),
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return None;
                }
            }
            () = tokio::time::sleep(retry_delay) => {}
            _ = wake_rx.recv() => {}
        }
        retry_delay = retry_delay.saturating_mul(2).min(WATCH_RETRY_MAX);
    }
}

/// Scan `/dev/input/event*` for matching remotes and spawn per-node workers.
pub async fn run_input_manager(
    profiles: Arc<Vec<Profile>>,
    daemon_state: Arc<DaemonState>,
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
    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::channel::<()>(1);
    let mut watcher: Option<InputWatcher> = None;

    loop {
        if watcher.is_none() {
            let Some(created) = wait_for_input_watcher(&mut wake_rx, &mut shutdown_rx).await else {
                break;
            };
            watcher = Some(created);
            scan_evdev_nodes(
                &profiles,
                &active_paths,
                uinput.as_ref(),
                &daemon_state,
                &shutdown_rx,
                &mut permission_warned,
                &wake_tx,
            )
            .await;
        }
        let Some(active_watcher) = watcher.as_ref() else {
            continue;
        };
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            event = next_input_change(active_watcher) => match event {
                Ok(()) => {
                    scan_evdev_nodes(
                        &profiles,
                        &active_paths,
                        uinput.as_ref(),
                        &daemon_state,
                        &shutdown_rx,
                        &mut permission_warned,
                        &wake_tx,
                    )
                    .await;
                }
                Err(err) => {
                    debug!(error = %err, "evdev watch invalidated; re-arming");
                    watcher = None;
                }
            },
            _ = wake_rx.recv() => {
                scan_evdev_nodes(
                    &profiles,
                    &active_paths,
                    uinput.as_ref(),
                    &daemon_state,
                    &shutdown_rx,
                    &mut permission_warned,
                    &wake_tx,
                )
                .await;
            }
        }
    }

    info!("evdev input manager stopped");
}

async fn scan_evdev_nodes(
    profiles: &Arc<Vec<Profile>>,
    active_paths: &Arc<Mutex<HashSet<PathBuf>>>,
    uinput: Option<&Arc<Mutex<VirtualDevice>>>,
    daemon_state: &Arc<DaemonState>,
    shutdown_rx: &watch::Receiver<bool>,
    permission_warned: &mut bool,
    wake_tx: &tokio::sync::mpsc::Sender<()>,
) {
    let Ok(entries) = std::fs::read_dir(INPUT_DIR) else {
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
        let daemon_state_clone = Arc::clone(daemon_state);
        let shutdown_clone = shutdown_rx.clone();
        let wake_clone = wake_tx.clone();

        tokio::spawn(async move {
            run_evdev_device(
                path.clone(),
                dev,
                instance_id,
                profile,
                uinput_clone,
                daemon_state_clone,
                shutdown_clone,
            )
            .await;
            active_paths_clone.lock().await.remove(&path);
            let _ = wake_clone.try_send(());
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

    let matched = select_best_evdev_profile(profiles, &fp)?;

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
) -> bool {
    if !profile.input.grab {
        return false;
    }
    if let Err(err) = dev.grab() {
        warn!(instance = %instance_id, path = %path.display(), "EVIOCGRAB failed: {err}");
        false
    } else {
        info!(
            instance = %instance_id,
            profile = %profile.meta.id,
            path = %path.display(),
            "Grabbed evdev remote"
        );
        true
    }
}

/// Pure in-process input pipeline mapping raw `evdev` key codes through `GestureFsm`,
/// `Learn Mode` suppression, and `User Override` resolution into concrete [`Action`]s.
struct InputProcessor {
    instance_id: InstanceId,
    key_map: HashMap<KeyCode, String>,
    fsm: GestureFsm,
    default_bindings: Vec<Binding>,
    daemon_state: Arc<DaemonState>,
}

impl InputProcessor {
    fn new(instance_id: InstanceId, profile: &Profile, daemon_state: Arc<DaemonState>) -> Self {
        let key_map = profile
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
        let fsm = GestureFsm::new(timing, &profile.input.bindings);
        Self {
            instance_id,
            key_map,
            fsm,
            default_bindings: profile.input.bindings.clone(),
            daemon_state,
        }
    }

    fn next_deadline_ms(&self) -> Option<u64> {
        self.fsm.next_deadline_ms()
    }

    fn on_key_event(&mut self, code: KeyCode, value: i32, ts_ms: u64) -> Vec<Action> {
        if value == 2 {
            return Vec::new(); // ignore kernel auto-repeat
        }
        let down = value == 1;
        let raw_code = format!("{code:?}");
        let btn_id = self.key_map.get(&code).cloned().unwrap_or_default();

        self.daemon_state.emit_button_event(ButtonEventPayload {
            instance_id: self.instance_id.as_str().to_owned(),
            button_id: btn_id.clone(),
            raw_code,
            phase: if down { "down".into() } else { "up".into() },
            gesture: String::new(),
            target: btn_id.clone(),
            timestamp_ms: ts_ms,
        });

        if btn_id.is_empty() {
            debug!(instance = %self.instance_id, ?code, down, "Unmapped evdev key");
            return Vec::new();
        }

        debug!(instance = %self.instance_id, button = %btn_id, down, "Button event");
        let events = self.fsm.on_button(&btn_id, down, ts_ms);
        self.resolve_gestures(&events, ts_ms)
    }

    fn poll_timeouts(&mut self, ts_ms: u64) -> Vec<Action> {
        let events = self.fsm.poll_timeouts(ts_ms);
        self.resolve_gestures(&events, ts_ms)
    }

    fn resolve_gestures(&self, events: &[GestureEvent], timestamp_ms: u64) -> Vec<Action> {
        let learning = self.daemon_state.is_learning(&self.instance_id);
        let mut actions = Vec::new();
        for evt in events {
            info!(
                instance = %self.instance_id,
                target = %evt.target,
                gesture = ?evt.kind,
                learning,
                "Gesture triggered"
            );
            self.daemon_state.emit_button_event(ButtonEventPayload {
                instance_id: self.instance_id.as_str().to_owned(),
                button_id: evt.target.clone(),
                raw_code: String::new(),
                phase: "gesture".into(),
                gesture: gesture_str(evt.kind).into(),
                target: evt.target.clone(),
                timestamp_ms,
            });
            if learning {
                continue;
            }
            if let Some(action) = self.daemon_state.resolve_action(
                &self.instance_id,
                &evt.target,
                evt.kind,
                &self.default_bindings,
            ) {
                actions.push(action);
            }
        }
        actions
    }
}

async fn run_evdev_device(
    path: PathBuf,
    mut dev: Device,
    instance_id: InstanceId,
    profile: Profile,
    uinput: Option<Arc<Mutex<VirtualDevice>>>,
    daemon_state: Arc<DaemonState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let grabbed = try_grab_device(&mut dev, &profile, &instance_id, &path);
    daemon_state.set_evdev_grabbed(&instance_id, &profile.meta.id, grabbed);

    let mut processor =
        InputProcessor::new(instance_id.clone(), &profile, Arc::clone(&daemon_state));
    let epoch = Instant::now();

    let mut stream = match dev.into_event_stream() {
        Ok(s) => s,
        Err(err) => {
            warn!(instance = %instance_id, "Failed to create async evdev stream: {err}");
            daemon_state.set_evdev_grabbed(&instance_id, &profile.meta.id, false);
            return;
        }
    };

    loop {
        let now_ms = elapsed_ms(epoch);
        let sleep_dur = processor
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
                let ts = elapsed_ms(epoch);
                for action in processor.poll_timeouts(ts) {
                    execute_action(&instance_id, &action, &daemon_state, uinput.as_ref()).await;
                }
            }
            maybe_evt = stream.next_event() => {
                match maybe_evt {
                    Ok(evt) => {
                        if let EventSummary::Key(_, code, val) = evt.destructure() {
                            let ts = elapsed_ms(epoch);
                            for action in processor.on_key_event(code, val, ts) {
                                execute_action(&instance_id, &action, &daemon_state, uinput.as_ref()).await;
                            }
                        }
                    }
                    Err(err) => {
                        info!(instance = %instance_id, path = %path.display(), "evdev stream closed: {err}");
                        break;
                    }
                }
            }
        }
    }

    daemon_state.set_evdev_grabbed(&instance_id, &profile.meta.id, false);
}

fn elapsed_ms(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

const fn gesture_str(kind: GestureKind) -> &'static str {
    match kind {
        GestureKind::Tap => "tap",
        GestureKind::DoubleTap => "double_tap",
        GestureKind::Hold => "hold",
    }
}

async fn execute_action(
    instance_id: &InstanceId,
    action: &Action,
    daemon_state: &Arc<DaemonState>,
    uinput: Option<&Arc<Mutex<VirtualDevice>>>,
) {
    match action {
        Action::Mic { op } => execute_mic_action(instance_id, *op, daemon_state).await,
        Action::Key { keys } => {
            emit_virtual_keys(keys, uinput).await;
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

async fn execute_mic_action(
    instance_id: &InstanceId,
    op: MicActionOp,
    daemon_state: &Arc<DaemonState>,
) {
    match op {
        MicActionOp::ToggleVinputSync => {
            let next = !daemon_state.vinput_sync();
            daemon_state.set_vinput_sync(next);
            info!(enabled = next, "Toggled vinput_sync via remote button");
        }
        MicActionOp::ToggleCapture => {
            match daemon_state.request_toggle_capture(instance_id).await {
                Ok(active) => {
                    info!(instance = %instance_id, active, "Toggled mic capture via remote button");
                }
                Err(err) => {
                    warn!(instance = %instance_id, "ToggleCapture rejected: {err}");
                }
            }
        }
        MicActionOp::ToggleMute => {
            if let Some(muted) = daemon_state.toggle_mic_muted(instance_id) {
                info!(instance = %instance_id, muted, "Toggled host-side mic mute via remote button");
            } else {
                warn!(instance = %instance_id, "ToggleMute ignored: instance not registered");
            }
        }
        MicActionOp::HoldToTalk => {
            debug!(instance = %instance_id, "HoldToTalk gesture observed (audio driven by transport)");
        }
    }
}

async fn emit_virtual_keys(keys: &[String], uinput: Option<&Arc<Mutex<VirtualDevice>>>) {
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
    let press: Vec<InputEvent> = codes.iter().map(|&c| InputEvent::new(1, c.0, 1)).collect();
    let release: Vec<InputEvent> = codes
        .iter()
        .rev()
        .map(|&c| InputEvent::new(1, c.0, 0))
        .collect();
    if let Err(err) = dev.emit(&press) {
        warn!("uinput press failed for {:?}: {err}", codes);
        return;
    }
    tokio::time::sleep(Duration::from_millis(12)).await;
    if let Err(err) = dev.emit(&release) {
        warn!("uinput release failed for {:?}: {err}", codes);
        return;
    }
    info!(?codes, "Emitted virtual key action");
}

fn create_virtual_keyboard() -> std::io::Result<VirtualDevice> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for code in 1..=248_u16 {
        keys.insert(KeyCode::new(code));
    }
    VirtualDevice::builder()?
        .name("vremote Virtual Keyboard")
        .with_keys(&keys)?
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain_batch(inotify_fd: &OwnedFd) -> io::Result<bool> {
        let mut buf = [MaybeUninit::uninit(); 1024];
        let mut relevant = false;
        match drain_inotify_events(inotify_fd, &mut buf, &mut relevant) {
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(relevant),
            Err(err) => Err(err),
            Ok(()) => Err(io::Error::other("inotify drain did not reach EOF")),
        }
    }

    #[test]
    fn inotify_filters_irrelevant_dev_input_names() -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("vremote-inotify-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let inotify_fd =
                inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)?;
            inotify::add_watch(&inotify_fd, &dir, inotify::WatchFlags::CREATE)?;
            std::fs::write(dir.join("mouse0"), b"x")?;
            assert!(!drain_batch(&inotify_fd)?);
            std::fs::write(dir.join("event7"), b"x")?;
            assert!(drain_batch(&inotify_fd)?);
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    #[test]
    fn inotify_reports_watch_invalidation() -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("vremote-inotify-rm-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let inotify_fd =
                inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)?;
            inotify::add_watch(&inotify_fd, &dir, inotify::WatchFlags::DELETE_SELF)?;
            std::fs::remove_dir_all(&dir)?;
            let mut buf = [MaybeUninit::uninit(); 1024];
            let mut relevant = false;
            let Err(err) = drain_inotify_events(&inotify_fd, &mut buf, &mut relevant) else {
                return Err("expected watch invalidation".into());
            };
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    fn sample_input_profile() -> Result<Profile, String> {
        let toml = format!(
            r#"
schema_version = "{}"

[meta]
id = "remote.test.input"
vendor = "Test"
model = "Input"

[match]
bus = "bluetooth"
bustype = "0005"
vid = "2717"
pid = "32b8"

[audio]
transport = {{ kind = "atvv", tx_uuid = "ab5e0002-5a21-4f05-bc7d-af01f617b664", rx_uuid = "ab5e0003-5a21-4f05-bc7d-af01f617b664", ctl_uuid = "ab5e0004-5a21-4f05-bc7d-af01f617b664" }}
codec = {{ kind = "ima_adpcm", preferred_sample_rate = 16000 }}

[input]
grab = true
double_tap_ms = 250
hold_ms = 400
chord_window_ms = 80

[[input.buttons]]
id = "ok"
evdev = "KEY_ENTER"

[[input.bindings]]
on = "ok"
gesture = "tap"
action = {{ type = "key", keys = ["KEY_SPACE"] }}

[[input.bindings]]
on = "ok"
gesture = "hold"
action = {{ type = "mic", op = "toggle_mute" }}
"#,
            vremote_core::CONFIG_SCHEMA_VERSION
        );
        Profile::from_toml_str(&toml).map_err(|e| e.to_string())
    }

    #[test]
    fn input_processor_ignores_autorepeat_fires_hold_and_respects_learn_mode_and_overrides()
    -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let store = vremote_core::store::LocalStore::new(
            dir.path().join("data"),
            dir.path().join("config"),
        );
        let state = Arc::new(DaemonState::with_store("test", "vremote", store));
        let id = InstanceId::new(BusType::Bluetooth, "2717", "32b8", "11:22:33");
        let profile = sample_input_profile()?;
        let mut proc = InputProcessor::new(id.clone(), &profile, Arc::clone(&state));

        // Auto-repeat (val == 2) produces no actions.
        assert!(proc.on_key_event(KeyCode::KEY_ENTER, 2, 10).is_empty());

        // Tap fires default KEY_SPACE action immediately (no double_tap configured).
        assert!(proc.on_key_event(KeyCode::KEY_ENTER, 1, 100).is_empty());
        let tap_actions = proc.on_key_event(KeyCode::KEY_ENTER, 0, 150);
        assert_eq!(
            tap_actions,
            vec![Action::Key {
                keys: vec!["KEY_SPACE".into()]
            }]
        );

        // User Override supersedes profile default.
        state.set_binding_override(
            id.as_str(),
            Binding {
                on: "ok".into(),
                gesture: GestureKind::Tap,
                action: Action::Key {
                    keys: vec!["KEY_A".into()],
                },
            },
        )?;
        assert!(proc.on_key_event(KeyCode::KEY_ENTER, 1, 300).is_empty());
        let overridden = proc.on_key_event(KeyCode::KEY_ENTER, 0, 350);
        assert_eq!(
            overridden,
            vec![Action::Key {
                keys: vec!["KEY_A".into()]
            }]
        );

        // Hold timeout triggers ToggleMute.
        assert!(proc.on_key_event(KeyCode::KEY_ENTER, 1, 1000).is_empty());
        assert_eq!(proc.next_deadline_ms(), Some(1400));
        let hold_actions = proc.poll_timeouts(1400);
        assert_eq!(
            hold_actions,
            vec![Action::Mic {
                op: MicActionOp::ToggleMute
            }]
        );
        assert!(proc.on_key_event(KeyCode::KEY_ENTER, 0, 1500).is_empty());

        // Learn Mode suppresses action execution while still running GestureFsm.
        state.set_learn_mode(id.as_str(), true);
        assert!(proc.on_key_event(KeyCode::KEY_ENTER, 1, 2000).is_empty());
        assert!(proc.on_key_event(KeyCode::KEY_ENTER, 0, 2050).is_empty());
        Ok(())
    }
}
