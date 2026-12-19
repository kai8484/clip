//! Clip gallery helpers: video detection, display names, file naming/validation, Recycle Bin
//! deletion, and reading duration/dimensions/codec plus an RGB8 cover thumbnail.
//!
//! Covers are decoded in one frame: CPU RGB32 `IMFSourceReader` first (~60 ms, reusing the
//! probe's reader), GPU RGB32 as a fallback, native-size CPU NV12 (bypassing the Video Processor
//! MFT) if both fail, and Windows Shell thumbnails last (handles codecs like HEVC without the
//! Media Foundation extension).

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use anyhow::{anyhow, Result};
use windows::core::{Interface, GUID, HSTRING, PROPVARIANT};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMF2DBuffer2, IMFDXGIDeviceManager, IMFMediaBuffer, IMFSample,
    IMFSourceReader, MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MF2DBuffer_LockFlags_Read, MFMediaType_Video, MFVideoFormat_NV12,
    MFVideoFormat_RGB32, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_PD_DURATION,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ANY_STREAM, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE,
};

use crate::mf::Mf;

pub const VIDEO_EXTS: [&str; 6] = ["mp4", "mov", "m4v", "mkv", "wmv", "avi"];

/// Characters disallowed by Windows in file or folder names.
pub const BAD_NAME: &str = "<>:\"/\\|?*";

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
const EOS: u32 = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;

/// Largest frame dimension accepted from a decoder (protects `to_rgb` allocations).
const MAX_DIM: u32 = 16_384;

/// A decoded cover frame: width, height and packed RGB8 pixels.
type Cover = (u32, u32, Vec<u8>);

/// One decoded video frame: presentation time, duration and the sample itself.
type Frame = (i64, i64, IMFSample);

/// Names Windows does not allow a file to be called, with or without an extension.
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

// --- Names and files -------------------------------------------------------------------

#[must_use]
pub fn is_video(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// `"clip_2026-11-15_23-38-30"` (or legacy `"Clippy_..."`) -> `"15/11 · 23:38:30"`.
#[must_use]
pub fn pretty_stem(stem: &str) -> String {
    if let Some(rest) = stem.strip_prefix("clip_").or_else(|| stem.strip_prefix("Clippy_")) {
        let mut it = rest.split(['_', '-']);
        let parts = [it.next(), it.next(), it.next(), it.next(), it.next(), it.next()];
        if let [Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s)] = parts {
            if [y, mo, d, h, mi, s]
                .iter()
                .all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
            {
                let mut out = format!("{d}/{mo} · {h}:{mi}:{s}");
                if let Some(first) = it.next() {
                    out.push_str(" (");
                    out.push_str(first);
                    for extra in it {
                        out.push(' ');
                        out.push_str(extra);
                    }
                    out.push(')');
                }
                return out;
            }
        }
    }
    stem.to_string()
}

#[must_use]
pub fn pretty_name(p: &Path) -> String {
    match p.file_stem() {
        Some(s) => pretty_stem(&s.to_string_lossy()),
        None => String::new(),
    }
}

/// Valid Windows folder name: non-empty, no trailing period, and no forbidden characters.
#[must_use]
pub fn folder_name_ok(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && !n.ends_with('.') && !n.chars().any(|c| BAD_NAME.contains(c) || c.is_control())
}

/// Valid Windows filename stem: passes `folder_name_ok` and rejects reserved DOS device names
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`9`, `LPT1`..`9`).
#[must_use]
pub fn filename_ok(name: &str) -> bool {
    let base = name.trim().split('.').next().unwrap_or("");
    folder_name_ok(name) && !RESERVED_NAMES.iter().any(|r| r.eq_ignore_ascii_case(base))
}

/// Renames a clip in place keeping its folder and extension.
///
/// # Errors
/// Fails when the clip has no parent folder, the name is invalid, or the rename fails.
pub fn rename_clip(from: &Path, new_name: &str) -> Result<PathBuf, String> {
    let parent = from.parent().ok_or_else(|| "Clip has no parent folder.".to_string())?;
    let ext = from.extension().and_then(|e| e.to_str()).unwrap_or("");
    let mut stem = new_name.trim();
    if !ext.is_empty() {
        if let Some((before, suffix)) = stem.rsplit_once('.') {
            if suffix.eq_ignore_ascii_case(ext) {
                stem = before.trim();
            }
        }
    }
    if !filename_ok(stem) {
        return Err("Enter a valid name without < > : \" / \\ | ? * or a trailing period.".into());
    }
    let file_name = if ext.is_empty() {
        stem.to_string()
    } else {
        format!("{stem}.{ext}")
    };
    let to = parent.join(&file_name);
    if to == from {
        return Ok(to);
    }
    let case_only = from
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(&file_name));
    if !case_only && to.exists() {
        return Err("A clip with that name already exists.".into());
    }
    retry(|| std::fs::rename(from, &to))
        .map_err(|e| format!("Couldn't rename clip (it may be open in another program): {e}"))?;
    Ok(to)
}

/// Retries `op` briefly in case a thumbnail reader still has the file handle open.
fn retry<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut left = 20;
    loop {
        match op() {
            Err(_) if left > 0 => {
                left -= 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

/// Sends a file or folder to the Recycle Bin (Windows prompts if the drive has no Recycle Bin).
///
/// # Errors
/// Fails when Windows refuses the delete, or the file is still there afterwards.
pub fn recycle(p: &Path) -> std::io::Result<()> {
    use windows::Win32::UI::Shell::{
        SHFileOperationW, SHFILEOPSTRUCTW, FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION,
        FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
    };
    let from: Vec<u16> = p.as_os_str().encode_wide().chain([0, 0]).collect();
    retry(|| {
        let mut op = SHFILEOPSTRUCTW {
            wFunc: FO_DELETE,
            pFrom: windows::core::PCWSTR(from.as_ptr()),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING).0 as u16,
            ..Default::default()
        };
        let r = unsafe { SHFileOperationW(&raw mut op) };
        if r == 0 && !op.fAnyOperationsAborted.as_bool() && !p.exists() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("couldn't send to Recycle Bin ({r})")))
        }
    })
}

// --- Media Foundation probe and cover ---------------------------------------------------

/// What is known about a file without decoding it.
pub(crate) struct Probe {
    pub(crate) duration: i64,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

pub(crate) fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

pub(crate) fn pack(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

/// How a decode reader is set up. A still wants every frame the moment it is decoded; the others
/// only care about the pixel format.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decode {
    /// Scaled RGB32 through the video processor, each frame emitted as soon as it has one.
    Still,
    /// Scaled RGB32 through the video processor, normally buffered.
    Scaled,
    /// NV12 in the decoder's own size, no video processor: the most permissive CPU path.
    Native,
}

impl Decode {
    fn video_processing(self) -> bool {
        self != Decode::Native
    }

    fn low_latency(self) -> bool {
        self == Decode::Still
    }
}

pub(crate) unsafe fn reader(
    path: &Path,
    decode: Decode,
    d3d: Option<&IMFDXGIDeviceManager>,
) -> Result<IMFSourceReader> {
    let mut a = None;
    unsafe { MFCreateAttributes(&raw mut a, 4) }?;
    let a = a.ok_or_else(|| anyhow!("no reader attributes"))?;
    let flags = [
        (MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, decode.video_processing()),
        (MF_LOW_LATENCY, decode.low_latency()),
    ];
    for (id, on) in flags {
        if on {
            unsafe { a.SetUINT32(&raw const id, 1) }?;
        }
    }
    if let Some(m) = d3d {
        unsafe { a.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, m) }?;
        unsafe { a.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1) }?;
    }
    Ok(unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &a) }?)
}

/// A device manager that is safe to move between threads: the D3D11 device behind it has
/// `ID3D11Multithread::SetMultithreadProtected` set, so decoders on any thread can share it.
struct SharedMgr {
    mgr: IMFDXGIDeviceManager,
    /// The device behind `mgr`, kept so callers can copy decoded textures into a staging texture.
    device: ID3D11Device,
}
unsafe impl Send for SharedMgr {}

/// One D3D11 device for every clip decode: creating one per clip costs ~10 ms and keeps a device
/// (and its VRAM) alive as long as the decoder that owns it.
static D3D_MANAGER: OnceLock<Mutex<Option<SharedMgr>>> = OnceLock::new();

fn d3d_slot() -> &'static Mutex<Option<SharedMgr>> {
    D3D_MANAGER.get_or_init(|| Mutex::new(None))
}

/// Shared GPU device manager, created on first use.
pub(crate) fn d3d_manager() -> Result<IMFDXGIDeviceManager> {
    with_d3d(|shared| shared.mgr.clone())
}

/// The D3D11 device behind `d3d_manager`, for callers that read decoded textures back themselves.
pub(crate) fn d3d_device() -> Result<ID3D11Device> {
    with_d3d(|shared| shared.device.clone())
}

/// Runs `f` on the shared device and manager, creating them on first use.
fn with_d3d<T>(f: impl FnOnce(&SharedMgr) -> T) -> Result<T> {
    let mut slot = d3d_slot().lock().unwrap_or_else(PoisonError::into_inner);
    if slot.is_none() {
        let (mgr, device) = unsafe { create_d3d_manager() }?;
        *slot = Some(SharedMgr { mgr, device });
    }
    Ok(f(slot.as_ref().expect("slot filled just above")))
}

/// Drops the cached device after a failed decode so a reset device or a driver restart recovers
/// instead of failing every later clip.
fn forget_d3d_manager() {
    *d3d_slot().lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Drops the cached decode device, e.g. while the gallery is hidden in the tray, so an idle app
/// holds no VRAM. Decoders still running keep their own reference and the next decode recreates
/// the device (~10 ms, once).
pub fn release_d3d_manager() {
    if let Some(slot) = D3D_MANAGER.get() {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// GPU device for Media Foundation: decode and scale without going through the CPU.
unsafe fn create_d3d_manager() -> Result<(IMFDXGIDeviceManager, ID3D11Device)> {
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&raw mut device),
            None,
            None,
        )
    }?;
    let device = device.ok_or_else(|| anyhow!("no D3D11"))?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    let (mut token, mut mgr) = (0u32, None);
    unsafe { MFCreateDXGIDeviceManager(&raw mut token, &raw mut mgr) }?;
    let mgr = mgr.ok_or_else(|| anyhow!("no DXGI device manager"))?;
    unsafe { mgr.ResetDevice(&device, token) }?;
    Ok((mgr, device))
}

pub(crate) unsafe fn seek(r: &IMFSourceReader, t: i64) -> Result<()> {
    unsafe { r.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(t.max(0))) }?;
    Ok(())
}

/// Metadata read through the probe reader, returned with that same open reader so the cover decode
/// does not open the file a second time.
pub(crate) fn probe(path: &Path) -> Result<(Probe, IMFSourceReader)> {
    probe_with_decode(path, Decode::Still)
}

pub(crate) fn probe_with_decode(path: &Path, decode: Decode) -> Result<(Probe, IMFSourceReader)> {
    let r = unsafe { reader(path, decode, None) }?;
    probe_reader(r)
}

/// Read metadata on the same source reader that will decode the video.
pub(crate) fn probe_reader(r: IMFSourceReader) -> Result<(Probe, IMFSourceReader)> {
    let duration = unsafe { r.GetPresentationAttribute(SOURCE, &MF_PD_DURATION) }
        .ok()
        .and_then(|p| u64::try_from(&p).ok())
        .unwrap_or(0)
        .cast_signed();
    let vt = unsafe { r.GetNativeMediaType(VIDEO, 0) }
        .map_err(|_| anyhow!("the file has no video"))?;
    let size = unsafe { vt.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
    let (width, height) = unpack(size);
    Ok((Probe { duration, width, height }, r))
}

/// Basic metadata and decoded cover thumbnail for the clips gallery.
pub struct ClipMedia {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub cover_rgb: Option<Cover>,
}

/// Reads duration, dimensions, and extracts an RGB8 cover thumbnail up to `max_w` px wide.
///
/// # Errors
/// Fails when the file cannot be opened or no decoder understands it.
pub fn probe_and_cover(p: &Path, max_w: u32) -> Result<ClipMedia, String> {
    let _mf = Mf::init();
    let (pr, r) = probe(p).map_err(|e| e.to_string())?;
    Ok(ClipMedia {
        duration_ms: (pr.duration.max(0) / 10_000) as u64,
        width: pr.width,
        height: pr.height,
        cover_rgb: decode_cover(p, &pr, max_w, r),
    })
}

/// Cover thumbnail: keyframe just before 1 s (or midpoint if shorter), decoded in one frame.
/// The CPU attempt reuses the probe reader, then the GPU path, then a plain NV12 CPU decode, then
/// the Windows Shell thumbnail. Every stage is tried in order; when all of them return `None` the
/// collected reasons are logged once to `clip.log`.
fn decode_cover(p: &Path, pr: &Probe, max_w: u32, r: IMFSourceReader) -> Option<Cover> {
    let (width, height) = fit(pr, max_w);
    let at = (pr.duration / 2).min(10_000_000);
    let mut why: Vec<String> = Vec::new();

    // Scaled RGB32 on the CPU, reusing the reader the probe already opened.
    let cpu = unsafe { Video::from_reader(r, width, height) }.and_then(|mut v| scaled_cover(&mut v, at));
    if let Some(cover) = stage(&mut why, "rgb32 cpu", cpu) {
        return Some(cover);
    }

    // Scaled RGB32 on the GPU: handles codecs the CPU scaler rejects. A failure means the shared
    // device is suspect, so the next clip recreates it.
    let gpu = Video::open_gpu(p, width, height).and_then(|mut v| scaled_cover(&mut v, at));
    let gpu = gpu.inspect_err(|_e| {
        forget_d3d_manager();
    });
    if let Some(cover) = stage(&mut why, "rgb32 gpu", gpu) {
        return Some(cover);
    }

    // NV12 at the decoder's native size with no video processor: the most permissive CPU path.
    let native = unsafe { reader(p, Decode::Native, None) }
        .and_then(|r| unsafe { Video::from_reader_nv12(r) })
        .and_then(|mut v| v.cover_nv12(at, max_w));
    if let Some(cover) = stage(&mut why, "nv12 cpu", native) {
        return Some(cover);
    }

    if let Some(cover) = shell_cover_image(p, max_w) { Some(cover) } else {
        why.push("shell: no thumbnail".to_string());
        crate::log::log(&format!("cover decode failed for {}: {}", p.display(), why.join("; ")));
        None
    }
}

/// Records why one cover-decode stage failed in `why`, and returns its cover if it produced one.
fn stage(why: &mut Vec<String>, label: &str, cover: Result<Option<Cover>>) -> Option<Cover> {
    match cover {
        Ok(Some(cover)) => Some(cover),
        Ok(None) => {
            why.push(format!("{label}: no frame"));
            None
        }
        Err(e) => {
            why.push(format!("{label}: {e}"));
            None
        }
    }
}

/// Frame at or before `t`, retried from the start of the file when the seek lands past the last
/// decodable frame.
fn scaled_cover(v: &mut Video, t: i64) -> Result<Option<Cover>> {
    if let Some(c) = v.key_frame_before(t)? {
        return Ok(Some(c));
    }
    if t > 0 {
        return v.key_frame_before(0);
    }
    Ok(None)
}

fn fit(p: &Probe, w: u32) -> (u32, u32) {
    let w = w.min(p.width.max(2)) & !1;
    let h = ((w as u64 * p.height as u64 / p.width.max(1) as u64) as u32).max(2) & !1;
    (w, h)
}

pub(crate) struct Video {
    r: IMFSourceReader,
    w: u32,
    h: u32,
    stride: i32,
    /// `true` when the output type is NV12 planes rather than packed RGB32.
    nv12: bool,
}

impl Video {
    /// GPU decoder on the shared device manager, emitting each frame as soon as it has one: that
    /// saves ~20 ms per seek.
    fn open_gpu(path: &Path, w: u32, h: u32) -> Result<Video> {
        let mgr = d3d_manager()?;
        let r = unsafe { reader(path, Decode::Still, Some(&mgr)) }?;
        unsafe { Self::from_reader(r, w, h) }
    }

    /// Switches an already open reader to RGB32 output at `w`x`h`.
    unsafe fn from_reader(r: IMFSourceReader, w: u32, h: u32) -> Result<Video> {
        unsafe {
            r.SetStreamSelection(MF_SOURCE_READER_ANY_STREAM.0 as u32, false)?;
            r.SetStreamSelection(VIDEO, true)?;
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
            r.SetCurrentMediaType(VIDEO, None, &t).map_err(|_| decode_error())?;
        }
        let cur = unsafe { r.GetCurrentMediaType(VIDEO) }?;
        let stride = unsafe { cur.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map_or((w * 4).cast_signed(), u32::cast_signed);
        Ok(Video { r, w, h, stride, nv12: false })
    }

    /// Switches an already open reader to NV12 at the decoder's native size. No video processor and
    /// no frame-size request, so this works on codecs where the scaled RGB32 path fails.
    pub(crate) unsafe fn from_reader_nv12(r: IMFSourceReader) -> Result<Video> {
        unsafe {
            r.SetStreamSelection(MF_SOURCE_READER_ANY_STREAM.0 as u32, false)?;
            r.SetStreamSelection(VIDEO, true)?;
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            r.SetCurrentMediaType(VIDEO, None, &t).map_err(|_| decode_error())?;
        }
        let cur = unsafe { r.GetCurrentMediaType(VIDEO) }?;
        let (w, h) = unpack(unsafe { cur.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0));
        checked_dim(w, h)?;
        let stride = unsafe { cur.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map_or(w.cast_signed(), u32::cast_signed);
        Ok(Video { r, w, h, stride, nv12: true })
    }

    /// Re-reads the frame size and stride after a mid-stream format change.
    fn refresh_type(&mut self) -> Result<()> {
        let cur = unsafe { self.r.GetCurrentMediaType(VIDEO) }?;
        let size = unsafe { cur.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(pack(self.w, self.h));
        let (w, h) = ((size >> 32) as u32, size as u32);
        checked_dim(w, h)?;
        // A format change may also swap the pixel layout; reject anything we did not ask for.
        if let Ok(sub) = unsafe { cur.GetGUID(&MF_MT_SUBTYPE) } {
            let want = if self.nv12 { MFVideoFormat_NV12 } else { MFVideoFormat_RGB32 };
            if sub != want {
                return Err(anyhow!("decoder switched to an unexpected video subtype"));
            }
        }
        self.w = w;
        self.h = h;
        let fallback = if self.nv12 { w.cast_signed() } else { (w * 4).cast_signed() };
        self.stride = unsafe { cur.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.map_or(fallback, u32::cast_signed);
        Ok(())
    }

    /// Next decoded frame `(pts, duration, sample)`, or `None` at EOS.
    fn next(&mut self) -> Result<Option<Frame>> {
        loop {
            let (mut flags, mut ts, mut s) = (0u32, 0i64, None);
            unsafe { self.r.ReadSample(VIDEO, 0, None, Some(&raw mut flags), Some(&raw mut ts), Some(&raw mut s)) }?;
            // A decoder can switch output format mid-stream; refresh the geometry before use.
            if flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                self.refresh_type()?;
            }
            if let Some(s) = s {
                let d = unsafe { s.GetSampleDuration() }.unwrap_or(166_666);
                return Ok(Some((ts, d, s)));
            }
            if flags & EOS != 0 {
                return Ok(None);
            }
        }
    }

    /// Converts a decoded RGB32 sample into packed RGB8 pixels (3 bytes per pixel).
    fn to_rgb(&self, s: &IMFSample) -> Result<Cover> {
        let (width, height) = checked_dim(self.w, self.h)?;
        // The decoder always hands back RGB32 (4 bytes per pixel); only the output is packed RGB.
        let (row, out_row) = (width * 4, width * 3);
        let mut rgb = vec![0u8; height * out_row];
        let b = unsafe { s.ConvertToContiguousBuffer() }?;
        if let Some(copied) = unsafe { copy_via_buffer2(&b, row, height, out_row, &mut rgb) } {
            copied?;
        } else if let Locked2d::FallBack(pitch) =
            unsafe { copy_via_lock2d(&b, row, height, out_row, &mut rgb) }?
        {
            // `Lock` does report the buffer start, bottom-up rows included.
            let stride = pitch.unwrap_or(self.stride);
            let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
            unsafe { b.Lock(&raw mut ptr, None, Some(&raw mut len)) }?;
            let copied = check_contiguous(ptr, stride, len as usize, row, height)
                .map(|base| unsafe { copy_rgb32(base, stride, row, height, out_row, &mut rgb) });
            let unlock = unsafe { b.Unlock() };
            copied.and_then(|()| unlock.map_err(anyhow::Error::from))?;
        }
        Ok((self.w, self.h, rgb))
    }

    /// Decodes the keyframe at or before `t` in a single frame read.
    fn key_frame_before(&mut self, t: i64) -> Result<Option<Cover>> {
        unsafe { seek(&self.r, t) }?;
        self.next()?.map(|(_, _, s)| self.to_rgb(&s)).transpose()
    }

    /// Native-size NV12 frame at (or before) `t`, downscaled to `max_w`.
    fn cover_nv12(&mut self, t: i64, max_w: u32) -> Result<Option<Cover>> {
        let mut frame = {
            unsafe { seek(&self.r, t) }?;
            self.next()?
        };
        // A seek past the last sample returns EOS; the first frame is always decodable.
        if frame.is_none() && t > 0 {
            unsafe { seek(&self.r, 0) }?;
            frame = self.next()?;
        }
        let Some((_, _, s)) = frame else { return Ok(None) };
        let (w, h, rgb) = self.to_rgb_nv12(&s)?;
        Ok(Some(downscale_rgb(&rgb, w as usize, h as usize, max_w)))
    }

    /// Converts a decoded NV12 sample into packed RGB8.
    fn to_rgb_nv12(&self, s: &IMFSample) -> Result<Cover> {
        let rgb = self.with_nv12(s, nv12_to_rgb)?;
        Ok((self.w, self.h, rgb))
    }

    /// Walk compressed frames sequentially, scaling only the requested samples.
    pub(crate) fn preview_at(&mut self, target: i64, w: usize, h: usize) -> Result<Option<(i64, Vec<u8>)>> {
        while let Some((pts, _, sample)) = self.next()? {
            if pts < target {
                continue;
            }
            let pixels = self.with_nv12(&sample, |y, uv, sw, sh, stride| {
                let mut out = Vec::with_capacity(w * h * 4);
                for row in 0..h {
                    let sy = row * sh / h;
                    for col in 0..w {
                        let sx = col * sw / w;
                        let i = sy / 2 * stride + (sx & !1);
                        let [r, g, b] = yuv_to_rgb(y[sy * stride + sx], uv[i], uv[i + 1]);
                        out.extend_from_slice(&[b, g, r, 255]);
                    }
                }
                Ok(out)
            })?;
            return Ok(Some((pts, pixels)));
        }
        Ok(None)
    }

    fn with_nv12<T>(&self, s: &IMFSample, convert: impl FnOnce(&[u8], &[u8], usize, usize, usize) -> Result<T>) -> Result<T> {
        let (width, height) = checked_dim(self.w, self.h)?;
        // A bottom-up NV12 buffer would silently flip the image, so reject it instead.
        if self.stride <= 0 {
            return Err(anyhow!("decoder returned non-positive NV12 stride ({})", self.stride));
        }
        let stride = self.stride as usize;
        // Chroma rows hold ceil(width / 2) pairs, so an odd width needs a padded last pair.
        let uv_stride = width.div_ceil(2) * 2;
        if stride < uv_stride {
            return Err(anyhow!("decoder returned an invalid NV12 stride ({stride} < {uv_stride})"));
        }
        // NV12 stores `height` luma rows then `height / 2` interleaved chroma rows, one stride each.
        let need = stride
            .checked_mul(height)
            .and_then(|luma| {
                stride
                    .checked_mul(height.div_ceil(2))
                    .and_then(|chroma| luma.checked_add(chroma))
            })
            .ok_or_else(|| anyhow!("video frame size overflow"))?;
        let b = unsafe { s.ConvertToContiguousBuffer() }?;
        let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
        unsafe { b.Lock(&raw mut p, None, Some(&raw mut len)) }?;
        let converted = if p.is_null() || need > len as usize {
            Err(anyhow!("decoded NV12 frame is shorter than its dimensions ({len} < {need})"))
        } else {
            // Safe: `need` bytes are locked above and cover both planes.
            unsafe {
                let luma = std::slice::from_raw_parts(p, stride * height);
                let chroma = std::slice::from_raw_parts(p.add(stride * height), need - stride * height);
                convert(luma, chroma, width, height, stride)
            }
        };
        let unlock = unsafe { b.Unlock() };
        converted.and_then(|rgb| unlock.map_err(anyhow::Error::from).map(|()| rgb))
    }
}

/// Decode failure every pixel-format switch shares: the user has to install the codec.
fn decode_error() -> anyhow::Error {
    anyhow!("Windows can't decode this video. If it's HEVC, install \"HEVC Video Extensions\" from Microsoft Store.")
}

/// Validated frame geometry, in pixels.
fn checked_dim(w: u32, h: u32) -> Result<(usize, usize)> {
    let (w, h) = (w as usize, h as usize);
    if w == 0 || h == 0 || w > MAX_DIM as usize || h > MAX_DIM as usize {
        return Err(anyhow!("invalid video frame size {w}x{h}"));
    }
    Ok((w, h))
}

/// Copies `h` rows of RGB32 pixels into packed RGB8. `pitch` may be negative for bottom-up buffers.
unsafe fn copy_rgb32(
    base: *const u8,
    pitch: i32,
    row: usize,
    h: usize,
    out_row: usize,
    out: &mut [u8],
) {
    for y in 0..h {
        let offset = isize::try_from(y).unwrap_or(0) * isize::try_from(pitch).unwrap_or(0);
        let src = unsafe { std::slice::from_raw_parts(base.offset(offset), row) };
        for (dst, px) in out[y * out_row..(y + 1) * out_row]
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<4>().0)
        {
            *dst = [px[2], px[1], px[0]];
        }
    }
}

/// Where a locked 2D buffer left the pixel copy.
enum Locked2d {
    /// The pixels are in the caller's buffer.
    Copied,
    /// The buffer start is unknown here, so the caller has to use `Lock`; a bottom-up (negative)
    /// pitch is passed back for it.
    FallBack(Option<i32>),
}

/// Copies through `IMF2DBuffer2`, which reports the real buffer start, so row 0 can be verified
/// exactly. `None` when the decoder does not implement it (some return `E_NOTIMPL`).
unsafe fn copy_via_buffer2(
    b: &IMFMediaBuffer,
    row: usize,
    h: usize,
    out_row: usize,
    out: &mut [u8],
) -> Option<Result<()>> {
    let b2 = b.cast::<IMF2DBuffer2>().ok()?;
    let (mut p, mut pitch, mut start, mut len) =
        (std::ptr::null_mut(), 0i32, std::ptr::null_mut(), 0u32);
    let locked = unsafe { b2.Lock2DSize(MF2DBuffer_LockFlags_Read, &raw mut p, &raw mut pitch, &raw mut start, &raw mut len) };
    if locked.is_err() {
        return None;
    }
    let copied = check_rows(p, pitch, start, len as usize, row, h)
        .map(|()| unsafe { copy_rgb32(p, pitch, row, h, out_row, out) });
    let unlock = unsafe { b2.Unlock2D() };
    Some(copied.and_then(|()| unlock.map_err(anyhow::Error::from)))
}

/// Copies through `IMF2DBuffer::Lock2D`, which reports only row 0, so a bottom-up (negative) pitch
/// cannot be validated against the buffer length and falls back to `Lock`.
unsafe fn copy_via_lock2d(
    b: &IMFMediaBuffer,
    row: usize,
    h: usize,
    out_row: usize,
    out: &mut [u8],
) -> Result<Locked2d> {
    let Ok(b2) = b.cast::<IMF2DBuffer>() else {
        return Ok(Locked2d::FallBack(None));
    };
    let (mut p, mut pitch) = (std::ptr::null_mut(), 0i32);
    if unsafe { b2.Lock2D(&raw mut p, &raw mut pitch) }.is_err() {
        return Ok(Locked2d::FallBack(None));
    }
    if pitch <= 0 {
        let _ = unsafe { b2.Unlock2D() };
        return Ok(Locked2d::FallBack(Some(pitch)));
    }
    let len = unsafe { b.GetCurrentLength() }
        .ok()
        .filter(|&n| n > 0)
        .or_else(|| unsafe { b.GetMaxLength() }.ok())
        .unwrap_or(0) as usize;
    let copied = check_lock2d(!p.is_null(), pitch, len, row, h)
        .map(|()| unsafe { copy_rgb32(p, pitch, row, h, out_row, out) });
    let unlock = unsafe { b2.Unlock2D() };
    copied.and_then(|()| unlock.map_err(anyhow::Error::from))?;
    Ok(Locked2d::Copied)
}

/// BT.709 limited-range NV12 planes (both `stride` bytes per row) to packed RGB8.
/// `uv` interleaves Cb then Cr for each 2x2 luma block.
fn nv12_to_rgb(y: &[u8], uv: &[u8], w: usize, h: usize, stride: usize) -> Result<Vec<u8>> {
    let out_len = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| anyhow!("video frame size overflow"))?;
    let mut rgb = vec![0u8; out_len];
    let uv_row_w = w.div_ceil(2) * 2;
    // Padded or truncated planes only reach the bounds-checked path below.
    let fast_bounds = w <= stride
        && h.checked_mul(stride).is_some_and(|n| y.len() >= n)
        && h.div_ceil(2).checked_mul(stride).is_some_and(|n| uv.len() >= n)
        && uv_row_w <= stride;
    for row in 0..h {
        let y0 = row * stride;
        let uv0 = (row / 2) * stride;
        let out_row = &mut rgb[row * w * 3..(row + 1) * w * 3];
        for (x, dst) in out_row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let uv_i = x & !1;
            let px = if fast_bounds {
                (y[y0 + x], uv[uv0 + uv_i], uv[uv0 + uv_i + 1])
            } else {
                match (y.get(y0 + x), uv.get(uv0 + uv_i), uv.get(uv0 + uv_i + 1)) {
                    (Some(&luma), Some(&cb), Some(&cr)) => (luma, cb, cr),
                    _ => (16, 128, 128),
                }
            };
            *dst = yuv_to_rgb(px.0, px.1, px.2);
        }
    }
    Ok(rgb)
}

/// BT.709 limited-range luma/chroma to RGB.
#[inline]
fn yuv_to_rgb(luma: u8, cb: u8, cr: u8) -> [u8; 3] {
    let luma = 298 * (i32::from(luma) - 16).max(0) + 128;
    let (cb, cr) = (i32::from(cb) - 128, i32::from(cr) - 128);
    [
        ((luma + 459 * cr) >> 8).clamp(0, 255) as u8,
        ((luma - 55 * cb - 136 * cr) >> 8).clamp(0, 255) as u8,
        ((luma + 541 * cb) >> 8).clamp(0, 255) as u8,
    ]
}

/// Box-filter downscale of packed RGB8 pixels to `max_w` wide (unchanged when already narrow).
fn downscale_rgb(src: &[u8], src_w: usize, src_h: usize, max_w: u32) -> Cover {
    if src_w == 0 || src_h == 0 {
        return (0, 0, Vec::new());
    }
    let Some(src_len) = src_w.checked_mul(src_h).and_then(|n| n.checked_mul(3)) else {
        return (0, 0, Vec::new());
    };
    if src.len() < src_len {
        return (0, 0, Vec::new());
    }
    let src = &src[..src_len];
    let target_w = max_w as usize;
    if src_w <= target_w {
        return (src_w as u32, src_h as u32, src.to_vec());
    }
    let dst_w = target_w.max(2).min(src_w);
    let dst_h = (dst_w * src_h / src_w).max(2).min(src_h);
    let dw = dst_w;
    let dh = dst_h;
    let Some(cap) = dw.checked_mul(dh).and_then(|n| n.checked_mul(3)) else {
        return (0, 0, Vec::new());
    };
    let mut rgb = vec![0u8; cap];
    let row_bytes = src_w * 3;
    for (row, dst_row) in rgb.chunks_mut(dw * 3).enumerate() {
        let y0 = row * src_h / dh;
        let y1 = ((row + 1) * src_h / dh).max(y0 + 1).min(src_h);
        for (col, dst) in dst_row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let x0 = col * src_w / dw;
            let x1 = ((col + 1) * src_w / dw).max(x0 + 1).min(src_w);
            let (mut sum_r, mut sum_g, mut sum_b) = (0u32, 0u32, 0u32);
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            for sy in y0..y1 {
                let slice = &src[sy * row_bytes + x0 * 3..sy * row_bytes + x1 * 3];
                for px in slice.as_chunks::<3>().0 {
                    sum_r += u32::from(px[0]);
                    sum_g += u32::from(px[1]);
                    sum_b += u32::from(px[2]);
                }
            }
            *dst = [(sum_r / n) as u8, (sum_g / n) as u8, (sum_b / n) as u8];
        }
    }
    (dw as u32, dh as u32, rgb)
}

/// Fails unless `h` rows of `row` bytes at `pitch` fit inside the `len` bytes starting at the
/// buffer start. Returns the distance between the first and last row.
fn rows_fit(pitch: i32, len: usize, row: usize, h: usize) -> Result<usize> {
    let stride = pitch.unsigned_abs() as usize;
    if pitch == 0 || row == 0 || h == 0 {
        return Err(anyhow!("decoder returned an invalid RGB32 pitch"));
    }
    if stride < row {
        return Err(anyhow!("decoder returned an invalid RGB32 pitch ({pitch} < {row})"));
    }
    let dist = (h - 1)
        .checked_mul(stride)
        .ok_or_else(|| anyhow!("video frame dimensions overflow"))?;
    let span = dist
        .checked_add(row)
        .ok_or_else(|| anyhow!("video frame dimensions overflow"))?;
    if span > len {
        return Err(anyhow!("decoded frame is shorter than its dimensions ({len} < {span})"));
    }
    Ok(dist)
}

/// Validates that `h` rows of `row` bytes at signed `pitch`, starting at `p`, stay inside the
/// locked region `[start, start + len)`.
fn check_rows(p: *const u8, pitch: i32, start: *const u8, len: usize, row: usize, h: usize) -> Result<()> {
    if p.is_null() || start.is_null() {
        return Err(anyhow!("decoder returned an invalid 2D buffer"));
    }
    let dist = rows_fit(pitch, len, row, h)?;
    let (p, start) = (p as usize, start as usize);
    let offset = p
        .checked_sub(start)
        .ok_or_else(|| anyhow!("2D buffer pointer precedes its start"))?;
    // Positive pitch walks forward from `p`; negative pitch walks backward, but each row still
    // reads forward from `p`.
    let fits = if pitch > 0 {
        offset.checked_add(dist).and_then(|v| v.checked_add(row)).is_some_and(|end| end <= len)
    } else {
        offset >= dist && offset.checked_add(row).is_some_and(|v| v <= len)
    };
    if fits {
        Ok(())
    } else {
        Err(anyhow!("decoded frame is shorter than its dimensions"))
    }
}

/// Validates `h` rows of `row` bytes at a positive `pitch` inside a locked region of `len` bytes
/// when the buffer start is unknown (`IMF2DBuffer::Lock2D` only returns row 0). A bottom-up buffer
/// reports a negative pitch and points `p` at its last row, so `p - start >= dist` cannot be
/// checked here; such callers must use `Lock`, which does return the buffer start.
fn check_lock2d(p_non_null: bool, pitch: i32, len: usize, row: usize, h: usize) -> Result<()> {
    if !p_non_null || pitch <= 0 {
        return Err(anyhow!("decoder returned an invalid 2D buffer"));
    }
    rows_fit(pitch, len, row, h).map(|_| ())
}

/// Validates a plain contiguous RGB32 buffer and returns the pointer of row 0.
pub(crate) fn check_contiguous(p: *const u8, stride: i32, len: usize, row: usize, h: usize) -> Result<*const u8> {
    if p.is_null() {
        return Err(anyhow!("decoder returned an invalid RGB32 stride"));
    }
    let dist = rows_fit(stride, len, row, h)?;
    // Bottom-up buffers store the last row first, so start `dist` bytes into the buffer.
    Ok(if stride < 0 { unsafe { p.add(dist) } } else { p })
}

/// Windows Shell thumbnail fallback: works for codecs Media Foundation cannot open.
fn shell_cover_image(p: &Path, max_w: u32) -> Option<Cover> {
    let path = p.to_path_buf();
    std::thread::spawn(move || shell_thumbnail(&path, max_w))
        .join()
        .ok()
        .flatten()
}

/// Shell thumbnail decode, on a thread that owns its own COM apartment.
fn shell_thumbnail(path: &Path, max_w: u32) -> Option<Cover> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::DeleteObject;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK,
        SIIGBF_THUMBNAILONLY,
    };

    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let res = (|| -> Option<Cover> {
        let factory: IShellItemImageFactory =
            unsafe { SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None) }.ok()?;
        let req_h = i32::try_from(max_w as u64 * 9 / 16).unwrap_or(1).max(1);
        let hbmp = unsafe {
            factory.GetImage(
                SIZE { cx: max_w.cast_signed(), cy: req_h },
                SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK,
            )
        }
        .ok()?;
        let rgb = bitmap_rgb(hbmp, max_w);
        unsafe { _ = DeleteObject(hbmp) };
        rgb
    })();
    if com {
        unsafe { CoUninitialize() };
    }
    res
}

/// Reads a Shell thumbnail bitmap as packed RGB8, already downscaled to `max_w` wide.
fn bitmap_rgb(hbmp: windows::Win32::Graphics::Gdi::HBITMAP, max_w: u32) -> Option<Cover> {
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };

    let mut bm = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            hbmp,
            i32::try_from(std::mem::size_of::<BITMAP>()).unwrap_or(0),
            Some((&raw mut bm).cast()),
        )
    };
    if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
        return None;
    }
    let (sw, sh) = (bm.bmWidth as usize, bm.bmHeight as usize);
    let mut bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: bm.bmWidth,
            biHeight: -bm.bmHeight,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bgra = vec![0u8; sw * sh * 4];
    let hdc = unsafe { CreateCompatibleDC(None) };
    let lines = unsafe {
        GetDIBits(hdc, hbmp, 0, sh as u32, Some(bgra.as_mut_ptr().cast()), &raw mut bi, DIB_RGB_COLORS)
    };
    unsafe { _ = DeleteDC(hdc) };
    if lines <= 0 {
        return None;
    }

    // BGRA -> packed RGB, then the shared box-filter downscale.
    let mut rgb = Vec::with_capacity(sw * sh * 3);
    for px in bgra.as_chunks::<4>().0 {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    Some(downscale_rgb(&rgb, sw, sh, max_w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_video_extensions_case_insensitively() {
        assert!(is_video(Path::new("clip.mp4")));
        assert!(is_video(Path::new("CLIP.MKV")));
        assert!(is_video(Path::new("a.b.avi")));
        assert!(!is_video(Path::new("clip.txt")));
        assert!(!is_video(Path::new("mp4")));
        assert!(!is_video(Path::new("clip.tmp")));
    }

    #[test]
    fn formats_recorder_names() {
        assert_eq!(pretty_name(Path::new("clip_2026-11-15_23-38-30.mp4")), "15/11 · 23:38:30");
        assert_eq!(pretty_name(Path::new("Clippy_2026-11-15_23-38-30_2.mp4")), "15/11 · 23:38:30 (2)");
        assert_eq!(pretty_name(Path::new("clip_2026-11-15.mp4")), "clip_2026-11-15");
        assert_eq!(pretty_name(Path::new("my clip.mp4")), "my clip");
    }

    #[test]
    fn validates_folder_names() {
        assert!(folder_name_ok("clips"));
        assert!(folder_name_ok("  clips  "));
        assert!(!folder_name_ok(""));
        assert!(!folder_name_ok("   "));
        assert!(!folder_name_ok("clips."));
        assert!(!folder_name_ok("a/b"));
        assert!(!folder_name_ok("a:b"));
    }

    #[test]
    fn validates_file_names() {
        assert!(filename_ok("highlight"));
        assert!(filename_ok("highlight.v2"));
        assert!(!filename_ok("CON"));
        assert!(!filename_ok("nul.mp4"));
        assert!(!filename_ok("lpt9."));
        assert!(!filename_ok("bad?name"));
    }

    #[test]
    #[ignore = "micro-benchmark"]
    fn perf_bench_probe_and_cover() {
        let sample = Path::new(r"Z:\other shit\Downloads\clip\clips\clip_2026-11-26_18-18-01.mp4");
        if !sample.is_file() {
            println!("BENCH library: skipped (sample clip missing)");
            return;
        }
        let t0 = std::time::Instant::now();
        let mut cover_bytes = 0usize;
        for _ in 0..3 {
            let Ok(m) = probe_and_cover(sample, 480) else {
                println!("BENCH library: skipped (probe failed)");
                return;
            };
            cover_bytes = m.cover_rgb.map_or(0, |(_, _, v)| v.len());
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("BENCH library: probe_and_cover_3x={ms:.3}ms ({:.2}ms/clip) cover_raw={cover_bytes}B", ms / 3.0);
    }

    #[test]
    fn validates_lock2d_pitch_and_bounds() {
        // 4x2 RGB32 frame: 16-byte rows.
        assert!(check_lock2d(true, 16, 32, 16, 2).is_ok());
        // `Lock2D` only returns row 0, so a bottom-up (negative) pitch cannot be validated against
        // the buffer length and must be rejected; callers then fall back to `Lock`.
        assert!(check_lock2d(true, -16, 32, 16, 2).is_err());
        assert!(check_lock2d(true, 0, 64, 16, 2).is_err());
        // A buffer shorter than both rows is rejected.
        assert!(check_lock2d(true, 16, 31, 16, 2).is_err());
        // Pitch smaller than one row.
        assert!(check_lock2d(true, 8, 64, 16, 2).is_err());
        // Null row-0 pointer or an empty buffer.
        assert!(check_lock2d(false, 16, 64, 16, 2).is_err());
        assert!(check_lock2d(true, 16, 0, 16, 2).is_err());
        // A single row needs one row of bytes.
        assert!(check_lock2d(true, 16, 16, 16, 1).is_ok());
        assert!(check_lock2d(true, 16, 15, 16, 1).is_err());
    }

    /// NV12 to packed RGB for one test frame, empty when the conversion is rejected.
    fn rgb(y: &[u8], uv: &[u8], w: usize, h: usize, stride: usize) -> Vec<u8> {
        nv12_to_rgb(y, uv, w, h, stride).unwrap_or_default()
    }

    #[test]
    fn converts_nv12_to_rgb() {
        // 4x4 NV12: limited-range luma with neutral chroma.
        let grey = rgb(&[126u8; 16], &[128u8; 8], 4, 4, 4);
        assert_eq!(grey.len(), 4 * 4 * 3);
        assert!(grey.chunks(3).all(|p| p == [128, 128, 128]), "{grey:?}");

        let black = rgb(&[16u8; 16], &[128u8; 8], 4, 4, 4);
        assert!(black.chunks(3).all(|p| p == [0, 0, 0]));
        let white = rgb(&[235u8; 16], &[128u8; 8], 4, 4, 4);
        assert!(white.chunks(3).all(|p| p == [255, 255, 255]));

        // Non-neutral chroma: Cb first, Cr second. Saturated red (Y=81, Cb=90, Cr=240).
        let red = rgb(&[81u8; 16], &[90u8, 240].repeat(4), 4, 4, 4);
        assert_eq!(red.chunks(3).next(), Some(&[255u8, 24, 0][..]), "{red:?}");
        // Saturated blue (Y=41, Cb=240, Cr=110): high blue, no red.
        let blue = rgb(&[41u8; 16], &[240u8, 110].repeat(4), 4, 4, 4);
        assert_eq!(blue.chunks(3).next(), Some(&[0u8, 15, 255][..]), "{blue:?}");

        // Odd width (3x2, stride 4): the last chroma pair is padded, never the next row's bytes.
        let y = [81u8, 81, 81, 0, 81, 81, 81, 0];
        let uv = [90u8, 240, 90, 240];
        let odd = rgb(&y, &uv, 3, 2, 4);
        assert_eq!(odd.len(), 3 * 2 * 3);
        assert!(odd.chunks(3).all(|p| p == [255, 24, 0]), "{odd:?}");

        // Padded rows (stride > width) are read row by row, skipping the padding.
        let y = [16u8, 16, 0, 0, 235, 235, 0, 0];
        let padded = rgb(&y, &[128u8; 4], 2, 2, 4);
        assert_eq!(&padded[..6], &[0, 0, 0, 0, 0, 0]);
        assert_eq!(&padded[6..], &[255, 255, 255, 255, 255, 255]);
    }

    #[test]
    fn downscales_packed_rgb() {
        let white = rgb(&[235u8; 16], &[128u8; 8], 4, 4, 4);
        // 4x4 -> 2x2 box filter keeps the flat colour and reports the new size.
        let (dw, dh, small) = downscale_rgb(&white, 4, 4, 2);
        assert_eq!((dw, dh), (2, 2));
        assert_eq!(small.len(), 2 * 2 * 3);
        assert!(small.chunks(3).all(|p| p == [255, 255, 255]));

        // A source no wider than the target is returned unchanged.
        let (sw, sh, same) = downscale_rgb(&white, 4, 4, 8);
        assert_eq!((sw, sh), (4, 4));
        assert_eq!(same, white);
        assert_eq!(downscale_rgb(&white, 0, 4, 2).0, 0);
    }

    #[test]
    fn renames_clip_keeping_extension() {
        let dir = std::env::temp_dir().join(format!("clip-library-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let from = dir.join("clip_2026-11-15_23-38-30.mp4");
        let _ = std::fs::write(&from, b"x");

        // A typed extension is stripped so it is never duplicated.
        let to = rename_clip(&from, "highlight.mp4").unwrap_or_default();
        assert_eq!(to, dir.join("highlight.mp4"));
        assert!(to.exists() && !from.exists());

        // Reserved names and existing targets are rejected.
        assert!(rename_clip(&to, "CON").is_err());
        let _ = std::fs::write(dir.join("taken.mp4"), b"y");
        assert!(rename_clip(&to, "taken").is_err());
        assert!(to.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
