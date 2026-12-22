use crate::{
    icons::Icon,
    media::{bar, bar_width, media_card, BUTTON_H},
    shell::{label, ShellView},
    theme::*,
    widgets,
};
use clip::{
    app::clips::ClipEntry,
    trim::{ClipPlayerReader, TimelineMeta},
};
use rune::{col, el, row, Color as C, El, Key, Pixels};
use std::{
    cell::Cell,
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Sender},
        Arc, Condvar, Mutex,
    },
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

mod engine;
use engine::{
    rgba, run_player, FrameCache, Output, PlaybackCommand, SeekCondvar, SeekSlot, PLAYER_WIDTH,
    SCRUB_PACK_REFINE_TOLERANCE_MS,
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

pub(crate) fn reset_drag_throttle() {
    LAST_MOVE.set(Some(Instant::now()));
}

/// Video slot that shows a 16:9 frame at one texel per pixel (100% display scale). Decoded frames
/// have even heights. Rune's CPU painter copies unscaled images row by row, but filters any other
/// size per pixel in floating point, which costs over half a core while scrubbing.
pub(crate) const VIDEO_SLOT: (f32, f32) =
    (PLAYER_WIDTH as f32, (PLAYER_WIDTH * 9 / 16 / 2 * 2) as f32);
const VOLUME_TRAVEL: f32 = 80.;
const VOLUME_DOT: f32 = 10.;
const VOLUME_TRACK: f32 = 2.;
const VOLUME_PAD: f32 = 9.;
const VOLUME_GAP: f32 = 4.;

/// About 1.2 MB each. A miss only costs one JPEG decode.
const SCRUB_RGBA_CACHE_CAP: usize = 24;

struct ScrubRgbaLru {
    slots: Vec<Option<(u64, u32, u32, Arc<[u8]>)>>,
    order: VecDeque<usize>,
    count: usize,
    cap: usize,
}

impl Default for ScrubRgbaLru {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            order: VecDeque::with_capacity(SCRUB_RGBA_CACHE_CAP),
            count: 0,
            cap: SCRUB_RGBA_CACHE_CAP,
        }
    }
}

impl ScrubRgbaLru {
    fn reset(&mut self, frame_count: usize) {
        self.order.clear();
        self.count = 0;
        self.slots = vec![None; frame_count];
    }

    fn get(&mut self, index: usize) -> Option<(u64, u32, u32, Arc<[u8]>)> {
        self.slots.get(index)?.as_ref().cloned()
    }

    fn insert(&mut self, index: usize, pts_ms: u64, w: u32, h: u32, rgba: Arc<[u8]>) {
        if index >= self.slots.len() {
            self.slots.resize(index + 1, None);
        }
        let frame = Some((pts_ms, w, h, rgba));
        if self.slots[index].is_some() {
            self.slots[index] = frame;
            return;
        }
        while self.count >= self.cap {
            let old = self.order.pop_front().unwrap();
            self.slots[old] = None;
            self.count -= 1;
        }
        self.slots[index] = frame;
        self.order.push_back(index);
        self.count += 1;
    }
}

pub struct PlayerView {
    scrub_pack: Option<Arc<clip::scrub_cache::ScrubPack>>,
    scrub_lru: ScrubRgbaLru,
    pub meta: Option<TimelineMeta>,
    cache: Arc<Mutex<FrameCache>>,
    displayed_pts_ms: Option<u64>,
    resume_after_scrub: bool,
    pub clip: ClipEntry,
    pub duration: u64,
    pub pos: u64,
    opening: bool,
    pub pixels: Pixels,
    generation: u64,
    displayed_gen: u64,
    last_requested_ms: Option<u64>,
    pub seeking: bool,
    pub dragging: bool,
    dragging_flag: Arc<AtomicBool>,
    playing: bool,
    volume: f32,
    muted: bool,
    popover: bool,
    pub error: Option<String>,
    tx: Sender<PlaybackCommand>,
    pub stop: Arc<AtomicBool>,
    editor: Arc<AtomicBool>,
    seek_slot: SeekCondvar,
    latest_gen: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}
impl Drop for PlayerView {
    fn drop(&mut self) {
        self.shutdown();
    }
}
impl PlayerView {
    pub(crate) fn scrub_pack(&self) -> Option<Arc<clip::scrub_cache::ScrubPack>> {
        self.scrub_pack.clone()
    }

    fn decode_scrub_frame(&mut self, target_ms: u64) -> Option<(u64, u32, u32, Arc<[u8]>)> {
        let index = self.scrub_pack.as_ref()?.nearest_index(target_ms)?;
        self.decode_scrub_index(index)
    }

    fn decode_scrub_index(&mut self, index: usize) -> Option<(u64, u32, u32, Arc<[u8]>)> {
        if let Some(hit) = self.scrub_lru.get(index) {
            return Some(hit);
        }
        let (pts, w, h, data) = self.scrub_pack.as_ref()?.decode_rgba(index).ok()?;
        let rgba: Arc<[u8]> = data.into();
        self.scrub_lru.insert(index, pts, w, h, rgba.clone());
        Some((pts, w, h, rgba))
    }

    pub(crate) fn set_scrub_pack(&mut self, pack: Arc<clip::scrub_cache::ScrubPack>) {
        self.scrub_lru.reset(pack.frame_count());
        self.scrub_pack = Some(pack);
        if self.opening && self.displayed_pts_ms.is_none() {
            if let Some((pts, w, h, rgba)) = self.decode_scrub_index(0) {
                self.pixels.set_shared(w, h, rgba);
                self.displayed_pts_ms = Some(pts);
                self.opening = false;
            }
        }
    }

    pub fn new(s: &ShellView, clip: ClipEntry, editor: bool) -> Self {
        let (volume, muted) = s
            .core
            .as_ref()
            .map_or((1., true), |core| core.player_audio());
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let latest_gen = Arc::new(AtomicU64::new(0));
        let scrub_pack = clip::scrub_cache::ScrubPack::load(Path::new(&clip.path)).map(Arc::new);
        let duration = scrub_pack.as_ref().map(|p| p.duration_ms).filter(|&ms| ms > 0)
            .or(clip.duration_ms).unwrap_or(0);
        let seek_slot: SeekCondvar = Arc::new((
            Mutex::new(SeekSlot {
                desired: None,
                latest_gen: 0,
                pinned: (0, duration),
                cmd_pending: false,
                synced_playhead_ms: None,
                pending_refine: None,
                refine_armed: false,
            }),
            Condvar::new(),
        ));
        let editor_flag = Arc::new(AtomicBool::new(editor));
        let mut v = Self {
            meta: scrub_pack.as_ref().map(|p| {
                let mut m = p.timeline_meta();
                if let (Some(w), Some(h)) = (clip.width, clip.height) {
                    (m.width, m.height) = (w, h);
                }
                m
            }),
            scrub_pack: scrub_pack.clone(),
            scrub_lru: ScrubRgbaLru::default(),
            cache: Arc::new(Mutex::new(FrameCache::new())),
            displayed_pts_ms: None,
            resume_after_scrub: false,
            duration,
            clip,
            pos: 0,
            opening: true,
            pixels: Pixels::from_rgba(1, 1, vec![0; 4]),
            generation: 0,
            displayed_gen: 0,
            last_requested_ms: None,
            seeking: false,
            dragging: false,
            dragging_flag: Arc::new(AtomicBool::new(false)),
            playing: false,
            volume,
            muted,
            popover: false,
            error: None,
            tx,
            stop: stop.clone(),
            editor: editor_flag.clone(),
            seek_slot: seek_slot.clone(),
            latest_gen: latest_gen.clone(),
            thread: None,
        };
        let Some(handle) = s.handle.clone() else {
            v.opening = false;
            match ClipPlayerReader::poster_scaled(Path::new(&v.clip.path), PLAYER_WIDTH) {
                Ok((duration, frame)) => {
                    v.duration = duration;
                    v.pixels = Pixels::from_rgba(frame.width, frame.height, rgba(frame).bgra)
                }
                Err(e) => v.error = Some(e),
            }
            return v;
        };
        if let Some(pack) = scrub_pack {
            v.set_scrub_pack(pack);
            if let Some(builder) = &s.scrub_builder {
                builder.set_modal_active(true, None);
            }
        } else if let Some(builder) = &s.scrub_builder {
            let path = v.clip.path.clone();
            let handle = handle.clone();
            builder.set_modal_active(true, Some((PathBuf::from(&path), Box::new(move |pack| {
                handle.update(move |s, _| {
                    if let Some(v) = s.media.player_mut().filter(|v| v.clip.path == path) {
                        v.set_scrub_pack(pack);
                    }
                });
            }))));
        }
        let output = Output {
            dragging: v.dragging_flag.clone(),
            cache: v.cache.clone(),
            handle,
            editor: editor_flag,
            stop: stop.clone(),
            seek: seek_slot,
            latest_gen: latest_gen.clone(),
            spare: Default::default(),
            latest: Default::default(),
        };
        let path = v.clip.path.clone();
        let thread =
            std::thread::spawn(move || run_player(Path::new(&path), &rx, &output, &output.stop));
        v.thread = Some(thread);
        v.playing = !editor;
        v.audio();
        if !editor {
            v.send(PlaybackCommand::Play)
        }
        v
    }
    pub fn shutdown(&mut self) -> Option<JoinHandle<()>> {
        self.dragging_flag.store(false, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
        self.wake();
        self.send(PlaybackCommand::Stop);
        self.playing = false;
        self.thread.take()
    }
    pub fn enter_editor(&mut self) {
        self.editor.store(true, Ordering::Relaxed);
        self.pause();
        self.last_requested_ms = None;
        self.seek(0);
    }
    pub fn wake(&self) {
        if let Ok(mut slot) = self.seek_slot.0.lock() {
            slot.cmd_pending = true;
            self.seek_slot.1.notify_all();
        }
    }
    fn send(&self, c: PlaybackCommand) {
        let _ = self.tx.send(c);
        if let Ok(mut slot) = self.seek_slot.0.lock() {
            slot.cmd_pending = true;
            self.seek_slot.1.notify_one();
        }
    }
    fn audio(&self) {
        self.send(PlaybackCommand::SetVolume(self.volume));
        self.send(PlaybackCommand::SetMuted(self.muted))
    }
    pub fn range(&self, a: u64, b: u64) {
        self.pin_range(a, b);
        self.send(PlaybackCommand::SetRange(a, b))
    }
    pub(crate) fn pin_range(&self, a: u64, b: u64) {
        if let Ok(mut slot) = self.seek_slot.0.lock() {
            slot.pinned = (a, b);
        }
    }
    pub fn seek(&mut self, t: u64) {
        let target = t.min(self.duration);
        if self.last_requested_ms == Some(target) {
            return;
        }
        self.last_requested_ms = Some(target);
        self.pos = target;
        self.generation = self.generation.wrapping_add(1);
        self.latest_gen.store(self.generation, Ordering::Relaxed);
        let exact = self.cache.lock().unwrap().lookup(target);
        let preview = exact.is_none();
        let mut refine = false;
        let hit = exact.or_else(|| {
            if let Some(frame) = self.decode_scrub_frame(target) {
                refine = frame.0.abs_diff(target) > SCRUB_PACK_REFINE_TOLERANCE_MS;
                Some(frame)
            } else {
                None
            }
        });
        let mut slot = self.seek_slot.0.lock().unwrap();
        slot.latest_gen = self.generation;
        slot.pending_refine = None;
        if !self.dragging || hit.is_some() {
            self.displayed_gen = self.generation;
        }
        if let Some((pts, width, height, rgba)) = hit {
            if self.displayed_pts_ms != Some(pts) {
                self.pixels.set_shared(width, height, rgba);
                self.displayed_pts_ms = Some(pts);
            }
            if preview && !self.dragging {
                self.seeking = true;
                slot.desired = Some((target, self.generation));
                slot.synced_playhead_ms = None;
                self.seek_slot.1.notify_one();
                return;
            }
            self.seeking = false;
            self.opening = false;
            slot.desired = None;
            slot.synced_playhead_ms = Some(pts);
            if refine {
                slot.pending_refine = Some((target, self.generation, Instant::now()));
                if !slot.refine_armed {
                    self.seek_slot.1.notify_one();
                }
            } else if !preview && (self.playing || !self.dragging) {
                slot.cmd_pending = true;
                self.seek_slot.1.notify_one();
            }
        } else {
            self.seeking = true;
            slot.desired = Some((target, self.generation));
            slot.synced_playhead_ms = None;
            self.seek_slot.1.notify_one();
        }
    }
    pub fn begin_scrub(&mut self, resume_on_up: bool) {
        reset_drag_throttle();
        self.resume_after_scrub = resume_on_up && self.playing;
        self.dragging = true;
        self.dragging_flag.store(true, Ordering::Relaxed);
        self.pause();
    }
    pub fn scrub_to(&mut self, target_ms: u64) {
        self.seek(target_ms);
    }
    pub fn end_scrub(&mut self, target_ms: u64) {
        self.dragging = false;
        self.dragging_flag.store(false, Ordering::Relaxed);
        self.last_requested_ms = None;
        self.seek(target_ms);
        if std::mem::take(&mut self.resume_after_scrub) {
            self.play();
        }
    }
    pub fn play(&mut self) {
        if !self.playing {
            self.playing = true;
            self.last_requested_ms = None;
            self.send(PlaybackCommand::Play)
        }
    }
    pub fn pause(&mut self) {
        if !self.playing {
            return;
        }
        self.playing = false;
        self.send(PlaybackCommand::Pause)
    }
    fn toggle(&mut self) {
        if self.playing {
            self.pause()
        } else {
            self.play()
        }
    }
    pub fn key(&mut self, k: &Key) -> bool {
        let target = match k {
            Key::Left => self.pos.saturating_sub(5000),
            Key::Right => self.pos + 5000,
            _ => return false,
        };
        self.seek(target);
        true
    }
    pub fn video(&self, p: &Pixels) -> El {
        let mut area = el()
            .w_full()
            .grow(1.)
            .center()
            .fill(C::srgb(SURFACE_DEEP))
            .pixels_fit(p, rune::SurfaceFit::Fit)
            .cursor(rune::Cursor::Pointer)
            .on_press(ShellView::toggle_play);
        if let Some(e) = &self.error {
            area = area.child(label(e).color(C::srgb(DANGER)))
        } else if self.opening {
            area = area.child(label("Loading video…").color(C::srgb(MUTED)))
        }
        area
    }
    pub fn back_button() -> El {
        Self::icon_button(Icon::ArrowBack, "Back").on_press(ShellView::close_media)
    }
    fn icon_button(icon: Icon, title: &str) -> El {
        widgets::tooltip(
            el().role("button")
                .cursor(rune::Cursor::Pointer)
                .size(BUTTON_H, BUTTON_H)
                .center()
                .radius(4.)
                .fill(C::srgb(CONTROL))
                .border(1., crate::theme::rgba(BORDER))
                .hover_border(crate::theme::rgba(0xFFFFFF2E))
                .hover_fill(C::srgb(CONTROL_HOVER))
                .child(icon.render(16., MUTED)),
            title,
        )
    }
    pub fn controls(&self) -> El {
        let (play, title) = if self.playing {
            (Icon::Pause, "Pause")
        } else {
            (Icon::Play, "Play")
        };
        let speaker = if self.muted || self.volume == 0. {
            Icon::VolumeOff
        } else if self.volume < 0.5 {
            Icon::VolumeDown
        } else {
            Icon::VolumeUp
        };
        let mut volume =
            el().size(BUTTON_H, BUTTON_H)
                .on_hover_change(|s: &mut ShellView, on, _| {
                    if let Some(v) = s.media.player_mut() {
                        v.popover = on;
                    }
                })
                .child(
                    Self::icon_button(speaker, if self.muted { "Unmute" } else { "Mute" })
                        .on_press(|s: &mut ShellView| {
                            s.change_audio(None, true);
                            if let Some(v) = s.media.player_mut() {
                                v.popover = true;
                            }
                        }),
                );
        if self.popover {
            // The dot stays inside the track at both ends, like the horizontal sliders.
            let y = VOLUME_PAD + VOLUME_TRAVEL * (1. - self.volume);
            let height = VOLUME_TRAVEL + VOLUME_DOT + 2. * VOLUME_PAD;
            let centered = |width: f32| (BUTTON_H - width) / 2.;
            let popover = el()
                .size(BUTTON_H, height)
                .radius(4.)
                .fill(C::srgb(POPOVER))
                .border(1., crate::theme::rgba(BORDER))
                .child(
                    el().absolute(centered(VOLUME_TRACK), VOLUME_PAD)
                        .size(VOLUME_TRACK, height - 2. * VOLUME_PAD)
                        .radius(VOLUME_TRACK / 2.)
                        .fill(C::srgb(CONTROL_HOVER)),
                )
                .child(
                    el().absolute(centered(VOLUME_TRACK), y)
                        .size(VOLUME_TRACK, height - VOLUME_PAD - y)
                        .radius(VOLUME_TRACK / 2.)
                        .fill(C::srgb(ACCENT)),
                )
                .child(
                    el().absolute(centered(VOLUME_DOT), y)
                        .size(VOLUME_DOT, VOLUME_DOT)
                        .radius(VOLUME_DOT / 2.)
                        .fill(C::srgb(ACCENT)),
                );
            volume = volume.child(
                // Covers the gap above the button, so the pointer can cross it.
                el().absolute(0., -height - VOLUME_GAP)
                    .size(BUTTON_H, height + VOLUME_GAP)
                    .child(popover)
                    .key("media-volume")
                    .cursor(rune::Cursor::Pointer)
                    .drag_threshold(0.)
                    .on_drag(|s: &mut ShellView, d, _| {
                        s.change_audio(
                            Some((1. - (d.y - VOLUME_PAD - VOLUME_DOT / 2.) / VOLUME_TRAVEL).clamp(0., 1.)),
                            d.phase == rune::Phase::Up,
                        )
                    }),
            );
        }
        row()
            .center_y()
            .gap(4.)
            .child(Self::icon_button(play, title).on_press(ShellView::toggle_play))
            .child(volume)
    }
    pub fn view(&self, s: &ShellView, w: f32, h: f32) -> El {
        let c = s
            .clips
            .items
            .iter()
            .find(|c| c.path == self.clip.path)
            .unwrap_or(&self.clip);
        let header = bar()
            .child(Self::back_button())
            .child(
                col()
                    .grow(1.)
                    .child(label(&c.display_name).truncate_fade())
                    .child(
                        label({
                            let mut info = if c.size_bytes > 0 {
                                format!("{:.1} MB", c.size_bytes as f64 / 1048576.)
                            } else {
                                c.path.clone()
                            };
                            if let Some(h) = c.height.filter(|h| *h > 0) {
                                info.push_str(&format!(" · {}p", if h == 1088 { 1080 } else { h }));
                            }
                            if let Some(date) = crate::clips_view::short_date(&c.stem) {
                                info.push_str(" · ");
                                info.push_str(&date);
                            }
                            info
                        })
                        .truncate()
                        .color(C::srgb(MUTED)),
                    ),
            )
            .child(
                s.action_button(c, Icon::Share, s.share_spec(c).0, true)
                    .h(BUTTON_H)
                    .fill(C::srgb(CONTROL))
                    .border(1., crate::theme::rgba(BORDER))
                    .disabled(c.uploading),
            );
        let mut footer = bar()
            .gap(6.)
            .child(self.controls())
            .child(label(format!(
                "{} / {}",
                clock(self.pos),
                clock(self.duration)
            )))
            .child(el().grow(1.));
        for (icon, name) in [
            (Icon::Cut, "Trim"),
            (Icon::FolderOpen, "Show in Explorer"),
            (Icon::Edit, "Rename"),
            (Icon::Delete, "Delete"),
        ] {
            let action = s.action_button(c, icon, name, false).size(BUTTON_H, BUTTON_H);
            footer = footer.child(match icon {
                Icon::Cut => action
                    .fill(C::srgb(CONTROL))
                    .border(1., crate::theme::rgba(BORDER)),
                Icon::Delete => action.hover_fill(crate::theme::rgba(DANGER_HOVER)),
                _ => action,
            });
        }
        let scrubber = row().w_full().center().child(widgets::scrub_slider(
            bar_width(w).max(14.),
            self.pos as f32 / self.duration.max(1) as f32,
            "player-scrubber",
            |s: &mut ShellView, phase, x| {
                if let Some(v) = s.media.viewer_mut() {
                    let ms = (x * v.duration as f32).round() as u64;
                    if phase == rune::Phase::Down {
                        v.begin_scrub(true);
                    }
                    if phase == rune::Phase::Up {
                        v.end_scrub(ms);
                    } else {
                        v.scrub_to(ms);
                    }
                }
            },
        ));
        media_card("player-card", (w, h), header, self.video(&self.pixels), scrubber, footer)
    }
}
pub fn wash(c: u32) -> C {
    C::srgb(c >> 8).alpha((c & 255) as f32 / 255.)
}
pub fn clock(t: u64) -> String {
    format!("{:02}:{:02}", t / 60000, t / 1000 % 60)
}
impl ShellView {
    pub(crate) fn toggle_play(&mut self) {
        if let Some(v) = self.media.player_mut() {
            if !v.stop.load(Ordering::Relaxed) {
                v.toggle()
            }
        }
    }
    pub(crate) fn change_audio(&mut self, volume: Option<f32>, persist: bool) {
        let Some(v) = self.media.player_mut() else { return };
        if let Some(x) = volume {
            v.volume = x;
            v.muted = x == 0.
        } else {
            v.muted = !v.muted;
            if !v.muted && v.volume == 0. {
                v.volume = 1.
            }
        }
        v.audio();
        if !persist {
            return;
        }
        let (x, m) = (v.volume, v.muted);
        if let Some(core) = &self.core {
            core.set_player_audio(x, m)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_cache_indexes_updates_evicts_and_resets() {
        let mut cache = ScrubRgbaLru::default();
        assert_eq!(cache.cap, 24);
        cache.reset(100);
        for i in 0..cache.cap {
            cache.insert(i, i as u64, 1, 1, Arc::from([0; 4]));
        }
        cache.insert(0, 500, 1, 1, Arc::from([1; 4]));
        assert_eq!(cache.get(0).unwrap().0, 500);
        assert_eq!(cache.count, cache.cap);
        assert_eq!(cache.order.len(), cache.cap);
        assert_eq!(cache.order.front(), Some(&0));
        assert!(cache.get(1000).is_none());
        cache.insert(1000, 600, 1, 1, Arc::from([2; 4]));
        assert!(cache.get(0).is_none());
        assert_eq!(cache.get(1000).unwrap().0, 600);
        assert_eq!(cache.count, cache.cap);
        cache.reset(3);
        assert_eq!(cache.slots.len(), 3);
        assert!(cache.get(1).is_none());
        assert!(cache.order.is_empty());
        assert_eq!(cache.count, 0);
    }
}
