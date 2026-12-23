//! Pure UI state machine for `vremote-gui`, independent of windowing and rendering.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use vremote_core::profile::{Action, Binding, GestureKind, MicActionOp, Profile};
use vremote_core::store::LocalStore;
use vremote_dbus::RemoteInstanceInfo;

use crate::app_i18n::{AppLocale, GuiI18n};
use crate::dbus_bridge::{GuiBackendEvent, GuiCommand};
use crate::keymap::format_evdev_keys;
use crate::raw_key_capture::CaptureUpdate;
use crate::renderer::{ControlRole, FrameLayout};
use crate::service::{ServiceAction, ServiceStatus};
use crate::svg_remote::{RemoteLayout, RenderedRemoteLayout};

pub const METER_REDRAW_INTERVAL: Duration = Duration::from_millis(50);

/// Inline binding editor mode tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditorMode {
    Key,
    Mic,
    Shell,
    None,
}

/// Microphone action choice inside the Mic editor tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MicChoice {
    Capture,
    Mute,
    ToggleVinput,
}

/// Interactive control identifier used for hit-testing, focus, and AccessKit nodes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ControlId {
    DeviceLibraryToggle,
    RemoteButton(String),
    ResetDefaults,
    LangToggle,
    GestureRow(GestureKind),
    EditorModeTab(EditorMode),
    KeyRecorderBox,
    MicOption(MicChoice),
    ShellInput,
    GainMinus,
    GainPlus,
    VinputSyncToggle,
    ServiceStart,
    ServiceRetry,
    AutostartToggle,
    LibrarySync,
    LibraryBack,
    LibrarySearch,
    LibraryProfile(String),
    CaptureBackdrop,
    CaptureCancel,
}

/// Pointer cursor hint returned by `GuiState::on_pointer_move`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerCursor {
    Default,
    Pointer,
    Text,
}

/// Side effects requested by state transitions for the event loop to execute.
#[derive(Debug, Clone)]
pub enum StateEffect {
    SendCommand(GuiCommand),
    RequestService(ServiceAction),
    StartRawCapture,
    CancelRawCapture,
    SetWindowTitle(String),
}

/// Inline gesture binding editor state.
#[derive(Debug, Clone)]
pub struct BindingEditorState {
    pub gesture: GestureKind,
    pub mode: EditorMode,
    pub keys: Vec<String>,
    pub recording_key: bool,
    pub pending_mods: Vec<String>,
    pub mic_choice: MicChoice,
    pub shell_input: String,
}

impl BindingEditorState {
    pub fn from_action(gesture: GestureKind, action: Option<&Action>) -> Self {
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

    pub const fn mic_action(gesture: GestureKind, choice: MicChoice) -> Action {
        let op = match choice {
            MicChoice::Capture => {
                if matches!(gesture, GestureKind::Hold) {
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

/// Cached local profiles, SVG sources, and resource versions from `vinput-registry`.
#[derive(Debug, Default)]
pub struct CachedLibrary {
    pub profiles: BTreeMap<String, Profile>,
    pub layouts: BTreeMap<String, RemoteLayout>,
    pub versions: BTreeMap<String, String>,
}

impl CachedLibrary {
    pub fn load_from_store(store: &LocalStore) -> Result<Self, String> {
        let items = store.load_profiles()?;
        let mut library = Self::default();
        for (item, profile) in items {
            if let Some(svg) = store.load_layout_svg(&item) {
                library
                    .layouts
                    .insert(item.id.clone(), RemoteLayout::from_svg(svg));
            }
            library.versions.insert(item.id.clone(), item.version);
            library.profiles.insert(item.id, profile);
        }
        Ok(library)
    }
}

/// Complete GUI application state.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct GuiState {
    store: LocalStore,
    pub(crate) i18n: GuiI18n,
    pub(crate) daemon_online: bool,
    pub(crate) service_status: Option<ServiceStatus>,
    pub(crate) vinput_sync: bool,
    pub(crate) instances: Vec<RemoteInstanceInfo>,
    pub(crate) selected_instance_idx: usize,
    pub(crate) selected_button: String,
    pub(crate) hovered_button: Option<String>,
    pub(crate) hovered_control: Option<ControlId>,
    pub(crate) focused_control: Option<ControlId>,
    pub(crate) pressed_buttons: HashSet<String>,
    pub(crate) audio_active: bool,
    pub(crate) audio_rms_db: f64,
    last_meter_notify: Option<Instant>,
    pub(crate) library: CachedLibrary,
    pub(crate) library_error: Option<String>,
    pub(crate) binding_errors: HashSet<String>,
    rendered_layouts: BTreeMap<String, Arc<RenderedRemoteLayout>>,
    pending_layouts: HashSet<String>,
    failed_layouts: HashSet<String>,
    layout_generation: u64,
    overrides: BTreeMap<String, Vec<Binding>>,
    pub(crate) editor: Option<BindingEditorState>,
    pub(crate) show_library: bool,
    pub(crate) library_query: String,
    pub(crate) ime_preedit: Option<String>,
    pub(crate) syncing_registry: bool,
}

impl GuiState {
    pub fn new(initial_service_status: Option<ServiceStatus>) -> Self {
        Self::with_store(initial_service_status, LocalStore::from_xdg())
    }

    pub fn with_store(initial_service_status: Option<ServiceStatus>, store: LocalStore) -> Self {
        let locale = AppLocale::detect();
        let i18n = GuiI18n::load_from_store(locale, &store);
        let (library, library_error) = match CachedLibrary::load_from_store(&store) {
            Ok(cache) => (cache, None),
            Err(err) => (CachedLibrary::default(), Some(err)),
        };

        Self {
            store,
            i18n,
            daemon_online: false,
            service_status: initial_service_status,
            vinput_sync: false,
            instances: Vec::new(),
            selected_instance_idx: 0,
            selected_button: "voice".into(),
            hovered_button: None,
            hovered_control: None,
            focused_control: None,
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
            ime_preedit: None,
            syncing_registry: false,
        }
    }

    pub fn window_title(&self) -> String {
        self.i18n.t("app.title").to_owned()
    }

    pub fn mark_service_unavailable(&mut self) {
        self.service_status = Some(ServiceStatus::Unavailable);
    }

    /// Unified hit-test across capture modal, `Layout SVG` masks, and UI controls.
    pub fn hit_target(&self, layout: &FrameLayout, lx: f32, ly: f32) -> Option<ControlId> {
        if self.is_recording() {
            return Some(
                layout
                    .hit_control(lx, ly)
                    .cloned()
                    .unwrap_or(ControlId::CaptureBackdrop),
            );
        }
        if let Some(canvas) = layout.svg_canvas
            && canvas.contains(lx, ly)
            && canvas.w > 0.0
            && canvas.h > 0.0
            && let Some(remote) = self.active_layout()
        {
            let nx = (lx - canvas.x) / canvas.w;
            let ny = (ly - canvas.y) / canvas.h;
            if let Some(btn_id) = remote.hit_test(nx, ny) {
                return Some(ControlId::RemoteButton(btn_id.to_owned()));
            }
        }
        layout
            .hit_control(lx, ly)
            .filter(|id| !matches!(id, ControlId::RemoteButton(_)))
            .cloned()
    }

    /// Update hover state from a logical pointer coordinate and return `(changed, cursor)`.
    pub fn on_pointer_move(
        &mut self,
        layout: &FrameLayout,
        lx: f32,
        ly: f32,
    ) -> (bool, PointerCursor) {
        let hit = if self.is_recording() {
            layout.hit_control(lx, ly).cloned()
        } else {
            self.hit_target(layout, lx, ly)
        };
        let (new_btn, new_ctrl) = match hit {
            Some(ControlId::RemoteButton(id)) => (Some(id), None),
            other => (None, other),
        };
        let changed = self.hovered_button != new_btn || self.hovered_control != new_ctrl;
        self.hovered_button = new_btn;
        self.hovered_control = new_ctrl;

        let cursor = if self.hovered_button.is_some() {
            PointerCursor::Pointer
        } else if let Some(ctrl) = &self.hovered_control {
            match layout
                .controls
                .iter()
                .rev()
                .find(|c| &c.id == ctrl)
                .map(|c| c.role)
            {
                Some(ControlRole::TextInput) => PointerCursor::Text,
                Some(_) => PointerCursor::Pointer,
                None => PointerCursor::Default,
            }
        } else {
            PointerCursor::Default
        };
        (changed, cursor)
    }

    pub fn on_pointer_leave(&mut self) -> bool {
        self.hovered_button.take().is_some() || self.hovered_control.take().is_some()
    }

    pub fn on_pointer_click(
        &mut self,
        layout: &FrameLayout,
        lx: f32,
        ly: f32,
    ) -> (bool, Vec<StateEffect>) {
        if let Some(target) = self.hit_target(layout, lx, ly) {
            self.activate_control(&target)
        } else {
            (false, Vec::new())
        }
    }

    pub fn on_ime_preedit(&mut self, text: String) -> bool {
        let next = (!text.is_empty()).then_some(text);
        if self.ime_preedit == next {
            false
        } else {
            self.ime_preedit = next;
            true
        }
    }

    pub fn on_ime_disabled(&mut self) -> bool {
        self.ime_preedit.take().is_some()
    }

    pub fn on_a11y_focus(&mut self, ctrl: ControlId) -> bool {
        if self.focused_control.as_ref() == Some(&ctrl) {
            false
        } else {
            self.focused_control = Some(ctrl);
            true
        }
    }

    pub fn is_recording(&self) -> bool {
        self.editor.as_ref().is_some_and(|e| e.recording_key)
    }

    pub fn wants_text_input(&self) -> bool {
        !self.is_recording()
            && (self.show_library
                || self
                    .editor
                    .as_ref()
                    .is_some_and(|e| e.mode == EditorMode::Shell))
    }

    pub fn current_instance(&self) -> Option<&RemoteInstanceInfo> {
        self.instances.get(self.selected_instance_idx)
    }

    pub fn active_profile_id(&self) -> &str {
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

    pub fn active_layout(&self) -> Option<Arc<RenderedRemoteLayout>> {
        self.rendered_layouts.get(self.active_profile_id()).cloned()
    }

    /// Return `(profile_id, generation, svg_source)` if the active layout needs background rasterization.
    pub fn take_pending_layout_job(&mut self) -> Option<(String, u64, String)> {
        let profile_id = self.active_profile_id().to_owned();
        if self.rendered_layouts.contains_key(&profile_id)
            || self.pending_layouts.contains(&profile_id)
            || self.failed_layouts.contains(&profile_id)
        {
            return None;
        }
        let Some(svg) = self
            .library
            .layouts
            .get(&profile_id)
            .map(|l| l.svg().to_owned())
        else {
            self.failed_layouts.insert(profile_id);
            return None;
        };
        self.pending_layouts.insert(profile_id.clone());
        Some((profile_id, self.layout_generation, svg))
    }

    pub fn finish_layout_job(
        &mut self,
        profile_id: String,
        generation: u64,
        rendered: Option<RenderedRemoteLayout>,
    ) -> bool {
        if self.layout_generation != generation {
            return false;
        }
        self.pending_layouts.remove(&profile_id);
        match rendered {
            Some(layout) => {
                self.rendered_layouts.insert(profile_id, Arc::new(layout));
            }
            None => {
                self.failed_layouts.insert(profile_id);
            }
        }
        true
    }

    pub fn effective_action(
        &self,
        profile: Option<&Profile>,
        gesture: GestureKind,
    ) -> Option<Action> {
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

    pub fn format_action(&self, action: &Action) -> String {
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

    /// Apply a backend D-Bus/service event and return whether the visible UI changed.
    pub fn apply_backend_event(&mut self, evt: GuiBackendEvent) -> bool {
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
                        if !self.is_recording()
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
                match result.and_then(|()| CachedLibrary::load_from_store(&self.store)) {
                    Ok(cache) => self.library = cache,
                    Err(err) => {
                        self.library_error = Some(err);
                        return true;
                    }
                }
                self.library_error = None;
                self.i18n = GuiI18n::load_from_store(self.i18n.locale(), &self.store);
                self.layout_generation = self.layout_generation.wrapping_add(1);
                self.rendered_layouts.clear();
                self.pending_layouts.clear();
                self.failed_layouts.clear();
                true
            }
        }
    }

    /// Apply a raw evdev key capture update. Returns `(changed, effects)`.
    pub fn apply_capture_update(&mut self, update: CaptureUpdate) -> (bool, Vec<StateEffect>) {
        let mut effects = Vec::new();
        match update {
            CaptureUpdate::Pending(mods) => {
                if let Some(ed) = self.editor.as_mut()
                    && ed.pending_mods != mods
                {
                    ed.pending_mods = mods;
                    return (true, effects);
                }
                (false, effects)
            }
            CaptureUpdate::Completed(keys) => {
                self.clear_recording_flags(&mut effects);
                if let Some(ed) = self.editor.as_mut() {
                    let gesture = ed.gesture;
                    ed.keys.clone_from(&keys);
                    self.push_binding_command(gesture, Action::Key { keys }, &mut effects);
                }
                (true, effects)
            }
            CaptureUpdate::Cancelled => {
                let had_capture = self
                    .editor
                    .as_ref()
                    .is_some_and(|ed| ed.recording_key || !ed.pending_mods.is_empty());
                self.clear_recording_flags(&mut effects);
                (had_capture, effects)
            }
        }
    }

    fn clear_recording_flags(&mut self, effects: &mut Vec<StateEffect>) {
        if let Some(ed) = self.editor.as_mut() {
            ed.recording_key = false;
            ed.pending_mods.clear();
        }
        effects.push(StateEffect::CancelRawCapture);
    }

    fn push_binding_command(
        &self,
        gesture: GestureKind,
        action: Action,
        effects: &mut Vec<StateEffect>,
    ) {
        if let Some(inst) = self.current_instance() {
            effects.push(StateEffect::SendCommand(GuiCommand::SetBinding {
                instance_id: inst.instance_id.clone(),
                target: self.selected_button.clone(),
                gesture,
                action,
            }));
        }
    }

    /// Activate an interactive control (from pointer click, Enter/Space, or AccessKit action).
    pub fn activate_control(&mut self, control: &ControlId) -> (bool, Vec<StateEffect>) {
        let mut effects = Vec::new();
        match control {
            ControlId::CaptureBackdrop | ControlId::CaptureCancel => {
                self.clear_recording_flags(&mut effects);
                (true, effects)
            }
            _ if self.is_recording() => (false, effects),
            ControlId::DeviceLibraryToggle => {
                self.show_library = !self.show_library;
                self.library_query.clear();
                self.ime_preedit = None;
                self.focused_control = if self.show_library {
                    Some(ControlId::LibrarySearch)
                } else {
                    Some(ControlId::DeviceLibraryToggle)
                };
                (true, effects)
            }
            ControlId::RemoteButton(btn_id) => {
                self.show_library = false;
                self.ime_preedit = None;
                if self.selected_button != *btn_id {
                    self.selected_button.clone_from(btn_id);
                    self.editor = None;
                }
                (true, effects)
            }
            ControlId::ResetDefaults => {
                if let Some(inst) = self.current_instance() {
                    let id = inst.instance_id.clone();
                    self.editor = None;
                    effects.push(StateEffect::SendCommand(GuiCommand::ResetBindings {
                        instance_id: id,
                    }));
                    (true, effects)
                } else {
                    (false, effects)
                }
            }
            ControlId::LangToggle => {
                let next = self.i18n.locale().toggled();
                self.i18n = GuiI18n::load_from_store(next, &self.store);
                effects.push(StateEffect::SetWindowTitle(
                    self.i18n.t("app.title").to_owned(),
                ));
                (true, effects)
            }
            ControlId::GestureRow(kind) => {
                let kind = *kind;
                if self.editor.as_ref().is_some_and(|e| e.gesture == kind) {
                    self.editor = None;
                } else {
                    let profile = self.library.profiles.get(self.active_profile_id());
                    let current = self.effective_action(profile, kind);
                    self.editor = Some(BindingEditorState::from_action(kind, current.as_ref()));
                }
                self.ime_preedit = None;
                (true, effects)
            }
            ControlId::EditorModeTab(mode) => self.select_editor_mode(*mode),
            ControlId::KeyRecorderBox => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.recording_key = true;
                    ed.pending_mods.clear();
                    effects.push(StateEffect::StartRawCapture);
                    (true, effects)
                } else {
                    (false, effects)
                }
            }
            ControlId::MicOption(choice) => {
                let choice = *choice;
                if let Some(ed) = self.editor.as_mut() {
                    let gesture = ed.gesture;
                    ed.mic_choice = choice;
                    let act = BindingEditorState::mic_action(gesture, choice);
                    self.push_binding_command(gesture, act, &mut effects);
                    (true, effects)
                } else {
                    (false, effects)
                }
            }
            ControlId::ShellInput | ControlId::LibrarySearch => {
                self.focused_control = Some(control.clone());
                (true, effects)
            }
            ControlId::GainMinus => self.step_gain(-1.5),
            ControlId::GainPlus => self.step_gain(1.5),
            ControlId::VinputSyncToggle => {
                let next = !self.vinput_sync;
                self.vinput_sync = next;
                effects.push(StateEffect::SendCommand(GuiCommand::VinputSync(next)));
                (true, effects)
            }
            ControlId::ServiceStart => self.request_service(ServiceAction::Start),
            ControlId::ServiceRetry => self.request_service(ServiceAction::Check),
            ControlId::AutostartToggle => {
                if let Some(ServiceStatus::Ready { enabled, .. }) = self.service_status {
                    self.request_service(ServiceAction::Autostart(!enabled))
                } else {
                    (false, effects)
                }
            }
            ControlId::LibrarySync | ControlId::LibraryBack | ControlId::LibraryProfile(_) => {
                self.activate_library_control(control)
            }
        }
    }

    fn activate_library_control(&mut self, control: &ControlId) -> (bool, Vec<StateEffect>) {
        let mut effects = Vec::new();
        match control {
            ControlId::LibrarySync => {
                if self.syncing_registry {
                    (false, effects)
                } else {
                    self.syncing_registry = true;
                    self.library_error = None;
                    effects.push(StateEffect::SendCommand(GuiCommand::SyncRegistry));
                    (true, effects)
                }
            }
            ControlId::LibraryBack => {
                self.show_library = false;
                self.library_query.clear();
                self.ime_preedit = None;
                (true, effects)
            }
            ControlId::LibraryProfile(profile_id) => {
                if let Some(inst) = self.instances.get_mut(self.selected_instance_idx) {
                    inst.profile_id.clone_from(profile_id);
                    inst.profile_overridden = true;
                    effects.push(StateEffect::SendCommand(GuiCommand::SetProfile {
                        instance_id: inst.instance_id.clone(),
                        profile_id: profile_id.clone(),
                    }));
                }
                self.show_library = false;
                self.library_query.clear();
                self.ime_preedit = None;
                (true, effects)
            }
            _ => (false, effects),
        }
    }

    fn select_editor_mode(&mut self, mode: EditorMode) -> (bool, Vec<StateEffect>) {
        let mut effects = Vec::new();
        self.clear_recording_flags(&mut effects);
        let Some(gesture) = self.editor.as_ref().map(|e| e.gesture) else {
            return (false, effects);
        };
        let allow_capture = gesture == GestureKind::Hold
            || self
                .instances
                .get(self.selected_instance_idx)
                .is_some_and(|i| i.supports_toggle_capture);

        let Some(ed) = self.editor.as_mut() else {
            return (false, effects);
        };
        ed.mode = mode;
        if mode == EditorMode::Mic && ed.mic_choice == MicChoice::Capture && !allow_capture {
            ed.mic_choice = MicChoice::Mute;
        }
        let choice = ed.mic_choice;
        match mode {
            EditorMode::None => {
                self.push_binding_command(gesture, Action::None, &mut effects);
            }
            EditorMode::Mic => {
                let act = BindingEditorState::mic_action(gesture, choice);
                self.push_binding_command(gesture, act, &mut effects);
            }
            EditorMode::Key => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.recording_key = true;
                    ed.pending_mods.clear();
                }
                effects.push(StateEffect::StartRawCapture);
            }
            EditorMode::Shell => {
                self.focused_control = Some(ControlId::ShellInput);
            }
        }
        (true, effects)
    }

    fn step_gain(&mut self, delta: f64) -> (bool, Vec<StateEffect>) {
        let mut effects = Vec::new();
        if let Some(inst) = self.instances.get_mut(self.selected_instance_idx) {
            inst.gain_db = (inst.gain_db + delta).clamp(-12.0, 18.0);
            effects.push(StateEffect::SendCommand(GuiCommand::InstanceGain {
                instance_id: inst.instance_id.clone(),
                gain_db: inst.gain_db,
            }));
            return (true, effects);
        }
        (false, effects)
    }

    fn request_service(&mut self, action: ServiceAction) -> (bool, Vec<StateEffect>) {
        let mut effects = Vec::new();
        if self.service_status.is_some() {
            self.service_status = None;
            effects.push(StateEffect::RequestService(action));
            return (true, effects);
        }
        (false, effects)
    }

    /// Handle committed text (from keyboard or IME) for active text inputs.
    pub fn handle_text_input(&mut self, text: &str) -> bool {
        if self.is_recording() || text.is_empty() {
            return false;
        }
        let filtered: String = text.chars().filter(|c| !c.is_control()).collect();
        if filtered.is_empty() {
            return false;
        }
        if self.show_library {
            self.library_query.push_str(&filtered);
            self.ime_preedit = None;
            return true;
        }
        if let Some(ed) = self.editor.as_mut()
            && ed.mode == EditorMode::Shell
        {
            ed.shell_input.push_str(&filtered);
            self.ime_preedit = None;
            return true;
        }
        false
    }

    pub fn handle_backspace(&mut self) -> bool {
        if self.is_recording() {
            return false;
        }
        if self.show_library {
            return self.library_query.pop().is_some();
        }
        if let Some(ed) = self.editor.as_mut()
            && ed.mode == EditorMode::Shell
        {
            return ed.shell_input.pop().is_some();
        }
        false
    }

    pub fn handle_escape(&mut self) -> bool {
        if self.is_recording() {
            return false;
        }
        if self.show_library {
            self.show_library = false;
            self.library_query.clear();
            self.ime_preedit = None;
            return true;
        }
        if self.editor.is_some() {
            self.editor = None;
            self.ime_preedit = None;
            return true;
        }
        self.focused_control.take().is_some()
    }

    pub fn handle_enter(&mut self) -> (bool, Vec<StateEffect>) {
        if self.is_recording() {
            return (false, Vec::new());
        }
        if !self.show_library
            && let Some(ed) = self.editor.as_ref()
            && ed.mode == EditorMode::Shell
        {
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
            let mut effects = Vec::new();
            self.push_binding_command(gesture, action, &mut effects);
            return (true, effects);
        }
        if let Some(focused) = self.focused_control.clone() {
            return self.activate_control(&focused);
        }
        (false, Vec::new())
    }

    /// Cycle keyboard focus across the currently visible focusable controls.
    pub fn cycle_focus(&mut self, focus_order: &[ControlId], reverse: bool) -> bool {
        if self.is_recording() || focus_order.is_empty() {
            return false;
        }
        let next = match &self.focused_control {
            Some(current) => {
                if let Some(pos) = focus_order.iter().position(|id| id == current) {
                    if reverse {
                        if pos == 0 {
                            focus_order.len() - 1
                        } else {
                            pos - 1
                        }
                    } else {
                        (pos + 1) % focus_order.len()
                    }
                } else {
                    0
                }
            }
            None => {
                if reverse {
                    focus_order.len() - 1
                } else {
                    0
                }
            }
        };
        self.focused_control = focus_order.get(next).cloned();
        true
    }
}

pub fn should_redraw_meter(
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

    #[test]
    fn shell_input_splits_words_and_empty_writes_none() {
        let mut state = GuiState::new(Some(ServiceStatus::Unavailable));
        state.instances.push(RemoteInstanceInfo {
            instance_id: "bt:1:2:3".into(),
            profile_id: "remote.xiaomi.rc001_ms".into(),
            profile_overridden: false,
            bus: "bluetooth".into(),
            vid: "2717".into(),
            pid: "32b8".into(),
            version: String::new(),
            model_number: String::new(),
            connected: true,
            evdev_grabbed: true,
            active_audio: false,
            muted: false,
            battery: 80,
            gain_db: 0.0,
            supports_toggle_capture: false,
            protocol_version: String::new(),
            interaction_model: String::new(),
        });
        state.editor = Some(BindingEditorState::from_action(
            GestureKind::Tap,
            Some(&Action::Shell {
                command: vec!["echo".into()],
            }),
        ));
        assert!(state.handle_text_input(" hello"));
        let (changed, effects) = state.handle_enter();
        assert!(changed);
        assert!(matches!(
            effects.as_slice(),
            [StateEffect::SendCommand(GuiCommand::SetBinding {
                action: Action::Shell { command },
                ..
            })] if command == &["echo", "hello"]
        ));
    }

    #[test]
    fn mic_action_maps_hold_and_tap_capture() {
        assert_eq!(
            BindingEditorState::mic_action(GestureKind::Hold, MicChoice::Capture),
            Action::Mic {
                op: MicActionOp::HoldToTalk
            }
        );
        assert_eq!(
            BindingEditorState::mic_action(GestureKind::Tap, MicChoice::Capture),
            Action::Mic {
                op: MicActionOp::ToggleCapture
            }
        );
    }
}
