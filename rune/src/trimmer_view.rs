use crate::{
    modals::ConfirmAction,
    player_view::{clock, rgba, wash, PlayerView},
    shell::{button, label, ShellView},
    theme::*,
    widgets::Button::*,
};
use clip::{
    app::clips::ClipEntry,
    trim::{probe_timeline, stream_previews, DecodedFrame, PreviewSpec, TimelineMeta},
};
use rune::{col, el, row, Color as C, El, Key, Phase, Pixels};
use std::{path::PathBuf, sync::atomic::Ordering, thread::JoinHandle};
const MIN_MS: u64 = 200;

pub struct TrimmerView {
    pub player: PlayerView,
    meta: Option<TimelineMeta>,
    start: u64,
    end: u64,
    scrub: Vec<(u64, Pixels)>,
    film: Vec<Pixels>,
    preview: Option<JoinHandle<()>>,
    progress: Option<f32>,
}
fn pixels(f: DecodedFrame) -> Pixels {
    Pixels::from_rgba(f.width, f.height, rgba(f).bgra)
}
fn stamp(t: u64) -> String {
    format!("{}.{:03}", clock(t), t % 1000)
}
impl TrimmerView {
    pub fn new(s: &ShellView, c: ClipEntry) -> Self {
        let path = PathBuf::from(&c.path);
        let player = PlayerView::new(s, c, true);
        let stop = player.stop.clone();
        let handle = s.handle.clone().unwrap();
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
                let meta = probe_timeline(&path)?;
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                publish(Box::new(move |t| {
                    if t.end == 0 {
                        t.end = meta.duration_ms;
                    }
                    t.player.duration = meta.duration_ms;
                    t.meta = Some(meta);
                    t.player.range(t.start, t.end)
                }));
                let spec = PreviewSpec::scrub(200, 960).with_filmstrip(12, 160);
                let result = stream_previews(&path, spec, |batch| {
                    if stop.load(Ordering::Relaxed) {
                        return false;
                    }
                    let frames: Vec<_> = batch.into_iter().map(|f| (f.pts_ms, pixels(f))).collect();
                    publish(Box::new(move |t| t.scrub.extend(frames)));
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
        Self {
            end: 0,
            player,
            start: 0,
            meta: None,
            scrub: vec![],
            film: vec![],
            preview: Some(preview),
            progress: None,
        }
    }
    pub fn busy(&self) -> bool {
        self.progress.is_some()
    }
    fn adjust(&mut self, which: i8, ms: u64) {
        let Some(meta) = &self.meta else { return };
        let duration = meta.duration_ms;
        self.player.pause();
        self.player.pos = match which {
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
        self.player.range(self.start, self.end);
        if !self.player.dragging {
            self.player.seek(self.player.pos)
        }
    }
    pub fn key(&mut self, k: &Key) -> bool {
        let Some(m) = &self.meta else { return false };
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
        track
            .key("trim-track")
            .drag_threshold(0.)
            .on_drag(move |s: &mut ShellView, d, _| {
                let Some(t) = &mut s.trimmer else { return };
                if t.busy() || t.meta.is_none() {
                    return;
                }
                if d.phase == Phase::Down {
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
            })
    }
    pub fn view(&self, w: f32) -> El {
        let v = &self.player;
        let mut header = row().w_full().h(46.).px(INSET).gap(GAP).center_y();
        if !self.busy() {
            header = header.child(button("Back", Ghost, ShellView::close_media))
        }
        header = header
            .child(label(&v.clip.display_name).truncate_fade())
            .child(el().grow(1.));
        if let Some(m) = &self.meta {
            header = header.child(
                label(format!("{} × {}   {:.2} fps", m.width, m.height, m.fps))
                    .color(C::srgb(MUTED)),
            )
        }
        if let Some(p) = self.progress {
            header = header
                .child(label(format!("Exporting {:.0}%", 100. * p)))
                .child(
                    el().size(120., 4.)
                        .fill(C::srgb(CONTROL))
                        .child(el().size(120. * p, 4.).fill(C::srgb(LIVE))),
                )
        } else if self.meta.is_some() && self.end - self.start >= MIN_MS {
            header = header
                .child(button("Save copy", Primary, |s| s.export_trim(false)))
                .child(button("Replace original", Secondary, |s| {
                    s.confirm(ConfirmAction::ReplaceOriginal(|s| s.export_trim(true)))
                }))
        }
        let p = if v.dragging {
            self.scrub
                .iter()
                .min_by_key(|(t, _)| t.abs_diff(v.pos))
                .map(|(_, p)| p)
                .unwrap_or(&v.pixels)
        } else {
            &v.pixels
        };
        let mut footer = row().w_full().h(58.).px(INSET).gap(GAP).center_y();
        if !self.busy() {
            footer = footer.child(v.controls())
        }
        col()
            .w_full()
            .grow(1.)
            .child(header)
            .child(v.video(p))
            .child(self.timeline(w))
            .child(
                footer
                    .child(label(stamp(v.pos)))
                    .child(el().grow(1.))
                    .child(label(format!(
                        "In {}    Out {}    Length {}",
                        stamp(self.start),
                        stamp(self.end),
                        stamp(self.end - self.start)
                    ))),
            )
    }
}
impl ShellView {
    fn export_trim(&mut self, replace: bool) {
        let Some(t) = &mut self.trimmer else { return };
        if t.busy() || t.meta.is_none() || t.end - t.start < MIN_MS {
            return;
        }
        let (start, end) = (t.start, t.end);
        let c = t.player.clip.clone();
        let path = c.path.clone();
        t.progress = Some(0.);
        let threads = [t.player.shutdown(), t.preview.take()];
        let handle = self.handle.clone().unwrap();
        self.background(
            move |core| {
                for thread in threads.into_iter().flatten() {
                    let _ = thread.join();
                }
                core.trim_clip(&path, start, end, replace, move |p| {
                    handle.update(move |s, _| {
                        if let Some(t) = &mut s.trimmer {
                            t.progress = Some(p.clamp(0., 1.))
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
