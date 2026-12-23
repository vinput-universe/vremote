//! Pure-CPU 2D renderer using `tiny-skia` (`resvg::tiny_skia`) and `TextEngine`.
//! Produces both the rendered `Pixmap` and an exact `FrameLayout` for hit-testing,
//! keyboard focus traversal, IME positioning, and AccessKit bounds.

use resvg::tiny_skia::{
    Color, FillRule, FilterQuality, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke,
    Transform,
};
use vremote_core::CONFIG_SCHEMA_VERSION;
use vremote_core::profile::{Action, GestureKind, Profile};

use crate::keymap::{format_evdev_keys, pretty_key_name};
use crate::service::ServiceStatus;
use crate::state::{BindingEditorState, ControlId, EditorMode, GuiState, MicChoice};
use crate::svg_remote::RenderedRemoteLayout;
use crate::text::{FontWeight, RectPx, TextAlign, TextEngine, TextOverflow, TextStyle};

const STAGE_WIDTH: f32 = 300.0;
const STAGE_SVG_MAX_HEIGHT: f32 = 416.0;

// Palette matching the original vremote-gui design tokens.
const BG_ROOT: [u8; 4] = [0x14, 0x17, 0x1d, 0xff];
const BG_STAGE: [u8; 4] = [0x11, 0x13, 0x18, 0xff];
const BG_CARD: [u8; 4] = [0x1b, 0x1f, 0x27, 0xff];
const BG_TAB_ACTIVE: [u8; 4] = [0x21, 0x26, 0x31, 0xff];
const BG_MODAL_CARD: [u8; 4] = [0x1a, 0x1e, 0x28, 0xff];
const BG_MODAL_BACKDROP: [u8; 4] = [0x08, 0x0a, 0x0e, 0xa8];
const BG_DRAWER: [u8; 4] = [0x00, 0x00, 0x00, 0x38];

const TEXT_PRIMARY: [u8; 4] = [0xee, 0xf1, 0xf6, 0xff];
const TEXT_SECONDARY: [u8; 4] = [0x8a, 0x94, 0xa6, 0xff];
const TEXT_SERVICE: [u8; 4] = [0xa6, 0xb0, 0xc1, 0xff];
const TEXT_VERSION: [u8; 4] = [0xba, 0xc4, 0xd6, 0xff];
const TEXT_MUTED: [u8; 4] = [0x5e, 0x67, 0x78, 0xff];

const ACCENT_BLUE: [u8; 4] = [0x38, 0xbd, 0xf8, 0xff];
const ACCENT_BLUE_LIGHT: [u8; 4] = [0x7d, 0xd3, 0xfc, 0xff];
const ACCENT_GREEN: [u8; 4] = [0x34, 0xd3, 0x99, 0xff];
const ACCENT_ORANGE: [u8; 4] = [0xfd, 0xba, 0x74, 0xff];
const ACCENT_RED: [u8; 4] = [0xef, 0x44, 0x44, 0xff];

const BORDER_SUBTLE: [u8; 4] = [0xff, 0xff, 0xff, 0x12];
const BORDER_MEDIUM: [u8; 4] = [0xff, 0xff, 0xff, 0x1e];
const FOCUS_RING: [u8; 4] = [0x38, 0xbd, 0xf8, 0xcc];

/// Logical-pixel rectangle used for layout, hit testing, and AccessKit bounds.
#[derive(Debug, Clone, Copy, Default)]
pub struct LogicalRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl LogicalRect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }

    pub fn to_px(self, scale: f32) -> RectPx {
        RectPx {
            x: self.x * scale,
            y: self.y * scale,
            w: self.w * scale,
            h: self.h * scale,
        }
    }
}

/// Interactive widget metadata collected during a frame render.
#[derive(Debug, Clone)]
pub struct ControlHit {
    pub id: ControlId,
    pub rect: LogicalRect,
    pub label: String,
    pub role: ControlRole,
    pub toggled: Option<bool>,
    pub disabled: bool,
    pub value: Option<String>,
}

/// Semantic role mapped to AccessKit nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlRole {
    Button,
    Switch,
    Tab,
    TextInput,
    ListItem,
}

/// Layout output of the most recent rendered frame.
#[derive(Debug, Default, Clone)]
pub struct FrameLayout {
    pub width: f32,
    pub height: f32,
    pub scale: f32,
    pub controls: Vec<ControlHit>,
    pub svg_canvas: Option<LogicalRect>,
    pub ime_rect: Option<LogicalRect>,
}

impl FrameLayout {
    /// Hit-test a logical pointer position against interactive controls (topmost first).
    pub fn hit_control(&self, x: f32, y: f32) -> Option<&ControlId> {
        self.controls
            .iter()
            .rev()
            .find(|c| !c.disabled && c.rect.contains(x, y))
            .map(|c| &c.id)
    }

    /// Ordered list of keyboard-focusable controls for Tab navigation.
    pub fn focus_order(&self) -> Vec<ControlId> {
        self.controls
            .iter()
            .filter(|c| {
                !c.disabled
                    && !matches!(
                        c.id,
                        ControlId::CaptureBackdrop | ControlId::RemoteButton(_)
                    )
            })
            .map(|c| c.id.clone())
            .collect()
    }
}

/// Stateful CPU renderer holding the FreeType/Fontconfig text engine.
#[derive(Debug, Default)]
pub struct CpuRenderer {
    text: TextEngine,
}

impl CpuRenderer {
    pub fn new() -> Self {
        Self {
            text: TextEngine::new(),
        }
    }

    /// Render the full UI into `pixmap` and return the interactive `FrameLayout`.
    #[allow(clippy::cast_precision_loss)]
    pub fn render(&mut self, pixmap: &mut Pixmap, state: &GuiState, scale: f32) -> FrameLayout {
        let scale = scale.max(0.5);
        let logical_w = (pixmap.width() as f32) / scale;
        let logical_h = (pixmap.height() as f32) / scale;

        let mut layout = FrameLayout {
            width: logical_w,
            height: logical_h,
            scale,
            controls: Vec::with_capacity(32),
            svg_canvas: None,
            ime_rect: None,
        };

        // Clear root background.
        pixmap.fill(rgba(BG_ROOT));

        let stage_w = STAGE_WIDTH.min(logical_w * 0.45);
        self.draw_stage(pixmap, state, &mut layout, stage_w, logical_h);

        let right_rect = LogicalRect::new(stage_w, 0.0, (logical_w - stage_w).max(0.0), logical_h);
        if state.show_library {
            self.draw_library(pixmap, state, &mut layout, right_rect);
        } else {
            self.draw_inspector(pixmap, state, &mut layout, right_rect);
        }

        if let Some(editor) = &state.editor
            && editor.recording_key
        {
            self.draw_capture_modal(pixmap, state, editor, &mut layout);
        }

        // Draw keyboard focus ring over the focused control.
        if let Some(focused) = &state.focused_control
            && let Some(hit) = layout.controls.iter().rev().find(|c| &c.id == focused)
        {
            stroke_round_rect(pixmap, hit.rect, 7.0, 1.5, FOCUS_RING, scale);
        }

        layout
    }

    fn draw_stage(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        layout: &mut FrameLayout,
        stage_w: f32,
        logical_h: f32,
    ) {
        let scale = layout.scale;
        fill_rect(
            pixmap,
            LogicalRect::new(0.0, 0.0, stage_w, logical_h),
            BG_STAGE,
            scale,
        );
        fill_rect(
            pixmap,
            LogicalRect::new(stage_w - 1.0, 0.0, 1.0, logical_h),
            BORDER_SUBTLE,
            scale,
        );

        let pad_x = 20.0;
        let pad_y = 22.0;
        let inner_w = (stage_w - pad_x * 2.0).max(40.0);

        // Top bar: device selector button + battery percentage.
        let profile_id = state.active_profile_id();
        let device_title = if let Some(inst) = state.current_instance() {
            state.i18n.remote_title(&inst.profile_id).to_owned()
        } else if state.library.profiles.contains_key(profile_id) {
            state.i18n.remote_title(profile_id).to_owned()
        } else {
            state.i18n.t("header.no_device").to_owned()
        };
        let battery_text = state
            .current_instance()
            .filter(|i| i.battery >= 0)
            .map(|i| format!("{}%", i.battery));
        let battery_w = if battery_text.is_some() { 38.0 } else { 0.0 };

        let toggle_rect = LogicalRect::new(pad_x, pad_y, (inner_w - battery_w).max(60.0), 26.0);
        let toggle_hovered = state.hovered_control == Some(ControlId::DeviceLibraryToggle);
        if state.show_library {
            fill_round_rect(pixmap, toggle_rect, 6.0, [0x38, 0xbd, 0xf8, 0x24], scale);
        } else if toggle_hovered {
            fill_round_rect(pixmap, toggle_rect, 6.0, [0xff, 0xff, 0xff, 0x0c], scale);
        }

        let dot_color = if !state.daemon_online {
            ACCENT_RED
        } else if state.audio_active {
            ACCENT_BLUE
        } else {
            ACCENT_GREEN
        };
        fill_circle(
            pixmap,
            toggle_rect.x + 9.5,
            toggle_rect.y + toggle_rect.h * 0.5,
            3.5,
            dot_color,
            scale,
        );
        self.draw_label(
            pixmap,
            LogicalRect::new(
                toggle_rect.x + 20.0,
                toggle_rect.y,
                (toggle_rect.w - 36.0).max(10.0),
                toggle_rect.h,
            ),
            &device_title,
            12.0,
            FontWeight::Medium,
            TEXT_PRIMARY,
            TextAlign::Left,
            TextOverflow::EllipsisEnd,
            scale,
        );
        self.draw_label(
            pixmap,
            LogicalRect::new(
                toggle_rect.x + toggle_rect.w - 16.0,
                toggle_rect.y,
                14.0,
                toggle_rect.h,
            ),
            "▾",
            12.0,
            FontWeight::Regular,
            TEXT_SECONDARY,
            TextAlign::Center,
            TextOverflow::Clip,
            scale,
        );
        layout.controls.push(ControlHit {
            id: ControlId::DeviceLibraryToggle,
            rect: toggle_rect,
            label: device_title,
            role: ControlRole::Button,
            toggled: Some(state.show_library),
            disabled: false,
            value: None,
        });

        if let Some(batt) = battery_text {
            self.draw_label(
                pixmap,
                LogicalRect::new(pad_x + inner_w - battery_w, pad_y, battery_w, 26.0),
                &batt,
                12.0,
                FontWeight::Regular,
                TEXT_SECONDARY,
                TextAlign::Right,
                TextOverflow::Clip,
                scale,
            );
        }

        // Bottom virtual mic meter.
        let meter_block_h = 30.0;
        let meter_top = (logical_h - pad_y - meter_block_h).max(pad_y + 40.0);
        self.draw_stage_meter(
            pixmap,
            state,
            LogicalRect::new(pad_x, meter_top, inner_w, meter_block_h),
            scale,
        );

        // Center SVG remote canvas.
        let avail_top = pad_y + 38.0;
        let avail_h = (meter_top - avail_top - 14.0).max(80.0);
        let rendered = state.active_layout();
        self.draw_remote_canvas(
            pixmap,
            state,
            rendered.as_deref(),
            layout,
            LogicalRect::new(pad_x, avail_top, inner_w, avail_h),
        );
    }

    fn draw_stage_meter(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        area: LogicalRect,
        scale: f32,
    ) {
        let db_text = format!("{:.1} dB", state.audio_rms_db);
        self.draw_label(
            pixmap,
            LogicalRect::new(area.x, area.y, area.w - 64.0, 16.0),
            state.i18n.t("stage.virtual_mic"),
            12.0,
            FontWeight::Regular,
            TEXT_SECONDARY,
            TextAlign::Left,
            TextOverflow::EllipsisEnd,
            scale,
        );
        self.draw_label(
            pixmap,
            LogicalRect::new(area.x + area.w - 64.0, area.y, 64.0, 16.0),
            &db_text,
            12.0,
            FontWeight::Regular,
            TEXT_SECONDARY,
            TextAlign::Right,
            TextOverflow::Clip,
            scale,
        );
        let bar_rect = LogicalRect::new(area.x, area.y + 23.0, area.w, 4.0);
        fill_round_rect(pixmap, bar_rect, 2.0, [0xff, 0xff, 0xff, 0x14], scale);
        let level_ratio = ((state.audio_rms_db + 60.0) / 60.0).clamp(0.0, 1.0);
        #[allow(clippy::cast_possible_truncation)]
        let fill_w = (area.w * level_ratio as f32).max(0.0);
        if fill_w > 0.5 {
            fill_round_rect(
                pixmap,
                LogicalRect::new(bar_rect.x, bar_rect.y, fill_w, bar_rect.h),
                2.0,
                ACCENT_BLUE,
                scale,
            );
        }
    }

    fn draw_remote_canvas(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        rendered: Option<&RenderedRemoteLayout>,
        layout: &mut FrameLayout,
        area: LogicalRect,
    ) {
        let scale = layout.scale;
        let Some(remote) = rendered else {
            self.draw_label(
                pixmap,
                area,
                "vremote profile sync",
                12.0,
                FontWeight::Regular,
                TEXT_SECONDARY,
                TextAlign::Center,
                TextOverflow::Clip,
                scale,
            );
            return;
        };

        let mut canvas_h = STAGE_SVG_MAX_HEIGHT.min(area.h);
        let mut canvas_w = canvas_h * remote.aspect_ratio;
        if canvas_w > area.w {
            canvas_w = area.w;
            canvas_h = (canvas_w / remote.aspect_ratio).max(1.0);
        }
        let cx = area.x + (area.w - canvas_w) * 0.5;
        let cy = area.y + (area.h - canvas_h) * 0.5;
        let canvas_rect = LogicalRect::new(cx, cy, canvas_w, canvas_h);
        layout.svg_canvas = Some(canvas_rect);

        draw_pixmap_scaled(pixmap, &remote.image, canvas_rect, scale);

        let profile_id = state.active_profile_id();
        for (btn_id, shape) in &remote.buttons {
            let is_pressed = state.pressed_buttons.contains(btn_id);
            let is_selected = !state.show_library && state.selected_button == *btn_id;
            let is_hovered = state.hovered_button.as_deref() == Some(btn_id.as_str());
            let overlay = if is_pressed {
                shape.pressed_image()
            } else if is_selected {
                shape.selected_image()
            } else if is_hovered {
                shape.hover_image()
            } else {
                None
            };
            let btn_rect = LogicalRect::new(
                cx + shape.rect.x * canvas_w,
                cy + shape.rect.y * canvas_h,
                shape.rect.w * canvas_w,
                shape.rect.h * canvas_h,
            );
            if let Some(overlay_pm) = overlay {
                draw_pixmap_scaled(pixmap, &overlay_pm, btn_rect, scale);
            }
            layout.controls.push(ControlHit {
                id: ControlId::RemoteButton(btn_id.clone()),
                rect: btn_rect,
                label: state.i18n.button_label(profile_id, btn_id).to_owned(),
                role: ControlRole::Button,
                toggled: Some(is_selected),
                disabled: false,
                value: None,
            });
        }
    }

    fn draw_inspector(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        layout: &mut FrameLayout,
        area: LogicalRect,
    ) {
        let scale = layout.scale;
        let pad_x = 28.0;
        let pad_top = 26.0;
        let pad_bottom = 22.0;
        let x = area.x + pad_x;
        let w = (area.w - pad_x * 2.0).max(120.0);

        // Header: button title + Reset + Lang toggle.
        let profile_id = state.active_profile_id();
        let profile = state.library.profiles.get(profile_id);
        let btn_title = state
            .i18n
            .button_label(profile_id, &state.selected_button)
            .to_owned();

        let lang_label = state.i18n.t("header.lang_toggle").to_owned();
        let reset_label = state.i18n.t("inspector.reset_defaults").to_owned();
        let lang_w = self.measure_logical(&lang_label, 12.0, FontWeight::Regular, scale) + 14.0;
        let reset_w = self.measure_logical(&reset_label, 12.0, FontWeight::Regular, scale) + 14.0;

        let header_y = area.y + pad_top;
        let lang_rect = LogicalRect::new(x + w - lang_w, header_y + 2.0, lang_w, 24.0);
        let reset_rect =
            LogicalRect::new(lang_rect.x - 10.0 - reset_w, header_y + 2.0, reset_w, 24.0);

        self.draw_label(
            pixmap,
            LogicalRect::new(x, header_y, (reset_rect.x - x - 12.0).max(40.0), 28.0),
            &btn_title,
            20.0,
            FontWeight::SemiBold,
            TEXT_PRIMARY,
            TextAlign::Left,
            TextOverflow::EllipsisEnd,
            scale,
        );

        self.draw_ghost_button(
            pixmap,
            state,
            layout,
            ControlId::ResetDefaults,
            reset_rect,
            &reset_label,
        );
        self.draw_ghost_button(
            pixmap,
            state,
            layout,
            ControlId::LangToggle,
            lang_rect,
            &lang_label,
        );

        let mut cur_y = header_y + 46.0;
        if state
            .current_instance()
            .is_some_and(|i| state.binding_errors.contains(&i.instance_id))
        {
            self.draw_label(
                pixmap,
                LogicalRect::new(x, cur_y, w, 18.0),
                state.i18n.t("inspector.config_error"),
                12.0,
                FontWeight::Regular,
                ACCENT_ORANGE,
                TextAlign::Left,
                TextOverflow::EllipsisEnd,
                scale,
            );
            cur_y += 24.0;
        }

        self.draw_gestures_group(
            pixmap,
            state,
            profile,
            layout,
            LogicalRect::new(x, cur_y, w, 0.0),
        );

        // Footer + service bar pinned at bottom.
        let service_h = 32.0;
        let footer_h = 38.0;
        let service_y = (area.y + area.h - pad_bottom - service_h).max(cur_y + 180.0);
        let footer_y = service_y - 10.0 - footer_h;

        self.draw_footer_bar(
            pixmap,
            state,
            layout,
            LogicalRect::new(x, footer_y, w, footer_h),
        );
        self.draw_service_bar(
            pixmap,
            state,
            layout,
            LogicalRect::new(x, service_y, w, service_h),
        );
    }

    fn draw_gestures_group(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        profile: Option<&Profile>,
        layout: &mut FrameLayout,
        origin: LogicalRect,
    ) {
        let scale = layout.scale;
        let row_h = 44.0;
        let rows = [
            (GestureKind::Tap, "gesture.tap"),
            (GestureKind::DoubleTap, "gesture.double_tap"),
            (GestureKind::Hold, "gesture.hold"),
        ];

        // Compute total card height first so we can draw the rounded container background.
        let mut total_h = row_h * 3.0;
        let drawer_h = state.editor.as_ref().map_or(0.0, inline_editor_height);
        total_h += drawer_h;

        let card_rect = LogicalRect::new(origin.x, origin.y, origin.w, total_h);
        fill_round_rect(pixmap, card_rect, 12.0, BG_CARD, scale);

        let mut y = origin.y;
        for (idx, (kind, key)) in rows.into_iter().enumerate() {
            if idx > 0 {
                fill_rect(
                    pixmap,
                    LogicalRect::new(origin.x + 1.0, y, origin.w - 2.0, 1.0),
                    BORDER_SUBTLE,
                    scale,
                );
            }
            let row_rect = LogicalRect::new(origin.x, y, origin.w, row_h);
            let is_open = state.editor.as_ref().is_some_and(|e| e.gesture == kind);
            let is_hovered = state.hovered_control == Some(ControlId::GestureRow(kind));
            if is_open {
                fill_rect(
                    pixmap,
                    LogicalRect::new(origin.x + 1.0, y + 1.0, origin.w - 2.0, row_h - 1.0),
                    [0x38, 0xbd, 0xf8, 0x10],
                    scale,
                );
            } else if is_hovered {
                fill_rect(
                    pixmap,
                    LogicalRect::new(origin.x + 1.0, y + 1.0, origin.w - 2.0, row_h - 1.0),
                    [0xff, 0xff, 0xff, 0x08],
                    scale,
                );
            }

            let current = state.effective_action(profile, kind);
            let is_empty = matches!(current, None | Some(Action::None));
            let action_text = current.as_ref().map_or_else(
                || state.i18n.t("action.unbound").to_owned(),
                |a| state.format_action(a),
            );
            let gesture_label = state.i18n.t(key).to_owned();

            self.draw_label(
                pixmap,
                LogicalRect::new(origin.x + 16.0, y, origin.w * 0.4, row_h),
                &gesture_label,
                14.0,
                FontWeight::Regular,
                TEXT_PRIMARY,
                TextAlign::Left,
                TextOverflow::EllipsisEnd,
                scale,
            );
            self.draw_label(
                pixmap,
                LogicalRect::new(origin.x + origin.w * 0.42, y, origin.w * 0.58 - 34.0, row_h),
                &action_text,
                12.0,
                FontWeight::Regular,
                if is_empty { TEXT_MUTED } else { ACCENT_BLUE },
                TextAlign::Right,
                TextOverflow::EllipsisEnd,
                scale,
            );
            self.draw_label(
                pixmap,
                LogicalRect::new(origin.x + origin.w - 28.0, y, 16.0, row_h),
                if is_open { "⌄" } else { "›" },
                14.0,
                FontWeight::Regular,
                if is_open { ACCENT_BLUE } else { TEXT_MUTED },
                TextAlign::Center,
                TextOverflow::Clip,
                scale,
            );

            layout.controls.push(ControlHit {
                id: ControlId::GestureRow(kind),
                rect: row_rect,
                label: format!("{gesture_label}: {action_text}"),
                role: ControlRole::Button,
                toggled: Some(is_open),
                disabled: false,
                value: Some(action_text),
            });

            y += row_h;

            if is_open && let Some(editor) = &state.editor {
                let d_rect = LogicalRect::new(origin.x + 1.0, y, origin.w - 2.0, drawer_h);
                self.draw_inline_editor(pixmap, state, editor, layout, d_rect);
                y += drawer_h;
            }
        }

        stroke_round_rect(pixmap, card_rect, 12.0, 1.0, BORDER_SUBTLE, scale);
    }

    fn draw_inline_editor(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        editor: &BindingEditorState,
        layout: &mut FrameLayout,
        rect: LogicalRect,
    ) {
        let scale = layout.scale;
        fill_rect(pixmap, rect, BG_DRAWER, scale);
        fill_rect(
            pixmap,
            LogicalRect::new(rect.x, rect.y, rect.w, 1.0),
            BORDER_SUBTLE,
            scale,
        );

        let inner_x = rect.x + 16.0;
        let inner_w = (rect.w - 32.0).max(80.0);
        let tabs_rect = LogicalRect::new(inner_x, rect.y + 12.0, inner_w, 30.0);
        fill_round_rect(pixmap, tabs_rect, 8.0, [0xff, 0xff, 0xff, 0x0a], scale);

        let modes = [
            (EditorMode::Key, "editor.mode.key"),
            (EditorMode::Mic, "editor.mode.mic"),
            (EditorMode::Shell, "editor.mode.shell"),
            (EditorMode::None, "editor.mode.none"),
        ];
        let tab_w = (inner_w - 6.0 - 6.0) / 4.0;
        for (idx, (mode, label_key)) in modes.into_iter().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let tx = tabs_rect.x + 3.0 + (idx as f32) * (tab_w + 2.0);
            let t_rect = LogicalRect::new(tx, tabs_rect.y + 3.0, tab_w, 24.0);
            let selected = editor.mode == mode;
            let hovered = state.hovered_control == Some(ControlId::EditorModeTab(mode));
            if selected {
                fill_round_rect(pixmap, t_rect, 6.0, BG_TAB_ACTIVE, scale);
            } else if hovered {
                fill_round_rect(pixmap, t_rect, 6.0, [0xff, 0xff, 0xff, 0x0c], scale);
            }
            let label = state.i18n.t(label_key).to_owned();
            self.draw_label(
                pixmap,
                t_rect,
                &label,
                12.0,
                FontWeight::Regular,
                if selected {
                    TEXT_PRIMARY
                } else {
                    TEXT_SECONDARY
                },
                TextAlign::Center,
                TextOverflow::EllipsisEnd,
                scale,
            );
            layout.controls.push(ControlHit {
                id: ControlId::EditorModeTab(mode),
                rect: t_rect,
                label,
                role: ControlRole::Tab,
                toggled: Some(selected),
                disabled: false,
                value: None,
            });
        }

        let body_y = tabs_rect.y + tabs_rect.h + 11.0;
        match editor.mode {
            EditorMode::Key => self.draw_key_recorder_box(
                pixmap,
                state,
                editor,
                layout,
                LogicalRect::new(inner_x, body_y, inner_w, 34.0),
            ),
            EditorMode::Mic => self.draw_mic_picker(
                pixmap,
                state,
                editor.gesture,
                editor.mic_choice,
                layout,
                LogicalRect::new(inner_x, body_y, inner_w, 32.0),
            ),
            EditorMode::Shell => self.draw_shell_input_box(
                pixmap,
                state,
                &editor.shell_input,
                layout,
                LogicalRect::new(inner_x, body_y, inner_w, 32.0),
            ),
            EditorMode::None => {}
        }
    }

    fn draw_key_recorder_box(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        editor: &BindingEditorState,
        layout: &mut FrameLayout,
        box_rect: LogicalRect,
    ) {
        let scale = layout.scale;
        let hovered = state.hovered_control == Some(ControlId::KeyRecorderBox);
        fill_round_rect(
            pixmap,
            box_rect,
            8.0,
            if hovered {
                [0xff, 0xff, 0xff, 0x14]
            } else {
                [0xff, 0xff, 0xff, 0x0a]
            },
            scale,
        );
        stroke_round_rect(pixmap, box_rect, 8.0, 1.0, BORDER_MEDIUM, scale);
        let label = if editor.keys.is_empty() {
            state.i18n.t("editor.record_idle").to_owned()
        } else {
            format_evdev_keys(&editor.keys)
        };
        self.draw_label(
            pixmap,
            box_rect,
            &label,
            12.0,
            FontWeight::Regular,
            TEXT_PRIMARY,
            TextAlign::Center,
            TextOverflow::EllipsisEnd,
            scale,
        );
        layout.controls.push(ControlHit {
            id: ControlId::KeyRecorderBox,
            rect: box_rect,
            label,
            role: ControlRole::Button,
            toggled: None,
            disabled: false,
            value: None,
        });
    }

    fn draw_shell_input_box(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        shell_input: &str,
        layout: &mut FrameLayout,
        box_rect: LogicalRect,
    ) {
        let scale = layout.scale;
        fill_round_rect(pixmap, box_rect, 8.0, [0xff, 0xff, 0xff, 0x0a], scale);
        stroke_round_rect(pixmap, box_rect, 8.0, 1.0, ACCENT_BLUE, scale);

        let (display, is_placeholder) = compose_input_display(
            shell_input,
            state.ime_preedit.as_deref(),
            state.i18n.t("editor.shell_hint"),
        );
        self.draw_label(
            pixmap,
            LogicalRect::new(box_rect.x + 11.0, box_rect.y, box_rect.w - 22.0, box_rect.h),
            &display,
            12.0,
            FontWeight::Regular,
            if is_placeholder {
                TEXT_MUTED
            } else {
                TEXT_PRIMARY
            },
            TextAlign::Left,
            TextOverflow::Tail,
            scale,
        );
        layout.ime_rect = Some(box_rect);
        layout.controls.push(ControlHit {
            id: ControlId::ShellInput,
            rect: box_rect,
            label: state.i18n.t("editor.mode.shell").to_owned(),
            role: ControlRole::TextInput,
            toggled: None,
            disabled: false,
            value: Some(shell_input.to_owned()),
        });
    }

    fn draw_mic_picker(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        gesture: GestureKind,
        current: MicChoice,
        layout: &mut FrameLayout,
        area: LogicalRect,
    ) {
        let scale = layout.scale;
        let supports_toggle = state
            .current_instance()
            .is_some_and(|i| i.supports_toggle_capture);
        let allow_capture = gesture == GestureKind::Hold || supports_toggle;
        let capture_label = if gesture == GestureKind::Hold {
            "action.mic.hold_to_talk"
        } else {
            "action.mic.toggle_capture"
        };

        let mut options: Vec<(MicChoice, &'static str)> = Vec::with_capacity(3);
        if allow_capture {
            options.push((MicChoice::Capture, capture_label));
        }
        options.push((MicChoice::Mute, "action.mic.mute"));
        options.push((MicChoice::ToggleVinput, "action.mic.toggle_vinput"));

        let gap = 8.0;
        #[allow(clippy::cast_precision_loss)]
        let opt_w =
            (area.w - gap * (options.len().saturating_sub(1) as f32)) / (options.len() as f32);

        for (idx, (choice, label_key)) in options.into_iter().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let ox = area.x + (idx as f32) * (opt_w + gap);
            let o_rect = LogicalRect::new(ox, area.y, opt_w, area.h);
            let selected = current == choice;
            let hovered = state.hovered_control == Some(ControlId::MicOption(choice));
            fill_round_rect(
                pixmap,
                o_rect,
                8.0,
                if selected {
                    [0x38, 0xbd, 0xf8, 0x24]
                } else if hovered {
                    [0xff, 0xff, 0xff, 0x12]
                } else {
                    [0xff, 0xff, 0xff, 0x08]
                },
                scale,
            );
            stroke_round_rect(
                pixmap,
                o_rect,
                8.0,
                1.0,
                if selected { ACCENT_BLUE } else { BORDER_SUBTLE },
                scale,
            );
            let label = state.i18n.t(label_key).to_owned();
            self.draw_label(
                pixmap,
                LogicalRect::new(
                    o_rect.x + 6.0,
                    o_rect.y,
                    (o_rect.w - 12.0).max(8.0),
                    o_rect.h,
                ),
                &label,
                12.0,
                FontWeight::Regular,
                if selected {
                    TEXT_PRIMARY
                } else {
                    TEXT_SECONDARY
                },
                TextAlign::Center,
                TextOverflow::EllipsisEnd,
                scale,
            );
            layout.controls.push(ControlHit {
                id: ControlId::MicOption(choice),
                rect: o_rect,
                label,
                role: ControlRole::Button,
                toggled: Some(selected),
                disabled: false,
                value: None,
            });
        }
    }

    fn draw_footer_bar(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        layout: &mut FrameLayout,
        area: LogicalRect,
    ) {
        let scale = layout.scale;
        fill_rect(
            pixmap,
            LogicalRect::new(area.x, area.y, area.w, 1.0),
            BORDER_SUBTLE,
            scale,
        );

        let row_y = area.y + 14.0;
        let row_h = 24.0;
        let gain_label = state.i18n.t("footer.gain").to_owned();
        let gain_label_w =
            self.measure_logical(&gain_label, 12.0, FontWeight::Regular, scale) + 6.0;
        self.draw_label(
            pixmap,
            LogicalRect::new(area.x, row_y, gain_label_w, row_h),
            &gain_label,
            12.0,
            FontWeight::Regular,
            TEXT_SECONDARY,
            TextAlign::Left,
            TextOverflow::Clip,
            scale,
        );

        let minus_rect = LogicalRect::new(area.x + gain_label_w + 4.0, row_y, 24.0, 24.0);
        self.draw_step_button(
            pixmap,
            state,
            layout,
            ControlId::GainMinus,
            minus_rect,
            "−",
            format!("{gain_label} -1.5 dB"),
        );

        let gain_db = state.current_instance().map_or(0.0, |i| i.gain_db);
        let gain_val_rect = LogicalRect::new(minus_rect.x + 28.0, row_y, 54.0, row_h);
        self.draw_label(
            pixmap,
            gain_val_rect,
            &format!("{gain_db:+.1} dB"),
            12.0,
            FontWeight::Regular,
            TEXT_PRIMARY,
            TextAlign::Center,
            TextOverflow::Clip,
            scale,
        );

        let plus_rect = LogicalRect::new(gain_val_rect.x + 58.0, row_y, 24.0, 24.0);
        self.draw_step_button(
            pixmap,
            state,
            layout,
            ControlId::GainPlus,
            plus_rect,
            "+",
            format!("{gain_label} +1.5 dB"),
        );

        // Right side: vinput sync toggle switch.
        let sync_label = state.i18n.t("footer.vinput_sync").to_owned();
        let sync_label_w =
            self.measure_logical(&sync_label, 12.0, FontWeight::Regular, scale) + 6.0;
        let total_toggle_w = sync_label_w + 10.0 + 36.0;
        let toggle_rect = LogicalRect::new(
            area.x + area.w - total_toggle_w,
            row_y,
            total_toggle_w,
            row_h,
        );
        self.draw_label(
            pixmap,
            LogicalRect::new(toggle_rect.x, row_y, sync_label_w, row_h),
            &sync_label,
            12.0,
            FontWeight::Regular,
            TEXT_SECONDARY,
            TextAlign::Right,
            TextOverflow::Clip,
            scale,
        );
        draw_toggle_switch(
            pixmap,
            toggle_rect.x + sync_label_w + 10.0,
            row_y + 2.0,
            state.vinput_sync,
            scale,
        );
        layout.controls.push(ControlHit {
            id: ControlId::VinputSyncToggle,
            rect: toggle_rect,
            label: sync_label,
            role: ControlRole::Switch,
            toggled: Some(state.vinput_sync),
            disabled: false,
            value: None,
        });
    }

    fn draw_service_bar(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        layout: &mut FrameLayout,
        area: LogicalRect,
    ) {
        let scale = layout.scale;
        let Some(status) = state.service_status else {
            self.draw_label(
                pixmap,
                area,
                state.i18n.t("service.pending"),
                12.0,
                FontWeight::Regular,
                TEXT_SERVICE,
                TextAlign::Left,
                TextOverflow::EllipsisEnd,
                scale,
            );
            return;
        };

        let status_key = match status {
            ServiceStatus::Ready { failed: true, .. } => "service.failed",
            ServiceStatus::Ready { .. } if state.daemon_online => "service.running",
            ServiceStatus::Ready { .. } => "service.offline",
            ServiceStatus::Missing => "service.missing",
            ServiceStatus::Masked => "service.masked",
            ServiceStatus::Unavailable => "service.unavailable",
        };
        let status_text = state.i18n.t(status_key).to_owned();
        let status_w = self.measure_logical(&status_text, 12.0, FontWeight::Regular, scale) + 6.0;

        if let ServiceStatus::Ready { enabled, .. } = status {
            let auto_label = state.i18n.t("service.autostart").to_owned();
            let auto_w = self.measure_logical(&auto_label, 12.0, FontWeight::Regular, scale) + 6.0;
            let toggle_w = auto_w + 10.0 + 36.0;
            let toggle_rect =
                LogicalRect::new(area.x + area.w - toggle_w, area.y + 4.0, toggle_w, 24.0);

            self.draw_label(
                pixmap,
                LogicalRect::new(
                    area.x,
                    area.y,
                    status_w.min(toggle_rect.x - area.x - 8.0),
                    area.h,
                ),
                &status_text,
                12.0,
                FontWeight::Regular,
                TEXT_SERVICE,
                TextAlign::Left,
                TextOverflow::EllipsisEnd,
                scale,
            );

            if !state.daemon_online {
                let start_label = state.i18n.t("service.start").to_owned();
                let start_w =
                    self.measure_logical(&start_label, 12.0, FontWeight::Regular, scale) + 20.0;
                let start_rect =
                    LogicalRect::new(area.x + status_w + 8.0, area.y + 3.0, start_w, 26.0);
                self.draw_accent_button(
                    pixmap,
                    state,
                    layout,
                    ControlId::ServiceStart,
                    start_rect,
                    &start_label,
                );
            }

            self.draw_label(
                pixmap,
                LogicalRect::new(toggle_rect.x, toggle_rect.y, auto_w, toggle_rect.h),
                &auto_label,
                12.0,
                FontWeight::Regular,
                TEXT_SERVICE,
                TextAlign::Right,
                TextOverflow::Clip,
                scale,
            );
            draw_toggle_switch(
                pixmap,
                toggle_rect.x + auto_w + 10.0,
                toggle_rect.y + 2.0,
                enabled,
                scale,
            );
            layout.controls.push(ControlHit {
                id: ControlId::AutostartToggle,
                rect: toggle_rect,
                label: auto_label,
                role: ControlRole::Switch,
                toggled: Some(enabled),
                disabled: false,
                value: None,
            });
        } else {
            let retry_label = state.i18n.t("service.retry").to_owned();
            let retry_w =
                self.measure_logical(&retry_label, 12.0, FontWeight::Regular, scale) + 20.0;
            let retry_rect =
                LogicalRect::new(area.x + area.w - retry_w, area.y + 3.0, retry_w, 26.0);
            self.draw_label(
                pixmap,
                LogicalRect::new(
                    area.x,
                    area.y,
                    (retry_rect.x - area.x - 10.0).max(40.0),
                    area.h,
                ),
                &status_text,
                12.0,
                FontWeight::Regular,
                TEXT_SERVICE,
                TextAlign::Left,
                TextOverflow::EllipsisEnd,
                scale,
            );
            self.draw_accent_button(
                pixmap,
                state,
                layout,
                ControlId::ServiceRetry,
                retry_rect,
                &retry_label,
            );
        }
    }

    fn draw_library(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        layout: &mut FrameLayout,
        area: LogicalRect,
    ) {
        let scale = layout.scale;
        let pad_x = 28.0;
        let pad_top = 26.0;
        let x = area.x + pad_x;
        let w = (area.w - pad_x * 2.0).max(120.0);
        let mut y = area.y + pad_top;

        // Top row: title + Sync + Back.
        let back_label = state.i18n.t("library.back").to_owned();
        let sync_label = if state.syncing_registry {
            state.i18n.t("library.syncing").to_owned()
        } else {
            state.i18n.t("library.sync").to_owned()
        };
        let back_w = self.measure_logical(&back_label, 12.0, FontWeight::Regular, scale) + 14.0;
        let sync_w = self.measure_logical(&sync_label, 12.0, FontWeight::Regular, scale) + 20.0;
        let back_rect = LogicalRect::new(x + w - back_w, y + 2.0, back_w, 26.0);
        let sync_rect = LogicalRect::new(back_rect.x - 10.0 - sync_w, y + 2.0, sync_w, 26.0);

        self.draw_label(
            pixmap,
            LogicalRect::new(x, y, (sync_rect.x - x - 12.0).max(40.0), 28.0),
            state.i18n.t("library.title"),
            20.0,
            FontWeight::SemiBold,
            TEXT_PRIMARY,
            TextAlign::Left,
            TextOverflow::EllipsisEnd,
            scale,
        );

        let sync_hovered = state.hovered_control == Some(ControlId::LibrarySync);
        fill_round_rect(
            pixmap,
            sync_rect,
            6.0,
            if sync_hovered {
                [0x38, 0xbd, 0xf8, 0x36]
            } else {
                [0x38, 0xbd, 0xf8, 0x24]
            },
            scale,
        );
        self.draw_label(
            pixmap,
            sync_rect,
            &sync_label,
            12.0,
            FontWeight::Regular,
            TEXT_PRIMARY,
            TextAlign::Center,
            TextOverflow::Clip,
            scale,
        );
        layout.controls.push(ControlHit {
            id: ControlId::LibrarySync,
            rect: sync_rect,
            label: sync_label,
            role: ControlRole::Button,
            toggled: None,
            disabled: state.syncing_registry,
            value: None,
        });

        self.draw_ghost_button(
            pixmap,
            state,
            layout,
            ControlId::LibraryBack,
            back_rect,
            &back_label,
        );

        y += 42.0;

        // Search input box.
        let search_rect = LogicalRect::new(x, y, w, 34.0);
        fill_round_rect(pixmap, search_rect, 8.0, BG_CARD, scale);
        stroke_round_rect(pixmap, search_rect, 8.0, 1.0, BORDER_MEDIUM, scale);
        let (search_display, is_placeholder) = compose_input_display(
            &state.library_query,
            state.ime_preedit.as_deref(),
            state.i18n.t("library.search_hint"),
        );
        self.draw_label(
            pixmap,
            LogicalRect::new(
                search_rect.x + 12.0,
                search_rect.y,
                search_rect.w - 24.0,
                search_rect.h,
            ),
            &search_display,
            12.0,
            FontWeight::Regular,
            if is_placeholder {
                TEXT_MUTED
            } else {
                TEXT_PRIMARY
            },
            TextAlign::Left,
            TextOverflow::Tail,
            scale,
        );
        layout.ime_rect = Some(search_rect);
        layout.controls.push(ControlHit {
            id: ControlId::LibrarySearch,
            rect: search_rect,
            label: state.i18n.t("library.search_hint").to_owned(),
            role: ControlRole::TextInput,
            toggled: None,
            disabled: false,
            value: Some(state.library_query.clone()),
        });
        y += 48.0;
        y = self.draw_library_versions(pixmap, state, x, y, w, scale);
        y += 10.0;
        let max_list_h = (area.y + area.h - 22.0 - y).max(56.0);
        self.draw_library_list(pixmap, state, layout, LogicalRect::new(x, y, w, max_list_h));
    }

    fn draw_library_versions(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        x: f32,
        mut y: f32,
        w: f32,
        scale: f32,
    ) -> f32 {
        let ver_line = format!(
            "vremote {} · {} {CONFIG_SCHEMA_VERSION}",
            env!("CARGO_PKG_VERSION"),
            state.i18n.t("library.schema")
        );
        self.draw_label(
            pixmap,
            LogicalRect::new(x, y, w, 16.0),
            &ver_line,
            12.0,
            FontWeight::Regular,
            TEXT_VERSION,
            TextAlign::Left,
            TextOverflow::EllipsisEnd,
            scale,
        );
        y += 20.0;

        if let Some(inst) = state
            .current_instance()
            .filter(|i| i.connected && !i.protocol_version.is_empty())
        {
            let model = match inst.interaction_model.as_str() {
                "hold_to_talk" => state.i18n.t("action.mic.hold_to_talk"),
                "press_to_talk" => state.i18n.t("library.press_to_talk"),
                "on_request" => state.i18n.t("library.on_request"),
                other => other,
            };
            let proto_line = format!(
                "{} {} · {model}",
                state.i18n.t("library.protocol"),
                inst.protocol_version
            );
            self.draw_label(
                pixmap,
                LogicalRect::new(x, y, w, 16.0),
                &proto_line,
                12.0,
                FontWeight::Regular,
                TEXT_VERSION,
                TextAlign::Left,
                TextOverflow::EllipsisEnd,
                scale,
            );
            y += 20.0;
        }

        if let Some(error) = &state.library_error {
            let err_line = format!("{} {error}", state.i18n.t("library.error"));
            self.draw_label(
                pixmap,
                LogicalRect::new(x, y, w, 16.0),
                &err_line,
                12.0,
                FontWeight::Regular,
                ACCENT_ORANGE,
                TextAlign::Left,
                TextOverflow::EllipsisEnd,
                scale,
            );
            y += 20.0;
        }
        y
    }

    fn draw_library_list(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        layout: &mut FrameLayout,
        area: LogicalRect,
    ) {
        let scale = layout.scale;
        let active_id = state.active_profile_id();
        let query = state.library_query.to_ascii_lowercase();

        let filtered: Vec<(&String, &Profile, String)> = state
            .library
            .profiles
            .iter()
            .filter_map(|(id, profile)| {
                let title = state.i18n.remote_title(id).to_owned();
                if !query.is_empty()
                    && !title.to_ascii_lowercase().contains(&query)
                    && !profile.meta.vendor.to_ascii_lowercase().contains(&query)
                    && !id.to_ascii_lowercase().contains(&query)
                {
                    return None;
                }
                Some((id, profile, title))
            })
            .collect();

        if filtered.is_empty() {
            return;
        }

        let row_h = 56.0;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let max_rows = ((area.h / row_h).floor() as usize).max(1);
        let visible_count = filtered.len().min(max_rows);
        #[allow(clippy::cast_precision_loss)]
        let card_rect = LogicalRect::new(area.x, area.y, area.w, (visible_count as f32) * row_h);
        fill_round_rect(pixmap, card_rect, 12.0, BG_CARD, scale);

        for (idx, (id, profile, title)) in filtered.into_iter().take(visible_count).enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let ry = area.y + (idx as f32) * row_h;
            if idx > 0 {
                fill_rect(
                    pixmap,
                    LogicalRect::new(area.x + 1.0, ry, area.w - 2.0, 1.0),
                    BORDER_SUBTLE,
                    scale,
                );
            }
            let row_rect = LogicalRect::new(area.x, ry, area.w, row_h);
            let ctrl_id = ControlId::LibraryProfile(id.clone());
            if state.hovered_control.as_ref() == Some(&ctrl_id) {
                fill_rect(
                    pixmap,
                    LogicalRect::new(area.x + 1.0, ry + 1.0, area.w - 2.0, row_h - 1.0),
                    [0xff, 0xff, 0xff, 0x08],
                    scale,
                );
            }

            let is_active = id == active_id;
            let status_text = if is_active {
                state.i18n.t("library.in_use").to_owned()
            } else {
                state.i18n.t("library.apply").to_owned()
            };
            let subtitle = format!(
                "{} · {} · {} {}",
                profile.meta.vendor,
                profile.meta.model,
                state.i18n.t("library.resource"),
                state.library.versions.get(id).map_or("", String::as_str)
            );

            self.draw_label(
                pixmap,
                LogicalRect::new(area.x + 16.0, ry + 10.0, area.w - 104.0, 18.0),
                &title,
                14.0,
                FontWeight::Regular,
                TEXT_PRIMARY,
                TextAlign::Left,
                TextOverflow::EllipsisEnd,
                scale,
            );
            self.draw_label(
                pixmap,
                LogicalRect::new(area.x + 16.0, ry + 30.0, area.w - 104.0, 16.0),
                &subtitle,
                12.0,
                FontWeight::Regular,
                TEXT_SECONDARY,
                TextAlign::Left,
                TextOverflow::EllipsisEnd,
                scale,
            );
            self.draw_label(
                pixmap,
                LogicalRect::new(area.x + area.w - 84.0, ry, 68.0, row_h),
                &status_text,
                12.0,
                FontWeight::Regular,
                if is_active { ACCENT_GREEN } else { ACCENT_BLUE },
                TextAlign::Right,
                TextOverflow::Clip,
                scale,
            );

            layout.controls.push(ControlHit {
                id: ctrl_id,
                rect: row_rect,
                label: format!("{title} ({status_text})"),
                role: ControlRole::ListItem,
                toggled: Some(is_active),
                disabled: false,
                value: None,
            });
        }

        stroke_round_rect(pixmap, card_rect, 12.0, 1.0, BORDER_SUBTLE, scale);
    }

    fn draw_capture_modal(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        editor: &BindingEditorState,
        layout: &mut FrameLayout,
    ) {
        let scale = layout.scale;
        let full = LogicalRect::new(0.0, 0.0, layout.width, layout.height);
        fill_rect(pixmap, full, BG_MODAL_BACKDROP, scale);
        layout.controls.push(ControlHit {
            id: ControlId::CaptureBackdrop,
            rect: full,
            label: state.i18n.t("editor.cancel").to_owned(),
            role: ControlRole::Button,
            toggled: None,
            disabled: false,
            value: None,
        });

        let card_w = 340.0_f32.min(layout.width - 32.0);
        let card_h = 152.0;
        let card_rect = LogicalRect::new(
            (layout.width - card_w) * 0.5,
            (layout.height - card_h) * 0.5,
            card_w,
            card_h,
        );
        fill_round_rect(pixmap, card_rect, 14.0, BG_MODAL_CARD, scale);
        stroke_round_rect(
            pixmap,
            card_rect,
            14.0,
            1.0,
            [0x38, 0xbd, 0xf8, 0x73],
            scale,
        );

        let caption = if editor.pending_mods.is_empty() {
            state.i18n.t("editor.capture_badge").to_owned()
        } else {
            editor.pending_mods.join(" + ")
        };
        self.draw_label(
            pixmap,
            LogicalRect::new(
                card_rect.x + 16.0,
                card_rect.y + 20.0,
                card_rect.w - 32.0,
                18.0,
            ),
            &caption,
            12.0,
            FontWeight::Regular,
            ACCENT_BLUE,
            TextAlign::Center,
            TextOverflow::EllipsisEnd,
            scale,
        );

        let keys_rect = LogicalRect::new(
            card_rect.x + 16.0,
            card_rect.y + 50.0,
            card_rect.w - 32.0,
            36.0,
        );
        if editor.pending_mods.is_empty() {
            self.draw_label(
                pixmap,
                keys_rect,
                state.i18n.t("editor.recording_key"),
                15.0,
                FontWeight::SemiBold,
                TEXT_PRIMARY,
                TextAlign::Center,
                TextOverflow::EllipsisEnd,
                scale,
            );
        } else {
            let pretty: Vec<String> = editor
                .pending_mods
                .iter()
                .map(|c| pretty_key_name(c))
                .collect();
            let text = format!("{} + …", pretty.join(" + "));
            self.draw_label(
                pixmap,
                keys_rect,
                &text,
                15.0,
                FontWeight::SemiBold,
                ACCENT_BLUE_LIGHT,
                TextAlign::Center,
                TextOverflow::EllipsisEnd,
                scale,
            );
        }

        let cancel_label = state.i18n.t("editor.cancel").to_owned();
        let cancel_w = (self.measure_logical(&cancel_label, 14.0, FontWeight::Regular, scale)
            + 36.0)
            .max(96.0);
        let cancel_rect = LogicalRect::new(
            card_rect.x + (card_rect.w - cancel_w) * 0.5,
            card_rect.y + 100.0,
            cancel_w,
            32.0,
        );
        let cancel_hovered = state.hovered_control == Some(ControlId::CaptureCancel);
        fill_round_rect(
            pixmap,
            cancel_rect,
            8.0,
            if cancel_hovered {
                [0xff, 0xff, 0xff, 0x20]
            } else {
                [0xff, 0xff, 0xff, 0x12]
            },
            scale,
        );
        self.draw_label(
            pixmap,
            cancel_rect,
            &cancel_label,
            13.0,
            FontWeight::Regular,
            TEXT_PRIMARY,
            TextAlign::Center,
            TextOverflow::Clip,
            scale,
        );
        layout.controls.push(ControlHit {
            id: ControlId::CaptureCancel,
            rect: cancel_rect,
            label: cancel_label,
            role: ControlRole::Button,
            toggled: None,
            disabled: false,
            value: None,
        });
    }

    fn draw_ghost_button(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        layout: &mut FrameLayout,
        id: ControlId,
        rect: LogicalRect,
        label: &str,
    ) {
        let scale = layout.scale;
        if state.hovered_control.as_ref() == Some(&id) {
            fill_round_rect(pixmap, rect, 6.0, [0xff, 0xff, 0xff, 0x0e], scale);
        }
        self.draw_label(
            pixmap,
            rect,
            label,
            12.0,
            FontWeight::Regular,
            TEXT_SECONDARY,
            TextAlign::Center,
            TextOverflow::Clip,
            scale,
        );
        layout.controls.push(ControlHit {
            id,
            rect,
            label: label.to_owned(),
            role: ControlRole::Button,
            toggled: None,
            disabled: false,
            value: None,
        });
    }

    fn draw_accent_button(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        layout: &mut FrameLayout,
        id: ControlId,
        rect: LogicalRect,
        label: &str,
    ) {
        let scale = layout.scale;
        let hovered = state.hovered_control.as_ref() == Some(&id);
        fill_round_rect(
            pixmap,
            rect,
            6.0,
            if hovered {
                [0x38, 0xbd, 0xf8, 0x30]
            } else {
                [0x38, 0xbd, 0xf8, 0x1a]
            },
            scale,
        );
        self.draw_label(
            pixmap,
            rect,
            label,
            12.0,
            FontWeight::Regular,
            ACCENT_BLUE_LIGHT,
            TextAlign::Center,
            TextOverflow::Clip,
            scale,
        );
        layout.controls.push(ControlHit {
            id,
            rect,
            label: label.to_owned(),
            role: ControlRole::Button,
            toggled: None,
            disabled: false,
            value: None,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_step_button(
        &mut self,
        pixmap: &mut Pixmap,
        state: &GuiState,
        layout: &mut FrameLayout,
        id: ControlId,
        rect: LogicalRect,
        glyph: &str,
        accessible_label: String,
    ) {
        let scale = layout.scale;
        let hovered = state.hovered_control.as_ref() == Some(&id);
        fill_round_rect(
            pixmap,
            rect,
            6.0,
            if hovered { BG_TAB_ACTIVE } else { BG_CARD },
            scale,
        );
        stroke_round_rect(pixmap, rect, 6.0, 1.0, BORDER_SUBTLE, scale);
        self.draw_label(
            pixmap,
            rect,
            glyph,
            13.0,
            FontWeight::Medium,
            TEXT_PRIMARY,
            TextAlign::Center,
            TextOverflow::Clip,
            scale,
        );
        layout.controls.push(ControlHit {
            id,
            rect,
            label: accessible_label,
            role: ControlRole::Button,
            toggled: None,
            disabled: false,
            value: None,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_label(
        &mut self,
        pixmap: &mut Pixmap,
        rect: LogicalRect,
        text: &str,
        size_logical: f32,
        weight: FontWeight,
        color: [u8; 4],
        align: TextAlign,
        overflow: TextOverflow,
        scale: f32,
    ) {
        self.text.draw_text(
            pixmap,
            rect.to_px(scale),
            text,
            TextStyle {
                size_px: size_logical * scale,
                weight,
                color,
                align,
                overflow,
            },
        );
    }

    fn measure_logical(
        &mut self,
        text: &str,
        size_logical: f32,
        weight: FontWeight,
        scale: f32,
    ) -> f32 {
        self.text.measure_width(text, size_logical * scale, weight) / scale
    }
}

const fn inline_editor_height(editor: &BindingEditorState) -> f32 {
    match editor.mode {
        EditorMode::None => 56.0,
        EditorMode::Key => 102.0,
        EditorMode::Mic | EditorMode::Shell => 100.0,
    }
}

fn compose_input_display(value: &str, preedit: Option<&str>, placeholder: &str) -> (String, bool) {
    let pre = preedit.unwrap_or("");
    if value.is_empty() && pre.is_empty() {
        (placeholder.to_owned(), true)
    } else if pre.is_empty() {
        (format!("{value}_"), false)
    } else {
        (format!("{value}[{pre}]_"), false)
    }
}

fn rgba(c: [u8; 4]) -> Color {
    Color::from_rgba8(c[0], c[1], c[2], c[3])
}

fn fill_rect(pixmap: &mut Pixmap, rect: LogicalRect, color: [u8; 4], scale: f32) {
    let Some(r) = Rect::from_xywh(
        rect.x * scale,
        rect.y * scale,
        rect.w * scale,
        rect.h * scale,
    ) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(rgba(color));
    pixmap.fill_rect(r, &paint, Transform::identity(), None);
}

fn fill_round_rect(
    pixmap: &mut Pixmap,
    rect: LogicalRect,
    radius: f32,
    color: [u8; 4],
    scale: f32,
) {
    let Some(path) = rounded_rect_path(rect, radius, scale) else {
        return;
    };
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(rgba(color));
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

fn stroke_round_rect(
    pixmap: &mut Pixmap,
    rect: LogicalRect,
    radius: f32,
    width: f32,
    color: [u8; 4],
    scale: f32,
) {
    let inset = width * 0.5;
    let r = LogicalRect::new(
        rect.x + inset,
        rect.y + inset,
        (rect.w - width).max(0.0),
        (rect.h - width).max(0.0),
    );
    let Some(path) = rounded_rect_path(r, (radius - inset).max(0.0), scale) else {
        return;
    };
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(rgba(color));
    let stroke = Stroke {
        width: width * scale,
        ..Stroke::default()
    };
    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
}

fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, radius: f32, color: [u8; 4], scale: f32) {
    let Some(path) = PathBuilder::from_circle(cx * scale, cy * scale, radius * scale) else {
        return;
    };
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(rgba(color));
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

fn draw_toggle_switch(pixmap: &mut Pixmap, x: f32, y: f32, enabled: bool, scale: f32) {
    let track = LogicalRect::new(x, y, 36.0, 20.0);
    fill_round_rect(
        pixmap,
        track,
        10.0,
        if enabled {
            ACCENT_BLUE
        } else {
            [0xff, 0xff, 0xff, 0x24]
        },
        scale,
    );
    let knob_cx = if enabled { x + 26.0 } else { x + 10.0 };
    fill_circle(
        pixmap,
        knob_cx,
        y + 10.0,
        8.0,
        [0xff, 0xff, 0xff, 0xff],
        scale,
    );
}

#[allow(clippy::cast_precision_loss)]
fn draw_pixmap_scaled(dst: &mut Pixmap, src: &Pixmap, target: LogicalRect, scale: f32) {
    let sx = (target.w * scale) / (src.width() as f32);
    let sy = (target.h * scale) / (src.height() as f32);
    if sx <= 0.0 || sy <= 0.0 {
        return;
    }
    let paint = PixmapPaint {
        quality: FilterQuality::Bilinear,
        ..PixmapPaint::default()
    };
    let ts = Transform::from_scale(sx, sy).post_translate(target.x * scale, target.y * scale);
    dst.draw_pixmap(0, 0, src.as_ref(), &paint, ts, None);
}

fn rounded_rect_path(rect: LogicalRect, radius: f32, scale: f32) -> Option<Path> {
    let left = rect.x * scale;
    let top = rect.y * scale;
    let width = rect.w * scale;
    let height = rect.h * scale;
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let rad = (radius * scale).min(width * 0.5).min(height * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(left + rad, top);
    pb.line_to(left + width - rad, top);
    pb.quad_to(left + width, top, left + width, top + rad);
    pb.line_to(left + width, top + height - rad);
    pb.quad_to(left + width, top + height, left + width - rad, top + height);
    pb.line_to(left + rad, top + height);
    pb.quad_to(left, top + height, left, top + height - rad);
    pb.line_to(left, top + rad);
    pb.quad_to(left, top, left + rad, top);
    pb.close();
    pb.finish()
}

/// Convert a premultiplied RGBA8888 `Pixmap` into `softbuffer`'s `0x00RR_GGBB` pixel buffer.
pub fn present_pixmap_to_xrgb(pixmap: &Pixmap, dst: &mut [u32]) {
    for (out, px) in dst.iter_mut().zip(pixmap.data().as_chunks::<4>().0) {
        *out = (u32::from(px[0]) << 16) | (u32::from(px[1]) << 8) | u32::from(px[2]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_default_frame_and_populates_interactive_controls() {
        let mut renderer = CpuRenderer::new();
        let state = GuiState::new(Some(ServiceStatus::Unavailable));
        let Some(mut pixmap) = Pixmap::new(840, 580) else {
            return;
        };
        let frame = renderer.render(&mut pixmap, &state, 1.0);
        assert!(!frame.controls.is_empty());
        assert!(
            frame
                .controls
                .iter()
                .any(|c| c.id == ControlId::DeviceLibraryToggle)
        );
        assert!(frame.controls.iter().any(|c| c.id == ControlId::LangToggle));
    }
}
