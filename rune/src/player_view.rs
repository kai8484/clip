use crate::{
    icons::Icon,
    shell::{label, ShellView},
    theme::*,
    trimmer_view::TrimmerView,
    widgets,
};
use clip::{
    app::clips::ClipEntry,
    mf::RATE,
    trim::{
        filmstrip_cell_rgba, filmstrip_targets, nv12_to_rgba_into, AdvanceOutcome,
        ClipPlayerReader, DecodedFrame, ScanOutcome, WasapiAudioOut, FILMSTRIP_CELLS,
        FILMSTRIP_WIDTH,
    },
};
use rune::{col, el, row, AppHandle, Color as C, El, Key, Pixels};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
const AUDIO_HEADROOM_MS: f64 = 60.;
/// Display-ready 730x410 RGBA cache: 128 frames is ~146 MiB, capped at 150 MiB.
const FRAME_CACHE_CAPACITY: usize = 128;
const FRAME_CACHE_MAX_BYTES: usize = 150 * 1024 * 1024;
/// Shared playback width for the clip player and the trimmer (730x410 at 16:9).
const PLAYER_WIDTH: u32 = 730;
/// Let the first frame settle before warming the cache in the background.
const PREFETCH_IDLE_DELAY: Duration = Duration::from_millis(1200);
/// Yield between warmed cache steps so background warming stays gentle.
const PREFETCH_STEP_PAUSE: Duration = Duration::from_millis(6);
/// Give the UI thread room between progressive filmstrip cells.
const FILMSTRIP_STEP_PAUSE: Duration = Duration::from_millis(2);

#[derive(Clone, Copy)]
enum PlaybackCommand {
    Play,
    Pause,
    SetMuted(bool),
    SetVolume(f32),
    SetRange(u64, u64),
    Stop,
}

struct SeekSlot {
    desired: Option<(u64, u64)>,
    latest_gen: u64,
    pinned: (u64, u64),
    cmd_pending: bool,
    filmstrip_requested: bool,
}

type SeekCondvar = Arc<(Mutex<SeekSlot>, Condvar)>;

/// Display-ready RGBA frame plus the target interval that maps to it.
struct CacheEntry {
    cover_start_ms: u64,
    pts_ms: u64,
    width: u32,
    height: u32,
    rgba: Arc<[u8]>,
    last_use: u64,
}

/// Bounded LRU cache of display-ready RGBA frames, kept sorted by PTS.
///
/// Hits hand out a cloned `Arc<[u8]>` for Rune's `set_shared`, so scrubbing does zero decode,
/// zero scaling and zero NV12-to-RGBA conversion. Cached scrub frames are sampled on a global
/// frame grid so one sequential decode pass fills the timeline sparsely enough to fit the budget.
struct FrameCache {
    entries: Vec<CacheEntry>,
    bytes: usize,
    tick: u64,
}

impl FrameCache {
    fn new() -> Self {
        Self { entries: Vec::with_capacity(FRAME_CACHE_CAPACITY), bytes: 0, tick: 0 }
    }

    fn covers(entry: &CacheEntry, target_ms: u64) -> bool {
        entry.cover_start_ms <= target_ms && target_ms <= entry.pts_ms
    }

    fn lookup(&mut self, target_ms: u64) -> Option<(u64, u32, u32, Arc<[u8]>)> {
        let index = self.entries.iter().position(|e| Self::covers(e, target_ms))?;
        self.tick = self.tick.wrapping_add(1);
        let entry = &mut self.entries[index];
        entry.last_use = self.tick;
        Some((entry.pts_ms, entry.width, entry.height, Arc::clone(&entry.rgba)))
    }

    fn get_exact(&mut self, pts_ms: u64) -> Option<(u64, u32, u32, Arc<[u8]>)> {
        let index = self.entries.iter().position(|e| e.pts_ms == pts_ms)?;
        self.tick = self.tick.wrapping_add(1);
        let entry = &mut self.entries[index];
        entry.last_use = self.tick;
        Some((entry.pts_ms, entry.width, entry.height, Arc::clone(&entry.rgba)))
    }

    /// Inserts a display-ready frame sorted by PTS, evicting least-recently-used unpinned
    /// entries to stay within the frame-count and byte budgets. New intervals stay contiguous
    /// with their neighbours so any target maps to the next cached frame without a decoder seek.
    fn insert(
        &mut self,
        cover_hint_ms: u64,
        pts_ms: u64,
        width: u32,
        height: u32,
        rgba: Arc<[u8]>,
        pinned: (u64, u64),
    ) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(index) = self.entries.iter().position(|e| e.pts_ms == pts_ms) {
            let prev_start = index
                .checked_sub(1)
                .map_or(cover_hint_ms, |i| self.entries[i].pts_ms.saturating_add(1));
            let entry = &mut self.entries[index];
            entry.cover_start_ms = entry.cover_start_ms.min(prev_start).min(pts_ms);
            entry.last_use = tick;
            return;
        }
        let bytes = rgba.len();
        if bytes > FRAME_CACHE_MAX_BYTES {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= FRAME_CACHE_CAPACITY
                || self.bytes.saturating_add(bytes) > FRAME_CACHE_MAX_BYTES)
        {
            let victim = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !Self::covers(e, pinned.0) && !Self::covers(e, pinned.1))
                .min_by_key(|(_, e)| e.last_use)
                .map(|(i, _)| i)
                .or_else(|| {
                    self.entries
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, e)| e.last_use)
                        .map(|(i, _)| i)
                })
                .unwrap_or(0);
            let removed = self.entries.remove(victim);
            self.bytes = self.bytes.saturating_sub(removed.rgba.len());
        }
        let index = self.entries.partition_point(|e| e.pts_ms < pts_ms);
        let cover_start_ms = if index > 0 {
            self.entries[index - 1]
                .pts_ms
                .saturating_add(1)
                .max(cover_hint_ms)
                .min(pts_ms)
        } else {
            cover_hint_ms.min(pts_ms)
        };
        if let Some(next) = self.entries.get_mut(index) {
            next.cover_start_ms = pts_ms.saturating_add(1).min(next.pts_ms);
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(
            index,
            CacheEntry {
                cover_start_ms,
                pts_ms,
                width,
                height,
                rgba,
                last_use: tick,
            },
        );
    }
}

enum SeekResult {
    Frame,
    Cached,
    Cancelled,
    Eof,
}

struct SeekEngine {
    cursor_pts_ms: Option<u64>,
    gop_key_pts_ms: Option<u64>,
    keyframes: Vec<u64>,
    cache: FrameCache,
    fps: f32,
    duration_ms: u64,
    stride_frames: u64,
    prefetch_running: bool,
    prefetch_prev: Option<u64>,
    prefetch_done: bool,
}

impl SeekEngine {
    fn new(duration_ms: u64, fps: f32) -> Self {
        let fps = if fps.is_finite() && fps > 0.0 { fps } else { 30.0 };
        let frames = (duration_ms as f64 * f64::from(fps) / 1000.0).ceil().max(1.0) as usize;
        let stride_frames =
            frames.div_ceil(FRAME_CACHE_CAPACITY).clamp(1, 4) as u64;
        Self {
            cursor_pts_ms: None,
            gop_key_pts_ms: None,
            keyframes: Vec::new(),
            cache: FrameCache::new(),
            fps,
            duration_ms,
            stride_frames,
            prefetch_running: false,
            prefetch_prev: None,
            prefetch_done: false,
        }
    }

    fn invalidate_prefetch(&mut self) {
        self.prefetch_running = false;
        self.prefetch_prev = None;
    }

    /// Warms the display-ready cache sequentially with the CPU decoder while nothing else needs
    /// the reader. Stops at each grid frame so pending seeks and commands preempt immediately.
    fn prefetch_step(
        &mut self,
        reader: &mut ClipPlayerReader,
        tx: &Output,
    ) -> Result<bool, String> {
        if self.prefetch_done || tx.stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        if !self.prefetch_running {
            reader.seek_video_only(0)?;
            self.prefetch_running = true;
            self.prefetch_prev = None;
            self.cursor_pts_ms = None;
            self.gop_key_pts_ms = None;
        }
        let stop = &tx.stop;
        let seek = &tx.seek;
        let mut scan_start = self.prefetch_prev;
        let keyframes = &mut self.keyframes;
        let gop_key = &mut self.gop_key_pts_ms;
        let cache = &mut self.cache;
        let (fps, duration_ms, stride_frames) =
            (self.fps, self.duration_ms, self.stride_frames);
        let pinned = (0, duration_ms);
        let outcome = reader.advance_frames_nv12(
            self.prefetch_prev,
            || {
                if stop.load(Ordering::Relaxed) {
                    return true;
                }
                let (lock, _) = &**seek;
                let slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                slot.desired.is_some() || slot.cmd_pending
            },
            |frame, _prev_pts_ms, is_keyframe| {
                if is_keyframe {
                    if let Err(index) = keyframes.binary_search(&frame.pts_ms) {
                        keyframes.insert(index, frame.pts_ms);
                    }
                    *gop_key = Some(frame.pts_ms);
                }
                let start_ms = *scan_start.get_or_insert(frame.pts_ms);
                if !Self::on_cache_grid(fps, duration_ms, stride_frames, frame.pts_ms) {
                    return false;
                }
                if let Some((pts, width, height, rgba)) = cache.get_exact(frame.pts_ms) {
                    cache.insert(start_ms, pts, width, height, rgba, pinned);
                    return true;
                }
                let mut rgba = Vec::new();
                nv12_to_rgba_into(frame, &mut rgba);
                let rgba: Arc<[u8]> = rgba.into();
                cache.insert(
                    start_ms,
                    frame.pts_ms,
                    frame.width,
                    frame.height,
                    rgba,
                    pinned,
                );
                true
            },
        )?;
        match outcome {
            ScanOutcome::Frame { pts_ms, is_keyframe, .. } => {
                if is_keyframe {
                    self.record_keyframe(pts_ms);
                    self.gop_key_pts_ms = Some(pts_ms);
                }
                self.prefetch_prev = Some(pts_ms);
                Ok(true)
            }
            ScanOutcome::Cancelled { cursor_pts_ms } => {
                self.prefetch_prev = cursor_pts_ms;
                Ok(false)
            }
            ScanOutcome::Eof => {
                self.prefetch_done = true;
                self.invalidate_prefetch();
                Ok(false)
            }
        }
    }

    /// Whether a frame lands on the global scrub grid (or near the tail of the clip, which
    /// needs a cached end frame even when it falls between grid slots).
    fn on_cache_grid(fps: f32, duration_ms: u64, stride_frames: u64, pts_ms: u64) -> bool {
        let frame_ms = 1000.0 / f64::from(fps);
        let index = (pts_ms as f64 * f64::from(fps) / 1000.0).round() as u64;
        index.is_multiple_of(stride_frames) || pts_ms as f64 + 2.5 * frame_ms >= duration_ms as f64
    }

    fn record_keyframe(&mut self, pts_ms: u64) {
        if let Err(index) = self.keyframes.binary_search(&pts_ms) {
            self.keyframes.insert(index, pts_ms);
        }
    }

    fn execute_seek(
        &mut self,
        target_ms: u64,
        generation: u64,
        reader: &mut ClipPlayerReader,
        player: &mut Player,
        tx: &Output,
    ) -> Result<SeekResult, String> {
        if let Some((pts_ms, width, height, rgba)) = self.cache.lookup(target_ms) {
            reader.mark_audio_dirty();
            player.clear_next(tx);
            player.playhead_ms = pts_ms;
            player.needs_align = true;
            player.pending_align = None;
            player.clear_audio_buf();
            player.anchor = Instant::now();
            player.anchor_ms = pts_ms;
            if tx.latest_gen.load(Ordering::Relaxed) == generation
                && !tx.stop.load(Ordering::Relaxed)
            {
                tx.frame_shared(pts_ms, width, height, rgba, generation);
            }
            return Ok(SeekResult::Cached);
        }

        self.invalidate_prefetch();
        let forward = self.cursor_pts_ms.filter(|&cur| {
            if target_ms <= cur {
                return false;
            }
            let next_key = self.keyframes.iter().copied().find(|&k| k > cur);
            next_key.is_none_or(|k| target_ms < k)
                && target_ms.saturating_sub(self.gop_key_pts_ms.unwrap_or(cur)) <= 2_500
        });
        let prev_hint = if let Some(cur) = forward {
            reader.mark_audio_dirty();
            Some(cur)
        } else {
            reader.seek_video_only(target_ms)?;
            self.cursor_pts_ms = None;
            self.gop_key_pts_ms = None;
            None
        };

        let pinned = tx.seek.0.lock().unwrap().pinned;
        let stop = &tx.stop;
        let latest_gen = &tx.latest_gen;
        let mut target_frame: Option<(u64, u32, u32, Arc<[u8]>)> = None;
        let mut scan_start = prev_hint;
        let keyframes = &mut self.keyframes;
        let gop_key = &mut self.gop_key_pts_ms;
        let cache = &mut self.cache;
        let (fps, duration_ms, stride_frames) =
            (self.fps, self.duration_ms, self.stride_frames);
        let outcome = reader.advance_frames_nv12(
            prev_hint,
            || stop.load(Ordering::Relaxed) || latest_gen.load(Ordering::Relaxed) != generation,
            |frame, _prev_pts_ms, is_keyframe| {
                if is_keyframe {
                    if let Err(index) = keyframes.binary_search(&frame.pts_ms) {
                        keyframes.insert(index, frame.pts_ms);
                    }
                    *gop_key = Some(frame.pts_ms);
                }
                if stop.load(Ordering::Relaxed)
                    || latest_gen.load(Ordering::Relaxed) != generation
                {
                    return true;
                }
                let start_ms = *scan_start.get_or_insert(frame.pts_ms);
                if !Self::on_cache_grid(fps, duration_ms, stride_frames, frame.pts_ms) {
                    return false;
                }
                if let Some((pts, width, height, rgba)) = cache.get_exact(frame.pts_ms) {
                    if frame.pts_ms >= target_ms {
                        // Refresh coverage against the newly inserted preceding grid frame.
                        cache.insert(
                            start_ms,
                            pts,
                            width,
                            height,
                            Arc::clone(&rgba),
                            pinned,
                        );
                        target_frame = Some((pts, width, height, rgba));
                        return true;
                    }
                    return false;
                }
                let mut rgba = Vec::new();
                nv12_to_rgba_into(frame, &mut rgba);
                let rgba: Arc<[u8]> = rgba.into();
                cache.insert(
                    start_ms,
                    frame.pts_ms,
                    frame.width,
                    frame.height,
                    Arc::clone(&rgba),
                    pinned,
                );
                if frame.pts_ms >= target_ms {
                    target_frame = Some((frame.pts_ms, frame.width, frame.height, rgba));
                    return true;
                }
                false
            },
        )?;
        match outcome {
            ScanOutcome::Frame { pts_ms, is_keyframe, .. } => {
                if let Some(k) = reader.last_keyframe_ms() {
                    self.record_keyframe(k);
                    self.gop_key_pts_ms = Some(k);
                }
                if is_keyframe {
                    self.record_keyframe(pts_ms);
                    self.gop_key_pts_ms = Some(pts_ms);
                }
                self.cursor_pts_ms = Some(pts_ms);
                let target_frame = target_frame.or_else(|| self.cache.get_exact(pts_ms));
                let Some((frame_pts, width, height, rgba)) = target_frame else {
                    return Ok(SeekResult::Cancelled);
                };
                player.clear_next(tx);
                player.playhead_ms = frame_pts;
                player.needs_align = true;
                player.pending_align = None;
                player.clear_audio_buf();
                player.anchor = Instant::now();
                player.anchor_ms = frame_pts;
                if tx.latest_gen.load(Ordering::Relaxed) == generation
                    && !tx.stop.load(Ordering::Relaxed)
                {
                    tx.frame_shared(frame_pts, width, height, rgba, generation);
                }
                Ok(SeekResult::Frame)
            }
            ScanOutcome::Cancelled { cursor_pts_ms } => {
                if let Some(k) = reader.last_keyframe_ms() {
                    self.record_keyframe(k);
                    self.gop_key_pts_ms = Some(k);
                }
                self.cursor_pts_ms = cursor_pts_ms;
                Ok(SeekResult::Cancelled)
            }
            ScanOutcome::Eof => {
                self.cursor_pts_ms = None;
                self.gop_key_pts_ms = None;
                player.clear_next(tx);
                player.playhead_ms = target_ms;
                player.needs_align = true;
                player.pending_align = None;
                tx.seek_done(generation);
                Ok(SeekResult::Eof)
            }
        }
    }

    /// Positions the reader right after the frame at `target_ms` so sequential playback can continue.
    fn align_reader(
        &mut self,
        target_ms: u64,
        reader: &mut ClipPlayerReader,
        tx: &Output,
    ) -> Result<bool, String> {
        self.invalidate_prefetch();
        reader.seek_video_only(target_ms)?;
        self.cursor_pts_ms = None;
        self.gop_key_pts_ms = None;
        let outcome = reader.advance_to_nv12(target_ms, None, || tx.stop.load(Ordering::Relaxed))?;
        match outcome {
            AdvanceOutcome::Frame { frame, is_keyframe, .. } => {
                if let Some(k) = reader.last_keyframe_ms() {
                    self.record_keyframe(k);
                    self.gop_key_pts_ms = Some(k);
                }
                if is_keyframe {
                    self.record_keyframe(frame.pts_ms);
                    self.gop_key_pts_ms = Some(frame.pts_ms);
                }
                self.cursor_pts_ms = Some(frame.pts_ms);
                reader.recycle_nv12(frame.data);
                Ok(true)
            }
            AdvanceOutcome::Cancelled { cursor_pts_ms } => {
                if let Some(k) = reader.last_keyframe_ms() {
                    self.record_keyframe(k);
                    self.gop_key_pts_ms = Some(k);
                }
                self.cursor_pts_ms = cursor_pts_ms;
                Ok(false)
            }
            AdvanceOutcome::Eof => Ok(true),
        }
    }
}

struct NextFrame {
    pts_ms: u64,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

struct Player {
    duration_ms: u64,
    in_ms: u64,
    out_ms: u64,
    playhead_ms: u64,
    playing: bool,
    muted: bool,
    volume: f32,
    next: Option<NextFrame>,
    needs_align: bool,
    pending_align: Option<Instant>,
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
            needs_align: false,
            pending_align: None,
            anchor: now,
            anchor_ms: 0,
            audio_buf: Vec::new(),
            audio_pos: 0,
            audio_queued_ms: 0.0,
            audio_clock: now,
        }
    }

    fn clear_next(&mut self, tx: &Output) {
        if let Some(next) = self.next.take() {
            tx.recycle_spare(next.rgba);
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

    fn pause(&mut self, audio: &mut Option<WasapiAudioOut>) {
        self.pending_align = None;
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

    fn restart_audio(
        &mut self,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
    ) -> Result<(), String> {
        reader.sync_audio(self.playhead_ms)?;
        if let Some(out) = audio.as_mut() {
            let _ = out.flush();
            out.set_muted(self.muted);
            out.set_volume(self.volume);
            let _ = out.start();
        }
        self.anchor = Instant::now();
        self.anchor_ms = self.playhead_ms;
        Ok(())
    }

    fn advance(
        &mut self,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        engine: &mut SeekEngine,
        tx: &Output,
    ) -> Result<(), String> {
        if let Some(since) = self.pending_align {
            if since.elapsed() < Duration::from_millis(80) {
                std::thread::sleep(Duration::from_millis(4));
                return Ok(());
            }
            self.pending_align = None;
            if engine.cursor_pts_ms != Some(self.playhead_ms)
                && !engine.align_reader(self.playhead_ms, reader, tx)?
            {
                self.playing = false;
                return Ok(());
            }
            self.needs_align = false;
            if let Err(e) = self.restart_audio(reader, audio) {
                self.playing = false;
                return Err(e);
            }
            return Ok(());
        }
        let now_ms = self.anchor_ms + self.anchor.elapsed().as_millis() as u64;
        if self.next.is_none() && now_ms < self.out_ms {
            self.next = read_next_nv12(reader, engine, tx)?;
        }
        if now_ms >= self.out_ms || self.next.is_none() {
            if tx.editor.load(Ordering::Relaxed) {
                let gen = tx.latest_gen.load(Ordering::Relaxed);
                match engine.execute_seek(self.in_ms, gen, reader, self, tx)? {
                    SeekResult::Cancelled => return Ok(()),
                    SeekResult::Eof => {
                        self.pause(audio);
                        return Ok(());
                    }
                    SeekResult::Cached => {
                        if !engine.align_reader(self.playhead_ms, reader, tx)? {
                            return Ok(());
                        }
                        self.needs_align = false;
                        self.restart_audio(reader, audio)?;
                        return Ok(());
                    }
                    SeekResult::Frame => {
                        self.needs_align = false;
                        self.restart_audio(reader, audio)?;
                        return Ok(());
                    }
                }
            }
            self.pause(audio);
            self.playhead_ms = self.duration_ms;
            let generation = tx.latest_gen.load(Ordering::Relaxed);
            tx.update(move |v| {
                if v.dragging || generation != v.generation {
                    return;
                }
                v.playing = false;
                v.pos = v.duration;
                v.last_requested_ms = None;
            });
            return Ok(());
        }
        if self.next.as_ref().is_some_and(|frame| frame.pts_ms <= now_ms) {
            if let Some(frame) = self.next.take() {
                self.playhead_ms = frame.pts_ms;
                let generation = tx.latest_gen.load(Ordering::Relaxed);
                tx.frame_rgba(
                    frame.pts_ms,
                    frame.width,
                    frame.height,
                    frame.rgba,
                    generation,
                );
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

    fn apply(
        &mut self,
        command: PlaybackCommand,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        engine: &mut SeekEngine,
        tx: &Output,
    ) -> Result<bool, String> {
        match command {
            PlaybackCommand::Play => {
                if !self.playing {
                    let gen = tx.latest_gen.load(Ordering::Relaxed);
                    if self.playhead_ms < self.in_ms || self.playhead_ms >= self.out_ms {
                        match engine.execute_seek(self.in_ms, gen, reader, self, tx)? {
                            SeekResult::Eof | SeekResult::Cancelled => return Ok(true),
                            SeekResult::Frame | SeekResult::Cached => {}
                        }
                    }
                    if self.next.is_some() {
                        self.needs_align = false;
                        self.playing = true;
                        if let Err(e) = self.restart_audio(reader, audio) {
                            self.playing = false;
                            return Err(e);
                        }
                    } else if self.needs_align
                        && engine.cursor_pts_ms != Some(self.playhead_ms)
                    {
                        // A cached scrub frame is already on screen. Give a quick play/pause
                        // click a grace window before paying for GOP alignment on the decoder.
                        self.playing = true;
                        self.pending_align = Some(Instant::now());
                        self.anchor = Instant::now();
                        self.anchor_ms = self.playhead_ms;
                    } else {
                        self.needs_align = false;
                        self.playing = true;
                        if let Err(e) = self.restart_audio(reader, audio) {
                            self.playing = false;
                            return Err(e);
                        }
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
            PlaybackCommand::Stop => return Ok(false),
        }
        Ok(true)
    }
}

fn read_next_nv12(
    reader: &mut ClipPlayerReader,
    engine: &mut SeekEngine,
    tx: &Output,
) -> Result<Option<NextFrame>, String> {
    engine.invalidate_prefetch();
    let Some((frame, is_keyframe)) = reader.read_video_frame_nv12()? else {
        return Ok(None);
    };
    if let Some(k) = reader.last_keyframe_ms() {
        engine.record_keyframe(k);
        engine.gop_key_pts_ms = Some(k);
    }
    if is_keyframe {
        engine.record_keyframe(frame.pts_ms);
        engine.gop_key_pts_ms = Some(frame.pts_ms);
    }
    engine.cursor_pts_ms = Some(frame.pts_ms);
    let mut rgba = tx.take_spare();
    nv12_to_rgba_into(&frame, &mut rgba);
    let (pts_ms, width, height) = (frame.pts_ms, frame.width, frame.height);
    reader.recycle_nv12(frame.data);
    Ok(Some(NextFrame { pts_ms, width, height, rgba }))
}

/// Progressive filmstrip decoded on the player's own reader: no second SourceReader, no full
/// clip decode pass, just one keyframe per timeline cell.
struct FilmstripJob {
    targets: Vec<u64>,
    next: usize,
}

impl FilmstripJob {
    fn new(duration_ms: u64) -> Self {
        Self { targets: filmstrip_targets(FILMSTRIP_CELLS, duration_ms), next: 0 }
    }
}

fn filmstrip_step(
    job: &mut FilmstripJob,
    reader: &mut ClipPlayerReader,
    engine: &mut SeekEngine,
    tx: &Output,
) -> Result<bool, String> {
    let Some(&target) = job.targets.get(job.next) else {
        return Ok(false);
    };
    let index = job.next;
    let mut decoded = reader.seek_keyframe_nv12(target)?;
    if decoded.is_none() && target > 0 {
        decoded = reader.seek_keyframe_nv12(0)?;
    }
    // The filmstrip moved the shared reader outside the seek engine's bookkeeping.
    engine.cursor_pts_ms = None;
    engine.gop_key_pts_ms = None;
    engine.invalidate_prefetch();
    job.next += 1;
    if let Some((frame, _is_key)) = decoded {
        let (width, height, rgba) = filmstrip_cell_rgba(&frame, FILMSTRIP_WIDTH);
        let pixels = Pixels::from_rgba(width, height, rgba);
        tx.trimmer_update(move |t| t.set_filmstrip_cell(index, pixels));
    }
    Ok(true)
}

fn run_player(path: &Path, rx: &Receiver<PlaybackCommand>, tx: &Output, stop: &AtomicBool) {
    let mut reader = match ClipPlayerReader::open_scaled(path, PLAYER_WIDTH) {
        Ok(reader) => reader,
        Err(e) => {
            tx.fail(e);
            return;
        }
    };
    let duration = reader.duration_ms();
    let mut player = Player::new(duration);
    let mut engine = SeekEngine::new(duration, reader.fps());
    tx.update(move |v| v.duration = duration);
    if let Err(e) = engine.execute_seek(0, 0, &mut reader, &mut player, tx) {
        tx.fail(e);
    }

    // Audio output is opened only when playback actually starts: paused trimmer opens do not
    // pay for a WASAPI endpoint.
    let mut audio: Option<WasapiAudioOut> = None;
    let mut idle_since: Option<Instant> = None;
    let mut filmstrip: Option<FilmstripJob> = None;
    while !stop.load(Ordering::Relaxed) {
        let mut exit = false;
        let mut active = false;
        loop {
            match rx.try_recv() {
                Ok(cmd) => {
                    active = true;
                    if matches!(cmd, PlaybackCommand::Play)
                        && audio.is_none()
                        && reader.has_audio()
                    {
                        audio = WasapiAudioOut::new().ok();
                    }
                    match player.apply(cmd, &mut reader, &mut audio, &mut engine, tx) {
                        Ok(true) => {}
                        Ok(false) => {
                            exit = true;
                            break;
                        }
                        Err(e) => {
                            tx.fail(e);
                            player.pause(&mut audio);
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    exit = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if exit {
            break;
        }

        let (desired, slot_gen) = {
            let (lock, _) = &*tx.seek;
            let mut slot = lock.lock().unwrap();
            (slot.desired.take(), slot.latest_gen)
        };
        if let Some((target, gen)) = desired {
            if gen == slot_gen && tx.latest_gen.load(Ordering::Relaxed) == gen {
                match engine.execute_seek(target, gen, &mut reader, &mut player, tx) {
                    Ok(SeekResult::Cancelled) => {}
                    Ok(SeekResult::Eof) => {
                        if player.playing {
                            player.pause(&mut audio);
                            tx.update(move |v| {
                                if gen == v.generation {
                                    v.playing = false;
                                }
                            });
                        }
                    }
                    Ok(_) => {
                        if player.playing && tx.latest_gen.load(Ordering::Relaxed) == gen {
                            let aligned = if engine.cursor_pts_ms == Some(player.playhead_ms) {
                                Ok(true)
                            } else {
                                engine.align_reader(player.playhead_ms, &mut reader, tx)
                            };
                            match aligned {
                                Ok(true) => {
                                    player.needs_align = false;
                                    if let Err(e) =
                                        player.restart_audio(&mut reader, &mut audio)
                                    {
                                        tx.fail(e);
                                        player.pause(&mut audio);
                                    }
                                }
                                Ok(false) => {}
                                Err(e) => {
                                    tx.fail(e);
                                    player.pause(&mut audio);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tx.fail(e);
                        player.pause(&mut audio);
                    }
                }
            }
            continue;
        }

        if player.playing {
            if let Err(e) = player.advance(&mut reader, &mut audio, &mut engine, tx) {
                tx.fail(e);
                player.pause(&mut audio);
            }
            continue;
        }
        if active {
            idle_since = None;
        }

        // The trimmer's filmstrip rides the player's reader, one keyframe per cell, published
        // immediately. It preempts background cache warming and pauses automatically on play/seek.
        if !player.playing {
            let requested = {
                let (lock, _) = &*tx.seek;
                let mut slot = lock.lock().unwrap();
                std::mem::replace(&mut slot.filmstrip_requested, false)
            };
            if requested {
                let meta = reader.timeline_meta();
                filmstrip = Some(FilmstripJob::new(meta.duration_ms));
                tx.trimmer_update(move |t| t.apply_meta(meta));
                idle_since = None;
            }
            if let Some(job) = filmstrip.as_mut() {
                match filmstrip_step(job, &mut reader, &mut engine, tx) {
                    Ok(true) => {
                        if job.next >= job.targets.len() {
                            filmstrip = None;
                            idle_since = Some(Instant::now());
                        } else {
                            std::thread::sleep(FILMSTRIP_STEP_PAUSE);
                        }
                        continue;
                    }
                    Ok(false) => {
                        filmstrip = None;
                        idle_since = Some(Instant::now());
                    }
                    Err(e) => {
                        clip::log::log(&format!("filmstrip: {e}"));
                        filmstrip = None;
                        idle_since = Some(Instant::now());
                    }
                }
            }
        }

        let idle = {
            let (lock, _) = &*tx.seek;
            let slot = lock.lock().unwrap();
            slot.desired.is_none() && !slot.cmd_pending && !stop.load(Ordering::Relaxed)
        };
        if !idle {
            idle_since = None;
        } else {
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= PREFETCH_IDLE_DELAY {
                match engine.prefetch_step(&mut reader, tx) {
                    Ok(true) => {
                        std::thread::sleep(PREFETCH_STEP_PAUSE);
                        continue;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        engine.prefetch_done = true;
                        clip::log::log(&format!("prefetch: {e}"));
                    }
                }
            }
        }

        let (lock, cvar) = &*tx.seek;
        let mut slot = lock.lock().unwrap();
        if slot.desired.is_none() && !slot.cmd_pending && !stop.load(Ordering::Relaxed) {
            if idle_since.is_some() && !engine.prefetch_done {
                let (guard, _) = cvar.wait_timeout(slot, Duration::from_millis(50)).unwrap();
                slot = guard;
            } else {
                slot = cvar.wait(slot).unwrap();
            }
        }
        slot.cmd_pending = false;
        drop(slot);
    }
    player.pause(&mut audio);
    drop(reader);
}

pub fn rgba(mut f: DecodedFrame) -> DecodedFrame {
    for p in f.bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    f
}
enum FrameBuffer {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
}

struct PendingFrame {
    generation: u64,
    pts_ms: u64,
    width: u32,
    height: u32,
    buffer: FrameBuffer,
}

struct Output {
    handle: AppHandle<ShellView>,
    editor: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    seek: SeekCondvar,
    latest_gen: Arc<AtomicU64>,
    spare: Arc<Mutex<Vec<u8>>>,
    latest: Arc<Mutex<Option<PendingFrame>>>,
}
impl Output {
    fn update(&self, f: impl FnOnce(&mut PlayerView) + Send + 'static) {
        let stop = self.stop.clone();
        self.handle.update(move |s, _| {
            if !stop.load(Ordering::Relaxed) {
                if let Some(v) = s.media() {
                    f(v)
                }
            }
        })
    }
    fn trimmer_update(&self, f: impl FnOnce(&mut TrimmerView) + Send + 'static) {
        let stop = self.stop.clone();
        self.handle.update(move |s, _| {
            if !stop.load(Ordering::Relaxed) {
                if let Some(t) = s.trimmer.as_mut() {
                    f(t)
                }
            }
        })
    }
    fn fail(&self, e: String) {
        self.update(move |v| {
            v.seeking = false;
            v.error = Some(e);
            v.playing = false
        })
    }
    fn seek_done(&self, generation: u64) {
        self.update(move |v| {
            if generation == v.generation {
                v.seeking = false;
                v.opening = false;
            }
        })
    }
    fn take_spare(&self) -> Vec<u8> {
        std::mem::take(&mut *self.spare.lock().unwrap())
    }
    fn recycle_spare(&self, buf: Vec<u8>) {
        *self.spare.lock().unwrap() = buf;
    }
    // Keep just the newest frame if the UI falls behind the decoder.
    fn frame_rgba(&self, pts_ms: u64, width: u32, height: u32, rgba: Vec<u8>, generation: u64) {
        self.publish(pts_ms, width, height, FrameBuffer::Owned(rgba), generation);
    }
    fn frame_shared(
        &self,
        pts_ms: u64,
        width: u32,
        height: u32,
        rgba: Arc<[u8]>,
        generation: u64,
    ) {
        self.publish(pts_ms, width, height, FrameBuffer::Shared(rgba), generation);
    }
    fn publish(
        &self,
        pts_ms: u64,
        width: u32,
        height: u32,
        buffer: FrameBuffer,
        generation: u64,
    ) {
        let replaced = self.latest.lock().unwrap().replace(PendingFrame {
            generation,
            pts_ms,
            width,
            height,
            buffer,
        });
        if let Some(old) = replaced {
            if let FrameBuffer::Owned(rgba) = old.buffer {
                self.recycle_spare(rgba);
            }
            return;
        }
        let latest = self.latest.clone();
        let spare = self.spare.clone();
        let editor = self.editor.clone();
        self.update(move |v| {
            let Some(pf) = latest.lock().unwrap().take() else {
                return;
            };
            if pf.generation < v.displayed_gen || pf.generation > v.generation {
                if let FrameBuffer::Owned(rgba) = pf.buffer {
                    *spare.lock().unwrap() = rgba;
                }
                return;
            }
            v.displayed_gen = pf.generation;
            if v.playing
                || (!editor.load(Ordering::Relaxed) && pf.generation == v.generation)
            {
                v.pos = pf.pts_ms;
            }
            if pf.generation == v.generation {
                v.seeking = false;
                v.opening = false;
            }
            match pf.buffer {
                FrameBuffer::Owned(rgba) => {
                    let old = v.pixels.replace(pf.width, pf.height, rgba);
                    *spare.lock().unwrap() = old;
                }
                FrameBuffer::Shared(rgba) => {
                    v.pixels.set_shared(pf.width, pf.height, rgba);
                }
            }
        })
    }
}

pub struct PlayerView {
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
    playing: bool,
    volume: f32,
    muted: bool,
    popover: bool,
    error: Option<String>,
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
    pub fn new(s: &ShellView, clip: ClipEntry, editor: bool) -> Self {
        let (volume, muted) = s
            .core
            .as_ref()
            .map_or((1., true), |core| core.player_audio());
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let latest_gen = Arc::new(AtomicU64::new(0));
        let duration = clip.duration_ms.unwrap_or(0);
        let seek_slot: SeekCondvar = Arc::new((
            Mutex::new(SeekSlot {
                desired: None,
                latest_gen: 0,
                pinned: (0, duration),
                cmd_pending: false,
                filmstrip_requested: editor,
            }),
            Condvar::new(),
        ));
        let editor_flag = Arc::new(AtomicBool::new(editor));
        let mut v = Self {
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
        let output = Output {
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
        self.stop.store(true, Ordering::Relaxed);
        self.wake();
        self.send(PlaybackCommand::Stop);
        self.playing = false;
        self.thread.take()
    }
    /// Turns an already playing clip-viewer worker into the trimmer's paused editor without
    /// opening a second SourceReader: pause, rewind to the opening frame and request the
    /// progressive filmstrip on the same reader.
    pub fn enter_editor(&mut self) {
        self.editor.store(true, Ordering::Relaxed);
        self.pause();
        self.last_requested_ms = None;
        if let Ok(mut slot) = self.seek_slot.0.lock() {
            slot.filmstrip_requested = true;
        }
        self.wake();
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
        self.displayed_gen = self.generation;
        self.seeking = true;
        self.latest_gen.store(self.generation, Ordering::Relaxed);
        if let Ok(mut slot) = self.seek_slot.0.lock() {
            slot.desired = Some((target, self.generation));
            slot.latest_gen = self.generation;
            self.seek_slot.1.notify_one();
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
            self.playing = true;
            self.last_requested_ms = None;
            self.send(PlaybackCommand::Play)
        }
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
                .size(28., 28.)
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
            el().size(28., 28.)
                .on_hover_change(|s: &mut ShellView, on, _| {
                    if let Some(v) = s.media() {
                        v.popover = on;
                    }
                })
                .child(
                    Self::icon_button(speaker, if self.muted { "Unmute" } else { "Mute" })
                        .on_press(|s: &mut ShellView| {
                            s.change_audio(None, true);
                            if let Some(v) = s.media() {
                                v.popover = true;
                            }
                        }),
                );
        if self.popover {
            let y = 8. + 88. * (1. - self.volume);
            volume = volume.child(
                el().absolute(-3., -118.)
                    .size(34., 118.)
                    .radius(RADIUS)
                    .fill(C::srgb(POPOVER))
                    .border(1., wash(BORDER))
                    .child(el().absolute(15., 15.).size(4., 88.).fill(C::srgb(CONTROL)))
                    .child(
                        el().absolute(15., y + 7.)
                            .size(4., 96. - y)
                            .fill(C::srgb(ACCENT)),
                    )
                    .child(
                        el().absolute(10., y)
                            .size(14., 14.)
                            .radius(7.)
                            .fill(C::srgb(ACCENT)),
                    )
                    .key("media-volume")
                    .cursor(rune::Cursor::Pointer)
                    .drag_threshold(0.)
                    .on_drag(|s: &mut ShellView, d, _| {
                        s.change_audio(
                            Some(((103. - d.y) / 88.).clamp(0., 1.)),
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
        let width = 720f32.min(w);
        let height = (width * 9. / 16.).min((h - 122.).max(1.));
        let header = row()
            .w_full()
            .h(48.)
            .px(INSET)
            .gap(GAP)
            .center_y()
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
                    .fill(C::srgb(CONTROL))
                    .border(1., crate::theme::rgba(BORDER))
                    .disabled(c.uploading),
            );
        let mut footer = row()
            .w_full()
            .h(52.)
            .px(INSET)
            .gap(6.)
            .center_y()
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
            let action = s.action_button(c, icon, name, false);
            footer = footer.child(match icon {
                Icon::Cut => action
                    .fill(C::srgb(CONTROL))
                    .border(1., crate::theme::rgba(BORDER)),
                Icon::Delete => action.hover_fill(crate::theme::rgba(DANGER_HOVER)),
                _ => action,
            });
        }
        let card = col()
            .key("player-card")
            .size(width, height + 122.)
            .radius(RADIUS)
            .fill(C::srgb(SURFACE))
            .border(1., wash(OVERLAY_BORDER))
            .shadow(8., 24., wash(OVERLAY_SHADOW))
            .on_press(|_: &mut ShellView| {})
            .child(header)
            .child(self.video(&self.pixels).h(height))
            .child(row().w_full().center().child(widgets::slider(
                (width - 2. * INSET).max(14.),
                self.pos as f32 / self.duration.max(1) as f32,
                |s: &mut ShellView, x| {
                    if let Some(v) = &mut s.player {
                        v.seek((x * v.duration as f32) as u64)
                    }
                },
            )))
            .child(footer);
        crate::shell::media_overlay(w, h, card)
    }
}
pub fn wash(c: u32) -> C {
    C::srgb(c >> 8).alpha((c & 255) as f32 / 255.)
}
pub fn clock(t: u64) -> String {
    format!("{:02}:{:02}", t / 60000, t / 1000 % 60)
}
impl ShellView {
    pub fn close_media(&mut self) {
        let had_media = self.player.is_some() || self.trimmer.is_some();
        self.player = None;
        if !self.trimmer.as_ref().is_some_and(|t| t.busy()) {
            self.trimmer = None
        }
        if had_media && self.player.is_none() && self.trimmer.is_none() {
            self.clips.restore_scroll = true;
        }
    }
    pub fn open_player(&mut self, c: ClipEntry) {
        if self.player.as_ref().is_some_and(|p| p.clip.path == c.path) {
            return;
        }
        self.player = Some(PlayerView::new(self, c, false))
    }
    pub fn open_trim(&mut self, c: ClipEntry) {
        // Reuse the clip viewer's live worker (same SourceReader, cache and decode thread) when
        // trimming the clip that is already open; only open a fresh editor worker otherwise.
        let reuse = self
            .player
            .take()
            .filter(|v| v.clip.path == c.path && v.error.is_none());
        let player = match reuse {
            Some(mut v) => {
                v.enter_editor();
                v
            }
            None => PlayerView::new(self, c, true),
        };
        self.trimmer = Some(TrimmerView::new(self, player))
    }
    fn media(&mut self) -> Option<&mut PlayerView> {
        self.player
            .as_mut()
            .or_else(|| self.trimmer.as_mut().map(|t| &mut t.player))
    }
    fn toggle_play(&mut self) {
        if let Some(v) = self.media() {
            if !v.stop.load(Ordering::Relaxed) {
                v.toggle()
            }
        }
    }
    fn change_audio(&mut self, volume: Option<f32>, persist: bool) {
        let Some(v) = self.media() else { return };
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
    pub fn media_key(&mut self, k: &Key) -> bool {
        if self.trimmer.as_ref().is_some_and(|t| t.busy()) {
            return true;
        }
        match k {
            Key::Escape => self.close_media(),
            Key::Text(x) if x == " " => self.toggle_play(),
            Key::Text(x) if x.eq_ignore_ascii_case("m") => self.change_audio(None, true),
            Key::Left | Key::Right if self.player.is_some() => {
                let v = self.player.as_mut().unwrap();
                v.seek(if *k == Key::Left {
                    v.pos.saturating_sub(5000)
                } else {
                    v.pos + 5000
                })
            }
            _ => return self.trimmer.as_mut().is_some_and(|t| t.key(k)),
        }
        true
    }
}
