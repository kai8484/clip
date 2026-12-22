use crate::{
    media::{bar, bar_width, content_width, media_card, BUTTON_H, TIMELINE_H},
    modals::ConfirmAction,
    player_view::{wash, PlayerView},
    shell::{label, ShellView},
    theme::*,
    widgets::{self, Button::*, ButtonSize::Regular},
};
use clip::trim::{decode_filmstrip_rgba_parallel, TimelineMeta, FILMSTRIP_CELLS, FILMSTRIP_WIDTH};
use rune::{col, el, row, Color as C, El, Key, Phase, Pixels};
use std::{
    path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering}, Arc},
};

const MIN_MS: u64 = 200;

pub struct TrimmerView {
    pub player: PlayerView,
    meta: Option<TimelineMeta>,
    start: u64,
    end: u64,
    filmstrip_thread: Option<std::thread::JoinHandle<()>>,
    filmstrip_stop: Arc<AtomicBool>,
    film: Vec<Option<Pixels>>,
    progress: Option<(bool, f32)>,
}
impl Drop for TrimmerView {
    fn drop(&mut self) {
        self.filmstrip_stop.store(true, Ordering::Relaxed);
        self.player.stop.store(true, Ordering::Relaxed);
        self.player.wake();
    }
}

fn filmstrip_pixels(frames: Vec<Option<clip::trim::FilmstripRgbaCell>>) -> Vec<Option<Pixels>> {
    let mut shared: Vec<(Arc<[u8]>, Pixels)> = Vec::new();
    frames.into_iter().map(|cell| {
        let cell = cell?;
        for (data, pixels) in &shared {
            if Arc::ptr_eq(data, &cell.rgba) {
                return Some(pixels.clone());
            }
        }
        let pixels = Pixels::from_rgba(1, 1, vec![0; 4]);
        shared.push((cell.rgba.clone(), pixels.clone()));
        pixels.set_shared(cell.width, cell.height, cell.rgba);
        Some(pixels)
    }).collect()
}

fn stamp(t: u64) -> String {
    format!("{}:{:02}.{:03}", t / 60000, t / 1000 % 60, t % 1000)
}
impl TrimmerView {
    pub(crate) fn apply_meta(&mut self, meta: TimelineMeta) {
        if self.end == 0 {
            self.end = meta.duration_ms;
        }
        self.player.duration = meta.duration_ms;
        self.meta = Some(meta);
        self.player.range(self.start, self.end);
    }
    pub fn new(s: &mut ShellView, player: PlayerView) -> Self {
        let path = PathBuf::from(&player.clip.path);
        let mut view = Self {
            end: 0,
            player,
            start: 0,
            meta: None,
            filmstrip_thread: None,
            filmstrip_stop: Arc::default(),
            film: vec![None; FILMSTRIP_CELLS],
            progress: None,
        };
        if let Some(meta) = view.player.meta.clone() {
            view.apply_meta(meta);
        }
        if let Some(cells) = s.cached_filmstrip(&view.player.clip) {
            view.film = cells;
            return view;
        }
        if let Some(pack) = view.player.scrub_pack() {
            let cells = filmstrip_pixels(pack.decode_filmstrip_cells(FILMSTRIP_CELLS, FILMSTRIP_WIDTH));
            view.film = cells.clone();
            s.cache_filmstrip(ShellView::clip_cache_key(&view.player.clip), cells);
            return view;
        }
        let known_duration = view.meta.as_ref().map(|m| m.duration_ms);
        let film_stop = view.filmstrip_stop.clone();
        let decode = move || {
            let (meta, frames) = decode_filmstrip_rgba_parallel(
                &path, FILMSTRIP_CELLS, FILMSTRIP_WIDTH, known_duration,
                move || film_stop.load(Ordering::Relaxed),
            )?;
            let cells = filmstrip_pixels(frames);
            Ok::<_, String>((meta, cells))
        };
        if let Some(handle) = s.handle.clone() {
            let cache_key = ShellView::clip_cache_key(&view.player.clip);
            let stop = view.filmstrip_stop.clone();
            view.filmstrip_thread = Some(std::thread::spawn(move || match decode() {
                Ok((meta, cells)) => handle.update(move |s, _| {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let Some(t) = s.media.trimmer_mut() else { return };
                    if t.meta.is_none() {
                        if let Some(meta) = meta {
                            t.apply_meta(meta);
                        }
                    }
                    t.film = cells.clone();
                    if cells.iter().all(Option::is_some) {
                        s.cache_filmstrip(cache_key, cells);
                    }
                }),
                Err(e) => clip::log::log(&format!("filmstrip: {e}")),
            }));
        } else {
            match decode() {
                Ok((meta, cells)) => {
                    if let Some(meta) = meta {
                        view.apply_meta(meta);
                    }
                    view.film = cells;
                }
                Err(e) => eprintln!("Filmstrip unavailable: {e}"),
            }
        }
        view
    }
    pub fn busy(&self) -> bool {
        self.progress.is_some()
    }
    fn adjust(&mut self, which: i8, ms: u64) {
        self.adjust_scrub(which, ms, false);
    }
    fn adjust_scrub(&mut self, which: i8, ms: u64, released: bool) {
        let Some(meta) = &self.meta else { return };
        let duration = meta.duration_ms;
        let old_range = (self.start, self.end);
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
        if released {
            self.player.range(self.start, self.end);
            self.player.end_scrub(target);
            return;
        }
        if self.player.dragging {
            if old_range != (self.start, self.end) {
                self.player.pin_range(self.start, self.end);
            }
        } else {
            self.player.range(self.start, self.end);
        }
        self.player.scrub_to(target);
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
    fn timeline(&self, area_w: f32) -> El {
        // The track spans the card like the video above it; drive every timeline position and the
        // drag coordinate mapping from this exact width so markers stay under the pointer.
        let track_w = content_width(area_w);
        let x = |ms: u64| track_w * ms as f32 / self.player.duration.max(1) as f32;
        let (a, b) = (
            x(self.start),
            if self.meta.is_none() { track_w } else { x(self.end) },
        );
        let mut track = row().size(track_w, TIMELINE_H).fill(C::srgb(CONTROL));
        let cell_w = track_w / self.film.len().max(1) as f32;
        for slot in &self.film {
            track = track.child(match slot {
                Some(p) => el().size(cell_w, TIMELINE_H).pixels(p),
                None => el().size(cell_w, TIMELINE_H),
            });
        }
        for (left, width, color) in [
            (0., a, wash(TRACK_DIM)),
            (b, track_w - b, wash(TRACK_DIM)),
            ((a - 4.).max(0.), 8., C::srgb(ACCENT)),
            ((b - 4.).min(track_w - 8.).max(0.), 8., C::srgb(ACCENT)),
            (x(self.player.pos).min(track_w - 2.), 2., C::srgb(LIVE)),
        ] {
            track = track.child(el().absolute(left, 0.).size(width.max(0.), TIMELINE_H).fill(color))
        }
        col().w_full().child(
            track
                .key("trim-track")
                .cursor(rune::Cursor::Pointer)
                .drag_threshold(0.)
                .on_drag(move |s: &mut ShellView, d, _| {
                    let Some(t) = s.media.trimmer_mut() else { return };
                    if t.busy() || t.meta.is_none() {
                        return;
                    }
                    if d.phase == Phase::Down {
                        t.player.begin_scrub(false);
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
                    let ms =
                        ((d.x / track_w).clamp(0., 1.) * t.player.duration as f32).round() as u64;
                    t.adjust_scrub(d.data as i8, ms, d.phase == Phase::Up)
                }),
        )
    }
    pub fn view(&self, area_w: f32, area_h: f32) -> El {
        let v = &self.player;
        let mut header = bar();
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
        let mut footer = bar();
        if let Some((replace, p)) = self.progress {
            let operation = if replace {
                "Replacing original…"
            } else {
                "Saving copy…"
            };
            footer = footer
                .child(label(format!("{operation} {:.0}%", p * 100.)))
                .child(
                    el().size((bar_width(area_w) - 216.).max(1.), 4.)
                        .fill(C::srgb(CONTROL))
                        .child(el().size((bar_width(area_w) - 216.).max(1.) * p, 4.).fill(C::srgb(LIVE))),
                );
        } else {
            let disabled = self.meta.is_none() || self.end.saturating_sub(self.start) < MIN_MS;
            footer = footer
                .child(v.controls())
                .child(label(stamp(v.pos)))
                .child(el().grow(1.))
                .child(widgets::sized_button(
                    "Save as copy",
                    Secondary,
                    Regular,
                    disabled,
                    |s: &mut ShellView| s.export_trim(false),
                ).h(BUTTON_H))
                .child(widgets::sized_button(
                    "Save",
                    Primary,
                    Regular,
                    disabled,
                    |s: &mut ShellView| {
                        s.confirm(ConfirmAction::ReplaceOriginal(|s| s.export_trim(true)))
                    },
                ).h(BUTTON_H));
        }
        let video = v.video(&v.pixels);
        media_card("trimmer-card", (area_w, area_h), header, video, self.timeline(area_w), footer)
    }
}
impl ShellView {
    fn export_trim(&mut self, replace: bool) {
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let Some(t) = self.media.trimmer_mut() else { return };
        if t.busy() || t.meta.is_none() || t.end - t.start < MIN_MS {
            return;
        }
        let (start, end) = (t.start, t.end);
        let c = t.player.clip.clone();
        let path = c.path.clone();
        t.filmstrip_stop.store(true, Ordering::Relaxed);
        t.progress = Some((replace, 0.));
        let threads = [t.player.shutdown(), t.filmstrip_thread.take()];

        let scrub_builder = self.scrub_builder.clone();
        self.clip_job(
            move |core| {
                for thread in threads.into_iter().flatten() {
                    let _ = thread.join();
                }
                let _pause = scrub_builder.map(crate::shell::ScrubPause::new);
                core.trim_clip(&path, start, end, replace, move |p| {
                    handle.update(move |s, _| {
                        if let Some(t) = s.media.trimmer_mut() {
                            t.progress = Some((replace, p.clamp(0., 1.)))
                        }
                    })
                })
            },
            move |s, r| {
                if let Some(t) = s.media.trimmer_mut() {
                    t.progress = None;
                }
                s.close_media();
                match r {
                    Ok(_) => s.refresh(),
                    Err(e) => {
                        s.error = Some(e);
                        s.open_trim(c);
                        if let Some(t) = s.media.trimmer_mut() {
                            t.start = start;
                            t.end = end;
                        }
                    }
                }
            },
        );
    }
}
