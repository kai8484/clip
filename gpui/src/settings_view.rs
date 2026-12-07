//! Settings page: the two-column card grid that drives [`Config`], plus global-hotkey capture.
//!
//! Commits run on the background executor: `set_config` can restart the recorder and a JSON save
//! touches disk, neither of which may block a frame.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, AnyElement, ClickEvent, Context, EventEmitter, IntoElement, Render,
    SharedString, Window,
};

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;

use clip::app::hotkeys::WM_HOTKEY_SUSPEND;
use clip::app::keys::{hotkey_name, pressed_key};
use clip::app::runtime::SharedApp;
use clip::app::state::{FrontendConfig, MicDevice, RecorderState};
use clip::app::update::{UpdatePhase, UpdateStatus};
use clip::config::{self, CaptureMode, Config, GlobalAction, MAX_MBPS, MAX_SECONDS, MIN_MBPS};

use crate::theme::{DANGER, FS_CAP, FS_MD, FS_SM, MUTED, TEXT};
use crate::widgets::{
    button, card, card_label, card_row, flex_row_end, fmt_secs, hint_text, measured_page,
    segmented_control, select_dropdown, slider, spawn_bg, toggle_switch, ButtonSize, ButtonVariant,
    DropdownState, CARD_GAP, PAGE_PADDING,
};

const LABEL_WIDTH: f32 = 156.0;
const LEFT_FRACTION: f32 = 410.0 / 846.0;

const FPS_OPTIONS: &[(&str, &str)] = &[("30", "30"), ("60", "60"), ("120", "120")];
const RES_OPTIONS: &[(&str, &str)] = &[("0", "Native"), ("1080", "1080p"), ("720", "720p")];
const CAPTURE_OPTIONS: &[(&str, &str)] = &[("games", "Games only"), ("screen", "Screen")];

// ---- events -------------------------------------------------------------------------------

pub enum SettingsEvent {
    Quit,
    CheckUpdates,
    ApplyUpdate,
}

impl EventEmitter<SettingsEvent> for SettingsView {}

// ---- field bindings -----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum SliderField {
    Seconds,
    Bitrate,
    GameVolume,
    DesktopVolume,
    MicVolume,
    SoundVolume,
}

impl SliderField {
    fn set(self, cfg: &mut FrontendConfig, value: u32) {
        match self {
            Self::Seconds => cfg.seconds = value,
            Self::Bitrate => cfg.bitrate_mbps = value,
            Self::GameVolume => cfg.game_volume = value,
            Self::DesktopVolume => cfg.desktop_volume = value,
            Self::MicVolume => cfg.mic_volume = value,
            Self::SoundVolume => cfg.sound_volume = value,
        }
    }

    fn apply(self, cfg: &mut Config, value: u32) {
        match self {
            Self::Seconds => cfg.seconds = value,
            Self::Bitrate => cfg.bitrate_mbps = value,
            Self::GameVolume => cfg.game_volume = value,
            Self::DesktopVolume => cfg.desktop_volume = value,
            Self::MicVolume => cfg.mic_volume = value,
            Self::SoundVolume => cfg.sound_volume = value,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToggleField {
    GameAudio,
    DesktopAudio,
    Mic,
    SoundOnSave,
}

impl ToggleField {
    fn set(self, cfg: &mut FrontendConfig, on: bool) {
        match self {
            Self::GameAudio => cfg.game_audio = on,
            Self::DesktopAudio => cfg.desktop_audio = on,
            Self::Mic => cfg.mic_audio = on,
            Self::SoundOnSave => cfg.sound_on_save = on,
        }
    }

    fn apply(self, cfg: &mut Config, on: bool) {
        match self {
            Self::GameAudio => cfg.game_audio = on,
            Self::DesktopAudio => cfg.desktop_audio = on,
            Self::Mic => cfg.mic_audio = on,
            Self::SoundOnSave => cfg.sound_on_save = on,
        }
    }
}

fn fmt_mbps(value: u32) -> String {
    format!("{value} Mbps")
}

fn fmt_percent(value: u32) -> String {
    format!("{value} %")
}

fn estimate_clip_size(cfg: &FrontendConfig) -> String {
    let audio_mbps = if cfg.game_audio || cfg.desktop_audio || cfg.mic_audio {
        0.192
    } else {
        0.0
    };
    let total_mb = (cfg.bitrate_mbps as f64 + audio_mbps) * cfg.seconds as f64 / 8.0;
    if total_mb >= 1024.0 {
        format!("~{:.2} GB", total_mb / 1024.0)
    } else if total_mb >= 100.0 {
        format!("~{} MB", total_mb.round() as u64)
    } else {
        format!("~{total_mb:.1} MB")
    }
}

fn update_status_text(status: &UpdateStatus) -> String {
    match status.phase {
        UpdatePhase::Checking => "Checking…".into(),
        UpdatePhase::UpToDate => "Up to date".into(),
        UpdatePhase::Available => match &status.latest_version {
            Some(latest) => format!("v{latest} available"),
            None => "Update available".into(),
        },
        UpdatePhase::Downloading => "Downloading…".into(),
        UpdatePhase::Ready => "Restarting…".into(),
        UpdatePhase::Error => status
            .error
            .clone()
            .unwrap_or_else(|| "Couldn't check for updates".into()),
        UpdatePhase::Idle => "Not checked yet".into(),
    }
}

fn label(text: &'static str) -> gpui::Div {
    card_label(text, LABEL_WIDTH)
}

// ---- view ---------------------------------------------------------------------------------

pub struct SettingsView {
    core: SharedApp,
    cfg: FrontendConfig,
    state: RecorderState,
    update: UpdateStatus,
    mics: Option<Vec<MicDevice>>,
    mics_loading: bool,
    mic_dropdown: DropdownState,
    capture: Option<Arc<AtomicBool>>,
    hotkey_note: Option<SharedString>,
    inflight: usize,
    cfg_gen: u64,
    applied_gen: u64,
    dragging: bool,
    error: Option<SharedString>,
    content_height: Rc<Cell<f32>>,
}

impl SettingsView {
    pub fn new(core: SharedApp, cfg: FrontendConfig, state: RecorderState) -> Self {
        Self {
            core,
            cfg,
            state,
            update: UpdateStatus::default(),
            mics: None,
            mics_loading: false,
            mic_dropdown: DropdownState::default(),
            capture: None,
            hotkey_note: None,
            inflight: 0,
            cfg_gen: 0,
            applied_gen: 0,
            dragging: false,
            error: None,
            content_height: Rc::new(Cell::new(0.0)),
        }
    }

    pub fn content_height(&self) -> f32 {
        let measured = self.content_height.get();
        if measured <= 0.0 {
            0.0
        } else {
            measured + 2.0 * PAGE_PADDING
        }
    }

    pub fn sync(&mut self, cfg: &FrontendConfig, state: &RecorderState, update: &UpdateStatus) {
        if self.inflight == 0 && !self.dragging {
            self.cfg = cfg.clone();
        }
        self.state = state.clone();
        self.update = update.clone();
    }

    // ---- config commits -------------------------------------------------------------------

    fn run_task(
        &mut self,
        cx: &mut Context<Self>,
        task: impl FnOnce(SharedApp) -> Result<FrontendConfig, String> + Send + 'static,
    ) {
        self.inflight += 1;
        self.cfg_gen += 1;
        let generation = self.cfg_gen;
        let core = self.core.clone();
        spawn_bg(cx, move || task(core), move |this, result, cx| {
            this.inflight = this.inflight.saturating_sub(1);
            match result {
                Ok(cfg) if generation >= this.applied_gen => {
                    this.applied_gen = generation;
                    this.cfg = cfg;
                    this.error = None;
                }
                Ok(_) => {}
                Err(e) => {
                    this.dragging = false;
                    this.error = Some(SharedString::from(e));
                }
            }
            cx.notify();
        });
    }

    fn commit(&mut self, cx: &mut Context<Self>, mutate: impl FnOnce(&mut Config) + Send + 'static) {
        self.run_task(cx, move |core| {
            let mut cfg = { core.0.lock().unwrap().cfg.clone() };
            mutate(&mut cfg);
            cfg.sanitize();
            core.set_config(cfg)
        });
    }

    fn set_toggle(&mut self, field: ToggleField, on: bool, cx: &mut Context<Self>) {
        field.set(&mut self.cfg, on);
        self.commit(cx, move |cfg| field.apply(cfg, on));
    }

    fn set_slider(&mut self, field: SliderField, value: u32, cx: &mut Context<Self>) {
        field.set(&mut self.cfg, value);
        self.commit(cx, move |cfg| field.apply(cfg, value));
    }

    fn set_output_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        self.cfg.output_dir = dir.clone();
        self.run_task(cx, move |core| {
            let mut cfg = { core.0.lock().unwrap().cfg.clone() };
            cfg.output_dir = dir;
            cfg.sanitize();
            config::save(&cfg).map_err(|e| format!("Failed to save config: {e}"))?;
            core.apply_config(cfg.clone(), None);
            Ok(FrontendConfig::from_config(&cfg))
        });
    }

    fn set_mic_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        self.cfg.mic_device = device_id.clone();
        self.run_task(cx, move |core| core.set_mic_device(device_id));
    }

    fn set_autostart(&mut self, on: bool, cx: &mut Context<Self>) {
        self.state.autostart = on;
        let core = self.core.clone();
        spawn_bg(cx, move || core.set_autostart(on), move |this, enabled, cx| {
            if enabled != on {
                this.state.autostart = enabled;
                this.error =
                    Some("Couldn't change the Windows startup setting".into());
            }
            cx.notify();
        });
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let current = self.cfg.output_dir.clone();
        spawn_bg(
            cx,
            move || {
                let mut dialog = rfd::FileDialog::new().set_title("Folder for clips");
                if current.is_dir() {
                    dialog = dialog.set_directory(&current);
                }
                dialog.pick_folder()
            },
            |this, picked, cx| {
                if let Some(picked) = picked {
                    this.set_output_dir(picked, cx);
                }
            },
        );
    }

    // ---- microphone list ------------------------------------------------------------------

    fn load_mics(&mut self, cx: &mut Context<Self>) {
        if self.mics_loading {
            return;
        }
        self.mics_loading = true;
        cx.notify();
        spawn_bg(cx, SharedApp::list_mics, |this, mics, cx| {
            this.mics = Some(mics);
            this.mics_loading = false;
            cx.notify();
        });
    }

    fn mic_choices(&self) -> (Vec<SharedString>, Vec<String>, usize) {
        let mut labels = vec![SharedString::from("Windows default")];
        let mut ids = vec![String::new()];
        let mut selected = 0;
        for device in self.mics.iter().flatten() {
            labels.push(SharedString::from(device.name.clone()));
            ids.push(device.id.clone());
            if device.id == self.cfg.mic_device {
                selected = labels.len() - 1;
            }
        }
        if !self.cfg.mic_device.is_empty() && !ids.iter().any(|id| id == &self.cfg.mic_device) {
            labels.push(SharedString::from("Microphone disconnected"));
            ids.push(self.cfg.mic_device.clone());
            selected = labels.len() - 1;
        }
        (labels, ids, selected)
    }

    // ---- hotkey capture -------------------------------------------------------------------

    fn begin_capture(&mut self, cx: &mut Context<Self>) {
        if self.capture.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let hotkey_tid = {
            let mut st = self.core.0.lock().unwrap();
            if let Some(prev) = st.capture_cancel.take() {
                prev.store(true, Ordering::Relaxed);
            }
            st.capture_cancel = Some(cancel.clone());
            st.hotkeys_suspended = true;
            st.hotkey_tid
        };
        post_hotkey_suspend(hotkey_tid, true);

        self.capture = Some(cancel.clone());
        self.hotkey_note = None;
        cx.notify();

        let (tx, rx) = futures::channel::oneshot::channel();
        let polled = cancel.clone();
        std::thread::spawn(move || {
            let _ = tx.send(poll_hotkey(&polled));
        });

        cx.spawn(async move |this, cx| {
            let captured = rx.await.unwrap_or(None);
            let cancelled = cancel.load(Ordering::Relaxed);
            this.update(cx, |this, cx| {
                let active = this
                    .capture
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &cancel));
                if active {
                    this.finish_capture(captured, cancelled, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn finish_capture(
        &mut self,
        captured: Option<(u32, u32)>,
        cancelled: bool,
        cx: &mut Context<Self>,
    ) {
        self.capture = None;
        let resume_tid = {
            let mut st = self.core.0.lock().unwrap();
            st.capture_cancel = None;
            st.hotkeys_suspended = false;
            st.hotkey_tid
        };

        if !cancelled {
            if let Some((vk, mods)) = captured.filter(|&(vk, _)| vk != 0x1B) {
                let mut new_cfg = { self.core.0.lock().unwrap().cfg.clone() };
                let mut note = None;
                for other in GlobalAction::ALL {
                    if other == GlobalAction::SaveClip || new_cfg.hotkey(other) != (vk, mods) {
                        continue;
                    }
                    let (other_vk, other_mods) = new_cfg.hotkey_mut(other);
                    *other_vk = 0;
                    *other_mods = 0;
                    note = Some(format!(
                        "“{}” is now unassigned because {} was already in use.",
                        other.label(),
                        hotkey_name(vk, mods)
                    ));
                }
                let (save_vk, save_mods) = new_cfg.hotkey_mut(GlobalAction::SaveClip);
                *save_vk = vk;
                *save_mods = mods;
                new_cfg.sanitize();
                let _ = config::save(&new_cfg);
                self.core.apply_config(new_cfg, None);
                self.cfg.hotkey_vk = vk;
                self.cfg.hotkey_mods = mods;
                self.hotkey_note = note.map(SharedString::from);
            }
        }

        post_hotkey_suspend(resume_tid, false);
        cx.notify();
    }

    pub fn cancel_capture(&mut self, cx: &mut Context<Self>) {
        if self.capture.is_none() {
            return;
        }
        let (cancel, hotkey_tid) = {
            let mut st = self.core.0.lock().unwrap();
            st.hotkeys_suspended = false;
            (st.capture_cancel.take(), st.hotkey_tid)
        };
        if let Some(cancel) = cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        post_hotkey_suspend(hotkey_tid, false);
        self.capture = None;
        self.hotkey_note = None;
        cx.notify();
    }

    // ---- shared slider helper -------------------------------------------------------------

    fn slider_on_change(
        &self,
        cx: &Context<Self>,
        field: SliderField,
        min: u32,
        max: u32,
        step: u32,
    ) -> impl Fn(f32, bool, &mut Window, &mut gpui::App) + 'static {
        let entity = cx.entity().downgrade();
        move |raw, committed, _, app| {
            let _ = entity.update(app, |this, cx| {
                let span = (max - min) as f32;
                let stepped = (((raw - min as f32) / step as f32).round() * step as f32)
                    .clamp(0.0, span) as u32
                    + min;
                field.set(&mut this.cfg, stepped);
                this.dragging = !committed;
                if committed {
                    this.set_slider(field, stepped, cx);
                }
                cx.notify();
            });
        }
    }

    // ---- left column ----------------------------------------------------------------------

    fn hotkey_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let capturing = self.capture.is_some();
        let text: SharedString = if capturing {
            "Press…".into()
        } else {
            hotkey_name(self.cfg.hotkey_vk, self.cfg.hotkey_mods).into()
        };
        let keycap = button(
            "btn-hotkey",
            text,
            ButtonVariant::Secondary,
            ButtonSize::Regular,
            false,
            cx.listener(|this, _: &ClickEvent, _, cx| this.begin_capture(cx)),
        );
        card()
            .flex_col()
            .items_start()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .w_full()
                    .gap_2()
                    .child(label("Hotkey"))
                    .child(keycap),
            )
            .when(capturing, |el| {
                el.child(hint_text("Esc cancels · Ctrl/Shift/Alt ok"))
            })
            .children(self.hotkey_note.clone().map(|note| {
                div()
                    .flex_shrink_0()
                    .text_size(px(FS_CAP))
                    .text_color(rgb(DANGER))
                    .child(note)
            }))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn slider_card(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        label_text: &'static str,
        field: SliderField,
        value: u32,
        min: u32,
        max: u32,
        step: u32,
        format: fn(u32) -> String,
    ) -> AnyElement {
        let on_change = self.slider_on_change(cx, field, min, max, step);
        card()
            .child(label(label_text))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap_3()
                    .child(div().flex_1().min_w(px(0.0)).child(slider(
                        id,
                        value as f32,
                        min as f32,
                        max as f32,
                        false,
                        on_change,
                    )))
                    .child(
                        div()
                            .w(px(58.0))
                            .flex_shrink_0()
                            .text_size(px(FS_SM))
                            .text_color(rgb(TEXT))
                            .child(format(value)),
                    ),
            )
            .into_any_element()
    }

    fn segmented_card(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        label_text: &'static str,
        options: &'static [(&'static str, &'static str)],
        active: usize,
        on_select: fn(&mut Self, usize, &mut Context<Self>),
    ) -> AnyElement {
        let control = segmented_control(
            id,
            options,
            active,
            cx.processor(move |this: &mut SettingsView, index: usize, _, cx| {
                on_select(this, index, cx);
            }),
        );
        card_row(label(label_text), control)
    }

    fn left_column(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let cfg = &self.cfg;
        let fps_idx = match cfg.fps {
            60 => 1,
            120 => 2,
            _ => 0,
        };
        let res_idx = match cfg.max_height {
            0 => 0,
            1080 => 1,
            _ => 2,
        };
        let cap_idx = usize::from(cfg.capture_mode == CaptureMode::Screen);

        vec![
            self.hotkey_card(cx),
            self.slider_card(
                cx,
                "slider-seconds",
                "Clip length",
                SliderField::Seconds,
                cfg.seconds,
                5,
                MAX_SECONDS,
                5,
                fmt_secs,
            ),
            self.slider_card(
                cx,
                "slider-bitrate",
                "Bitrate",
                SliderField::Bitrate,
                cfg.bitrate_mbps,
                MIN_MBPS,
                MAX_MBPS,
                1,
                fmt_mbps,
            ),
            self.segmented_card(cx, "seg-fps", "Frame rate", FPS_OPTIONS, fps_idx, |this, i, cx| {
                let fps = [30, 60, 120][i.min(2)];
                this.cfg.fps = fps;
                this.commit(cx, move |cfg| cfg.fps = fps);
            }),
            self.segmented_card(cx, "seg-res", "Resolution", RES_OPTIONS, res_idx, |this, i, cx| {
                let h = [0, 1080, 720][i.min(2)];
                this.cfg.max_height = h;
                this.commit(cx, move |cfg| cfg.max_height = h);
            }),
            self.segmented_card(cx, "seg-capture", "Capture", CAPTURE_OPTIONS, cap_idx, |this, i, cx| {
                let mode = if i == 1 {
                    CaptureMode::Screen
                } else {
                    CaptureMode::GamesOnly
                };
                this.cfg.capture_mode = mode;
                this.commit(cx, move |cfg| cfg.capture_mode = mode);
            }),
            card_row(
                label("Est. clip size"),
                div()
                    .text_size(px(FS_SM))
                    .text_color(rgb(TEXT))
                    .child(estimate_clip_size(cfg)),
            ),
        ]
    }

    // ---- right column ---------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn audio_card(
        &self,
        cx: &mut Context<Self>,
        title: &'static str,
        subtitle: &'static str,
        toggle: ToggleField,
        toggle_id: &'static str,
        volume_field: SliderField,
        volume_id: &'static str,
        volume_max: u32,
        on: bool,
        volume: u32,
    ) -> AnyElement {
        let on_change = self.slider_on_change(cx, volume_field, 0, volume_max, 1);
        let switch = toggle_switch(
            toggle_id,
            on,
            false,
            false,
            cx.processor(move |this: &mut SettingsView, value: bool, _, cx| {
                this.set_toggle(toggle, value, cx);
                if toggle == ToggleField::Mic && value && this.mics.is_none() {
                    this.load_mics(cx);
                }
                cx.notify();
            }),
        );
        card()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(140.0))
                    .flex_shrink_0()
                    .gap_1()
                    .child(div().text_size(px(FS_MD)).text_color(rgb(TEXT)).truncate().child(title))
                    .child(
                        div()
                            .line_height(relative(1.25))
                            .text_size(px(FS_SM))
                            .text_color(rgb(MUTED))
                            .child(subtitle),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap_3()
                    .child(div().flex_1().min_w(px(0.0)).child(slider(
                        volume_id,
                        volume as f32,
                        0.0,
                        volume_max as f32,
                        !on,
                        on_change,
                    )))
                    .child(
                        div()
                            .w(px(44.0))
                            .flex_shrink_0()
                            .text_size(px(FS_SM))
                            .text_color(rgb(TEXT))
                            .child(fmt_percent(volume)),
                    ),
            )
            .child(switch)
            .into_any_element()
    }

    fn mic_device_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let (labels, ids, selected) = self.mic_choices();
        let on_select = cx.processor(move |this: &mut SettingsView, index: usize, _, cx| {
            this.mic_dropdown.close();
            if let Some(id) = ids.get(index).cloned() {
                this.set_mic_device(id, cx);
            }
            cx.notify();
        });
        card_row(
            label("Input device"),
            div()
                .flex()
                .flex_1()
                .items_center()
                .gap_2()
                .child(div().flex_1().min_w(px(0.0)).child(select_dropdown(
                    "sel-mic-device",
                    &self.mic_dropdown,
                    labels,
                    selected,
                    self.mics_loading,
                    on_select,
                )))
                .child(button(
                    "btn-refresh-mics",
                    if self.mics_loading { "Refreshing…" } else { "Refresh" },
                    ButtonVariant::Secondary,
                    ButtonSize::Xs,
                    self.mics_loading,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.load_mics(cx)),
                )),
        )
    }

    fn sound_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.cfg.sound_on_save;
        let volume = self.cfg.sound_volume;
        let on_change = self.slider_on_change(cx, SliderField::SoundVolume, 0, 100, 1);
        card()
            .child(label("Sound on save"))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w(px(0.0))
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w(px(0.0)).child(slider(
                        "slider-sound-vol",
                        volume as f32,
                        0.0,
                        100.0,
                        !on,
                        on_change,
                    )))
                    .child(
                        div()
                            .w(px(44.0))
                            .flex_shrink_0()
                            .text_size(px(FS_SM))
                            .text_color(rgb(TEXT))
                            .child(fmt_percent(volume)),
                    )
                    .child(button(
                        "btn-test-sound",
                        "Test",
                        ButtonVariant::Secondary,
                        ButtonSize::Xs,
                        false,
                        cx.listener(|this, _: &ClickEvent, _, _| {
                            this.core.test_sound(Some(this.cfg.sound_volume));
                        }),
                    ))
                    .child(toggle_switch(
                        "chk-sound-on-save",
                        on,
                        false,
                        false,
                        cx.processor(|this: &mut SettingsView, value: bool, _, cx| {
                            this.set_toggle(ToggleField::SoundOnSave, value, cx);
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }

    fn updates_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let phase = self.update.phase;
        let working = matches!(
            phase,
            UpdatePhase::Checking | UpdatePhase::Downloading | UpdatePhase::Ready
        );
        let can_apply = phase == UpdatePhase::Available;
        let action_label = match phase {
            UpdatePhase::Available => "Update available",
            UpdatePhase::Checking => "Checking…",
            UpdatePhase::Downloading => "Downloading…",
            UpdatePhase::Ready => "Restarting…",
            _ => "Check for updates",
        };
        card()
            .child(label("Updates"))
            .child(
                flex_row_end()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(FS_SM))
                            .text_color(rgb(TEXT))
                            .child(format!("v{}", self.state.version)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(FS_CAP))
                            .text_color(rgb(if phase == UpdatePhase::Error { DANGER } else { MUTED }))
                            .child(update_status_text(&self.update)),
                    )
                    .child(button(
                        "btn-check-updates",
                        action_label,
                        if can_apply {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Secondary
                        },
                        ButtonSize::Xs,
                        working,
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            cx.emit(if can_apply {
                                SettingsEvent::ApplyUpdate
                            } else {
                                SettingsEvent::CheckUpdates
                            });
                        }),
                    ))
                    .child(button(
                        "btn-quit",
                        "Quit clip",
                        ButtonVariant::Danger,
                        ButtonSize::Xs,
                        false,
                        cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(SettingsEvent::Quit)),
                    )),
            )
            .into_any_element()
    }

    fn right_column(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let cfg = &self.cfg;
        let mut cards = vec![
            self.audio_card(
                cx,
                "Game",
                "Record game audio",
                ToggleField::GameAudio,
                "chk-game-audio",
                SliderField::GameVolume,
                "slider-game-vol",
                100,
                cfg.game_audio,
                cfg.game_volume,
            ),
            self.audio_card(
                cx,
                "Desktop",
                "Record entire desktop audio",
                ToggleField::DesktopAudio,
                "chk-desktop-audio",
                SliderField::DesktopVolume,
                "slider-desktop-vol",
                100,
                cfg.desktop_audio,
                cfg.desktop_volume,
            ),
            self.audio_card(
                cx,
                "Microphone",
                "Record microphone audio",
                ToggleField::Mic,
                "chk-mic-audio",
                SliderField::MicVolume,
                "slider-mic-vol",
                200,
                cfg.mic_audio,
                cfg.mic_volume,
            ),
        ];
        if cfg.mic_audio {
            cards.push(self.mic_device_card(cx));
        }
        cards.push(self.sound_card(cx));
        cards.push(card_row(
            label("Start with Windows"),
            toggle_switch(
                "chk-autostart",
                self.state.autostart,
                false,
                false,
                cx.processor(|this: &mut SettingsView, value: bool, _, cx| {
                    this.set_autostart(value, cx);
                    cx.notify();
                }),
            ),
        ));
        cards.push(card_row(
            label("Clip folder"),
            div()
                .flex()
                .flex_1()
                .min_w(px(0.0))
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(px(FS_SM))
                        .text_color(rgb(TEXT))
                        .child(cfg.output_dir.display().to_string()),
                )
                .child(button(
                    "btn-change-folder",
                    "Change folder",
                    ButtonVariant::Secondary,
                    ButtonSize::Xs,
                    false,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.pick_folder(cx)),
                )),
        ));
        cards.push(self.updates_card(cx));
        cards
    }
}

fn post_hotkey_suspend(tid: u32, suspend: bool) {
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_HOTKEY_SUSPEND, WPARAM(usize::from(suspend)), LPARAM(0));
        }
    }
}

fn poll_hotkey(cancel: &Arc<AtomicBool>) -> Option<(u32, u32)> {
    let release_deadline = Instant::now() + Duration::from_millis(250);
    while pressed_key().is_some() && Instant::now() < release_deadline {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(pair) = pressed_key() {
            return Some(pair);
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.cfg.mic_audio && self.mics.is_none() && !self.mics_loading {
            self.load_mics(cx);
        }
        let columns = div()
            .flex()
            .items_start()
            .gap(px(CARD_GAP))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .flex_basis(relative(LEFT_FRACTION))
                    .gap(px(CARD_GAP))
                    .children(self.left_column(cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(CARD_GAP))
                    .children(self.right_column(cx)),
            );
        measured_page(
            "settings-page",
            self.error.clone(),
            self.content_height.clone(),
            columns,
        )
    }
}
