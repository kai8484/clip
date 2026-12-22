//! Decode thread behind [`PlayerView`]: playback clock, seeking and the frame cache.
use super::PlayerView;
use crate::shell::ShellView;
use clip::{
    mf::RATE,
    trim::{
        nv12_to_rgba_into, AdvanceOutcome, ClipPlayerReader, DecodedFrame, ScanOutcome,
        WasapiAudioOut,
    },
};
use rune::AppHandle;
use std::{
    cell::Cell,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, TryRecvError},
        Arc, Condvar, Mutex,
    },
    time::{Duration, Instant},
};

const AUDIO_HEADROOM_MS: f64 = 60.;
/// Display-ready 720x404 RGBA cache: 24 frames are ~27 MiB.
const FRAME_CACHE_CAPACITY: usize = 24;
const FRAME_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Shared playback width for the clip player and the trimmer (720x404 at 16:9).
pub(super) const PLAYER_WIDTH: u32 = clip::scrub_cache::SCRUB_WIDTH;
const SCRUB_REFINE_DELAY: Duration = Duration::from_millis(180);
pub(super) const SCRUB_PACK_REFINE_TOLERANCE_MS: u64 = 40;
#[derive(Clone, Copy)]
pub(super) enum PlaybackCommand {
    Play,
    Pause,
    SetMuted(bool),
    SetVolume(f32),
    SetRange(u64, u64),
    Stop,
}

pub(super) struct SeekSlot {
    pub(super) desired: Option<(u64, u64)>,
    pub(super) latest_gen: u64,
    pub(super) pinned: (u64, u64),
    pub(super) cmd_pending: bool,
    pub(super) synced_playhead_ms: Option<u64>,
    pub(super) pending_refine: Option<(u64, u64, Instant)>,
    pub(super) refine_armed: bool,
}

pub(super) type SeekCondvar = Arc<(Mutex<SeekSlot>, Condvar)>;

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
pub(super) struct FrameCache {
    entries: Vec<CacheEntry>,
    bytes: usize,
    tick: u64,
}

impl FrameCache {
    pub(super) fn new() -> Self {
        Self { entries: Vec::with_capacity(FRAME_CACHE_CAPACITY), bytes: 0, tick: 0 }
    }

    fn covers(entry: &CacheEntry, target_ms: u64) -> bool {
        entry.cover_start_ms <= target_ms && target_ms <= entry.pts_ms
    }

    pub(super) fn lookup(&mut self, target_ms: u64) -> Option<(u64, u32, u32, Arc<[u8]>)> {
        let index = self.entries.partition_point(|e| e.pts_ms < target_ms);
        self.entries.get(index).filter(|e| Self::covers(e, target_ms))?;
        self.tick = self.tick.wrapping_add(1);
        let entry = &mut self.entries[index];
        entry.last_use = self.tick;
        Some((entry.pts_ms, entry.width, entry.height, Arc::clone(&entry.rgba)))
    }

    fn get_exact(&mut self, pts_ms: u64) -> Option<(u64, u32, u32, Arc<[u8]>)> {
        let index = self.entries.partition_point(|e| e.pts_ms < pts_ms);
        self.entries.get(index).filter(|e| e.pts_ms == pts_ms)?;
        self.tick = self.tick.wrapping_add(1);
        let entry = &mut self.entries[index];
        entry.last_use = self.tick;
        Some((entry.pts_ms, entry.width, entry.height, Arc::clone(&entry.rgba)))
    }

    /// Inserts a display-ready frame sorted by PTS, evicting least-recently-used unpinned
    /// entries to stay within the frame-count and byte budgets. Coverage only extends over scanned frames.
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
            entry.cover_start_ms = entry.cover_start_ms.min(prev_start.max(cover_hint_ms)).min(pts_ms);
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
            next.cover_start_ms = next.cover_start_ms.max(pts_ms.saturating_add(1)).min(next.pts_ms);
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
    last_cold_key: Option<(u64, u64)>,
    cursor_pts_ms: Option<u64>,
    gop_key_pts_ms: Option<u64>,
    keyframes: Vec<u64>,
    cache: Arc<Mutex<FrameCache>>,
}

impl SeekEngine {
    fn new(cache: Arc<Mutex<FrameCache>>) -> Self {
        Self {
            cursor_pts_ms: None,
            gop_key_pts_ms: None,
            keyframes: Vec::new(),
            last_cold_key: None,
            cache,
        }
    }

    fn record_keyframe(&mut self, pts_ms: u64) {
        if let Err(index) = self.keyframes.binary_search(&pts_ms) {
            self.keyframes.insert(index, pts_ms);
        }
    }

    fn show_cached(
        (pts_ms, width, height, rgba): (u64, u32, u32, Arc<[u8]>),
        generation: u64,
        reader: &mut ClipPlayerReader,
        player: &mut Player,
        tx: &Output,
    ) {
        reader.mark_audio_dirty();
        player.clear_next(tx);
        player.playhead_ms = pts_ms;
        player.needs_align = true;
        player.pending_align = None;
        player.clear_audio_buf();
        player.anchor = Instant::now();
        player.anchor_ms = pts_ms;
        if !tx.stop.load(Ordering::Relaxed)
            && (tx.latest_gen.load(Ordering::Relaxed) == generation
                || tx.dragging.load(Ordering::Relaxed))
        {
            tx.frame_shared(pts_ms, width, height, rgba, generation);
        }
    }

    fn execute_keyframe_scrub(
        &mut self,
        target_ms: u64,
        generation: u64,
        reader: &mut ClipPlayerReader,
        player: &mut Player,
        tx: &Output,
    ) -> Result<SeekResult, String> {
        let hit = self.cache.lock().unwrap().lookup(target_ms);
        if let Some(hit) = hit {
            Self::show_cached(hit, generation, reader, player, tx);
            return Ok(SeekResult::Cached);
        }

        if let Some((k, max_t)) = self.last_cold_key.filter(|&(k, max_t)| {
            target_ms >= k
            && target_ms <= max_t.saturating_add(350)
            && target_ms.saturating_sub(k) < 1_900
            && self.keyframes.get(self.keyframes.partition_point(|&pts| pts <= k))
                .is_none_or(|&next| next > target_ms)
        }) {
            let hit = self.cache.lock().unwrap().get_exact(k);
            if let Some(hit) = hit {
                self.last_cold_key = Some((k, max_t.max(target_ms)));
                Self::show_cached(hit, generation, reader, player, tx);
                return Ok(SeekResult::Cached);
            }
        }
        self.cursor_pts_ms = None;
        self.gop_key_pts_ms = None;
        let mut sample = reader.seek_keyframe_nv12(target_ms)?;
        if sample.is_none() && target_ms > 0 {
            sample = reader.seek_keyframe_nv12(0)?;
        }
        let Some((frame, _)) = sample else {
            return Ok(SeekResult::Eof);
        };
        let pts = frame.pts_ms;
        self.cursor_pts_ms = Some(pts);
        self.gop_key_pts_ms = reader.last_keyframe_ms();
        if let Some(k) = self.gop_key_pts_ms {
            self.record_keyframe(k);
        }
        let mut rgba = Vec::new();
        nv12_to_rgba_into(&frame, &mut rgba);
        reader.recycle_nv12(frame.data);
        let rgba: Arc<[u8]> = rgba.into();
        let pinned = tx.seek.0.lock().unwrap().pinned;
        self.cache.lock().unwrap().insert(pts, pts, frame.width, frame.height, rgba.clone(), pinned);
        self.last_cold_key = Some((pts, target_ms));
        let hit = (pts, frame.width, frame.height, rgba);
        Self::show_cached(hit, generation, reader, player, tx);
        Ok(SeekResult::Frame)
    }

    fn execute_seek(
        &mut self,
        target_ms: u64,
        generation: u64,
        reader: &mut ClipPlayerReader,
        player: &mut Player,
        tx: &Output,
    ) -> Result<SeekResult, String> {
        if let Some((pts_ms, width, height, rgba)) = self.cache.lock().unwrap().lookup(target_ms) {
            Self::show_cached((pts_ms, width, height, rgba), generation, reader, player, tx);
            return Ok(SeekResult::Cached);
        }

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
        let target_frame = Cell::new(None);
        let scan_start = Cell::new(prev_hint.map(|p| p.saturating_add(1)));
        let early_hit = Cell::new(false);
        let keyframes = &mut self.keyframes;
        let gop_key = &mut self.gop_key_pts_ms;
        let cache = &self.cache;
        let outcome = reader.advance_frames_nv12_filtered(
            prev_hint,
            || early_hit.get() || stop.load(Ordering::Relaxed) || latest_gen.load(Ordering::Relaxed) != generation,
            |pts_ms, is_keyframe, is_eos| {
                if is_keyframe {
                    if let Err(index) = keyframes.binary_search(&pts_ms) {
                        keyframes.insert(index, pts_ms);
                    }
                    *gop_key = Some(pts_ms);
                }
                if !is_eos && pts_ms < target_ms {
                    // Only the interval after the preceding sample belongs to the target.
                    scan_start.set(Some(pts_ms.saturating_add(1)));
                    return false;
                }
                let mut cache = cache.lock().unwrap();
                if let Some((pts, w, h, rgba)) = cache.get_exact(pts_ms) {
                    cache.insert(scan_start.get().unwrap_or(pts), pts, w, h, rgba.clone(), pinned);
                    target_frame.set(Some((pts, w, h, rgba)));
                    early_hit.set(true);
                    return false;
                }
                true
            },
            |frame, _, _| {
                let mut rgba = Vec::new();
                nv12_to_rgba_into(frame, &mut rgba);
                let rgba: Arc<[u8]> = rgba.into();
                let pts = frame.pts_ms;
                let start = scan_start.get().unwrap_or(pts);
                cache.lock().unwrap().insert(
                    start, pts, frame.width, frame.height, rgba.clone(), pinned,
                );
                target_frame.set(Some((pts, frame.width, frame.height, rgba)));
                true
            },
        )?;
        let target_frame = target_frame.into_inner();
        let outcome = match (&outcome, &target_frame) {
            (ScanOutcome::Cancelled { .. }, Some((pts, ..))) => ScanOutcome::Frame {
                pts_ms: *pts, is_keyframe: false,
            },
            _ => outcome,
        };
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
                let target_frame = target_frame.or_else(|| self.cache.lock().unwrap().get_exact(pts_ms));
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
                if !tx.stop.load(Ordering::Relaxed)
                    && (tx.latest_gen.load(Ordering::Relaxed) == generation
                        || tx.dragging.load(Ordering::Relaxed))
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
    rgba: FrameBuffer,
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
            if let FrameBuffer::Owned(buf) = next.rgba {
                tx.recycle_spare(buf);
            }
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
        generation: u64,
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
                match engine.execute_seek(self.in_ms, generation, reader, self, tx)? {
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
                match frame.rgba {
                    FrameBuffer::Shared(buf) => tx.frame_shared(
                        frame.pts_ms, frame.width, frame.height, buf, generation,
                    ),
                    FrameBuffer::Owned(buf) => tx.frame_rgba(
                        frame.pts_ms, frame.width, frame.height, buf, generation,
                    ),
                }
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

    fn sync_playhead(
        &mut self,
        reader: &mut ClipPlayerReader,
        audio: &mut Option<WasapiAudioOut>,
        engine: &mut SeekEngine,
        tx: &Output,
    ) -> Result<(), String> {
        let Some(pts) = tx.seek.0.lock().unwrap().synced_playhead_ms.take() else {
            return Ok(());
        };
        reader.mark_audio_dirty();
        self.clear_next(tx);
        self.playhead_ms = pts;
        self.needs_align = true;
        self.pending_align = None;
        self.clear_audio_buf();
        self.anchor = Instant::now();
        self.anchor_ms = pts;
        if self.playing && tx.seek.0.lock().unwrap().desired.is_none()
            && engine.align_reader(pts, reader, tx)?
        {
            self.needs_align = false;
            self.restart_audio(reader, audio)?;
        }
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
                if tx.seek.0.lock().unwrap().desired.is_some() {
                    self.playing = true;
                    self.needs_align = true;
                    return Ok(true);
                }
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
    let rgba = FrameBuffer::Owned(rgba);
    Ok(Some(NextFrame { pts_ms, width, height, rgba }))
}

pub(super) fn run_player(path: &Path, rx: &Receiver<PlaybackCommand>, tx: &Output, stop: &AtomicBool) {
    let mut reader = match ClipPlayerReader::open_scaled(path, PLAYER_WIDTH) {
        Ok(reader) => reader,
        Err(e) => {
            tx.fail(e);
            return;
        }
    };
    let duration = reader.duration_ms();
    let mut player = Player::new(duration);
    let mut engine = SeekEngine::new(tx.cache.clone());
    let meta = reader.timeline_meta();
    tx.update_shell(move |s| {
        if let Some(v) = s.media.player_mut() {
            v.meta = Some(meta.clone());
            v.duration = duration;
        }
        if let Some(t) = s.media.trimmer_mut() {
            t.apply_meta(meta);
        }
    });
    if let Err(e) = engine.execute_seek(0, 0, &mut reader, &mut player, tx) {
        tx.fail(e);
    }

    // Audio output is opened only when playback actually starts: paused trimmer opens do not
    // pay for a WASAPI endpoint.
    let mut audio: Option<WasapiAudioOut> = None;
    while !stop.load(Ordering::Relaxed) {
        let mut exit = false;
        loop {
            match rx.try_recv() {
                Ok(cmd) => {
                    if let Err(e) = player.sync_playhead(&mut reader, &mut audio, &mut engine, tx) {
                        tx.fail(e);
                        player.pause(&mut audio);
                    }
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

        // Keep the deadline in the slot so covered drag ticks can postpone it without waking us.
        let (desired, slot_gen, refining) = {
            let (lock, cvar) = &*tx.seek;
            let mut slot = lock.lock().unwrap();
            let mut desired = slot.desired.take();
            let mut refining = false;
            if let Some((target, gen, since)) = slot.pending_refine {
                if desired.is_some() || player.playing || gen != tx.latest_gen.load(Ordering::Relaxed) {
                    slot.pending_refine = None;
                } else if since.elapsed() >= SCRUB_REFINE_DELAY {
                    slot.pending_refine = None;
                    slot.synced_playhead_ms = None;
                    desired = Some((target, gen));
                    refining = true;
                } else if !slot.cmd_pending && !stop.load(Ordering::Relaxed) {
                    let remaining = SCRUB_REFINE_DELAY.saturating_sub(since.elapsed());
                    slot.refine_armed = true;
                    let (mut guard, _) = cvar.wait_timeout(slot, remaining).unwrap();
                    guard.refine_armed = false;
                    continue;
                }
            }
            (desired, slot.latest_gen, refining)
        };
        if let Some((target, gen)) = desired {
            if gen == slot_gen && (tx.latest_gen.load(Ordering::Relaxed) == gen
                || tx.dragging.load(Ordering::Relaxed))
            {
                let preview = !refining && tx.dragging.load(Ordering::Relaxed);
                let result = if preview {
                    engine.execute_keyframe_scrub(target, gen, &mut reader, &mut player, tx)
                } else {
                    engine.execute_seek(target, gen, &mut reader, &mut player, tx)
                };
                if preview && matches!(result, Ok(SeekResult::Frame | SeekResult::Cached))
                    && engine.cache.lock().unwrap().lookup(target).is_none()
                {
                    let mut slot = tx.seek.0.lock().unwrap();
                    if tx.latest_gen.load(Ordering::Relaxed) == gen {
                        slot.pending_refine = Some((target, gen, Instant::now()));
                    }
                }
                match result {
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
            if let Err(e) = player.sync_playhead(&mut reader, &mut audio, &mut engine, tx)
                .and_then(|()| player.advance(&mut reader, &mut audio, &mut engine, tx, slot_gen))
            {
                tx.fail(e);
                player.pause(&mut audio);
            }
            continue;
        }
        let (lock, cvar) = &*tx.seek;
        let mut slot = lock.lock().unwrap();
        if slot.pending_refine.is_none() && slot.desired.is_none() && !slot.cmd_pending && !stop.load(Ordering::Relaxed) {
            slot = cvar.wait(slot).unwrap();
        }
        slot.cmd_pending = false;
        drop(slot);
    }
    player.pause(&mut audio);
    drop(reader);
}

pub(super) fn rgba(mut f: DecodedFrame) -> DecodedFrame {
    for p in f.bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    f
}
enum FrameBuffer {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
}

pub(super) struct PendingFrame {
    generation: u64,
    pts_ms: u64,
    width: u32,
    height: u32,
    buffer: FrameBuffer,
}

pub(super) struct Output {
    pub(super) dragging: Arc<AtomicBool>,
    pub(super) cache: Arc<Mutex<FrameCache>>,
    pub(super) handle: AppHandle<ShellView>,
    pub(super) editor: Arc<AtomicBool>,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) seek: SeekCondvar,
    pub(super) latest_gen: Arc<AtomicU64>,
    pub(super) spare: Arc<Mutex<Vec<u8>>>,
    pub(super) latest: Arc<Mutex<Option<PendingFrame>>>,
}
impl Output {
    fn update(&self, f: impl FnOnce(&mut PlayerView) + Send + 'static) {
        self.update_shell(move |s| {
            if let Some(v) = s.media.player_mut() {
                f(v)
            }
        })
    }
    fn update_shell(&self, f: impl FnOnce(&mut ShellView) + Send + 'static) {
        let stop = self.stop.clone();
        self.handle.update(move |s, _| {
            if !stop.load(Ordering::Relaxed) {
                f(s)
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
            if !v.dragging && (v.playing
                || (!editor.load(Ordering::Relaxed) && pf.generation == v.generation))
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
                    if v.displayed_pts_ms != Some(pf.pts_ms) {
                        v.pixels.set_shared(pf.width, pf.height, rgba);
                    }
                }
            }
            v.displayed_pts_ms = Some(pf.pts_ms);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earlier_insert_and_refresh_preserve_uncached_gap() {
        let mut cache = FrameCache::new();
        for (start, pts) in [(900, 1000), (0, 100), (950, 1000)] {
            cache.insert(start, pts, 1, 1, Arc::from([0; 4]), (0, 1000));
        }
        assert!(cache.lookup(899).is_none());
        assert_eq!(cache.lookup(900).unwrap().0, 1000);
        assert!(cache.get_exact(900).is_none());
    }
}
