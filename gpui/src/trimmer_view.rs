//! Clip trimmer: the in-app H.264 preview player, its scrub timeline and the export actions.
//!
//! The decoder and the WASAPI renderer live on their own thread (a `ClipPlayerReader` owns COM
//! objects, which stay on the thread that created them); this view only sends commands and paints
//! the frames the worker hands back.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::channel::mpsc::{unbounded, UnboundedSender};
use futures::StreamExt;

use gpui::prelude::*;
use gpui::{
    canvas, div, px, relative, rgb, rgba, AnyElement, App, Bounds, ClickEvent, Context, Corners,
    EventEmitter, FocusHandle, FontWeight, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PathBuilder, Pixels, Point, Render, RenderImage, Rgba,
    SharedString, Window,
};

use clip::app::clips::ClipEntry;
use clip::app::runtime::SharedApp;
use clip::mf::RATE;
use clip::trim::{
    probe_timeline, stream_previews, ClipPlayerReader, DecodedFrame, PreviewSpec, Timeline,
    TimelineMeta, WasapiAudioOut,
};

use crate::icons::{icon_button, Icon};
use crate::player_view::vertical_slider;
use crate::theme::{
    ACCENT, BG, BORDER, CONTROL, CONTROL_HOVER, DANGER, FS_CAP, FS_MD, FS_SM, MUTED, POPOVER,
    RADIUS, SURFACE_DEEP, TEXT, TRACK_DIM,
};
use crate::widgets::{
    bgra_to_render_image, button, fitted_image, meter, spawn_bg, tabular_font, ButtonSize,
    ButtonVariant, PAGE_PADDING,
};

// ---- metrics ------------------------------------------------------------------------------

const MIN_GAP_MS: u64 = 200;
const FILMSTRIP_FRAMES: usize = 12;
const FILMSTRIP_WIDTH: u32 = 160;
/// Scrub previews decoded in the background when the trimmer opens (at most). The window is
/// 880 px wide, so 960 px frames are 1:1 sharp with no upscaling; 200 frames keep a 7 s clip at
/// ~16 fps and a 30 s clip at ~6.7 fps while bounding memory to a few hundred MB.
const SCRUB_FRAMES: usize = 200;
const SCRUB_WIDTH: u32 = 960;
const HEADER_HEIGHT: f32 = 46.0;
const FOOTER_HEIGHT: f32 = 58.0;
/// Volume popover: gap between the icon's top edge and the slider well, clearing the footer border.
const POPOVER_GAP: f32 = 16.0;
const TRACK_HEIGHT: f32 = 46.0;
const HANDLE_WIDTH: f32 = 8.0;
const HANDLE_HIT: f32 = 7.0;
const AUDIO_HEADROOM_MS: f64 = 60.0;
/// Back-arrow glyph box; the Material path is authored on a 24-unit grid.
const ICON_SIZE: f32 = 18.0;
const ICON_UNITS: f32 = 24.0;

const NO_CORNERS: Corners<Pixels> = Corners {
    top_left: px(0.0),
    top_right: px(0.0),
    bottom_right: px(0.0),
    bottom_left: px(0.0),
};

// ---- events -------------------------------------------------------------------------------

/// Which part of the volume control the pointer is over.
#[derive(Clone, Copy, PartialEq, Eq)]
enum VolumeHover {
    Button,
    Popover,
}

pub enum TrimmerEvent {
    Close,
    ConfirmReplace,
}

impl EventEmitter<TrimmerEvent> for TrimmerView {}

// ---- playback worker ---------------------------------------------------------------------

#[derive(Clone, Copy)]
enum PlaybackCommand {
    Play,
    Pause,
    Seek(u64),
    SetMuted(bool),
    SetVolume(f32),
    SetRange(u64, u64),
    Stop,
}

enum PlaybackUpdate {
    Frame {
        image: Arc<RenderImage>,
        pts_ms: u64,
    },
    Failed(SharedString),
}

/// Incremental results of the background preview pass: metadata first, then scrub batches as
/// they decode, the filmstrip and a final marker.
enum PreviewUpdate {
    Meta(TimelineMeta),
    ScrubBatch(Vec<(u64, Arc<RenderImage>)>),
    Filmstrip(Vec<Arc<RenderImage>>),
    Done,
    Failed(SharedString),
}

struct Player {
    duration_ms: u64,
    in_ms: u64,
    out_ms: u64,
    playhead_ms: u64,
    playing: bool,
    muted: bool,
    volume: f32,
    next: Option<DecodedFrame>,
    anchor: Instant,
    anchor_ms: u64,
    audio_buf: Vec<i16>,
    audio_pos: usize,
    audio_queued_ms: f64,
    audio_clock: Instant,
}

impl Player {
    fn new(duration_ms: u64) -> Self {
        let now = Instant::now();
        Self {
            duration_ms,
            in_ms: 0,
            out_ms: duration_ms,
            playhead_ms: 0,
            playing: false,
            muted: false,
            volume: 1.0,
            next: None,
            anchor: now,
            anchor_ms: 0,
            audio_buf: Vec::new(),
            audio_pos: 0,
            audio_queued_ms: 0.0,
            audio_clock: now,
        }
    }

    fn send_frame(tx: &UnboundedSender<PlaybackUpdate>, frame: DecodedFrame) {
        let pts_ms = frame.pts_ms;
        if let Some(image) = bgra_to_render_image(frame.width, frame.height, frame.bgra) {
            let _ = tx.unbounded_send(PlaybackUpdate::Frame { image, pts_ms });
        }
    }

    fn clear_audio_buf(&mut self) {
        self.audio_buf.clear();
        self.audio_pos = 0;
        self.audio_queued_ms = 0.0;
        self.audio_clock = Instant::now();
    }

    fn service_audio(&mut self, reader: &mut ClipPlayerReader, audio: &mut Option<WasapiAudioOut>) {
        let Some(out) = audio.as_mut() else { return };
        let elapsed = self.audio_clock.elapsed().as_secs_f64() * 1000.0;
        self.audio_clock = Instant::now();
        self.audio_queued_ms = (self.audio_queued_ms - elapsed).max(0.0);
        if self.audio_queued_ms > AUDIO_HEADROOM_MS {
            return;
        }
        out.set_muted(self.muted);
        out.set_volume(self.volume);
        if self.audio_pos >= self.audio_buf.len() {
            self.audio_buf.clear();
            self.audio_pos = 0;
            match reader.read_audio_chunk() {
                Ok(Some(pcm)) => self.audio_buf = pcm,
                Ok(None) | Err(_) => return,
            }
        }
        if let Ok(frames) = out.write_pcm(&self.audio_buf[self.audio_pos..]) {
            if frames > 0 {
                self.audio_pos = (self.audio_pos + frames * 2).min(self.audio_buf.len());
                self.audio_queued_ms += frames as f64 * 1000.0 / RATE as f64;
            }
        }
    }

    fn seek(
        &mut self,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        target: u64,
        tx: &UnboundedSender<PlaybackUpdate>,
    ) -> Result<(), String> {
        let target = target.min(self.duration_ms);
        reader.seek(target)?;
        if let Some(out) = audio.as_mut() {
            let _ = out.flush();
        }
        self.clear_audio_buf();
        self.next = None;
        self.playhead_ms = target;
        self.anchor = Instant::now();
        self.anchor_ms = target;

        let mut before: Option<DecodedFrame> = None;
        let mut after: Option<DecodedFrame> = None;
        while let Some(frame) = reader.read_video_frame()? {
            if frame.pts_ms < target {
                before = Some(frame);
            } else {
                after = Some(frame);
                break;
            }
        }
        self.next = after;
        if let Some(frame) = before.or_else(|| self.next.take()) {
            Self::send_frame(tx, frame);
        }
        Ok(())
    }

    fn pause(&mut self, audio: &mut Option<WasapiAudioOut>) {
        if !self.playing {
            return;
        }
        self.playing = false;
        if let Some(out) = audio.as_mut() {
            let _ = out.stop();
            let _ = out.flush();
        }
        self.audio_queued_ms = 0.0;
        self.audio_clock = Instant::now();
    }

    fn advance(
        &mut self,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        tx: &UnboundedSender<PlaybackUpdate>,
    ) -> Result<(), String> {
        let now_ms = self.anchor_ms + self.anchor.elapsed().as_millis() as u64;
        if now_ms >= self.out_ms {
            return self.seek(reader, audio, self.in_ms, tx);
        }
        if self.next.is_none() {
            self.next = reader.read_video_frame()?;
            if self.next.is_none() {
                return self.seek(reader, audio, self.in_ms, tx);
            }
        }
        if self.next.as_ref().is_some_and(|frame| frame.pts_ms <= now_ms) {
            if let Some(frame) = self.next.take() {
                self.playhead_ms = frame.pts_ms;
                Self::send_frame(tx, frame);
            }
            self.service_audio(reader, audio);
            return Ok(());
        }
        let wait = self
            .next
            .as_ref()
            .map_or(5, |frame| frame.pts_ms.saturating_sub(now_ms))
            .clamp(1, 12);
        self.service_audio(reader, audio);
        std::thread::sleep(Duration::from_millis(wait));
        Ok(())
    }

    /// Applies one command, deferring `Seek` into `pending_seek` so rapid scrub drags coalesce
    /// into a single decode at the latest playhead position.
    fn apply(
        &mut self,
        command: PlaybackCommand,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        tx: &UnboundedSender<PlaybackUpdate>,
        pending_seek: &mut Option<u64>,
    ) -> bool {
        match command {
            PlaybackCommand::Seek(target) => {
                *pending_seek = Some(target);
            }
            PlaybackCommand::Play => {
                if !self.playing {
                    if let Some(target) = pending_seek.take() {
                        if let Err(e) = self.seek(reader, audio, target, tx) {
                            let _ = tx.unbounded_send(PlaybackUpdate::Failed(e.into()));
                            return true;
                        }
                    } else if self.playhead_ms < self.in_ms || self.playhead_ms >= self.out_ms {
                        if let Err(e) = self.seek(reader, audio, self.in_ms, tx) {
                            let _ = tx.unbounded_send(PlaybackUpdate::Failed(e.into()));
                            return true;
                        }
                    } else {
                        self.anchor = Instant::now();
                        self.anchor_ms = self.playhead_ms;
                    }
                    self.playing = true;
                    if let Some(out) = audio.as_mut() {
                        out.set_muted(self.muted);
                        out.set_volume(self.volume);
                        let _ = out.start();
                    }
                }
            }
            PlaybackCommand::Pause => self.pause(audio),
            PlaybackCommand::SetMuted(muted) => {
                self.muted = muted;
                if let Some(out) = audio.as_mut() {
                    out.set_muted(muted);
                }
            }
            PlaybackCommand::SetVolume(volume) => {
                self.volume = volume.clamp(0.0, 1.0);
                if let Some(out) = audio.as_mut() {
                    out.set_volume(self.volume);
                }
            }
            PlaybackCommand::SetRange(in_ms, out_ms) => {
                self.in_ms = in_ms;
                self.out_ms = out_ms.max(in_ms);
            }
            PlaybackCommand::Stop => return false,
        }
        true
    }

    fn flush_seek(
        &mut self,
        target: u64,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        tx: &UnboundedSender<PlaybackUpdate>,
    ) {
        if let Err(e) = self.seek(reader, audio, target, tx) {
            let _ = tx.unbounded_send(PlaybackUpdate::Failed(e.into()));
            return;
        }
        if self.playing {
            if let Some(out) = audio.as_mut() {
                out.set_muted(self.muted);
                out.set_volume(self.volume);
                let _ = out.start();
            }
        }
    }
}

/// Drains every queued command, deferring seeks so rapid scrub drags decode only the latest
/// frame. Returns whether the channel closed (or `Stop` arrived) and the latest seek target.
fn drain_commands(
    player: &mut Player,
    reader: &mut ClipPlayerReader,
    audio: &mut Option<WasapiAudioOut>,
    tx: &UnboundedSender<PlaybackUpdate>,
    rx: &Receiver<PlaybackCommand>,
) -> (bool, Option<u64>) {
    let mut pending_seek = None;
    loop {
        match rx.try_recv() {
            Ok(cmd) if !player.apply(cmd, reader, audio, tx, &mut pending_seek) => return (true, pending_seek),
            Ok(_) => {}
            Err(TryRecvError::Disconnected) => return (true, pending_seek),
            Err(TryRecvError::Empty) => return (false, pending_seek),
        }
    }
}

fn run_player(
    path: &Path,
    rx: &Receiver<PlaybackCommand>,
    tx: &UnboundedSender<PlaybackUpdate>,
    stop: &AtomicBool,
) {
    let mut reader = match ClipPlayerReader::open(path) {
        Ok(reader) => reader,
        Err(e) => {
            let _ = tx.unbounded_send(PlaybackUpdate::Failed(e.into()));
            return;
        }
    };
    let mut audio = reader.has_audio().then(|| WasapiAudioOut::new().ok()).flatten();
    let mut player = Player::new(reader.duration_ms());
    if let Err(e) = player.seek(&mut reader, &mut audio, 0, tx) {
        let _ = tx.unbounded_send(PlaybackUpdate::Failed(e.into()));
    }

    while !stop.load(Ordering::Relaxed) {
        let (exit, mut pending_seek) = drain_commands(&mut player, &mut reader, &mut audio, tx, rx);
        if exit {
            break;
        }
        if let Some(target) = pending_seek.take() {
            player.flush_seek(target, &mut reader, &mut audio, tx);
            continue;
        }
        if player.playing {
            if let Err(e) = player.advance(&mut reader, &mut audio, tx) {
                let _ = tx.unbounded_send(PlaybackUpdate::Failed(e.into()));
                player.pause(&mut audio);
            }
            continue;
        }
        match rx.recv_timeout(Duration::from_millis(30)) {
            Ok(cmd) => {
                if !player.apply(cmd, &mut reader, &mut audio, tx, &mut pending_seek) {
                    break;
                }
                if let Some(target) = pending_seek {
                    player.flush_seek(target, &mut reader, &mut audio, tx);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    player.pause(&mut audio);
}

// ---- view state ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    In,
    Out,
    Playhead,
}

struct ExportState {
    replace: bool,
    progress: f32,
}

/// Pre-converted scrub frames: dragging a handle is an O(1) nearest-frame lookup and an `Arc`
/// clone, with no decode, no BGRA→RGBA conversion and no allocation on the UI thread. Frames are
/// appended in presentation order while the background pass streams them in.
type ScrubFrames = Timeline<Arc<RenderImage>>;

/// Nearest cached frame for `ms`, or `None` when the nearest cached frame is still too far away
/// (the pass has not reached that part of the clip yet), so the caller can fall back to an exact
/// decoder seek instead of showing a stale frame.
fn scrub_lookup(scrub: &ScrubFrames, ms: u64) -> Option<Arc<RenderImage>> {
    let i = scrub.nearest_index(ms)?;
    let time = scrub.time(i)?;
    let step = if scrub.len() >= 2 {
        scrub.duration_ms() / scrub.len() as u64
    } else {
        scrub.duration_ms()
    };
    (time.abs_diff(ms) <= step.max(120)).then(|| scrub.get(i).cloned()).flatten()
}

pub struct TrimmerView {
    core: SharedApp,
    focus: FocusHandle,
    clip: ClipEntry,
    path: PathBuf,
    meta: Option<TimelineMeta>,
    filmstrip: Vec<Arc<RenderImage>>,
    scrub: ScrubFrames,
    error: Option<SharedString>,
    preview: Option<Arc<RenderImage>>,
    pending_frame: Option<(Arc<RenderImage>, u64)>,
    in_ms: u64,
    out_ms: u64,
    playhead_ms: u64,
    playing: bool,
    muted: bool,
    volume: f32,
    volume_hover: Option<VolumeHover>,
    volume_pinned: bool,
    volume_dragging: bool,
    commands: Option<Sender<PlaybackCommand>>,
    stop: Arc<AtomicBool>,
    preview_stop: Arc<AtomicBool>,
    player_thread: Option<std::thread::JoinHandle<()>>,
    export: Option<ExportState>,
    drag: Option<DragTarget>,
    track_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
}

impl TrimmerView {
    pub fn new(core: SharedApp, clip: ClipEntry, cx: &mut Context<Self>) -> Self {
        let path = PathBuf::from(&clip.path);
        let (volume, muted) = core.player_audio();
        let mut this = Self {
            core,
            focus: cx.focus_handle(),
            clip,
            path,
            meta: None,
            filmstrip: Vec::new(),
            scrub: ScrubFrames::new(0),
            error: None,
            preview: None,
            pending_frame: None,
            in_ms: 0,
            out_ms: 0,
            playhead_ms: 0,
            playing: false,
            muted,
            volume,
            volume_hover: None,
            volume_pinned: false,
            volume_dragging: false,
            commands: None,
            stop: Arc::new(AtomicBool::new(true)),
            preview_stop: Arc::new(AtomicBool::new(false)),
            player_thread: None,
            export: None,
            drag: None,
            track_bounds: Rc::default(),
        };
        this.start_loading(cx);
        this.start_player(cx);
        this
    }

    fn start_player(&mut self, cx: &mut Context<Self>) {
        let stop = Arc::new(AtomicBool::new(false));
        let (commands, command_rx) = mpsc::channel();
        let (update_tx, mut update_rx) = unbounded::<PlaybackUpdate>();
        let path = self.path.clone();
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("clip-trim-player".into())
                .spawn(move || run_player(&path, &command_rx, &update_tx, &stop))
                .ok()
        };
        self.stop = stop;
        self.commands = Some(commands);
        self.player_thread = thread;

        self.send(PlaybackCommand::SetRange(self.in_ms, self.out_ms));
        self.send(PlaybackCommand::SetVolume(self.volume));
        self.send(PlaybackCommand::SetMuted(self.muted));
        self.send(PlaybackCommand::Seek(self.playhead_ms));

        cx.spawn(async move |this, cx| {
            while let Some(update) = update_rx.next().await {
                if this
                    .update(cx, |this, cx| this.on_playback_update(update, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn start_loading(&mut self, cx: &mut Context<Self>) {
        let path = self.path.clone();
        let stop = self.preview_stop.clone();
        let (tx, mut rx) = unbounded::<PreviewUpdate>();

        cx.spawn(async move |this, cx| {
            while let Some(update) = rx.next().await {
                if this
                    .update(cx, |this, cx| this.on_preview_update(update, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        std::thread::Builder::new()
            .name("clip-trim-previews".into())
            .spawn(move || {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let meta = match probe_timeline(&path) {
                    Ok(meta) => meta,
                    Err(e) => {
                        let _ = tx.unbounded_send(PreviewUpdate::Failed(e.into()));
                        return;
                    }
                };
                if tx.unbounded_send(PreviewUpdate::Meta(meta)).is_err() {
                    return;
                }
                // Decode front to back once, publishing batches so dragging works while the
                // rest of the clip is still decoding.
                let spec = PreviewSpec::scrub(SCRUB_FRAMES, SCRUB_WIDTH)
                    .with_filmstrip(FILMSTRIP_FRAMES, FILMSTRIP_WIDTH);
                let result = stream_previews(&path, spec, |batch| {
                        if stop.load(Ordering::Relaxed) {
                            return false;
                        }
                        let images: Vec<_> = batch
                            .into_iter()
                            .filter_map(|f| {
                                bgra_to_render_image(f.width, f.height, f.bgra)
                                    .map(|image| (f.pts_ms, image))
                            })
                            .collect();
                        if images.is_empty() {
                            return true;
                        }
                        tx.unbounded_send(PreviewUpdate::ScrubBatch(images)).is_ok()
                    },
                );
                match result {
                    Ok(streamed) => {
                        let filmstrip = streamed
                            .filmstrip
                            .into_iter()
                            .filter_map(|f| bgra_to_render_image(f.width, f.height, f.bgra))
                            .collect();
                        let _ = tx.unbounded_send(PreviewUpdate::Filmstrip(filmstrip));
                        let _ = tx.unbounded_send(PreviewUpdate::Done);
                    }
                    Err(e) => {
                        let _ = tx.unbounded_send(PreviewUpdate::Failed(e.into()));
                    }
                }
            })
            .ok();
    }

    fn on_preview_update(&mut self, update: PreviewUpdate, cx: &mut Context<Self>) {
        match update {
            PreviewUpdate::Meta(meta) => {
                self.in_ms = 0;
                self.out_ms = meta.duration_ms;
                self.playhead_ms = self.playhead_ms.min(meta.duration_ms);
                self.scrub.set_duration(meta.duration_ms);
                self.meta = Some(meta);
                self.send(PlaybackCommand::SetRange(self.in_ms, self.out_ms));
            }
            PreviewUpdate::ScrubBatch(batch) => {
                for (time_ms, image) in batch {
                    self.scrub.push(time_ms, image);
                }
            }
            PreviewUpdate::Filmstrip(filmstrip) => self.filmstrip = filmstrip,
            PreviewUpdate::Done => {}
            PreviewUpdate::Failed(e) => {
                if self.error.is_none() {
                    self.error = Some(e);
                }
            }
        }
        cx.notify();
    }

    // ---- transport ------------------------------------------------------------------------

    fn send(&self, command: PlaybackCommand) {
        if let Some(tx) = &self.commands {
            let _ = tx.send(command);
        }
    }

    fn busy(&self) -> bool {
        self.export.is_some()
    }

    fn duration_ms(&self) -> u64 {
        self.meta.as_ref().map_or(0, |m| m.duration_ms)
    }

    fn fps(&self) -> f32 {
        self.meta.as_ref().map_or(30.0, |m| if m.fps.is_finite() && m.fps > 0.0 { m.fps } else { 30.0 })
    }

    fn has_audio(&self) -> bool {
        self.meta.as_ref().is_some_and(|m| m.has_audio)
    }

    fn clip_duration(&self) -> u64 {
        self.duration_ms().max(1)
    }

    fn set_playing(&mut self, playing: bool, cx: &mut Context<Self>) {
        if self.playing == playing {
            return;
        }
        self.playing = playing;
        self.send(if playing {
            PlaybackCommand::Play
        } else {
            PlaybackCommand::Pause
        });
        cx.notify();
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.meta.is_some() && !self.busy() {
            self.set_playing(!self.playing, cx);
        }
    }

    fn step_frames(&mut self, delta: i32, cx: &mut Context<Self>) {
        if self.meta.is_none() || self.busy() {
            return;
        }
        let step = (1000.0 / self.fps().max(1.0)).round().max(1.0) as u64;
        let target = if delta < 0 {
            self.playhead_ms.saturating_sub(step)
        } else {
            (self.playhead_ms + step).min(self.duration_ms())
        };
        self.set_playing(false, cx);
        self.seek_to(target, cx);
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        if !self.has_audio() {
            return;
        }
        self.muted = !self.muted;
        self.send(PlaybackCommand::SetMuted(self.muted));
        self.core.set_player_audio(self.volume, self.muted);
        // A click opens the slider too, so the level can be fixed without hunting for the hover.
        self.volume_pinned = true;
        cx.notify();
    }

    /// The volume popover stays up while the pointer is over the button or the well, and closes
    /// on leave unless a click pinned it.
    fn set_volume_hover(&mut self, part: VolumeHover, over: bool, cx: &mut Context<Self>) {
        let next = if over { Some(part) } else { self.volume_hover.filter(|p| *p != part) };
        if self.volume_hover == next {
            return;
        }
        self.volume_hover = next;
        if next.is_none() {
            self.volume_pinned = false;
        }
        cx.notify();
    }

    fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.volume = volume.clamp(0.0, 1.0);
        self.send(PlaybackCommand::SetVolume(self.volume));
        // Dragging the slider back up is an unmute, matching the volume it shows.
        if self.volume > 0.0 && self.muted {
            self.muted = false;
            self.send(PlaybackCommand::SetMuted(false));
        }
        cx.notify();
    }

    /// Shows the nearest cached preview frame instantly, without touching the decoder.
    /// Returns false when no cache is ready yet, so the caller can fall back to a decode.
    fn show_scrub(&mut self, ms: u64) -> bool {
        match scrub_lookup(&self.scrub, ms) {
            Some(image) => {
                self.preview = Some(image);
                true
            }
            None => false,
        }
    }

    /// Live in-point drag: clamp, repaint the range and serve a cached frame. The exact decode
    /// is deferred to `set_in` on release, so dragging never waits on Media Foundation.
    fn drag_in(&mut self, ms: u64, cx: &mut Context<Self>) {
        if self.meta.is_none() {
            return;
        }
        self.in_ms = ms
            .min(self.out_ms.saturating_sub(MIN_GAP_MS))
            .min(self.duration_ms());
        self.playhead_ms = self.in_ms;
        self.send(PlaybackCommand::SetRange(self.in_ms, self.out_ms));
        if !self.show_scrub(self.in_ms) {
            self.send(PlaybackCommand::Seek(self.in_ms));
        }
        cx.notify();
    }

    fn set_in(&mut self, ms: u64, cx: &mut Context<Self>) {
        self.drag_in(ms, cx);
        self.send(PlaybackCommand::Seek(self.in_ms));
    }

    /// Live out-point drag; see `drag_in`.
    fn drag_out(&mut self, ms: u64, cx: &mut Context<Self>) {
        if self.meta.is_none() {
            return;
        }
        let floor = (self.in_ms + MIN_GAP_MS).min(self.duration_ms());
        self.out_ms = ms.max(floor).min(self.duration_ms());
        self.playhead_ms = self.out_ms;
        self.send(PlaybackCommand::SetRange(self.in_ms, self.out_ms));
        if !self.show_scrub(self.out_ms) {
            self.send(PlaybackCommand::Seek(self.out_ms));
        }
        cx.notify();
    }

    fn set_out(&mut self, ms: u64, cx: &mut Context<Self>) {
        self.drag_out(ms, cx);
        self.send(PlaybackCommand::Seek(self.out_ms));
    }

    /// Live playhead drag: paint the cached frame, decode only on release.
    fn drag_playhead(&mut self, ms: u64, cx: &mut Context<Self>) {
        self.playhead_ms = ms.min(self.duration_ms());
        if !self.show_scrub(self.playhead_ms) {
            self.send(PlaybackCommand::Seek(self.playhead_ms));
        }
        cx.notify();
    }

    fn seek_to(&mut self, ms: u64, cx: &mut Context<Self>) {
        self.playhead_ms = ms.min(self.duration_ms());
        self.send(PlaybackCommand::Seek(self.playhead_ms));
        cx.notify();
    }

    // ---- keyboard -------------------------------------------------------------------------

    pub fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let ks = &event.keystroke;
        if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
            return false;
        }
        match ks.key.as_str() {
            "escape" if !self.busy() => {
                cx.emit(TrimmerEvent::Close);
                cx.notify();
            }
            "space" => self.toggle_play(cx),
            "left" => self.step_frames(-1, cx),
            "right" => self.step_frames(1, cx),
            "m" => self.toggle_mute(cx),
            "i" if !self.busy() => self.set_in(self.playhead_ms, cx),
            "o" if !self.busy() => self.set_out(self.playhead_ms, cx),
            "i" | "o" => {}
            _ => return false,
        }
        true
    }

    // ---- player updates -------------------------------------------------------------------

    fn on_playback_update(&mut self, update: PlaybackUpdate, cx: &mut Context<Self>) {
        match update {
            PlaybackUpdate::Frame { image, pts_ms } => {
                self.pending_frame = Some((image, pts_ms));
            }
            PlaybackUpdate::Failed(message) => {
                self.playing = false;
                if self.error.is_none() {
                    self.error = Some(message);
                }
            }
        }
        cx.notify();
    }

    // ---- export ---------------------------------------------------------------------------

    pub fn start_export(&mut self, replace: bool, cx: &mut Context<Self>) {
        if self.busy() || self.meta.is_none() {
            return;
        }
        if self.out_ms <= self.in_ms || self.out_ms - self.in_ms < MIN_GAP_MS {
            self.error = Some("The selection has to be at least 200 ms long.".into());
            cx.notify();
            return;
        }
        self.playing = false;
        self.send(PlaybackCommand::Stop);
        self.stop.store(true, Ordering::Relaxed);
        let thread = self.player_thread.take();

        self.export = Some(ExportState {
            replace,
            progress: 0.0,
        });
        self.drag = None;
        cx.notify();

        let core = self.core.clone();
        let path = self.clip.path.clone();
        let (start, end) = (self.in_ms, self.out_ms);
        let (progress_tx, mut progress_rx) = unbounded::<f32>();

        cx.spawn(async move |this, cx| {
            while let Some(progress) = progress_rx.next().await {
                if this
                    .update(cx, |this, cx| {
                        if let Some(export) = &mut this.export {
                            export.progress = progress;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        spawn_bg(
            cx,
            move || {
                if let Some(thread) = thread {
                    let _ = thread.join();
                }
                core.trim_clip(&path, start, end, replace, move |progress| {
                    let _ = progress_tx.unbounded_send(progress);
                })
            },
            TrimmerView::finish_export,
        );
    }

    fn finish_export(&mut self, result: Result<ClipEntry, String>, cx: &mut Context<Self>) {
        let _ = self.export.take();
        match result {
            Ok(_) => {
                cx.emit(TrimmerEvent::Close);
            }
            Err(e) => {
                self.error = Some(e.into());
                self.start_player(cx);
                cx.notify();
            }
        }
    }

    // ---- teardown -------------------------------------------------------------------------

    pub fn shutdown(&mut self) -> Vec<Arc<RenderImage>> {
        self.stop.store(true, Ordering::Relaxed);
        self.preview_stop.store(true, Ordering::Relaxed);
        self.send(PlaybackCommand::Stop);
        if let Some(thread) = self.player_thread.take() {
            let _ = thread.join();
        }
        let mut images = Vec::new();
        images.extend(self.preview.take());
        images.extend(self.pending_frame.take().map(|(img, _)| img));
        images.append(&mut self.filmstrip);
        // The preview may already be one of the cached frames; hand each image over once.
        for image in std::mem::replace(&mut self.scrub, ScrubFrames::new(0)).into_items() {
            if !images.iter().any(|i| Arc::ptr_eq(i, &image)) {
                images.push(image);
            }
        }
        images
    }

    pub fn suspend(&mut self, cx: &mut Context<Self>) {
        self.set_playing(false, cx);
    }

    // ---- timeline interaction -------------------------------------------------------------

    fn track_hit(&self, x: f32) -> Option<(f32, f32, u64)> {
        let bounds = (*self.track_bounds.borrow())?;
        let width = f32::from(bounds.size.width).max(1.0);
        let local = (x - f32::from(bounds.origin.x)).clamp(0.0, width);
        let ms = (local / width * self.clip_duration() as f32).round() as u64;
        Some((local, width, ms.min(self.clip_duration())))
    }

    fn on_track_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if self.busy() || self.meta.is_none() {
            return;
        }
        let Some((local, width, ms)) = self.track_hit(f32::from(event.position.x)) else {
            return;
        };
        let duration = self.clip_duration() as f32;
        let in_x = self.in_ms as f32 / duration * width;
        let out_x = self.out_ms as f32 / duration * width;
        self.drag = Some(if (local - in_x).abs() <= HANDLE_HIT {
            DragTarget::In
        } else if (local - out_x).abs() <= HANDLE_HIT {
            DragTarget::Out
        } else {
            DragTarget::Playhead
        });
        // Dragging is a scrub: stop playback so decoded frames never fight the cached preview.
        if self.playing {
            self.set_playing(false, cx);
        }
        self.apply_drag(ms, cx);
    }

    fn on_track_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        if self.drag.is_some() {
            if let Some((_, _, ms)) = self.track_hit(f32::from(event.position.x)) {
                self.apply_drag(ms, cx);
            }
        }
    }

    fn on_track_up(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.drag.take() else { return };
        let ms = match target {
            DragTarget::In => self.in_ms,
            DragTarget::Out => self.out_ms.saturating_sub(1),
            DragTarget::Playhead => self.playhead_ms,
        };
        self.seek_to(ms, cx);
    }

    fn apply_drag(&mut self, ms: u64, cx: &mut Context<Self>) {
        match self.drag {
            Some(DragTarget::In) => self.drag_in(ms, cx),
            Some(DragTarget::Out) => self.drag_out(ms, cx),
            Some(DragTarget::Playhead) => self.drag_playhead(ms, cx),
            None => {}
        }
    }

    fn fraction(&self, ms: u64) -> f32 {
        (ms.min(self.clip_duration()) as f32 / self.clip_duration() as f32).clamp(0.0, 1.0)
    }

    // ---- rendering ------------------------------------------------------------------------

    fn header(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        div()
            .flex()
            .items_center()
            .gap(px(12.0))
            .flex_shrink_0()
            .h(px(HEADER_HEIGHT))
            .px(px(PAGE_PADDING))
            .border_b_1()
            .border_color(rgba(BORDER))
            .child(
                div()
                    .id("trimmer-back")
                    .flex().items_center().justify_center()
                    .size(px(28.0)).rounded(px(RADIUS)).cursor_pointer()
                    .hover(|s| s.bg(rgb(CONTROL_HOVER)))
                    .when(!busy, |el| el.on_click(cx.listener(|_, _: &ClickEvent, _, cx| { cx.emit(TrimmerEvent::Close); cx.notify(); })))
                    .child(arrow_back_icon(rgb(TEXT))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(FS_MD))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT))
                            .child(self.clip.display_name.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(FS_CAP))
                            .text_color(rgb(MUTED))
                            .child(meta_line(self.meta.as_ref())),
                    ),
            )
            .into_any_element()
    }

    fn export_row(&self) -> Option<AnyElement> {
        let export = self.export.as_ref()?;
        let percent = (export.progress * 100.0).round().clamp(0.0, 100.0) as u32;
        Some(
            div()
                .flex()
                .items_center()
                .gap_2()
                .flex_shrink_0()
                .px(px(PAGE_PADDING))
                .py(px(6.0))
                .border_b_1()
                .border_color(rgba(BORDER))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(FS_SM))
                        .text_color(rgb(TEXT))
                        .child(if export.replace {
                            format!("Replacing original… {percent}%")
                        } else {
                            format!("Saving copy… {percent}%")
                        }),
                )
                .child(div().flex_1().min_w(px(0.0)).child(meter("trimmer-export", export.progress)))
                .into_any_element(),
        )
    }

    fn preview_area(&self, cx: &mut Context<Self>) -> AnyElement {
        let ready = self.meta.is_some() && !self.busy();
        let inner: AnyElement = if let Some(image) = &self.preview {
            fitted_image(image.clone(), NO_CORNERS, false)
        } else {
            div()
                .max_w(px(420.0))
                .p_3()
                .line_height(relative(1.35))
                .text_size(px(FS_SM))
                .text_color(rgb(MUTED))
                .child(self.error.clone().unwrap_or_else(|| "Loading preview…".into()))
                .into_any_element()
        };
        div()
            .id("trimmer-preview")
            .relative()
            .flex()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .bg(rgb(SURFACE_DEEP))
            .when(ready, |el| {
                el.cursor_pointer()
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_play(cx)))
            })
            .child(inner)
            .into_any_element()
    }

    /// Play/pause control: a subtly rounded rectangle, not a full circle.
    fn play_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let ready = self.meta.is_some() && !self.busy();
        div()
            .id("trimmer-play")
            .flex()
            .items_center()
            .justify_center()
            .h(px(34.0))
            .w(px(58.0))
            .rounded(px(8.0))
            .bg(rgb(CONTROL))
            .border_1()
            .border_color(rgba(BORDER))
            .text_size(px(FS_SM))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(TEXT))
            .when(ready, |el| {
                el.cursor_pointer()
                    .hover(|style| style.bg(rgb(CONTROL_HOVER)))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_play(cx)))
            })
            .when(!ready, |el| el.opacity(0.45).cursor_not_allowed())
            .child(if self.playing { "Pause" } else { "Play" })
            .into_any_element()
    }

    /// The volume button, with its slider in a well that floats above it while hovered or after
    /// a click on the icon.
    fn volume(&self, cx: &mut Context<Self>) -> AnyElement {
        let enabled = self.has_audio() && self.error.is_none();
        let open = enabled && (self.volume_hover.is_some() || self.volume_pinned || self.volume_dragging);
        let entity = cx.entity().downgrade();
        let on_change = move |raw: f32, committed: bool, _: &mut Window, app: &mut App| {
            let _ = entity.update(app, |this, cx| {
                this.volume_dragging = !committed;
                this.set_volume(raw, cx);
                if committed {
                    this.core.set_player_audio(this.volume, this.muted);
                }
            });
        };

        let mut group = div()
            .id("trimmer-volume")
            .relative()
            .flex()
            .items_center()
            .flex_shrink_0()
            .on_hover(cx.listener(|this, over: &bool, _, cx| {
                this.set_volume_hover(VolumeHover::Button, *over, cx);
            }));

        if open {
            // The well floats on a transparent strip that reaches down to the button, so moving
            // the pointer from one to the other never crosses a dead gap that would close it.
            group = group.child(
                div()
                    .id("trimmer-volume-popover")
                    .absolute()
                    .bottom(px(30.0))
                    .left(px(0.0))
                    .pb(px(POPOVER_GAP))
                    .on_hover(cx.listener(|this, over: &bool, _, cx| {
                        this.set_volume_hover(VolumeHover::Popover, *over, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .px(px(4.0))
                            .py(px(8.0))
                            .rounded(px(RADIUS))
                            .bg(rgb(POPOVER))
                            .border_1()
                            .border_color(rgba(BORDER))
                            .child(vertical_slider(
                                if self.muted { 0.0 } else { self.volume },
                                !enabled,
                                on_change,
                            )),
                    ),
            );
        }

        group
            .child(icon_button(
                "trimmer-mute",
                self.volume_icon(),
                if self.muted { "Unmute" } else { "Mute" },
                false,
                !enabled,
                cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_mute(cx)),
            ))
            .into_any_element()
    }

    /// `volume_up` / `volume_down` / `volume_off`, matching what the slider is implying.
    fn volume_icon(&self) -> Icon {
        if self.muted || self.volume <= 0.0 {
            Icon::VolumeOff
        } else if self.volume >= 0.5 {
            Icon::VolumeUp
        } else {
            Icon::VolumeDown
        }
    }

    /// Tier 2 of the two-tier footer: transport on the left, export actions on the right.
    fn footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let ready = self.meta.is_some() && !busy;
        div()
            .flex()
            .items_center()
            .justify_between()
            .flex_shrink_0()
            .h(px(FOOTER_HEIGHT))
            .px(px(PAGE_PADDING))
            .border_t_1()
            .border_color(rgba(BORDER))
            .bg(rgb(SURFACE_DEEP))
            .child(self.play_button(cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(self.volume(cx))
                    .child(button(
                        "trimmer-save-copy",
                        "Save as copy",
                        ButtonVariant::Secondary,
                        ButtonSize::Regular,
                        !ready,
                        cx.listener(|this, _: &ClickEvent, _, cx| this.start_export(false, cx)),
                    ))
                    .child(button(
                        "trimmer-save",
                        "Save",
                        ButtonVariant::Primary,
                        ButtonSize::Regular,
                        !ready,
                        cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(TrimmerEvent::ConfirmReplace)),
                    )),
            )
            .into_any_element()
    }

    fn timeline(&self, cx: &mut Context<Self>) -> AnyElement {
        let ready = self.meta.is_some();
        let can_drag = ready && !self.busy();
        let in_f = self.fraction(self.in_ms);
        let out_f = self.fraction(self.out_ms);
        let head_f = self.fraction(self.playhead_ms);

        let strip = div()
            .absolute()
            .inset_0()
            .flex()
            .overflow_hidden()
            .rounded(px(RADIUS))
            .bg(rgb(SURFACE_DEEP))
            .children(self.filmstrip.iter().cloned().map(film_cell));

        let overlays = div()
            .absolute()
            .inset_0()
            .child(div().absolute().top_0().bottom_0().left_0().w(relative(in_f)).bg(rgba(TRACK_DIM)))
            .child(div().absolute().top_0().bottom_0().right_0().w(relative((1.0 - out_f).max(0.0))).bg(rgba(TRACK_DIM)))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(relative(in_f))
                    .w(relative((out_f - in_f).max(0.0)))
                    .rounded(px(2.0))
                    .border_2()
                    .border_color(rgb(ACCENT)),
            );

        let handles = div()
            .absolute()
            .inset_0()
            .child(handle("trimmer-handle-in", can_drag, in_f))
            .child(handle("trimmer-handle-out", can_drag, out_f))
            .child(playhead(can_drag, head_f));

        let bounds = self.track_bounds.clone();
        let track = div()
            .relative()
            .w_full()
            .h(px(TRACK_HEIGHT))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(rgba(BORDER))
            .when(can_drag, gpui::Styled::cursor_pointer)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| this.on_track_down(event, cx)),
            )
            .child(
                canvas(
                    move |track_bounds, _, _| *bounds.borrow_mut() = Some(track_bounds),
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(strip)
            .when(ready, |el| el.child(overlays).child(handles));

        let labels = div()
            .relative()
            .h(px(16.0))
            .w_full()
            .child(stamp(in_f, fmt_time(self.in_ms), false))
            .child(stamp(out_f, fmt_time(self.out_ms), true));

        div()
            .flex_shrink_0()
            .w_full()
            .px(px(PAGE_PADDING))
            .pt(px(8.0))
            .pb(px(10.0))
            .child(labels)
            .child(track)
            .into_any_element()
    }
}

impl Render for TrimmerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some((image, pts_ms)) = self.pending_frame.take() {
            // While a handle is dragged the cached preview is authoritative; late decoder frames
            // from the previous seek must not snap the preview back.
            if self.drag.is_none() {
                if let Some(previous) = self.preview.replace(image) {
                    let _ = window.drop_image(previous);
                }
                if self.playing {
                    self.playhead_ms = pts_ms;
                }
            }
        }

        div()
            .id("trimmer-view")
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(BG))
            .track_focus(&self.focus)
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.on_track_move(event, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| this.on_track_up(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| this.on_track_up(cx)),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if this.on_key(event, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(self.header(cx))
            .children(self.export_row())
            .child(self.preview_area(cx))
            .child(self.timeline(cx))
            .child(self.footer(cx))
    }
}

impl Drop for TrimmerView {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.preview_stop.store(true, Ordering::Relaxed);
        self.send(PlaybackCommand::Stop);
    }
}

// ---- helpers ------------------------------------------------------------------------------

fn meta_line(meta: Option<&TimelineMeta>) -> SharedString {
    use std::fmt::Write as _;
    let Some(meta) = meta else {
        return "Reading clip…".into();
    };
    let mut out = format!("{}×{}", meta.width, meta.height);
    if meta.fps.is_finite() && meta.fps > 0.0 {
        let _ = write!(out, " · {:.0} fps", meta.fps.round());
    }
    out.push_str(" · ");
    out.push_str(&fmt_time(meta.duration_ms));
    if !meta.has_audio {
        out.push_str(" · no audio");
    }
    out.into()
}

fn fmt_time(ms: u64) -> String {
    let minutes = ms / 60_000;
    let seconds = (ms % 60_000) as f64 / 1000.0;
    format!("{minutes}:{seconds:06.3}")
}

/// Google Material Icons `arrow_back`, painted as a filled vector path on its 24-unit grid so it
/// stays crisp at any scale instead of relying on a font glyph.
fn arrow_back_icon(color: Rgba) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let scale = f32::from(bounds.size.width).min(f32::from(bounds.size.height)) / ICON_UNITS;
            let at = |x: f32, y: f32| Point {
                x: bounds.origin.x + px(x * scale),
                y: bounds.origin.y + px(y * scale),
            };
            let mut path = PathBuilder::fill();
            path.move_to(at(20.0, 11.0));
            path.line_to(at(7.83, 11.0));
            path.line_to(at(13.42, 5.41));
            path.line_to(at(12.0, 4.0));
            path.line_to(at(4.0, 12.0));
            path.line_to(at(12.0, 20.0));
            path.line_to(at(13.41, 18.59));
            path.line_to(at(7.83, 13.0));
            path.line_to(at(20.0, 13.0));
            path.close();
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .w(px(ICON_SIZE))
    .h(px(ICON_SIZE))
    .into_any_element()
}

/// Trim timecode anchored to its handle, with no "START"/"END" label.
fn stamp(fraction: f32, value: String, align_end: bool) -> AnyElement {
    div()
        .absolute()
        .top_0()
        .left(relative(fraction))
        .when(align_end, |el| el.ml(px(-56.0)))
        .w(px(56.0))
        .flex()
        .when(align_end, gpui::Styled::justify_end)
        .text_size(px(FS_CAP))
        .text_color(rgb(MUTED))
        .font(tabular_font())
        .child(value)
        .into_any_element()
}

fn film_cell(image: Arc<RenderImage>) -> AnyElement {
    div()
        .relative()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    window
                        .paint_image(bounds, NO_CORNERS, image.clone(), 0, false)
                        .ok();
                },
            )
            .absolute()
            .inset_0(),
        )
        .into_any_element()
}

fn handle(id: &'static str, can_drag: bool, fraction: f32) -> AnyElement {
    div()
        .id(id)
        .absolute()
        .top_0()
        .bottom_0()
        .left(relative(fraction))
        .ml(px(-HANDLE_WIDTH / 2.0))
        .w(px(HANDLE_WIDTH))
        .flex()
        .flex_col()
        .items_center()
        .when(can_drag, gpui::Styled::cursor_pointer)
        .child(div().w(px(2.0)).flex_1().bg(rgb(ACCENT)))
        .child(div().w(px(HANDLE_WIDTH)).h(px(8.0)).rounded(px(2.0)).bg(rgb(ACCENT)))
        .into_any_element()
}

fn playhead(can_drag: bool, fraction: f32) -> AnyElement {
    div()
        .id("trimmer-playhead")
        .absolute()
        .top_0()
        .bottom_0()
        .left(relative(fraction))
        .ml(px(-3.0))
        .w(px(6.0))
        .flex()
        .flex_col()
        .items_center()
        .when(can_drag, gpui::Styled::cursor_pointer)
        .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(rgb(DANGER)))
        .child(div().w(px(1.0)).flex_1().bg(rgb(DANGER)))
        .into_any_element()
}
