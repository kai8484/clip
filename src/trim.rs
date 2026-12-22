//! Clip trimmer: timeline probing (duration, size, fps, audio presence), filmstrip frames, a
//! decoded video/audio reader for the in-app player, WASAPI playback output, and a frame-accurate
//! H.264 + AAC export.
//!
//! Playback decodes native NV12 through Media Foundation on the CPU, scales directly to the
//! player size and converts to RGBA, with zero GPU decode or VRAM use. Export can use the
//! shared D3D11 manager for NV12 decode and H.264 encoding.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::MediaFoundation::{
    eAVEncH264VProfile_High, CODECAPI_AVDecNumWorkerThreads, ICodecAPI, IMF2DBuffer, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaType, IMFSample, IMFSinkWriter, IMFSourceReader, MFCreateAttributes, MFCreateMediaType,
    MFCreateSinkWriterFromURL, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MFTranscodeContainerType_MPEG4, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoFormat_RGB32,
    MFVideoInterlace_Progressive, MF_E_TOPO_CODEC_NOT_FOUND, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_PD_DURATION,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_D3D_MANAGER, MF_SINK_WRITER_DISABLE_THROTTLING,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ANY_STREAM,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_TRANSCODE_CONTAINERTYPE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

use crate::library::{self, pack, unpack, Probe};
use crate::log::log;
use crate::mf::{self, Mf, RATE};
use crate::pixels::{blend_rows, ChromaRow, RowTaps};
use crate::record::mux;

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const EOS: u32 = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;
const ANY: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;

/// Media Foundation time units (100 ns) per millisecond.
const TICKS: i64 = 10_000;
/// Frames past this dimension are rejected before allocating buffers.
const MAX_DIM: u32 = 16_384;
/// Shortest range a trim may produce.
pub const MIN_TRIM_MS: u64 = 200;
/// Playback is decoded at most this wide: the player window never needs more.
pub const PLAYER_MAX_WIDTH: u32 = 1280;

fn ms_of(ticks: i64) -> u64 {
    (ticks.max(0) / TICKS) as u64
}

fn ticks_of(ms: u64) -> i64 {
    ms.min(i64::MAX as u64 / TICKS as u64).cast_signed() * TICKS
}

#[expect(clippy::needless_pass_by_value, reason = "every call site hands an owned error to `map_err`")]
fn err(e: windows::core::Error) -> String {
    // The most common failure on a fresh Windows install: no decoder for the clip's codec.
    if e.code() == MF_E_TOPO_CODEC_NOT_FOUND {
        return "Windows can't decode this video. Its format may need an extension from the Microsoft Store.".into();
    }
    let m = e.message();
    if m.is_empty() {
        format!("Media Foundation error 0x{:08X}", e.code().0 as u32)
    } else {
        m
    }
}

// --- Timeline metadata -------------------------------------------------------------------

#[derive(Clone)]
pub struct TimelineMeta {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub has_audio: bool,
}

fn timeline(pr: &Probe, r: &IMFSourceReader) -> TimelineMeta {
    let duration_ms = ms_of(pr.duration);
    let has_audio = unsafe { r.GetNativeMediaType(AUDIO, 0) }.is_ok();
    TimelineMeta {
        duration_ms,
        width: pr.width,
        height: pr.height,
        fps: video_fps(r),
        has_audio,
    }
}

/// `MF_MT_FRAME_RATE` of the native video type, falling back to 30 fps.
fn video_fps(r: &IMFSourceReader) -> f32 {
    let rate = unsafe { r.GetNativeMediaType(VIDEO, 0) }
        .and_then(|t| unsafe { t.GetUINT64(&MF_MT_FRAME_RATE) })
        .unwrap_or(pack(30, 1));
    fps_of(rate)
}

/// Frames per second of a packed `MF_MT_FRAME_RATE`, 30 when the value is unusable.
fn fps_of(rate: u64) -> f32 {
    let (num, den) = unpack(rate);
    let fps = if den == 0 { 0.0 } else { num as f32 / den as f32 };
    if fps.is_finite() && (1.0..=1000.0).contains(&fps) {
        fps
    } else {
        30.0
    }
}

// --- Decoding ----------------------------------------------------------------------------

/// Scales `w`x`h` down to `max_w` keeping the aspect ratio (even dimensions, never upscaled).
fn fit(w: u32, h: u32, max_w: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (0, 0);
    }
    let tw = max_w.min(w) & !1;
    let th = ((tw as u64 * h as u64 / w as u64) as u32).max(2) & !1;
    (tw.max(2), th)
}

/// One decoded video frame in packed NV12, already scaled to the requested output size.
pub struct Nv12Frame {
    pub pts_ms: u64,
    pub width: u32,
    pub height: u32,
    /// Packed Y plane (width * height bytes) followed immediately by interleaved UV plane (width * (height / 2) bytes).
    pub data: Vec<u8>,
}

/// What a sequential scan produced after handing every decoded frame to its callback.
pub enum ScanOutcome {
    /// First frame with `pts_ms >= target_ms`, or the last frame at EOS when the target is past it.
    Frame {
        pts_ms: u64,
        /// True if the frame was marked `MFSampleExtension_CleanPoint` (IDR keyframe).
        is_keyframe: bool,
    },
    /// Preempted by `cancel()` before reaching the target.
    Cancelled {
        cursor_pts_ms: Option<u64>,
    },
    /// End of stream with no frame decoded.
    Eof,
}

/// What one trip through the decoder produced while advancing to a target time.
pub enum AdvanceOutcome {
    /// First frame with `pts_ms >= target_ms`, or the last frame at EOS when the target is past it.
    Frame {
        frame: Nv12Frame,
        /// True if `frame` was marked `MFSampleExtension_CleanPoint` (IDR keyframe).
        is_keyframe: bool,
    },
    /// Preempted by `cancel()` before reaching the target.
    Cancelled {
        cursor_pts_ms: Option<u64>,
    },
    /// End of stream with no frame decoded.
    Eof,
}

/// Converts packed NV12 to RGBA8 (`[r, g, b, 255]`), reusing `dst`'s allocation.
pub fn nv12_to_rgba_into(frame: &Nv12Frame, dst: &mut Vec<u8>) {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let len = w.saturating_mul(h).saturating_mul(4);
    if dst.len() != len {
        dst.clear();
        dst.resize(len, 0);
    }
    write_nv12(frame, dst);
}

/// Writes tightly packed RGB for JPEG encoding.
pub fn nv12_to_rgb_into(frame: &Nv12Frame, dst: &mut Vec<u8>) {
    let (w, h) = (frame.width as usize, frame.height as usize);
    dst.resize(w * h * 3, 0);
    if w == 0 || h == 0 {
        return;
    }
    let y_len = w * h;
    let required = y_len + w * h.div_ceil(2) + w % 2;
    let mut padded;
    let data = if frame.data.len() >= required {
        &frame.data[..]
    } else {
        padded = frame.data.clone();
        if padded.len() < y_len {
            padded.resize(y_len, 16);
        }
        padded.resize(required, 128);
        &padded[..]
    };
    let (y, uv) = data.split_at(y_len);
    for (row, out) in dst.chunks_exact_mut(w * 3).enumerate() {
        let luma = &y[row * w..][..w];
        let chroma = &uv[(row / 2) * w..][..w + w % 2];
        for ((pair, &[cb, cr]), pixels) in luma.chunks(2).zip(chroma.as_chunks::<2>().0).zip(out.chunks_mut(6)) {
            for (&value, pixel) in pair.iter().zip(pixels.as_chunks_mut::<3>().0) {
                *pixel = library::yuv_to_rgb(value, cb, cr);
            }
        }
    }
}

/// NV12 -> RGBA writer. Each chroma pair is loaded and converted once per 2x2 luma block.
fn write_nv12(frame: &Nv12Frame, dst: &mut [u8]) {
    let (w, h) = (frame.width as usize, frame.height as usize);
    if w == 0 || h == 0 || dst.len() < w.saturating_mul(h).saturating_mul(4) {
        return;
    }
    let data = &frame.data;
    let y_len = w * h;
    let uv_len = w * h.div_ceil(2);
    if data.len() >= y_len + uv_len && w.is_multiple_of(2) {
        let (y, uv) = data.split_at(y_len);
        let mut chroma = ChromaRow::default();
        for (row, out) in dst[..y_len * 4].chunks_exact_mut(w * 4).enumerate() {
            if row % 2 == 0 {
                chroma.load(&uv[(row / 2) * w..(row / 2) * w + w]);
            }
            chroma.write_rgba(&y[row * w..row * w + w], out);
        }
        return;
    }
    let uv_base = y_len;
    for row in 0..h {
        let y_row = row * w;
        let uv_row = uv_base + (row / 2) * w;
        let out_row = row * w * 4;
        let mut x = 0;
        while x < w {
            let cb = data.get(uv_row + x).copied().unwrap_or(128);
            let cr = data.get(uv_row + x + 1).copied().unwrap_or(128);
            let y = data.get(y_row + x).copied().unwrap_or(16);
            let [r, g, b] = library::yuv_to_rgb(y, cb, cr);
            let di = out_row + x * 4;
            dst[di..di + 4].copy_from_slice(&[r, g, b, 255]);
            if x + 1 < w {
                let y = data.get(y_row + x + 1).copied().unwrap_or(16);
                let [r, g, b] = library::yuv_to_rgb(y, cb, cr);
                dst[di + 4..di + 8].copy_from_slice(&[r, g, b, 255]);
            }
            x += 2;
        }
    }
}

/// 16.16 fixed-point bilinear taps for destination sample `d` over `s_len` source samples.
#[inline]
fn bilinear_taps(d: usize, d_len: usize, s_len: usize) -> (usize, usize, u32) {
    if s_len <= 1 || d_len == 0 {
        return (0, 0, 0);
    }
    let pos = ((2 * d as u64 + 1) * s_len as u64 * 32768 / d_len as u64).saturating_sub(32768);
    let s0 = ((pos >> 16) as usize).min(s_len - 1);
    let s1 = (s0 + 1).min(s_len - 1);
    (s0, s1, (pos & 0xffff) as u32)
}

/// Blends four samples with 16.16 fixed-point weights `wx`/`wy`.
#[inline]
fn bilinear(p00: u32, p01: u32, p10: u32, p11: u32, wx: u32, wy: u32) -> u8 {
    let top = (p00 * (65536 - wx) + p01 * wx + 32768) >> 16;
    let bot = (p10 * (65536 - wx) + p11 * wx + 32768) >> 16;
    ((top * (65536 - wy) + bot * wy + 32768) >> 16) as u8
}

#[derive(Default)]
struct ScalerTables {
    dims: (usize, usize, usize, usize),
    y_rows: Vec<(usize, usize, u32)>,
    y_cols: Vec<(usize, usize, u32)>,
    uv_rows: Vec<(usize, usize, u32)>,
    uv_cols: Vec<(usize, usize, u32)>,
    y_taps: RowTaps,
    /// `uv_cols` over interleaved bytes: two outputs per chroma pair.
    uv_taps: RowTaps,
    /// The last two source rows resampled horizontally, by source row index.
    resampled: [(usize, Vec<u8>); 2],
}

impl ScalerTables {
    fn prepare(&mut self, sw: usize, sh: usize, dw: usize, dh: usize) {
        if self.dims == (sw, sh, dw, dh) {
            return;
        }
        for (table, src, dst) in [
            (&mut self.y_rows, sh, dh),
            (&mut self.y_cols, sw, dw),
            (&mut self.uv_rows, sh.div_ceil(2), dh.div_ceil(2)),
            (&mut self.uv_cols, sw.div_ceil(2), dw.div_ceil(2)),
        ] {
            table.clear();
            table.extend((0..dst).map(|d| bilinear_taps(d, dst, src)));
        }
        self.y_taps.set(self.y_cols.iter().copied(), sw);
        self.uv_taps.set(
            self.uv_cols.iter().flat_map(|&(a, b, w)| [(2 * a, 2 * b, w), (2 * a + 1, 2 * b + 1, w)]),
            sw.div_ceil(2) * 2,
        );
        self.dims = (sw, sh, dw, dh);
    }
}

/// Bilinear downscale of strided NV12 planes into packed NV12 at `out_w`x`out_h` (even dims).
///
/// Writes into a pre-sized buffer: the fast path is one row copy per plane when dimensions match,
/// and the general path samples Y and interleaved UV in fixed point. Invalid or short inputs are
/// bounds-safe and leave a zero-filled (black) frame.
fn downscale_nv12_with_tables(
    tables: &mut ScalerTables,
    dst: &mut Vec<u8>,
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
) {
    let dw = (out_w & !1) as usize;
    let dh = (out_h & !1) as usize;
    let Some(total) = dw.checked_mul(dh).and_then(|luma| {
        dw.checked_mul(dh / 2).and_then(|chroma| luma.checked_add(chroma))
    }) else {
        dst.clear();
        return;
    };
    dst.clear();
    dst.resize(total, 0);
    if dw == 0 || dh == 0 {
        return;
    }
    let sw = src_w as usize;
    let sh = src_h as usize;
    let cwp = sw.div_ceil(2);
    let crows = sh.div_ceil(2);
    let valid = sw > 0
        && sh > 0
        && y_stride >= sw
        && uv_stride >= cwp * 2
        && y_stride.checked_mul(sh).is_some_and(|n| y.len() >= n)
        && uv_stride.checked_mul(crows).is_some_and(|n| uv.len() >= n);
    if !valid {
        return;
    }
    if sw == dw && sh == dh {
        for (row, out_row) in dst[..dw * dh].chunks_exact_mut(dw).enumerate() {
            out_row.copy_from_slice(&y[row * y_stride..row * y_stride + dw]);
        }
        for (row, out_row) in dst[dw * dh..].chunks_exact_mut(dw).enumerate() {
            out_row.copy_from_slice(&uv[row * uv_stride..row * uv_stride + dw]);
        }
        return;
    }
    tables.prepare(sw, sh, dw, dh);
    let (luma, chroma) = dst.split_at_mut(dw * dh);
    scale_plane(&tables.y_taps, &tables.y_rows, &mut tables.resampled, y, y_stride, sw, luma, dw);
    scale_plane(&tables.uv_taps, &tables.uv_rows, &mut tables.resampled, uv, uv_stride, cwp * 2, chroma, dw);
}

/// Bilinear resample of one plane. Each source row is resampled horizontally once, then output rows
/// blend two of them. `row_len` is the number of bytes `taps` was built for.
fn scale_plane(
    taps: &RowTaps,
    rows: &[(usize, usize, u32)],
    resampled: &mut [(usize, Vec<u8>); 2],
    src: &[u8],
    stride: usize,
    row_len: usize,
    dst: &mut [u8],
    dw: usize,
) {
    for (row, buf) in resampled.iter_mut() {
        *row = usize::MAX;
        buf.resize(dw, 0);
    }
    for (&(r0, r1, w), out) in rows.iter().zip(dst.chunks_exact_mut(dw)) {
        // Output rows advance downwards, so the lower row of one is often the upper row of the next.
        if resampled[0].0 != r0 {
            resampled.swap(0, 1);
        }
        for (slot, want) in resampled.iter_mut().zip([r0, r1]) {
            if slot.0 != want {
                *slot = (want, std::mem::take(&mut slot.1));
                taps.resample(&src[want * stride..][..row_len], &mut slot.1);
            }
        }
        blend_rows(&resampled[0].1, &resampled[1].1, w, out);
    }
}

/// Samples directly into RGBA, sharing one chroma pair per 2x2 output block.
fn downscale_nv12_to_rgba(
    y: &[u8], y_stride: usize, uv: &[u8], uv_stride: usize,
    src_w: u32, src_h: u32, out_w: u32, out_h: u32,
) -> Vec<u8> {
    if out_w == 0 || out_h == 0 || out_w > MAX_DIM || out_h > MAX_DIM {
        return Vec::new();
    }
    let (sw, sh, dw, dh) = (src_w as usize, src_h as usize, out_w as usize, out_h as usize);
    let mut rgba = vec![0; dw * dh * 4];
    if sw == 0 || sh == 0 || y_stride < sw || uv_stride < sw.div_ceil(2) * 2
        || y.len() / y_stride < sh || uv.len() / uv_stride < sh.div_ceil(2)
    {
        force_opaque(&mut rgba);
        return rgba;
    }
    let mut tables = ScalerTables::default();
    tables.prepare(sw, sh, dw, dh);
    for (cy, &(v0, v1, wy)) in tables.uv_rows.iter().enumerate() {
        let (a, b) = (&uv[v0 * uv_stride..], &uv[v1 * uv_stride..]);
        for (cx, &(u0, u1, wx)) in tables.uv_cols.iter().enumerate() {
            let [cb, cr] = [0, 1].map(|k| {
                let (i, j) = (2 * u0 + k, 2 * u1 + k);
                bilinear(a[i].into(), a[j].into(), b[i].into(), b[j].into(), wx, wy)
            });
            for row in cy * 2..(cy * 2 + 2).min(dh) {
                let (y0, y1, fy) = tables.y_rows[row];
                let (p, q) = (&y[y0 * y_stride..], &y[y1 * y_stride..]);
                for col in cx * 2..(cx * 2 + 2).min(dw) {
                    let (x0, x1, fx) = tables.y_cols[col];
                    let luma = bilinear(p[x0].into(), p[x1].into(), q[x0].into(), q[x1].into(), fx, fy);
                    let [r, g, b] = library::yuv_to_rgb(luma, cb, cr);
                    let off = (row * dw + col) * 4;
                    rgba[off..off + 4].copy_from_slice(&[r, g, b, 255]);
                }
            }
        }
    }
    rgba
}

/// Calls `f` with a sample's contiguous bytes while its buffer is locked.
///
/// `None` when the decoder handed back an empty buffer. The lock is always released.
fn with_sample_bytes<T>(sample: &IMFSample, f: impl FnOnce(&[u8]) -> T) -> Result<Option<T>, String> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(err)?;
    let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
    unsafe { buffer.Lock(&raw mut data, None, Some(&raw mut len)) }.map_err(err)?;
    let bytes = (!data.is_null() && len > 0).then(|| unsafe { std::slice::from_raw_parts(data, len as usize) });
    let out = bytes.map(f);
    unsafe { buffer.Unlock() }.map_err(err)?;
    Ok(out)
}

/// The bytes of a locked PCM buffer as 48 kHz stereo `i16` frames, without copying them.
#[expect(clippy::cast_ptr_alignment, reason = "Media Foundation buffers are 8-byte aligned")]
fn pcm_frames(bytes: &[u8]) -> &[i16] {
    let samples = bytes.len() / mf::FRAME_BYTES * 2;
    // SAFETY: every bit pattern is a valid `i16`, and the length stops at a whole frame.
    unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<i16>(), samples) }
}

/// The bytes of interleaved `i16` PCM, for handing it to a Media Foundation sample.
fn pcm_bytes(pcm: &[i16]) -> &[u8] {
    // SAFETY: `i16` slices have no padding, so the byte view covers exactly the same memory.
    unsafe { std::slice::from_raw_parts(pcm.as_ptr().cast::<u8>(), pcm.len() * 2) }
}

/// One video stream decoded to scaled, top-down BGRA frames.
struct BgraReader {
    r: IMFSourceReader,
    w: u32,
    h: u32,
    stride: i32,
    /// Whether the decoder already writes opaque alpha, resolved on the first frame so no later
    /// frame pays for a per-pixel alpha fix (`None` until then).
    opaque: Option<bool>,
    spare: Vec<u8>,
}

impl BgraReader {
    /// Switches an open reader to RGB32 output at `w`x`h`.
    fn new(r: IMFSourceReader, w: u32, h: u32) -> Result<Self, String> {
        if w == 0 || h == 0 {
            return Err("The file has no decodable video.".into());
        }
        unsafe {
            r.SetStreamSelection(ANY, false).map_err(err)?;
            r.SetStreamSelection(VIDEO, true).map_err(err)?;
            let t = MFCreateMediaType().map_err(err)?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(err)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(err)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(err)?;
            r.SetCurrentMediaType(VIDEO, None, &t).map_err(err)?;
        }
        let mut reader = Self {
            r,
            w,
            h,
            stride: w.saturating_mul(4).cast_signed(),
            spare: Vec::new(),
            opaque: None,
        };
        reader.refresh()?;
        Ok(reader)
    }

    /// Re-reads frame size and stride from the current media type.
    fn refresh(&mut self) -> Result<(), String> {
        let cur = unsafe { self.r.GetCurrentMediaType(VIDEO) }.map_err(err)?;
        let size = unsafe { cur.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(pack(self.w, self.h));
        let (w, h) = unpack(size);
        if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
            return Err(format!("invalid video frame size {w}x{h}"));
        }
        if let Ok(sub) = unsafe { cur.GetGUID(&MF_MT_SUBTYPE) } {
            if sub != MFVideoFormat_RGB32 {
                return Err("decoder switched to an unexpected video subtype".into());
            }
        }
        self.w = w;
        self.h = h;
        self.stride = unsafe { cur.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.map_or(w.saturating_mul(4).cast_signed(), u32::cast_signed);
        Ok(())
    }

    /// Next decoded frame as top-down BGRA pixels, or `None` at end of stream.
    fn next(&mut self) -> Result<Option<Vec<u8>>, String> {
        loop {
            let (mut flags, mut sample) = (0u32, None);
            unsafe {
                self.r.ReadSample(VIDEO, 0, None, Some(&raw mut flags), None, Some(&raw mut sample))
            }
            .map_err(err)?;
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.refresh()?;
            }
            let Some(sample) = sample else {
                if flags & EOS != 0 {
                    return Ok(None);
                }
                continue;
            };
            let bgra = sample_bgra(&sample, self.w, self.h, self.stride, &mut self.opaque, &mut self.spare)
                .ok_or_else(|| "decoded frame is shorter than its dimensions".to_string())?;
            return Ok(Some(bgra));
        }
    }

    #[must_use]
    fn size(&self) -> (u32, u32) {
        (self.w, self.h)
    }
}

/// One decoded `MFVideoFormat_RGB32` sample as top-down BGRA, alpha set to opaque.
///
/// The frame goes straight into an exactly sized buffer (no zeroing pass) and rows are copied with
/// `memcpy`, so the only per-pixel work left is the alpha fix — and `opaque` caches whether the
/// decoder already writes `0xFF` alpha, which current video processors do, so most frames skip it.
fn sample_bgra(s: &IMFSample, w: u32, h: u32, stride: i32, opaque: &mut Option<bool>, spare: &mut Vec<u8>) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
        return None;
    }
    let row = w as usize * 4;
    with_sample_bytes(s, |bytes| {
        let base = library::check_contiguous(bytes.as_ptr(), stride, bytes.len(), row, h as usize).ok()?;
        // SAFETY: `check_contiguous` verified every row fits in the locked buffer.
        let bgra = unsafe { copy_rows(base, stride.unsigned_abs() as usize, row, h as usize, std::mem::take(spare)) };
        Some(finish_frame(bgra, opaque))
    })
    .ok()?
    .flatten()
}

/// Forces opaque alpha on a frame, learning once whether the decoder already does it.
fn finish_frame(mut bgra: Vec<u8>, opaque: &mut Option<bool>) -> Vec<u8> {
    match *opaque {
        Some(true) => {}
        Some(false) => force_opaque(&mut bgra),
        None => {
            let already = alpha_opaque(&bgra);
            if !already {
                force_opaque(&mut bgra);
            }
            *opaque = Some(already);
        }
    }
    bgra
}

/// Copies `h` rows of `row` bytes, `pitch` apart at `base`, into a tight, uninitialised buffer.
///
/// # Safety
/// `base` must point at a readable region that holds all of those rows.
unsafe fn copy_rows(base: *const u8, pitch: usize, row: usize, h: usize, mut out: Vec<u8>) -> Vec<u8> {
    let len = row * h;
    out.clear();
    out.reserve(len);
    // Raw writes into the spare capacity, then `set_len` only once every byte is initialised.
    let dst = out.spare_capacity_mut().as_mut_ptr().cast::<u8>();
    if pitch == row {
        unsafe { std::ptr::copy_nonoverlapping(base, dst, len) };
    } else {
        for y in 0..h {
            unsafe { std::ptr::copy_nonoverlapping(base.add(y * pitch), dst.add(y * row), row) };
        }
    }
    // SAFETY: the rows above covered all `len` bytes of the spare capacity.
    unsafe { out.set_len(len) };
    out
}

/// Whether every pixel already carries `0xFF` alpha.
fn alpha_opaque(bgra: &[u8]) -> bool {
    bgra.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF)
}

/// Sets the alpha byte of every pixel to `0xFF`, in whole-word writes so it vectorizes.
fn force_opaque(bgra: &mut [u8]) {
    for px in bgra.as_chunks_mut::<4>().0 {
        px[3] = 0xFF;
    }
}

/// True when the sample carries Media Foundation's IDR / clean-point flag.
fn sample_is_clean_point(sample: &IMFSample) -> bool {
    matches!(unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }, Ok(v) if v != 0)
}

/// Validates the NV12 row pitch and returns the byte lengths of the visible Y and UV planes.
fn nv12_plane_lens(stride: usize, src_w: u32, src_h: u32) -> Result<(usize, usize), String> {
    let row = src_w.div_ceil(2) * 2;
    if stride < row as usize {
        return Err(format!("decoder returned an invalid NV12 stride ({stride} < {row})"));
    }
    let overflow = || "video frame size overflow".to_string();
    let y_len = stride.checked_mul(src_h as usize).ok_or_else(overflow)?;
    let uv_len = stride.checked_mul((src_h as usize).div_ceil(2)).ok_or_else(overflow)?;
    Ok((y_len, uv_len))
}

/// Reads a CPU NV12 sample through `IMF2DBuffer::Lock2D` when it exposes positive-pitch 2D planes.
fn try_lock2d(
    b2: &IMF2DBuffer,
    buffer: &IMFMediaBuffer,
    sw: u32,
    sh: u32,
    consume: &mut impl FnMut(&[u8], &[u8], usize),
) -> Result<bool, String> {
    let (mut p, mut pitch) = (std::ptr::null_mut(), 0i32);
    if unsafe { b2.Lock2D(&raw mut p, &raw mut pitch) }.is_err() {
        return Ok(false);
    }
    let res = (|| -> Result<bool, String> {
        if p.is_null() || pitch <= 0 {
            return Ok(false);
        }
        let stride = pitch as usize;
        let (y_len, uv_len) = nv12_plane_lens(stride, sw, sh)?;
        let len = unsafe { buffer.GetCurrentLength() }
            .ok()
            .filter(|&n| n > 0)
            .or_else(|| unsafe { buffer.GetMaxLength() }.ok())
            .unwrap_or(0) as usize;
        if len < y_len.saturating_add(uv_len) {
            return Ok(false);
        }
        // SAFETY: the locked region is at least `y_len + uv_len` bytes and covers both planes.
        let (y, uv) = unsafe {
            (
                std::slice::from_raw_parts(p, y_len),
                std::slice::from_raw_parts(p.add(y_len), uv_len),
            )
        };
        consume(y, uv, stride);
        Ok(true)
    })();
    let unlock = unsafe { b2.Unlock2D() }.map_err(err);
    res.and_then(|ok| unlock.map(|()| ok))
}

/// Reads a contiguous CPU NV12 buffer through `Lock` using the media type's row pitch.
fn lock_contiguous_nv12(
    buffer: &IMFMediaBuffer,
    stride: i32,
    sw: u32,
    sh: u32,
    consume: &mut impl FnMut(&[u8], &[u8], usize),
) -> Result<(), String> {
    if stride <= 0 {
        return Err(format!("decoder returned a non-positive NV12 stride ({stride})"));
    }
    let stride = stride as usize;
    let (y_len, uv_len) = nv12_plane_lens(stride, sw, sh)?;
    let need = y_len.checked_add(uv_len).ok_or("video frame size overflow")?;
    let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
    unsafe { buffer.Lock(&raw mut p, None, Some(&raw mut len)) }.map_err(err)?;
    let res = (|| -> Result<(), String> {
        if p.is_null() || (len as usize) < need {
            return Err(format!("decoded NV12 frame is shorter than its dimensions ({len} < {need})"));
        }
        // SAFETY: `Lock` verified `need` bytes are mapped and cover both planes.
        let (y, uv) = unsafe {
            (
                std::slice::from_raw_parts(p, y_len),
                std::slice::from_raw_parts(p.add(y_len), uv_len),
            )
        };
        consume(y, uv, stride);
        Ok(())
    })();
    let unlock = unsafe { buffer.Unlock() }.map_err(err);
    res.and(unlock)
}

/// Decoder worker threads for a video of this size, `None` for the decoder's own choice.
///
/// The Windows H.264 decoder starts one worker per CPU thread and spends about a quarter of its CPU
/// time waking them for every frame. One worker decodes 720p60 several times faster than real time;
/// larger videos get more so slow CPUs keep up.
fn decoder_threads(w: u32, h: u32, fps: f32) -> Option<i32> {
    const PER_THREAD: f64 = 1280.0 * 720.0 * 60.0;
    let rate = f64::from(w) * f64::from(h) * f64::from(fps);
    let threads = (rate / PER_THREAD).ceil().max(1.0);
    (threads <= 4.0).then_some(threads as i32)
}

/// Applies [`decoder_threads`]. Decoders without the setting keep their default.
fn limit_decoder_threads(r: &IMFSourceReader, w: u32, h: u32, fps: f32) {
    let Some(threads) = decoder_threads(w, h, fps) else { return };
    let mut api = std::ptr::null_mut();
    unsafe {
        if r.GetServiceForStream(VIDEO, &GUID::zeroed(), &ICodecAPI::IID, &raw mut api).is_ok() && !api.is_null() {
            // SAFETY: the call above returned an owned `ICodecAPI` pointer.
            let api = ICodecAPI::from_raw(api);
            let _ = api.SetValue(&CODECAPI_AVDecNumWorkerThreads, &VARIANT::from(threads));
        }
    }
}

/// One video stream decoded as native NV12 and scaled directly to packed NV12 frames.
///
/// Always decodes in system memory: no DXGI device manager, no GPU video decode, no VRAM.
struct Nv12Reader {
    r: IMFSourceReader,
    out_w: u32,
    out_h: u32,
    src_w: u32,
    src_h: u32,
    stride: i32,
    duration_ms: u64,
    fps: f32,
    spare_nv12: Vec<u8>,
    scaler: ScalerTables,
    last_keyframe_ms: Option<u64>,
    has_audio: bool,
}

impl Nv12Reader {
    /// Opens a native NV12 reader on the CPU decoder.
    fn open(path: &Path, max_width: u32) -> Result<Self, String> {
        let (pr, r) = library::probe_with_decode(path, library::Decode::NativeLowLatency).map_err(|e| e.to_string())?;
        Self::from_reader(r, &pr, max_width)
    }

    /// Switches an open reader to NV12 output at its native size, scaling to `max_width` on read.
    fn from_reader(r: IMFSourceReader, pr: &Probe, max_width: u32) -> Result<Self, String> {
        if pr.width == 0 || pr.height == 0 || pr.width > MAX_DIM || pr.height > MAX_DIM {
            return Err(format!("invalid video frame size {}x{}", pr.width, pr.height));
        }
        let (out_w, out_h) = fit(pr.width, pr.height, max_width.max(2));
        if out_w == 0 || out_h == 0 {
            return Err("The file has no decodable video.".into());
        }
        let has_audio = unsafe { r.GetNativeMediaType(AUDIO, 0) }.is_ok();
        let fps = video_fps(&r);
        unsafe {
            r.SetStreamSelection(ANY, false).map_err(err)?;
            r.SetStreamSelection(VIDEO, true).map_err(err)?;
            let t = MFCreateMediaType().map_err(err)?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(err)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(err)?;
            r.SetCurrentMediaType(VIDEO, None, &t).map_err(err)?;
        }
        limit_decoder_threads(&r, pr.width, pr.height, fps);
        let mut reader = Self {
            r,
            out_w,
            out_h,
            src_w: pr.width,
            src_h: pr.height,
            stride: 0,
            duration_ms: ms_of(pr.duration.max(0)),
            fps,
            spare_nv12: Vec::new(),
            scaler: ScalerTables::default(),
            last_keyframe_ms: None,
            has_audio,
        };
        reader.refresh()?;
        Ok(reader)
    }

    /// Re-reads frame size and stride from the current media type after a format change.
    fn refresh(&mut self) -> Result<(), String> {
        let cur = unsafe { self.r.GetCurrentMediaType(VIDEO) }.map_err(err)?;
        let size = unsafe { cur.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(pack(self.src_w, self.src_h));
        let (w, h) = unpack(size);
        if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
            return Err(format!("invalid video frame size {w}x{h}"));
        }
        if let Ok(sub) = unsafe { cur.GetGUID(&MF_MT_SUBTYPE) } {
            if sub != MFVideoFormat_NV12 {
                return Err("decoder switched to an unexpected video subtype".into());
            }
        }
        self.src_w = w;
        self.src_h = h;
        self.stride = unsafe { cur.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.map_or(w.cast_signed(), u32::cast_signed);
        Ok(())
    }

    fn seek(&mut self, ticks: i64) -> Result<(), String> {
        self.last_keyframe_ms = None;
        unsafe { library::seek(&self.r, ticks) }.map_err(|e| e.to_string())
    }

    /// Materializes one sample into packed NV12 at the reader's output size.
    fn materialize_sample(&mut self, s: &IMFSample, pts_ms: u64) -> Result<Nv12Frame, String> {
        let (sw, sh) = (self.src_w, self.src_h);
        if sw == 0 || sh == 0 || sw > MAX_DIM || sh > MAX_DIM {
            return Err(format!("invalid video frame size {sw}x{sh}"));
        }
        let (out_w, out_h) = (self.out_w, self.out_h);
        let mut data = std::mem::take(&mut self.spare_nv12);
        if let Err(e) = self.with_planes(s, |y, uv, stride, tables| {
            downscale_nv12_with_tables(tables, &mut data, y, stride, uv, stride, sw, sh, out_w, out_h);
        }) {
            self.spare_nv12 = data;
            return Err(e);
        }
        Ok(Nv12Frame { pts_ms, width: self.out_w, height: self.out_h, data })
    }

    /// Reads pixels from a 2D or contiguous CPU NV12 Media Foundation buffer.
    fn with_planes(
        &mut self,
        s: &IMFSample,
        mut consume: impl FnMut(&[u8], &[u8], usize, &mut ScalerTables),
    ) -> Result<(), String> {
        let (sw, sh) = (self.src_w, self.src_h);
        let mut read = |y: &[u8], uv: &[u8], stride| consume(y, uv, stride, &mut self.scaler);
        if let Ok(buf) = unsafe { s.GetBufferByIndex(0) } {
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                if try_lock2d(&b2, &buf, sw, sh, &mut read)? {
                    return Ok(());
                }
            }
        }
        let contiguous = unsafe { s.ConvertToContiguousBuffer() }.map_err(err)?;
        lock_contiguous_nv12(&contiguous, self.stride, sw, sh, &mut read)
    }

    /// Next decoded frame in presentation order plus whether it was a keyframe.
    fn next_frame(&mut self) -> Result<Option<(Nv12Frame, bool)>, String> {
        let Some((pts_ms, s)) = self.read_sample(|| false)? else {
            return Ok(None);
        };
        let is_key = sample_is_clean_point(&s);
        if is_key {
            self.last_keyframe_ms = Some(pts_ms);
        }
        let frame = self.materialize_sample(&s, pts_ms)?;
        Ok(Some((frame, is_key)))
    }

    fn read_sample(&mut self, cancel: impl Fn() -> bool) -> Result<Option<(u64, IMFSample)>, String> {
        while !cancel() {
            let (mut flags, mut pts, mut sample) = (0u32, 0i64, None);
            unsafe { self.r.ReadSample(VIDEO, 0, None, Some(&raw mut flags), Some(&raw mut pts), Some(&raw mut sample)) }
                .map_err(err)?;
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.refresh()?;
            }
            let Some(s) = sample else {
                if flags & EOS != 0 {
                    return Ok(None);
                }
                continue;
            };
            return Ok(Some((ms_of(pts), s)));
        }
        Ok(None)
    }

    /// Decodes forward until `pts_ms >= target_ms`, materializing only the returned frame.
    ///
    /// Skipped samples are dropped immediately: no GPU copy, buffer lock, copy or conversion.
    fn advance_to(
        &mut self,
        target_ms: u64,
        mut prev_hint: Option<u64>,
        mut cancel: impl FnMut() -> bool,
    ) -> Result<AdvanceOutcome, String> {
        let mut last: Option<(u64, bool, IMFSample)> = None;
        loop {
            if cancel() {
                return Ok(AdvanceOutcome::Cancelled { cursor_pts_ms: prev_hint });
            }
            let (mut flags, mut pts, mut sample) = (0u32, 0i64, None);
            unsafe { self.r.ReadSample(VIDEO, 0, None, Some(&raw mut flags), Some(&raw mut pts), Some(&raw mut sample)) }
                .map_err(err)?;
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.refresh()?;
            }
            let Some(s) = sample else {
                if flags & EOS != 0 {
                    if let Some((last_pts, last_key, last_sample)) = last {
                        let frame = self.materialize_sample(&last_sample, last_pts)?;
                        return Ok(AdvanceOutcome::Frame { frame, is_keyframe: last_key });
                    }
                    return Ok(AdvanceOutcome::Eof);
                }
                continue;
            };
            let pts_ms = ms_of(pts);
            let is_key = sample_is_clean_point(&s);
            if is_key {
                self.last_keyframe_ms = Some(pts_ms);
            }
            if pts_ms < target_ms {
                last = Some((pts_ms, is_key, s));
                prev_hint = Some(pts_ms);
                continue;
            }
            let frame = self.materialize_sample(&s, pts_ms)?;
            return Ok(AdvanceOutcome::Frame { frame, is_keyframe: is_key });
        }
    }

    fn advance_frames_filtered(
        &mut self,
        mut prev_hint: Option<u64>,
        mut cancel: impl FnMut() -> bool,
        mut should_materialize: impl FnMut(u64, bool, bool) -> bool,
        mut on_frame: impl FnMut(&Nv12Frame, Option<u64>, bool) -> bool,
    ) -> Result<ScanOutcome, String> {
        let mut pending_tail = None;
        let mut last_seen = None;
        loop {
            if cancel() {
                return Ok(ScanOutcome::Cancelled { cursor_pts_ms: prev_hint });
            }
            let (mut flags, mut pts, mut sample) = (0u32, 0i64, None);
            unsafe { self.r.ReadSample(VIDEO, 0, None, Some(&raw mut flags), Some(&raw mut pts), Some(&raw mut sample)) }
                .map_err(err)?;
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.refresh()?;
            }
            let Some(s) = sample else {
                if flags & EOS != 0 {
                    if let Some((pts_ms, prev, is_key, sample)) = pending_tail {
                        if should_materialize(pts_ms, is_key, true) {
                            let frame = self.materialize_sample(&sample, pts_ms)?;
                            on_frame(&frame, prev, is_key);
                            self.spare_nv12 = frame.data;
                        }
                    }
                    if let Some((pts_ms, is_keyframe)) = last_seen {
                        return Ok(ScanOutcome::Frame { pts_ms, is_keyframe });
                    }
                    return Ok(ScanOutcome::Eof);
                }
                continue;
            };
            let pts_ms = ms_of(pts);
            let is_key = sample_is_clean_point(&s);
            if is_key {
                self.last_keyframe_ms = Some(pts_ms);
            }
            let prev = prev_hint;
            prev_hint = Some(pts_ms);
            last_seen = Some((pts_ms, is_key));
            if !should_materialize(pts_ms, is_key, false) {
                pending_tail = Some((pts_ms, prev, is_key, s));
                continue;
            }
            pending_tail = None;
            let frame = self.materialize_sample(&s, pts_ms)?;
            let stop = on_frame(&frame, prev, is_key);
            self.spare_nv12 = frame.data;
            if stop {
                return Ok(ScanOutcome::Frame { pts_ms, is_keyframe: is_key });
            }
        }
    }

    #[must_use]
    fn last_keyframe_ms(&self) -> Option<u64> {
        self.last_keyframe_ms
    }
}

/// Opens a decoder producing BGRA frames at most `max_w` wide.
///
/// The CPU video processor rejects some codecs and drivers, so the GPU decoder on the shared
/// device manager gets a turn before the decode is reported as failed (the clip library's covers
/// fall back the same way).
fn open_bgra(path: &Path, max_w: u32) -> Result<(BgraReader, Probe), String> {
    let (pr, r) = library::probe(path).map_err(|e| e.to_string())?;
    preview_reader(path, max_w, pr, r)
}

fn preview_reader(path: &Path, max_w: u32, pr: Probe, r: IMFSourceReader) -> Result<(BgraReader, Probe), String> {
    let (w, h) = fit(pr.width, pr.height, max_w.max(2));
    match BgraReader::new(r, w, h) {
        Ok(v) => Ok((v, pr)),
        Err(cpu) => gpu_bgra(path, w, h).map(|v| (v, pr)).ok_or(cpu),
    }
}

/// The same decode through the shared D3D11 device manager, `None` when the driver refuses.
fn gpu_bgra(path: &Path, w: u32, h: u32) -> Option<BgraReader> {
    let mgr = library::d3d_manager().ok()?;
    let r = unsafe { library::reader(path, library::Decode::Still, Some(&mgr)) }.ok()?;
    BgraReader::new(r, w, h).ok()
}

// --- Filmstrip & scrub previews ----------------------------------------------------------

/// `count` evenly spaced sample times across the clip.
fn sample_times(count: usize, duration_ms: u64) -> Vec<u64> {
    (0..count).map(|i| duration_ms * (2 * i as u64 + 1) / (2 * count.max(1) as u64)).collect()
}

/// Number of filmstrip cells the trimmer timeline renders.
pub const FILMSTRIP_CELLS: usize = 12;
/// Widest filmstrip cell decoded for the trimmer timeline.
pub const FILMSTRIP_WIDTH: u32 = 160;

/// `count` evenly spaced sample times across the clip, from early to late.
#[must_use]
pub fn filmstrip_targets(count: usize, duration_ms: u64) -> Vec<u64> {
    sample_times(count, duration_ms)
}

/// A packed RGBA thumbnail shared by targets that seek to the same frame.
#[derive(Clone)]
pub struct FilmstripRgbaCell {
    pub pts_ms: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: std::sync::Arc<[u8]>,
}

/// Decodes contiguous ranges of timeline cells on up to four CPU readers.
/// Unread slots remain empty on cancellation. A known positive duration skips the metadata probe.
///
/// # Errors
/// Returns an error if probing, seeking or decoding fails.
pub fn decode_filmstrip_rgba_parallel(
    path: &Path,
    count: usize,
    max_width: u32,
    known_duration_ms: Option<u64>,
    cancel: impl Fn() -> bool + Sync,
) -> Result<(Option<TimelineMeta>, Vec<Option<FilmstripRgbaCell>>), String> {
    if count == 0 {
        return Ok((None, Vec::new()));
    }
    let (meta, duration_ms) = if let Some(duration) = known_duration_ms.filter(|&d| d > 0) {
        (None, duration)
    } else {
        let _mf = Mf::init();
        let (probe, reader) = library::probe_with_decode(path, library::Decode::NativeLowLatency)
            .map_err(|e| e.to_string())?;
        let meta = timeline(&probe, &reader);
        let duration = meta.duration_ms;
        (Some(meta), duration)
    };
    let targets = filmstrip_targets(count, duration_ms);
    let mut cells = vec![None; count];
    let decoded = &std::sync::Mutex::new(Vec::<(u64, FilmstripRgbaCell)>::new());
    let chunk = count.div_ceil(count.min(4));
    let cancel = &cancel;
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (slots, times) in cells.chunks_mut(chunk).zip(targets.chunks(chunk)) {
            handles.push(scope.spawn(move || -> Result<(), String> {
                if cancel() {
                    return Ok(());
                }
                let _mf = Mf::init();
                let mut reader = Nv12Reader::open(path, max_width)?;
                let mut last_cell: Option<FilmstripRgbaCell> = None;
                for (slot, &target) in slots.iter_mut().zip(times) {
                    if cancel() {
                        break;
                    }
                    reader.seek(ticks_of(target))?;
                    let mut sample = reader.read_sample(cancel)?;
                    if sample.is_none() && target > 0 && !cancel() {
                        reader.seek(0)?;
                        sample = reader.read_sample(cancel)?;
                    }
                    let Some((pts_ms, sample)) = sample else { continue };
                    if let Some(cell) = last_cell.as_ref().filter(|c| c.pts_ms == pts_ms) {
                        *slot = Some(cell.clone());
                        continue;
                    }
                    if let Some((_, cell)) = decoded.lock().unwrap().iter().find(|(pts, _)| *pts == pts_ms) {
                        last_cell = Some(cell.clone());
                        *slot = last_cell.clone();
                        continue;
                    }
                    let (sw, sh) = (reader.src_w, reader.src_h);
                    let (width, height) = fit(sw, sh, max_width.max(2));
                    let mut rgba = Vec::new();
                    reader.with_planes(&sample, |y, uv, stride, _| {
                        rgba = downscale_nv12_to_rgba(y, stride, uv, stride, sw, sh, width, height);
                    })?;
                    let cell = FilmstripRgbaCell { pts_ms, width, height, rgba: rgba.into() };
                    let mut decoded = decoded.lock().unwrap();
                    let cell = if let Some((_, existing)) = decoded.iter().find(|(pts, _)| *pts == pts_ms) {
                        existing.clone()
                    } else {
                        if decoded.len() < FILMSTRIP_CELLS {
                            decoded.push((pts_ms, cell.clone()));
                        }
                        cell
                    };
                    *slot = Some(cell.clone());
                    last_cell = Some(cell);
                }
                Ok(())
            }));
        }
        for handle in handles {
            handle.join().map_err(|_| "filmstrip worker panicked")??;
        }
        Ok::<_, String>(())
    })?;
    Ok((meta, cells))
}

// --- Playback readers --------------------------------------------------------------------

pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Trim preview playback: scaled NV12 video frames plus the clip's 48 kHz stereo PCM.
pub struct ClipPlayerReader {
    video: Nv12Reader,
    audio: Option<IMFSourceReader>,
    audio_path: PathBuf,
    audio_dirty: bool,
    duration_ms: u64,
    /// Keeps COM + Media Foundation alive for as long as any reader above exists (dropped last).
    _mf: Mf,
}

impl ClipPlayerReader {
    /// Decode a poster at the display width.
    ///
    /// # Errors
    /// Fails if the video cannot be opened or has no frames.
    pub fn poster_scaled(path: &Path, max_width: u32) -> Result<(u64, DecodedFrame), String> {
        let _mf = Mf::init();
        // Avoid setting up a video processor for a single frame.
        let (probe, reader) = library::probe(path).map_err(|e| e.to_string())?;
        let (width, height) = fit(probe.width, probe.height, max_width.clamp(2, PLAYER_MAX_WIDTH));
        if width > 0 && height > 0 && height <= MAX_DIM {
            if let Ok(mut video) = unsafe { library::Video::from_reader_nv12(reader) } {
                if let Ok(Some(bgra)) = video.preview(width as usize, height as usize) {
                    return Ok((ms_of(probe.duration), DecodedFrame { width, height, bgra }));
                }
            }
        }
        let (mut video, probe) = open_bgra(path, max_width.clamp(2, PLAYER_MAX_WIDTH))?;
        let (width, height) = video.size();
        let bgra = video.next()?.ok_or("No video frame")?;
        Ok((ms_of(probe.duration), DecodedFrame { width, height, bgra }))
    }

    /// Opens playback decoded at most `max_width` pixels wide, keeping the aspect ratio.
    ///
    /// Uses CPU NV12 decode (no D3D11 device, zero VRAM) and scales directly to the display size.
    ///
    /// # Errors
    /// Fails when the clip has no decodable video.
    pub fn open_scaled(path: &Path, max_width: u32) -> Result<Self, String> {
        let mf = Mf::init();
        let video = Nv12Reader::open(path, max_width.clamp(2, PLAYER_MAX_WIDTH))?;
        Ok(Self::from_video(path, video, mf))
    }

    fn from_video(path: &Path, video: Nv12Reader, mf: Mf) -> Self {
        let duration_ms = video.duration_ms;
        Self {
            video,
            audio: None,
            audio_path: path.to_path_buf(),
            audio_dirty: false,
            duration_ms,
            _mf: mf,
        }
    }

    /// Opens the audio stream on first use so paused video scrubbing never touches it.
    fn ensure_audio(&mut self) {
        if self.video.has_audio && self.audio.is_none() {
            self.audio = audio_reader(&self.audio_path);
        }
    }

    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    #[must_use]
    pub fn has_audio(&self) -> bool {
        self.video.has_audio
    }

    #[must_use]
    pub fn last_keyframe_ms(&self) -> Option<u64> {
        self.video.last_keyframe_ms()
    }

    /// Jumps only the video stream; audio is left untouched until [`Self::sync_audio`].
    ///
    /// # Errors
    /// Fails when the decoder rejects the position.
    pub fn seek_video_only(&mut self, ms: u64) -> Result<(), String> {
        self.video.seek(ticks_of(ms))?;
        self.audio_dirty = true;
        Ok(())
    }

    /// Marks the audio stream stale so the next [`Self::sync_audio`] repositions it.
    pub fn mark_audio_dirty(&mut self) {
        self.audio_dirty = true;
    }

    /// Catches a lazily-positioned audio stream up to `ms` after video-only scrubbing.
    ///
    /// # Errors
    /// Fails when the audio decoder rejects the position.
    pub fn sync_audio(&mut self, ms: u64) -> Result<(), String> {
        if !self.audio_dirty {
            return Ok(());
        }
        self.ensure_audio();
        if let Some(a) = &self.audio {
            unsafe { library::seek(a, ticks_of(ms)) }.map_err(|e| e.to_string())?;
        }
        self.audio_dirty = false;
        Ok(())
    }

    /// Decodes forward to the first frame at or after `target_ms`, materializing only that frame.
    ///
    /// # Errors
    /// Fails when the video decoder stops with an error.
    pub fn advance_to_nv12(
        &mut self,
        target_ms: u64,
        prev_hint: Option<u64>,
        cancel: impl FnMut() -> bool,
    ) -> Result<AdvanceOutcome, String> {
        self.video.advance_to(target_ms, prev_hint, cancel)
    }

    /// Skips pixel conversion for rejected samples except the final frame at EOF.
    ///
    /// # Errors
    /// Fails when the video decoder stops with an error.
    pub fn advance_frames_nv12_filtered(
        &mut self,
        prev_hint: Option<u64>,
        cancel: impl FnMut() -> bool,
        should_materialize: impl FnMut(u64, bool, bool) -> bool,
        on_frame: impl FnMut(&Nv12Frame, Option<u64>, bool) -> bool,
    ) -> Result<ScanOutcome, String> {
        self.video.advance_frames_filtered(prev_hint, cancel, should_materialize, on_frame)
    }

    /// Timeline metadata for a trimmer sharing this playback reader.
    #[must_use]
    pub fn timeline_meta(&self) -> TimelineMeta {
        TimelineMeta {
            duration_ms: self.duration_ms,
            width: self.video.src_w,
            height: self.video.src_h,
            fps: self.video.fps,
            has_audio: self.video.has_audio,
        }
    }

    /// Seeks the video stream to `ms` and returns just the first keyframe frame there.
    ///
    /// # Errors
    /// Fails when the decoder rejects the position or the frame.
    pub fn seek_keyframe_nv12(&mut self, ms: u64) -> Result<Option<(Nv12Frame, bool)>, String> {
        self.seek_video_only(ms)?;
        self.read_video_frame_nv12()
    }

    /// Reads the next frame in presentation order as NV12 plus whether it was a keyframe.
    ///
    /// # Errors
    /// Fails when the video decoder stops with an error.
    pub fn read_video_frame_nv12(&mut self) -> Result<Option<(Nv12Frame, bool)>, String> {
        self.video.next_frame()
    }

    /// Reuse a packed NV12 buffer for the next decoded frame.
    pub fn recycle_nv12(&mut self, bytes: Vec<u8>) {
        self.video.spare_nv12 = bytes;
    }

    /// Next decoded PCM chunk (48 kHz stereo interleaved `i16`), or `None` at end of stream.
    ///
    /// # Errors
    /// Fails when the audio decoder stops with an error.
    pub fn read_audio_chunk(&mut self) -> Result<Option<Vec<i16>>, String> {
        if !self.video.has_audio {
            return Ok(None);
        }
        self.ensure_audio();
        let Some(audio) = &self.audio else { return Ok(None) };
        read_pcm(audio)
    }
}

// --- WASAPI output -----------------------------------------------------------------------

/// 48 kHz stereo 16-bit PCM the preview feeds the audio engine.
const PREVIEW_FORMAT: WAVEFORMATEX = WAVEFORMATEX {
    wFormatTag: WAVE_FORMAT_PCM as u16,
    nChannels: 2,
    nSamplesPerSec: RATE as u32,
    nAvgBytesPerSec: RATE as u32 * mf::FRAME_BYTES as u32,
    nBlockAlign: mf::FRAME_BYTES as u16,
    wBitsPerSample: 16,
    cbSize: 0,
};

fn no_device(e: windows::core::Error) -> String {
    format!("No audio output device: {}", err(e))
}

fn no_output(e: windows::core::Error) -> String {
    format!("Audio output unavailable: {}", err(e))
}

/// Shared-mode WASAPI renderer for the trim preview: accepts 48 kHz stereo `i16` and lets the
/// audio engine convert to the device format.
pub struct WasapiAudioOut {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    muted: bool,
    /// Linear gain applied to every sample written, `0.0..=1.0`.
    volume: f32,
    /// Scaled copy of the frames being queued when `volume` is not 1.0.
    scratch: Vec<i16>,
    started: bool,
    /// Keeps COM alive while the interfaces above are in use (dropped last).
    _mf: Mf,
}

impl WasapiAudioOut {
    /// # Errors
    /// Fails when the machine has no render endpoint or it refuses shared-mode PCM.
    pub fn new() -> Result<Self, String> {
        let mf = Mf::init();
        let client = Self::client()?;
        let buffer_frames = unsafe { client.GetBufferSize() }.map_err(no_output)?;
        let render = unsafe { client.GetService() }.map_err(no_output)?;
        Ok(Self {
            client,
            render,
            buffer_frames,
            muted: false,
            volume: 1.0,
            scratch: Vec::new(),
            started: false,
            _mf: mf,
        })
    }

    /// Shared-mode client for the default render endpoint, converted to the preview format.
    fn client() -> Result<IAudioClient, String> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(no_device)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).map_err(no_device)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(no_output)?;
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &PREVIEW_FORMAT, None)
                .map_err(no_output)?;
            Ok(client)
        }
    }

    /// # Errors
    /// Fails when the endpoint refuses to start.
    pub fn start(&mut self) -> Result<(), String> {
        if self.started {
            return Ok(());
        }
        unsafe { self.client.Start() }.map_err(err)?;
        self.started = true;
        Ok(())
    }

    /// # Errors
    /// Fails when the endpoint refuses to stop.
    pub fn stop(&mut self) -> Result<(), String> {
        if !self.started {
            return Ok(());
        }
        self.started = false;
        unsafe { self.client.Stop() }.map_err(err)
    }

    /// Drops everything already queued: the next `write_pcm` starts immediately. A running stream
    /// must be stopped first (WASAPI rejects `Reset` while it is running).
    ///
    /// # Errors
    /// Fails when the endpoint refuses to stop, reset or restart.
    pub fn flush(&mut self) -> Result<(), String> {
        let running = self.started;
        if running {
            self.stop()?;
        }
        unsafe { self.client.Reset() }.map_err(err)?;
        if running {
            self.start()?;
        }
        Ok(())
    }

    /// Queues as much of `pcm` as the device buffer takes and returns the frames written, which
    /// may be fewer than requested (or 0) when the endpoint is behind.
    ///
    /// # Errors
    /// Fails when the endpoint stops accepting buffers.
    pub fn write_pcm(&mut self, pcm: &[i16]) -> Result<usize, String> {
        let total = pcm.len() / 2;
        let mut done = 0usize;
        // 100 ms of waiting is plenty: a stalled endpoint must not block the UI thread.
        for _ in 0..50 {
            if done == total {
                break;
            }
            let free = self.free_frames()?;
            if free == 0 {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            let n = free.min(total - done);
            self.queue(&pcm[done * 2..(done + n) * 2], n)?;
            done += n;
        }
        Ok(done)
    }

    /// Frames the endpoint can take right now.
    fn free_frames(&self) -> Result<usize, String> {
        let padding = unsafe { self.client.GetCurrentPadding() }.map_err(err)?;
        Ok(self.buffer_frames.saturating_sub(padding) as usize)
    }

    /// Copies `frames` stereo frames of `src` into the endpoint buffer, or silence when muted.
    fn queue(&mut self, src: &[i16], frames: usize) -> Result<(), String> {
        let n = u32::try_from(frames).map_err(|_| "audio buffer overflow".to_string())?;
        let bytes = n as usize * mf::FRAME_BYTES;
        unsafe {
            let p = self.render.GetBuffer(n).map_err(err)?;
            if p.is_null() {
                return Err("Audio output returned no buffer.".into());
            }
            if self.muted || src.is_empty() {
                std::ptr::write_bytes(p, 0, bytes);
            } else if (self.volume - 1.0).abs() < f32::EPSILON {
                std::ptr::copy_nonoverlapping(src.as_ptr().cast(), p, bytes);
            } else {
                let gain = self.volume.clamp(0.0, 1.0);
                self.scratch.clear();
                self.scratch.extend(
                    src.iter()
                        .map(|&s| (f32::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16),
                );
                std::ptr::copy_nonoverlapping(self.scratch.as_ptr().cast(), p, bytes);
            }
            self.render.ReleaseBuffer(n, 0).map_err(err)
        }
    }

    /// Silences the preview without touching the system volume.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// Linear output gain, `0.0..=1.0`; applies to every frame queued afterwards.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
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
///
/// # Errors
/// Fails when the range is too short, the clip cannot be decoded, or the file cannot be written.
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
    let target = output_path(src, dst, replace)?;
    let tmp = temp_sibling(&target)?;
    on_progress(0.0);
    if let Err(e) = export(src, &tmp, start_ms, end_ms, &mut on_progress) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    faststart(&tmp);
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

/// Where the export lands: `src` itself for a replace, otherwise a free `dst` variant.
fn output_path(src: &Path, dst: &Path, replace: bool) -> Result<PathBuf, String> {
    if replace {
        return Ok(src.to_path_buf());
    }
    if dst.file_name().is_none() {
        return Err("Invalid destination path.".into());
    }
    Ok(non_colliding(dst))
}

/// Non-colliding `<stem>_trim.mp4`, `<stem>_trim_2.mp4`, … next to `src`.
#[must_use]
pub fn trimmed_copy_path(src: &Path) -> PathBuf {
    let (dir, stem) = split(src);
    free_name(&dir, &format!("{stem}_trim"), "mp4")
}

/// `path`, or the first free `_2`, `_3`, … variant of it.
fn non_colliding(path: &Path) -> PathBuf {
    let (dir, stem) = split(path);
    let ext = path.extension().map_or_else(|| "mp4".to_string(), |s| s.to_string_lossy().into_owned());
    free_name(&dir, &stem, &ext)
}

/// Directory and file stem of `path`, defaulting to the current folder and `clip`.
fn split(path: &Path) -> (PathBuf, String) {
    let dir = path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    let stem = path.file_stem().map_or_else(|| "clip".to_string(), |s| s.to_string_lossy().into_owned());
    (dir, stem)
}

/// `<stem>.<ext>` in `dir`, or the first free `<stem>_N.<ext>` beside it.
fn free_name(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let candidate = |suffix: String| dir.join(format!("{stem}{suffix}.{ext}"));
    let first = candidate(String::new());
    if !first.exists() {
        return first;
    }
    (2..1000).map(|i| candidate(format!("_{i}"))).find(|p| !p.exists()).unwrap_or(first)
}

/// Best effort, exactly like the recorder: the muxed file is already valid, so a failure only
/// costs an initial seek in players that cannot read a trailing `moov`.
fn faststart(path: &Path) {
    match mux::faststart(path) {
        Ok(true) => log("trim: moved moov before mdat (faststart)"),
        Ok(false) => {}
        Err(e) => log(&format!("trim: clip left non-faststart: {e:?}")),
    }
}

/// Reserves a fresh `.tmp` sibling in the destination folder, so the gallery never sees a
/// half-written clip (the extension is not a video one, so scans skip it).
fn temp_sibling(path: &Path) -> Result<PathBuf, String> {
    let name = path.file_name().map_or_else(|| "clip.mp4".to_string(), |n| n.to_string_lossy().into_owned());
    let pid = std::process::id();
    for i in 0..32 {
        let candidate = path.with_file_name(format!(".{name}.trim{pid}-{i}.tmp"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("Couldn't create a temporary file next to {}: {e}", path.display())),
        }
    }
    Err(format!("Couldn't create a temporary file next to {}", path.display()))
}

/// Renames over `target`, retrying briefly: a lingering thumbnail or player handle can hold the
/// destination open for a few dozen milliseconds.
fn replace_file(tmp: &Path, target: &Path) -> Result<(), String> {
    for attempt in 0..5 {
        match std::fs::rename(tmp, target) {
            Ok(()) => return Ok(()),
            Err(e) if attempt == 4 => {
                return Err(format!(
                    "Couldn't replace {} (it may be open in another program): {e}",
                    target.display()
                ))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    Err(format!("Couldn't replace {}", target.display()))
}

/// Decodes, re-stamps and re-encodes `[start, end)` into `out`.
fn export(
    src: &Path,
    out: &Path,
    start_ms: u64,
    end_ms: u64,
    on_progress: &mut impl FnMut(f32),
) -> Result<(), String> {
    let range = ticks_of(start_ms)..ticks_of(end_ms);
    let Some(gpu) = library::d3d_manager().ok() else {
        return export_with(src, out, range, None, on_progress);
    };
    match export_with(src, out, range.clone(), Some(&gpu), on_progress) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Hardware decode hands out DXGI surfaces the sink writer may refuse on this driver;
            // the CPU NV12 path always works, so retry once without the manager.
            log(&format!("trim: GPU transcode failed ({e}), retrying on the CPU"));
            let _ = std::fs::remove_file(out);
            on_progress(0.0);
            export_with(src, out, range, None, on_progress)
        }
    }
}

fn export_with(
    src: &Path,
    out: &Path,
    range: Range<i64>,
    gpu: Option<&IMFDXGIDeviceManager>,
    on_progress: &mut impl FnMut(f32),
) -> Result<(), String> {
    let _mf = Mf::init();
    let mut transcode = Transcode::open(src, out, range, gpu)?;
    while transcode.pump(on_progress)? {}
    transcode.finish()
}

/// One video sample on its way to the H.264 stream: absolute time, duration and the sample.
struct VideoPacket {
    pts: i64,
    duration: i64,
    sample: IMFSample,
}

/// One audio sample plus the frame window of it that belongs to the trim.
struct AudioPacket {
    /// Sample time in the export, from the frames already written.
    rel: i64,
    sample: IMFSample,
    frames: Range<usize>,
}

/// The interleaved video stream: its reader plus the sample decoded ahead of time.
struct VideoFeed {
    reader: IMFSourceReader,
    frame_dur: i64,
    next: Option<VideoPacket>,
}

/// The interleaved audio stream: its reader, the AAC stream it writes to, and the sample ahead.
struct AudioFeed {
    reader: IMFSourceReader,
    sink: u32,
    base: i64,
    emitted: i64,
    next: Option<AudioPacket>,
}

/// Which stream supplies the next sample.
#[derive(Clone, Copy)]
enum Stream {
    Video,
    Audio,
}

/// A running H.264 + AAC transcode: source readers, sink writer and the packets in flight.
struct Transcode {
    writer: IMFSinkWriter,
    video_sink: u32,
    video: VideoFeed,
    audio: Option<AudioFeed>,
    range: Range<i64>,
    progress: f32,
    frames: u64,
}

impl Transcode {
    fn open(src: &Path, out: &Path, range: Range<i64>, gpu: Option<&IMFDXGIDeviceManager>) -> Result<Self, String> {
        let reader = unsafe { library::reader(src, library::Decode::Scaled, gpu) }.map_err(|e| e.to_string())?;
        let native = unsafe { reader.GetNativeMediaType(VIDEO, 0) }.map_err(err)?;
        let (w, h) = unpack(unsafe { native.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0));
        if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
            return Err(format!("invalid video frame size {w}x{h}"));
        }
        let rate = unsafe { native.GetUINT64(&MF_MT_FRAME_RATE) }.unwrap_or(pack(30, 1));
        let fps = fps_of(rate);
        let nv12 = nv12_type(w, h, rate).map_err(err)?;
        unsafe { reader.SetStreamSelection(ANY, false) }.map_err(err)?;
        unsafe { reader.SetStreamSelection(VIDEO, true) }.map_err(err)?;
        unsafe { reader.SetCurrentMediaType(VIDEO, None, &nv12) }.map_err(err)?;

        // A silent clip needs no second reader at all: skip opening one when the source has no
        // audio stream (the video reader already knows).
        let has_audio = unsafe { reader.GetNativeMediaType(AUDIO, 0) }.is_ok();
        // An unreadable track stops the export: a silent result could replace the original clip.
        let audio = if has_audio {
            Some(audio_reader(src).ok_or("The clip's audio could not be read, so it was not trimmed.")?)
        } else {
            None
        };

        let mut attrs = None;
        unsafe { MFCreateAttributes(&raw mut attrs, 4) }.map_err(err)?;
        let Some(attrs) = attrs else { return Err("Media Foundation returned no sink attributes.".into()) };
        unsafe { attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4) }.map_err(err)?;
        unsafe { attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1) }.map_err(err)?;
        unsafe { attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1) }.map_err(err)?;
        if let Some(m) = gpu {
            unsafe { attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, m) }.map_err(err)?;
        }
        let url = windows::core::HSTRING::from(out.as_os_str());
        let writer = unsafe { MFCreateSinkWriterFromURL(&url, None, &attrs) }.map_err(err)?;
        let bitrate = source_video_bitrate(src, &reader, &native, has_audio, w, h, rate);
        let video_type = h264_type(w, h, rate, bitrate).map_err(err)?;
        let video_sink = unsafe { writer.AddStream(&video_type) }.map_err(err)?;
        unsafe { writer.SetInputMediaType(video_sink, &nv12, None) }.map_err(err)?;
        let mut audio = audio.map(|reader| Self::audio_feed(&writer, reader)).transpose()?;
        unsafe { writer.BeginWriting() }.map_err(err)?;

        if let Some(feed) = audio.as_mut() {
            unsafe { library::seek(&feed.reader, range.start) }.map_err(|e| e.to_string())?;
            feed.next = next_audio(&feed.reader, &range, 0, 0)?;
            if let Some(first) = feed.next.as_ref() {
                feed.base = first.rel;
            }
        }
        unsafe { library::seek(&reader, range.start) }.map_err(|e| e.to_string())?;
        let frame_dur = (10_000_000.0 / fps) as i64;
        let next = next_video(&reader, &range, frame_dur)?;
        Ok(Self {
            writer,
            video_sink,
            video: VideoFeed { reader, frame_dur, next },
            audio,
            progress: -1.0,
            frames: 0,
            range,
        })
    }

    /// Adds the AAC stream and its PCM input type, keeping the reader that feeds it.
    fn audio_feed(writer: &IMFSinkWriter, reader: IMFSourceReader) -> Result<AudioFeed, String> {
        let aac = unsafe { mf::aac_type() }.map_err(|e| e.to_string())?;
        let pcm = unsafe { mf::pcm_type() }.map_err(|e| e.to_string())?;
        let sink = unsafe { writer.AddStream(&aac) }.map_err(err)?;
        unsafe { writer.SetInputMediaType(sink, &pcm, None) }.map_err(err)?;
        Ok(AudioFeed { reader, sink, base: 0, emitted: 0, next: None })
    }

    /// Writes the next sample; `false` once both streams have ended.
    fn pump(&mut self, on_progress: &mut impl FnMut(f32)) -> Result<bool, String> {
        match self.due() {
            None => Ok(false),
            Some(Stream::Video) => self.video_out(on_progress).map(|()| true),
            Some(Stream::Audio) => self.audio_out().map(|()| true),
        }
    }

    /// Which stream supplies the next sample: the one that starts first, video on a tie.
    fn due(&self) -> Option<Stream> {
        let audio = self.audio.as_ref().and_then(|a| a.next.as_ref());
        match (self.video.next.as_ref(), audio) {
            (None, None) => None,
            (Some(v), Some(a)) => Some(if v.pts - self.range.start <= a.rel { Stream::Video } else { Stream::Audio }),
            (Some(_), None) => Some(Stream::Video),
            (None, Some(_)) => Some(Stream::Audio),
        }
    }

    fn video_out(&mut self, on_progress: &mut impl FnMut(f32)) -> Result<(), String> {
        let Some(packet) = self.video.next.take() else { return Ok(()) };
        let pts = packet.pts - self.range.start;
        unsafe { packet.sample.SetSampleTime(pts) }.map_err(err)?;
        unsafe { packet.sample.SetSampleDuration(packet.duration) }.map_err(err)?;
        unsafe { self.writer.WriteSample(self.video_sink, &packet.sample) }.map_err(err)?;
        self.frames += 1;
        let span = (self.range.end - self.range.start).max(1) as f32;
        let progress = (pts as f32 / span).clamp(0.0, 1.0);
        if progress - self.progress >= 0.005 {
            self.progress = progress;
            on_progress(progress);
        }
        self.video.next = next_video(&self.video.reader, &self.range, self.video.frame_dur)?;
        Ok(())
    }

    #[expect(clippy::cast_possible_wrap, reason = "a chunk holds far fewer frames than i64::MAX")]
    fn audio_out(&mut self) -> Result<(), String> {
        let Some(feed) = self.audio.as_mut() else { return Ok(()) };
        let Some(packet) = feed.next.take() else { return Ok(()) };
        write_audio(&self.writer, feed.sink, packet.rel, &packet.sample, packet.frames.clone())?;
        feed.emitted += packet.frames.len() as i64;
        feed.next = next_audio(&feed.reader, &self.range, feed.base, feed.emitted)?;
        Ok(())
    }

    fn finish(self) -> Result<(), String> {
        if self.frames == 0 {
            return Err("That range contains no video frames.".into());
        }
        unsafe { self.writer.Finalize() }.map_err(err)
    }
}

/// Queues PCM as AAC-sized chunks so the encoder never sees one enormous sample.
#[expect(clippy::cast_possible_wrap, reason = "a sample holds far fewer frames than i64::MAX")]
fn queue_pcm(writer: &IMFSinkWriter, stream: u32, rel: i64, pcm: &[i16]) -> Result<(), String> {
    const CHUNK: usize = 1024;
    for (chunk, window) in pcm.chunks(CHUNK * 2).enumerate() {
        let done = chunk * CHUNK;
        let frames = window.len() / 2;
        let time = rel + mf::time_of(done as i64);
        let duration = (mf::time_of((done + frames) as i64) - mf::time_of(done as i64)).max(1);
        let sample = unsafe { mf::sample(pcm_bytes(window), time, duration) }.map_err(|e| e.to_string())?;
        unsafe { writer.WriteSample(stream, &sample) }.map_err(err)?;
    }
    Ok(())
}

/// NV12 input type for both the decoder output and the encoder input.
fn nv12_type(w: u32, h: u32, rate: u64) -> windows::core::Result<IMFMediaType> {
    let t = unsafe { MFCreateMediaType() }?;
    unsafe { t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }?;
    unsafe { t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12) }?;
    unsafe { t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)) }?;
    unsafe { t.SetUINT64(&MF_MT_FRAME_RATE, rate) }?;
    unsafe { t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)) }?;
    unsafe { t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32) }?;
    Ok(t)
}

/// H.264 output type matching the source geometry and bitrate ceiling.
fn h264_type(w: u32, h: u32, rate: u64, bitrate: u32) -> windows::core::Result<IMFMediaType> {
    let t = nv12_type(w, h, rate)?;
    unsafe { t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264) }?;
    unsafe { t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32) }?;
    unsafe { t.SetUINT32(&MF_MT_AVG_BITRATE, bitrate) }?;
    Ok(t)
}

/// ~0.1 bit per pixel per frame: transparent for screen recordings, small for play footage.
fn h264_bitrate(w: u32, h: u32, rate: u64) -> u32 {
    let fps = f64::from(fps_of(rate)).clamp(1.0, 240.0);
    (f64::from(w) * f64::from(h) * fps * 0.1).clamp(2_000_000.0, 24_000_000.0) as u32
}

/// Caps the export bitrate to the source clip's average video bitrate so a trim does not bloat.
fn source_video_bitrate(
    src: &Path,
    reader: &IMFSourceReader,
    native: &IMFMediaType,
    has_audio: bool,
    w: u32,
    h: u32,
    rate: u64,
) -> u32 {
    let fallback = h264_bitrate(w, h, rate);
    let native_bps = unsafe { native.GetUINT32(&MF_MT_AVG_BITRATE) }.ok().filter(|&b| b > 0);
    let file_bps = std::fs::metadata(src).ok().and_then(|m| {
        let dur = reader_duration_ticks(reader)?;
        let total = u128::from(m.len()) * 8 * 10_000_000 / u128::from(dur);
        // Older recordings can have a higher AAC bitrate than new exports.
        let audio = if has_audio {
            let bytes = unsafe { reader.GetNativeMediaType(AUDIO, 0) }
                .and_then(|ty| unsafe { ty.GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND) })
                .ok()
                .filter(|&n| n > 0)
                .unwrap_or(mf::AAC_BYTES_PER_SECOND);
            u128::from(bytes) * 8
        } else {
            0
        };
        u32::try_from(total.saturating_sub(audio)).ok().filter(|&b| b > 0)
    });
    clamp_export_bitrate(file_bps.or(native_bps), fallback)
}

fn reader_duration_ticks(reader: &IMFSourceReader) -> Option<u64> {
    let prop = unsafe { reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION) }.ok()?;
    let ticks = u64::try_from(&prop).ok()?;
    (ticks > 0).then_some(ticks)
}

fn clamp_export_bitrate(source_bps: Option<u32>, fallback: u32) -> u32 {
    source_bps.map_or(fallback, |bps| bps.min(fallback).max(500_000))
}

/// Next video frame inside `range`, clamped to the trimmed duration.
fn next_video(r: &IMFSourceReader, range: &Range<i64>, frame_dur: i64) -> Result<Option<VideoPacket>, String> {
    loop {
        let (mut flags, mut pts, mut sample) = (0u32, 0i64, None);
        unsafe { r.ReadSample(VIDEO, 0, None, Some(&raw mut flags), Some(&raw mut pts), Some(&raw mut sample)) }
            .map_err(err)?;
        let Some(sample) = sample else {
            if flags & EOS != 0 {
                return Ok(None);
            }
            continue;
        };
        // Frames that start before the in-point are dropped: the clip starts exactly there.
        if pts < range.start {
            continue;
        }
        if pts >= range.end {
            return Ok(None);
        }
        let duration = unsafe { sample.GetSampleDuration() }.unwrap_or(frame_dur).max(1);
        let duration = duration.min(range.end - pts).max(1);
        return Ok(Some(VideoPacket { pts, duration, sample }));
    }
}

/// Next audio chunk overlapping `range`, trimmed to the in/out points and re-based on the frames
/// already emitted.
///
/// The chunk is returned as the source reader's own sample plus the frame window to write, so the
/// export loop never copies PCM into an intermediate `Vec`.
fn next_audio(r: &IMFSourceReader, range: &Range<i64>, base: i64, emitted: i64) -> Result<Option<AudioPacket>, String> {
    loop {
        let (mut flags, mut pts, mut sample) = (0u32, 0i64, None);
        unsafe { r.ReadSample(AUDIO, 0, None, Some(&raw mut flags), Some(&raw mut pts), Some(&raw mut sample)) }
            .map_err(err)?;
        let Some(sample) = sample else {
            if flags & EOS != 0 {
                return Ok(None);
            }
            continue;
        };
        let total = (unsafe { sample.GetTotalLength() }.map_err(err)? / mf::FRAME_BYTES as u32) as i64;
        if total == 0 {
            continue;
        }
        if pts >= range.end {
            return Ok(None);
        }
        let duration = unsafe { sample.GetSampleDuration() }.unwrap_or_else(|_| mf::time_of(total));
        if pts + duration <= range.start {
            continue;
        }
        let first = if pts < range.start { mf::frames_at(range.start - pts).clamp(0, total) } else { 0 };
        let last = if pts + duration > range.end {
            total.min(mf::frames_at(range.end - pts).max(1))
        } else {
            total
        };
        if last <= first {
            continue;
        }
        let rel = if emitted == 0 {
            (pts + mf::time_of(first) - range.start).max(0)
        } else {
            base + mf::time_of(emitted)
        };
        return Ok(Some(AudioPacket { rel, sample, frames: first as usize..last as usize }));
    }
}

/// Converts a stereo frame range into the corresponding interleaved `i16` sample slice.
fn pcm_window<'a>(samples: &'a [i16], frames: &Range<usize>) -> Option<&'a [i16]> {
    let start = frames.start.checked_mul(2)?;
    let end = frames.end.checked_mul(2)?;
    samples.get(start..end)
}

/// Writes the frame window of a decoded PCM chunk to the AAC encoder straight from the source
/// sample's locked buffer: no intermediate allocation or copy of the PCM.
fn write_audio(
    writer: &IMFSinkWriter,
    stream: u32,
    rel: i64,
    sample: &IMFSample,
    frames: Range<usize>,
) -> Result<(), String> {
    let written = with_sample_bytes(sample, |bytes| match pcm_window(pcm_frames(bytes), &frames) {
        Some(window) => queue_pcm(writer, stream, rel, window),
        None => Ok(()),
    })?;
    written.unwrap_or(Ok(()))
}

/// Opens an audio-only reader that outputs 48 kHz stereo PCM, `None` when it has no audio.
fn audio_reader(path: &Path) -> Option<IMFSourceReader> {
    let reader = unsafe { library::reader(path, library::Decode::Native, None) }.ok()?;
    let pcm = unsafe { mf::pcm_type() }.ok()?;
    unsafe { reader.SetStreamSelection(ANY, false) }.ok()?;
    unsafe { reader.SetStreamSelection(AUDIO, true) }.ok()?;
    unsafe { reader.SetCurrentMediaType(AUDIO, None, &pcm) }.ok()?;
    Some(reader)
}

/// Next decoded chunk of 48 kHz stereo interleaved `i16` samples.
fn read_pcm(r: &IMFSourceReader) -> Result<Option<Vec<i16>>, String> {
    loop {
        let (mut flags, mut sample) = (0u32, None);
        unsafe { r.ReadSample(AUDIO, 0, None, Some(&raw mut flags), None, Some(&raw mut sample)) }
            .map_err(err)?;
        let Some(sample) = sample else {
            if flags & EOS != 0 {
                return Ok(None);
            }
            continue;
        };
        let samples = with_sample_bytes(&sample, |bytes| pcm_frames(bytes).to_vec())?;
        let Some(samples) = samples.filter(|p| !p.is_empty()) else { continue };
        return Ok(Some(samples));
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "tests assert on fallible filesystem setup")]
mod tests {
    use super::*;

    fn downscale_nv12(
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        downscale_nv12_with_tables(&mut ScalerTables::default(), &mut out, y, y_stride, uv, uv_stride, src_w, src_h, out_w, out_h);
        out
    }

    fn nv12_to_rgba(frame: &Nv12Frame) -> Vec<u8> {
        let mut out = Vec::new();
        nv12_to_rgba_into(frame, &mut out);
        out
    }

    #[test]
    fn cached_scaler_and_direct_rgba_match_packed_nv12() {
        let y: Vec<u8> = (0..60).map(|i| i * 4).collect();
        let uv: Vec<u8> = (0..36).map(|i| i * 7).collect();
        let mut tables = ScalerTables::default();
        let mut dst = Vec::new();
        for (width, height) in [(4, 2), (4, 2), (6, 4), (8, 6)] {
            let data = downscale_nv12(&y, 10, &uv, 12, 8, 6, width, height);
            downscale_nv12_with_tables(&mut tables, &mut dst, &y, 10, &uv, 12, 8, 6, width, height);
            assert_eq!(dst, data);
            let frame = Nv12Frame { pts_ms: 0, width, height, data };
            assert_eq!(downscale_nv12_to_rgba(&y, 10, &uv, 12, 8, 6, width, height), nv12_to_rgba(&frame));
        }
    }

    #[test]
    fn direct_rgba_handles_short_planes_and_zero_dimensions() {
        assert_eq!(downscale_nv12_to_rgba(&[], 0, &[], 0, 8, 6, 3, 1), [0, 0, 0, 255].repeat(3));
        assert!(downscale_nv12_to_rgba(&[], 0, &[], 0, 8, 6, 0, 2).is_empty());
    }

    #[test]
    fn filmstrip_targets_are_ordered_and_bounded() {
        let targets = filmstrip_targets(FILMSTRIP_CELLS, 10_000);
        assert_eq!(targets.len(), FILMSTRIP_CELLS);
        assert!(targets.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(targets[0], 10_000 / (2 * FILMSTRIP_CELLS as u64));
        assert_eq!(*targets.last().unwrap(), 10_000 * 23 / 24);
    }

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
    fn decoder_threads_grow_with_the_pixel_rate() {
        assert_eq!(decoder_threads(1280, 720, 30.0), Some(1));
        assert_eq!(decoder_threads(1280, 720, 60.0), Some(1));
        assert_eq!(decoder_threads(1920, 1080, 60.0), Some(3));
        assert_eq!(decoder_threads(2560, 1440, 60.0), Some(4));
        assert_eq!(decoder_threads(3840, 2160, 60.0), None);
        assert_eq!(decoder_threads(0, 0, 0.0), Some(1));
    }

    #[test]
    fn pcm_window_slices_stereo_frames() {
        let stereo: Vec<i16> = vec![10, -10, 20, -20, 30, -30, 40, -40];
        assert_eq!(pcm_window(&stereo, &(0..4)), Some(&stereo[..]));
        assert_eq!(pcm_window(&stereo, &(1..3)), Some(&[20, -20, 30, -30][..]));
        assert_eq!(pcm_window(&stereo, &(2..5)), None);
    }

    #[test]
    fn clamp_export_bitrate_respects_source() {
        assert_eq!(clamp_export_bitrate(Some(2_000_000), 12_441_600), 2_000_000);
        assert_eq!(clamp_export_bitrate(Some(40_000_000), 12_441_600), 12_441_600);
        assert_eq!(clamp_export_bitrate(Some(100_000), 12_441_600), 500_000);
        assert_eq!(clamp_export_bitrate(None, 12_441_600), 12_441_600);
    }

    #[test]
    fn nv12_conversion_matches_yuv_to_rgb_and_reuses_buffers() {
        let frame = Nv12Frame {
            pts_ms: 42,
            width: 4,
            height: 2,
            data: vec![
                16, 100, 235, 140, // Y row 0
                50, 200, 81, 16, // Y row 1
                100, 200, 128, 64, // UV: pairs (100, 200) and (128, 64)
            ],
        };
        let mut rgba = Vec::new();
        nv12_to_rgba_into(&frame, &mut rgba);
        assert_eq!(rgba.len(), 4 * 2 * 4);
        for y in 0..2u32 {
            for x in 0..4u32 {
                let yi = (y * 4 + x) as usize;
                let ui = 8 + (x & !1) as usize;
                let [r, g, b] = library::yuv_to_rgb(frame.data[yi], frame.data[ui], frame.data[ui + 1]);
                let di = ((y * 4 + x) * 4) as usize;
                assert_eq!(&rgba[di..di + 4], &[r, g, b, 255]);
            }
        }
        let capacity = rgba.capacity();
        nv12_to_rgba_into(&frame, &mut rgba);
        assert_eq!(rgba.capacity(), capacity);
        assert_eq!(nv12_to_rgba(&frame), rgba);
    }

    #[test]
    fn downscale_nv12_packs_even_frames_and_stays_bounds_safe() {
        let (sw, sh) = (8u32, 6u32);
        let y: Vec<u8> = (0..sw * sh).map(|i| (i * 3) as u8).collect();
        let uv: Vec<u8> = (0..sw * (sh / 2)).map(|i| (i * 7 + 20) as u8).collect();
        let (dw, dh) = (4u32, 2u32);
        let out = downscale_nv12(&y, sw as usize, &uv, sw as usize, sw, sh, dw, dh);
        assert_eq!((dw % 2, dh % 2), (0, 0));
        assert_eq!(out.len(), (dw * dh + dw * (dh / 2)) as usize);

        let same = downscale_nv12(&y, sw as usize, &uv, sw as usize, sw, sh, sw, sh);
        let mut unpacked = y.clone();
        unpacked.extend_from_slice(&uv);
        assert_eq!(same, unpacked);

        let flat_y = vec![16u8; (sw * sh) as usize];
        let flat_uv = vec![128u8; (sw * (sh / 2)) as usize];
        let flat = downscale_nv12(&flat_y, sw as usize, &flat_uv, sw as usize, sw, sh, dw, dh);
        assert!(flat[..(dw * dh) as usize].iter().all(|&v| v == 16));
        assert!(flat[(dw * dh) as usize..].iter().all(|&v| v == 128));

        assert_eq!(downscale_nv12(&[], 8, &[], 8, 8, 6, 4, 2).len(), 12);
        assert_eq!(downscale_nv12(&y, 3, &uv, 3, 8, 6, 4, 2).len(), 12);
        assert!(downscale_nv12(&y, 8, &uv, 8, 8, 6, 0, 0).is_empty());
        assert!(downscale_nv12(&y, 8, &uv, 8, 0, 0, 4, 2).iter().all(|&v| v == 0));
    }
}
