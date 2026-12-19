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
        nv12_to_rgba_into, AdvanceOutcome, ClipPlayerReader, DecodedFrame, Nv12Frame,
        WasapiAudioOut,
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
const NV12_CACHE_CAPACITY: usize = 48;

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
}

type SeekCondvar = Arc<(Mutex<SeekSlot>, Condvar)>;

struct CacheEntry {
    cover_start_ms: u64,
    frame: Nv12Frame,
    last_use: u64,
}

struct Nv12Cache {
    entries: Vec<CacheEntry>,
    tick: u64,
}

impl Nv12Cache {
    fn new() -> Self {
        Self { entries: Vec::with_capacity(NV12_CACHE_CAPACITY), tick: 0 }
    }

    fn covers(entry: &CacheEntry, target_ms: u64) -> bool {
        entry.cover_start_ms <= target_ms && target_ms <= entry.frame.pts_ms
    }

    fn lookup(&mut self, target_ms: u64) -> Option<&Nv12Frame> {
        let index = self.entries.iter().position(|e| Self::covers(e, target_ms))?;
        self.tick = self.tick.wrapping_add(1);
        let entry = &mut self.entries[index];
        entry.last_use = self.tick;
        Some(&entry.frame)
    }

    /// Inserts `frame`, returning the data buffer of any evicted or duplicate frame for reuse.
    fn insert(
        &mut self,
        cover_start_ms: u64,
        frame: Nv12Frame,
        pinned: (u64, u64),
    ) -> Option<Vec<u8>> {
        self.tick = self.tick.wrapping_add(1);
        if let Some(entry) = self.entries.iter_mut().find(|e| e.frame.pts_ms == frame.pts_ms) {
            entry.cover_start_ms = entry.cover_start_ms.min(cover_start_ms);
            entry.last_use = self.tick;
            return Some(frame.data);
        }
        let mut evicted = None;
        if self.entries.len() >= NV12_CACHE_CAPACITY {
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
                });
            if let Some(index) = victim {
                evicted = Some(self.entries.swap_remove(index).frame.data);
            }
        }
        self.entries.push(CacheEntry { cover_start_ms, frame, last_use: self.tick });
        evicted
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
    cache: Nv12Cache,
}

impl SeekEngine {
    fn new() -> Self {
        Self {
            cursor_pts_ms: None,
            gop_key_pts_ms: None,
            keyframes: Vec::new(),
            cache: Nv12Cache::new(),
        }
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
        if let Some(frame) = self.cache.lookup(target_ms) {
            let (pts_ms, width, height) = (frame.pts_ms, frame.width, frame.height);
            let mut rgba = tx.take_spare();
            nv12_to_rgba_into(frame, &mut rgba);
            reader.mark_audio_dirty();
            player.clear_next(tx);
            player.playhead_ms = pts_ms;
            player.needs_align = true;
            player.clear_audio_buf();
            player.anchor = Instant::now();
            player.anchor_ms = pts_ms;
            if tx.latest_gen.load(Ordering::Relaxed) == generation
                && !tx.stop.load(Ordering::Relaxed)
            {
                tx.frame_rgba(pts_ms, width, height, rgba, generation);
            } else {
                tx.recycle_spare(rgba);
            }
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

        let stop = &tx.stop;
        let latest_gen = &tx.latest_gen;
        let outcome = reader.advance_to_nv12(target_ms, prev_hint, || {
            stop.load(Ordering::Relaxed) || latest_gen.load(Ordering::Relaxed) != generation
        })?;
        match outcome {
            AdvanceOutcome::Frame { frame, prev_pts_ms, is_keyframe } => {
                if let Some(k) = reader.last_keyframe_ms() {
                    self.record_keyframe(k);
                    self.gop_key_pts_ms = Some(k);
                }
                if is_keyframe {
                    self.record_keyframe(frame.pts_ms);
                    self.gop_key_pts_ms = Some(frame.pts_ms);
                }
                let cover_start_ms = if target_ms <= frame.pts_ms {
                    prev_pts_ms.map_or(frame.pts_ms.min(target_ms), |p| {
                        p.saturating_add(1).min(target_ms).min(frame.pts_ms)
                    })
                } else {
                    prev_pts_ms.map_or(frame.pts_ms.min(target_ms), |p| p.saturating_add(1))
                };
                self.cursor_pts_ms = Some(frame.pts_ms);
                let (pts_ms, width, height) = (frame.pts_ms, frame.width, frame.height);
                let mut rgba = tx.take_spare();
                nv12_to_rgba_into(&frame, &mut rgba);
                let pinned = tx.seek.0.lock().unwrap().pinned;
                if let Some(evicted) = self.cache.insert(cover_start_ms, frame, pinned) {
                    reader.recycle_nv12(evicted);
                }
                player.clear_next(tx);
                player.playhead_ms = pts_ms;
                player.needs_align = true;
                player.clear_audio_buf();
                player.anchor = Instant::now();
                player.anchor_ms = pts_ms;
                if tx.latest_gen.load(Ordering::Relaxed) == generation
                    && !tx.stop.load(Ordering::Relaxed)
                {
                    tx.frame_rgba(pts_ms, width, height, rgba, generation);
                } else {
                    tx.recycle_spare(rgba);
                }
                Ok(SeekResult::Frame)
            }
            AdvanceOutcome::Cancelled { cursor_pts_ms } => {
                if let Some(k) = reader.last_keyframe_ms() {
                    self.record_keyframe(k);
                    self.gop_key_pts_ms = Some(k);
                }
                self.cursor_pts_ms = cursor_pts_ms;
                Ok(SeekResult::Cancelled)
            }
            AdvanceOutcome::Eof => {
                self.cursor_pts_ms = None;
                self.gop_key_pts_ms = None;
                player.clear_next(tx);
                player.playhead_ms = target_ms;
                player.needs_align = true;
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
        let now_ms = self.anchor_ms + self.anchor.elapsed().as_millis() as u64;
        if self.next.is_none() && now_ms < self.out_ms {
            self.next = read_next_nv12(reader, engine, tx)?;
        }
        if now_ms >= self.out_ms || self.next.is_none() {
            if tx.editor {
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
                    } else if self.needs_align {
                        if engine.cursor_pts_ms != Some(self.playhead_ms)
                            && !engine.align_reader(self.playhead_ms, reader, tx)?
                        {
                            return Ok(true);
                        }
                        self.needs_align = false;
                    }
                    self.playing = true;
                    if let Err(e) = self.restart_audio(reader, audio) {
                        self.playing = false;
                        return Err(e);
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
    Ok(Some(NextFrame { pts_ms, width, height, rgba }))
}

fn run_player(path: &Path, rx: &Receiver<PlaybackCommand>, tx: &Output, stop: &AtomicBool) {
    struct ReleaseD3dGuard(bool);
    impl Drop for ReleaseD3dGuard {
        fn drop(&mut self) {
            if self.0 {
                clip::library::release_d3d_manager();
            }
        }
    }
    let _d3d = ReleaseD3dGuard(tx.editor);
    let mut reader = match if tx.editor {
        ClipPlayerReader::open_editor(path, 730)
    } else {
        ClipPlayerReader::open_scaled(path, 720)
    } {
        Ok(reader) => reader,
        Err(e) => {
            tx.fail(e);
            return;
        }
    };
    let mut audio = reader
        .has_audio()
        .then(|| WasapiAudioOut::new().ok())
        .flatten();
    let duration = reader.duration_ms();
    let mut player = Player::new(duration);
    let mut engine = SeekEngine::new();
    tx.update(move |v| v.duration = duration);
    if let Err(e) = engine.execute_seek(0, 0, &mut reader, &mut player, tx) {
        tx.fail(e);
    }

    while !stop.load(Ordering::Relaxed) {
        let mut exit = false;
        loop {
            match rx.try_recv() {
                Ok(cmd) => match player.apply(cmd, &mut reader, &mut audio, &mut engine, tx) {
                    Ok(true) => {}
                    Ok(false) => {
                        exit = true;
                        break;
                    }
                    Err(e) => {
                        tx.fail(e);
                        player.pause(&mut audio);
                    }
                },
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

        let (lock, cvar) = &*tx.seek;
        let mut slot = lock.lock().unwrap();
        if slot.desired.is_none() && !slot.cmd_pending && !stop.load(Ordering::Relaxed) {
            slot = cvar.wait(slot).unwrap();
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
struct PendingFrame {
    generation: u64,
    pts_ms: u64,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

struct Output {
    handle: AppHandle<ShellView>,
    editor: bool,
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
        let replaced = self.latest.lock().unwrap().replace(PendingFrame {
            generation,
            pts_ms,
            width,
            height,
            rgba,
        });
        if let Some(old) = replaced {
            self.recycle_spare(old.rgba);
            return;
        }
        let latest = self.latest.clone();
        let spare = self.spare.clone();
        let editor = self.editor;
        self.update(move |v| {
            let Some(pf) = latest.lock().unwrap().take() else {
                return;
            };
            if pf.generation < v.displayed_gen || pf.generation > v.generation {
                *spare.lock().unwrap() = pf.rgba;
                return;
            }
            v.displayed_gen = pf.generation;
            if v.playing || (!editor && pf.generation == v.generation) {
                v.pos = pf.pts_ms;
            }
            if pf.generation == v.generation {
                v.seeking = false;
                v.opening = false;
            }
            let old = v.pixels.replace(pf.width, pf.height, pf.rgba);
            *spare.lock().unwrap() = old;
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
            }),
            Condvar::new(),
        ));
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
            seek_slot: seek_slot.clone(),
            latest_gen: latest_gen.clone(),
            thread: None,
        };
        let Some(handle) = s.handle.clone() else {
            v.opening = false;
            let poster_width = if editor { 730 } else { 720 };
            match ClipPlayerReader::poster_scaled(Path::new(&v.clip.path), poster_width) {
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
            editor,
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
        if let Ok(mut slot) = self.seek_slot.0.lock() {
            slot.pinned = (a, b);
        }
        self.send(PlaybackCommand::SetRange(a, b))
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
            .size(width, height + 122.)
            .radius(RADIUS)
            .fill(C::srgb(SURFACE))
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
        col()
            .center()
            .fill(wash(OVERLAY))
            .on_press(ShellView::close_media)
            .child(card)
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
        self.player = None;
        if !self.trimmer.as_ref().is_some_and(|t| t.busy()) {
            self.trimmer = None
        }
    }
    pub fn open_player(&mut self, c: ClipEntry) {
        if self.player.as_ref().is_some_and(|p| p.clip.path == c.path) {
            return;
        }
        self.player = Some(PlayerView::new(self, c, false))
    }
    pub fn open_trim(&mut self, c: ClipEntry) {
        // The static renderer already has the opening frame at editor resolution.
        // Live playback owns a worker with a different output destination.
        let poster = self.player.take().filter(|v| {
            self.handle.is_none() && v.clip.path == c.path && v.pos == 0 && v.error.is_none()
        });
        let player = poster.unwrap_or_else(|| PlayerView::new(self, c, true));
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
