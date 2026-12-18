use crate::{
    modals::ConfirmAction,
    shell::{button, label, ShellView},
    theme::GAP,
    widgets::{self, Button::*},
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
    self, AudioChannel, CaptureMode, Config, GlobalAction, MAX_MBPS, MAX_SECONDS, MIN_MBPS,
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
    mics: Vec<MicDevice>,
    menu: widgets::DropdownState,
    writes: VecDeque<Pending>,
    saving: bool,
}
fn card(name: &str) -> El {
    widgets::card().child(label(name)).child(el().grow(1.))
}
fn choice(name: &str, labels: &[&str], selected: usize, set: fn(&mut Config, usize)) -> El {
    card(name).child(widgets::segmented_control(
        labels,
        selected,
        move |s: &mut ShellView, i| s.commit(move |c| set(c, i)),
    ))
}
fn range(value: u32, min: u32, max: u32, step: u32, set: fn(&mut Config, u32)) -> El {
    widgets::slider(
        145.,
        (value as f32 - min as f32) / (max - min) as f32,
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
    pub fn load_mics(&self) {
        self.background(|_| SharedApp::list_mics(), |s, m| s.settings.mics = m)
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
        let column = || col().w((w - 30.) / 2.).gap(GAP);
        let binding = hotkey_name(c.hotkey_vk, c.hotkey_mods);
        let mut left = column().child(card("Save clip").child(button(
            if self.settings.capture.is_some() {
                "Press keys · Esc cancels"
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
            .child(
                card("Clip length")
                    .child(range(c.seconds, 5, MAX_SECONDS, 5, |c, v| c.seconds = v))
                    .child(label(format!("{} s", c.seconds))),
            )
            .child(
                card("Bitrate")
                    .child(range(c.bitrate_mbps, MIN_MBPS, MAX_MBPS, 1, |c, v| {
                        c.bitrate_mbps = v
                    }))
                    .child(label(format!("{} Mbps", c.bitrate_mbps))),
            )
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
            .child(card("Estimated clip size").child(label(estimate_clip_size(c))));
        let mut right = column();
        for (name, ch, vol, set) in [
            (
                "Game audio",
                AudioChannel::Game,
                c.game_volume,
                (|c: &mut Config, v| c.game_volume = v) as fn(&mut Config, u32),
            ),
            (
                "Desktop audio",
                AudioChannel::Desktop,
                c.desktop_volume,
                |c, v| c.desktop_volume = v,
            ),
            ("Microphone", AudioChannel::Mic, c.mic_volume, |c, v| {
                c.mic_volume = v
            }),
        ] {
            right = right.child(
                card(name)
                    .child(range(
                        vol,
                        0,
                        if ch == AudioChannel::Mic { 200 } else { 100 },
                        1,
                        set,
                    ))
                    .child(label(format!("{vol}%")))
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
                    .child(widgets::dropdown(
                        &names,
                        &menu,
                        |s: &mut Self| &mut s.settings.menu,
                        move |s, i| {
                            let id = ids[i].clone();
                            s.enqueue(move |core| core.set_mic_device(&id).map(drop))
                        },
                    ))
                    .child(button("Refresh", Ghost, |s| s.load_mics())),
            )
        }
        let vol = c.sound_volume;
        right = right
            .child(
                card("Save sound")
                    .child(range(vol, 0, 100, 1, |c, v| c.sound_volume = v))
                    .child(label(format!("{vol}%")))
                    .child(button("Test", Ghost, move |s| {
                        s.background(move |core| core.test_sound(Some(vol)), |_, _| {})
                    }))
                    .child(widgets::toggle_switch(
                        c.sound_on_save,
                        true,
                        |s: &mut Self, on| s.commit(move |c| c.sound_on_save = on),
                    )),
            )
            .child(card("Start with Windows").child(widgets::toggle_switch(
                state.autostart,
                true,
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
                    .child(label("Clip folder"))
                    .child(
                        label(c.output_dir.display().to_string())
                            .w(0.)
                            .grow(1.)
                            .min_w(0.)
                            .truncate(),
                    )
                    .child(button("Browse", Secondary, |s| s.pick_folder())),
            );
        let mut version = card(&format!("v{}", state.version));
        if let Some(status) = &self.update {
            version = version.child(match &status.state {
                UpdateState::Available { .. } => button("Apply update", Primary, Self::update_now),
                UpdateState::Checking => label("Checking…"),
                UpdateState::Downloading => label("Downloading…"),
                UpdateState::Ready { .. } => label("Ready"),
                other => row()
                    .center_y()
                    .child(label(match other {
                        UpdateState::Failed { message } => message.as_str(),
                        UpdateState::UpToDate => "Up to date",
                        _ => "Not checked",
                    }))
                    .child(button("Check", Secondary, |s| {
                        s.background(
                            |c| c.check_for_updates(),
                            |s, r| match r {
                                Ok(u) => s.update = Some(u),
                                Err(e) => s.error = Some(e),
                            },
                        )
                    })),
            })
        }
        right = right.child(version.child(button("Quit clip", Danger, |s| {
            s.confirm(ConfirmAction::Quit)
        })));
        col()
            .grow(1.)
            .w_full()
            .scroll(ScrollSpec::default())
            .child(row().gap(10.).px(10.).py(10.).child(left).child(right))
    }
}
