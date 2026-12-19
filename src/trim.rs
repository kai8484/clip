//! Clip trimmer: timeline probing (duration, size, fps, audio presence), filmstrip frames, a
//! decoded video/audio reader for the in-app player, WASAPI playback output, and a frame-accurate
//! H.264 + AAC export.
//!
//! Everything decodes through `IMFSourceReader`: playback asks the shared D3D11 device for
//! hardware decode and reads each frame back through one reusable staging texture (falling back to
//! CPU RGB32 whenever the driver refuses), previews decode CPU RGB32, and export decodes NV12 and
//! encodes through `IMFSinkWriter`, reusing the D3D11 device manager the clip library already
//! keeps: hardware H.264 encoders only take part when Media Foundation is allowed to use them.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::MediaFoundation::{
    eAVEncH264VProfile_High, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType,
    IMFSample, IMFSinkWriter, IMFSourceReader, MFCreateAttributes, MFCreateMediaType,
    MFCreateSinkWriterFromURL, MFMediaType_Video, MFTranscodeContainerType_MPEG4,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoFormat_RGB32, MFVideoInterlace_Progressive,
    MF_E_TOPO_CODEC_NOT_FOUND, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SA_D3D11_AWARE, MF_SA_D3D11_BINDFLAGS, MF_SINK_WRITER_D3D_MANAGER,
    MF_SINK_WRITER_DISABLE_THROTTLING, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ANY_STREAM, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE, MF_TRANSCODE_CONTAINERTYPE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

use crate::library::{self, pack, unpack, Probe};
use crate::log::log;
use crate::mf::{self, Mf, RATE};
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
}

/// Duration, dimensions, frame rate and audio presence.
///
/// # Errors
/// Fails when the file cannot be opened or no decoder understands it.
pub fn probe_timeline(path: &Path) -> Result<TimelineMeta, String> {
    let _mf = Mf::init();
    let (pr, r) = library::probe(path).map_err(|e| e.to_string())?;
    Ok(timeline(&pr, &r))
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

/// One decoded video frame: presentation time and top-down BGRA pixels.
struct Frame {
    pts: i64,
    bgra: Vec<u8>,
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
    /// Set while the decoder hands back D3D11 textures; `None` means samples arrive in system
    /// memory (a CPU decoder, or a driver that refused D3D11 output).
    staging: Option<Staging>,
}

impl BgraReader {
    /// Switches an open reader to RGB32 output at `w`x`h`.
    fn new(r: IMFSourceReader, w: u32, h: u32) -> Result<Self, String> {
        Self::with_output(r, w, h, false)
    }

    /// Switches an open hardware reader to RGB32 output at `w`x`h`, asking for D3D11 textures.
    fn new_hw(r: IMFSourceReader, w: u32, h: u32) -> Result<Self, String> {
        Self::with_output(r, w, h, true)
    }

    fn with_output(r: IMFSourceReader, w: u32, h: u32, d3d: bool) -> Result<Self, String> {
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
            if d3d {
                // Ask the reader for D3D11 textures instead of system-memory samples, so each
                // frame is one `CopyResource` into a reusable staging texture rather than a fresh
                // readback buffer the decoder has to allocate.
                t.SetUINT32(&MF_SA_D3D11_AWARE, 1).map_err(err)?;
                t.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_SHADER_RESOURCE.0 as u32).map_err(err)?;
            }
            r.SetCurrentMediaType(VIDEO, None, &t).map_err(err)?;
        }
        let mut reader = Self {
            r,
            w,
            h,
            stride: w.saturating_mul(4).cast_signed(),
            spare: Vec::new(),
            opaque: None,
            staging: None,
        };
        reader.refresh()?;
        if d3d && (reader.w, reader.h) == (w, h) {
            reader.staging = Staging::new();
        }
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

    /// Next decoded frame, or `None` at end of stream.
    fn next(&mut self) -> Result<Option<Frame>, String> {
        self.next_at(i64::MIN)
    }

    // Decode dependencies in order but only materialize pixels for requested samples.
    fn next_at(&mut self, target: i64) -> Result<Option<Frame>, String> {
        loop {
            let (mut flags, mut pts, mut sample) = (0u32, 0i64, None);
            unsafe {
                self.r.ReadSample(VIDEO, 0, None, Some(&raw mut flags), Some(&raw mut pts), Some(&raw mut sample))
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
            if pts < target {
                continue;
            }
            let (w, h) = (self.w, self.h);
            let frame = self.staging.as_mut().and_then(|st| st.read(w, h, &sample, &mut self.opaque, &mut self.spare));
            if frame.is_none() && self.staging.is_some() {
                // System-memory samples after all: stop paying for the texture hand-off.
                self.staging = None;
            }
            let bgra = frame
                .or_else(|| sample_bgra(&sample, self.w, self.h, self.stride, &mut self.opaque, &mut self.spare))
                .ok_or_else(|| "decoded frame is shorter than its dimensions".to_string())?;
            return Ok(Some(Frame { pts, bgra }));
        }
    }

    fn seek(&self, ticks: i64) -> Result<(), String> {
        unsafe { library::seek(&self.r, ticks) }.map_err(|e| e.to_string())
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

/// The single system-memory texture every GPU-decoded frame is copied into.
///
/// Media Foundation would otherwise hand back a fresh readback buffer per frame; copying into one
/// staging texture this side owns keeps the per-frame work to a subresource copy and a map.
struct Staging {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    /// The reusable staging texture, with the `(width, height, format)` it was created for.
    /// Decoders hand back `B8G8R8X8` for RGB32, which cannot be copied into a `B8G8R8A8` staging
    /// texture, so the format follows whatever the first frame reports.
    owned: Option<(ID3D11Resource, u32, u32, DXGI_FORMAT)>,
}

impl Staging {
    fn new() -> Option<Self> {
        let device = library::d3d_device().ok()?;
        let ctx = unsafe { device.GetImmediateContext() }.ok()?;
        Some(Self { device, ctx, owned: None })
    }

    /// Copies one decoded texture into the staging texture and reads it back as top-down BGRA.
    /// `None` when the sample is not a D3D11 texture this can read, so the caller falls back to
    /// system memory.
    fn read(&mut self, w: u32, h: u32, sample: &IMFSample, opaque: &mut Option<bool>, spare: &mut Vec<u8>) -> Option<Vec<u8>> {
        let buffer = unsafe { sample.GetBufferByIndex(0) }.ok()?;
        let (texture, sub, desc) = dxgi_texture(&buffer)?;
        if (desc.Width, desc.Height) != (w, h) {
            // The texture disagrees with the negotiated type: leave it to the system-memory path.
            return None;
        }
        let format = desc.Format;
        let staging = self.staging(w, h, format)?;
        unsafe { self.ctx.CopySubresourceRegion(&staging, 0, 0, 0, 0, &texture, sub, None) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let map = unsafe { self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped)) };
        let row = w as usize * 4;
        let pitch = mapped.RowPitch as usize;
        let frame = (map.is_ok() && !mapped.pData.is_null() && pitch >= row).then(|| {
            // SAFETY: `h` rows of at least `row` bytes are mapped for reading at `pData`.
            let bgra = unsafe { copy_rows(mapped.pData.cast::<u8>(), pitch, row, h as usize, std::mem::take(spare)) };
            finish_frame(bgra, opaque)
        });
        unsafe { self.ctx.Unmap(&staging, 0) };
        frame
    }

    /// The staging texture for these frame dimensions, created once and reused.
    fn staging(&mut self, w: u32, h: u32, format: DXGI_FORMAT) -> Option<ID3D11Resource> {
        if let Some((texture, ow, oh, oformat)) = &self.owned {
            if (*ow, *oh, *oformat) == (w, h, format) {
                return Some(texture.clone());
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&raw mut texture)) }.ok()?;
        let texture: ID3D11Resource = texture?.cast().ok()?;
        self.owned = Some((texture.clone(), w, h, format));
        Some(texture)
    }
}

/// The D3D11 texture behind a Media Foundation buffer, the subresource holding the frame, and the
/// texture's description (only `B8G8R8X8`/`B8G8R8A8` 4-byte formats can be read back as BGRA).
fn dxgi_texture(buffer: &IMFMediaBuffer) -> Option<(ID3D11Resource, u32, D3D11_TEXTURE2D_DESC)> {
    let dxgi = buffer.cast::<IMFDXGIBuffer>().ok()?;
    let sub = unsafe { dxgi.GetSubresourceIndex() }.ok()?;
    let mut raw = std::ptr::null_mut();
    unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &raw mut raw) }.ok()?;
    if raw.is_null() {
        return None;
    }
    // SAFETY: `GetResource` returned an owned reference to the decoder's texture.
    let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&raw mut desc) };
    // Only the four-byte BGRA layouts `RGB32` decodes to can be read back as pixels.
    match desc.Format {
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8X8_UNORM => {}
        _ => return None,
    }
    Some((texture.cast().ok()?, sub, desc))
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

/// Opens a decoder for playback with hardware decode first.
///
/// The hardware path (`MF_SOURCE_READER_D3D_MANAGER` + `MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS`,
/// both set by `library::reader`) runs the video decoder and the RGB32 conversion/scaling on the
/// GPU instead of the CPU, which is what keeps a software H.264 decode from pinning two cores
/// during playback. Any refusal — no D3D11 device, a driver that rejects the codec, or RGB32 output
/// it will not produce — falls back to the CPU reader the preview passes use.
fn open_bgra_hw(path: &Path, max_w: u32) -> Result<(BgraReader, Probe), String> {
    if let Some(video) = gpu_bgra_hw(path, max_w) {
        return Ok(video);
    }
    let (pr, r) = library::probe(path).map_err(|e| e.to_string())?;
    let (w, h) = fit(pr.width, pr.height, max_w.max(2));
    if w == 0 || h == 0 {
        return Err("The file has no decodable video.".into());
    }
    Ok((BgraReader::new(r, w, h)?, pr))
}

/// Hardware playback decode on the shared D3D11 device manager, `None` when it is unavailable.
///
/// `Decode::Scaled` asks for advanced video processing without the low-latency hint, which is the
/// combination hardware decoders accept for frame-by-frame playback.
fn gpu_bgra_hw(path: &Path, max_w: u32) -> Option<(BgraReader, Probe)> {
    let mgr = library::d3d_manager().ok()?;
    let r = unsafe { library::reader(path, library::Decode::Scaled, Some(&mgr)) }.ok()?;
    let (pr, r) = library::probe_reader(r).ok()?;
    let (w, h) = fit(pr.width, pr.height, max_w.max(2));
    if w == 0 || h == 0 || pr.duration <= 0 {
        return None;
    }
    Some((BgraReader::new_hw(r, w, h).ok()?, pr))
}

// --- Filmstrip & scrub previews ----------------------------------------------------------

pub struct FilmstripFrame {
    pub time_ms: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Which frames one preview pass decodes, and how wide they are.
#[derive(Clone, Copy)]
pub struct PreviewSpec {
    pub filmstrip_count: usize,
    pub filmstrip_width: u32,
    pub scrub_count: usize,
    pub scrub_width: u32,
}

impl PreviewSpec {
    /// Evenly spaced scrub frames only (what the player's seek previews need).
    #[must_use]
    pub fn scrub(count: usize, width: u32) -> Self {
        Self { filmstrip_count: 0, filmstrip_width: width, scrub_count: count, scrub_width: width }
    }

    /// Adds `count` filmstrip cells at most `width` pixels wide to the pass.
    #[must_use]
    pub fn with_filmstrip(self, count: usize, width: u32) -> Self {
        Self { filmstrip_count: count, filmstrip_width: width, ..self }
    }
}

/// What a streaming preview pass produced besides the batches handed to its callback.
pub struct StreamedPreviews {
    pub filmstrip: Vec<FilmstripFrame>,
    pub duration_ms: u64,
}

/// Scrub frames are queued in batches of this many so the UI can start scrubbing before the
/// whole pass finishes without paying a channel round-trip per frame.
const SCRUB_BATCH: usize = 12;

/// How many scrub frames a clip gets: about 16.7 fps (one every 60 ms), at least 24 and never
/// more than `max_frames`, so a 7 s clip samples ~116, a 15 s clip hits the cap, and a 30 s clip
/// still gets ~7 fps.
fn scrub_frame_count(duration_ms: u64, max_frames: usize) -> usize {
    if max_frames == 0 {
        return 0;
    }
    ((duration_ms / 60) as usize).clamp(24.min(max_frames), max_frames)
}

/// `count` evenly spaced sample times across the clip.
fn sample_times(count: usize, duration_ms: u64) -> Vec<u64> {
    (0..count).map(|i| duration_ms * (2 * i as u64 + 1) / (2 * count.max(1) as u64)).collect()
}

/// Nearest-neighbor downscale of top-down BGRA, used to shrink full-size scrub frames into
/// filmstrip cells without a second decode.
fn downscale_bgra(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = vec![0u8; dw as usize * dh as usize * 4];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return out;
    }
    for y in 0..dh {
        let sy = (y as u64 * sh as u64 / dh as u64) as u32;
        for x in 0..dw {
            let sx = (x as u64 * sw as u64 / dw as u64) as u32;
            let si = ((sy * sw + sx) * 4) as usize;
            let di = ((y * dw + x) * 4) as usize;
            out[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    out
}

/// One sequential decode pass over the clip, feeding the filmstrip and streaming dense scrub
/// frames to `on_scrub` as they decode.
///
/// Frames are decoded front to back once (no per-frame seeking), capped at the spec's evenly
/// spaced samples. The callback gets each batch in presentation order and returns whether to keep
/// going, so a closed trimmer stops the pass promptly. Filmstrip cells are downscaled from the
/// same decoded frames, so a preview costs one decode, not two.
///
/// # Errors
/// Fails when the clip cannot be decoded.
pub fn stream_previews(
    path: &Path,
    spec: PreviewSpec,
    on_scrub: impl FnMut(Vec<DecodedFrame>) -> bool,
) -> Result<StreamedPreviews, String> {
    stream_previews_with_meta(path, spec, |_| {}, on_scrub)
}

/// Publish timeline metadata before decoding, using the same source reader for both.
///
/// # Errors
/// Fails when the clip cannot be decoded.
pub fn stream_previews_with_meta(
    path: &Path,
    spec: PreviewSpec,
    on_meta: impl FnOnce(TimelineMeta),
    mut on_scrub: impl FnMut(Vec<DecodedFrame>) -> bool,
) -> Result<StreamedPreviews, String> {
    let _mf = Mf::init();
    let (probe, reader) = library::probe_with_decode(path, library::Decode::Native).map_err(|e| e.to_string())?;
    on_meta(timeline(&probe, &reader));
    let width = spec.scrub_width.max(spec.filmstrip_width).max(2);
    let duration_ms = ms_of(probe.duration.max(0));
    let (w, h) = fit(probe.width, probe.height, width);
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
        return Err("Invalid preview dimensions".into());
    }
    type NextFrame = Box<dyn FnMut(i64) -> Result<Option<Frame>, String>>;
    let mut next: NextFrame =
        if let Ok(mut video) = unsafe { library::Video::from_reader_nv12(reader) } {
            Box::new(move |target| {
                video.preview_at(target, w as usize, h as usize)
                    .map(|f| f.map(|(pts, bgra)| Frame { pts, bgra }))
                    .map_err(|e| e.to_string())
            })
        } else {
            let (mut video, _) = open_bgra(path, width)?;
            if video.size() != (w, h) {
                return Err("Unexpected preview dimensions".into());
            }
            Box::new(move |target| video.next_at(target))
        };
    let mut pass = Pass::new((w, h), spec, duration_ms);
    while let Some(target) = pass.next_target() {
        let Some(frame) = next(ticks_of(target))? else { break };
        let Some(batch) = pass.push(ms_of(frame.pts), frame.bgra) else { continue };
        if !on_scrub(batch) {
            return Ok(StreamedPreviews { filmstrip: pass.finish(), duration_ms });
        }
    }
    if let Some(batch) = pass.take_batch() {
        if !on_scrub(batch) {
            return Ok(StreamedPreviews { filmstrip: pass.finish(), duration_ms });
        }
    }
    Ok(StreamedPreviews { filmstrip: pass.finish(), duration_ms })
}

/// One preview decode pass: filmstrip targets, scrub sampling and scrub batch hand-off.
struct Pass {
    width: u32,
    height: u32,
    cell_size: (u32, u32),
    /// Evenly spaced filmstrip cell times, consumed from the front.
    cells: Vec<u64>,
    cell_i: usize,
    filmstrip: Vec<FilmstripFrame>,
    /// Evenly spaced scrub sample times, consumed from the front.
    scrub: Vec<u64>,
    scrub_i: usize,
    batch: Vec<DecodedFrame>,
}

impl Pass {
    fn new((width, height): (u32, u32), spec: PreviewSpec, duration_ms: u64) -> Self {
        Self {
            width,
            height,
            cell_size: fit(width, height, spec.filmstrip_width.max(2)),
            cells: sample_times(spec.filmstrip_count, duration_ms),
            cell_i: 0,
            filmstrip: Vec::with_capacity(spec.filmstrip_count),
            scrub: sample_times(scrub_frame_count(duration_ms, spec.scrub_count), duration_ms),
            scrub_i: 0,
            batch: Vec::with_capacity(SCRUB_BATCH),
        }
    }

    fn next_target(&self) -> Option<u64> {
        self.cells.get(self.cell_i).into_iter().chain(self.scrub.get(self.scrub_i)).copied().min()
    }

    /// Adds one decoded frame, returning a scrub batch when one is full.
    fn push(&mut self, pts_ms: u64, bgra: Vec<u8>) -> Option<Vec<DecodedFrame>> {
        while self.cells.get(self.cell_i).is_some_and(|&t| pts_ms >= t) {
            self.filmstrip.push(self.cell(pts_ms, &bgra));
            self.cell_i += 1;
        }
        if self.scrub.get(self.scrub_i).is_none_or(|&t| pts_ms < t) {
            return None;
        }
        self.scrub_i += 1;
        self.batch.push(DecodedFrame { pts_ms, width: self.width, height: self.height, bgra });
        (self.batch.len() >= SCRUB_BATCH).then(|| self.take_batch()).flatten()
    }

    /// Filmstrip cell downscaled from a full-size decoded frame.
    fn cell(&self, pts_ms: u64, bgra: &[u8]) -> FilmstripFrame {
        let (w, h) = self.cell_size;
        FilmstripFrame { time_ms: pts_ms, width: w, height: h, bgra: downscale_bgra(bgra, self.width, self.height, w, h) }
    }

    fn take_batch(&mut self) -> Option<Vec<DecodedFrame>> {
        (!self.batch.is_empty()).then(|| std::mem::take(&mut self.batch))
    }

    /// The filmstrip, padded with its last cell so the strip always renders its full width.
    fn finish(mut self) -> Vec<FilmstripFrame> {
        while self.filmstrip.len() < self.cells.len() {
            let Some(last) = self.filmstrip.last() else { break };
            let cell = FilmstripFrame {
                time_ms: last.time_ms,
                width: last.width,
                height: last.height,
                bgra: last.bgra.clone(),
            };
            self.filmstrip.push(cell);
        }
        self.filmstrip
    }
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
    /// Decode a poster at playback resolution without opening an audio stream.
    ///
    /// # Errors
    /// Fails if the video cannot be opened or has no frames.
    pub fn poster(path: &Path) -> Result<(u64, DecodedFrame), String> {
        Self::poster_scaled(path, PLAYER_MAX_WIDTH)
    }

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
                if let Ok(Some((pts, bgra))) = video.preview_at(i64::MIN, width as usize, height as usize) {
                    return Ok((ms_of(probe.duration), DecodedFrame { width, height, pts_ms: ms_of(pts), bgra }));
                }
            }
        }
        let (mut video, probe) = open_bgra(path, max_width.clamp(2, PLAYER_MAX_WIDTH))?;
        let (width, height) = video.size();
        let frame = video.next()?.ok_or("No video frame")?;
        Ok((ms_of(probe.duration), DecodedFrame { width, height, pts_ms: ms_of(frame.pts), bgra: frame.bgra }))
    }

    /// # Errors
    /// Fails when the clip has no decodable video.
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_scaled(path, PLAYER_MAX_WIDTH)
    }

    /// Opens playback decoded at most `max_width` pixels wide, keeping the aspect ratio.
    ///
    /// The size is applied to the reader's RGB32 output type, so the video processor scales
    /// NV12 -> BGRA straight into a staging texture of that size: a caller showing the clip in a
    /// narrow surface (the player modal) pays only for the pixels it can display in the per-frame
    /// readback, the CPU row copy and the texture upload.
    ///
    /// # Errors
    /// Fails when the clip has no decodable video.
    pub fn open_scaled(path: &Path, max_width: u32) -> Result<Self, String> {
        let mf = Mf::init();
        let (video, probe) = open_bgra_hw(path, max_width.clamp(2, PLAYER_MAX_WIDTH))?;
        Ok(Self { video, audio: audio_reader(path), duration_ms: ms_of(probe.duration), _mf: mf })
    }

    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    #[must_use]
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// Jumps both streams to `ms`: the next video frame starts at the following keyframe.
    ///
    /// # Errors
    /// Fails when the decoder rejects the position.
    pub fn seek(&mut self, ms: u64) -> Result<(), String> {
        let t = ticks_of(ms);
        self.video.seek(t)?;
        if let Some(a) = &self.audio {
            unsafe { library::seek(a, t) }.map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Fast scrub seek: jump the video stream and decode just the first frame the decoder hands
    /// back (the keyframe at or before `ms`) instead of walking every frame up to `ms`.
    ///
    /// # Errors
    /// Fails when the decoder rejects the position or the frame.
    pub fn seek_preview(&mut self, ms: u64) -> Result<Option<DecodedFrame>, String> {
        self.video.seek(ticks_of(ms))?;
        self.read_video_frame()
    }

    /// Reuse the previous display allocation for the next decoded frame.
    pub fn recycle_frame(&mut self, bytes: Vec<u8>) {
        self.video.spare = bytes;
    }

    /// # Errors
    /// Fails when the video decoder stops with an error.
    pub fn read_video_frame(&mut self) -> Result<Option<DecodedFrame>, String> {
        let (w, h) = self.video.size();
        Ok(self.video.next()?.map(|frame| DecodedFrame {
            pts_ms: ms_of(frame.pts),
            width: w,
            height: h,
            bgra: frame.bgra,
        }))
    }

    /// Next decoded PCM chunk (48 kHz stereo interleaved `i16`), or `None` at end of stream.
    ///
    /// # Errors
    /// Fails when the audio decoder stops with an error.
    pub fn read_audio_chunk(&mut self) -> Result<Option<Vec<i16>>, String> {
        let Some(audio) = &self.audio else { return Ok(None) };
        Ok(read_pcm(audio)?.map(|chunk| chunk.samples))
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
    /// Sample time in the source clip.
    pts: i64,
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
        let mut audio = has_audio.then(|| audio_reader(src)).flatten();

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
        let mut audio = audio.take().map(|reader| Self::audio_feed(&writer, reader)).transpose()?;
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
        return Ok(Some(AudioPacket { pts, rel, sample, frames: first as usize..last as usize }));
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

/// One decoded PCM chunk: its sample time and 48 kHz stereo interleaved `i16` samples.
struct PcmChunk {
    pts: i64,
    samples: Vec<i16>,
}

fn read_pcm(r: &IMFSourceReader) -> Result<Option<PcmChunk>, String> {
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
        let samples = with_sample_bytes(&sample, |bytes| pcm_frames(bytes).to_vec())?;
        let Some(samples) = samples.filter(|p| !p.is_empty()) else { continue };
        return Ok(Some(PcmChunk { pts, samples }));
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "tests assert on fallible filesystem setup")]
mod tests {
    use super::*;

    #[test]
    fn preview_targets_merge_scrub_and_filmstrip_in_order() {
        let mut pass = Pass::new((2, 2), PreviewSpec::scrub(3, 2).with_filmstrip(1, 2), 600);
        for target in [100, 300, 500] {
            assert_eq!(pass.next_target(), Some(target));
            let _ = pass.push(target, vec![0; 16]);
        }
        assert_eq!(pass.next_target(), None);
        assert_eq!(pass.finish()[0].time_ms, 300);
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

}
