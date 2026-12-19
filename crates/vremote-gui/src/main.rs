//! Minimalist native GPU configurator (GPUI + `usvg`/`resvg`) for `vremote`.

mod app_i18n;
mod dbus_bridge;
mod keymap;
mod raw_key_capture;
mod service;
mod svg_remote;

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Bounds, Context, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, WindowBounds, WindowOptions, canvas, div, img, px,
    rgb, rgba, size,
};
use vremote_core::CONFIG_SCHEMA_VERSION;
use vremote_core::profile::{Action, Binding, GestureKind, MicActionOp, Profile};
use vremote_core::registry::RemotesIndex;
use vremote_dbus::RemoteInstanceInfo;

use crate::app_i18n::{AppLocale, GuiI18n, registry_cache_dir};
use crate::dbus_bridge::{DbusBridge, GuiBackendEvent, GuiCommand};
use crate::keymap::{format_evdev_keys, pretty_key_name};
use crate::raw_key_capture::{CaptureUpdate, start_raw_capture};
use crate::service::{ServiceAction, ServiceStatus};
use crate::svg_remote::{RemoteLayout, RenderedRemoteLayout, parse_and_render_svg};

const STAGE_SVG_HEIGHT: f32 = 416.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorMode {
    Key,
    Mic,
    Shell,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicChoice {
    Capture,
    Mute,
    ToggleVinput,
}

#[derive(Debug, Clone)]
struct BindingEditorState {
    gesture: GestureKind,
    mode: EditorMode,
    keys: Vec<String>,
    recording_key: bool,
    pending_mods: Vec<String>,
    mic_choice: MicChoice,
    shell_input: String,
}

impl BindingEditorState {
    fn from_action(gesture: GestureKind, action: Option<&Action>) -> Self {
        match action {
            Some(Action::Key { keys }) => Self {
                gesture,
                mode: EditorMode::Key,
                keys: keys.clone(),
                recording_key: false,
                pending_mods: Vec::new(),
                mic_choice: MicChoice::Capture,
                shell_input: String::new(),
            },
            Some(Action::Mic { op }) => Self {
                gesture,
                mode: EditorMode::Mic,
                keys: Vec::new(),
                recording_key: false,
                pending_mods: Vec::new(),
                mic_choice: match op {
                    MicActionOp::ToggleMute => MicChoice::Mute,
                    MicActionOp::ToggleVinputSync => MicChoice::ToggleVinput,
                    MicActionOp::HoldToTalk | MicActionOp::ToggleCapture => MicChoice::Capture,
                },
                shell_input: String::new(),
            },
            Some(Action::Shell { command }) => Self {
                gesture,
                mode: EditorMode::Shell,
                keys: Vec::new(),
                recording_key: false,
                pending_mods: Vec::new(),
                mic_choice: MicChoice::Capture,
                shell_input: command.join(" "),
            },
            Some(Action::None) | None => Self {
                gesture,
                mode: EditorMode::None,
                keys: Vec::new(),
                recording_key: false,
                pending_mods: Vec::new(),
                mic_choice: MicChoice::Capture,
                shell_input: String::new(),
            },
        }
    }

    fn mic_action(gesture: GestureKind, choice: MicChoice) -> Action {
        let op = match choice {
            MicChoice::Capture => {
                if gesture == GestureKind::Hold {
                    MicActionOp::HoldToTalk
                } else {
                    MicActionOp::ToggleCapture
                }
            }
            MicChoice::Mute => MicActionOp::ToggleMute,
            MicChoice::ToggleVinput => MicActionOp::ToggleVinputSync,
        };
        Action::Mic { op }
    }
}

#[allow(clippy::struct_excessive_bools)]
struct VremoteAppView {
    focus_handle: FocusHandle,
    i18n: GuiI18n,
    bridge: DbusBridge,
    daemon_online: bool,
    service_status: Option<ServiceStatus>,
    vinput_sync: bool,
    instances: Vec<RemoteInstanceInfo>,
    selected_instance_idx: usize,
    selected_button: String,
    pressed_buttons: HashSet<String>,
    audio_active: bool,
    audio_rms_db: f64,
    last_meter_notify: Option<Instant>,
    library: CachedLibrary,
    library_error: Option<String>,
    binding_errors: HashSet<String>,
    rendered_layouts: BTreeMap<String, Arc<RenderedRemoteLayout>>,
    pending_layouts: HashSet<String>,
    failed_layouts: HashSet<String>,
    layout_generation: u64,
    overrides: BTreeMap<String, Vec<Binding>>,
    editor: Option<BindingEditorState>,
    show_library: bool,
    library_query: String,
    syncing_registry: bool,
    capture_session: Option<gpui::Task<()>>,
    canvas_bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl VremoteAppView {
    fn new(cx: &mut Context<Self>) -> Self {
        let locale = AppLocale::detect();
        let i18n = GuiI18n::load(locale);
        let (bridge, mut events) = DbusBridge::spawn();
        let service_status =
            (!bridge.service(ServiceAction::Check)).then_some(ServiceStatus::Unavailable);
        let (library, library_error) = match CachedLibrary::load() {
            Ok(cache) => (cache, None),
            Err(err) => (CachedLibrary::default(), Some(err)),
        };

        cx.spawn(async move |this, cx| {
            while let Some(first) = events.recv().await {
                let updated = this.update(cx, |view, cx| {
                    let mut changed = view.apply_backend_event(first);
                    while let Ok(event) = events.try_recv() {
                        changed |= view.apply_backend_event(event);
                    }
                    if changed {
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            focus_handle: cx.focus_handle(),
            i18n,
            bridge,
            daemon_online: false,
            service_status,
            vinput_sync: false,
            instances: Vec::new(),
            selected_instance_idx: 0,
            selected_button: "voice".into(),
            pressed_buttons: HashSet::new(),
            audio_active: false,
            audio_rms_db: -96.0,
            last_meter_notify: None,
            library,
            library_error,
            binding_errors: HashSet::new(),
            rendered_layouts: BTreeMap::new(),
            pending_layouts: HashSet::new(),
            failed_layouts: HashSet::new(),
            layout_generation: 0,
            overrides: BTreeMap::new(),
            editor: None,
            show_library: false,
            library_query: String::new(),
            syncing_registry: false,
            capture_session: None,
            canvas_bounds: Rc::new(Cell::new(Bounds::default())),
        }
    }

    fn begin_raw_capture(&mut self, cx: &mut Context<Self>) {
        self.capture_session = None;
        if let Some(ed) = self.editor.as_mut() {
            ed.recording_key = true;
            ed.pending_mods.clear();
        }
        let mut session = start_raw_capture();
        self.capture_session = Some(cx.spawn(async move |this, cx| {
            loop {
                let update = session.next_update().await;
                let done = !matches!(update, CaptureUpdate::Pending(_));
                let result = this.update(cx, |view, cx| {
                    if view.apply_capture_update(update) {
                        cx.notify();
                    }
                });
                if done || result.is_err() {
                    break;
                }
            }
        }));
    }

    fn apply_capture_update(&mut self, update: CaptureUpdate) -> bool {
        match update {
            CaptureUpdate::Pending(mods) => {
                if let Some(ed) = self.editor.as_mut()
                    && ed.pending_mods != mods
                {
                    ed.pending_mods = mods;
                    return true;
                }
                false
            }
            CaptureUpdate::Completed(keys) => {
                self.cancel_raw_capture();
                if let Some(ed) = self.editor.as_mut() {
                    let gesture = ed.gesture;
                    ed.keys.clone_from(&keys);
                    self.apply_binding(gesture, Action::Key { keys });
                }
                true
            }
            CaptureUpdate::Cancelled => {
                let had_capture = self
                    .editor
                    .as_ref()
                    .is_some_and(|ed| ed.recording_key || !ed.pending_mods.is_empty());
                self.cancel_raw_capture();
                had_capture
            }
        }
    }

    fn cancel_raw_capture(&mut self) {
        self.capture_session = None;
        if let Some(ed) = self.editor.as_mut() {
            ed.recording_key = false;
            ed.pending_mods.clear();
        }
    }

    /// Apply a backend event and return whether the visible UI changed.
    fn apply_backend_event(&mut self, evt: GuiBackendEvent) -> bool {
        match evt {
            GuiBackendEvent::Snapshot { status, instances } => {
                let was_online = self.daemon_online;
                let old_sync = self.vinput_sync;
                let instances_changed = self.instances != instances;
                let old_index = self.selected_instance_idx;
                self.daemon_online = true;
                self.vinput_sync = status.vinput_sync;
                self.instances = instances;
                if self.selected_instance_idx >= self.instances.len() {
                    self.selected_instance_idx = 0;
                }
                !was_online
                    || old_sync != self.vinput_sync
                    || instances_changed
                    || old_index != self.selected_instance_idx
            }
            GuiBackendEvent::BindingOverrides {
                instance_id,
                bindings,
            } => {
                let recovered = self.binding_errors.remove(&instance_id);
                if !recovered && self.overrides.get(&instance_id) == Some(&bindings) {
                    return false;
                }
                self.overrides.insert(instance_id, bindings);
                true
            }
            GuiBackendEvent::Service(status) => {
                if self.service_status == Some(status) {
                    return false;
                }
                self.service_status = Some(status);
                true
            }
            GuiBackendEvent::Disconnected => {
                let changed = self.daemon_online
                    || self.audio_active
                    || self.audio_rms_db.to_bits() != (-96.0_f64).to_bits();
                self.daemon_online = false;
                self.audio_active = false;
                self.audio_rms_db = -96.0;
                changed
            }
            GuiBackendEvent::InstanceChanged(info) => {
                if let Some(slot) = self
                    .instances
                    .iter_mut()
                    .find(|i| i.instance_id == info.instance_id)
                {
                    if *slot == info {
                        return false;
                    }
                    *slot = info;
                } else {
                    self.instances.push(info);
                }
                true
            }
            GuiBackendEvent::ButtonEvent(evt) => {
                let target_id = if evt.button_id.is_empty() {
                    evt.raw_code
                } else {
                    evt.button_id
                };
                match evt.phase.as_str() {
                    "down" => {
                        let mut changed = self.pressed_buttons.insert(target_id.clone());
                        if self.capture_session.is_none()
                            && !target_id.is_empty()
                            && self.selected_button != target_id
                        {
                            self.selected_button = target_id;
                            self.editor = None;
                            changed = true;
                        }
                        changed
                    }
                    "up" => self.pressed_buttons.remove(&target_id),
                    _ => false,
                }
            }
            GuiBackendEvent::AudioLevel { active, rms_db } => {
                let active_changed = self.audio_active != active;
                let value_changed = self.audio_rms_db.to_bits() != rms_db.to_bits();
                self.audio_active = active;
                self.audio_rms_db = rms_db;
                let now = Instant::now();
                let since_last = self
                    .last_meter_notify
                    .map(|last| now.saturating_duration_since(last));
                let redraw = should_redraw_meter(active_changed, active, value_changed, since_last);
                if redraw {
                    self.last_meter_notify = Some(now);
                }
                redraw
            }
            GuiBackendEvent::VinputSyncChanged(enabled) => {
                if self.vinput_sync == enabled {
                    return false;
                }
                self.vinput_sync = enabled;
                true
            }
            GuiBackendEvent::BindingError(id) => {
                if self.current_instance().is_some_and(|i| i.instance_id == id) {
                    self.editor = None;
                }
                self.binding_errors.insert(id);
                true
            }
            GuiBackendEvent::RegistrySynced(result) => {
                self.syncing_registry = false;
                match result.and_then(|()| CachedLibrary::load()) {
                    Ok(cache) => self.library = cache,
                    Err(err) => {
                        self.library_error = Some(err);
                        return true;
                    }
                }
                self.library_error = None;
                self.i18n = GuiI18n::load(self.i18n.locale());
                self.layout_generation = self.layout_generation.wrapping_add(1);
                self.rendered_layouts.clear();
                self.pending_layouts.clear();
                self.failed_layouts.clear();
                true
            }
        }
    }

    fn current_instance(&self) -> Option<&RemoteInstanceInfo> {
        self.instances.get(self.selected_instance_idx)
    }

    fn active_profile_id(&self) -> &str {
        self.current_instance().map_or_else(
            || {
                if self.library.profiles.contains_key("remote.xiaomi.rc001_ms") {
                    "remote.xiaomi.rc001_ms"
                } else {
                    self.library
                        .profiles
                        .keys()
                        .next()
                        .map_or("remote.xiaomi.rc001_ms", String::as_str)
                }
            },
            |i| i.profile_id.as_str(),
        )
    }

    fn effective_action(&self, profile: Option<&Profile>, gesture: GestureKind) -> Option<Action> {
        if let Some(inst) = self.current_instance()
            && let Some(list) = self.overrides.get(&inst.instance_id)
            && let Some(found) = list
                .iter()
                .find(|b| b.on == self.selected_button && b.gesture == gesture)
        {
            return Some(found.action.clone());
        }
        profile
            .and_then(|p| {
                p.input
                    .bindings
                    .iter()
                    .find(|b| b.on == self.selected_button && b.gesture == gesture)
            })
            .map(|b| b.action.clone())
    }

    fn apply_binding(&mut self, gesture: GestureKind, action: Action) {
        let target = self.selected_button.clone();
        if let Some(inst) = self.current_instance() {
            let instance_id = inst.instance_id.clone();
            self.bridge.send(GuiCommand::SetBinding {
                instance_id,
                target,
                gesture,
                action,
            });
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;

        if self.show_library {
            match ks.key.as_str() {
                "escape" => {
                    self.show_library = false;
                    self.library_query.clear();
                }
                "backspace" => {
                    self.library_query.pop();
                }
                "space" => {
                    self.library_query.push(' ');
                }
                _ => {
                    if let Some(ch) = ks.key_char.as_deref() {
                        self.library_query.push_str(ch);
                    }
                }
            }
            cx.notify();
            return;
        }

        let Some(ed) = self.editor.as_mut() else {
            return;
        };

        if ed.recording_key {
            // The native capture session owns every key, including bare Escape.
            return;
        }

        if ed.mode == EditorMode::Shell {
            match ks.key.as_str() {
                "escape" => {
                    self.editor = None;
                }
                "enter" => {
                    let gesture = ed.gesture;
                    let parts: Vec<String> = ed
                        .shell_input
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect();
                    let action = if parts.is_empty() {
                        Action::None
                    } else {
                        Action::Shell { command: parts }
                    };
                    self.apply_binding(gesture, action);
                }
                "backspace" => {
                    ed.shell_input.pop();
                }
                "space" => {
                    ed.shell_input.push(' ');
                }
                _ => {
                    if let Some(ch) = ks.key_char.as_deref() {
                        ed.shell_input.push_str(ch);
                    }
                }
            }
            cx.notify();
            return;
        }

        if ks.key == "escape" {
            self.editor = None;
            cx.notify();
        }
    }

    fn active_layout(&self) -> Option<Arc<RenderedRemoteLayout>> {
        self.rendered_layouts.get(self.active_profile_id()).cloned()
    }

    /// Rasterize the active model off the UI thread on first use.
    fn ensure_active_layout(&mut self, cx: &mut Context<Self>) {
        let profile_id = self.active_profile_id().to_owned();
        if self.rendered_layouts.contains_key(&profile_id)
            || self.pending_layouts.contains(&profile_id)
            || self.failed_layouts.contains(&profile_id)
        {
            return;
        }
        let Some(svg) = self
            .library
            .layouts
            .get(&profile_id)
            .map(|l| l.svg().to_owned())
        else {
            self.failed_layouts.insert(profile_id);
            return;
        };
        self.pending_layouts.insert(profile_id.clone());
        let generation = self.layout_generation;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("vremote-layout".into())
            .spawn(move || {
                let _ = tx.send(parse_and_render_svg(&svg));
            });
        if spawned.is_err() {
            self.pending_layouts.remove(&profile_id);
            self.failed_layouts.insert(profile_id);
            return;
        }
        cx.spawn(async move |this, cx| {
            let rendered = rx.await.ok().flatten();
            let _ = this.update(cx, |view, cx| {
                if view.layout_generation != generation {
                    return;
                }
                view.pending_layouts.remove(&profile_id);
                match rendered {
                    Some(layout) => {
                        view.rendered_layouts.insert(profile_id, Arc::new(layout));
                    }
                    None => {
                        view.failed_layouts.insert(profile_id);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_stage(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let profile_id = self.active_profile_id();
        let layout = self.active_layout();
        let device_title: SharedString = if let Some(inst) = self.current_instance() {
            self.i18n.remote_title(&inst.profile_id).to_owned().into()
        } else if self.library.profiles.contains_key(profile_id) {
            self.i18n.remote_title(profile_id).to_owned().into()
        } else {
            self.i18n.t("header.no_device").to_owned().into()
        };

        let dot_color = if !self.daemon_online {
            0x00ef_4444
        } else if self.audio_active {
            0x0038_bdf8
        } else {
            0x0034_d399
        };

        let battery_text: SharedString = self
            .current_instance()
            .filter(|i| i.battery >= 0)
            .map_or_else(
                || String::new().into(),
                |i| format!("{}%", i.battery).into(),
            );

        let level_ratio = ((self.audio_rms_db + 60.0) / 60.0).clamp(0.0, 1.0);
        #[allow(clippy::cast_possible_truncation)]
        let meter_width = (260.0 * level_ratio) as f32;

        div()
            .w(px(300.0))
            .h_full()
            .bg(rgb(0x0011_1318))
            .border_r_1()
            .border_color(rgba(0xffff_ff12))
            .px(px(20.0))
            .py(px(22.0))
            .flex()
            .flex_col()
            .items_center()
            .justify_between()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .id("device-library-toggle")
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .px(px(6.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .bg(if self.show_library {
                                rgba(0x38bd_f824)
                            } else {
                                rgba(0x0000_0000)
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_library = !this.show_library;
                                this.library_query.clear();
                                window.focus(&this.focus_handle, cx);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .w(px(7.0))
                                    .h(px(7.0))
                                    .rounded_full()
                                    .bg(rgb(dot_color)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(rgb(0x00ee_f1f6))
                                    .child(format!("{device_title} ▾")),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x008a_94a6))
                            .child(battery_text),
                    ),
            )
            .child(self.render_remote_canvas(layout.as_deref(), cx))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .text_color(rgb(0x008a_94a6))
                            .child(self.i18n.t("stage.virtual_mic").to_owned())
                            .child(format!("{:.1} dB", self.audio_rms_db)),
                    )
                    .child(
                        div()
                            .w(px(260.0))
                            .h(px(4.0))
                            .rounded(px(4.0))
                            .bg(rgba(0xffff_ff14))
                            .child(
                                div()
                                    .w(px(meter_width))
                                    .h(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x0038_bdf8)),
                            ),
                    ),
            )
    }

    fn render_remote_canvas(
        &self,
        layout: Option<&RenderedRemoteLayout>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(layout) = layout else {
            return div()
                .h(px(STAGE_SVG_HEIGHT))
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(rgb(0x008a_94a6))
                .child("vremote profile sync")
                .into_any_element();
        };

        let canvas_h = STAGE_SVG_HEIGHT;
        let canvas_w = canvas_h * layout.aspect_ratio;
        let bounds_cell = Rc::clone(&self.canvas_bounds);

        let mut container = div()
            .id("remote-svg-canvas")
            .relative()
            .w(px(canvas_w))
            .h(px(canvas_h))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, evt: &MouseDownEvent, _, cx| {
                    let b = this.canvas_bounds.get();
                    let w = f32::from(b.size.width);
                    let h = f32::from(b.size.height);
                    if w <= 0.0 || h <= 0.0 {
                        return;
                    }
                    let nx = (f32::from(evt.position.x) - f32::from(b.origin.x)) / w;
                    let ny = (f32::from(evt.position.y) - f32::from(b.origin.y)) / h;
                    let hit = this
                        .active_layout()
                        .and_then(|layout| layout.hit_test(nx, ny).map(str::to_owned));
                    if let Some(hit) = hit {
                        this.show_library = false;
                        if this.selected_button != hit {
                            this.selected_button = hit;
                            this.editor = None;
                        }
                        cx.notify();
                    }
                }),
            )
            .child(img(layout.image.clone()).w(px(canvas_w)).h(px(canvas_h)))
            .child(
                canvas(
                    move |bounds, _, _| {
                        bounds_cell.set(bounds);
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            );

        for (btn_id, shape) in &layout.buttons {
            let is_pressed = self.pressed_buttons.contains(btn_id);
            let is_selected = !self.show_library && self.selected_button == *btn_id;
            let overlay = if is_pressed {
                shape.pressed_image()
            } else if is_selected {
                shape.selected_image()
            } else {
                None
            };
            if let Some(overlay_img) = overlay {
                container = container.child(
                    div()
                        .absolute()
                        .left(px(shape.rect.x * canvas_w))
                        .top(px(shape.rect.y * canvas_h))
                        .w(px(shape.rect.w * canvas_w))
                        .h(px(shape.rect.h * canvas_h))
                        .child(
                            img(overlay_img)
                                .w(px(shape.rect.w * canvas_w))
                                .h(px(shape.rect.h * canvas_h)),
                        ),
                );
            }
        }

        container.into_any_element()
    }

    fn render_right_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        if self.show_library {
            self.render_library(cx).into_any_element()
        } else {
            self.render_inspector(cx).into_any_element()
        }
    }

    fn render_inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let profile_id = self.active_profile_id();
        let profile = self.library.profiles.get(profile_id);
        let btn_title = self.i18n.button_label(profile_id, &self.selected_button);

        div()
            .flex_1()
            .h_full()
            .px(px(28.0))
            .pt(px(26.0))
            .pb(px(22.0))
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(18.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0x00ee_f1f6))
                                    .child(btn_title.to_owned()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(12.0))
                                    .child(
                                        div()
                                            .id("reset-defaults-btn")
                                            .px(px(6.0))
                                            .py(px(4.0))
                                            .rounded(px(6.0))
                                            .text_xs()
                                            .text_color(rgb(0x008a_94a6))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(inst) = this.current_instance() {
                                                    let id = inst.instance_id.clone();
                                                    this.editor = None;
                                                    this.bridge.send(GuiCommand::ResetBindings {
                                                        instance_id: id,
                                                    });
                                                    cx.notify();
                                                }
                                            }))
                                            .child(
                                                self.i18n.t("inspector.reset_defaults").to_owned(),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("lang-toggle")
                                            .px(px(6.0))
                                            .py(px(4.0))
                                            .rounded(px(6.0))
                                            .text_xs()
                                            .text_color(rgb(0x008a_94a6))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let next = this.i18n.locale().toggled();
                                                this.i18n = GuiI18n::load(next);
                                                cx.notify();
                                            }))
                                            .child(self.i18n.t("header.lang_toggle").to_owned()),
                                    ),
                            ),
                    )
                    .child({
                        let mut gestures = div().flex().flex_col().gap(px(8.0));
                        if self
                            .current_instance()
                            .is_some_and(|i| self.binding_errors.contains(&i.instance_id))
                        {
                            gestures = gestures.child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x00fd_ba74))
                                    .child(self.i18n.t("inspector.config_error").to_owned()),
                            );
                        }
                        gestures.child(self.render_gestures_group(profile, cx))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(self.render_footer_bar(cx))
                    .child(self.render_service_bar(cx)),
            )
    }

    fn render_gestures_group(
        &self,
        profile: Option<&Profile>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut group = div()
            .rounded(px(12.0))
            .bg(rgb(0x001b_1f27))
            .border_1()
            .border_color(rgba(0xffff_ff12))
            .flex()
            .flex_col();

        for (idx, (kind, key, row_id)) in [
            (GestureKind::Tap, "gesture.tap", "gesture-row-tap"),
            (
                GestureKind::DoubleTap,
                "gesture.double_tap",
                "gesture-row-double-tap",
            ),
            (GestureKind::Hold, "gesture.hold", "gesture-row-hold"),
        ]
        .into_iter()
        .enumerate()
        {
            let current = self.effective_action(profile, kind);
            let is_open = self.editor.as_ref().is_some_and(|e| e.gesture == kind);
            let is_empty = matches!(current, None | Some(Action::None));
            let action_text = current.as_ref().map_or_else(
                || self.i18n.t("action.unbound").to_owned(),
                |a| self.format_action(a),
            );
            let current_for_click = current.clone();

            let mut item = div().flex().flex_col();
            if idx > 0 {
                item = item.border_t_1().border_color(rgba(0xffff_ff12));
            }

            item = item.child(
                div()
                    .id(row_id)
                    .px(px(16.0))
                    .py(px(13.0))
                    .bg(if is_open {
                        rgba(0x38bd_f810)
                    } else {
                        rgba(0x0000_0000)
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.editor.as_ref().is_some_and(|e| e.gesture == kind) {
                            this.editor = None;
                        } else {
                            this.editor = Some(BindingEditorState::from_action(
                                kind,
                                current_for_click.as_ref(),
                            ));
                            window.focus(&this.focus_handle, cx);
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(0x00ee_f1f6))
                            .child(self.i18n.t(key).to_owned()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_xs()
                            .text_color(if is_empty {
                                rgb(0x005e_6778)
                            } else {
                                rgb(0x0038_bdf8)
                            })
                            .child(action_text)
                            .child(
                                div()
                                    .text_color(if is_open {
                                        rgb(0x0038_bdf8)
                                    } else {
                                        rgb(0x005e_6778)
                                    })
                                    .child(if is_open { "⌄" } else { "›" }),
                            ),
                    ),
            );

            if is_open && let Some(editor) = &self.editor {
                item = item.child(self.render_inline_editor(editor, cx));
            }

            group = group.child(item);
        }

        group
    }

    fn render_inline_editor(
        &self,
        editor: &BindingEditorState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut box_el = div()
            .px(px(16.0))
            .pt(px(12.0))
            .pb(px(15.0))
            .bg(rgba(0x0000_0038))
            .border_t_1()
            .border_color(rgba(0xffff_ff12))
            .flex()
            .flex_col()
            .gap(px(11.0))
            .child(self.render_editor_mode_tabs(editor.mode, editor.gesture, cx));

        match editor.mode {
            EditorMode::Key => {
                box_el = box_el.child(self.render_key_recorder(editor, cx));
            }
            EditorMode::Mic => {
                box_el =
                    box_el.child(self.render_mic_picker(editor.gesture, editor.mic_choice, cx));
            }
            EditorMode::Shell => {
                box_el = box_el.child(self.render_shell_input(&editor.shell_input));
            }
            EditorMode::None => {}
        }

        box_el
    }

    fn render_editor_mode_tabs(
        &self,
        active: EditorMode,
        gesture: GestureKind,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut bar = div()
            .p(px(3.0))
            .rounded(px(8.0))
            .bg(rgba(0xffff_ff0a))
            .flex()
            .items_center()
            .gap(px(2.0));

        for (mode, id, label_key) in [
            (EditorMode::Key, "mode-key", "editor.mode.key"),
            (EditorMode::Mic, "mode-mic", "editor.mode.mic"),
            (EditorMode::Shell, "mode-shell", "editor.mode.shell"),
            (EditorMode::None, "mode-none", "editor.mode.none"),
        ] {
            let selected = active == mode;
            bar = bar.child(
                div()
                    .id(id)
                    .flex_1()
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .bg(if selected {
                        rgb(0x0021_2631)
                    } else {
                        rgba(0x0000_0000)
                    })
                    .text_center()
                    .text_xs()
                    .text_color(if selected {
                        rgb(0x00ee_f1f6)
                    } else {
                        rgb(0x008a_94a6)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.cancel_raw_capture();
                        let allow_capture = gesture == GestureKind::Hold
                            || this
                                .instances
                                .get(this.selected_instance_idx)
                                .is_some_and(|i| i.supports_toggle_capture);
                        if let Some(ed) = this.editor.as_mut() {
                            ed.mode = mode;
                            if mode == EditorMode::Mic
                                && ed.mic_choice == MicChoice::Capture
                                && !allow_capture
                            {
                                ed.mic_choice = MicChoice::Mute;
                            }
                            let choice = ed.mic_choice;
                            window.focus(&this.focus_handle, cx);
                            if mode == EditorMode::None {
                                this.apply_binding(gesture, Action::None);
                            } else if mode == EditorMode::Mic {
                                let act = BindingEditorState::mic_action(gesture, choice);
                                this.apply_binding(gesture, act);
                            } else if mode == EditorMode::Key {
                                this.begin_raw_capture(cx);
                            }
                            cx.notify();
                        }
                    }))
                    .child(self.i18n.t(label_key).to_owned()),
            );
        }
        bar
    }

    fn render_key_recorder(
        &self,
        editor: &BindingEditorState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let label = if editor.keys.is_empty() {
            self.i18n.t("editor.record_idle").to_owned()
        } else {
            format_evdev_keys(&editor.keys)
        };

        div()
            .id("key-recorder-box")
            .w_full()
            .py(px(10.0))
            .px(px(12.0))
            .rounded(px(8.0))
            .bg(rgba(0xffff_ff0a))
            .border_1()
            .border_color(rgba(0xffff_ff1e))
            .text_center()
            .text_xs()
            .text_color(rgb(0x00ee_f1f6))
            .cursor_pointer()
            .on_click(cx.listener(|this, _, _, cx| {
                this.begin_raw_capture(cx);
                cx.notify();
            }))
            .child(label)
    }

    fn render_capture_modal(
        &self,
        editor: &BindingEditorState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut keys_row = div()
            .min_h(px(36.0))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(8.0));

        if editor.pending_mods.is_empty() {
            keys_row = keys_row.child(
                div()
                    .text_base()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(0x00ee_f1f6))
                    .child(self.i18n.t("editor.recording_key").to_owned()),
            );
        } else {
            for (idx, code) in editor.pending_mods.iter().enumerate() {
                if idx > 0 {
                    keys_row =
                        keys_row.child(div().text_sm().text_color(rgb(0x008a_94a6)).child("+"));
                }
                keys_row = keys_row.child(
                    div()
                        .px(px(11.0))
                        .py(px(5.0))
                        .rounded(px(7.0))
                        .bg(rgba(0x38bd_f824))
                        .border_1()
                        .border_color(rgba(0x38bd_f873))
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(0x007d_d3fc))
                        .child(pretty_key_name(code)),
                );
            }
            keys_row = keys_row.child(div().text_sm().text_color(rgb(0x008a_94a6)).child("+ …"));
        }

        let caption = if editor.pending_mods.is_empty() {
            self.i18n.t("editor.capture_badge").to_owned()
        } else {
            editor.pending_mods.join(" + ")
        };

        div()
            .id("capture-modal-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(rgba(0x080a_0ea8))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _, _, cx| {
                this.cancel_raw_capture();
                cx.notify();
            }))
            .child(
                div()
                    .id("capture-modal-card")
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .w(px(340.0))
                    .px(px(24.0))
                    .py(px(22.0))
                    .rounded(px(14.0))
                    .bg(rgb(0x001a_1e28))
                    .border_1()
                    .border_color(rgba(0x38bd_f873))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(12.0))
                    .child(div().text_xs().text_color(rgb(0x0038_bdf8)).child(caption))
                    .child(keys_row)
                    .child(
                        div()
                            .id("cancel-capture")
                            .px(px(18.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .bg(rgba(0xffff_ff12))
                            .hover(|style| style.bg(rgba(0xffff_ff20)))
                            .text_sm()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.cancel_raw_capture();
                                cx.notify();
                            }))
                            .child(self.i18n.t("editor.cancel").to_owned()),
                    ),
            )
    }

    fn render_mic_picker(
        &self,
        gesture: GestureKind,
        current: MicChoice,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let supports_toggle = self
            .instances
            .get(self.selected_instance_idx)
            .is_some_and(|i| i.supports_toggle_capture);
        let allow_capture = gesture == GestureKind::Hold || supports_toggle;
        let capture_label = if gesture == GestureKind::Hold {
            "action.mic.hold_to_talk"
        } else {
            "action.mic.toggle_capture"
        };

        let mut options: Vec<(MicChoice, &'static str, &'static str)> = Vec::with_capacity(3);
        if allow_capture {
            options.push((MicChoice::Capture, "mic-capture", capture_label));
        }
        options.push((MicChoice::Mute, "mic-mute", "action.mic.mute"));
        options.push((
            MicChoice::ToggleVinput,
            "mic-toggle-vinput",
            "action.mic.toggle_vinput",
        ));

        let mut row = div().flex().items_center().gap(px(8.0));
        for (choice, id, label_key) in options {
            let selected = current == choice;
            row = row.child(
                div()
                    .id(id)
                    .flex_1()
                    .py(px(8.0))
                    .px(px(8.0))
                    .rounded(px(8.0))
                    .bg(if selected {
                        rgba(0x38bd_f824)
                    } else {
                        rgba(0xffff_ff08)
                    })
                    .border_1()
                    .border_color(if selected {
                        rgb(0x0038_bdf8)
                    } else {
                        rgba(0xffff_ff12)
                    })
                    .text_center()
                    .text_xs()
                    .text_color(if selected {
                        rgb(0x00ee_f1f6)
                    } else {
                        rgb(0x008a_94a6)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ed) = this.editor.as_mut() {
                            ed.mic_choice = choice;
                        }
                        let act = BindingEditorState::mic_action(gesture, choice);
                        this.apply_binding(gesture, act);
                        cx.notify();
                    }))
                    .child(self.i18n.t(label_key).to_owned()),
            );
        }
        row
    }

    fn render_shell_input(&self, input: &str) -> impl IntoElement {
        let display = if input.is_empty() {
            self.i18n.t("editor.shell_hint").to_owned()
        } else {
            format!("{input}_")
        };
        div()
            .w_full()
            .px(px(11.0))
            .py(px(8.0))
            .rounded(px(8.0))
            .bg(rgba(0xffff_ff0a))
            .border_1()
            .border_color(rgb(0x0038_bdf8))
            .text_xs()
            .text_color(if input.is_empty() {
                rgb(0x005e_6778)
            } else {
                rgb(0x00ee_f1f6)
            })
            .child(display)
    }

    fn render_footer_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let gain_db = self.current_instance().map_or(0.0, |i| i.gain_db);
        div()
            .pt(px(14.0))
            .border_t_1()
            .border_color(rgba(0xffff_ff12))
            .flex()
            .items_center()
            .justify_between()
            .text_xs()
            .text_color(rgb(0x008a_94a6))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(self.i18n.t("footer.gain").to_owned())
                    .child(self.gain_step_button("gain-minus", "−", -1.5, cx))
                    .child(
                        div()
                            .w(px(52.0))
                            .text_center()
                            .text_color(rgb(0x00ee_f1f6))
                            .child(format!("{gain_db:+.1} dB")),
                    )
                    .child(self.gain_step_button("gain-plus", "+", 1.5, cx)),
            )
            .child(
                div()
                    .id("vinput-sync-toggle")
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        let next = !this.vinput_sync;
                        this.vinput_sync = next;
                        this.bridge.send(GuiCommand::VinputSync(next));
                        cx.notify();
                    }))
                    .child(self.i18n.t("footer.vinput_sync").to_owned())
                    .child(toggle_switch(self.vinput_sync)),
            )
    }

    fn request_service(&mut self, action: ServiceAction, cx: &mut Context<Self>) {
        if self.service_status.is_some() {
            self.service_status =
                (!self.bridge.service(action)).then_some(ServiceStatus::Unavailable);
            cx.notify();
        }
    }

    fn render_service_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut row = div()
            .flex()
            .items_center()
            .justify_between()
            .min_h(px(32.0))
            .text_xs()
            .text_color(rgb(0x00a6_b0c1));
        let Some(status) = self.service_status else {
            return row.child(self.i18n.t("service.pending").to_owned());
        };
        let label = match status {
            ServiceStatus::Ready { failed: true, .. } => "service.failed",
            ServiceStatus::Ready { .. } if self.daemon_online => "service.running",
            ServiceStatus::Ready { .. } => "service.offline",
            ServiceStatus::Missing => "service.missing",
            ServiceStatus::Masked => "service.masked",
            ServiceStatus::Unavailable => "service.unavailable",
        };
        let mut details = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(self.i18n.t(label).to_owned());
        if let ServiceStatus::Ready { enabled, .. } = status {
            if !self.daemon_online {
                details =
                    details.child(self.service_button("service.start", ServiceAction::Start, cx));
            }
            row = row.child(details).child(
                div()
                    .id("autostart-toggle")
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .py(px(6.0))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.request_service(ServiceAction::Autostart(!enabled), cx);
                    }))
                    .child(self.i18n.t("service.autostart").to_owned())
                    .child(toggle_switch(enabled)),
            );
        } else {
            row = row.child(details).child(self.service_button(
                "service.retry",
                ServiceAction::Check,
                cx,
            ));
        }
        row
    }

    fn service_button(
        &self,
        label: &'static str,
        action: ServiceAction,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(label)
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(rgba(0x38bd_f81a))
            .text_color(rgb(0x007d_d3fc))
            .hover(|style| style.bg(rgba(0x38bd_f830)))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| this.request_service(action, cx)))
            .child(self.i18n.t(label).to_owned())
    }

    fn render_library(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let sync_label = if self.syncing_registry {
            self.i18n.t("library.syncing")
        } else {
            self.i18n.t("library.sync")
        };
        let search_display = if self.library_query.is_empty() {
            self.i18n.t("library.search_hint").to_owned()
        } else {
            format!("{}_", self.library_query)
        };

        div()
            .flex_1()
            .h_full()
            .px(px(28.0))
            .pt(px(26.0))
            .pb(px(22.0))
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0x00ee_f1f6))
                            .child(self.i18n.t("library.title").to_owned()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .id("sync-registry-btn")
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(rgba(0x38bd_f824))
                                    .text_xs()
                                    .text_color(rgb(0x00ee_f1f6))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !this.syncing_registry {
                                            this.syncing_registry = true;
                                            this.library_error = None;
                                            this.bridge.send(GuiCommand::SyncRegistry);
                                            cx.notify();
                                        }
                                    }))
                                    .child(sync_label.to_owned()),
                            )
                            .child(
                                div()
                                    .id("close-library-btn")
                                    .px(px(6.0))
                                    .py(px(5.0))
                                    .text_xs()
                                    .text_color(rgb(0x008a_94a6))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_library = false;
                                        this.library_query.clear();
                                        cx.notify();
                                    }))
                                    .child(self.i18n.t("library.back").to_owned()),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(rgb(0x001b_1f27))
                    .border_1()
                    .border_color(rgba(0xffff_ff1e))
                    .text_xs()
                    .text_color(if self.library_query.is_empty() {
                        rgb(0x005e_6778)
                    } else {
                        rgb(0x00ee_f1f6)
                    })
                    .child(search_display),
            )
            .child(self.render_versions())
            .child(self.render_library_list(cx))
    }

    fn render_versions(&self) -> impl IntoElement {
        let mut details = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .text_xs()
            .text_color(rgb(0x00ba_c4d6))
            .child(format!(
                "vremote {} · {} {CONFIG_SCHEMA_VERSION}",
                env!("CARGO_PKG_VERSION"),
                self.i18n.t("library.schema")
            ));
        if let Some(inst) = self
            .current_instance()
            .filter(|i| i.connected && !i.protocol_version.is_empty())
        {
            let model = match inst.interaction_model.as_str() {
                "hold_to_talk" => self.i18n.t("action.mic.hold_to_talk"),
                "press_to_talk" => self.i18n.t("library.press_to_talk"),
                "on_request" => self.i18n.t("library.on_request"),
                other => other,
            };
            details = details.child(format!(
                "{} {} · {model}",
                self.i18n.t("library.protocol"),
                inst.protocol_version
            ));
        }
        if let Some(error) = &self.library_error {
            details = details.child(
                div()
                    .text_color(rgb(0x00fd_ba74))
                    .child(format!("{} {error}", self.i18n.t("library.error"))),
            );
        }
        details
    }

    fn render_library_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_id = self.active_profile_id().to_owned();
        let query = self.library_query.to_ascii_lowercase();

        let mut list = div()
            .rounded(px(12.0))
            .bg(rgb(0x001b_1f27))
            .border_1()
            .border_color(rgba(0xffff_ff12))
            .flex()
            .flex_col();

        let mut shown = 0_usize;
        for (id, profile) in &self.library.profiles {
            let title = self.i18n.remote_title(id).to_owned();
            if !query.is_empty()
                && !title.to_ascii_lowercase().contains(&query)
                && !profile.meta.vendor.to_ascii_lowercase().contains(&query)
                && !id.to_ascii_lowercase().contains(&query)
            {
                continue;
            }
            let is_active = *id == active_id;
            let id_owned = id.clone();

            let mut row = div()
                .id(SharedString::from(format!("lib-profile-{id}")))
                .px(px(16.0))
                .py(px(12.0))
                .flex()
                .items_center()
                .justify_between()
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(inst) = this.instances.get_mut(this.selected_instance_idx) {
                        inst.profile_id.clone_from(&id_owned);
                        inst.profile_overridden = true;
                        this.bridge.send(GuiCommand::SetProfile {
                            instance_id: inst.instance_id.clone(),
                            profile_id: id_owned.clone(),
                        });
                    }
                    this.show_library = false;
                    this.library_query.clear();
                    cx.notify();
                }));
            if shown > 0 {
                row = row.border_t_1().border_color(rgba(0xffff_ff12));
            }
            shown += 1;

            row = row
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(div().text_sm().text_color(rgb(0x00ee_f1f6)).child(title))
                        .child(div().text_xs().text_color(rgb(0x008a_94a6)).child(format!(
                            "{} · {} · {} {}",
                            profile.meta.vendor,
                            profile.meta.model,
                            self.i18n.t("library.resource"),
                            self.library.versions.get(id).map_or("", String::as_str)
                        ))),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if is_active {
                            rgb(0x0034_d399)
                        } else {
                            rgb(0x0038_bdf8)
                        })
                        .child(if is_active {
                            self.i18n.t("library.in_use").to_owned()
                        } else {
                            self.i18n.t("library.apply").to_owned()
                        }),
                );

            list = list.child(row);
        }

        list
    }

    fn gain_step_button(
        &self,
        id: &'static str,
        label: &'static str,
        delta: f64,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let _ = self;
        div()
            .id(id)
            .w(px(24.0))
            .h(px(24.0))
            .rounded(px(6.0))
            .bg(rgb(0x001b_1f27))
            .border_1()
            .border_color(rgba(0xffff_ff12))
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .text_color(rgb(0x00ee_f1f6))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(inst) = this.instances.get_mut(this.selected_instance_idx) {
                    inst.gain_db = (inst.gain_db + delta).clamp(-12.0, 18.0);
                    this.bridge.send(GuiCommand::InstanceGain {
                        instance_id: inst.instance_id.clone(),
                        gain_db: inst.gain_db,
                    });
                    cx.notify();
                }
            }))
            .child(label)
    }

    fn format_action(&self, action: &Action) -> String {
        match action {
            Action::Mic { op } => match op {
                MicActionOp::HoldToTalk => self.i18n.t("action.mic.hold_to_talk").to_owned(),
                MicActionOp::ToggleCapture => self.i18n.t("action.mic.toggle_capture").to_owned(),
                MicActionOp::ToggleMute => self.i18n.t("action.mic.mute").to_owned(),
                MicActionOp::ToggleVinputSync => self.i18n.t("action.mic.toggle_vinput").to_owned(),
            },
            Action::Key { keys } => format_evdev_keys(keys),
            Action::Shell { command } => command.join(" "),
            Action::None => self.i18n.t("action.unbound").to_owned(),
        }
    }
}

fn toggle_switch(enabled: bool) -> impl IntoElement {
    div()
        .w(px(36.0))
        .h(px(20.0))
        .rounded_full()
        .bg(if enabled {
            rgb(0x0038_bdf8)
        } else {
            rgba(0xffff_ff24)
        })
        .p(px(2.0))
        .flex()
        .items_center()
        .child(
            div()
                .ml(if enabled { px(16.0) } else { px(0.0) })
                .w(px(16.0))
                .h(px(16.0))
                .rounded_full()
                .bg(rgb(0x00ff_ffff)),
        )
}

impl Render for VremoteAppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_active_layout(cx);
        let mut root = div()
            .relative()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .bg(rgb(0x0014_171d))
            .text_color(rgb(0x00ee_f1f6))
            .flex()
            .child(self.render_stage(cx))
            .child(self.render_right_pane(cx));

        if let Some(editor) = &self.editor
            && editor.recording_key
        {
            root = root.child(self.render_capture_modal(editor, cx));
        }

        root
    }
}

#[derive(Default)]
struct CachedLibrary {
    profiles: BTreeMap<String, Profile>,
    layouts: BTreeMap<String, RemoteLayout>,
    versions: BTreeMap<String, String>,
}

impl CachedLibrary {
    fn load() -> Result<Self, String> {
        let cache = registry_cache_dir();
        let bytes = match std::fs::read(cache.join("registry/remotes.json")) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err.to_string()),
        };
        let index = RemotesIndex::from_json(&bytes).map_err(|err| err.to_string())?;
        let mut library = Self::default();
        for item in index.items {
            let dir = cache.join(item.resource_dir());
            let text =
                std::fs::read_to_string(dir.join("profile.toml")).map_err(|e| e.to_string())?;
            let profile = item
                .parse_profile(&text)
                .map_err(|e| format!("{}: {e}", item.id))?;
            if let Some(layout) = RemoteLayout::load(&dir.join("layout.svg")) {
                library.layouts.insert(item.id.clone(), layout);
            }
            library.versions.insert(item.id.clone(), item.version);
            library.profiles.insert(item.id, profile);
        }
        Ok(library)
    }
}

const METER_REDRAW_INTERVAL: Duration = Duration::from_millis(50);

fn should_redraw_meter(
    active_changed: bool,
    active: bool,
    value_changed: bool,
    since_last: Option<Duration>,
) -> bool {
    if active_changed {
        return true;
    }
    if !active || !value_changed {
        return false;
    }
    since_last.is_none_or(|elapsed| elapsed >= METER_REDRAW_INTERVAL)
}

fn main() {
    gpui_platform::application().run(|cx: &mut App| {
        cx.activate(true);
        let bounds = Bounds::centered(None, size(px(840.0), px(580.0)), cx);
        let task = cx.open_window(
            WindowOptions {
                app_id: Some("vremote-gui".into()),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                inactive_frame_interval: Some(Duration::from_millis(100)),
                low_power_frame_interval: Some(Duration::from_millis(200)),
                ..WindowOptions::default()
            },
            |window, cx| {
                let view = cx.new(VremoteAppView::new);
                window.set_window_title(view.read(cx).i18n.t("app.title"));
                view
            },
        );
        cx.spawn(async move |_| {
            if let Err(err) = task.await {
                eprintln!("vremote-gui: open_window failed: {err:?}");
            }
        })
        .detach();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_redraw_skips_unchanged_or_close_levels_but_always_reports_state_changes() {
        assert!(!should_redraw_meter(false, true, false, None));
        assert!(!should_redraw_meter(false, false, true, None));
        assert!(should_redraw_meter(
            true,
            true,
            false,
            Some(Duration::from_millis(1))
        ));
        assert!(should_redraw_meter(
            true,
            false,
            true,
            Some(Duration::from_millis(1))
        ));
        assert!(should_redraw_meter(false, true, true, None));
        assert!(!should_redraw_meter(
            false,
            true,
            true,
            Some(Duration::from_millis(20))
        ));
        assert!(should_redraw_meter(
            false,
            true,
            true,
            Some(Duration::from_millis(50))
        ));
    }
}
