use crate::{
    modals::ConfirmAction,
    player_view::{rgba, wash, PlayerView},
    shell::{label, ShellView},
    theme::*,
    widgets::{self, Button::*, ButtonSize::Regular},
};
use clip::{
    trim::{stream_previews_paced, stream_previews_with_meta, DecodedFrame, PreviewSpec, TimelineMeta},
};
use rune::{col, el, row, Color as C, El, Key, Phase, Pixels};
use std::{path::PathBuf, sync::{atomic::{AtomicBool, Ordering}, Arc}, thread::JoinHandle};
use std::{cell::Cell, time::{Duration, Instant}};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{WM_CAPTURECHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY},
    },
};

// Rune invalidates the view even when an on_drag callback returns early.
// Filter only active timeline moves on the window thread, before dispatch.
thread_local! {
    static LAST_MOVE: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub(crate) fn install_drag_filter(hwnd: HWND) {
    unsafe { let _ = SetWindowSubclass(hwnd, Some(filter_move), 1, 0); }
}

unsafe extern "system" fn filter_move(
    hwnd: HWND, msg: u32, key: WPARAM, pos: LPARAM, id: usize, _: usize,
) -> LRESULT {
    match msg {
        WM_MOUSEMOVE if key.0 & 1 != 0 => {
            if let Some(last) = LAST_MOVE.get() {
                if last.elapsed() < Duration::from_millis(16) {
                    return LRESULT(0);
                }
                LAST_MOVE.set(Some(Instant::now()));
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_CAPTURECHANGED => LAST_MOVE.set(None),
        WM_NCDESTROY => {
            LAST_MOVE.set(None);
            let _ = RemoveWindowSubclass(hwnd, Some(filter_move), id);
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, key, pos)
}

const MIN_MS: u64 = 200;

pub struct TrimmerView {
    pub player: PlayerView,
    meta: Option<TimelineMeta>,
    start: u64,
    end: u64,
    scrub: Vec<Pixels>,
    samples: usize,
    preview_index: Option<usize>,
    film: Vec<Pixels>,
    preview: Option<JoinHandle<()>>,
    dragging: Arc<AtomicBool>,
    progress: Option<(bool, f32)>,
}
impl Drop for TrimmerView {
    fn drop(&mut self) {
        self.player.stop.store(true, Ordering::Relaxed);
    }
}

fn pixels(f: DecodedFrame) -> Pixels {
    Pixels::from_rgba(f.width, f.height, rgba(f).bgra)
}
fn stamp(t: u64) -> String {
    format!("{}:{:02}.{:03}", t / 60000, t / 1000 % 60, t % 1000)
}
impl TrimmerView {
    pub fn new(s: &ShellView, player: PlayerView) -> Self {
        let path = PathBuf::from(&player.clip.path);
        let stop = player.stop.clone();
        let mut view = Self {
            end: 0,
            player,
            start: 0,
            meta: None,
            scrub: vec![],
            samples: 0,
            preview_index: None,
            film: vec![],
            preview: None,
            dragging: Arc::default(),
            progress: None,
        };
        let Some(handle) = s.handle.clone() else {
            let spec = PreviewSpec::scrub(12, 160);
            if let Err(e) = stream_previews_with_meta(
                &path,
                spec,
                |meta| {
                    view.end = meta.duration_ms;
                    view.meta = Some(meta);
                },
                |batch| {
                    view.film.extend(batch.into_iter().map(pixels));
                    true
                },
            ) {
                eprintln!("Filmstrip unavailable: {e}");
            }
            return view;
        };
        let dragging = view.dragging.clone();
        let preview = std::thread::spawn(move || {
            let publish = |f: Box<dyn FnOnce(&mut TrimmerView) + Send>| {
                let stop = stop.clone();
                handle.update(move |s, _| {
                    if !stop.load(Ordering::Relaxed) {
                        if let Some(t) = &mut s.trimmer {
                            f(t)
                        }
                    }
                })
            };
            let load = || -> Result<(), String> {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                // The standard 16:9 video fits the 410px editor well at 730x410
                // after even rounding. SurfaceFit handles other aspect ratios.
                let spec = PreviewSpec::scrub(64, 730).with_filmstrip(12, 160);
                let on_meta = |meta: TimelineMeta| publish(Box::new(move |t| {
                    if t.end == 0 {
                        t.end = meta.duration_ms;
                    }
                    t.samples = spec.samples(meta.duration_ms, meta.width, meta.height);
                    t.player.duration = meta.duration_ms;
                    t.meta = Some(meta);
                    t.player.range(t.start, t.end)
                }));
                // Keep filling the cache during a cold drag, but spread the
                // decoder work across frames. Release restores full speed.
                let before_target = || {
                    if dragging.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(32));
                    }
                    !stop.load(Ordering::Relaxed)
                };
                let result = stream_previews_paced(&path, spec, on_meta, before_target, |batch| {
                    if stop.load(Ordering::Relaxed) {
                        return false;
                    }
                    let frames: Vec<_> = batch.into_iter().map(pixels).collect();
                    publish(Box::new(move |t| {
                        t.scrub.extend(frames);
                        if t.player.dragging {
                            t.select_preview();
                        }
                    }));
                    true
                })?;
                let film = result
                    .filmstrip
                    .into_iter()
                    .map(|f| {
                        pixels(DecodedFrame {
                            width: f.width,
                            height: f.height,
                            bgra: f.bgra,
                            pts_ms: 0,
                        })
                    })
                    .collect();
                publish(Box::new(move |t| t.film = film));
                Ok(())
            };
            if let Err(e) = load() {
                handle.update(move |s, _| {
                    if !stop.load(Ordering::Relaxed) {
                        s.error = Some(e)
                    }
                })
            }
        });
        view.preview = Some(preview);
        view
    }
    pub fn busy(&self) -> bool {
        self.progress.is_some()
    }
    fn adjust(&mut self, which: i8, ms: u64) {
        let Some(meta) = &self.meta else { return };
        let duration = meta.duration_ms;
        self.player.pause();
        let target = match which {
            -1 => {
                self.start = ms.min(self.end.saturating_sub(MIN_MS));
                self.start
            }
            1 => {
                self.end = ms.max(self.start + MIN_MS).min(duration);
                self.end
            }
            _ => ms.min(duration),
        };
        if self.player.dragging {
            self.player.pos = target;
            self.select_preview();
        } else {
            // Keep the displayed sample until this generation's exact frame arrives.
            self.player.range(self.start, self.end);
            self.player.seek(target);
        }
    }
    fn select_preview(&mut self) {
        // Samples are centered in equal-duration bins. Use the full planned
        // count so incoming batches never rescale the timeline under the cursor.
        let bin = self.player.pos * self.samples as u64 / self.player.duration.max(1);
        self.preview_index = self.scrub.len().checked_sub(1).map(|last| last.min(bin as usize));
    }
    pub fn key(&mut self, k: &Key) -> bool {
        let Some(m) = &self.meta else { return false };
        if self.player.dragging {
            return false;
        }
        let pos = self.player.pos;
        match k {
            Key::Text(x) if x.eq_ignore_ascii_case("i") => self.adjust(-1, pos),
            Key::Text(x) if x.eq_ignore_ascii_case("o") => self.adjust(1, pos),
            Key::Left | Key::Right => {
                let fps = m.fps.max(1.) as f64;
                let index =
                    (pos as f64 * fps / 1000.).round() + if *k == Key::Left { -1. } else { 1. };
                self.adjust(0, (index * 1000. / fps).round() as u64)
            }
            _ => return false,
        }
        self.preview_index = None;
        true
    }
    fn timeline(&self, w: f32) -> El {
        let x = |ms: u64| w * ms as f32 / self.player.duration.max(1) as f32;
        let (a, b) = (
            x(self.start),
            if self.meta.is_none() { w } else { x(self.end) },
        );
        let mut track = row().size(w, 46.).fill(C::srgb(CONTROL));
        for p in &self.film {
            track = track.child(el().size(w / self.film.len() as f32, 46.).pixels(p))
        }
        for (left, width, color) in [
            (0., a, wash(TRACK_DIM)),
            (b, w - b, wash(TRACK_DIM)),
            ((a - 4.).max(0.), 8., C::srgb(ACCENT)),
            ((b - 4.).min(w - 8.).max(0.), 8., C::srgb(ACCENT)),
            (x(self.player.pos).min(w - 2.), 2., C::srgb(LIVE)),
        ] {
            track = track.child(el().absolute(left, 0.).size(width.max(0.), 46.).fill(color))
        }
        let mut labels = el().size(w, 20.);
        if self.meta.is_some() {
            let left = a.min((w - 132.).max(0.));
            let right = (b - 66.).max(left + 66.);
            for (x, ms) in [(left, self.start), (right, self.end)] {
                labels = labels.child(label(stamp(ms)).absolute(x, 0.).color(C::srgb(MUTED)));
            }
        }
        col().w_full().child(labels).child(
            track
                .key("trim-track")
                .cursor(rune::Cursor::Pointer)
                .drag_threshold(0.)
                .on_drag(move |s: &mut ShellView, d, _| {
                    let Some(t) = &mut s.trimmer else { return };
                    if t.busy() || t.meta.is_none() {
                        return;
                    }
                    if d.phase == Phase::Down {
                        LAST_MOVE.set(Some(Instant::now()));
                        let da = (d.x - a).abs();
                        let db = (d.x - b).abs();
                        d.data = if da.min(db) > 9. {
                            0.
                        } else if da < db {
                            -1.
                        } else {
                            1.
                        };
                    }
                    t.player.dragging = d.phase != Phase::Up;
                    t.dragging.store(t.player.dragging, Ordering::Relaxed);
                    let ms = ((d.x / d.w).clamp(0., 1.) * t.player.duration as f32).round() as u64;
                    t.adjust(d.data as i8, ms)
                }),
        )
    }
    pub fn view(&self, w: f32) -> El {
        let v = &self.player;
        let frame = if v.dragging || v.seeking {
            self.preview_index.and_then(|i| self.scrub.get(i)).unwrap_or(&v.pixels)
        } else {
            &v.pixels
        };
        let mut header = row().w_full().h(46.).px(INSET).gap(GAP).center_y();
        if !self.busy() {
            header = header.child(PlayerView::back_button())
        }
        header = header
            .child(label(&v.clip.display_name).truncate_fade())
            .child(el().grow(1.));
        let meta = self.meta.as_ref().map_or_else(
            || "Reading clip…".to_string(),
            |m| {
                let mut info = format!("{}×{}", m.width, m.height);
                if m.fps.is_finite() && m.fps > 0. {
                    info.push_str(&format!(" · {:.0} fps", m.fps.round()));
                }
                info.push_str(&format!(" · {}", stamp(m.duration_ms)));
                if !m.has_audio {
                    info.push_str(" · no audio");
                }
                info
            },
        );
        header = header.child(label(meta).color(C::srgb(MUTED)));
        let mut footer = row().w_full().h(58.).px(INSET).gap(GAP).center_y();
        if let Some((replace, p)) = self.progress {
            let operation = if replace {
                "Replacing original…"
            } else {
                "Saving copy…"
            };
            footer = footer
                .child(label(format!("{operation} {:.0}%", p * 100.)))
                .child(
                    el().size((w - 240.).max(1.), 4.)
                        .fill(C::srgb(CONTROL))
                        .child(el().size((w - 240.).max(1.) * p, 4.).fill(C::srgb(LIVE))),
                );
        } else {
            let disabled = self.meta.is_none() || self.end.saturating_sub(self.start) < MIN_MS;
            footer = footer
                .child(v.controls())
                .child(label(stamp(v.pos)))
                .child(el().grow(1.))
                .child(
                    label(format!(
                        "Length {}",
                        stamp(self.end.saturating_sub(self.start))
                    ))
                    .truncate(),
                )
                .child(widgets::sized_button(
                    "Save as copy",
                    Secondary,
                    Regular,
                    disabled,
                    |s: &mut ShellView| s.export_trim(false),
                ))
                .child(widgets::sized_button(
                    "Save",
                    Primary,
                    Regular,
                    disabled,
                    |s: &mut ShellView| {
                        s.confirm(ConfirmAction::ReplaceOriginal(|s| s.export_trim(true)))
                    },
                ));
        }
        col()
            .w_full()
            .grow(1.)
            .child(header)
            .child(v.video(frame).h(0.).min_h(0.))
            .child(self.timeline(w))
            .child(footer)
    }
}
impl ShellView {
    fn export_trim(&mut self, replace: bool) {
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let Some(t) = &mut self.trimmer else { return };
        if t.busy() || t.meta.is_none() || t.end - t.start < MIN_MS {
            return;
        }
        let (start, end) = (t.start, t.end);
        let c = t.player.clip.clone();
        let path = c.path.clone();
        t.progress = Some((replace, 0.));
        let threads = [t.player.shutdown(), t.preview.take()];

        self.clip_job(
            move |core| {
                for thread in threads.into_iter().flatten() {
                    let _ = thread.join();
                }
                core.trim_clip(&path, start, end, replace, move |p| {
                    handle.update(move |s, _| {
                        if let Some(t) = &mut s.trimmer {
                            t.progress = Some((replace, p.clamp(0., 1.)))
                        }
                    })
                })
            },
            move |s, r| {
                s.trimmer = None;
                match r {
                    Ok(_) => s.refresh(),
                    Err(e) => {
                        s.error = Some(e);
                        s.open_trim(c);
                        if let Some(t) = &mut s.trimmer {
                            t.start = start;
                            t.end = end;
                        }
                    }
                }
            },
        )
    }
}
