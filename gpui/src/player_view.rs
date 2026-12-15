//! Video playback overlay: the in-app clip player with a scrubbable seek bar and volume.
//!
//! Like the trimmer, the decoder and the WASAPI renderer live on their own thread (a
//! `ClipPlayerReader` owns COM objects, which stay on the thread that created them); this view
//! only sends commands and paints the frames the worker hands back.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::channel::mpsc::{unbounded, UnboundedSender};
use futures::StreamExt;

use gpui::prelude::*;
use gpui::{
    div, hsla, point, px, relative, rgb, rgba, AnyElement, App, Bounds, BoxShadow, ClickEvent,
    ClipboardItem, Context, Corners, EventEmitter, FontWeight, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, Pixels, Point, Render, RenderImage, SharedString,
    Window,
};

use clip::app::clips::ClipEntry;
use clip::app::runtime::SharedApp;
use clip::log::log;
use clip::mf::RATE;
use clip::trim::{ClipPlayerReader, DecodedFrame, WasapiAudioOut};

use crate::clips_view::short_date;
use crate::icons::{icon_button, icon_element, Icon};
use crate::share::{share_spec, ShareAction, COPIED_FEEDBACK};
use crate::theme::{
    ACCENT, BORDER, CONTROL, FS_CAP, FS_MD, FS_SM, MUTED, OVERLAY, POPOVER, RADIUS, SURFACE,
    SURFACE_DEEP, TEXT,
};
use crate::widgets::{
    bgra_to_render_image, button, fitted_image, format_bytes, slider, slider_drag_canvas,
    spawn_bg, start_slider_drag, tabular_font,
    ButtonSize, ButtonVariant,
};

// ---- metrics ------------------------------------------------------------------------------

const CARD_WIDTH: f32 = 720.0;
/// Width the decoder is asked for: the video surface (`CARD_WIDTH - 2`, the card's border) rounded
/// up to an even number. Frames above this can never be shown, so nothing wider is read back from
/// the GPU or uploaded as a texture 30-60 times a second.
const VIDEO_MAX_WIDTH: u32 = 720;
const HEADER_HEIGHT: f32 = 48.0;
/// One row: play, seek bar with its clock, volume, divider, clip actions.
const FOOTER_HEIGHT: f32 = 52.0;
/// Volume popover: gap between the icon's top edge and the slider well, clearing the footer border.
const POPOVER_GAP: f32 = 16.0;
const SEEK_STEP_MS: u64 = 5_000;
const AUDIO_HEADROOM_MS: f64 = 60.0;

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

pub enum PlayerEvent {
    Close,
    Trim(ClipEntry),
    Rename(String),
    Delete(String),
}

impl EventEmitter<PlayerEvent> for PlayerView {}

// ---- playback worker ---------------------------------------------------------------------

#[derive(Clone, Copy)]
enum PlayerCommand {
    Play,
    Pause,
    Seek(u64),
    SetMuted(bool),
    SetVolume(f32),
    Stop,
}

enum PlayerUpdate {
    Ready {
        duration_ms: u64,
        has_audio: bool,
    },
    Frame {
        image: Arc<RenderImage>,
        pts_ms: u64,
    },
    Ended,
    Failed(SharedString),
}

struct Playback {
    duration_ms: u64,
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

impl Playback {
    fn new(duration_ms: u64) -> Self {
        let now = Instant::now();
        Self {
            duration_ms,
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

    fn send_frame(tx: &UnboundedSender<PlayerUpdate>, frame: DecodedFrame) {
        let pts_ms = frame.pts_ms;
        if let Some(image) = bgra_to_render_image(frame.width, frame.height, frame.bgra) {
            let _ = tx.unbounded_send(PlayerUpdate::Frame { image, pts_ms });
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
        tx: &UnboundedSender<PlayerUpdate>,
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

    fn finish(&mut self, audio: &mut Option<WasapiAudioOut>, tx: &UnboundedSender<PlayerUpdate>) {
        self.pause(audio);
        self.playhead_ms = self.duration_ms;
        let _ = tx.unbounded_send(PlayerUpdate::Ended);
    }

    fn advance(
        &mut self,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        tx: &UnboundedSender<PlayerUpdate>,
    ) -> Result<(), String> {
        let now_ms = self.anchor_ms + self.anchor.elapsed().as_millis() as u64;
        if now_ms >= self.duration_ms {
            self.finish(audio, tx);
            return Ok(());
        }
        if self.next.is_none() {
            self.next = reader.read_video_frame()?;
            if self.next.is_none() {
                self.finish(audio, tx);
                return Ok(());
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
        command: PlayerCommand,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        tx: &UnboundedSender<PlayerUpdate>,
        pending_seek: &mut Option<u64>,
    ) -> bool {
        match command {
            PlayerCommand::Seek(target) => {
                *pending_seek = Some(target);
            }
            PlayerCommand::Play => {
                if !self.playing {
                    if let Some(target) = pending_seek.take() {
                        if let Err(e) = self.seek(reader, audio, target, tx) {
                            let _ = tx.unbounded_send(PlayerUpdate::Failed(e.into()));
                            return true;
                        }
                    } else if self.playhead_ms >= self.duration_ms {
                        if let Err(e) = self.seek(reader, audio, 0, tx) {
                            let _ = tx.unbounded_send(PlayerUpdate::Failed(e.into()));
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
            PlayerCommand::Pause => self.pause(audio),
            PlayerCommand::SetMuted(muted) => {
                self.muted = muted;
                if let Some(out) = audio.as_mut() {
                    out.set_muted(muted);
                }
            }
            PlayerCommand::SetVolume(volume) => {
                self.volume = volume.clamp(0.0, 1.0);
                if let Some(out) = audio.as_mut() {
                    out.set_volume(self.volume);
                }
            }
            PlayerCommand::Stop => return false,
        }
        true
    }

    fn flush_seek(
        &mut self,
        target: u64,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        tx: &UnboundedSender<PlayerUpdate>,
    ) {
        if let Err(e) = self.seek(reader, audio, target, tx) {
            let _ = tx.unbounded_send(PlayerUpdate::Failed(e.into()));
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
    playback: &mut Playback,
    reader: &mut ClipPlayerReader,
    audio: &mut Option<WasapiAudioOut>,
    tx: &UnboundedSender<PlayerUpdate>,
    rx: &Receiver<PlayerCommand>,
) -> (bool, Option<u64>) {
    let mut pending_seek = None;
    loop {
        match rx.try_recv() {
            Ok(cmd) if !playback.apply(cmd, reader, audio, tx, &mut pending_seek) => {
                return (true, pending_seek)
            }
            Ok(_) => {}
            Err(TryRecvError::Disconnected) => return (true, pending_seek),
            Err(TryRecvError::Empty) => return (false, pending_seek),
        }
    }
}

fn run_player(
    path: &std::path::Path,
    max_width: u32,
    rx: &Receiver<PlayerCommand>,
    tx: &UnboundedSender<PlayerUpdate>,
    stop: &AtomicBool,
) {
    let mut reader = match ClipPlayerReader::open_scaled(path, max_width) {
        Ok(reader) => reader,
        Err(e) => {
            let _ = tx.unbounded_send(PlayerUpdate::Failed(e.into()));
            return;
        }
    };
    let _ = tx.unbounded_send(PlayerUpdate::Ready {
        duration_ms: reader.duration_ms(),
        has_audio: reader.has_audio(),
    });
    let mut audio = reader.has_audio().then(|| WasapiAudioOut::new().ok()).flatten();
    let mut playback = Playback::new(reader.duration_ms());
    if let Err(e) = playback.seek(&mut reader, &mut audio, 0, tx) {
        let _ = tx.unbounded_send(PlayerUpdate::Failed(e.into()));
    }
    // Auto-play on open: the view mirrors this so the transport shows Pause from the start.
    playback.playing = true;
    if let Some(out) = audio.as_mut() {
        out.set_volume(playback.volume);
        out.set_muted(playback.muted);
        let _ = out.start();
    }

    while !stop.load(Ordering::Relaxed) {
        let (exit, mut pending_seek) = drain_commands(&mut playback, &mut reader, &mut audio, tx, rx);
        if exit {
            break;
        }
        if let Some(target) = pending_seek.take() {
            playback.flush_seek(target, &mut reader, &mut audio, tx);
            continue;
        }
        if playback.playing {
            if let Err(e) = playback.advance(&mut reader, &mut audio, tx) {
                let _ = tx.unbounded_send(PlayerUpdate::Failed(e.into()));
                playback.pause(&mut audio);
            }
            continue;
        }
        match rx.recv_timeout(Duration::from_millis(30)) {
            Ok(cmd) => {
                if !playback.apply(cmd, &mut reader, &mut audio, tx, &mut pending_seek) {
                    break;
                }
                if let Some(target) = pending_seek {
                    playback.flush_seek(target, &mut reader, &mut audio, tx);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    playback.pause(&mut audio);
}

// ---- view state ---------------------------------------------------------------------------

pub struct PlayerView {
    core: SharedApp,
    clip: ClipEntry,
    path: PathBuf,
    duration_ms: u64,
    has_audio: bool,
    preview: Option<Arc<RenderImage>>,
    pending_frame: Option<(Arc<RenderImage>, u64)>,
    /// Frames superseded before they were painted; `render` hands them to `Window::drop_image`
    /// (only a `Window` can free a GPUI texture) so a burst of decoded frames cannot pile up
    /// textures.
    replaced: Vec<Arc<RenderImage>>,
    playhead_ms: u64,
    playing: bool,
    muted: bool,
    volume: f32,
    /// Volume popover: which part the pointer is over, if any. The well is a separate hitbox from
    /// the button, so both are tracked to keep the popover open across the move between them.
    volume_hover: Option<VolumeHover>,
    volume_pinned: bool,
    volume_dragging: bool,
    /// The clip's own share state, mirrored from the shell snapshot (see [`PlayerView::sync_share`]).
    share_configured: bool,
    share_busy: bool,
    share_copied: Option<Instant>,
    error: Option<SharedString>,
    commands: Option<Sender<PlayerCommand>>,
    stop: Arc<AtomicBool>,
    player_thread: Option<std::thread::JoinHandle<()>>,
}

impl PlayerView {
    pub fn new(
        core: SharedApp,
        clip: ClipEntry,
        share_configured: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let path = PathBuf::from(&clip.path);
        let duration_ms = clip.duration_ms.unwrap_or(0);
        let (volume, muted) = core.player_audio();
        let mut this = Self {
            core,
            clip,
            path,
            duration_ms,
            has_audio: true,
            preview: None,
            pending_frame: None,
            replaced: Vec::new(),
            playhead_ms: 0,
            playing: true,
            muted,
            volume,
            volume_hover: None,
            volume_pinned: false,
            volume_dragging: false,
            share_configured,
            share_busy: false,
            share_copied: None,
            error: None,
            commands: None,
            stop: Arc::new(AtomicBool::new(true)),
            player_thread: None,
        };
        this.start_player(cx);
        this
    }

    /// The clip path the player is currently showing, so the shell can follow renames.
    pub fn clip_path(&self) -> &str {
        &self.clip.path
    }

    /// Whether the player thread currently holds the clip file open. False while a rename
    /// dialog has released it, so a folder scan in between must not treat it as deleted.
    pub fn has_file(&self) -> bool {
        self.commands.is_some()
    }

    /// Mirrors the shell's snapshot of this clip (upload progress and URL) plus the share
    /// configuration, so the header's share button keeps matching the gallery card.
    pub fn sync_share(&mut self, clip: &ClipEntry, share_configured: bool, cx: &mut Context<Self>) {
        let upload_changed = self.clip.uploading != clip.uploading
            || self.clip.uploaded_url != clip.uploaded_url;
        self.clip.uploading = clip.uploading;
        self.clip.uploaded_url = clip.uploaded_url.clone();
        self.clip.size_bytes = clip.size_bytes;
        self.clip.width = clip.width;
        self.clip.height = clip.height;
        let changed = upload_changed || self.share_configured != share_configured;
        self.share_configured = share_configured;
        if changed {
            cx.notify();
        }
    }

    /// Points the player at a renamed clip, restarting the decoder on the new path.
    /// Returns the images the view no longer owns so the caller can drop them.
    pub fn set_clip(&mut self, clip: ClipEntry, cx: &mut Context<Self>) -> Vec<Arc<RenderImage>> {
        let changed = clip.path != self.clip.path;
        self.clip = clip;
        if !changed {
            self.resume(cx);
            cx.notify();
            return Vec::new();
        }
        self.path = PathBuf::from(&self.clip.path);
        self.restart(cx)
    }

    fn start_player(&mut self, cx: &mut Context<Self>) {
        let stop = Arc::new(AtomicBool::new(false));
        let (commands, command_rx) = mpsc::channel();
        let (update_tx, mut update_rx) = unbounded::<PlayerUpdate>();
        let path = self.path.clone();
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("clip-player".into())
                .spawn(move || {
                    run_player(&path, VIDEO_MAX_WIDTH, &command_rx, &update_tx, &stop);
                })
                .ok()
        };
        self.stop = stop;
        self.commands = Some(commands);
        self.player_thread = thread;

        self.send(PlayerCommand::SetVolume(self.volume));
        self.send(PlayerCommand::SetMuted(self.muted));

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

    /// Stops the player thread so the clip file is no longer held open (rename, delete).
    pub fn release_file(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.send(PlayerCommand::Stop);
        if let Some(thread) = self.player_thread.take() {
            let _ = thread.join();
        }
        self.commands = None;
        self.playing = false;
    }

    /// Restarts playback after `release_file` once a dialog is done.
    pub fn resume(&mut self, cx: &mut Context<Self>) {
        if self.commands.is_some() {
            return;
        }
        self.error = None;
        self.playing = true;
        self.start_player(cx);
    }

    fn restart(&mut self, cx: &mut Context<Self>) -> Vec<Arc<RenderImage>> {
        self.stop.store(true, Ordering::Relaxed);
        self.send(PlayerCommand::Stop);
        if let Some(thread) = self.player_thread.take() {
            let _ = thread.join();
        }
        self.commands = None;
        let mut images = std::mem::take(&mut self.replaced);
        images.extend(self.preview.take());
        images.extend(self.pending_frame.take().map(|(image, _)| image));
        self.duration_ms = self.clip.duration_ms.unwrap_or(0);
        self.has_audio = true;
        self.playhead_ms = 0;
        self.playing = true;
        self.error = None;
        self.start_player(cx);
        images
    }

    fn send(&self, command: PlayerCommand) {
        if let Some(tx) = &self.commands {
            let _ = tx.send(command);
        }
    }

    fn on_playback_update(&mut self, update: PlayerUpdate, cx: &mut Context<Self>) {
        match update {
            PlayerUpdate::Ready {
                duration_ms,
                has_audio,
            } => {
                self.duration_ms = duration_ms;
                self.has_audio = has_audio;
            }
            PlayerUpdate::Frame { image, pts_ms } => {
                // Keep only the newest frame: a skipped one is released with the textures below.
                if let Some((replaced, _)) = self.pending_frame.replace((image, pts_ms)) {
                    self.replaced.push(replaced);
                }
            }
            PlayerUpdate::Ended => {
                self.playing = false;
                self.playhead_ms = self.duration_ms;
            }
            PlayerUpdate::Failed(message) => {
                self.playing = false;
                if self.error.is_none() {
                    self.error = Some(message);
                }
            }
        }
        cx.notify();
    }

    // ---- transport ------------------------------------------------------------------------

    fn set_playing(&mut self, playing: bool, cx: &mut Context<Self>) {
        if self.playing == playing {
            return;
        }
        self.playing = playing;
        self.send(if playing {
            PlayerCommand::Play
        } else {
            PlayerCommand::Pause
        });
        cx.notify();
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.error.is_none() {
            self.set_playing(!self.playing, cx);
        }
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        if !self.has_audio {
            return;
        }
        self.muted = !self.muted;
        self.send(PlayerCommand::SetMuted(self.muted));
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

    // ---- share ----------------------------------------------------------------------------

    fn copied_recently(&self) -> bool {
        self.share_copied
            .is_some_and(|at| at.elapsed() < COPIED_FEEDBACK)
    }

    fn share_state(&self) -> (SharedString, ShareAction, bool) {
        share_spec(
            self.clip.uploading || self.share_busy,
            self.share_configured,
            self.copied_recently(),
            self.clip.uploaded_url.is_some(),
        )
    }

    fn run_share_action(&mut self, action: ShareAction, cx: &mut Context<Self>) {
        match action {
            ShareAction::Busy => {}
            ShareAction::CopyFile => {
                let core = self.core.clone();
                let path = self.clip.path.clone();
                spawn_bg(
                    cx,
                    move || core.copy_clip_file(&path),
                    |_, result, _| {
                        if let Err(e) = result {
                            log(&format!("Couldn't copy the clip file: {e}"));
                        }
                    },
                );
            }
            ShareAction::CopyLink => {
                if let Some(url) = self.clip.uploaded_url.clone() {
                    self.copy_link(&url, cx);
                }
            }
            ShareAction::ShareLink => self.share_clip(cx),
        }
    }

    fn copy_link(&mut self, url: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(url.to_string()));
        self.share_copied = Some(Instant::now());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_FEEDBACK).await;
            this.update(cx, |this, cx| {
                this.share_copied = None;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn share_clip(&mut self, cx: &mut Context<Self>) {
        if self.share_busy {
            return;
        }
        self.share_busy = true;
        cx.notify();
        let core = self.core.clone();
        let path = self.clip.path.clone();
        spawn_bg(
            cx,
            move || core.share_clip(&path),
            |this, result, cx| {
                this.share_busy = false;
                match result {
                    Ok(shared) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(shared.url));
                        this.share_copied = Some(Instant::now());
                    }
                    Err(e) => log(&format!("Couldn't share the clip: {e}")),
                }
                cx.notify();
            },
        );
    }

    fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.volume = volume.clamp(0.0, 1.0);
        self.send(PlayerCommand::SetVolume(self.volume));
        // Dragging the slider back up is an unmute, matching the volume it shows.
        if self.volume > 0.0 && self.muted {
            self.muted = false;
            self.send(PlayerCommand::SetMuted(false));
        }
        cx.notify();
    }

    fn seek_to(&mut self, ms: u64, cx: &mut Context<Self>) {
        self.playhead_ms = ms.min(self.duration_ms);
        self.send(PlayerCommand::Seek(self.playhead_ms));
        cx.notify();
    }

    fn seek_by(&mut self, delta_ms: i64, cx: &mut Context<Self>) {
        let target = if delta_ms < 0 {
            self.playhead_ms.saturating_sub(delta_ms.unsigned_abs())
        } else {
            self.playhead_ms.saturating_add(delta_ms as u64).min(self.duration_ms)
        };
        self.seek_to(target, cx);
    }

    pub fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let ks = &event.keystroke;
        if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
            return false;
        }
        match ks.key.as_str() {
            "escape" => {
                cx.emit(PlayerEvent::Close);
                cx.notify();
            }
            "space" => self.toggle_play(cx),
            "left" => self.seek_by(-(SEEK_STEP_MS as i64), cx),
            "right" => self.seek_by(SEEK_STEP_MS as i64, cx),
            "m" => self.toggle_mute(cx),
            _ => return false,
        }
        true
    }

    // ---- teardown -------------------------------------------------------------------------

    pub fn shutdown(&mut self) -> Vec<Arc<RenderImage>> {
        self.stop.store(true, Ordering::Relaxed);
        self.send(PlayerCommand::Stop);
        if let Some(thread) = self.player_thread.take() {
            let _ = thread.join();
        }
        let mut images = std::mem::take(&mut self.replaced);
        images.extend(self.preview.take());
        images.extend(self.pending_frame.take().map(|(image, _)| image));
        images
    }

    pub fn suspend(&mut self, cx: &mut Context<Self>) {
        self.set_playing(false, cx);
    }

    // ---- rendering ------------------------------------------------------------------------

    fn header(&self, cx: &mut Context<Self>) -> AnyElement {
        let (share_label, share_action, share_disabled) = self.share_state();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .flex_shrink_0()
            .h(px(HEADER_HEIGHT))
            .px(px(12.0))
            .border_b_1()
            .border_color(rgba(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .flex_1()
                    .min_w(px(0.0))
                    .child(icon_button(
                        "player-back",
                        Icon::ArrowBack,
                        "Back",
                        false,
                        false,
                        cx.listener(|_, _: &ClickEvent, _, cx| {
                            cx.emit(PlayerEvent::Close);
                        }),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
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
                                    .child(self.meta_line()),
                            ),
                    ),
            )
            .child(button(
                "player-share",
                share_label,
                ButtonVariant::Secondary,
                ButtonSize::Regular,
                share_disabled,
                cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.run_share_action(share_action, cx);
                }),
            ))
            .into_any_element()
    }

    /// File size / resolution / date, falling back to the path when the entry has no size yet.
    fn meta_line(&self) -> String {
        let clip = &self.clip;
        let mut out = if clip.size_bytes > 0 {
            format_bytes(clip.size_bytes)
        } else {
            clip.path.clone()
        };
        if let Some(height) = clip.height {
            // Encoders pad 1080p to 1088 for the chroma grid; show what people recognize.
            let height = if height == 1088 { 1080 } else { height };
            out.push_str(&format!(" · {height}p"));
        }
        if let Some(date) = short_date(&clip.stem) {
            out.push_str(" · ");
            out.push_str(&date);
        }
        out
    }

    fn video(&self, height: f32, cover: bool, cx: &mut Context<Self>) -> AnyElement {
        let body: AnyElement = if let Some(image) = &self.preview {
            fitted_image(image.clone(), NO_CORNERS, cover)
        } else {
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p_3()
                .text_size(px(FS_SM))
                .text_color(rgb(MUTED))
                .child(
                    self.error
                        .clone()
                        .unwrap_or_else(|| "Loading video…".into()),
                )
                .into_any_element()
        };

        // A paused frame gets a quiet play badge so the surface reads as clickable.
        let badge = (!self.playing && self.preview.is_some() && self.error.is_none()).then(|| {
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(54.0))
                        .rounded_full()
                        .bg(rgba(0x09090BC0))
                        .border_1()
                        .border_color(rgba(BORDER))
                        .child(icon_element(Icon::Play, rgb(TEXT), 20.0)),
                )
        });

        div()
            .id("player-video")
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .w_full()
            .h(px(height))
            .overflow_hidden()
            .bg(rgb(SURFACE_DEEP))
            .cursor_pointer()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_play(cx)))
            .child(body)
            .children(badge)
            .into_any_element()
    }

    fn seek_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let ready = self.error.is_none() && self.duration_ms > 0;
        let duration_s = (self.duration_ms as f32 / 1000.0).max(0.001);
        let entity = cx.entity().downgrade();
        let on_change = move |raw: f32, _committed: bool, _: &mut Window, app: &mut gpui::App| {
            let _ = entity.update(app, |this, cx| {
                let ms = (raw.max(0.0) * 1000.0).round() as u64;
                this.seek_to(ms, cx);
            });
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .flex_1()
            .min_w(px(0.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(slider(
                        "player-seek",
                        self.playhead_ms as f32 / 1000.0,
                        0.0,
                        duration_s,
                        !ready,
                        on_change,
                    )),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(FS_CAP))
                    .text_color(rgb(MUTED))
                    .font(tabular_font())
                    .child(format!(
                        "{} / {}",
                        fmt_clock(self.playhead_ms),
                        fmt_clock(self.duration_ms)
                    )),
            )
            .into_any_element()
    }

    /// The volume button, with its slider in a well that floats above it while hovered or after
    /// a click on the icon.
    fn volume(&self, cx: &mut Context<Self>) -> AnyElement {
        let enabled = self.has_audio && self.error.is_none();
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
            .id("player-volume")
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
                    .id("player-volume-popover")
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
                "player-mute",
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

    fn footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let core = self.core.clone();
        let path = self.clip.path.clone();
        div()
            .flex()
            .items_center()
            .gap_2()
            .flex_shrink_0()
            .h(px(FOOTER_HEIGHT))
            .px(px(12.0))
            .border_t_1()
            .border_color(rgba(BORDER))
            .rounded_b(px(RADIUS))
            .bg(rgb(SURFACE))
            .child(icon_button(
                "player-play",
                if self.playing { Icon::Pause } else { Icon::Play },
                if self.playing { "Pause" } else { "Play" },
                false,
                self.error.is_some(),
                cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_play(cx)),
            ))
            .child(self.seek_bar(cx))
            .child(self.volume(cx))
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(1.0))
                    .h(px(18.0))
                    .bg(rgba(BORDER)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .child(icon_button(
                        "player-trim",
                        Icon::Cut,
                        "Trim",
                        false,
                        self.error.is_some(),
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            let clip = this.clip.clone();
                            cx.emit(PlayerEvent::Trim(clip));
                        }),
                    ))
                    .child(icon_button(
                        "player-reveal",
                        Icon::FolderOpen,
                        "Open folder",
                        false,
                        false,
                        move |_, _, _| {
                            if let Err(e) = core.reveal_clip(&path) {
                                log(&format!("Couldn't reveal the clip: {e}"));
                            }
                        },
                    ))
                    .child(icon_button(
                        "player-rename",
                        Icon::Edit,
                        "Rename",
                        false,
                        false,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            cx.emit(PlayerEvent::Rename(this.clip.path.clone()));
                        }),
                    ))
                    .child(icon_button(
                        "player-delete",
                        Icon::Delete,
                        "Delete",
                        true,
                        false,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            cx.emit(PlayerEvent::Delete(this.clip.path.clone()));
                        }),
                    )),
            )
            .into_any_element()
    }
}

impl Render for PlayerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some((image, pts_ms)) = self.pending_frame.take() {
            if let Some(previous) = self.preview.replace(image) {
                let _ = window.drop_image(previous);
            }
            if self.playing {
                self.playhead_ms = pts_ms;
            }
        }
        for image in std::mem::take(&mut self.replaced) {
            let _ = window.drop_image(image);
        }

        let max_video_height =
            (f32::from(window.bounds().size.height) - 64.0 - HEADER_HEIGHT - FOOTER_HEIGHT)
                .clamp(80.0, 460.0);
        let aspect = self
            .preview
            .as_ref()
            .and_then(|img| {
                let sz = img.size(0);
                (sz.height.0 > 0).then(|| sz.width.0 as f32 / sz.height.0 as f32)
            })
            .unwrap_or(16.0 / 9.0);
        let natural_height = CARD_WIDTH / aspect;
        let video_height = natural_height.min(max_video_height).round();
        let cover_video = natural_height <= max_video_height + 2.0;

        div()
            .id("player-scrim")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(OVERLAY))
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    cx.emit(PlayerEvent::Close);
                }),
            )
            .child(
                div()
                    .id("player-card")
                    .flex()
                    .flex_col()
                    .w(px(CARD_WIDTH))
                    .rounded(px(RADIUS))
                    .bg(rgb(SURFACE))
                    .shadow(vec![BoxShadow {
                        color: hsla(0.0, 0.0, 0.0, 0.55),
                        offset: point(px(0.0), px(8.0)),
                        blur_radius: px(24.0),
                        spread_radius: px(0.0),
                    }])
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(self.header(cx))
                    .child(self.video(video_height, cover_video, cx))
                    .child(self.footer(cx)),
            )
    }
}

impl Drop for PlayerView {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.send(PlayerCommand::Stop);
    }
}

// ---- helpers ------------------------------------------------------------------------------

/// Vertical volume slider for the popover: the slider rail rotated onto the Y axis, bottom = 0.
/// Mirrors [`slider`] so it drags and commits the same way.
pub(crate) fn vertical_slider(
    value: f32,
    disabled: bool,
    on_change: impl Fn(f32, bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    const ID: &str = "player-volume-slider";
    const HIT: f32 = 88.0;
    const WIDTH: f32 = 20.0;
    const RAIL: f32 = 4.0;
    const THUMB: f32 = 12.0;

    let fraction = value.clamp(0.0, 1.0);
    let track: Rc<RefCell<Option<Bounds<Pixels>>>> = Rc::default();
    let on_change = Rc::new(on_change);
    let emit: Rc<dyn Fn(Point<Pixels>, bool, &mut Window, &mut App)> = Rc::new({
        let track = track.clone();
        let on_change = on_change.clone();
        move |position: Point<Pixels>, committed: bool, window: &mut Window, cx: &mut App| {
            let Some(bounds) = *track.borrow() else { return };
            let height = (f32::from(bounds.size.height) - THUMB).max(1.0);
            let from_bottom = f32::from(bounds.origin.y) + f32::from(bounds.size.height)
                - THUMB / 2.0
                - f32::from(position.y);
            on_change((from_bottom / height).clamp(0.0, 1.0), committed, window, cx);
        }
    });

    let rail = |fill: u32| {
        div()
            .absolute()
            .left(px((WIDTH - RAIL) / 2.0))
            .w(px(RAIL))
            .rounded_full()
            .bg(rgb(fill))
    };

    div()
        .id(ID)
        .relative()
        .flex_shrink_0()
        .w(px(WIDTH))
        .h(px(HIT))
        .cursor_pointer()
        .when(disabled, |el| el.opacity(0.45).cursor_not_allowed())
        .when(!disabled, |el| {
            let down = emit.clone();
            el.on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                start_slider_drag(ID);
                down(ev.position, false, window, cx);
            })
        })
        .when(!disabled, |el| el.child(slider_drag_canvas(ID, track, emit)))
        .child(
            // Rail and thumb share one inset box, so `fraction` runs between the two thumb
            // centres and the thumb never hangs past either end.
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(px(THUMB / 2.0))
                .bottom(px(THUMB / 2.0))
                .child(rail(CONTROL).top_0().bottom_0())
                .child(
                    rail(ACCENT)
                        .bottom_0()
                        .h(relative(fraction)),
                )
                .child(
                    div()
                        .absolute()
                        .left(px((WIDTH - THUMB) / 2.0))
                        .bottom(relative(fraction))
                        .mb(px(-THUMB / 2.0))
                        .size(px(THUMB))
                        .rounded_full()
                        .bg(rgb(TEXT)),
                ),
        )
        .into_any_element()
}

pub fn fmt_clock(ms: u64) -> String {
    let total = ms / 1000;
    let minutes = total / 60;
    let seconds = total % 60;
    format!("{minutes}:{seconds:02}")
}
