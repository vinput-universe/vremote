//! Native CPU-rendered configurator (`winit` + `softbuffer` + `resvg`/`tiny-skia`
//! + `freetype-rs`/`fontconfig` + `accesskit`) for `vremote`.

mod accessibility;
mod app_i18n;
mod dbus_bridge;
mod keymap;
mod raw_key_capture;
mod renderer;
mod service;
mod state;
mod svg_remote;
mod text;

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use accesskit::{Action as AkAction, NodeId};
use accesskit_winit::{Adapter as A11yAdapter, Event as A11yEvent, WindowEvent as A11yWindowEvent};
use resvg::tiny_skia::Pixmap;
use softbuffer::{Context as SoftContext, Surface as SoftSurface};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalSize};
use winit::event::{ElementState, Ime, Modifiers, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::platform::x11::WindowAttributesExtX11;
use winit::window::{CursorIcon, Window, WindowAttributes, WindowId};

use crate::accessibility::build_tree_update;
use crate::dbus_bridge::{DbusBridge, GuiBackendEvent};
use crate::raw_key_capture::{CaptureUpdate, start_raw_capture};
use crate::renderer::{ControlRole, CpuRenderer, FrameLayout, present_pixmap_to_xrgb};
use crate::service::{ServiceAction, ServiceStatus};
use crate::state::{ControlId, GuiState, StateEffect};
use crate::svg_remote::{RenderedRemoteLayout, parse_and_render_svg};

const INITIAL_WIDTH: f64 = 840.0;
const INITIAL_HEIGHT: f64 = 580.0;
const MIN_WIDTH: f64 = 640.0;
const MIN_HEIGHT: f64 = 460.0;

#[derive(Debug)]
enum UserEvent {
    Accesskit(A11yEvent),
    Backend(GuiBackendEvent),
    LayoutReady {
        profile_id: String,
        generation: u64,
        layout: Option<RenderedRemoteLayout>,
    },
    Capture {
        session_id: u64,
        update: CaptureUpdate,
    },
}

impl From<A11yEvent> for UserEvent {
    fn from(event: A11yEvent) -> Self {
        Self::Accesskit(event)
    }
}

struct WindowHost {
    window: Arc<Window>,
    surface: SoftSurface<Arc<Window>, Arc<Window>>,
    a11y: A11yAdapter,
    pixmap: Option<Pixmap>,
    ime_allowed: bool,
}

impl std::fmt::Debug for WindowHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowHost")
            .field("ime_allowed", &self.ime_allowed)
            .finish_non_exhaustive()
    }
}

struct VremoteGuiApp {
    proxy: EventLoopProxy<UserEvent>,
    bridge: DbusBridge,
    state: GuiState,
    renderer: CpuRenderer,
    host: Option<WindowHost>,
    frame_layout: FrameLayout,
    a11y_map: HashMap<NodeId, ControlId>,
    cursor_logical: Option<(f32, f32)>,
    modifiers: Modifiers,
    capture_session_id: u64,
    capture_cancel: Option<Arc<AtomicBool>>,
}

impl VremoteGuiApp {
    fn new(proxy: EventLoopProxy<UserEvent>) -> Self {
        let (bridge, mut events_rx) = DbusBridge::spawn();
        let initial_service =
            (!bridge.service(ServiceAction::Check)).then_some(ServiceStatus::Unavailable);
        let state = GuiState::new(initial_service);

        let proxy_bg = proxy.clone();
        let _ = thread::Builder::new()
            .name("vremote-gui-events".into())
            .spawn(move || {
                while let Some(evt) = events_rx.blocking_recv() {
                    if proxy_bg.send_event(UserEvent::Backend(evt)).is_err() {
                        break;
                    }
                }
            });

        Self {
            proxy,
            bridge,
            state,
            renderer: CpuRenderer::new(),
            host: None,
            frame_layout: FrameLayout::default(),
            a11y_map: HashMap::new(),
            cursor_logical: None,
            modifiers: Modifiers::default(),
            capture_session_id: 0,
            capture_cancel: None,
        }
    }

    fn ensure_active_layout(&mut self) {
        let Some((profile_id, generation, svg)) = self.state.take_pending_layout_job() else {
            return;
        };
        let proxy = self.proxy.clone();
        let job_profile_id = profile_id.clone();
        let spawned = thread::Builder::new()
            .name("vremote-layout".into())
            .spawn(move || {
                let layout = parse_and_render_svg(&svg);
                let _ = proxy.send_event(UserEvent::LayoutReady {
                    profile_id: job_profile_id,
                    generation,
                    layout,
                });
            });
        if spawned.is_err() {
            let _ = self.state.finish_layout_job(profile_id, generation, None);
        }
    }

    fn run_effects(&mut self, effects: Vec<StateEffect>) {
        for effect in effects {
            match effect {
                StateEffect::SendCommand(cmd) => self.bridge.send(cmd),
                StateEffect::RequestService(action) => {
                    if !self.bridge.service(action) {
                        self.state.service_status = Some(ServiceStatus::Unavailable);
                    }
                }
                StateEffect::StartRawCapture => self.start_capture(),
                StateEffect::CancelRawCapture => self.stop_capture(),
                StateEffect::SetWindowTitle(title) => {
                    if let Some(host) = &self.host {
                        host.window.set_title(&title);
                    }
                }
            }
        }
        self.sync_ime_state();
    }

    fn start_capture(&mut self) {
        self.stop_capture();
        self.capture_session_id = self.capture_session_id.wrapping_add(1);
        let session_id = self.capture_session_id;
        let mut session = start_raw_capture();
        self.capture_cancel = Some(session.cancel_handle());
        let proxy = self.proxy.clone();
        let _ = thread::Builder::new()
            .name("vremote-capture-bridge".into())
            .spawn(move || {
                loop {
                    let update = session.blocking_next_update();
                    let done = !matches!(update, CaptureUpdate::Pending(_));
                    if proxy
                        .send_event(UserEvent::Capture { session_id, update })
                        .is_err()
                        || done
                    {
                        break;
                    }
                }
            });
    }

    fn stop_capture(&mut self) {
        if let Some(flag) = self.capture_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn sync_ime_state(&mut self) {
        let want_ime = self.state.wants_text_input();
        if let Some(host) = self.host.as_mut() {
            if host.ime_allowed != want_ime {
                host.ime_allowed = want_ime;
                host.window.set_ime_allowed(want_ime);
            }
            if want_ime && let Some(rect) = self.frame_layout.ime_rect {
                host.window.set_ime_cursor_area(
                    LogicalPosition::new(f64::from(rect.x), f64::from(rect.y)),
                    LogicalSize::new(f64::from(rect.w), f64::from(rect.h)),
                );
            }
        }
    }

    fn request_redraw(&self) {
        if let Some(host) = &self.host {
            host.window.request_redraw();
        }
    }

    fn update_hover(&mut self, lx: f32, ly: f32) -> bool {
        let mut new_btn = None;
        if !self.state.is_recording()
            && let Some(canvas) = self.frame_layout.svg_canvas
            && canvas.contains(lx, ly)
            && canvas.w > 0.0
            && canvas.h > 0.0
            && let Some(remote) = self.state.active_layout()
        {
            let nx = (lx - canvas.x) / canvas.w;
            let ny = (ly - canvas.y) / canvas.h;
            new_btn = remote.hit_test(nx, ny).map(str::to_owned);
        }

        let new_ctrl = if new_btn.is_some() {
            None
        } else {
            self.frame_layout
                .hit_control(lx, ly)
                .filter(|id| !matches!(id, ControlId::RemoteButton(_)))
                .cloned()
        };

        let changed =
            self.state.hovered_button != new_btn || self.state.hovered_control != new_ctrl;
        self.state.hovered_button = new_btn;
        self.state.hovered_control = new_ctrl;

        if let Some(host) = &self.host {
            let icon = if self.state.hovered_button.is_some() {
                CursorIcon::Pointer
            } else if let Some(ctrl) = &self.state.hovered_control {
                let role = self
                    .frame_layout
                    .controls
                    .iter()
                    .rev()
                    .find(|c| &c.id == ctrl)
                    .map(|c| c.role);
                match role {
                    Some(ControlRole::TextInput) => CursorIcon::Text,
                    Some(_) => CursorIcon::Pointer,
                    None => CursorIcon::Default,
                }
            } else {
                CursorIcon::Default
            };
            host.window.set_cursor(icon);
        }

        changed
    }

    fn handle_left_click(&mut self) {
        let Some((lx, ly)) = self.cursor_logical else {
            return;
        };

        if self.state.is_recording() {
            let hit = self
                .frame_layout
                .hit_control(lx, ly)
                .cloned()
                .unwrap_or(ControlId::CaptureBackdrop);
            let (changed, effects) = self.state.activate_control(&hit);
            self.run_effects(effects);
            if changed {
                self.request_redraw();
            }
            return;
        }

        // Exact pixel-accurate hit test for SVG remote buttons.
        if let Some(canvas) = self.frame_layout.svg_canvas
            && canvas.contains(lx, ly)
            && canvas.w > 0.0
            && canvas.h > 0.0
            && let Some(remote) = self.state.active_layout()
        {
            let nx = (lx - canvas.x) / canvas.w;
            let ny = (ly - canvas.y) / canvas.h;
            if let Some(btn_id) = remote.hit_test(nx, ny).map(str::to_owned) {
                let (changed, effects) = self
                    .state
                    .activate_control(&ControlId::RemoteButton(btn_id));
                self.run_effects(effects);
                if changed {
                    self.request_redraw();
                }
                return;
            }
        }

        if let Some(ctrl) = self
            .frame_layout
            .hit_control(lx, ly)
            .filter(|id| !matches!(id, ControlId::RemoteButton(_)))
            .cloned()
        {
            let (changed, effects) = self.state.activate_control(&ctrl);
            self.run_effects(effects);
            if changed {
                self.request_redraw();
            }
        }
    }

    fn handle_keyboard(&mut self, event: &winit::event::KeyEvent) {
        if event.state != ElementState::Pressed || self.state.is_recording() {
            return;
        }
        let mods = self.modifiers.state();
        let ctrl_or_alt = mods.control_key() || mods.alt_key() || mods.super_key();

        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                if self.state.handle_escape() {
                    self.sync_ime_state();
                    self.request_redraw();
                }
            }
            Key::Named(NamedKey::Backspace) => {
                if self.state.handle_backspace() {
                    self.request_redraw();
                }
            }
            Key::Named(NamedKey::Enter) => {
                let (changed, effects) = self.state.handle_enter();
                self.run_effects(effects);
                if changed {
                    self.request_redraw();
                }
            }
            Key::Named(NamedKey::Tab) => {
                let order = self.frame_layout.focus_order();
                if self.state.cycle_focus(&order, mods.shift_key()) {
                    self.request_redraw();
                }
            }
            Key::Named(NamedKey::Space) if !ctrl_or_alt => {
                if self.state.wants_text_input() {
                    if self.state.handle_text_input(" ") {
                        self.request_redraw();
                    }
                } else if let Some(focused) = self.state.focused_control.clone() {
                    let (changed, effects) = self.state.activate_control(&focused);
                    self.run_effects(effects);
                    if changed {
                        self.request_redraw();
                    }
                }
            }
            _ if !ctrl_or_alt => {
                if let Some(text) = event.text.as_deref()
                    && self.state.handle_text_input(text)
                {
                    self.request_redraw();
                }
            }
            _ => {}
        }
    }

    fn handle_ime(&mut self, ime: Ime) {
        let changed = match ime {
            Ime::Preedit(text, _) => {
                let next = (!text.is_empty()).then_some(text);
                if self.state.ime_preedit == next {
                    false
                } else {
                    self.state.ime_preedit = next;
                    true
                }
            }
            Ime::Commit(text) => self.state.handle_text_input(&text),
            Ime::Disabled => self.state.ime_preedit.take().is_some(),
            Ime::Enabled => false,
        };
        if changed {
            self.request_redraw();
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn render_and_present(&mut self) {
        self.ensure_active_layout();

        let Some(host) = self.host.as_mut() else {
            return;
        };
        let size: PhysicalSize<u32> = host.window.inner_size();
        let (Some(nz_w), Some(nz_h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return;
        };
        let scale = host.window.scale_factor() as f32;

        let need_new_pm = host
            .pixmap
            .as_ref()
            .is_none_or(|pm| pm.width() != size.width || pm.height() != size.height);
        if need_new_pm {
            host.pixmap = Pixmap::new(size.width, size.height);
        }
        let Some(pixmap) = host.pixmap.as_mut() else {
            return;
        };

        let frame = self.renderer.render(pixmap, &self.state, scale);
        self.frame_layout = frame;

        if host.surface.resize(nz_w, nz_h).is_ok()
            && let Ok(mut buffer) = host.surface.buffer_mut()
        {
            present_pixmap_to_xrgb(pixmap, &mut buffer);
            let _ = buffer.present();
        }

        let state_ref = &self.state;
        let layout_ref = &self.frame_layout;
        let map_ref = &mut self.a11y_map;
        host.a11y.update_if_active(|| {
            let (update, id_map) = build_tree_update(state_ref, layout_ref);
            *map_ref = id_map;
            update
        });

        self.sync_ime_state();
    }
}

impl Drop for VremoteGuiApp {
    fn drop(&mut self) {
        self.stop_capture();
    }
}

impl ApplicationHandler<UserEvent> for VremoteGuiApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::Wait);
        if self.host.is_some() {
            return;
        }
        let title = self.state.i18n.t("app.title").to_owned();
        let mut attrs = WindowAttributes::default()
            .with_title(title)
            .with_inner_size(LogicalSize::new(INITIAL_WIDTH, INITIAL_HEIGHT))
            .with_min_inner_size(LogicalSize::new(MIN_WIDTH, MIN_HEIGHT))
            .with_visible(false);
        attrs = WindowAttributesExtX11::with_name(attrs, "vremote-gui", "vremote-gui");
        attrs = WindowAttributesExtWayland::with_name(attrs, "vremote-gui", "vremote-gui");

        let Ok(window) = event_loop.create_window(attrs).map(Arc::new) else {
            event_loop.exit();
            return;
        };
        let a11y = A11yAdapter::with_event_loop_proxy(event_loop, &window, self.proxy.clone());
        let Ok(context) = SoftContext::new(Arc::clone(&window)) else {
            event_loop.exit();
            return;
        };
        let Ok(surface) = SoftSurface::new(&context, Arc::clone(&window)) else {
            event_loop.exit();
            return;
        };

        window.set_visible(true);
        window.focus_window();
        window.request_redraw();

        self.host = Some(WindowHost {
            window,
            surface,
            a11y,
            pixmap: None,
            ime_allowed: false,
        });
        self.ensure_active_layout();
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Backend(evt) => {
                if self.state.apply_backend_event(evt) {
                    self.ensure_active_layout();
                    self.request_redraw();
                }
            }
            UserEvent::LayoutReady {
                profile_id,
                generation,
                layout,
            } => {
                if self.state.finish_layout_job(profile_id, generation, layout) {
                    self.request_redraw();
                }
            }
            UserEvent::Capture { session_id, update } => {
                if session_id != self.capture_session_id {
                    return;
                }
                let (changed, effects) = self.state.apply_capture_update(update);
                self.run_effects(effects);
                if changed {
                    self.request_redraw();
                }
            }
            UserEvent::Accesskit(a11y_evt) => match a11y_evt.window_event {
                A11yWindowEvent::InitialTreeRequested => {
                    if let Some(host) = self.host.as_mut() {
                        let state_ref = &self.state;
                        let layout_ref = &self.frame_layout;
                        let map_ref = &mut self.a11y_map;
                        host.a11y.update_if_active(|| {
                            let (update, id_map) = build_tree_update(state_ref, layout_ref);
                            *map_ref = id_map;
                            update
                        });
                    }
                }
                A11yWindowEvent::ActionRequested(req) => {
                    if let Some(ctrl) = self.a11y_map.get(&req.target_node).cloned() {
                        match req.action {
                            AkAction::Click => {
                                let (changed, effects) = self.state.activate_control(&ctrl);
                                self.run_effects(effects);
                                if changed {
                                    self.request_redraw();
                                }
                            }
                            AkAction::Focus => {
                                self.state.focused_control = Some(ctrl);
                                self.request_redraw();
                            }
                            _ => {}
                        }
                    }
                }
                A11yWindowEvent::AccessibilityDeactivated => {}
            },
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        if let Some(host) = self.host.as_mut() {
            host.a11y.process_event(&host.window, &event);
        }

        match event {
            WindowEvent::CloseRequested => {
                self.stop_capture();
                event_loop.exit();
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                self.render_and_present();
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods;
            }
            WindowEvent::CursorMoved { position, .. } => {
                let scale = self
                    .host
                    .as_ref()
                    .map_or(1.0, |h| h.window.scale_factor())
                    .max(0.5);
                let lx = (position.x / scale) as f32;
                let ly = (position.y / scale) as f32;
                self.cursor_logical = Some((lx, ly));
                if self.update_hover(lx, ly) {
                    self.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_logical = None;
                let changed = self.state.hovered_button.take().is_some()
                    || self.state.hovered_control.take().is_some();
                if changed {
                    self.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.handle_left_click();
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                self.handle_keyboard(&event);
            }
            WindowEvent::Ime(ime) => {
                self.handle_ime(ime);
            }
            _ => {}
        }
    }
}

fn run_offscreen_bench() {
    let mut state = GuiState::new(Some(ServiceStatus::Unavailable));
    if let Some((profile_id, generation, svg)) = state.take_pending_layout_job() {
        let rendered = parse_and_render_svg(&svg);
        let _ = state.finish_layout_job(profile_id, generation, rendered);
    }
    let mut renderer = CpuRenderer::new();
    for (label, w, h, scale) in [("1x", 840_u32, 580_u32, 1.0_f32), ("2x", 1680, 1160, 2.0)] {
        let Some(mut pixmap) = Pixmap::new(w, h) else {
            continue;
        };
        let mut xrgb = vec![0_u32; (w * h) as usize];
        // Warm up glyph & highlight caches.
        let _ = renderer.render(&mut pixmap, &state, scale);
        let mut samples = Vec::with_capacity(120);
        for _ in 0..120 {
            let t0 = Instant::now();
            let _ = renderer.render(&mut pixmap, &state, scale);
            present_pixmap_to_xrgb(&pixmap, &mut xrgb);
            samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        samples.sort_by(f64::total_cmp);
        let p50 = samples[samples.len() / 2];
        let p95 = samples[(samples.len() * 95) / 100];
        println!("bench {label} ({w}x{h}): p50={p50:.2} ms p95={p95:.2} ms");
    }
}

fn main() {
    if std::env::args().any(|arg| arg == "--bench") {
        run_offscreen_bench();
        return;
    }

    let Ok(event_loop) = EventLoop::<UserEvent>::with_user_event().build() else {
        eprintln!("vremote-gui: failed to initialize winit event loop");
        return;
    };
    let proxy = event_loop.create_proxy();
    let mut app = VremoteGuiApp::new(proxy);
    if let Err(err) = event_loop.run_app(&mut app) {
        eprintln!("vremote-gui: event loop error: {err}");
    }
}
