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
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;

use crate::mf::Mf;

pub const VIDEO_EXTS: [&str; 6] = ["mp4", "mov", "m4v", "mkv", "wmv", "avi"];

/// Characters disallowed by Windows in file or folder names.
pub const BAD_NAME: &str = "<>:\"/\\|?*";

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
const EOS: u32 = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;

/// Largest frame dimension accepted from a decoder (protects `to_rgb` allocations).
const MAX_DIM: u32 = 16_384;

// --- Names and files -------------------------------------------------------------------

pub fn is_video(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// `"clip_2026-11-15_23-38-30"` (or legacy `"Clippy_..."`) -> `"15/11 · 23:38:30"`.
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

pub fn pretty_name(p: &Path) -> String {
    match p.file_stem() {
        Some(s) => pretty_stem(&s.to_string_lossy()),
        None => String::new(),
    }
}

/// Valid Windows folder name: non-empty, no trailing period, and no forbidden characters.
pub fn folder_name_ok(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && !n.ends_with('.') && !n.chars().any(|c| BAD_NAME.contains(c) || c.is_control())
}

/// Valid Windows filename stem: passes `folder_name_ok` and rejects reserved DOS device names
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`9`, `LPT1`..`9`).
pub fn filename_ok(name: &str) -> bool {
    if !folder_name_ok(name) {
        return false;
    }
    let trimmed = name.trim();
    let base = trimmed.split('.').next().unwrap_or(trimmed).to_ascii_uppercase();
    !matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Renames a clip in place keeping its folder and extension.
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
pub fn recycle(p: &Path) -> std::io::Result<()> {
    use windows::Win32::UI::Shell::*;
    let from: Vec<u16> = p.as_os_str().encode_wide().chain([0, 0]).collect();
    retry(|| {
        let mut op = SHFILEOPSTRUCTW {
            wFunc: FO_DELETE,
            pFrom: windows::core::PCWSTR(from.as_ptr()),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING).0 as u16,
            ..Default::default()
        };
        let r = unsafe { SHFileOperationW(&mut op) };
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
    subtype: GUID,
}

impl Probe {
    fn codec(&self) -> &'static str {
        if self.subtype == MFVideoFormat_H264 {
            "H.264"
        } else if self.subtype == MFVideoFormat_HEVC {
            "HEVC"
        } else {
            "other"
        }
    }
}

pub(crate) fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

pub(crate) fn pack(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

/// `low_latency`: the decoder outputs each frame as soon as it has it (for single frames).
pub(crate) unsafe fn reader(path: &Path, video_processing: bool, d3d: Option<&IMFDXGIDeviceManager>, low_latency: bool) -> Result<IMFSourceReader> {
    let mut a = None;
    MFCreateAttributes(&mut a, 4)?;
    let a = a.unwrap();
    if video_processing {
        a.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
    }
    if low_latency {
        a.SetUINT32(&MF_LOW_LATENCY, 1)?;
    }
    if let Some(m) = d3d {
        a.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, m)?;
        a.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
    }
    Ok(MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &a)?)
}

/// A device manager that is safe to move between threads: the D3D11 device behind it has
/// `ID3D11Multithread::SetMultithreadProtected` set, so decoders on any thread can share it.
struct SharedMgr(IMFDXGIDeviceManager);
unsafe impl Send for SharedMgr {}

/// One D3D11 device for every clip decode: creating one per clip costs ~10 ms and keeps a device
/// (and its VRAM) alive as long as the decoder that owns it.
static D3D_MANAGER: OnceLock<Mutex<Option<SharedMgr>>> = OnceLock::new();

fn d3d_slot() -> &'static Mutex<Option<SharedMgr>> {
    D3D_MANAGER.get_or_init(|| Mutex::new(None))
}

/// Shared GPU device manager, created on first use.
pub(crate) fn d3d_manager() -> Result<IMFDXGIDeviceManager> {
    let mut slot = d3d_slot().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(m) = slot.as_ref() {
        return Ok(m.0.clone());
    }
    let mgr = unsafe { create_d3d_manager() }?;
    *slot = Some(SharedMgr(mgr.clone()));
    Ok(mgr)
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
unsafe fn create_d3d_manager() -> Result<IMFDXGIDeviceManager> {
    let mut device = None;
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut device),
        None,
        None,
    )?;
    let device = device.ok_or_else(|| anyhow!("no D3D11"))?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        let _ = mt.SetMultithreadProtected(true);
    }
    let mut token = 0u32;
    let mut mgr = None;
    MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
    let mgr = mgr.unwrap();
    mgr.ResetDevice(&device, token)?;
    Ok(mgr)
}

pub(crate) unsafe fn seek(r: &IMFSourceReader, t: i64) -> Result<()> {
    r.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(t.max(0)))?;
    Ok(())
}

/// Metadata read through the probe reader, returned with that same open reader so the cover decode
/// does not open the file a second time.
pub(crate) fn probe(path: &Path) -> Result<(Probe, IMFSourceReader)> {
    unsafe {
        let r = reader(path, true, None, true)?;
        let duration = r
            .GetPresentationAttribute(SOURCE, &MF_PD_DURATION)
            .ok()
            .and_then(|p| u64::try_from(&p).ok())
            .unwrap_or(0) as i64;
        let vt = r.GetNativeMediaType(VIDEO, 0).map_err(|_| anyhow!("the file has no video"))?;
        let (width, height) = unpack(vt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
        let pr = Probe { duration, width, height, subtype: vt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default() };
        Ok((pr, r))
    }
}

/// Basic metadata and decoded cover thumbnail for the clips gallery.
pub struct ClipMedia {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub codec: &'static str,
    pub cover_rgb: Option<(u32, u32, Vec<u8>)>,
}

/// Reads duration, dimensions, codec, and extracts an RGB8 cover thumbnail up to `max_w` px wide.
pub fn probe_and_cover(p: &Path, max_w: u32) -> Result<ClipMedia, String> {
    let _mf = Mf::init();
    let (pr, r) = probe(p).map_err(|e| e.to_string())?;
    Ok(ClipMedia {
        duration_ms: (pr.duration.max(0) / 10_000) as u64,
        width: pr.width,
        height: pr.height,
        codec: pr.codec(),
        cover_rgb: decode_cover(p, &pr, max_w, r),
    })
}

/// Cover thumbnail: keyframe just before 1 s (or midpoint if shorter), decoded in one frame.
/// The CPU attempt reuses the probe reader, then the GPU path, then a plain NV12 CPU decode, then
/// the Windows Shell thumbnail. Every stage is tried in order; when all of them return `None` the
/// collected reasons are logged once to `clip.log`.
fn decode_cover(p: &Path, pr: &Probe, max_w: u32, r: IMFSourceReader) -> Option<(u32, u32, Vec<u8>)> {
    let (w, h) = fit(pr, max_w);
    let t = (pr.duration / 2).min(10_000_000);
    let mut why: Vec<String> = Vec::new();

    // Scaled RGB32 on the CPU, reusing the reader the probe already opened.
    match unsafe { Video::from_reader(r, w, h) } {
        Ok(mut v) => match scaled_cover(&mut v, t) {
            Ok(Some(c)) => return Some(c),
            Ok(None) => why.push("rgb32 cpu: no frame".to_string()),
            Err(e) => why.push(format!("rgb32 cpu: {e}")),
        },
        Err(e) => why.push(format!("rgb32 cpu open: {e}")),
    }

    // Scaled RGB32 on the GPU: handles codecs the CPU scaler rejects.
    match Video::open_gpu(p, w, h, true) {
        Ok(mut v) => match scaled_cover(&mut v, t) {
            Ok(Some(c)) => return Some(c),
            Ok(None) => why.push("rgb32 gpu: no frame".to_string()),
            Err(e) => {
                forget_d3d_manager();
                why.push(format!("rgb32 gpu: {e}"));
            }
        },
        Err(e) => {
            forget_d3d_manager();
            why.push(format!("rgb32 gpu open: {e}"));
        }
    }

    // NV12 at the decoder's native size with no video processor: the most permissive CPU path.
    let nv12 = unsafe { reader(p, false, None, false).and_then(|r| Video::from_reader_nv12(r)) };
    match nv12 {
        Ok(mut v) => match v.cover_nv12(t, max_w) {
            Ok(Some(c)) => return Some(c),
            Ok(None) => why.push("nv12 cpu: no frame".to_string()),
            Err(e) => why.push(format!("nv12 cpu: {e}")),
        },
        Err(e) => why.push(format!("nv12 cpu open: {e}")),
    }

    match shell_cover_image(p, max_w) {
        Some(c) => Some(c),
        None => {
            why.push("shell: no thumbnail".to_string());
            crate::log::log(&format!("cover decode failed for {}: {}", p.display(), why.join("; ")));
            None
        }
    }
}

/// Frame at or before `t`, retried from the start of the file when the seek lands past the last
/// decodable frame.
fn scaled_cover(v: &mut Video, t: i64) -> Result<Option<(u32, u32, Vec<u8>)>> {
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

struct Video {
    r: IMFSourceReader,
    w: u32,
    h: u32,
    stride: i32,
    /// `true` when the output type is NV12 planes rather than packed RGB32.
    nv12: bool,
}

impl Video {
    /// GPU decoder on the shared device manager. With `still` enabled, the decoder emits each frame
    /// immediately without buffering, saving ~20 ms per seek.
    fn open_gpu(path: &Path, w: u32, h: u32, still: bool) -> Result<Video> {
        unsafe {
            let mgr = d3d_manager()?;
            let r = reader(path, true, Some(&mgr), still)?;
            Self::from_reader(r, w, h)
        }
    }

    /// Switches an already open reader to RGB32 output at `w`x`h`.
    unsafe fn from_reader(r: IMFSourceReader, w: u32, h: u32) -> Result<Video> {
        r.SetStreamSelection(MF_SOURCE_READER_ANY_STREAM.0 as u32, false)?;
        r.SetStreamSelection(VIDEO, true)?;
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
        r.SetCurrentMediaType(VIDEO, None, &t).map_err(|_| {
            anyhow!("Windows can't decode this video. If it's HEVC, install \"HEVC Video Extensions\" from Microsoft Store.")
        })?;
        let cur = r.GetCurrentMediaType(VIDEO)?;
        let stride = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or((w * 4) as i32);
        Ok(Video { r, w, h, stride, nv12: false })
    }

    /// Switches an already open reader to NV12 at the decoder's native size. No video processor and
    /// no frame-size request, so this works on codecs where the scaled RGB32 path fails.
    unsafe fn from_reader_nv12(r: IMFSourceReader) -> Result<Video> {
        r.SetStreamSelection(MF_SOURCE_READER_ANY_STREAM.0 as u32, false)?;
        r.SetStreamSelection(VIDEO, true)?;
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        r.SetCurrentMediaType(VIDEO, None, &t).map_err(|_| {
            anyhow!("Windows can't decode this video. If it's HEVC, install \"HEVC Video Extensions\" from Microsoft Store.")
        })?;
        let cur = r.GetCurrentMediaType(VIDEO)?;
        let (w, h) = unpack(cur.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
        if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
            return Err(anyhow!("invalid video frame size {w}x{h}"));
        }
        let stride = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(w as i32);
        Ok(Video { r, w, h, stride, nv12: true })
    }

    /// Re-reads the frame size and stride after a mid-stream format change.
    fn refresh_type(&mut self) -> Result<()> {
        unsafe {
            let cur = self.r.GetCurrentMediaType(VIDEO)?;
            let size = cur.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(pack(self.w, self.h));
            let (w, h) = ((size >> 32) as u32, size as u32);
            if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
                return Err(anyhow!("invalid video frame size {w}x{h}"));
            }
            // A format change may also swap the pixel layout; reject anything we did not ask for.
            if let Ok(sub) = cur.GetGUID(&MF_MT_SUBTYPE) {
                let want = if self.nv12 { MFVideoFormat_NV12 } else { MFVideoFormat_RGB32 };
                if sub != want {
                    return Err(anyhow!("decoder switched to an unexpected video subtype"));
                }
            }
            self.w = w;
            self.h = h;
            let fallback = if self.nv12 { w as i32 } else { (w * 4) as i32 };
            self.stride = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(fallback);
        }
        Ok(())
    }

    /// Next decoded frame `(pts, duration, sample)`, or `None` at EOS.
    fn next(&mut self) -> Result<Option<(i64, i64, IMFSample)>> {
        unsafe {
            loop {
                let (mut flags, mut ts, mut s) = (0u32, 0i64, None);
                self.r.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut s))?;
                // A decoder can switch output format mid-stream; refresh the geometry before use.
                if flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                    self.refresh_type()?;
                }
                if let Some(s) = s {
                    let d = s.GetSampleDuration().unwrap_or(166_666);
                    return Ok(Some((ts, d, s)));
                }
                if flags & EOS != 0 {
                    return Ok(None);
                }
            }
        }
    }

    /// Converts a decoded RGB32 sample into packed RGB8 pixels (3 bytes per pixel).
    fn to_rgb(&self, s: &IMFSample) -> Result<(u32, u32, Vec<u8>)> {
        let (w, h) = (self.w as usize, self.h as usize);
        if w == 0 || h == 0 || w > MAX_DIM as usize || h > MAX_DIM as usize {
            return Err(anyhow!("invalid video frame size {w}x{h}"));
        }
        let count = w.checked_mul(h).ok_or_else(|| anyhow!("video frame size overflow"))?;
        // The decoder always hands back RGB32 (4 bytes per pixel); only the output is packed RGB.
        let out_len = count.checked_mul(3).ok_or_else(|| anyhow!("video frame size overflow"))?;
        let row = w.checked_mul(4).ok_or_else(|| anyhow!("video row size overflow"))?;
        let out_row = w.checked_mul(3).ok_or_else(|| anyhow!("video row size overflow"))?;
        let mut rgb = vec![0u8; out_len];
        unsafe {
            let b = s.ConvertToContiguousBuffer()?;
            // Copies `h` rows of RGB32 pixels; `pitch` may be negative for bottom-up buffers.
            let copy = |base: *const u8, pitch: i32, out: &mut [u8]| -> Result<()> {
                for y in 0..h {
                    let src = std::slice::from_raw_parts(base.offset(y as isize * pitch as isize), row);
                    for (d, s) in out[y * out_row..(y + 1) * out_row].as_chunks_mut::<3>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                    }
                }
                Ok(())
            };
            // `IMF2DBuffer2` reports the real buffer start, so row 0 can be verified exactly.
            if let Ok(b2) = b.cast::<IMF2DBuffer2>() {
                let (mut p, mut pitch, mut start, mut len) =
                    (std::ptr::null_mut(), 0i32, std::ptr::null_mut(), 0u32);
                // Some decoders expose `IMF2DBuffer2` but return `E_NOTIMPL`; keep falling back.
                if b2.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut p, &mut pitch, &mut start, &mut len).is_ok() {
                    let r = check_rows(p, pitch, start, len as usize, row, h).and_then(|_| copy(p, pitch, &mut rgb));
                    let unlock = b2.Unlock2D();
                    r?;
                    unlock?;
                    return Ok((self.w, self.h, rgb));
                }
            }
            // `Lock2D` hides the buffer start, so validate against the measured buffer length. A
            // negative pitch points `p` at the last row and cannot be validated that way, so it
            // falls through to `Lock`, which does return the buffer start.
            let mut fallback_stride = None;
            if let Ok(b2) = b.cast::<IMF2DBuffer>() {
                let mut p = std::ptr::null_mut();
                let mut pitch = 0i32;
                if b2.Lock2D(&mut p, &mut pitch).is_ok() {
                    if pitch > 0 {
                        let len = b
                            .GetCurrentLength()
                            .ok()
                            .filter(|&n| n > 0)
                            .or_else(|| b.GetMaxLength().ok())
                            .unwrap_or(0) as usize;
                        let r = check_lock2d(!p.is_null(), pitch, len, row, h).and_then(|_| copy(p, pitch, &mut rgb));
                        let unlock = b2.Unlock2D();
                        r?;
                        unlock?;
                        return Ok((self.w, self.h, rgb));
                    }
                    let _ = b2.Unlock2D();
                    fallback_stride = Some(pitch);
                }
            }
            let stride = fallback_stride.unwrap_or(self.stride);
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            b.Lock(&mut p, None, Some(&mut len))?;
            let r = check_contiguous(p, stride, len as usize, row, h)
                .and_then(|base| copy(base, stride, &mut rgb));
            let unlock = b.Unlock();
            r?;
            unlock?;
        }
        Ok((self.w, self.h, rgb))
    }

    /// Decodes the keyframe at or before `t` in a single frame read.
    fn key_frame_before(&mut self, t: i64) -> Result<Option<(u32, u32, Vec<u8>)>> {
        unsafe { seek(&self.r, t)? };
        self.next()?.map(|(_, _, s)| self.to_rgb(&s)).transpose()
    }

    /// Native-size NV12 frame at (or before) `t`, downscaled to `max_w`.
    fn cover_nv12(&mut self, t: i64, max_w: u32) -> Result<Option<(u32, u32, Vec<u8>)>> {
        let mut frame = {
            unsafe { seek(&self.r, t)? };
            self.next()?
        };
        // A seek past the last sample returns EOS; the first frame is always decodable.
        if frame.is_none() && t > 0 {
            unsafe { seek(&self.r, 0)? };
            frame = self.next()?;
        }
        let Some((_, _, s)) = frame else { return Ok(None) };
        let (w, h, rgb) = self.to_rgb_nv12(&s)?;
        Ok(Some(downscale_rgb(&rgb, w as usize, h as usize, max_w)))
    }

    /// Converts a decoded NV12 sample into packed RGB8.
    fn to_rgb_nv12(&self, s: &IMFSample) -> Result<(u32, u32, Vec<u8>)> {
        let (w, h) = (self.w as usize, self.h as usize);
        if w == 0 || h == 0 || w > MAX_DIM as usize || h > MAX_DIM as usize {
            return Err(anyhow!("invalid video frame size {w}x{h}"));
        }
        // A bottom-up NV12 buffer would silently flip the image, so reject it instead.
        if self.stride <= 0 {
            return Err(anyhow!("decoder returned non-positive NV12 stride ({})", self.stride));
        }
        let stride = self.stride as usize;
        // Chroma rows hold ceil(w / 2) pairs, so an odd width needs a padded last pair.
        let uv_stride = w.div_ceil(2) * 2;
        if stride < uv_stride {
            return Err(anyhow!("decoder returned an invalid NV12 stride ({stride} < {uv_stride})"));
        }
        // NV12 stores `h` luma rows followed by `h / 2` interleaved chroma rows, one stride each.
        let need = stride
            .checked_mul(h)
            .and_then(|y| stride.checked_mul(h.div_ceil(2)).and_then(|uv| y.checked_add(uv)))
            .ok_or_else(|| anyhow!("video frame size overflow"))?;
        unsafe {
            let b = s.ConvertToContiguousBuffer()?;
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            b.Lock(&mut p, None, Some(&mut len))?;
            let r = (|| -> Result<(u32, u32, Vec<u8>)> {
                if p.is_null() || need > len as usize {
                    return Err(anyhow!("decoded NV12 frame is shorter than its dimensions ({len} < {need})"));
                }
                let y = std::slice::from_raw_parts(p, stride * h);
                let uv = std::slice::from_raw_parts(p.add(stride * h), need - stride * h);
                nv12_to_rgb(y, uv, w, h, stride).map(|rgb| (self.w, self.h, rgb))
            })();
            let unlock = b.Unlock();
            let out = r?;
            unlock?;
            Ok(out)
        }
    }
}

/// BT.709 limited-range NV12 planes (both `stride` bytes per row) to packed RGB8.
/// `uv` interleaves Cb (`u`) then Cr (`v`) for each 2x2 luma block.
fn nv12_to_rgb(y: &[u8], uv: &[u8], w: usize, h: usize, stride: usize) -> Result<Vec<u8>> {
    let out_len = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| anyhow!("video frame size overflow"))?;
    let mut rgb = vec![0u8; out_len];
    let uv_row_w = w.div_ceil(2) * 2;
    let fast_bounds = w <= stride
        && h.checked_mul(stride).is_some_and(|n| y.len() >= n)
        && h.div_ceil(2).checked_mul(stride).is_some_and(|n| uv.len() >= n)
        && uv_row_w <= stride;
    for row in 0..h {
        let y0 = row * stride;
        let uv0 = (row / 2) * stride;
        let out_row = &mut rgb[row * w * 3..(row + 1) * w * 3];
        if fast_bounds {
            let y_row = &y[y0..y0 + w];
            let uv_row = &uv[uv0..uv0 + uv_row_w];
            for (x, dst) in out_row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let c = (y_row[x] as i32 - 16).max(0);
                let uv_i = x & !1;
                let d = uv_row[uv_i] as i32 - 128;
                let e = uv_row[uv_i + 1] as i32 - 128;
                let c298 = 298 * c + 128;
                dst[0] = ((c298 + 459 * e) >> 8).clamp(0, 255) as u8;
                dst[1] = ((c298 - 55 * d - 136 * e) >> 8).clamp(0, 255) as u8;
                dst[2] = ((c298 + 541 * d) >> 8).clamp(0, 255) as u8;
            }
        } else {
            for (x, dst) in out_row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let uv_i = x & !1;
                let (luma, u, v) = match (y.get(y0 + x), uv.get(uv0 + uv_i), uv.get(uv0 + uv_i + 1)) {
                    (Some(&a), Some(&b), Some(&d)) => (a, b, d),
                    _ => (16, 128, 128),
                };
                let (c, d, e) = ((luma as i32 - 16).max(0), u as i32 - 128, v as i32 - 128);
                let c298 = 298 * c + 128;
                dst[0] = ((c298 + 459 * e) >> 8).clamp(0, 255) as u8;
                dst[1] = ((c298 - 55 * d - 136 * e) >> 8).clamp(0, 255) as u8;
                dst[2] = ((c298 + 541 * d) >> 8).clamp(0, 255) as u8;
            }
        }
    }
    Ok(rgb)
}

/// Box-filter downscale of packed RGB8 pixels to `max_w` wide (unchanged when already narrow).
fn downscale_rgb(src: &[u8], sw: usize, sh: usize, max_w: u32) -> (u32, u32, Vec<u8>) {
    if sw == 0 || sh == 0 {
        return (0, 0, Vec::new());
    }
    let Some(src_len) = sw.checked_mul(sh).and_then(|n| n.checked_mul(3)) else {
        return (0, 0, Vec::new());
    };
    if src.len() < src_len {
        return (0, 0, Vec::new());
    }
    let src = &src[..src_len];
    let target_w = max_w as usize;
    if sw <= target_w {
        return (sw as u32, sh as u32, src.to_vec());
    }
    let dw = target_w.max(2).min(sw);
    let dh = (dw * sh / sw).max(2).min(sh);
    let Some(cap) = dw.checked_mul(dh).and_then(|n| n.checked_mul(3)) else {
        return (0, 0, Vec::new());
    };
    let mut rgb = vec![0u8; cap];
    let row_bytes = sw * 3;
    for y in 0..dh {
        let y0 = y * sh / dh;
        let y1 = ((y + 1) * sh / dh).max(y0 + 1).min(sh);
        let dst_row = &mut rgb[y * dw * 3..(y + 1) * dw * 3];
        for (x, dst) in dst_row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let x0 = x * sw / dw;
            let x1 = ((x + 1) * sw / dw).max(x0 + 1).min(sw);
            let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            for sy in y0..y1 {
                let slice = &src[sy * row_bytes + x0 * 3..sy * row_bytes + x1 * 3];
                for px in slice.as_chunks::<3>().0 {
                    r += px[0] as u32;
                    g += px[1] as u32;
                    b += px[2] as u32;
                }
            }
            dst[0] = (r / n) as u8;
            dst[1] = (g / n) as u8;
            dst[2] = (b / n) as u8;
        }
    }
    (dw as u32, dh as u32, rgb)
}

/// Validates that `h` rows of `row` bytes at signed `pitch`, starting at `p`, stay inside the
/// locked region `[start, start + len)`.
unsafe fn check_rows(p: *const u8, pitch: i32, start: *const u8, len: usize, row: usize, h: usize) -> Result<()> {
    if p.is_null() || start.is_null() || pitch == 0 {
        return Err(anyhow!("decoder returned an invalid 2D buffer"));
    }
    let stride = pitch.unsigned_abs() as usize;
    if stride < row {
        return Err(anyhow!("decoder returned an invalid RGB32 pitch ({pitch} < {row})"));
    }
    let (p, start) = (p as usize, start as usize);
    let offset = p.checked_sub(start).ok_or_else(|| anyhow!("2D buffer pointer precedes its start"))?;
    let dist = (h - 1).checked_mul(stride).ok_or_else(|| anyhow!("video frame dimensions overflow"))?;
    let end = offset.checked_add(dist).and_then(|v| v.checked_add(row)).ok_or_else(|| anyhow!("video frame dimensions overflow"))?;
    // Positive pitch walks forward from `p`; negative pitch walks backward but each row still reads forward.
    let ok = if pitch > 0 {
        end <= len
    } else {
        offset >= dist && offset.checked_add(row).is_some_and(|v| v <= len)
    };
    if !ok {
        return Err(anyhow!("decoded frame is shorter than its dimensions"));
    }
    Ok(())
}

/// Validates `h` rows of `row` bytes at a positive `pitch` inside a locked region of `len` bytes
/// when the buffer start is unknown (`IMF2DBuffer::Lock2D` only returns row 0). A bottom-up buffer
/// reports a negative pitch and points `p` at its last row, so `p - start >= dist` cannot be
/// checked here; such callers must use `Lock`, which does return the buffer start.
fn check_lock2d(p_non_null: bool, pitch: i32, len: usize, row: usize, h: usize) -> Result<()> {
    if !p_non_null || pitch <= 0 || row == 0 || h == 0 {
        return Err(anyhow!("decoder returned an invalid 2D buffer"));
    }
    let stride = pitch as usize;
    if stride < row {
        return Err(anyhow!("decoder returned an invalid RGB32 pitch ({pitch} < {row})"));
    }
    let dist = (h - 1).checked_mul(stride).ok_or_else(|| anyhow!("video frame dimensions overflow"))?;
    let span = dist.checked_add(row).ok_or_else(|| anyhow!("video frame dimensions overflow"))?;
    if span > len {
        return Err(anyhow!("decoded frame is shorter than its dimensions ({len} < {span})"));
    }
    Ok(())
}

/// Validates a plain contiguous RGB32 buffer and returns the pointer of row 0.
pub(crate) unsafe fn check_contiguous(p: *const u8, stride: i32, len: usize, row: usize, h: usize) -> Result<*const u8> {
    if p.is_null() || stride == 0 || (stride.unsigned_abs() as usize) < row {
        return Err(anyhow!("decoder returned an invalid RGB32 stride"));
    }
    let pitch = stride.unsigned_abs() as usize;
    let dist = (h - 1).checked_mul(pitch).ok_or_else(|| anyhow!("video frame dimensions overflow"))?;
    let span = dist.checked_add(row).ok_or_else(|| anyhow!("video frame dimensions overflow"))?;
    if span > len {
        return Err(anyhow!("decoded frame is shorter than its dimensions ({len} < {span})"));
    }
    // Bottom-up buffers store the last row first, so start `dist` bytes into the buffer.
    Ok(if stride < 0 { p.add(dist) } else { p })
}

/// Windows Shell thumbnail fallback: works for codecs Media Foundation cannot open.
fn shell_cover_image(p: &Path, max_w: u32) -> Option<(u32, u32, Vec<u8>)> {
    let path = p.to_path_buf();
    std::thread::spawn(move || unsafe {
        use windows::core::HSTRING;
        use windows::Win32::Foundation::SIZE;
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
            BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        };
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
        use windows::Win32::UI::Shell::{
            IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK,
            SIIGBF_THUMBNAILONLY,
        };

        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let res = (|| -> Option<(u32, u32, Vec<u8>)> {
            let factory: IShellItemImageFactory =
                SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()?;
            let req_h = ((max_w as u64 * 9 / 16) as i32).max(1);
            let hbmp = factory
                .GetImage(
                    SIZE { cx: max_w as i32, cy: req_h },
                    SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK,
                )
                .ok()?;

            let mut bm = BITMAP::default();
            let got = GetObjectW(
                hbmp,
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            );
            if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
                let _ = DeleteObject(hbmp);
                return None;
            }
            let (sw, sh) = (bm.bmWidth as usize, bm.bmHeight as usize);
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: sw as i32,
                    biHeight: -(sh as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bgra = vec![0u8; sw * sh * 4];
            let hdc = CreateCompatibleDC(None);
            let lines = GetDIBits(
                hdc,
                hbmp,
                0,
                sh as u32,
                Some(bgra.as_mut_ptr().cast()),
                &mut bi,
                DIB_RGB_COLORS,
            );
            let _ = DeleteDC(hdc);
            let _ = DeleteObject(hbmp);
            if lines <= 0 {
                return None;
            }

            // BGRA -> packed RGB, then the shared box-filter downscale.
            let mut rgb = Vec::with_capacity(sw * sh * 3);
            for px in bgra.as_chunks::<4>().0 {
                rgb.extend_from_slice(&[px[2], px[1], px[0]]);
            }
            Some(downscale_rgb(&rgb, sw, sh, max_w))
        })();
        if com {
            CoUninitialize();
        }
        res
    })
    .join()
    .ok()
    .flatten()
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
    fn validates_file_and_folder_names() {
        assert!(folder_name_ok("clips"));
        assert!(folder_name_ok("  clips  "));
        assert!(!folder_name_ok(""));
        assert!(!folder_name_ok("   "));
        assert!(!folder_name_ok("clips."));
        assert!(!folder_name_ok("a/b"));
        assert!(!folder_name_ok("a:b"));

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
            let m = probe_and_cover(sample, 480).unwrap();
            cover_bytes = m.cover_rgb.map(|(_, _, v)| v.len()).unwrap_or(0);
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

    #[test]
    fn converts_nv12_and_downscales() {
        // 4x4 NV12: limited-range luma with neutral chroma.
        let grey = nv12_to_rgb(&[126u8; 16], &[128u8; 8], 4, 4, 4).unwrap();
        assert_eq!(grey.len(), 4 * 4 * 3);
        assert!(grey.chunks(3).all(|p| p == [128, 128, 128]), "{grey:?}");

        let black = nv12_to_rgb(&[16u8; 16], &[128u8; 8], 4, 4, 4).unwrap();
        assert!(black.chunks(3).all(|p| p == [0, 0, 0]));
        let white = nv12_to_rgb(&[235u8; 16], &[128u8; 8], 4, 4, 4).unwrap();
        assert!(white.chunks(3).all(|p| p == [255, 255, 255]));

        // Non-neutral chroma: Cb first, Cr second. Saturated red (Y=81, Cb=90, Cr=240).
        let red = nv12_to_rgb(&[81u8; 16], &[90u8, 240].repeat(4).as_slice(), 4, 4, 4).unwrap();
        assert_eq!(red.chunks(3).next(), Some(&[255u8, 24, 0][..]), "{red:?}");
        // Saturated blue (Y=41, Cb=240, Cr=110): high blue, no red.
        let blue = nv12_to_rgb(&[41u8; 16], &[240u8, 110].repeat(4).as_slice(), 4, 4, 4).unwrap();
        assert_eq!(blue.chunks(3).next(), Some(&[0u8, 15, 255][..]), "{blue:?}");

        // Odd width (3x2, stride 4): the last chroma pair is padded, never the next row's bytes.
        let y = [81u8, 81, 81, 0, 81, 81, 81, 0];
        let uv = [90u8, 240, 90, 240];
        let odd = nv12_to_rgb(&y, &uv, 3, 2, 4).unwrap();
        assert_eq!(odd.len(), 3 * 2 * 3);
        assert!(odd.chunks(3).all(|p| p == [255, 24, 0]), "{odd:?}");

        // Padded rows (stride > width) are read row by row, skipping the padding.
        let y = [16u8, 16, 0, 0, 235, 235, 0, 0];
        let rgb = nv12_to_rgb(&y, &[128u8; 4], 2, 2, 4).unwrap();
        assert_eq!(&rgb[..6], &[0, 0, 0, 0, 0, 0]);
        assert_eq!(&rgb[6..], &[255, 255, 255, 255, 255, 255]);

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
        std::fs::create_dir_all(&dir).unwrap();
        let from = dir.join("clip_2026-11-15_23-38-30.mp4");
        std::fs::write(&from, b"x").unwrap();

        // A typed extension is stripped so it is never duplicated.
        let to = rename_clip(&from, "highlight.mp4").unwrap();
        assert_eq!(to, dir.join("highlight.mp4"));
        assert!(to.exists() && !from.exists());

        // Reserved names and existing targets are rejected.
        assert!(rename_clip(&to, "CON").is_err());
        std::fs::write(dir.join("taken.mp4"), b"y").unwrap();
        assert!(rename_clip(&to, "taken").is_err());
        assert!(to.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
