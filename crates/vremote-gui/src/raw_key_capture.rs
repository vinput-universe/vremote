//! Native Wayland (`wl_keyboard`) and X11 (`x11rb`) raw Linux evdev keycode capture.
//!
//! Captures the exact physical Linux `KEY_*` codes (including distinct Left/Right
//! Shift, Alt, Ctrl, and Super keys, plus custom xkb-remapped keys) without requiring
//! root privileges or the `input` user group.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use evdev::KeyCode;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tokio::sync::mpsc;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use x11rb::connection::Connection as X11Connection;
use x11rb::protocol::Event as X11Event;
use x11rb::protocol::xproto::{
    ConnectionExt as X11Ext, CreateWindowAux, EventMask, GrabMode, WindowClass,
};

/// Live updates streamed from the native key-capture thread to the GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureUpdate {
    /// Currently held modifier `KEY_*` names while waiting for a main key or release.
    Pending(Vec<String>),
    /// Final captured `KEY_*` sequence (combo or standalone modifier).
    Completed(Vec<String>),
    /// Capture cancelled by the user, loss of focus, or a backend failure.
    Cancelled,
}

/// Handle to an active background native capture session.
pub struct CaptureSession {
    rx: mpsc::UnboundedReceiver<CaptureUpdate>,
    cancel: Arc<AtomicBool>,
}

impl std::fmt::Debug for CaptureSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureSession").finish_non_exhaustive()
    }
}

impl CaptureSession {
    #[allow(dead_code)]
    pub async fn next_update(&mut self) -> CaptureUpdate {
        self.rx.recv().await.unwrap_or(CaptureUpdate::Cancelled)
    }

    /// Blocking receive for bridging into a non-async event loop thread.
    pub fn blocking_next_update(&mut self) -> CaptureUpdate {
        self.rx.blocking_recv().unwrap_or(CaptureUpdate::Cancelled)
    }

    /// Return a cloneable cancellation flag for aborting an in-flight capture.
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// Request cancellation of the active capture session.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Spawn a native Wayland or X11 raw evdev keycode capture session.
pub fn start_raw_capture() -> CaptureSession {
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);

    let _ = thread::Builder::new()
        .name("vremote-key-capture".into())
        .spawn(move || {
            let ok = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                capture_wayland(&tx, &cancel_bg)
            } else if std::env::var_os("DISPLAY").is_some() {
                capture_x11(&tx, &cancel_bg)
            } else {
                false
            };
            if !ok {
                let _ = tx.send(CaptureUpdate::Cancelled);
            }
        });

    CaptureSession { rx, cancel }
}

/// Shared key-press/release state machine producing exact Linux evdev `KEY_*` names.
#[derive(Debug, Default)]
struct RawKeyStateMachine {
    held_mods: Vec<u16>,
    peak_mods: Vec<u16>,
}

impl RawKeyStateMachine {
    fn on_key(&mut self, evdev_code: u16, pressed: bool) -> Option<CaptureUpdate> {
        if evdev_code == 0 {
            return None;
        }
        if pressed {
            if is_modifier_code(evdev_code) {
                if !self.held_mods.contains(&evdev_code) {
                    self.held_mods.push(evdev_code);
                }
                if !self.peak_mods.contains(&evdev_code) {
                    self.peak_mods.push(evdev_code);
                }
                return Some(CaptureUpdate::Pending(codes_to_names(&self.peak_mods)));
            }
            let mut all = self.peak_mods.clone();
            if !all.contains(&evdev_code) {
                all.push(evdev_code);
            }
            return Some(CaptureUpdate::Completed(codes_to_names(&all)));
        }

        // Key release
        self.held_mods.retain(|&c| c != evdev_code);
        if self.held_mods.is_empty() && !self.peak_mods.is_empty() {
            let mods = std::mem::take(&mut self.peak_mods);
            return Some(CaptureUpdate::Completed(codes_to_names(&mods)));
        }
        None
    }
}

const fn is_modifier_code(code: u16) -> bool {
    matches!(
        KeyCode(code),
        KeyCode::KEY_LEFTCTRL
            | KeyCode::KEY_RIGHTCTRL
            | KeyCode::KEY_LEFTSHIFT
            | KeyCode::KEY_RIGHTSHIFT
            | KeyCode::KEY_LEFTALT
            | KeyCode::KEY_RIGHTALT
            | KeyCode::KEY_LEFTMETA
            | KeyCode::KEY_RIGHTMETA
    )
}

fn codes_to_names(codes: &[u16]) -> Vec<String> {
    codes
        .iter()
        .map(|&c| format!("{:?}", KeyCode::new(c)))
        .collect()
}

// ---------------------------------------------------------------------------
// Wayland backend (`wl_keyboard::Event::Key` yields exact Linux evdev codes)
// ---------------------------------------------------------------------------

struct WaylandCaptureState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    surface: Option<wl_surface::WlSurface>,
    buffer: Option<wl_buffer::WlBuffer>,
    focused_once: bool,
    done: bool,
    fsm: RawKeyStateMachine,
    tx: mpsc::UnboundedSender<CaptureUpdate>,
}

fn capture_wayland(tx: &mpsc::UnboundedSender<CaptureUpdate>, cancel: &Arc<AtomicBool>) -> bool {
    let Ok(conn) = Connection::connect_to_env() else {
        return false;
    };
    let mut event_queue = conn.new_event_queue::<WaylandCaptureState>();
    let qh = event_queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut state = WaylandCaptureState {
        compositor: None,
        shm: None,
        layer_shell: None,
        wm_base: None,
        seat: None,
        keyboard: None,
        surface: None,
        buffer: None,
        focused_once: false,
        done: false,
        fsm: RawKeyStateMachine::default(),
        tx: tx.clone(),
    };

    if event_queue.roundtrip(&mut state).is_err() {
        return false;
    }

    let (Some(compositor), Some(shm)) = (&state.compositor, &state.shm) else {
        return false;
    };

    let Ok(shm_file) = create_transparent_shm_file() else {
        return false;
    };
    let pool = shm.create_pool(shm_file.as_fd(), 16, &qh, ());
    let buffer = pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Argb8888, &qh, ());
    let surface = compositor.create_surface(&qh, ());

    // Prefer `zwlr_layer_shell_v1` Overlay (never enters tiling layout on Niri/Hyprland/Sway).
    // Fall back to fixed-size `xdg_toplevel` on compositors without layer-shell (e.g. GNOME).
    let _role_guard: (
        Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
        Option<(xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel)>,
    ) = if let Some(layer_shell) = &state.layer_shell {
        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Overlay,
            "vremote-key-capture".into(),
            &qh,
            (),
        );
        layer_surface.set_size(2, 2);
        layer_surface.set_exclusive_zone(0);
        layer_surface
            .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
        surface.commit();
        (Some(layer_surface), None)
    } else if let Some(wm_base) = &state.wm_base {
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        toplevel.set_title("vremote-key-capture".into());
        toplevel.set_app_id("vremote-key-capture".into());
        toplevel.set_min_size(2, 2);
        toplevel.set_max_size(2, 2);
        surface.commit();
        (None, Some((xdg_surface, toplevel)))
    } else {
        pool.destroy();
        return false;
    };

    state.surface = Some(surface);
    state.buffer = Some(buffer);

    // An idle, exclusive keyboard grab must also end on a mouse-only cancellation.
    while !state.done && !cancel.load(Ordering::Relaxed) {
        if event_queue.dispatch_pending(&mut state).is_err() || state.done || conn.flush().is_err()
        {
            break;
        }
        let Some(guard) = conn.prepare_read() else {
            continue;
        };
        let mut fds = [PollFd::new(&conn, PollFlags::IN)];
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 25_000_000,
        };
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => {}
            Ok(_) => {
                if guard.read().is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    if !state.done {
        let _ = tx.send(CaptureUpdate::Cancelled);
    }
    pool.destroy();
    true
}

fn create_transparent_shm_file() -> std::io::Result<std::fs::File> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let path = std::env::temp_dir().join(format!("vremote-cap-{}-{nanos}.shm", std::process::id()));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    let _ = std::fs::remove_file(&path);
    // 2x2 ARGB8888 transparent buffer (16 zero bytes)
    file.write_all(&[0_u8; 16])?;
    file.flush()?;
    Ok(file)
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandCaptureState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind(name, version.min(2), qh, ()));
                }
                "wl_seat" => {
                    state.seat = Some(registry.bind(name, version.min(5), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for WaylandCaptureState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer_surface.ack_configure(serial);
                if let (Some(surface), Some(buffer)) = (&state.surface, &state.buffer) {
                    surface.attach(Some(buffer), 0, 0);
                    surface.commit();
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.done = true;
                let _ = state.tx.send(CaptureUpdate::Cancelled);
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for WaylandCaptureState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for WaylandCaptureState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            if let (Some(surface), Some(buffer)) = (&state.surface, &state.buffer) {
                surface.attach(Some(buffer), 0, 0);
                surface.commit();
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for WaylandCaptureState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            state.done = true;
            let _ = state.tx.send(CaptureUpdate::Cancelled);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandCaptureState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
            && caps.contains(wl_seat::Capability::Keyboard)
            && state.keyboard.is_none()
        {
            state.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandCaptureState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { .. } => {
                state.focused_once = true;
            }
            wl_keyboard::Event::Leave { .. } => {
                if state.focused_once && !state.done {
                    state.done = true;
                    let _ = state.tx.send(CaptureUpdate::Cancelled);
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(key_state),
                ..
            } => {
                let pressed = key_state == wl_keyboard::KeyState::Pressed;
                if let Ok(code) = u16::try_from(key)
                    && let Some(update) = state.fsm.on_key(code, pressed)
                {
                    let finished = matches!(
                        update,
                        CaptureUpdate::Completed(_) | CaptureUpdate::Cancelled
                    );
                    let _ = state.tx.send(update);
                    if finished {
                        state.done = true;
                    }
                }
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(WaylandCaptureState: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(WaylandCaptureState: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(WaylandCaptureState: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(WaylandCaptureState: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(WaylandCaptureState: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(WaylandCaptureState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

// ---------------------------------------------------------------------------
// X11 backend (`KeyPress`/`KeyRelease` detail = Linux evdev code + 8)
// ---------------------------------------------------------------------------

fn capture_x11(tx: &mpsc::UnboundedSender<CaptureUpdate>, cancel: &Arc<AtomicBool>) -> bool {
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return false;
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return false;
    };
    let Ok(win) = conn.generate_id() else {
        return false;
    };
    let aux = CreateWindowAux::new().event_mask(EventMask::KEY_PRESS | EventMask::KEY_RELEASE);
    if conn
        .create_window(
            0,
            win,
            screen.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &aux,
        )
        .is_err()
        || conn.map_window(win).is_err()
        || conn
            .grab_keyboard(
                false,
                win,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .is_err()
        || conn.flush().is_err()
    {
        return false;
    }

    let mut fsm = RawKeyStateMachine::default();
    let mut done = false;

    while !done && !cancel.load(Ordering::Relaxed) {
        match conn.poll_for_event() {
            Ok(Some(X11Event::KeyPress(e))) => {
                let code = u16::from(e.detail.saturating_sub(8));
                if let Some(update) = fsm.on_key(code, true) {
                    done = matches!(
                        update,
                        CaptureUpdate::Completed(_) | CaptureUpdate::Cancelled
                    );
                    let _ = tx.send(update);
                }
            }
            Ok(Some(X11Event::KeyRelease(e))) => {
                let code = u16::from(e.detail.saturating_sub(8));
                if let Some(update) = fsm.on_key(code, false) {
                    done = matches!(
                        update,
                        CaptureUpdate::Completed(_) | CaptureUpdate::Cancelled
                    );
                    let _ = tx.send(update);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(12)),
            Err(_) => break,
        }
    }

    let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();

    if !done {
        let _ = tx.send(CaptureUpdate::Cancelled);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_left_and_right_modifiers_and_combos() {
        let mut fsm = RawKeyStateMachine::default();
        assert_eq!(
            fsm.on_key(KeyCode::KEY_RIGHTSHIFT.0, true),
            Some(CaptureUpdate::Pending(vec!["KEY_RIGHTSHIFT".into()]))
        );
        assert_eq!(
            fsm.on_key(KeyCode::KEY_RIGHTSHIFT.0, false),
            Some(CaptureUpdate::Completed(vec!["KEY_RIGHTSHIFT".into()]))
        );

        let mut combo = RawKeyStateMachine::default();
        assert!(combo.on_key(KeyCode::KEY_RIGHTCTRL.0, true).is_some());
        assert!(combo.on_key(KeyCode::KEY_LEFTALT.0, true).is_some());
        assert_eq!(
            combo.on_key(KeyCode::KEY_V.0, true),
            Some(CaptureUpdate::Completed(vec![
                "KEY_RIGHTCTRL".into(),
                "KEY_LEFTALT".into(),
                "KEY_V".into(),
            ]))
        );
    }

    #[test]
    fn escape_is_recordable_alone_and_with_modifiers() {
        let mut fsm = RawKeyStateMachine::default();
        assert_eq!(
            fsm.on_key(KeyCode::KEY_ESC.0, true),
            Some(CaptureUpdate::Completed(vec!["KEY_ESC".into()]))
        );
        assert_eq!(fsm.on_key(KeyCode::KEY_ESC.0, false), None);
        let _ = fsm.on_key(KeyCode::KEY_LEFTCTRL.0, true);
        assert_eq!(
            fsm.on_key(KeyCode::KEY_ESC.0, true),
            Some(CaptureUpdate::Completed(vec![
                "KEY_LEFTCTRL".into(),
                "KEY_ESC".into()
            ]))
        );
    }

    #[tokio::test]
    async fn capture_reports_pending_keys_then_cancels_if_the_worker_exits() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut session = CaptureSession {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let pending = CaptureUpdate::Pending(vec!["KEY_LEFTCTRL".into()]);
        assert!(tx.send(pending.clone()).is_ok());
        drop(tx);

        assert_eq!(session.next_update().await, pending);
        assert_eq!(session.next_update().await, CaptureUpdate::Cancelled);
    }

    #[test]
    fn dropping_capture_requests_keyboard_release() {
        let (_tx, rx) = mpsc::unbounded_channel();
        let cancel = Arc::new(AtomicBool::new(false));
        drop(CaptureSession {
            rx,
            cancel: Arc::clone(&cancel),
        });
        assert!(cancel.load(Ordering::Relaxed));
    }
}
