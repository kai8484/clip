use crate::{
    modals::ConfirmAction,
    shell::{button, label, ShellView},
    theme::*,
    widgets::{self, card_label, card_subtitle, sized_button, Button::*, ButtonSize::Xs},
};
use clip::app::{
    runtime::SharedApp,
    state::{FrontendConfig, MicDevice},
    update::UpdateState,
};
use rune::{col, el, row, El, ScrollSpec};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;

use clip::app::hotkeys::WM_HOTKEY_SUSPEND;
use clip::app::keys::{hotkey_name, pressed_key};
use clip::config::{
    self, AudioChannel, CaptureMode, Config, GlobalAction,
};
fn estimate_clip_size(cfg: &FrontendConfig) -> String {
    let audio_mbps = if !cfg.audio_channels.is_empty() {
        f64::from(clip::mf::AAC_BYTES_PER_SECOND) * 8.0 / 1_000_000.0
    } else {
        0.0
    };
    fmt_size((cfg.bitrate_mbps as f64 + audio_mbps) * cfg.seconds as f64 / 8.0)
}

fn fmt_size(total_mb: f64) -> String {
    if total_mb >= 1024.0 {
        format!("~{:.2} GB", total_mb / 1024.0)
    } else if total_mb >= 100.0 {
        format!("~{} MB", total_mb.round() as u64)
    } else {
        format!("~{total_mb:.1} MB")
    }
}

fn post_hotkey_suspend(tid: u32, suspend: bool) {
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(
                tid,
                WM_HOTKEY_SUSPEND,
                WPARAM(usize::from(suspend)),
                LPARAM(0),
            );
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
enum Pending {
    Write(Write),
    Slider(fn(&mut Config, u32), u32),
}
type Write = Box<dyn FnOnce(SharedApp) -> Result<(), String> + Send>;
#[derive(Default)]
pub struct SettingsView {
    capture: Option<Arc<AtomicBool>>,
    note: Option<String>,
    refreshing: bool,
    mics: Vec<MicDevice>,
    menu: widgets::DropdownState,
    writes: VecDeque<Pending>,
    saving: bool,
}
fn card(name: &str) -> El {
    widgets::card().child(card_label(name)).child(el().grow(1.))
}
fn choice(name: &str, labels: &[&str], selected: usize, set: fn(&mut Config, usize)) -> El {
    card(name).child(widgets::segmented_control(
        labels,
        selected,
        move |s: &mut ShellView, i| s.commit(move |c| set(c, i)),
    ))
}
/// Buttons for the usual values of a setting. A value set outside them gets its own button,
/// so the current setting always shows.
fn presets(
    name: &str,
    options: &[u32],
    current: u32,
    text: fn(u32) -> String,
    fits: impl Fn(u32) -> bool,
    set: fn(&mut Config, u32),
) -> El {
    let values = with_current(options, current);
    let labels: Vec<String> = values.iter().map(|v| text(*v)).collect();
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    let selected = values.iter().position(|v| *v == current).unwrap_or(0);
    let enabled = values.clone();
    card(name).child(widgets::segmented_control_with(
        &labels,
        selected,
        move |i| fits(enabled[i]),
        move |s: &mut ShellView, i| {
            let v = values[i];
            s.commit(move |c| set(c, v))
        },
    ))
}
fn with_current(options: &[u32], current: u32) -> Vec<u32> {
    let mut values = options.to_vec();
    if let Err(i) = values.binary_search(&current) {
        values.insert(i, current);
    }
    values
}
fn fmt_length(s: u32) -> String {
    match (s / 60, s % 60) {
        (0, s) => format!("{s}s"),
        (m, 0) => format!("{m}m"),
        (m, s) => format!("{m}m {s}s"),
    }
}
/// Right-aligned in a fixed width, so the slider beside it stays put while dragging.
fn percent(value: u32) -> El {
    row().w(36.).child(el().grow(1.)).child(label(format!("{value}%")))
}
fn range(
    disabled: bool,
    width: f32,
    value: u32,
    min: u32,
    max: u32,
    step: u32,
    set: fn(&mut Config, u32),
) -> El {
    widgets::slider(
        width,
        (value as f32 - min as f32) / (max - min) as f32,
        disabled,
        move |s: &mut ShellView, f| {
            let v = min + (f * ((max - min) / step) as f32).round() as u32 * step;
            // Keep only the latest drag position while a previous save is in flight.
            if let Some(Pending::Slider(previous, value)) = s.settings.writes.back_mut() {
                if std::ptr::fn_addr_eq(*previous, set) {
                    *value = v;
                    return;
                }
            }
            s.settings.writes.push_back(Pending::Slider(set, v));
            s.next_write()
        },
    )
}
impl ShellView {
    pub fn enqueue(&mut self, work: impl FnOnce(SharedApp) -> Result<(), String> + Send + 'static) {
        self.settings
            .writes
            .push_back(Pending::Write(Box::new(work)));
        self.next_write()
    }
    fn next_write(&mut self) {
        if self.settings.saving {
            return;
        }
        if let Some(work) = self.settings.writes.pop_front() {
            self.settings.saving = true;
            self.background(
                move |core| match work {
                    Pending::Write(write) => write(core),
                    Pending::Slider(set, value) => {
                        let mut cfg = core.lock().cfg.clone();
                        set(&mut cfg, value);
                        cfg.sanitize();
                        core.set_config(cfg).map(drop)
                    }
                },
                |s, result| {
                    if let Err(e) = result {
                        s.error = Some(e)
                    }
                    s.settings.saving = false;
                    s.next_write()
                },
            )
        }
    }
    fn commit(&mut self, f: impl FnOnce(&mut Config) + Send + 'static) {
        self.enqueue(move |core| {
            let mut cfg = core.lock().cfg.clone();
            f(&mut cfg);
            cfg.sanitize();
            core.set_config(cfg).map(drop)
        })
    }
    pub fn load_mics(&mut self) {
        if self.settings.refreshing {
            return;
        }
        self.settings.refreshing = true;
        self.background(
            |_| SharedApp::list_mics(),
            |s, m| {
                s.settings.mics = m;
                s.settings.refreshing = false;
            },
        )
    }
    pub fn cancel_capture(&mut self) {
        if let Some(flag) = self.settings.capture.take() {
            flag.store(true, Ordering::Relaxed);
            if let Some(core) = &self.core {
                post_hotkey_suspend(core.end_hotkey_capture().1, false)
            }
        }
    }
    fn capture(&mut self) {
        if self.settings.capture.is_some() {
            self.cancel_capture();
            return;
        }
        let Some(core) = &self.core else { return };
        let (flag, tid) = core.begin_hotkey_capture();
        post_hotkey_suspend(tid, true);
        self.settings.capture = Some(flag.clone());
        self.settings.note = None;
        self.background(
            move |_| (poll_hotkey(&flag), flag),
            |s, (key, flag)| {
                if !s
                    .settings
                    .capture
                    .as_ref()
                    .is_some_and(|f| Arc::ptr_eq(f, &flag))
                {
                    return;
                }
                let cancelled = flag.load(Ordering::Relaxed);
                s.cancel_capture();
                let Some((vk, mods)) = key.filter(|k| k.0 != 0x1b && !cancelled) else {
                    return;
                };
                let handle = s.handle.clone();
                s.enqueue(move |core| {
                    let mut cfg = core.lock().cfg.clone();
                    let mut note = None;
                    for action in GlobalAction::ALL {
                        if action != GlobalAction::SaveClip && cfg.hotkey(action) == (vk, mods) {
                            let (v, m) = cfg.hotkey_mut(action);
                            *v = 0;
                            *m = 0;
                            note = Some(format!(
                                "{} unassigned because {} was in use",
                                action.label(),
                                hotkey_name(vk, mods)
                            ));
                        }
                    }
                    let (v, m) = cfg.hotkey_mut(GlobalAction::SaveClip);
                    *v = vk;
                    *m = mods;
                    cfg.sanitize();
                    config::save(&cfg).map_err(|e| e.to_string())?;
                    core.apply_config(cfg, None);
                    if let Some(h) = handle {
                        h.update(move |s, _| s.settings.note = note)
                    }
                    Ok(())
                })
            },
        )
    }
    fn pick_folder(&self) {
        let start = self.config.as_ref().unwrap().output_dir.clone();
        self.background(
            move |_| rfd::FileDialog::new().set_directory(start).pick_folder(),
            |s, path| {
                if let Some(dir) = path {
                    s.enqueue(move |core| {
                        let mut cfg = core.lock().cfg.clone();
                        cfg.output_dir = dir;
                        cfg.sanitize();
                        config::save(&cfg).map_err(|e| e.to_string())?;
                        core.apply_config(cfg, None);
                        Ok(())
                    })
                }
            },
        )
    }
    pub fn settings_view(&self, w: f32) -> El {
        let (Some(c), Some(state)) = (&self.config, &self.state) else {
            return label("Loading settings…");
        };
        let available = w - 2. * PAGE_PAD;
        let left_width = available * 410. / 846.;
        let column = |width| col().w(width).gap(CARD_GAP);
        let binding = hotkey_name(c.hotkey_vk, c.hotkey_mods);
        let mut left = column(left_width);
        let mut hotkey = card("Hotkey");
        if self.settings.capture.is_some() {
            hotkey = hotkey.child(card_subtitle("Esc cancels · Ctrl/Shift/Alt ok"));
        }
        left = left.child(hotkey.child(button(
            if self.settings.capture.is_some() {
                "Press…"
            } else {
                &binding
            },
            Primary,
            Self::capture,
        )));
        if let Some(n) = &self.settings.note {
            left = left.child(label(n))
        }
        left = left
            // The replay buffer lives in RAM, so length and bitrate limit each other.
            .child(presets(
                "Clip length",
                &[15, 30, 60, 120, 300],
                c.seconds,
                fmt_length,
                |v| v <= config::max_seconds(c.bitrate_mbps),
                |c, v| c.seconds = v,
            ))
            .child(presets(
                "Bitrate (Mbps)",
                &[2, 4, 8, 16, 30, 50],
                c.bitrate_mbps,
                |v| v.to_string(),
                |v| c.seconds <= config::max_seconds(v),
                |c, v| c.bitrate_mbps = v,
            ))
            .child(choice(
                "Frame rate",
                &["30", "60", "120"],
                [30, 60, 120].iter().position(|v| *v == c.fps).unwrap_or(1),
                |c, i| c.fps = [30, 60, 120][i],
            ))
            .child(choice(
                "Resolution",
                &["Native", "1080p", "720p"],
                match c.max_height {
                    1080 => 1,
                    720 => 2,
                    _ => 0,
                },
                |c, i| c.max_height = [0, 1080, 720][i],
            ))
            .child(choice(
                "Capture",
                &["Games only", "Screen"],
                usize::from(c.capture_mode == CaptureMode::Screen),
                |c, i| {
                    c.capture_mode = if i == 1 {
                        CaptureMode::Screen
                    } else {
                        CaptureMode::GamesOnly
                    }
                },
            ))
            .child(card("Est. clip size").child(label(estimate_clip_size(c))));
        let mut right = column(available - left_width - CARD_GAP);
        for (name, ch, vol, set) in [
            (
                "Game",
                AudioChannel::Game,
                c.game_volume,
                (|c: &mut Config, v| c.game_volume = v) as fn(&mut Config, u32),
            ),
            (
                "Desktop",
                AudioChannel::Desktop,
                c.desktop_volume,
                |c, v| c.desktop_volume = v,
            ),
            ("Microphone", AudioChannel::Mic, c.mic_volume, |c, v| {
                c.mic_volume = v
            }),
        ] {
            right = right.child(
                widgets::card()
                    .gap(6.)
                    .child(
                        col().grow(1.).min_w(0.).child(card_label(name)).child(
                            card_subtitle(match ch {
                                AudioChannel::Game => "Record game audio",
                                AudioChannel::Desktop => "Record entire desktop audio",
                                AudioChannel::Mic => "Record microphone audio",
                            })
                            .truncate(),
                        ),
                    )
                    .child(range(
                        !c.audio_enabled(ch),
                        110.,
                        vol,
                        0,
                        if ch == AudioChannel::Mic { 200 } else { 100 },
                        1,
                        set,
                    ))
                    .child(percent(vol))
                    .child(widgets::toggle_switch(
                        c.audio_enabled(ch),
                        true,
                        move |s: &mut Self, on| s.commit(move |c| c.audio_channels.set(ch, on)),
                    )),
            )
        }
        if c.audio_enabled(AudioChannel::Mic) {
            let mut names = vec!["Windows default"];
            let mut ids = vec![String::new()];
            for d in &self.settings.mics {
                names.push(&d.name);
                ids.push(d.id.clone())
            }
            if !ids.contains(&c.mic_device) {
                names.push("Microphone disconnected");
                ids.push(c.mic_device.clone())
            }
            let menu = widgets::DropdownState {
                open: self.settings.menu.open,
                selected: ids.iter().position(|v| v == &c.mic_device).unwrap_or(0),
            };
            right = right.child(
                widgets::card()
                    .child(card_label("Input device"))
                    .child(
                        widgets::dropdown(
                            &names,
                            &menu,
                            |s: &mut Self| &mut s.settings.menu,
                            move |s, i| {
                                let id = ids[i].clone();
                                s.enqueue(move |core| core.set_mic_device(&id).map(drop))
                            },
                        )
                        .w(0.)
                        .grow(1.)
                        .min_w(0.)
                        .truncate(),
                    )
                    .child(sized_button(
                        if self.settings.refreshing {
                            "Refreshing…"
                        } else {
                            "Refresh"
                        },
                        Secondary,
                        Xs,
                        self.settings.refreshing,
                        Self::load_mics,
                    )),
            )
        }
        let vol = c.sound_volume;
        right = right
            .child(
                card("Sound on save")
                    .gap(6.)
                    .child(range(!c.sound_on_save, 110., vol, 0, 100, 1, |c, v| {
                        c.sound_volume = v
                    }))
                    .child(percent(vol))
                    .child(sized_button(
                        "Test",
                        Secondary,
                        Xs,
                        false,
                        move |s: &mut Self| {
                            s.background(move |core| core.test_sound(Some(vol)), |_, _| {})
                        },
                    ))
                    .child(widgets::toggle_switch(
                        c.sound_on_save,
                        true,
                        |s: &mut Self, on| s.commit(move |c| c.sound_on_save = on),
                    )),
            )
            .child(card("Start with Windows").child(widgets::toggle_switch(
                state.autostart,
                false,
                |s: &mut Self, on| {
                    s.background(
                        move |c| c.set_autostart(on),
                        move |s, v| {
                            if let Some(st) = &mut s.state {
                                st.autostart = v
                            }
                            if v != on {
                                s.error = Some("Could not change startup setting".into())
                            }
                        },
                    )
                },
            )))
            .child(
                widgets::card()
                    .child(card_label("Clip folder"))
                    .child(
                        card_subtitle(c.output_dir.display().to_string())
                            .w(0.)
                            .grow(1.)
                            .min_w(0.)
                            .truncate(),
                    )
                    .child(sized_button(
                        "Change folder",
                        Secondary,
                        Xs,
                        false,
                        |s: &mut Self| s.pick_folder(),
                    )),
            );
        let status = self.update.as_ref().map(|u| &u.state);
        let (message, action, disabled) = match status {
            Some(UpdateState::Checking) => ("Checking…", "Checking…", true),
            Some(UpdateState::Downloading) => ("Downloading…", "Downloading…", true),
            Some(UpdateState::Ready { .. }) => ("Restarting…", "Restarting…", true),
            Some(UpdateState::Available { .. }) => ("Updating…", "Updating…", true),
            Some(UpdateState::UpToDate) => ("Up to date", "Check for updates", false),
            Some(UpdateState::Failed { message }) => (message.as_str(), "Check for updates", false),
            _ => ("Not checked yet", "Check for updates", false),
        };
        right = right.child(
            widgets::card()
                .gap(6.)
                .child(
                    col()
                        .child(card_label("Updates"))
                        .child(card_subtitle(format!("v{}", state.version))),
                )
                .child(
                    label(message)
                        .font(style(FS_CAP))
                        .color(rune::Color::srgb(
                            if matches!(status, Some(UpdateState::Failed { .. })) {
                                DANGER
                            } else {
                                MUTED
                            },
                        ))
                        .w(0.)
                        .min_w(0.)
                        .grow(1.)
                        .truncate(),
                )
                .child(sized_button(
                    action,
                    Secondary,
                    Xs,
                    disabled,
                    move |s: &mut Self| {
                        if let Some(u) = &mut s.update {
                            u.state = UpdateState::Checking;
                        }
                        s.background(
                            |c| c.check_for_updates(),
                            |s, r| match r {
                                Ok(u) => s.update = Some(u),
                                Err(e) => {
                                    s.update = None;
                                    s.error = Some(e)
                                }
                            },
                        )
                    },
                ))
                .child(sized_button(
                    "Quit clip",
                    DestructiveGhost,
                    Xs,
                    false,
                    |s: &mut Self| s.confirm(ConfirmAction::Quit),
                )),
        );
        col().grow(1.).w_full().scroll(ScrollSpec::default()).child(
            self.measure_page(
                row()
                    .key("settings-page")
                    .gap(CARD_GAP)
                    .padding(PAGE_PAD)
                    .child(left)
                    .child(right),
                0,
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_outside_the_presets_gets_its_own_button() {
        assert_eq!(with_current(&[15, 30, 60], 30), [15, 30, 60]);
        assert_eq!(with_current(&[15, 30, 60], 5), [5, 15, 30, 60]);
        assert_eq!(with_current(&[15, 30, 60], 45), [15, 30, 45, 60]);
        assert_eq!([5, 60, 90, 3600].map(fmt_length), ["5s", "1m", "1m 30s", "60m"]);
    }
}
