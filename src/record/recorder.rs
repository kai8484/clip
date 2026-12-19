//! Recording thread: capture -> NV12 -> encoder -> in-memory packet ring; saves clips on demand.
//! Wakes at `fps` Hz using a high-resolution waitable timer.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};

use super::audio::{self, Audio, AudioBlock, AudioBuf, Source};
use super::capture::{Aim, Capture};
use super::clock::{now_100ns, Timer};
use super::convert::Converter;
use super::encoder::{Encoder, Packet, HOLD_INTERVAL};
use super::{game, mux};
use crate::config::{AudioChannel, CaptureMode, Config};
use crate::log::log;
use crate::mf::{frames_at, Mf};
use crate::ui_kit::sound;

pub enum Cmd {
    Save,
    /// Config updates that do not require restarting video capture (length, audio, sound, folder).
    Update(Config),
    Stop,
}

pub enum Event {
    Started(String),
    Saved(std::path::PathBuf),
    SaveFailed(String),
    Error(String),
    /// Detected game executable changed (without `.exe`).
    Game(Option<String>),
}

pub type Notify = Arc<dyn Fn(Event) + Send + Sync>;

pub struct Recorder {
    tx: mpsc::Sender<Cmd>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Recorder {
    pub fn start(cfg: Config, notify: Notify) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("clip-rec".into())
            .spawn(move || thread_main(cfg, rx, notify))
            .ok();
        Self { tx, handle }
    }

    pub fn save(&self) -> bool {
        self.tx.send(Cmd::Save).is_ok()
    }

    pub fn update(&self, cfg: Config) {
        let _ = self.tx.send(Cmd::Update(cfg));
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Stop);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

enum End {
    Stop,
    /// "Games only" mode with no active game: release capture & encoder until a game starts.
    Idle,
    /// Restart capturing this monitor (the detected game's monitor).
    Restart(HMONITOR),
}

struct WaitStop;

fn wait_for_game(cfg: &mut Config, rx: &Receiver<Cmd>, notify: &Notify) -> std::result::Result<Option<HMONITOR>, WaitStop> {
    let t0 = now_100ns();
    let mut game = game::Detector::default();
    game.poll(0);
    if game.pid().is_some() {
        return Ok(game.monitor());
    }
    notify(Event::Game(None));
    log("waiting for a game (GPU idle)");
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => return Err(WaitStop),
            Ok(Cmd::Save) => {
                notify(Event::SaveFailed("No game is running right now".into()));
            }
            Ok(Cmd::Update(c)) => {
                *cfg = c;
                if cfg.capture_mode == CaptureMode::Screen {
                    return Ok(None);
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                let now = now_100ns() - t0;
                game.poll(now);
                if game.pid().is_some() {
                    return Ok(game.monitor());
                }
            }
        }
    }
}

// The recorder thread owns these across capture restarts. Recorder::drop joins it.
#[derive(Default)]
struct PendingSaves(Vec<std::thread::JoinHandle<()>>);

impl Drop for PendingSaves {
    fn drop(&mut self) {
        for handle in self.0.drain(..) {
            let _ = handle.join();
        }
    }
}

fn thread_main(mut cfg: Config, rx: Receiver<Cmd>, notify: Notify) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    let mut saves = PendingSaves::default();
    let mut target = None;
    loop {
        if cfg.capture_mode == CaptureMode::GamesOnly && target.is_none() {
            match wait_for_game(&mut cfg, &rx, &notify) {
                Ok(m) => target = m,
                Err(WaitStop) => break,
            }
        }
        match session(&mut cfg, &rx, &notify, target.take(), &mut saves) {
            Ok(End::Stop) => break,
            Ok(End::Idle) => continue,
            Ok(End::Restart(m)) => target = Some(m),
            Err(e) => {
                log(&format!("capture error: {e:?}"));
                // Notify each retry failure; the tray shows a balloon only when entering error state.
                notify(Event::Error(e.to_string()));
                match rx.recv_timeout(Duration::from_secs(3)) {
                    Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                    Ok(Cmd::Update(c)) => cfg = c,
                    Ok(Cmd::Save) => {
                        notify(Event::SaveFailed("clip isn't recording right now".into()));
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
        }
    }
}

/// Delay between triggering the save cue sound and its arrival in desktop loopback (100 ns);
/// muted from the desktop audio channel alongside the cue duration.
const SOUND_LATENCY: i64 = 2_050_000;

/// Retry interval for an audio source that failed to open (100 ns = 5 s).
const AUDIO_RETRY: i64 = 50_000_000;

/// Single audio channel (game, desktop, or microphone) with its own ring buffer.
#[derive(Default)]
struct Channel {
    audio: Option<Audio>,
    buf: AudioBuf,
    /// Sources that failed to open and the earliest timestamp to retry them.
    failed: Vec<(Source, i64)>,
}

impl Channel {
    /// Ensures `want` (or `fallback`) is open. Opens the new source before dropping the old one
    /// so a failed retry never cuts off currently recording audio.
    fn sync(&mut self, want: Option<Source>, fallback: Option<Source>, now: i64, name: &str) {
        // Fast path on every capture frame: already recording the primary requested source.
        if let (Some(a), Some(w)) = (&self.audio, &want) {
            if a.source == *w {
                return;
            }
        }
        let sources = [want, fallback];
        let sources = || sources.iter().flatten();
        if sources().next().is_none() {
            if self.audio.is_some() {
                self.audio = None;
                self.buf = AudioBuf::default();
            }
            self.failed.clear();
            return;
        }
        // Only retain failures for currently requested sources (don't accumulate old games).
        self.failed.retain(|(s, _)| sources().any(|w| w == s));
        for src in sources() {
            if self.audio.as_ref().is_some_and(|a| a.source == *src) {
                return;
            }
            if self.failed.iter().any(|(s, at)| s == src && now < *at) {
                continue;
            }
            match Audio::open(src.clone()) {
                Ok(a) => {
                    log(&format!("audio {name}: {src:?}"));
                    self.failed.retain(|(s, _)| s != src);
                    self.audio = Some(a);
                    return;
                }
                Err(e) => match self.failed.iter_mut().find(|(s, _)| s == src) {
                    Some(f) => f.1 = now + AUDIO_RETRY,
                    None => {
                        log(&format!("failed to open audio {name} ({src:?}): {e}"));
                        self.failed.push((src.clone(), now + AUDIO_RETRY));
                    }
                },
            }
        }
        self.audio = None;
    }

    fn poll(&mut self, t0: i64) {
        if let Some(a) = self.audio.as_mut() {
            if let Err(e) = a.poll(&mut self.buf, t0) {
                log(&format!("audio: {e}"));
                self.audio = None;
            }
        }
    }
}

struct AudioState {
    game_ch: Channel,
    desktop: Channel,
    mic: Channel,
    game: game::Detector,
    next_check: i64,
    /// Time windows (100 ns) where the save cue played, muted from desktop audio.
    masks: Vec<(i64, i64)>,
}

impl AudioState {
    fn sync(&mut self, cfg: &Config, now: i64) {
        if now >= self.next_check {
            self.next_check = now + 30_000_000;
            // Reopen system loopback if the default output device changed.
            if let Some(a) = &self.desktop.audio {
                if a.source == Source::System && a.device_id != audio::current_default_id() {
                    self.desktop.audio = None;
                }
            }
        }
        let pid = self.game.pid();
        let game = pid.filter(|_| cfg.audio_enabled(AudioChannel::Game)).map(Source::Only);
        self.game_ch.sync(game, None, now, "game");
        // Skip cloning `mic_device` on every capture frame when the mic is already open on it.
        let mic_already_ok = cfg.audio_enabled(AudioChannel::Mic)
            && matches!(&self.mic.audio, Some(a) if matches!(&a.source, Source::Mic(id) if id == &cfg.mic_device));
        if !mic_already_ok {
            self.mic.sync(
                cfg.audio_enabled(AudioChannel::Mic).then(|| Source::Mic(cfg.mic_device.clone())),
                None,
                now,
                "microphone",
            );
        }
        // Desktop = everything except the game; fall back to full system if exclusion fails.
        let (desk, fallback) = match pid {
            Some(p) => (Source::AllBut(p), Some(Source::System)),
            None => (Source::System, None),
        };
        let on = cfg.audio_enabled(AudioChannel::Desktop);
        self.desktop.sync(on.then_some(desk), fallback.filter(|_| on), now, "desktop");
    }
}

/// Monitor tracking interval (100 ns).
const AIM_EVERY: i64 = 2_500_000;

/// Delay after creating a `Converter` before logging the image brightness check (100 ns).
const PROBE_AFTER: i64 = 20_000_000;

fn scaled_size(src_w: u32, src_h: u32, max_h: u32) -> (u32, u32) {
    if max_h == 0 || src_h <= max_h {
        return ((src_w & !1).max(2), (src_h & !1).max(2));
    }
    let out_h = (max_h & !1).max(2);
    let out_w = ((src_w as f64 * out_h as f64 / src_h as f64).round() as u32 & !1).max(2);
    (out_w, out_h)
}

/// Drains pending commands without blocking. `Some(End::Stop)` means the session must end.
fn drain_commands(
    cfg: &mut Config,
    rx: &Receiver<Cmd>,
    buf: &mut PacketRing,
    enc: &Encoder,
    au: &mut AudioState,
    t0: i64,
    frame_dur: i64,
    notify: &Notify,
    saves: &mut PendingSaves,
) -> Option<End> {
    loop {
        match rx.try_recv() {
            Ok(Cmd::Stop) | Err(TryRecvError::Disconnected) => return Some(End::Stop),
            Ok(Cmd::Save) => {
                let now = now_100ns() - t0;
                if save_clip(cfg, buf, enc, au, now, frame_dur, notify, saves) && cfg.sound_on_save {
                    sound::play_saved(cfg.sound_volume);
                    au.masks.push((now, now + sound::SAVED_LEN + SOUND_LATENCY));
                }
            }
            Ok(Cmd::Update(c)) => {
                *cfg = c;
                au.sync(cfg, now_100ns() - t0);
            }
            Err(TryRecvError::Empty) => return None,
        }
    }
}

/// Periodic monitor aim: adopts the game monitor when it appears or moves (at its native
/// resolution). `Some(End::Restart)` means the session must restart on that monitor.
fn aim_at_game(
    cap: &mut Capture,
    au: &AudioState,
    game_monitor: &mut Option<HMONITOR>,
    next_aim: &mut i64,
    now: i64,
) -> Option<End> {
    if now < *next_aim {
        return None;
    }
    *next_aim = now + AIM_EVERY;
    let gm = au.game.monitor();
    let native = gm.is_some() && gm != *game_monitor;
    *game_monitor = gm;
    let monitor = gm.or_else(game::active_monitor)?;
    match cap.aim(monitor, native) {
        Aim::Restart => Some(End::Restart(monitor)),
        Aim::Same | Aim::Switched => None,
    }
}

/// None denotes the black privacy frame. A desktop update or visibility
/// transition always goes through immediately, even during a long static run.
#[derive(Default)]
struct Cadence {
    last: Option<(Option<u64>, i64)>,
}

impl Cadence {
    /// If the last frame has been returned and we have an input credit,
    /// no encoder events are needed until the next submission.
    fn needs_poll(&self, enc: &Encoder, now: i64) -> bool {
        enc.pending_input == 0 || self.last.is_none_or(|(_, sent)| !enc.can_hold(sent, now))
    }

    fn wake(&self, next: i64, frame: i64, fps: u32, visible: bool) -> i64 {
        if visible {
            return next;
        }
        let check = next + frame * (fps / 15).saturating_sub(1) as i64;
        // A 15 Hz visibility check does not evenly divide the 2 Hz refresh.
        // Wake on the actual refresh frame to keep keyframes on the same grid.
        match self.last {
            Some((None, sent)) => check.min((sent + frame * i64::from(fps / 2)).max(next)),
            _ => next,
        }
    }

    fn due(&mut self, source: Option<u64>, pts: i64, frame: i64, ready: bool) -> bool {
        if let Some((prev, sent)) = self.last {
            // Round to the frame grid (30 fps is 333333 ticks). Keep feeding
            // drivers that buffer input or fail to honor forced keyframes.
            if source == prev && pts - sent + frame / 2 < HOLD_INTERVAL && ready {
                return false;
            }
        }
        self.last = Some((source, pts));
        true
    }
}

/// `restarted`: game monitor that triggered a restart (already opened at its resolution).
fn session(cfg: &mut Config, rx: &Receiver<Cmd>, notify: &Notify, restarted: Option<HMONITOR>, saves: &mut PendingSaves) -> Result<End> {
    // Held for the session only: Media Foundation (and its thread pool) is idle while waiting for a game.
    let _mf = Mf::init();
    let fps = cfg.fps.max(1);
    let frame_dur = 10_000_000i64 / fps as i64;

    let mut game = game::Detector::default();
    game.poll(0);
    // Target monitor: game monitor, else active window monitor, else primary.
    let mut cap = Capture::new(restarted.or_else(|| game.monitor()).or_else(game::active_monitor))?;
    let (w, h) = scaled_size(cap.width, cap.height, cfg.max_height);
    let mut enc = Encoder::new(&cap.device, cap.luid, w, h, fps, cfg.bitrate_mbps * 1_000_000, cfg.codec)?;
    log(&format!(
        "recording {} at {w}x{h} @ {fps} fps, {} {} Mbps, buffer {} s, encoder: {}",
        cap.describe(),
        enc.codec_label(),
        cfg.bitrate_mbps,
        cfg.seconds,
        enc.name
    ));
    notify(Event::Started(enc.name.clone()));

    let mut conv: Option<Converter> = None;
    let mut cadence = Cadence::default();
    let timer = Timer::new();
    let t0 = now_100ns();
    let mut au = AudioState {
        game_ch: Channel::default(),
        desktop: Channel::default(),
        mic: Channel::default(),
        game,
        next_check: 0,
        masks: Vec::new(),
    };
    notify(Event::Game(au.game.name()));
    let mut game_monitor = restarted;
    let mut next_aim = 0i64;
    // When to run the image sanity check for the current monitor (once per `Converter`).
    let mut probe_at: Option<i64> = None;
    au.sync(cfg, 0);
    let mut next_frame = 0i64;
    let mut buf = PacketRing::default();
    // Index (from the front) of the next keyframe after the front one; kept across frames so
    // trimming does not rescan the whole retention ring every frame.
    let mut next_key: Option<usize> = None;
    let mut out = Vec::new();

    loop {
        if let Some(end) = drain_commands(cfg, rx, &mut buf, &enc, &mut au, t0, frame_dur, notify, saves) {
            return Ok(end);
        }
        let keep = cfg.seconds as i64 * 10_000_000;

        let now = now_100ns() - t0;
        if au.game.poll(now) {
            let name = au.game.name();
            log(&format!("detected game: {}", name.as_deref().unwrap_or("none")));
            notify(Event::Game(name));
        }
        if cfg.capture_mode == CaptureMode::GamesOnly && au.game.pid().is_none() {
            log("no active game: pausing capture until a game starts");
            return Ok(End::Idle);
        }
        if let Some(end) = aim_at_game(&mut cap, &au, &mut game_monitor, &mut next_aim, now) {
            return Ok(end);
        }
        // Drain encoder events first so a busy encoder costs no desktop texture copy.
        if cadence.needs_poll(&enc, now) {
            enc.poll(&mut out)?;
            buf.slots.extend(out.drain(..));
        }

        // Alt-tabbed in "Games only" mode: the frame would be replaced by black anyway, so skip
        // `AcquireNextFrame`/`CopyResource` and let the GPU go idle.
        let visible = cfg.capture_mode == CaptureMode::Screen || au.game.visible();
        if now >= next_frame && enc.pending_input > 0 && (conv.is_none() || visible) {
            cap.poll(now)?;
        }
        if let Some(f) = &cap.latest {
            if !conv.as_ref().is_some_and(|c| c.is_for(f)) {
                conv = Some(Converter::new(&cap.device, &cap.context, f, w, h, fps, 8)?);
                probe_at = Some(now + PROBE_AFTER);
            }
        }
        au.sync(cfg, now);
        // Trim before polling so a long silence/sleep gap (thousands of blocks) is dropped on arrival.
        let a_min = frames_at(now - keep - 20_000_000);
        au.game_ch.buf.trim_before(a_min);
        au.desktop.buf.trim_before(a_min);
        au.mic.buf.trim_before(a_min);
        au.game_ch.poll(t0);
        au.desktop.poll(t0);
        au.mic.poll(t0);

        if now >= next_frame {
            let pts = (now / frame_dur) * frame_dur;
            if let Some(c) = conv.as_mut() {
                // Only convert if the encoder requested input; skip frame if encoder is busy.
                let seq = cap.frame_seq;
                let ready = !cadence.needs_poll(&enc, now);
                if enc.pending_input > 0 && cadence.due(visible.then_some(seq), pts, frame_dur, ready) {
                    let tex = if visible { c.convert(seq)? } else { c.black()? };
                    if visible && probe_at.is_some_and(|t| now >= t) {
                        probe_at = None;
                        log(&c.probe(&tex));
                    }
                    enc.feed(&tex, pts, frame_dur)?;
                } else if enc.pending_input > 0 {
                    // Only stretch a confirmed duplicate, never a stalled encoder.
                    buf.held_until = pts + frame_dur;
                }
            }
            next_frame = pts + frame_dur;
        }

        // Bound the window by the clip length.
        trim_video(&mut buf, now - keep, &mut next_key);
        au.masks.retain(|m| m.1 > now - keep - 20_000_000);

        // Hidden windows need no desktop polling. Keep checking for a return
        // at least every 67 ms, and continue draining audio and encoder events.
        let wake = cadence.wake(next_frame, frame_dur, fps, visible);
        timer.sleep(wake - (now_100ns() - t0));
    }
}

/// A save shares the encoder's immutable payloads with the live ring.
#[derive(Default)]
struct PacketRing {
    slots: VecDeque<Packet>,
    held_until: i64,
}

impl PacketRing {
    fn last_duration(&self, newest: i64, frame: i64) -> i64 {
        frame.max(self.held_until - newest)
    }

    #[cfg(test)]
    fn push(&mut self, data: &[u8], pts: i64, key: bool) {
        self.slots.push_back(Packet { data: Arc::from(data), pts, key });
    }

    fn front(&self) -> Option<&Packet> {
        self.slots.front()
    }

    fn pop_front(&mut self) {
        self.slots.pop_front();
    }

    fn len(&self) -> usize {
        self.slots.len()
    }

    fn pts(&self, i: usize) -> i64 {
        self.slots[i].pts
    }

    fn drain_front(&mut self, n: usize) {
        self.slots.drain(..n);
    }

    fn iter(&self) -> std::collections::vec_deque::Iter<'_, Packet> {
        self.slots.iter()
    }

    /// PTS of the newest buffered packet (100 ns ticks).
    fn newest(&self) -> Option<i64> {
        self.slots.back().map(|p| p.pts)
    }

    /// Packets in `[min_pts, end_pts]`, starting at the keyframe that decodes `min_pts`.
    fn read_range(&self, min_pts: i64, end_pts: i64) -> Vec<Packet> {
        // The recorder disables B frames. Search timestamps first, then walk
        // back only to the preceding keyframe (key flags are not sorted).
        let split = self.slots.partition_point(|p| p.pts <= min_pts);
        let start = self.slots.range(..split)
            .rposition(|p| p.key)
            .or_else(|| self.iter().position(|p| p.key));
        let Some(start) = start else { return Vec::new() };
        let end = self.slots.partition_point(|p| p.pts <= end_pts);
        self.slots.range(start..end.max(start)).cloned().collect()
    }
}

/// Drops complete GOPs outside the retention window. `next_key` caches the index (from the front)
/// of the second keyframe, so the common frame only checks one packet instead of walking the ring.
fn trim_video(p: &mut PacketRing, min_pts: i64, next_key: &mut Option<usize>) {
    while p.front().is_some_and(|f| !f.key) {
        p.pop_front();
        if let Some(n) = next_key.as_mut() {
            *n = n.saturating_sub(1);
        }
    }
    loop {
        let second = match *next_key {
            Some(i) if i < p.len() => i,
            _ => {
                *next_key = p.iter().skip(1).position(|x| x.key).map(|i| i + 1);
                match *next_key {
                    Some(i) => i,
                    None => return,
                }
            }
        };
        if p.pts(second) > min_pts {
            return;
        }
        p.drain_front(second);
        *next_key = None;
    }
}

/// Mixer settings copied for the save thread (volume 0 = channel off).
#[derive(Clone, Copy)]
struct MixSettings {
    game: f32,
    mic: f32,
    desktop: f32,
}

impl MixSettings {
    fn new(cfg: &Config) -> Self {
        Self {
            game: if cfg.audio_enabled(AudioChannel::Game) { cfg.game_volume as f32 / 100.0 } else { 0.0 },
            mic: if cfg.audio_enabled(AudioChannel::Mic) { cfg.mic_volume as f32 / 100.0 } else { 0.0 },
            desktop: if cfg.audio_enabled(AudioChannel::Desktop) { cfg.desktop_volume as f32 / 100.0 } else { 0.0 },
        }
    }
}

/// Snapshot of an `AudioBuf` window: `Arc` clones of the live blocks, so mixing on the mux thread
/// never touches the ring buffer the capture thread keeps writing to, and nothing is copied.
struct AudioWindow {
    /// Blocks overlapping the window, in timeline order.
    blocks: Vec<AudioBlock>,
}

impl AudioWindow {
    /// Shares the part of `buf` at or after frame `from`.
    fn snapshot(buf: &AudioBuf, from: i64) -> Self {
        Self { blocks: buf.snapshot_blocks(from) }
    }

    /// Same contract as `AudioBuf::mix_into`, mixing the snapshot instead of the live ring.
    fn mix_into(&self, out: &mut [f32], from: i64, gain: f32) {
        let end = from + (out.len() / 2) as i64;
        let first = self.blocks.partition_point(|b| b.start + (b.samples.len() / 2) as i64 <= from);
        for b in &self.blocks[first..] {
            if b.start >= end {
                break;
            }
            audio::mix_slice(out, b.start, &b.samples, from, gain);
        }
    }
}

/// Everything a save needs from the audio pipeline, snapshotted on the capture thread so that
/// mixing and muxing run on the save thread.
struct AudioSnapshot {
    game: AudioWindow,
    mic: AudioWindow,
    desktop: AudioWindow,
    /// Time windows (100 ns) where the save cue played, muted from desktop audio.
    masks: Vec<(i64, i64)>,
    settings: MixSettings,
}

impl AudioSnapshot {
    fn capture(cfg: &Config, au: &AudioState, from: i64) -> Self {
        Self {
            game: AudioWindow::snapshot(&au.game_ch.buf, from),
            mic: AudioWindow::snapshot(&au.mic.buf, from),
            desktop: AudioWindow::snapshot(&au.desktop.buf, from),
            masks: au.masks.clone(),
            settings: MixSettings::new(cfg),
        }
    }
}

#[cfg(test)]
pub(super) fn benchmark_audio(frames: usize, active: bool) -> Option<Vec<i16>> {
    let mut buf = AudioBuf::default();
    let pcm: Vec<i16> = (0..frames).flat_map(|i| {
        let sample = if active { ((i as f32 * 0.057596).sin() * 12000.0) as i16 } else { 0 };
        [sample, sample]
    }).collect();
    buf.push_at(0, Some(&pcm), frames);
    let snap = AudioSnapshot {
        game: AudioWindow::snapshot(&buf, 0),
        mic: AudioWindow { blocks: vec![] },
        desktop: AudioWindow { blocks: vec![] },
        masks: vec![],
        settings: MixSettings { game: 1.0, mic: 0.0, desktop: 0.0 },
    };
    mixed_audio(&snap, 0, frames as i64)
}

/// Mixes game, microphone, and desktop audio with configured volumes (masking out the save cue
/// on the desktop channel). Runs in short blocks on the save thread: a first pass finds the peak,
/// a second writes straight into one `Vec<i16>`, so no clip-length float buffer is ever kept.
/// Returns None when every output sample would quantize to zero.
fn mixed_audio(snap: &AudioSnapshot, from: i64, to: i64) -> Option<Vec<i16>> {
    const CHUNK: usize = 4096; // frames per block
    let n = (to - from).max(0) as usize;
    let s = snap.settings;
    if (s.game == 0.0 || snap.game.blocks.is_empty())
        && (s.mic == 0.0 || snap.mic.blocks.is_empty())
        && (s.desktop == 0.0 || snap.desktop.blocks.is_empty())
    {
        return None;
    }
    // Intervals on the desktop track where the save cue did not play (masks are already sorted).
    let frame = |t: i64| ((frames_at(t) - from).max(0) as usize).min(n);
    let mut desktop = Vec::new();
    let mut at = 0;
    for (a, b) in snap.masks.iter().map(|&(a, b)| (frame(a), frame(b))).chain([(n, n)]) {
        if a > at {
            desktop.push((at, a));
        }
        at = at.max(b);
    }

    // Pass 1: peak of the mixed signal. If overall audio is quiet (e.g., low in-game volume
    // compensated by headphones), the clip is auto-boosted with one uniform gain (capped at +30 dB
    // so true silence doesn't amplify noise).
    let mut buf = vec![0f32; CHUNK * 2];
    let mut peak = 0f32;
    for c0 in (0..n).step_by(CHUNK) {
        let c1 = (c0 + CHUNK).min(n);
        let mix = &mut buf[..(c1 - c0) * 2];
        mix.fill(0.0);
        mix_block(snap, &desktop, from + c0 as i64, c0, c1, mix);
        for x in mix {
            peak = peak.max(x.abs());
        }
        // Later peaks cannot change unity gain.
        if peak >= 4096.0 {
            break;
        }
    }
    // Threshold & target on i16 scale: 4096 = 32/255 (-18 dBFS), 23118 = 180/255.
    let gain = if peak >= 4096.0 || peak == 0.0 { 1.0 } else { (23118.0 / peak).min(32.0) };
    // The i16 conversion below truncates toward zero. Check after boosting so
    // quiet signals survive, including a single sample at the end of the clip.
    if peak * gain < 1.0 {
        return None;
    }
    if gain > 1.0 {
        log(&format!(
            "quiet audio (peak {:.0}/255): boosting clip ×{gain:.1}",
            peak / 128.0
        ));
    }

    // A single unmasked track at unity is already in the output format.
    let tracks = [
        (&snap.game, s.game, false),
        (&snap.mic, s.mic, false),
        (&snap.desktop, s.desktop, !snap.masks.is_empty()),
    ];
    let mut active = tracks.into_iter().filter(|(track, volume, _)| *volume > 0.0 && !track.blocks.is_empty());
    if let Some((track, 1.0, false)) = active.next() {
        if gain == 1.0 && active.next().is_none() {
            let mut out = vec![0; n * 2];
            for block in &track.blocks {
                let start = block.start.max(from);
                let end = (block.start + (block.samples.len() / 2) as i64).min(to);
                if start < end {
                    let src = (start - block.start) as usize * 2;
                    let dst = (start - from) as usize * 2;
                    let len = (end - start) as usize * 2;
                    out[dst..dst + len].copy_from_slice(&block.samples[src..src + len]);
                }
            }
            return Some(out);
        }
    }

    // Pass 2: write the final i16 samples directly, one block at a time.
    let mut out = Vec::with_capacity(n * 2);
    for c0 in (0..n).step_by(CHUNK) {
        let c1 = (c0 + CHUNK).min(n);
        let mix = &mut buf[..(c1 - c0) * 2];
        mix.fill(0.0);
        mix_block(snap, &desktop, from + c0 as i64, c0, c1, mix);
        out.extend(mix.iter().map(|x| (x * gain).clamp(i16::MIN as f32, i16::MAX as f32) as i16));
    }
    Some(out)
}

/// Mixes one block of `[c0, c1)` frames starting at absolute frame `f` into `mix`.
fn mix_block(snap: &AudioSnapshot, desktop: &[(usize, usize)], f: i64, c0: usize, c1: usize, mix: &mut [f32]) {
    let s = snap.settings;
    if s.game > 0.0 {
        snap.game.mix_into(mix, f, s.game);
    }
    if s.mic > 0.0 {
        snap.mic.mix_into(mix, f, s.mic);
    }
    if s.desktop > 0.0 {
        for &(a, b) in desktop {
            let (a, b) = (a.max(c0), b.min(c1));
            if a < b {
                snap.desktop.mix_into(&mut mix[(a - c0) * 2..(b - c0) * 2], f + (a - c0) as i64, s.desktop);
            }
        }
    }
}

/// Number of `_N` suffixes tried before falling back to a PID-tagged name.
const CLAIM_TRIES: u32 = 10_000;

/// Monotonic suffix for the last-resort name, so two simultaneous saves can't pick the same one.
static FALLBACK_SEQ: AtomicU32 = AtomicU32::new(1);

/// Picks `clip_<stamp>.mp4` (collision: `clip_<stamp>_<n>.mp4`) and atomically claims it with
/// `create_new`, which refuses an existing file and a dangling symlink alike — no check-then-write
/// window that a swapped-in link could exploit. Runs on the save thread, never on capture.
fn claim_clip_path(dir: &Path, stamp: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    reject_reparse(dir)?;
    claim_in(dir, stamp, CLAIM_TRIES)
}

fn claim_in(dir: &Path, stamp: &str, tries: u32) -> std::io::Result<PathBuf> {
    let create = |name: String| -> std::io::Result<Option<PathBuf>> {
        let p = dir.join(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(_) => Ok(Some(p)),
            // `create_new` refuses an existing file or dangling symlink (EXISTS) and an existing
            // directory (ACCESS_DENIED on Windows); both just mean the name is taken.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(_e) if p.symlink_metadata().is_ok() => Ok(None),
            Err(e) => Err(e),
        }
    };
    for i in 1..=tries {
        let name = if i == 1 { format!("clip_{stamp}.mp4") } else { format!("clip_{stamp}_{i}.mp4") };
        if let Some(p) = create(name)? {
            return Ok(p);
        }
    }
    // Bounded last resort: a PID-tagged name always terminates, even if every suffix is taken.
    let pid = std::process::id();
    let base = FALLBACK_SEQ.load(Ordering::Relaxed);
    for n in 0..tries.max(1) {
        let seq = base.wrapping_add(n);
        if let Some(p) = create(format!("clip_{stamp}_{pid}_{seq}.mp4"))? {
            FALLBACK_SEQ.store(seq.wrapping_add(1), Ordering::Relaxed);
            return Ok(p);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("no free clip name in {}", dir.display()),
    ))
}

/// Refuses a clips folder that is a symlink/junction, so a swapped-in link can't redirect writes.
fn reject_reparse(dir: &Path) -> std::io::Result<()> {
    let md = std::fs::symlink_metadata(dir)?;
    if !md.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a folder", dir.display()),
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing to save clips into a linked folder: {}", dir.display()),
            ));
        }
    }
    #[cfg(not(windows))]
    if md.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing to save clips into a linked folder: {}", dir.display()),
        ));
    }
    Ok(())
}

/// Snapshots the clip job and hands the expensive part (audio mixing, naming, muxing) to the save
/// thread, so the real-time capture loop only reads the buffered range and PCM windows. Returns
/// `false` if the buffer holds no clip yet.
fn save_clip(
    cfg: &Config,
    buf: &PacketRing,
    enc: &Encoder,
    au: &AudioState,
    now: i64,
    frame_dur: i64,
    notify: &Notify,
    saves: &mut PendingSaves,
) -> bool {
    let fail = |m: &str| {
        notify(Event::SaveFailed(m.into()));
        false
    };
    if enc.type_blob().is_none() {
        return fail("There's no video in the buffer yet");
    }
    let Some(newest) = buf.newest() else { return fail("There's no video in the buffer yet") };
    let keep = cfg.seconds as i64 * 10_000_000;
    let pk = buf.read_range(now - keep, newest);
    let Some(base) = pk.first().map(|p| p.pts) else { return fail("There's no video in the buffer yet") };
    // The muxer derives all earlier durations from adjacent timestamps.
    let frame_dur = buf.last_duration(newest, frame_dur);
    let end = newest + frame_dur;
    log(&format!("clip: {} frames, {} keyframes", pk.len(), pk.iter().filter(|p| p.key).count()));
    if au.game.pid().is_none() {
        if cfg.audio_enabled(AudioChannel::Game) {
            log("clip has no game audio: no game was detected");
        }
        if cfg.capture_mode == CaptureMode::GamesOnly {
            log("black clip: \"Games only\" mode did not detect a fullscreen game");
        }
    }
    queue_clip(cfg, enc, pk, base, end, au, frame_dur, notify, saves)
}

/// Hands a finished packet list to the save thread: it claims the clip name, mixes audio and muxes.
fn queue_clip(
    cfg: &Config,
    enc: &Encoder,
    packets: Vec<Packet>,
    base: i64,
    end: i64,
    au: &AudioState,
    frame_dur: i64,
    notify: &Notify,
    saves: &mut PendingSaves,
) -> bool {
    let Some(video_type) = enc.type_blob() else { return false };
    // Cheap snapshots only: PCM windows, mixer settings, cue masks.
    let audio = cfg.audio_on().then(|| AudioSnapshot::capture(cfg, au, frames_at(base)));
    let dir = cfg.output_dir.clone();
    let stamp = crate::log::file_stamp();
    let thread_notify = notify.clone();
    let spawn = std::thread::Builder::new().name("clip-save".into()).spawn(move || {
        let path = match claim_clip_path(&dir, &stamp) {
            Ok(p) => p,
            Err(e) => {
                log(&format!("failed to save clip: {e:?}"));
                thread_notify(Event::SaveFailed(e.to_string()));
                return;
            }
        };
        let audio = audio.and_then(|a| mixed_audio(&a, frames_at(base), frames_at(end)));
        match mux::write(mux::Job { path, video_type, packets, base, frame_dur, audio }) {
            Ok(p) => {
                log(&format!("clip saved: {}", p.display()));
                thread_notify(Event::Saved(p));
            }
            Err(e) => {
                log(&format!("failed to save clip: {e:?}"));
                thread_notify(Event::SaveFailed(e.to_string()));
            }
        }
    });
    match spawn {
        Ok(handle) => {
            saves.0.retain(|h| !h.is_finished());
            saves.0.push(handle);
            true
        }
        Err(e) => {
            notify(Event::SaveFailed(format!("couldn't start the save thread: {e}")));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("clip_test_{}_{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn clip_names_use_date_and_time_and_are_claimed_atomically() {
        let tmp = TempDir::new("stamp");
        let dir = &tmp.0;
        let stamp = "2026-11-20_21-20-04";

        let p1 = claim_clip_path(dir, stamp).unwrap();
        assert_eq!(p1, dir.join(format!("clip_{stamp}.mp4")));
        assert!(p1.exists(), "the claimed path must exist so no second writer can take it");

        // Same second: the next save gets `_2` instead of overwriting the first clip.
        let p2 = claim_clip_path(dir, stamp).unwrap();
        assert_eq!(p2, dir.join(format!("clip_{stamp}_2.mp4")));
        assert_eq!(claim_in(dir, stamp, 3).unwrap(), dir.join(format!("clip_{stamp}_3.mp4")));

        // A missing output folder is created on demand.
        let missing = dir.join("nested").join("clips");
        assert_eq!(claim_clip_path(&missing, stamp).unwrap(), missing.join(format!("clip_{stamp}.mp4")));
    }

    #[test]
    fn claim_skips_taken_names_and_stops_at_the_attempt_bound() {
        let tmp = TempDir::new("bound");
        let dir = &tmp.0;
        let stamp = "2026-01-02_03-04-05";
        let pid = std::process::id();

        // A stale placeholder from a crashed save is never overwritten.
        std::fs::write(dir.join(format!("clip_{stamp}.mp4")), b"stale").unwrap();
        let p = claim_in(dir, stamp, 1).unwrap();
        assert!(p.exists());
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(&format!("clip_{stamp}_{pid}_")), "expected the bounded fallback, got {name}");

        // A directory squatting on a candidate name counts as taken, not as a fatal error.
        std::fs::create_dir_all(dir.join(format!("clip_{stamp}_2.mp4"))).unwrap();
        let p = claim_in(dir, stamp, 2).unwrap();
        assert!(p.exists());
        assert_ne!(p, dir.join(format!("clip_{stamp}_2.mp4")));
    }

    #[test]
    fn dangling_symlink_destination_is_not_followed() {
        let tmp = TempDir::new("symlink");
        let dir = &tmp.0;
        let stamp = "2026-02-03_04-05-06";
        let link = dir.join(format!("clip_{stamp}.mp4"));
        let target = dir.join("elsewhere.mp4");
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        #[cfg(not(windows))]
        let made = std::os::unix::fs::symlink(&target, &link).is_ok();
        if !made {
            return; // creating symlinks needs Developer Mode or admin on Windows
        }

        let p = claim_clip_path(dir, stamp).unwrap();
        assert_eq!(p, dir.join(format!("clip_{stamp}_2.mp4")));
        assert!(!target.exists(), "create_new must not follow a dangling symlink");
    }

    #[test]
    fn audio_window_snapshot_matches_the_ring_buffer() {
        let mut buf = AudioBuf::default();
        let frames = 70_000usize; // spans several 0.5 s blocks plus a tail
        let pcm: Vec<i16> = (0..frames * 2).map(|i| i as i16).collect();
        buf.push_at(100, Some(&pcm), frames);

        let from = 1_234;
        let snap = AudioWindow::snapshot(&buf, from);
        assert!(!snap.blocks.is_empty());

        let mut want = vec![0f32; 32];
        let mut got = vec![0f32; 32];
        buf.mix_into(&mut want, from + 7, 0.5);
        snap.mix_into(&mut got, from + 7, 0.5);
        assert_eq!(want, got);

        // A window starting after the buffer's end is empty, not a panic.
        let snap = AudioWindow::snapshot(&buf, 999_999);
        assert!(snap.blocks.is_empty());
    }

    #[test]
    fn cadence_preserves_motion_transitions_and_encoder_backpressure() {
        for fps in [30, 60, 120] {
            let frame = 10_000_000 / fps;
            let mut c = Cadence::default();
            for i in 0..fps {
                assert!(c.due(Some(i as u64), i * frame, frame, true));
            }
            let static_count = (fps..2 * fps).filter(|&i| c.due(None, i * frame, frame, true)).count();
            assert_eq!(static_count, 2);
            assert!(c.due(Some(0), 2 * fps * frame, frame, true));
            assert!(!c.due(Some(0), (2 * fps + 1) * frame, frame, true));
            assert!(c.due(Some(0), (2 * fps + 2) * frame, frame, false));
        }
    }

    /// Exercises the real hardware encoder with a synthetic, unchanging NV12 surface.
    #[test]
    #[ignore = "requires a desktop and a hardware H.264 encoder"]
    fn bench_static_encoder() -> Result<()> {
        let _mf = Mf::init();
        let cap = Capture::new(None)?;
        let tex = Converter::black_texture(&cap.device, 1280, 720)?;
        let mut enc = Encoder::new(&cap.device, cap.luid, 1280, 720, 30, 2_000_000, crate::config::VideoCodec::H264)?;
        let timer = Timer::new();
        let mut packets = Vec::new();
        let frame = 10_000_000 / 30;
        let mut submitted = 0;
        let start = now_100ns();
        let mut cadence = Cadence::default();
        let mut ring = PacketRing::default();
        let mut pts = 0;
        let hidden = std::env::var_os("CLIP_BENCH_HIDDEN").is_some();
        while pts < 360 * frame {
            timer.sleep(start + pts - now_100ns());
            if cadence.needs_poll(&enc, pts) {
                enc.poll(&mut packets)?;
            }
            let ready = !cadence.needs_poll(&enc, pts);
            if enc.pending_input > 0 && cadence.due((!hidden).then_some(1), pts, frame, ready) {
                enc.feed(&tex, pts, frame)?;
                submitted += 1;
            } else if enc.pending_input > 0 {
                ring.held_until = pts + frame;
            }
            pts = cadence.wake(pts + frame, frame, 30, !hidden);
        }
        enc.poll(&mut packets)?;
        let keys: Vec<_> = packets.iter().filter(|p| p.key).map(|p| p.pts).collect();
        let bytes: usize = packets.iter().map(|p| p.data.len()).sum();
        eprintln!("{} submitted={submitted} output={} bytes={bytes} keys={keys:?} last={:?}",
                  enc.name, packets.len(), packets.last().map(|p| p.pts));
        assert!(packets.last().is_some_and(|p| p.pts > 110_000_000));
        assert!(keys.len() >= 4);
        assert!(submitted <= 30, "unchanged input should be held");
        let dir = TempDir::new("static_encoder");
        let path = dir.0.join("static.mp4");
        std::fs::File::create(&path)?;
        let last = packets.last().unwrap().pts;
        let path = mux::write(mux::Job {
            path, video_type: enc.type_blob().unwrap(), packets, base: 0,
            frame_dur: ring.last_duration(last, frame), audio: None,
        })?;
        let meta = crate::trim::probe_timeline(&path).unwrap();
        assert!(meta.duration_ms.abs_diff(12_000) <= 2, "duration {} ms", meta.duration_ms);
        let mut reader = crate::trim::ClipPlayerReader::open(&path).unwrap();
        assert!(reader.seek_preview(11_500).unwrap().is_some());
        Ok(())
    }

    #[test]
    fn snapshot_bounds_include_equal_timestamps_and_skip_undecodable_prefix() {
        let mut ring = PacketRing::default();
        ring.push(&[0], 0, false);
        assert!(ring.read_range(0, 3).is_empty());
        ring.push(&[1], 2, true);
        ring.push(&[2], 2, false);
        ring.push(&[3], 3, true);
        assert!(ring.read_range(0, 1).is_empty());
        assert_eq!(ring.read_range(0, 2).len(), 2);
        assert_eq!(ring.read_range(2, 2).len(), 2);
        assert_eq!(ring.read_range(3, 3).len(), 1);
    }

    #[test]
    fn snapshot_shares_payloads_and_survives_eviction() {
        let mut ring = PacketRing::default();
        for i in 0..12 {
            ring.push(&[i as u8], i, i % 4 == 0);
        }
        let saved = ring.read_range(6, 9);
        assert_eq!(saved.len(), 6);
        assert!(Arc::ptr_eq(&saved[0].data, &ring.slots[4].data));
        ring.drain_front(12);
        ring.push(&[99], 12, true);
        for (i, packet) in saved.iter().enumerate() {
            assert_eq!(&*packet.data, &[i as u8 + 4]);
        }
    }

    #[test]
    fn mix_matches_full_window_with_gaps_masks_and_boost() {
        let mut buf = AudioBuf::default();
        buf.push_at(100, Some(&vec![100; 10000]), 5000);
        buf.push_at(6000, Some(&[4096, -32768, 8000, -1]), 2);
        for (game, desktop, masked) in [(1.0, 0.0, false), (0.0, 1.0, true), (0.5, 0.5, true),
                                         (0.0, 0.0, false), (0.01, 0.0, false)] {
            let snap = AudioSnapshot {
                game: AudioWindow::snapshot(&buf, 123),
                mic: AudioWindow { blocks: vec![] },
                desktop: AudioWindow::snapshot(&buf, 123),
                masks: if masked { vec![(0, 1_000_000)] } else { vec![] },
                settings: MixSettings { game, mic: 0.0, desktop },
            };
            let mut expected = vec![0.0f32; (6001 - 123) * 2];
            buf.mix_into(&mut expected, 123, game);
            let start = if masked { 4800 } else { 123 };
            buf.mix_into(&mut expected[(start - 123) * 2..], start as i64, desktop);
            let peak = expected.iter().fold(0f32, |p, x| p.max(x.abs()));
            let gain = if peak == 0.0 || peak >= 4096.0 { 1.0 } else { (23118.0 / peak).min(32.0) };
            let expected: Vec<i16> = expected.iter().map(|x| (x * gain) as i16).collect();
            let audible = expected.iter().any(|&sample| sample != 0);
            assert_eq!(mixed_audio(&snap, 123, 6001), audible.then_some(expected));
        }
    }

    #[test]
    fn silent_mixes_skip_aac_but_keep_one_quiet_sample() {
        assert!(benchmark_audio(8193, false).is_none());
        let mut snap = AudioSnapshot {
            game: AudioWindow { blocks: vec![] },
            mic: AudioWindow { blocks: vec![] },
            desktop: AudioWindow { blocks: vec![AudioBlock { start: 8192, samples: Arc::from([0, -1]) }] },
            masks: vec![(0, 10_000_000)],
            settings: MixSettings { game: 0.0, mic: 0.0, desktop: 1.0 },
        };
        assert!(mixed_audio(&snap, 0, 8193).is_none());
        snap.masks.clear();
        assert!(mixed_audio(&snap, 0, 8192).is_none());
        snap.settings.desktop = 0.01;
        assert!(mixed_audio(&snap, 0, 8193).is_none());
        snap.settings.desktop = 1.0 / 32.0;
        let pcm = mixed_audio(&snap, 0, 8193).unwrap();
        assert_eq!(pcm.len(), 8193 * 2);
        assert_eq!(pcm.last(), Some(&-1));
    }

    #[test]
    fn trim_video_drops_only_whole_gops_before_the_window() {
        let pk = |ring: &mut PacketRing, i: i64| ring.push(&[i as u8], i * 10, i % 4 == 0);
        let mut q = PacketRing::default();
        (0..12).for_each(|i| pk(&mut q, i));
        let mut next = None;

        // The second keyframe (40) is still inside the window: nothing is dropped.
        trim_video(&mut q, 35, &mut next);
        assert_eq!(q.front().unwrap().pts, 0);
        assert_eq!(q.len(), 12);

        // Keyframe 40 falls out: drop the GOP before it, keep the cached cursor meaningful.
        trim_video(&mut q, 45, &mut next);
        assert_eq!(q.front().unwrap().pts, 40);
        assert_eq!(q.len(), 8);

        // Pushing more keyframes must not invalidate the cursor.
        pk(&mut q, 12);
        trim_video(&mut q, 85, &mut next);
        assert_eq!(q.front().unwrap().pts, 80);
        assert_eq!(q.len(), 5);

        // A non-key front is dropped first, and the cursor follows the shift.
        let mut q2 = PacketRing::default();
        (1..8).for_each(|i| pk(&mut q2, i));
        let mut next = None;
        trim_video(&mut q2, 0, &mut next);
        assert_eq!(q2.front().unwrap().pts, 40);
        assert_eq!(q2.len(), 4);
    }

    // --- record hot-path benchmark ------------------------------------------------

    /// Allocation accounting for the benchmark (`#[global_allocator]` is test-only).
    mod alloc {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::sync::atomic::{AtomicUsize, Ordering};

        pub static ALLOCS: AtomicUsize = AtomicUsize::new(0);
        pub static BYTES: AtomicUsize = AtomicUsize::new(0);

        struct Counting;

        unsafe impl GlobalAlloc for Counting {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                ALLOCS.fetch_add(1, Ordering::Relaxed);
                BYTES.fetch_add(layout.size(), Ordering::Relaxed);
                System.alloc(layout)
            }
            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                System.dealloc(ptr, layout)
            }
            unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
                ALLOCS.fetch_add(1, Ordering::Relaxed);
                BYTES.fetch_add(new_size.saturating_sub(layout.size()), Ordering::Relaxed);
                System.realloc(ptr, layout, new_size)
            }
            unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
                ALLOCS.fetch_add(1, Ordering::Relaxed);
                BYTES.fetch_add(layout.size(), Ordering::Relaxed);
                System.alloc_zeroed(layout)
            }
        }

        #[global_allocator]
        static GLOBAL: Counting = Counting;
    }

    /// One measured component, normalized to a single second of 60 fps recording.
    #[derive(Clone, Copy, Default)]
    struct Cost {
        ns: f64,
        allocs: f64,
        bytes: f64,
    }

    fn measure(iters: usize, mut f: impl FnMut()) -> Cost {
        let counters = || (alloc::ALLOCS.load(Ordering::Relaxed), alloc::BYTES.load(Ordering::Relaxed));
        let mut run = || {
            f(); // warm up caches and one-time lazy state
            let (a0, b0) = counters();
            let t = std::time::Instant::now();
            for _ in 0..iters {
                f();
            }
            let ns = t.elapsed().as_nanos() as f64 / iters as f64;
            let (a1, b1) = counters();
            Cost {
                ns,
                allocs: (a1 - a0) as f64 / iters as f64,
                bytes: (b1 - b0) as f64 / iters as f64,
            }
        };
        // Best-of-three keeps scheduler noise out of sub-microsecond rows.
        let mut best = run();
        for _ in 0..2 {
            let c = run();
            if c.ns < best.ns {
                best.ns = c.ns;
            }
            best.allocs = best.allocs.max(c.allocs);
            best.bytes = best.bytes.max(c.bytes);
        }
        best
    }

    #[test]
    #[ignore = "release benchmark, run with --test-threads=1"]
    fn bench_save_paths() {
        use std::hint::black_box;
        let mut ring = PacketRing::default();
        let payload = vec![42u8; 48 * 1024];
        for i in 0..1800 {
            ring.push(&payload, i, i % 120 == 0);
        }
        let save = measure(5, || {
            black_box(ring.read_range(0, 1799));
        });
        eprintln!("snapshot {:.0} ns {:.0} bytes {:.0} allocations", save.ns, save.bytes, save.allocs);
        // Allow allocator noise while catching payload copies and repeated growth.
        assert!(save.bytes <= 65536.0 && save.allocs <= 2.0);
        let mut buf = AudioBuf::default();
        let pcm = vec![6000; 960];
        for i in 0..3000 {
            buf.push_at(i * 480, Some(&pcm), 480);
        }
        for active in [false, true] {
            let snap = AudioSnapshot {
                game: AudioWindow::snapshot(&buf, 0),
                mic: AudioWindow { blocks: vec![] },
                desktop: AudioWindow { blocks: vec![] },
                masks: vec![],
                settings: MixSettings { game: if active { 1.0 } else { 0.0 }, mic: 0.0, desktop: 0.0 },
            };
            let cost = measure(10, || {
                black_box(mixed_audio(&snap, 0, 30 * 48000));
            });
            eprintln!("mix active={active} {:.0} ns {:.0} bytes", cost.ns, cost.bytes);
        }
    }

    /// Production ring trimming, kept behind one call site so the benchmark body does not change
    /// when the implementation does.
    fn trim_once(ring: &mut PacketRing, min_pts: i64, next_key: &mut Option<usize>) {
        trim_video(ring, min_pts, next_key);
    }

    fn annex_b_key_frame(payload: usize) -> Vec<u8> {
        let mut f = vec![0, 0, 0, 1, 0x67, 0x11, 0, 0, 1, 0x68, 0x22, 0, 0, 1, 0x65, 0x33];
        f.resize(f.len() + payload, 0x5A);
        f
    }

    /// CPU cost of the recording thread for one second of 60 fps recording: packet ring upkeep,
    /// encoder packet intake, audio ring/downmix work and clock reads. GPU/DXGI and encoder
    /// hardware work is not included (it needs a real device), nor are Win32 window queries.
    #[test]
    #[ignore = "hot-path benchmark"]
    fn bench_record_hotpath() {
        use crate::record::audio::downmix_to_stereo;
        use crate::record::encoder::scan_frame;

        const FRAME: i64 = 10_000_000 / 60;
        const KEY_EVERY: i64 = 20_000_000; // 2 s GOP, as the encoder is configured
        const KEEP: i64 = 30 * 10_000_000; // 30 s retention
        const RING: usize = 30 * 60;

        // --- video packet ring: 60 trims/s over a full 30 s buffer -------------------
        let packet: Arc<[u8]> = Arc::from([0u8; 64]);
        let mut ring = PacketRing::default();
        for i in 0..RING as i64 {
            ring.push(&packet, i * FRAME, i % 120 == 0);
        }
        let mut now = RING as i64 * FRAME;
        let mut cursor = None;
        let ring_trim = measure(300, || {
            for _ in 0..60 {
                now += FRAME;
                ring.slots.push_back(Packet { data: packet.clone(), pts: now, key: now % KEY_EVERY < FRAME });
                trim_once(&mut ring, now - KEEP, &mut cursor);
            }
        });

        // --- encoder packet intake: encoder payload allocation + Annex-B key/param-set scan ----
        let frame = annex_b_key_frame(48 * 1024);
        let mut seq = Vec::with_capacity(64);
        // Keep five seconds of packets live during intake.
        const INTAKE_RING: usize = 5 * 60;
        let mut intake = PacketRing::default();
        for _ in 0..INTAKE_RING {
            intake.push(&frame, now, true);
        }
        let packet_intake = measure(40, || {
            for _ in 0..60 {
                seq.clear();
                let data: Arc<[u8]> = Arc::from(frame.as_slice());
                let key = scan_frame(&data, false, &mut seq);
                intake.slots.push_back(Packet { data, pts: now, key });
                if intake.len() > INTAKE_RING {
                    intake.pop_front();
                }
            }
        });

        // --- audio: 100 WASAPI packets/s pushed into the ring, trimmed every frame ---
        let pcm: Vec<i16> = (0..480 * 2).map(|i| (i as i16).wrapping_mul(37)).collect();
        let mut abuf = AudioBuf::default();
        let mut at = 0i64;
        let audio_buf = measure(300, || {
            for _ in 0..100 {
                abuf.push_at(at, Some(&pcm), 480);
                at += 480;
            }
            for _ in 0..60 {
                abuf.trim_before(at - 30 * 48_000);
            }
        });

        // --- audio reader thread: 100 x 10 ms downmix to stereo ----------------------
        let src: Vec<f32> = (0..480 * 2).map(|i| ((i as f32) * 0.01).sin() * 0.5).collect();
        let weights = [(1.0f32, 0.0f32), (0.0, 1.0)];
        let mut out = Vec::new();
        let audio_downmix = measure(40, || {
            for _ in 0..100 {
                out.clear();
                downmix_to_stereo(&src, &weights, &mut out);
            }
        });

        // --- clock: two QPC reads per frame ------------------------------------------
        let clock = measure(500, || {
            for _ in 0..120 {
                std::hint::black_box(now_100ns());
            }
        });

        let rows = [
            ("ring_trim", ring_trim),
            ("packet_intake", packet_intake),
            ("audio_buf", audio_buf),
            ("audio_downmix", audio_downmix),
            ("clock", clock),
        ];
        let total = rows.iter().fold(Cost::default(), |t, (_, c)| Cost {
            ns: t.ns + c.ns,
            allocs: t.allocs + c.allocs,
            bytes: t.bytes + c.bytes,
        });
        println!("BENCH record_hotpath (per second of 60 fps recording)");
        println!("  {:<16} {:>12} {:>10} {:>12}", "component", "ns", "allocs", "bytes");
        for (name, c) in rows {
            println!("  {name:<16} {:>12.0} {:>10.0} {:>12.0}", c.ns, c.allocs, c.bytes);
        }
        println!("  {:<16} {:>12.0} {:>10.0} {:>12.0}", "TOTAL", total.ns, total.allocs, total.bytes);
        println!("  CPU share of one core: {:.4}%", total.ns / 10_000_000.0);
    }
}
