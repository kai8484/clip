//! Clip trimmer: timeline probing (duration, size, fps, audio presence, waveform), filmstrip
//! frames, a decoded video/audio reader for the in-app player, WASAPI playback output, and a
//! frame-accurate H.264 + AAC export.
//!
//! Everything decodes through `IMFSourceReader` (CPU RGB32 for previews, NV12 for export) and
//! encodes through `IMFSinkWriter`, reusing the D3D11 device manager the clip library already
//! keeps: hardware H.264 encoders only take part when Media Foundation is allowed to use them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

use crate::library::{self, pack, unpack};
use crate::library::Probe;
use crate::log::log;
use crate::mf::{self, Mf, RATE};
use crate::record::mux;

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const EOS: u32 = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;

/// Media Foundation time units (100 ns) per millisecond.
const TICKS: i64 = 10_000;
/// Frames past this dimension are rejected before allocating buffers.
const MAX_DIM: u32 = 16_384;
/// Shortest range a trim may produce.
const MIN_TRIM_MS: u64 = 200;
/// Playback is decoded at most this wide: the player window never needs more.
const PLAYER_MAX_WIDTH: u32 = 1280;

fn ms_of(ticks: i64) -> u64 {
    (ticks.max(0) / TICKS) as u64
}

fn ticks_of(ms: u64) -> i64 {
    ms.min(i64::MAX as u64 / TICKS as u64) as i64 * TICKS
}

fn err(e: windows::core::Error) -> String {
    // The most common failure on a fresh Windows install: no decoder for the clip's codec.
    if e.code() == MF_E_TOPO_CODEC_NOT_FOUND {
        return "Windows can't decode this video. If it's HEVC, install \"HEVC Video Extensions\" from Microsoft Store.".into();
    }
    let m = e.message();
    if m.is_empty() {
        format!("Media Foundation error 0x{:08X}", e.code().0 as u32)
    } else {
        m
    }
}

// --- Timeline metadata -------------------------------------------------------------------

pub struct TimelineMeta {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub has_audio: bool,
    /// Peak magnitude per bucket, normalized to `0.0..=1.0`; empty when the clip has no audio.
    pub waveform: Vec<f32>,
}

/// Duration, dimensions, frame rate, audio presence and a normalized waveform.
pub fn probe_timeline(path: &Path, waveform_buckets: usize) -> Result<TimelineMeta, String> {
    let _mf = Mf::init();
    let (pr, r) = library::probe(path).map_err(|e| e.to_string())?;
    let duration_ms = ms_of(pr.duration);
    let fps = unsafe { video_fps(&r) };
    let has_audio = unsafe { r.GetNativeMediaType(AUDIO, 0).is_ok() };
    let waveform = if has_audio {
        unsafe { decode_waveform(&r, duration_ms, waveform_buckets) }.unwrap_or_else(|e| {
            log(&format!("waveform decode failed for {}: {e}", path.display()));
            vec![0.0; waveform_buckets]
        })
    } else {
        Vec::new()
    };
    Ok(TimelineMeta {
        duration_ms,
        width: pr.width,
        height: pr.height,
        fps,
        has_audio,
        waveform,
    })
}

/// `MF_MT_FRAME_RATE` of the native video type, falling back to 30 fps.
unsafe fn video_fps(r: &IMFSourceReader) -> f32 {
    let rate = r
        .GetNativeMediaType(VIDEO, 0)
        .and_then(|t| t.GetUINT64(&MF_MT_FRAME_RATE))
        .unwrap_or(pack(30, 1));
    let (num, den) = unpack(rate);
    let fps = if den == 0 { 0.0 } else { num as f32 / den as f32 };
    if fps.is_finite() && (1.0..=1000.0).contains(&fps) {
        fps
    } else {
        30.0
    }
}

/// Normalized peak magnitude (`0.0..=1.0`) per waveform bucket directly from the decoded PCM
/// stream, avoiding an intermediate per-millisecond allocation and per-sample float division.
unsafe fn decode_waveform(
    r: &IMFSourceReader,
    duration_ms: u64,
    buckets: usize,
) -> Result<Vec<f32>, String> {
    if duration_ms == 0 || buckets == 0 {
        return Ok(vec![0.0; buckets]);
    }
    r.SetStreamSelection(MF_SOURCE_READER_ANY_STREAM.0 as u32, false).map_err(err)?;
    r.SetStreamSelection(AUDIO, true).map_err(err)?;
    r.SetCurrentMediaType(AUDIO, None, &mf::pcm_type().map_err(|e| e.to_string())?)
        .map_err(err)?;
    let total_ms = duration_ms.min(30 * 60 * 1000) + 1;
    let mut raw_peaks = vec![0u16; buckets];
    let last_bucket = buckets - 1;
    while let Some((pts, _, pcm)) = read_pcm(r)? {
        let start_ms = (pts / TICKS).max(0) as u64;
        for (i, pair) in pcm.as_chunks::<2>().0.iter().enumerate() {
            let ms = start_ms + (i as u64 * 1000) / RATE as u64;
            let slot = ((ms * buckets as u64) / total_ms) as usize;
            let amp = pair[0].unsigned_abs().max(pair[1].unsigned_abs());
            let cell = &mut raw_peaks[slot.min(last_bucket)];
            if amp > *cell {
                *cell = amp;
            }
        }
    }
    let loudest = raw_peaks.iter().copied().max().unwrap_or(0);
    if loudest == 0 {
        return Ok(vec![0.0; buckets]);
    }
    let inv = 1.0 / loudest as f32;
    Ok(raw_peaks.into_iter().map(|v| (v as f32 * inv).clamp(0.0, 1.0)).collect())
}

/// Max-reduces `peaks` into `buckets` and normalizes the result to `0.0..=1.0`.
#[cfg(test)]
fn downsample_waveform_peaks(peaks: &[f32], buckets: usize) -> Vec<f32> {
    let mut out = vec![0f32; buckets];
    if buckets == 0 || peaks.is_empty() {
        return out;
    }
    for (i, &p) in peaks.iter().enumerate() {
        let slot = (i * buckets / peaks.len()).min(buckets - 1);
        let p = p.max(0.0);
        if p > out[slot] {
            out[slot] = p;
        }
    }
    let loudest = out.iter().copied().fold(0f32, f32::max);
    if loudest > 0.0 {
        for v in &mut out {
            *v = (*v / loudest).clamp(0.0, 1.0);
        }
    }
    out
}

// --- RMS32 readers -----------------------------------------------------------------------

/// Scales `w`x`h` down to `max_w` keeping the aspect ratio (even dimensions, never upscaled).
fn fit(w: u32, h: u32, max_w: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (0, 0);
    }
    let tw = max_w.min(w) & !1;
    let th = ((tw as u64 * h as u64 / w as u64) as u32).max(2) & !1;
    (tw.max(2), th)
}

/// The bytes of one decoded `MFVideoFormat_RGB32` sample as top-down BGRA, alpha set to opaque.
fn sample_bgra(s: &IMFSample, w: u32, h: u32, stride: i32) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
        return None;
    }
    let (wu, hu) = (w as usize, h as usize);
    let row = wu.checked_mul(4)?;
    let len = row.checked_mul(hu)?;
    unsafe {
        let b = s.ConvertToContiguousBuffer().ok()?;
        let mut p = std::ptr::null_mut();
        let mut cap = 0u32;
        b.Lock(&mut p, None, Some(&mut cap)).ok()?;
        let out = (|| {
            let base = library::check_contiguous(p, stride, cap as usize, row, hu).ok()?;
            let pitch = stride.unsigned_abs() as usize;
            let mut bgra = vec![0u8; len];
            for y in 0..hu {
                let src = std::slice::from_raw_parts(base.add(y * pitch), row);
                let dst = &mut bgra[y * row..(y + 1) * row];
                dst.copy_from_slice(src);
                for px in dst.as_chunks_mut::<4>().0 {
                    px[3] = 0xFF;
                }
            }
            Some(bgra)
        })();
        let _ = b.Unlock();
        out
    }
}

/// One video stream decoded to scaled, top-down BGRA frames.
struct BgraReader {
    r: IMFSourceReader,
    w: u32,
    h: u32,
    stride: i32,
}

impl BgraReader {
    /// Switches an open reader to RGB32 output at `w`x`h`.
    fn from_reader(r: IMFSourceReader, w: u32, h: u32) -> Result<Self, String> {
        if w == 0 || h == 0 {
            return Err("The file has no decodable video.".into());
        }
        unsafe {
            r.SetStreamSelection(MF_SOURCE_READER_ANY_STREAM.0 as u32, false).map_err(err)?;
            r.SetStreamSelection(VIDEO, true).map_err(err)?;
            let t = MFCreateMediaType().map_err(err)?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(err)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(err)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(err)?;
            r.SetCurrentMediaType(VIDEO, None, &t).map_err(err)?;
            let cur = r.GetCurrentMediaType(VIDEO).map_err(err)?;
            let stride = cur
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|s| s as i32)
                .unwrap_or((w * 4) as i32);
            Ok(Self { r, w, h, stride })
        }
    }

    /// Re-reads frame size and stride after a mid-stream format change.
    fn refresh(&mut self) -> Result<(), String> {
        unsafe {
            let cur = self.r.GetCurrentMediaType(VIDEO).map_err(err)?;
            let size = cur.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(pack(self.w, self.h));
            let (w, h) = unpack(size);
            if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
                return Err(format!("invalid video frame size {w}x{h}"));
            }
            if let Ok(sub) = cur.GetGUID(&MF_MT_SUBTYPE) {
                if sub != MFVideoFormat_RGB32 {
                    return Err("decoder switched to an unexpected video subtype".into());
                }
            }
            self.w = w;
            self.h = h;
            self.stride = cur
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|s| s as i32)
                .unwrap_or((w * 4) as i32);
        }
        Ok(())
    }

    /// Next decoded frame as `(pts, duration, BGRA)`, or `None` at end of stream.
    fn next(&mut self) -> Result<Option<(i64, i64, Vec<u8>)>, String> {
        unsafe {
            loop {
                let (mut flags, mut ts, mut s) = (0u32, 0i64, None);
                self.r
                    .ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut s))
                    .map_err(err)?;
                if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                    self.refresh()?;
                }
                if let Some(s) = s {
                    let d = s.GetSampleDuration().unwrap_or(166_666);
                    let bgra = sample_bgra(&s, self.w, self.h, self.stride)
                        .ok_or_else(|| "decoded frame is shorter than its dimensions".to_string())?;
                    return Ok(Some((ts, d, bgra)));
                }
                if flags & EOS != 0 {
                    return Ok(None);
                }
            }
        }
    }

    fn seek(&self, ticks: i64) -> Result<(), String> {
        unsafe { library::seek(&self.r, ticks) }.map_err(|e| e.to_string())
    }

    /// Frame at (or before) `ticks`, decoded in a single read.
    fn frame_at(&mut self, ticks: i64) -> Result<Option<(i64, i64, Vec<u8>)>, String> {
        self.seek(ticks)?;
        self.next()
    }

}

/// Opens a decoder producing BGRA frames at most `max_w` wide, plus what the probe learned.
///
/// The CPU video processor rejects some codecs and drivers, so the GPU decoder on the shared
/// device manager gets a turn before the decode is reported as failed (the clip library's covers
/// fall back the same way).
fn open_bgra(path: &Path, max_w: u32) -> Result<(BgraReader, Probe), String> {
    let (pr, r) = library::probe(path).map_err(|e| e.to_string())?;
    let (w, h) = fit(pr.width, pr.height, max_w.max(2));
    match BgraReader::from_reader(r, w, h) {
        Ok(v) => Ok((v, pr)),
        Err(cpu) => {
            let gpu = library::d3d_manager().ok().and_then(|mgr| {
                let r = unsafe { library::reader(path, true, Some(&mgr), true) }.ok()?;
                BgraReader::from_reader(r, w, h).ok()
            });
            match gpu {
                Some(v) => Ok((v, pr)),
                None => Err(cpu),
            }
        }
    }
}

// --- Filmstrip ---------------------------------------------------------------------------

pub struct FilmstripFrame {
    pub time_ms: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Index of the entry nearest `ms` in an ascending `times` list, in O(1) for evenly spaced
/// entries: the proportional guess lands within a slot or two, and a bounded walk corrects it.
pub fn nearest_index(times: &[u64], duration_ms: u64, ms: u64) -> Option<usize> {
    let last = times.len().checked_sub(1)?;
    let span = duration_ms.max(times[last]).max(1) as u128;
    let mut i = (((ms as u128) * last as u128) / span) as usize;
    i = i.min(last);
    while i < last && times[i + 1] <= ms {
        i += 1;
    }
    while i > 0 && times[i] > ms {
        i -= 1;
    }
    if i < last && ms.saturating_sub(times[i]) > times[i + 1].saturating_sub(ms) {
        i += 1;
    }
    Some(i)
}

/// Pre-decoded preview frames indexed by presentation time.
///
/// The trimmer fills this once in the background when it opens, then every handle drag is a
/// nearest-frame lookup (a proportional index plus a one-slot correction), never a decode.
pub struct ScrubFrameCache {
    times_ms: Vec<u64>,
    frames: Vec<Arc<DecodedFrame>>,
    duration_ms: u64,
}

impl ScrubFrameCache {
    pub fn empty() -> Self {
        Self { times_ms: Vec::new(), frames: Vec::new(), duration_ms: 0 }
    }

    /// Indexes already-decoded frames by their presentation time.
    pub fn from_frames(duration_ms: u64, mut frames: Vec<DecodedFrame>) -> Self {
        frames.sort_by_key(|f| f.pts_ms);
        frames.dedup_by_key(|f| f.pts_ms);
        let times_ms = frames.iter().map(|f| f.pts_ms).collect();
        Self { times_ms, frames: frames.into_iter().map(Arc::new).collect(), duration_ms }
    }

    /// Decodes a bounded set of evenly spaced preview frames in one background pass.
    pub fn build(path: &Path, max_frames: usize, max_width: u32) -> Result<Self, String> {
        Ok(extract_previews(path, 0, 0, max_frames, max_width)?.scrub)
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn time_ms(&self, index: usize) -> Option<u64> {
        self.times_ms.get(index).copied()
    }

    pub fn frame(&self, index: usize) -> Option<Arc<DecodedFrame>> {
        self.frames.get(index).cloned()
    }

    /// Index of the frame nearest `ms` in O(1): the proportional guess is at most a few slots
    /// off because frames are evenly spaced, so a bounded walk corrects it.
    pub fn lookup_index(&self, ms: u64) -> Option<usize> {
        nearest_index(&self.times_ms, self.duration_ms, ms)
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    /// Nearest pre-decoded frame for `ms`; a shared handle, so serving it copies nothing.
    pub fn lookup(&self, ms: u64) -> Option<Arc<DecodedFrame>> {
        self.lookup_index(ms).and_then(|i| self.frame(i))
    }
}

/// Filmstrip cells plus the scrub cache decoded in the same pass.
pub struct TrimPreviews {
    pub filmstrip: Vec<FilmstripFrame>,
    pub scrub: ScrubFrameCache,
}

/// `count` evenly spaced frames across the clip, each at most `max_width` pixels wide.
pub fn extract_filmstrip(path: &Path, count: usize, max_width: u32) -> Result<Vec<FilmstripFrame>, String> {
    Ok(extract_previews(path, count, max_width, 0, max_width)?.filmstrip)
}

/// One decode pass feeding both the filmstrip and the scrub cache.
///
/// Up to `max_scrub_frames` preview frames are sampled (about one every 50 ms, at least 24), at
/// `scrub_width`; the filmstrip reuses that same pass instead of decoding the clip twice.
pub fn extract_previews(
    path: &Path,
    filmstrip_count: usize,
    filmstrip_width: u32,
    max_scrub_frames: usize,
    scrub_width: u32,
) -> Result<TrimPreviews, String> {
    let _mf = Mf::init();
    let (mut v, pr) = open_bgra(path, scrub_width.max(filmstrip_width))?;
    let (w, h) = (v.w, v.h);
    let duration = pr.duration.max(0);
    let duration_ms = ms_of(duration);
    let wanted = (duration_ms / 50).max(24) as usize;
    let count = wanted.min(max_scrub_frames.max(filmstrip_count)).max(filmstrip_count);
    if count == 0 {
        return Ok(TrimPreviews { filmstrip: Vec::new(), scrub: ScrubFrameCache::empty() });
    }
    let mut frames = Vec::with_capacity(count.min(wanted));
    for i in 0..count {
        // Sample the middle of each slice so the strip never opens on a black first frame.
        let t = duration * (2 * i as i64 + 1) / (2 * count as i64);
        let mut frame = v.frame_at(t)?;
        if frame.is_none() && t > 0 {
            frame = v.frame_at(0)?;
        }
        let Some((pts, _, bgra)) = frame else { continue };
        if frames.len() < wanted {
            frames.push(DecodedFrame {
                pts_ms: ms_of(if pts > 0 { pts } else { t }),
                width: w,
                height: h,
                bgra,
            });
        }
    }
    let filmstrip = if filmstrip_count == 0 || frames.is_empty() {
        Vec::new()
    } else {
        (0..filmstrip_count)
            .map(|j| {
                let f = &frames[(j * frames.len() / filmstrip_count).min(frames.len() - 1)];
                FilmstripFrame {
                    time_ms: f.pts_ms,
                    width: f.width,
                    height: f.height,
                    bgra: f.bgra.clone(),
                }
            })
            .collect()
    };
    Ok(TrimPreviews { filmstrip, scrub: ScrubFrameCache::from_frames(duration_ms, frames) })
}

// --- Playback readers --------------------------------------------------------------------

pub struct DecodedFrame {
    pub pts_ms: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Trim preview playback: scaled BGRA video frames plus the clip's 48 kHz stereo PCM.
pub struct ClipPlayerReader {
    video: BgraReader,
    audio: Option<IMFSourceReader>,
    duration_ms: u64,
    /// Keeps COM + Media Foundation alive for as long as any reader above exists (dropped last).
    _mf: Mf,
}

impl ClipPlayerReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        let mf = Mf::init();
        let (video, pr) = open_bgra(path, PLAYER_MAX_WIDTH)?;
        let duration_ms = ms_of(pr.duration);
        let audio = unsafe { audio_reader(path) }.ok();
        Ok(Self { video, audio, duration_ms, _mf: mf })
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// Jumps both streams to `ms`: the next video frame starts at the following keyframe.
    pub fn seek(&mut self, ms: u64) -> Result<(), String> {
        let t = ticks_of(ms);
        self.video.seek(t)?;
        if let Some(a) = &self.audio {
            unsafe { library::seek(a, t) }.map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Jumps only the video stream. Scrubbing shows a still frame, so the audio decoder need not
    /// be flushed and re-primed on every drag tick; playback resyncs it with `seek`.
    pub fn seek_video(&mut self, ms: u64) -> Result<(), String> {
        self.video.seek(ticks_of(ms))
    }

    /// Fast scrub seek: jump the video stream and decode just the first frame the decoder hands
    /// back (the keyframe at or before `ms`) instead of walking every frame up to `ms`.
    pub fn seek_preview(&mut self, ms: u64) -> Result<Option<DecodedFrame>, String> {
        self.video.seek(ticks_of(ms))?;
        self.read_video_frame()
    }

    pub fn read_video_frame(&mut self) -> Result<Option<DecodedFrame>, String> {
        Ok(self.video.next()?.map(|(pts, _, bgra)| DecodedFrame {
            pts_ms: ms_of(pts),
            width: self.video.w,
            height: self.video.h,
            bgra,
        }))
    }

    /// Next decoded PCM chunk (48 kHz stereo interleaved `i16`), or `None` at end of stream.
    pub fn read_audio_chunk(&mut self) -> Result<Option<Vec<i16>>, String> {
        let Some(a) = &self.audio else { return Ok(None) };
        Ok(unsafe { read_pcm(a) }?.map(|(_, _, pcm)| pcm))
    }
}

// --- WASAPI output -----------------------------------------------------------------------

/// Shared-mode WASAPI renderer for the trim preview: accepts 48 kHz stereo `i16` and lets the
/// audio engine convert to the device format.
pub struct WasapiAudioOut {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    muted: bool,
    started: bool,
    /// Keeps COM alive while the interfaces above are in use (dropped last).
    _mf: Mf,
}

impl WasapiAudioOut {
    pub fn new() -> Result<Self, String> {
        let mf = Mf::init();
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("No audio output device: {}", err(e)))?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| format!("No audio output device: {}", err(e)))?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("Audio output unavailable: {}", err(e)))?;
            let fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: RATE as u32,
                nAvgBytesPerSec: RATE as u32 * mf::FRAME_BYTES as u32,
                nBlockAlign: mf::FRAME_BYTES as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &fmt, None)
                .map_err(|e| format!("Audio output unavailable: {}", err(e)))?;
            let render: IAudioRenderClient = client
                .GetService()
                .map_err(|e| format!("Audio output unavailable: {}", err(e)))?;
            let buffer_frames = client
                .GetBufferSize()
                .map_err(|e| format!("Audio output unavailable: {}", err(e)))?;
            Ok(Self { client, render, buffer_frames, muted: false, started: false, _mf: mf })
        }
    }

    pub fn start(&mut self) -> Result<(), String> {
        if self.started {
            return Ok(());
        }
        unsafe { self.client.Start() }.map_err(err)?;
        self.started = true;
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), String> {
        if !self.started {
            return Ok(());
        }
        self.started = false;
        unsafe { self.client.Stop() }.map_err(err)
    }

    /// Drops everything already queued: the next `write_pcm` starts immediately. A running stream
    /// must be stopped first (WASAPI rejects `Reset` while it is running).
    pub fn flush(&mut self) -> Result<(), String> {
        let was_running = self.started;
        if was_running {
            self.stop()?;
        }
        unsafe { self.client.Reset() }.map_err(err)?;
        if was_running {
            self.start()?;
        }
        Ok(())
    }

    /// Queues as much of `pcm` as the device buffer takes and returns the frames written, which
    /// may be fewer than requested (or 0) when the endpoint is behind.
    pub fn write_pcm(&mut self, pcm: &[i16]) -> Result<usize, String> {
        let total = pcm.len() / 2;
        let mut done = 0usize;
        let mut waits = 0u32;
        while done < total {
            let padding = unsafe { self.client.GetCurrentPadding() }.map_err(err)?;
            let free = self.buffer_frames.saturating_sub(padding) as usize;
            if free == 0 {
                // 100 ms of spinning is plenty: a stalled endpoint must not block the UI thread.
                if waits >= 50 {
                    break;
                }
                waits += 1;
                std::thread::sleep(std::time::Duration::from_millis(2));
                continue;
            }
            let n = free.min(total - done);
            let n = u32::try_from(n).map_err(|_| "audio buffer overflow".to_string())?;
            unsafe {
                let p = self.render.GetBuffer(n).map_err(err)?;
                if p.is_null() {
                    return Err("Audio output returned no buffer.".into());
                }
                let src = &pcm[done * 2..(done + n as usize) * 2];
                if self.muted || src.is_empty() {
                    std::ptr::write_bytes(p, 0, n as usize * mf::FRAME_BYTES);
                } else {
                    std::ptr::copy_nonoverlapping(src.as_ptr().cast(), p, n as usize * mf::FRAME_BYTES);
                }
                self.render.ReleaseBuffer(n, 0).map_err(err)?;
            }
            done += n as usize;
        }
        Ok(done)
    }

    /// Silences the preview without touching the system volume.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }
}

impl Drop for WasapiAudioOut {
    fn drop(&mut self) {
        if self.started {
            let _ = unsafe { self.client.Stop() };
        }
    }
}

// --- Export ------------------------------------------------------------------------------

/// Frame-accurate H.264 + AAC export of `[start_ms, end_ms)`.
///
/// `replace` rewrites `src` in place through a temporary sibling; otherwise a new clip is written
/// next to `dst` under a non-colliding name.
pub fn trim_clip(
    src: &Path,
    dst: &Path,
    start_ms: u64,
    end_ms: u64,
    replace: bool,
    mut on_progress: impl FnMut(f32),
) -> Result<PathBuf, String> {
    validate_trim_range(start_ms, end_ms)?;
    if !src.is_file() {
        return Err("Clip file not found.".into());
    }
    let target = if replace {
        src.to_path_buf()
    } else {
        if dst.file_name().is_none() {
            return Err("Invalid destination path.".into());
        }
        non_colliding(dst)
    };
    let tmp = temp_sibling(&target)?;
    on_progress(0.0);
    if let Err(e) = export(src, &tmp, start_ms, end_ms, &mut on_progress) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // Best effort, exactly like the recorder: the muxed file is already valid, so a failure only
    // costs an initial seek in players that cannot read a trailing `moov`.
    match mux::faststart(&tmp) {
        Ok(true) => log("trim: moved moov before mdat (faststart)"),
        Ok(false) => {}
        Err(e) => log(&format!("trim: clip left non-faststart: {e:?}")),
    }
    if let Err(e) = replace_file(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    on_progress(1.0);
    Ok(target)
}

fn validate_trim_range(start_ms: u64, end_ms: u64) -> Result<(), String> {
    if end_ms <= start_ms {
        return Err("Trim end must be after the trim start.".into());
    }
    if end_ms - start_ms < MIN_TRIM_MS {
        return Err(format!("Trimmed clips must be at least {MIN_TRIM_MS} ms long."));
    }
    Ok(())
}

/// Non-colliding `<stem>_trim.mp4`, `<stem>_trim_2.mp4`, … next to `src`.
pub fn trimmed_copy_path(src: &Path) -> PathBuf {
    let dir = src.parent().unwrap_or(Path::new("."));
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".into());
    let first = dir.join(format!("{stem}_trim.mp4"));
    if !first.exists() {
        return first;
    }
    for i in 2..1000 {
        let next = dir.join(format!("{stem}_trim_{i}.mp4"));
        if !next.exists() {
            return next;
        }
    }
    first
}

/// `path`, or the first free `_2`, `_3`, … variant of it.
fn non_colliding(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".into());
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mp4".into());
    for i in 2..1000 {
        let next = dir.join(format!("{stem}_{i}.{ext}"));
        if !next.exists() {
            return next;
        }
    }
    path.to_path_buf()
}

/// Reserves a fresh `.tmp` sibling in the destination folder, so the gallery never sees a
/// half-written clip (the extension is not a video one, so scans skip it).
fn temp_sibling(path: &Path) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip.mp4".into());
    let pid = std::process::id();
    for i in 0..32 {
        let candidate = path.with_file_name(format!(".{name}.trim{pid}-{i}.tmp"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(f) => {
                drop(f);
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "Couldn't create a temporary file next to {}: {e}",
                    path.display()
                ))
            }
        }
    }
    Err(format!("Couldn't create a temporary file next to {}", path.display()))
}

/// Renames over `target`, retrying briefly: a lingering thumbnail or player handle can hold the
/// destination open for a few dozen milliseconds.
fn replace_file(tmp: &Path, target: &Path) -> Result<(), String> {
    let mut last = None;
    for attempt in 0..5 {
        match std::fs::rename(tmp, target) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = Some(e);
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
    }
    Err(format!(
        "Couldn't replace {} (it may be open in another program): {}",
        target.display(),
        last.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Decodes, re-stamps and re-encodes `[start, end)` into `out`.
fn export(
    src: &Path,
    out: &Path,
    start_ms: u64,
    end_ms: u64,
    on_progress: &mut impl FnMut(f32),
) -> Result<(), String> {
    let start = ticks_of(start_ms);
    let end = ticks_of(end_ms);
    let gpu = library::d3d_manager().ok();
    if gpu.is_some() {
        match unsafe { export_with(src, out, start, end, gpu.as_ref(), on_progress) } {
            Ok(()) => return Ok(()),
            Err(e) => {
                // Hardware decode hands out DXGI surfaces the sink writer may refuse on this
                // driver; the CPU NV12 path always works, so retry once without the manager.
                log(&format!("trim: GPU transcode failed ({e}), retrying on the CPU"));
                let _ = std::fs::remove_file(out);
                on_progress(0.0);
            }
        }
    }
    unsafe { export_with(src, out, start, end, None, on_progress) }
}

unsafe fn export_with(
    src: &Path,
    out: &Path,
    start: i64,
    end: i64,
    gpu: Option<&IMFDXGIDeviceManager>,
    on_progress: &mut impl FnMut(f32),
) -> Result<(), String> {
    let _mf = Mf::init();

    // --- source: NV12 video (native size) + PCM audio when the clip has any ------------------
    let vreader = library::reader(src, true, gpu, false).map_err(|e| e.to_string())?;
    let native = vreader.GetNativeMediaType(VIDEO, 0).map_err(err)?;
    let (w, h) = unpack(native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
        return Err(format!("invalid video frame size {w}x{h}"));
    }
    let (num, den) = unpack(native.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(pack(30, 1)));
    let (num, den) = if den == 0 { unpack(pack(30, 1)) } else { (num, den) };
    let rate = pack(num, den);
    let fps = (num as f32 / den.max(1) as f32).clamp(1.0, 1000.0);
    let frame_dur = (10_000_000.0 / fps) as i64;

    let vtype = nv12_type(w, h, rate).map_err(err)?;
    vreader.SetStreamSelection(MF_SOURCE_READER_ANY_STREAM.0 as u32, false).map_err(err)?;
    vreader.SetStreamSelection(VIDEO, true).map_err(err)?;
    vreader.SetCurrentMediaType(VIDEO, None, &vtype).map_err(err)?;

    // A silent clip needs no second reader at all: skip opening one when the source has no
    // audio stream (the video reader already knows).
    let has_audio = vreader.GetNativeMediaType(AUDIO, 0).is_ok();
    let areader = if has_audio { audio_reader(src).ok() } else { None };
    if let Some(a) = &areader {
        library::seek(a, start).map_err(|e| e.to_string())?;
    }

    // --- sink: H.264 (+ AAC) into an MP4 ----------------------------------------------------
    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 4).map_err(err)?;
    let attrs = attrs.unwrap();
    attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4).map_err(err)?;
    attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1).map_err(err)?;
    attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1).map_err(err)?;
    if let Some(m) = gpu {
        attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, m).map_err(err)?;
    }
    let url = windows::core::HSTRING::from(out.as_os_str());
    let writer = MFCreateSinkWriterFromURL(&url, None, &attrs).map_err(err)?;
    let vs = writer.AddStream(&h264_type(w, h, rate).map_err(err)?).map_err(err)?;
    writer.SetInputMediaType(vs, &vtype, None).map_err(err)?;
    let as_ = match &areader {
        Some(_) => {
            let s = writer.AddStream(&mf::aac_type().map_err(|e| e.to_string())?).map_err(err)?;
            writer
                .SetInputMediaType(s, &mf::pcm_type().map_err(|e| e.to_string())?, None)
                .map_err(err)?;
            Some(s)
        }
        None => None,
    };
    writer.BeginWriting().map_err(err)?;

    // --- transcode loop: interleave video and audio by presentation time ---------------------
    library::seek(&vreader, start).map_err(|e| e.to_string())?;
    let mut video = next_video(&vreader, start, end, frame_dur)?;
    let mut audio = match &areader {
        Some(a) => next_audio(a, start, end, 0)?,
        None => None,
    };
    let mut audio_frames = 0i64;
    let mut frames = 0u64;
    let span = (end - start).max(1) as f32;
    let mut last_progress = -1.0f32;
    loop {
        let take_video = match (&video, &audio) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some((vp, _, _)), Some((ap, ..))) => vp - start <= *ap,
        };
        if take_video {
            let (pts, dur, sample) = video.take().unwrap();
            sample.SetSampleTime(pts - start).map_err(err)?;
            sample.SetSampleDuration(dur).map_err(err)?;
            writer.WriteSample(vs, &sample).map_err(err)?;
            frames += 1;
            let progress = (((pts - start) as f32) / span).clamp(0.0, 1.0);
            if progress - last_progress >= 0.005 {
                last_progress = progress;
                on_progress(progress);
            }
            video = next_video(&vreader, start, end, frame_dur)?;
        } else {
            let (rel, sample, first, last) = audio.take().unwrap();
            let Some(sink) = as_ else {
                audio = None;
                continue;
            };
            write_audio(&writer, sink, rel, &sample, first, last)?;
            audio_frames += (last - first) as i64;
            audio = match &areader {
                Some(a) => next_audio(a, start, end, audio_frames)?,
                None => None,
            };
        }
    }
    if frames == 0 {
        return Err("That range contains no video frames.".into());
    }
    writer.Finalize().map_err(err)?;
    Ok(())
}

/// Queues PCM as AAC-sized chunks so the encoder never sees one enormous sample.
fn write_pcm(writer: &IMFSinkWriter, stream: u32, rel: i64, pcm: &[i16]) -> Result<(), String> {
    const CHUNK: usize = 1024;
    let total = pcm.len() / 2;
    let mut done = 0usize;
    while done < total {
        let frames = CHUNK.min(total - done);
        let slice = &pcm[done * 2..(done + frames) * 2];
        let bytes =
            unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), frames * mf::FRAME_BYTES) };
        let t = rel + mf::time_of(done as i64);
        let d = mf::time_of((done + frames) as i64) - mf::time_of(done as i64);
        let sample = unsafe { mf::sample(bytes, t, d.max(1)) }.map_err(|e| e.to_string())?;
        unsafe { writer.WriteSample(stream, &sample) }.map_err(err)?;
        done += frames;
    }
    Ok(())
}

/// NV12 input type for both the decoder output and the encoder input.
unsafe fn nv12_type(w: u32, h: u32, rate: u64) -> windows::core::Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
    t.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    Ok(t)
}

/// H.264 output type matching the source geometry.
unsafe fn h264_type(w: u32, h: u32, rate: u64) -> windows::core::Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
    t.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
    t.SetUINT32(&MF_MT_AVG_BITRATE, h264_bitrate(w, h, rate))?;
    Ok(t)
}

/// ~0.1 bit per pixel per frame: transparent for screen recordings, small for play footage.
fn h264_bitrate(w: u32, h: u32, rate: u64) -> u32 {
    let (num, den) = unpack(rate);
    let fps = (num as f64 / den.max(1) as f64).clamp(1.0, 240.0);
    (w as f64 * h as f64 * fps * 0.1).clamp(2_000_000.0, 24_000_000.0) as u32
}

/// Next video frame at or after `start` and before `end`, clamped to the trimmed duration.
unsafe fn next_video(
    r: &IMFSourceReader,
    start: i64,
    end: i64,
    frame_dur: i64,
) -> Result<Option<(i64, i64, IMFSample)>, String> {
    loop {
        let (mut flags, mut ts, mut s) = (0u32, 0i64, None);
        r.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut s))
            .map_err(err)?;
        if let Some(s) = s {
            // Frames that start before the in-point are dropped: the clip starts exactly there.
            if ts < start {
                continue;
            }
            if ts >= end {
                return Ok(None);
            }
            let dur = s.GetSampleDuration().unwrap_or(frame_dur).max(1);
            return Ok(Some((ts, dur.min(end - ts).max(1), s)));
        }
        if flags & EOS != 0 {
            return Ok(None);
        }
    }
}

/// Next audio chunk overlapping `[start, end)`, trimmed to the in/out points and re-based on the
/// frames already emitted.
///
/// The chunk is returned as the source reader's own sample plus the sample-index window to write,
/// so the export loop never copies PCM into an intermediate `Vec` (the decoder's buffer is only
/// copied once, by the encoder, in `write_audio`).
unsafe fn next_audio(
    r: &IMFSourceReader,
    start: i64,
    end: i64,
    emitted: i64,
) -> Result<Option<(i64, IMFSample, usize, usize)>, String> {
    loop {
        let (mut flags, mut ts, mut s) = (0u32, 0i64, None);
        r.ReadSample(AUDIO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut s))
            .map_err(err)?;
        let Some(s) = s else {
            if flags & EOS != 0 {
                return Ok(None);
            }
            continue;
        };
        let total = (s.GetTotalLength().map_err(err)? as usize / mf::FRAME_BYTES) as i64;
        if total == 0 {
            continue;
        }
        if ts >= end {
            return Ok(None);
        }
        let dur = s.GetSampleDuration().unwrap_or_else(|_| mf::time_of(total));
        if ts + dur <= start {
            continue;
        }
        let mut first = 0i64;
        if ts < start {
            first = mf::frames_at(start - ts).clamp(0, total);
        }
        let mut last = total;
        if ts + dur > end {
            last = last.min(mf::frames_at(end - ts).max(1));
        }
        if last <= first {
            continue;
        }
        let rel = if emitted == 0 {
            (ts + mf::time_of(first) - start).max(0)
        } else {
            mf::time_of(emitted)
        };
        return Ok(Some((rel, s, first as usize, last as usize)));
    }
}

/// Writes the `[first, last)` sample window of a decoded PCM chunk to the AAC encoder, straight
/// from the source sample's locked buffer: no intermediate allocation or copy of the PCM.
unsafe fn write_audio(
    writer: &IMFSinkWriter,
    stream: u32,
    rel: i64,
    sample: &IMFSample,
    first: usize,
    last: usize,
) -> Result<(), String> {
    let b = sample.ConvertToContiguousBuffer().map_err(err)?;
    let mut p = std::ptr::null_mut();
    let mut len = 0u32;
    b.Lock(&mut p, None, Some(&mut len)).map_err(err)?;
    let result = (|| {
        if p.is_null() {
            return Ok(());
        }
        let total = (len as usize / mf::FRAME_BYTES).min(last);
        let pcm = std::slice::from_raw_parts(p.cast::<i16>(), total * 2);
        write_pcm(writer, stream, rel, &pcm[first * 2..])
    })();
    let unlock = b.Unlock().map_err(err);
    result?;
    unlock
}

/// Opens an audio-only reader that outputs 48 kHz stereo PCM.
unsafe fn audio_reader(path: &Path) -> Result<IMFSourceReader, String> {
    let r = library::reader(path, false, None, false).map_err(|e| e.to_string())?;
    r.SetStreamSelection(MF_SOURCE_READER_ANY_STREAM.0 as u32, false).map_err(err)?;
    r.SetStreamSelection(AUDIO, true).map_err(err)?;
    r.SetCurrentMediaType(AUDIO, None, &mf::pcm_type().map_err(|e| e.to_string())?)
        .map_err(err)?;
    Ok(r)
}

/// One decoded PCM chunk: `(pts, duration, 48 kHz stereo interleaved i16)`.
unsafe fn read_pcm(r: &IMFSourceReader) -> Result<Option<(i64, i64, Vec<i16>)>, String> {
    loop {
        let (mut flags, mut ts, mut s) = (0u32, 0i64, None);
        r.ReadSample(AUDIO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut s))
            .map_err(err)?;
        if let Some(s) = s {
            let b = s.ConvertToContiguousBuffer().map_err(err)?;
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            b.Lock(&mut p, None, Some(&mut len)).map_err(err)?;
            let out = if p.is_null() || len < 4 {
                None
            } else {
                let samples = (len as usize / mf::FRAME_BYTES) * 2;
                Some(std::slice::from_raw_parts(p.cast::<i16>(), samples).to_vec())
            };
            let unlock = b.Unlock().map_err(err);
            unlock?;
            if let Some(pcm) = out {
                let dur = s.GetSampleDuration().unwrap_or_else(|_| mf::time_of((pcm.len() / 2) as i64));
                return Ok(Some((ts, dur, pcm)));
            }
            continue;
        }
        if flags & EOS != 0 {
            return Ok(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clip-trim-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn picks_a_free_trimmed_copy_path() {
        let dir = temp_dir("copy");
        let src = dir.join("clip_2026-11-15_23-38-30.mp4");
        std::fs::write(&src, b"x").unwrap();

        assert_eq!(trimmed_copy_path(&src), dir.join("clip_2026-11-15_23-38-30_trim.mp4"));
        std::fs::write(dir.join("clip_2026-11-15_23-38-30_trim.mp4"), b"y").unwrap();
        assert_eq!(trimmed_copy_path(&src), dir.join("clip_2026-11-15_23-38-30_trim_2.mp4"));
        std::fs::write(dir.join("clip_2026-11-15_23-38-30_trim_2.mp4"), b"z").unwrap();
        assert_eq!(trimmed_copy_path(&src), dir.join("clip_2026-11-15_23-38-30_trim_3.mp4"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_trim_ranges() {
        assert!(validate_trim_range(0, 200).is_ok());
        assert!(validate_trim_range(1_000, 5_000).is_ok());
        assert!(validate_trim_range(5_000, 5_000).is_err());
        assert!(validate_trim_range(5_000, 4_000).is_err());
        assert!(validate_trim_range(1_000, 1_199).is_err());
        assert!(validate_trim_range(1_000, 1_200).is_ok());
    }

    #[test]
    fn downsamples_waveform_peaks() {
        // An empty series yields silence at the requested resolution.
        assert_eq!(downsample_waveform_peaks(&[], 4), vec![0.0; 4]);
        assert_eq!(downsample_waveform_peaks(&[0.5, 0.5], 0), Vec::<f32>::new());

        // Max per bucket, then normalized so the loudest bucket is 1.0.
        let peaks = [0.1, 0.2, 0.5, 0.25, 0.0, 0.0, 0.4, 0.1];
        let bars = downsample_waveform_peaks(&peaks, 4);
        assert_eq!(bars.len(), 4);
        assert!((bars[0] - 0.4).abs() < 1e-6, "{bars:?}");
        assert!((bars[1] - 1.0).abs() < 1e-6, "{bars:?}");
        assert!((bars[2] - 0.0).abs() < 1e-6, "{bars:?}");
        assert!((bars[3] - 0.8).abs() < 1e-6, "{bars:?}");
        assert!(bars.iter().all(|v| (0.0..=1.0).contains(v)));

        // Silence stays flat instead of dividing by zero, and output never exceeds the buckets.
        assert_eq!(downsample_waveform_peaks(&[0.0; 8], 3), vec![0.0; 3]);
        assert_eq!(downsample_waveform_peaks(&[0.3; 2], 64).len(), 64);
        // More buckets than samples still covers every slot.
        assert_eq!(downsample_waveform_peaks(&[0.0, 0.0, 1.0], 5).iter().filter(|v| **v > 0.0).count(), 1);
    }

    // Benchmarks ---------------------------------------------------------------------------

    const BENCH_CLIP: &str =
        r"Z:\other shit\Downloads\clip\clips\clip_2026-12-06_21-41-03.mp4";
    const BENCH_SCRUBS: usize = 60;

    fn bench_positions(duration_ms: u64) -> Vec<u64> {
        (0..BENCH_SCRUBS)
            .map(|i| duration_ms * i as u64 / BENCH_SCRUBS as u64)
            .collect()
    }

    fn bench_ms(d: std::time::Duration) -> f64 {
        d.as_secs_f64() * 1000.0
    }

    /// Reports total, average and p95 for one benchmark stage.
    fn bench_report(stage: &str, samples: &mut [std::time::Duration]) -> f64 {
        samples.sort_unstable();
        let total: std::time::Duration = samples.iter().sum();
        let avg_us = total.as_secs_f64() * 1e6 / samples.len() as f64;
        let p95 = samples[(samples.len() * 95 / 100).min(samples.len() - 1)];
        println!(
            "BENCH scrub {stage}: total={:.3}ms avg={:.1}us p95={:.1}us",
            bench_ms(total),
            avg_us,
            p95.as_secs_f64() * 1e6
        );
        avg_us
    }

    /// The scrub delivery the trimmer used before the cache: seek, then decode forward until the
    /// frame at (or just past) the target arrives, exactly like `Player::seek`.
    fn scrub_decode(reader: &mut ClipPlayerReader, target: u64) -> Option<DecodedFrame> {
        reader.seek(target).ok()?;
        let mut before: Option<DecodedFrame> = None;
        while let Some(frame) = reader.read_video_frame().ok()? {
            if frame.pts_ms < target {
                before = Some(frame);
            } else {
                return Some(before.unwrap_or(frame));
            }
        }
        before
    }

    /// Step 1: same decode, but the audio stream is left alone while scrubbing.
    fn scrub_decode_video_only(reader: &mut ClipPlayerReader, target: u64) -> Option<DecodedFrame> {
        reader.seek_video(target).ok()?;
        let mut before: Option<DecodedFrame> = None;
        while let Some(frame) = reader.read_video_frame().ok()? {
            if frame.pts_ms < target {
                before = Some(frame);
            } else {
                return Some(before.unwrap_or(frame));
            }
        }
        before
    }

    /// Step 1 (final): the preview seek decodes only the keyframe at or before the target.
    fn scrub_preview(reader: &mut ClipPlayerReader, target: u64) -> Option<DecodedFrame> {
        reader.seek_preview(target).ok().flatten()
    }

    #[test]
    #[ignore = "needs a real clip in the clips folder"]
    fn bench_trimmer_scrub() {
        let src = Path::new(BENCH_CLIP);
        if !src.is_file() {
            println!("BENCH scrub: skipped (sample clip missing)");
            return;
        }
        let mut reader = ClipPlayerReader::open(src).unwrap();
        let duration = reader.duration_ms();
        let positions = bench_positions(duration);

        let mut baseline = Vec::with_capacity(positions.len());
        for &ms in &positions {
            let t = std::time::Instant::now();
            let frame = scrub_decode(&mut reader, ms);
            baseline.push(t.elapsed());
            assert!(frame.is_some(), "no frame at {ms}ms");
        }
        let base_avg = bench_report("baseline", &mut baseline);

        let mut step1 = Vec::with_capacity(positions.len());
        for &ms in &positions {
            let t = std::time::Instant::now();
            let frame = scrub_decode_video_only(&mut reader, ms);
            step1.push(t.elapsed());
            assert!(frame.is_some(), "no frame at {ms}ms");
        }
        let step1_avg = bench_report("step1-video-only-seek", &mut step1);
        println!(
            "BENCH scrub step1 speedup: {:.2}x (baseline {base_avg:.1}us -> {step1_avg:.1}us)",
            base_avg / step1_avg
        );

        let mut preview = Vec::with_capacity(positions.len());
        for &ms in &positions {
            let t = std::time::Instant::now();
            let frame = scrub_preview(&mut reader, ms);
            preview.push(t.elapsed());
            assert!(frame.is_some(), "no preview frame at {ms}ms");
        }
        let preview_avg = bench_report("step1-preview-seek", &mut preview);
        println!(
            "BENCH scrub step1b speedup: {:.2}x (baseline {base_avg:.1}us -> {preview_avg:.1}us)",
            base_avg / preview_avg
        );

        let build = std::time::Instant::now();
        let cache = ScrubFrameCache::build(src, 120, 320).unwrap();
        let build_ms = bench_ms(build.elapsed());
        assert!(!cache.is_empty());
        let mut cached = Vec::with_capacity(positions.len());
        for &ms in &positions {
            let t = std::time::Instant::now();
            let frame = cache.lookup(ms);
            cached.push(t.elapsed());
            assert!(frame.is_some(), "no cached frame at {ms}ms");
            std::hint::black_box(frame);
        }
        let cached_avg = bench_report("step2-scrub-cache", &mut cached);
        println!(
            "BENCH scrub step2 speedup: {:.1}x (baseline {base_avg:.1}us -> {cached_avg:.2}us), \
             build={build_ms:.1}ms frames={}",
            base_avg / cached_avg,
            cache.len()
        );
    }

    #[test]
    #[ignore = "needs a real clip in the clips folder"]
    fn bench_trim_export() {
        // An H.264 clip: HEVC needs the store codec extension, which CI machines rarely have.
        let src = Path::new(r"Z:\other shit\Downloads\clip\clips\clip_2026-12-04_13-46-40.mp4");
        if !src.is_file() {
            println!("BENCH trim_export: skipped (sample clip missing)");
            return;
        }
        let meta = probe_timeline(src, 8).unwrap();
        if meta.duration_ms < 1_000 {
            println!("BENCH trim_export: skipped (sample clip too short)");
            return;
        }
        let span = 2_000u64.min(meta.duration_ms - 500).max(MIN_TRIM_MS);
        let dir = temp_dir("bench-export");
        let dst = dir.join("bench_trim.mp4");
        let runs = 3;
        let mut times = Vec::with_capacity(runs);
        for i in 0..runs {
            let t = std::time::Instant::now();
            let out = trim_clip(src, &dst, 500, 500 + span, false, |_| {}).unwrap();
            let ms = bench_ms(t.elapsed());
            times.push(ms);
            println!("BENCH trim_export run {i}: {ms:.1}ms ({span}ms span)");
            let _ = std::fs::remove_file(out);
        }
        times.sort_by(f64::total_cmp);
        let avg = times.iter().sum::<f64>() / runs as f64;
        println!("BENCH trim_export: best={:.1}ms avg={avg:.1}ms", times[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "needs a real clip in the clips folder"]
    fn exports_and_reports_a_real_trim() {
        // An H.264 clip: HEVC needs the store codec extension, which CI machines rarely have.
        let src = Path::new(r"Z:\other shit\Downloads\clip\clips\clip_2026-12-04_13-46-40.mp4");
        if !src.is_file() {
            println!("BENCH trim: skipped (sample clip missing)");
            return;
        }
        let meta = probe_timeline(src, 64).unwrap();
        println!(
            "BENCH trim: {}x{} {:.3}fps {}ms audio={} bars={} peak={:.3}",
            meta.width,
            meta.height,
            meta.fps,
            meta.duration_ms,
            meta.has_audio,
            meta.waveform.len(),
            meta.waveform.iter().copied().fold(0f32, f32::max)
        );
        assert!(meta.duration_ms > 1_000);
        assert_eq!(meta.waveform.len(), 64);
        assert!(meta.waveform.iter().all(|v| (0.0..=1.0).contains(v)));
        let strip = extract_filmstrip(src, 6, 240).unwrap();
        assert_eq!(strip.len(), 6);
        assert!(strip
            .iter()
            .all(|f| f.width <= 240 && f.bgra.len() == (f.width * f.height * 4) as usize));
        assert!(strip.windows(2).all(|w| w[0].time_ms <= w[1].time_ms));

        let mut player = ClipPlayerReader::open(src).unwrap();
        assert!(player.duration_ms() > 1_000);
        player.seek(500).unwrap();
        let frame = player.read_video_frame().unwrap().unwrap();
        assert!(frame.width <= PLAYER_MAX_WIDTH);
        assert_eq!(frame.bgra.len(), (frame.width * frame.height * 4) as usize);
        assert!(frame.bgra.chunks(4).all(|px| px[3] == 0xFF));
        if player.has_audio() {
            let pcm = player.read_audio_chunk().unwrap().unwrap();
            assert!(!pcm.is_empty() && pcm.len().is_multiple_of(2));
        }

        let end = meta.duration_ms.min(3_000);
        let dst = trimmed_copy_path(src);
        let mut last = 0f32;
        let out = trim_clip(src, &dst, 500, end.max(700), false, |p| last = p).unwrap();
        let trimmed = probe_timeline(&out, 16).unwrap();
        println!(
            "BENCH trim: out={} {}ms {}x{} audio={} progress={last:.2}",
            out.display(),
            trimmed.duration_ms,
            trimmed.width,
            trimmed.height,
            trimmed.has_audio
        );
        // Frame-accurate: the output spans the requested range to within one frame.
        let want = end.max(700) - 500;
        assert!(trimmed.duration_ms + 60 >= want, "{} < {want}", trimmed.duration_ms);
        assert!(trimmed.duration_ms <= want + 200, "{} > {want}", trimmed.duration_ms);
        assert_eq!((trimmed.width, trimmed.height), (meta.width, meta.height));
        assert!(out.exists());
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    #[ignore = "needs a real clip in the clips folder"]
    fn replaces_a_real_clip_and_writes_audio() {
        let src = Path::new(r"Z:\other shit\Downloads\clip\clips\clip_2026-12-04_13-46-40.mp4");
        if !src.is_file() {
            println!("BENCH trim: skipped (sample clip missing)");
            return;
        }
        let dir = temp_dir("replace");
        let copy = dir.join("clip_2026-12-04_13-46-40.mp4");
        std::fs::copy(src, &copy).unwrap();
        let before = std::fs::metadata(&copy).unwrap().len();

        // replace = true overwrites the clip itself, leaving no temporary file behind.
        let out = trim_clip(&copy, &copy, 1_000, 2_000, true, |_| {}).unwrap();
        assert_eq!(out, copy);
        let after = std::fs::metadata(&copy).unwrap().len();
        let meta = probe_timeline(&copy, 8).unwrap();
        println!("BENCH trim: replaced {}ms ({before} -> {after} bytes)", meta.duration_ms);
        assert!((800..=1_200).contains(&meta.duration_ms), "{}", meta.duration_ms);
        assert!(meta.has_audio);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);

        // WASAPI output: silently absent on a machine without a render endpoint.
        match WasapiAudioOut::new() {
            Ok(mut audio) => {
                audio.set_muted(true);
                audio.start().unwrap();
                let pcm = vec![0i16; 480 * 2];
                let written = audio.write_pcm(&pcm).unwrap();
                audio.flush().unwrap();
                audio.stop().unwrap();
                println!("BENCH trim: wasapi wrote {written} of 480 frames");
                assert!(written <= 480);
            }
            Err(e) => println!("BENCH trim: wasapi skipped ({e})"),
        }
    }
}
