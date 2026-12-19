use crate::{
    modals::ConfirmAction,
    player_view::{rgba, wash, PlayerView},
    shell::{label, ShellView},
    theme::*,
    widgets::{self, Button::*, ButtonSize::Regular},
};
use clip::trim::{decode_filmstrip, DecodedFrame, FilmstripFrame, TimelineMeta};
use rune::{col, el, row, Color as C, El, Key, Phase, Pixels};
use std::{
    cell::Cell,
    path::PathBuf,
    sync::atomic::Ordering,
    thread::JoinHandle,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            KillTimer, SetTimer, WM_CAPTURECHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
            WM_NCDESTROY, WM_TIMER,
        },
    },
};

// Rune invalidates the view even when an on_drag callback returns early.
// Coalesce active timeline moves to at most 60 Hz with a trailing timer flush.
const DRAG_TIMER_ID: usize = 0x5452;
thread_local! {
    static LAST_MOVE: Cell<Option<Instant>> = const { Cell::new(None) };
    static PENDING_MOVE: Cell<Option<(WPARAM, LPARAM)>> = const { Cell::new(None) };
    static TIMER_ARMED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn install_drag_filter(hwnd: HWND) {
    unsafe { let _ = SetWindowSubclass(hwnd, Some(filter_move), 1, 0); }
}

unsafe extern "system" fn filter_move(
    hwnd: HWND, msg: u32, key: WPARAM, pos: LPARAM, id: usize, _: usize,
) -> LRESULT {
    match msg {
        WM_MOUSEMOVE if key.0 & 1 != 0 => {
            if LAST_MOVE.get().is_some_and(|last| last.elapsed() < Duration::from_millis(16)) {
                PENDING_MOVE.set(Some((key, pos)));
                if !TIMER_ARMED.get() {
                    let _ = SetTimer(hwnd, DRAG_TIMER_ID, 16, None);
                    TIMER_ARMED.set(true);
                }
                return LRESULT(0);
            }
            if TIMER_ARMED.replace(false) {
                let _ = KillTimer(hwnd, DRAG_TIMER_ID);
            }
            PENDING_MOVE.set(None);
            LAST_MOVE.set(Some(Instant::now()));
        }
        WM_TIMER if key.0 == DRAG_TIMER_ID => {
            let _ = KillTimer(hwnd, DRAG_TIMER_ID);
            TIMER_ARMED.set(false);
            if let Some((mk, mp)) = PENDING_MOVE.take() {
                LAST_MOVE.set(Some(Instant::now()));
                return DefSubclassProc(hwnd, WM_MOUSEMOVE, mk, mp);
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_CAPTURECHANGED => {
            if TIMER_ARMED.replace(false) {
                let _ = KillTimer(hwnd, DRAG_TIMER_ID);
            }
            PENDING_MOVE.set(None);
            LAST_MOVE.set(None);
        }
        WM_NCDESTROY => {
            if TIMER_ARMED.replace(false) {
                let _ = KillTimer(hwnd, DRAG_TIMER_ID);
            }
            PENDING_MOVE.set(None);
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
    film: Vec<Pixels>,
    preview: Option<JoinHandle<()>>,
    progress: Option<(bool, f32)>,
}
impl Drop for TrimmerView {
    fn drop(&mut self) {
        self.player.stop.store(true, Ordering::Relaxed);
        self.player.wake();
    }
}

fn pixels(f: FilmstripFrame) -> Pixels {
    let frame = DecodedFrame { width: f.width, height: f.height, pts_ms: 0, bgra: f.bgra };
    Pixels::from_rgba(frame.width, frame.height, rgba(frame).bgra)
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
            film: vec![],
            preview: None,
            progress: None,
        };
        let Some(handle) = s.handle.clone() else {
            let result = decode_filmstrip(
                &path,
                12,
                160,
                |meta| {
                    if view.end == 0 {
                        view.end = meta.duration_ms;
                    }
                    view.player.duration = meta.duration_ms;
                    view.meta = Some(meta);
                },
                || false,
            );
            match result {
                Ok(frames) => view.film = frames.into_iter().map(pixels).collect(),
                Err(e) => eprintln!("Filmstrip unavailable: {e}"),
            }
            return view;
        };
        let preview = std::thread::spawn(move || {
            let publish = |f: Box<dyn FnOnce(&mut TrimmerView) + Send>| {
                let stop = stop.clone();
                handle.update(move |s, _| {
                    if !stop.load(Ordering::Relaxed) {
                        if let Some(t) = &mut s.trimmer {
                            f(t);
                        }
                    }
                })
            };
            let result = decode_filmstrip(
                &path,
                12,
                160,
                |meta| {
                    publish(Box::new(move |t| {
                        if t.end == 0 {
                            t.end = meta.duration_ms;
                        }
                        t.player.duration = meta.duration_ms;
                        t.meta = Some(meta);
                        t.player.range(t.start, t.end);
                    }));
                },
                || stop.load(Ordering::Relaxed),
            );
            match result {
                Ok(frames) => {
                    let film: Vec<_> = frames.into_iter().map(pixels).collect();
                    publish(Box::new(move |t| t.film = film));
                }
                Err(e) => {
                    let stop = stop.clone();
                    handle.update(move |s, _| {
                        if !stop.load(Ordering::Relaxed) {
                            s.error = Some(e)
                        }
                    });
                }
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
        let target = if which == -1 {
            self.start = ms.min(self.end.saturating_sub(MIN_MS));
            self.start
        } else if which == 1 {
            self.end = ms.max(self.start + MIN_MS).min(duration);
            self.end
        } else {
            ms.min(duration)
        };
        if self.player.dragging {
            self.player.pin_range(self.start, self.end);
        } else {
            self.player.range(self.start, self.end);
        }
        self.player.seek(target);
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
                    let ms = ((d.x / d.w).clamp(0., 1.) * t.player.duration as f32).round() as u64;
                    t.adjust(d.data as i8, ms)
                }),
        )
    }
    pub fn view(&self, w: f32) -> El {
        let v = &self.player;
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
            .child(v.video(&v.pixels).h(0.).min_h(0.))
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
        );
    }
}
