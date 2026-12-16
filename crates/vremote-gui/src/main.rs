//! Native GPU configurator (GPUI + `usvg`/`resvg`) for `vremote`.

mod app_i18n;
mod dbus_bridge;
mod svg_remote;

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    App, AppContext, Bounds, Context, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Window, WindowBounds, WindowOptions, div,
    img, px, rgb, rgba, size,
};
use vremote_core::profile::{Action, GestureKind, MicActionOp, Profile};
use vremote_dbus::RemoteInstanceInfo;

use crate::app_i18n::{AppLocale, GuiI18n, registry_cache_dir};
use crate::dbus_bridge::{DbusBridge, GuiBackendEvent, GuiCommand};
use crate::svg_remote::{RenderedRemoteLayout, load_remote_layout};

const STAGE_SVG_HEIGHT: f32 = 430.0;

#[allow(clippy::struct_excessive_bools)]
struct VremoteAppView {
    i18n: GuiI18n,
    bridge: DbusBridge,
    daemon_online: bool,
    daemon_status: String,
    vinput_sync: bool,
    learning: bool,
    instances: Vec<RemoteInstanceInfo>,
    selected_instance_idx: usize,
    selected_button: String,
    pressed_buttons: HashSet<String>,
    audio_active: bool,
    audio_rms_db: f64,
    profiles: BTreeMap<String, Profile>,
    layouts: BTreeMap<String, RenderedRemoteLayout>,
}

impl VremoteAppView {
    fn new(cx: &mut Context<Self>) -> Self {
        let locale = AppLocale::detect();
        let i18n = GuiI18n::load(locale);
        let bridge = DbusBridge::spawn();
        let (profiles, layouts) = load_cached_profiles_and_layouts();

        // Poll D-Bus backend channel at ~60 Hz so button/audio updates animate smoothly.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let updated = this.update(cx, |view, cx| {
                    if view.drain_backend_events() {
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
            i18n,
            bridge,
            daemon_online: false,
            daemon_status: "disconnected".into(),
            vinput_sync: false,
            learning: false,
            instances: Vec::new(),
            selected_instance_idx: 0,
            selected_button: "voice".into(),
            pressed_buttons: HashSet::new(),
            audio_active: false,
            audio_rms_db: -96.0,
            profiles,
            layouts,
        }
    }

    fn drain_backend_events(&mut self) -> bool {
        let mut changed = false;
        while let Ok(evt) = self.bridge.events_rx.try_recv() {
            changed = true;
            self.apply_backend_event(evt);
        }
        changed
    }

    fn apply_backend_event(&mut self, evt: GuiBackendEvent) {
        match evt {
            GuiBackendEvent::Snapshot { status, instances } => {
                self.daemon_online = true;
                self.daemon_status = status.status;
                self.vinput_sync = status.vinput_sync;
                self.learning = !status.learn_instance.is_empty();
                self.instances = instances;
                if self.selected_instance_idx >= self.instances.len() {
                    self.selected_instance_idx = 0;
                }
            }
            GuiBackendEvent::Disconnected => {
                self.daemon_online = false;
                self.daemon_status = "disconnected".into();
                self.audio_active = false;
                self.audio_rms_db = -96.0;
            }
            GuiBackendEvent::StatusChanged(status) => {
                self.daemon_status = status;
                self.learning = self.daemon_status == "learning";
            }
            GuiBackendEvent::InstanceChanged(info) => {
                if let Some(slot) = self
                    .instances
                    .iter_mut()
                    .find(|i| i.instance_id == info.instance_id)
                {
                    *slot = info;
                } else {
                    self.instances.push(info);
                }
            }
            GuiBackendEvent::ButtonEvent(evt) => {
                let target_id = if evt.button_id.is_empty() {
                    evt.raw_code
                } else {
                    evt.button_id
                };
                match evt.phase.as_str() {
                    "down" => {
                        self.pressed_buttons.insert(target_id.clone());
                        if !target_id.is_empty() {
                            self.selected_button = target_id;
                        }
                    }
                    "up" => {
                        self.pressed_buttons.remove(&target_id);
                    }
                    _ => {}
                }
            }
            GuiBackendEvent::AudioLevel { active, rms_db } => {
                self.audio_active = active;
                self.audio_rms_db = rms_db;
            }
        }
    }

    fn current_instance(&self) -> Option<&RemoteInstanceInfo> {
        self.instances.get(self.selected_instance_idx)
    }

    fn active_profile_id(&self) -> &str {
        self.current_instance().map_or_else(
            || {
                if self.profiles.contains_key("remote.xiaomi.rc001_ms") {
                    "remote.xiaomi.rc001_ms"
                } else {
                    self.profiles
                        .keys()
                        .next()
                        .map_or("remote.xiaomi.rc001_ms", String::as_str)
                }
            },
            |i| i.profile_id.as_str(),
        )
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let profile_id = self.active_profile_id();
        let device_title: SharedString = if let Some(inst) = self.current_instance() {
            self.i18n.remote_title(&inst.profile_id).to_owned().into()
        } else if self.profiles.contains_key(profile_id) {
            self.i18n.remote_title(profile_id).to_owned().into()
        } else {
            self.i18n.t("header.no_device").to_owned().into()
        };

        let (status_color, status_key) = if !self.daemon_online {
            (0x00ef_4444, "status.disconnected")
        } else if self.learning {
            (0x00f5_9e0b, "status.learning")
        } else if self.audio_active {
            (0x0038_bdf8, "status.capturing")
        } else {
            (0x0034_d399, "status.connected")
        };

        let battery_text: SharedString = self
            .current_instance()
            .filter(|i| i.battery >= 0)
            .map_or_else(|| "--".into(), |i| format!("{}%", i.battery).into());

        div()
            .h(px(56.0))
            .w_full()
            .px(px(20.0))
            .bg(rgb(0x001b_1e26))
            .border_b_1()
            .border_color(rgb(0x0028_2d38))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_base()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0x00f3_f5f8))
                            .child(self.i18n.t("app.title").to_owned()),
                    )
                    .child(
                        div()
                            .px(px(10.0))
                            .py(px(3.0))
                            .rounded(px(12.0))
                            .bg(rgb(0x0022_2733))
                            .border_1()
                            .border_color(rgb(0x0031_3848))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .w(px(7.0))
                                    .h(px(7.0))
                                    .rounded_full()
                                    .bg(rgb(status_color)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x00d8_dee9))
                                    .child(self.i18n.t(status_key).to_owned()),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .px(px(12.0))
                            .py(px(5.0))
                            .rounded(px(8.0))
                            .bg(rgb(0x0023_2732))
                            .border_1()
                            .border_color(rgb(0x0034_3a49))
                            .text_xs()
                            .text_color(rgb(0x00e6_eaf0))
                            .child(device_title),
                    )
                    .child(
                        div()
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(8.0))
                            .bg(rgb(0x0023_2732))
                            .border_1()
                            .border_color(rgb(0x0031_3745))
                            .text_xs()
                            .text_color(rgb(0x009a_a4b5))
                            .child(battery_text),
                    )
                    .child(
                        div()
                            .id("lang-toggle")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(8.0))
                            .bg(rgb(0x0023_2732))
                            .border_1()
                            .border_color(rgb(0x0034_3a49))
                            .text_xs()
                            .text_color(rgb(0x00dc_e2ec))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let next = this.i18n.locale().toggled();
                                this.i18n = GuiI18n::load(next);
                                cx.notify();
                            }))
                            .child(self.i18n.t("header.lang_toggle").to_owned()),
                    ),
            )
    }

    fn render_stage(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let profile_id = self.active_profile_id();
        let layout = self.layouts.get(profile_id);
        let level_ratio = ((self.audio_rms_db + 60.0) / 60.0).clamp(0.0, 1.0);
        #[allow(clippy::cast_possible_truncation)]
        let meter_width = (264.0 * level_ratio) as f32;

        let grab_label = if self.current_instance().is_some_and(|i| i.evdev_grabbed) {
            self.i18n.t("stage.exclusive_grab")
        } else {
            self.i18n.t("stage.not_grabbed")
        };

        div()
            .w(px(350.0))
            .h_full()
            .bg(rgb(0x0014_171e))
            .border_r_1()
            .border_color(rgb(0x0026_2b36))
            .flex()
            .flex_col()
            .items_center()
            .justify_between()
            .py(px(20.0))
            .child(self.render_remote_canvas(layout, cx))
            .child(
                div()
                    .w(px(300.0))
                    .p(px(14.0))
                    .rounded(px(10.0))
                    .bg(rgb(0x001b_1f28))
                    .border_1()
                    .border_color(rgb(0x002c_3342))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div().text_xs().text_color(rgb(0x00e5_eaf2)).child(format!(
                                    "{} · vremote",
                                    self.i18n.t("stage.virtual_mic")
                                )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x0038_bdf8))
                                    .child(format!("{:.1} dB", self.audio_rms_db)),
                            ),
                    )
                    .child(
                        div()
                            .w(px(264.0))
                            .h(px(7.0))
                            .rounded(px(4.0))
                            .bg(rgb(0x0026_2c38))
                            .child(
                                div()
                                    .w(px(meter_width))
                                    .h(px(7.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x0038_bdf8)),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x0088_92a4))
                            .child(grab_label.to_owned()),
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
                .text_color(rgb(0x0088_92a4))
                .child("Run `vremote profile sync` to load SVG layout")
                .into_any_element();
        };

        let canvas_h = STAGE_SVG_HEIGHT;
        let canvas_w = canvas_h * layout.aspect_ratio;

        let mut container = div()
            .relative()
            .w(px(canvas_w))
            .h(px(canvas_h))
            .child(img(layout.image.clone()).w(px(canvas_w)).h(px(canvas_h)));

        // Live soundwave ripple centered on `mic-hole` when capturing audio
        if self.audio_active
            && let Some((mx, my)) = layout.mic_hole
        {
            let mic_x = mx * canvas_w;
            let mic_y = my * canvas_h;
            container = container.child(
                div()
                    .absolute()
                    .left(px(mic_x - 16.0))
                    .top(px(mic_y - 16.0))
                    .w(px(32.0))
                    .h(px(32.0))
                    .rounded_full()
                    .border_2()
                    .border_color(rgba(0x38bd_f899)),
            );
        }

        // Interactive GPUI hitboxes aligned with every `btn-*` bounding box from `usvg`
        for (btn_id, rect) in &layout.buttons {
            let is_selected = self.selected_button == *btn_id;
            let is_pressed = self.pressed_buttons.contains(btn_id);
            let btn_id_owned = btn_id.clone();

            let mut hitbox = div()
                .id(SharedString::from(format!("svg-btn-{btn_id}")))
                .absolute()
                .left(px(rect.x * canvas_w))
                .top(px(rect.y * canvas_h))
                .w(px(rect.w * canvas_w))
                .h(px(rect.h * canvas_h))
                .rounded_full()
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected_button.clone_from(&btn_id_owned);
                    cx.notify();
                }));

            if is_pressed {
                hitbox = hitbox
                    .bg(rgba(0x34d3_9955))
                    .border_2()
                    .border_color(rgb(0x0034_d399));
            } else if is_selected {
                hitbox = hitbox
                    .bg(rgba(0x38bd_f833))
                    .border_2()
                    .border_color(rgb(0x0038_bdf8));
            }

            container = container.child(hitbox);
        }

        container.into_any_element()
    }

    fn render_inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let profile_id = self.active_profile_id();
        let profile = self.profiles.get(profile_id);
        let btn_title = self.i18n.button_label(profile_id, &self.selected_button);
        let evdev_name = profile
            .and_then(|p| {
                p.input
                    .buttons
                    .iter()
                    .find(|b| b.id == self.selected_button)
                    .map(|b| b.evdev.as_str())
            })
            .unwrap_or("—");

        let learn_label = if self.learning {
            self.i18n.t("inspector.learn_active")
        } else {
            self.i18n.t("inspector.learn_mode")
        };

        div()
            .flex_1()
            .h_full()
            .p(px(24.0))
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
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .text_xl()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(0x00f3_f5f8))
                                            .child(btn_title.to_owned()),
                                    )
                                    .child(
                                        div()
                                            .px(px(8.0))
                                            .py(px(2.0))
                                            .rounded(px(6.0))
                                            .bg(rgb(0x0022_2a38))
                                            .text_xs()
                                            .text_color(rgb(0x007d_d3fc))
                                            .child(self.selected_button.clone()),
                                    ),
                            )
                            .child(div().text_xs().text_color(rgb(0x0088_92a4)).child(format!(
                                "evdev: {evdev_name}  ·  {}",
                                self.i18n.t("stage.click_hint")
                            ))),
                    )
                    .child(
                        div()
                            .id("learn-mode-btn")
                            .px(px(14.0))
                            .py(px(7.0))
                            .rounded(px(8.0))
                            .bg(if self.learning {
                                rgb(0x003b_2a14)
                            } else {
                                rgb(0x0022_2836)
                            })
                            .border_1()
                            .border_color(if self.learning {
                                rgb(0x00f5_9e0b)
                            } else {
                                rgb(0x003b_82f6)
                            })
                            .text_xs()
                            .text_color(rgb(0x00e5_eaf2))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let next = !this.learning;
                                this.learning = next;
                                let id = this
                                    .current_instance()
                                    .map(|i| i.instance_id.clone())
                                    .unwrap_or_default();
                                this.bridge.send(GuiCommand::LearnMode {
                                    instance_id: id,
                                    enabled: next,
                                });
                                cx.notify();
                            }))
                            .child(learn_label.to_owned()),
                    ),
            )
            .child(self.render_gestures_card(profile))
            .child(self.render_mic_card(cx))
    }

    fn render_gestures_card(&self, profile: Option<&Profile>) -> impl IntoElement {
        let mut card = div()
            .p(px(14.0))
            .rounded(px(10.0))
            .bg(rgb(0x001b_1f28))
            .border_1()
            .border_color(rgb(0x002b_3140))
            .flex()
            .flex_col()
            .gap(px(10.0));

        for (kind, key) in [
            (GestureKind::Hold, "gesture.hold"),
            (GestureKind::DoubleTap, "gesture.double_tap"),
            (GestureKind::Tap, "gesture.tap"),
        ] {
            let action_text = profile
                .and_then(|p| {
                    p.input
                        .bindings
                        .iter()
                        .find(|b| b.on == self.selected_button && b.gesture == kind)
                })
                .map_or_else(
                    || self.i18n.t("action.unbound").to_owned(),
                    |b| self.format_action(&b.action),
                );

            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .py(px(4.0))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(0x00e5_eaf2))
                            .child(self.i18n.t(key).to_owned()),
                    )
                    .child(
                        div()
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .bg(rgb(0x0022_2734))
                            .text_xs()
                            .text_color(rgb(0x007d_d3fc))
                            .child(action_text),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(0x009a_a4b5))
                    .child(self.i18n.t("inspector.section.gestures").to_owned()),
            )
            .child(card)
    }

    fn render_mic_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let gain_db = self.current_instance().map_or(0.0, |i| i.gain_db);
        let vinput_label = if self.vinput_sync {
            self.i18n.t("mic.vinput_sync.on")
        } else {
            self.i18n.t("mic.vinput_sync.off")
        };

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(0x009a_a4b5))
                    .child(self.i18n.t("inspector.section.mic").to_owned()),
            )
            .child(
                div()
                    .p(px(14.0))
                    .rounded(px(10.0))
                    .bg(rgb(0x001b_1f28))
                    .border_1()
                    .border_color(rgb(0x002b_3140))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(0x00e5_eaf2))
                                    .child(self.i18n.t("mic.gain").to_owned()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(self.gain_step_button("gain-minus", "−", -1.5, cx))
                                    .child(
                                        div()
                                            .w(px(64.0))
                                            .text_center()
                                            .text_xs()
                                            .text_color(rgb(0x007d_d3fc))
                                            .child(format!("{gain_db:+.1} dB")),
                                    )
                                    .child(self.gain_step_button("gain-plus", "+", 1.5, cx)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(0x00e5_eaf2))
                                    .child(self.i18n.t("mic.vinput_sync").to_owned()),
                            )
                            .child(
                                div()
                                    .id("vinput-sync-toggle")
                                    .px(px(12.0))
                                    .py(px(5.0))
                                    .rounded(px(8.0))
                                    .bg(if self.vinput_sync {
                                        rgb(0x001d_3557)
                                    } else {
                                        rgb(0x0022_2734)
                                    })
                                    .border_1()
                                    .border_color(if self.vinput_sync {
                                        rgb(0x0038_bdf8)
                                    } else {
                                        rgb(0x0034_3a49)
                                    })
                                    .text_xs()
                                    .text_color(rgb(0x00e5_eaf2))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let next = !this.vinput_sync;
                                        this.vinput_sync = next;
                                        this.bridge.send(GuiCommand::VinputSync(next));
                                        cx.notify();
                                    }))
                                    .child(vinput_label.to_owned()),
                            ),
                    ),
            )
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
            .w(px(28.0))
            .h(px(26.0))
            .rounded(px(6.0))
            .bg(rgb(0x0025_2b38))
            .border_1()
            .border_color(rgb(0x0036_3e50))
            .flex()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(rgb(0x00e5_eaf2))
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
                MicActionOp::PushToTalk => self.i18n.t("action.mic.push_to_talk").to_owned(),
                MicActionOp::ToggleCapture => self.i18n.t("action.mic.toggle_capture").to_owned(),
                MicActionOp::ToggleMute => self.i18n.t("action.mic.toggle_mute").to_owned(),
            },
            Action::Key { keys } => format!("{}: {}", self.i18n.t("action.key"), keys.join(" + ")),
            Action::Shell { command } => {
                format!("{}: {}", self.i18n.t("action.shell"), command.join(" "))
            }
            Action::None => self.i18n.t("action.unbound").to_owned(),
        }
    }
}

impl Render for VremoteAppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(rgb(0x0013_161c))
            .text_color(rgb(0x00e5_eaf2))
            .flex()
            .flex_col()
            .child(self.render_header(cx))
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .child(self.render_stage(cx))
                    .child(self.render_inspector(cx)),
            )
    }
}

fn load_cached_profiles_and_layouts() -> (
    BTreeMap<String, Profile>,
    BTreeMap<String, RenderedRemoteLayout>,
) {
    let mut profiles = BTreeMap::new();
    let mut layouts = BTreeMap::new();

    let remotes_root = registry_cache_dir().join("resources/remotes");
    let Ok(vendors) = std::fs::read_dir(&remotes_root) else {
        return (profiles, layouts);
    };

    for vendor in vendors.flatten() {
        let Ok(models) = std::fs::read_dir(vendor.path()) else {
            continue;
        };
        for model in models.flatten() {
            let dir: PathBuf = model.path();
            let profile_path = dir.join("profile.toml");
            let svg_path = dir.join("layout.svg");
            if let Ok(text) = std::fs::read_to_string(&profile_path)
                && let Ok(profile) = Profile::from_toml_str(&text)
            {
                let id = profile.meta.id.clone();
                if let Some(rendered) = load_remote_layout(&svg_path) {
                    layouts.insert(id.clone(), rendered);
                }
                profiles.insert(id, profile);
            }
        }
    }

    (profiles, layouts)
}

fn main() {
    gpui_platform::application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(960.0), px(640.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..WindowOptions::default()
            },
            |_, cx| cx.new(VremoteAppView::new),
        )
        .detach();
    });
}
