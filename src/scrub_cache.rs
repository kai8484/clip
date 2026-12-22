//! Persistent, independently decodable JPEG previews for timeline scrubbing.
use crate::app::clips::{modified_ms_of, thumb_cache_key};
use crate::trim::{self, ClipPlayerReader, FilmstripRgbaCell, ScanOutcome, TimelineMeta};
use image::codecs::jpeg::JpegEncoder;
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File},
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, SystemTime},
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
use zune_core::{colorspace::ColorSpace, options::DecoderOptions};
use zune_jpeg::JpegDecoder;

pub const SCRUB_WIDTH: u32 = 720;
pub const SCRUB_JPEG_QUALITY: u8 = 85;
pub const SCRUB_TARGET_FPS: f32 = 6.0;
pub const SCRUB_MAX_FRAMES: usize = 128;
const SCRUB_CACHE_MAGIC: [u8; 4] = *b"SCRB";
const SCRUB_CACHE_VERSION: u32 = 1;
const SCRUB_UNUSED_FOR: Duration = Duration::from_secs(60 * 24 * 3600);
const SCRUB_TOUCH_AFTER: Duration = Duration::from_secs(24 * 3600);
const HEADER: usize = 52;
const ENTRY: usize = 16;

pub fn scrub_cache_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| crate::log::app_dir().join("cache").join("scrub"))
}
pub fn scrub_cache_path(clip_path: &Path) -> PathBuf {
    scrub_cache_dir().join(format!("{}.scrb", thumb_cache_key(clip_path)))
}
pub fn remove_scrub_cache(clip_path: &Path) {
    let _ = fs::remove_file(scrub_cache_path(clip_path));
}
pub fn migrate_scrub_cache(old_clip_path: &Path, new_clip_path: &Path) {
    let old = scrub_cache_path(old_clip_path);
    let new = scrub_cache_path(new_clip_path);
    if old != new && old.exists() && fs::rename(&old, new).is_err() {
        let _ = fs::remove_file(old);
    }
}
pub fn prune_scrub_cache() {
    let Ok(files) = fs::read_dir(scrub_cache_dir()) else {
        return;
    };
    for file in files.flatten() {
        if matches!(
            file.path().extension().and_then(|e| e.to_str()),
            Some("scrb" | "tmp")
        ) && file
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > SCRUB_UNUSED_FOR))
        {
            let _ = fs::remove_file(file.path());
        }
    }
}

type Source = (u64, u64);
fn source(path: &Path) -> std::io::Result<Source> {
    let m = fs::metadata(path)?;
    Ok((m.len(), modified_ms_of(&m)))
}
fn read32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn read64(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}
fn valid_header(b: &[u8], src: Source) -> bool {
    b.len() >= HEADER
        && b[..4] == SCRUB_CACHE_MAGIC
        && read32(b, 4) == SCRUB_CACHE_VERSION
        && (read64(b, 8), read64(b, 16)) == src
        && read32(b, 32) > 0
        && read32(b, 36) > 0
        && (1..=SCRUB_MAX_FRAMES).contains(&(read32(b, 44) as usize))
}
pub fn has_valid_scrub_cache(clip_path: &Path) -> bool {
    let Ok(mut file) = File::open(scrub_cache_path(clip_path)) else {
        return false;
    };
    let mut header = [0; HEADER];
    if file.read_exact(&mut header).is_err()
        || !source(clip_path).is_ok_and(|src| valid_header(&header, src))
    {
        return false;
    }
    let mut table = [0; SCRUB_MAX_FRAMES * ENTRY];
    let table = &mut table[..read32(&header, 44) as usize * ENTRY];
    file.read_exact(table).is_ok()
        && file.metadata().is_ok_and(|m| {
            let start = (HEADER + table.len()) as u64;
            m.len()
                .checked_sub(start)
                .is_some_and(|len| ScrubPack::parse_entries(table, len).is_some())
        })
}

struct ScrubEntry {
    pts_ms: u64,
    offset: usize,
    len: usize,
}
pub struct ScrubPack {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub has_audio: bool,
    entries: Vec<ScrubEntry>,
    data: Vec<u8>,
    payload_start: usize,
}
fn downscale_rgba_bilinear(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    fn axis(source: u32, dest: u32, stride: usize) -> Vec<(usize, usize, u32)> {
        // Map destination pixel centers to source coordinates in 8.8 fixed point.
        (0..dest)
            .map(|i| {
                let pos = ((2 * i as u64 + 1) * source as u64 * 128 / dest as u64 - 128) as usize;
                let lo = pos >> 8;
                (
                    lo * stride,
                    (lo + 1).min(source as usize - 1) * stride,
                    (pos & 255) as u32,
                )
            })
            .collect()
    }
    fn mix(a: u32, b: u32, w: u32) -> u32 {
        (a * (256 - w) + b * w + 128) >> 8
    }
    let stride = sw as usize * 4;
    let xs = axis(sw, dw, 4);
    let ys = axis(sh, dh, stride);
    let mut dst = Vec::with_capacity(dw as usize * dh as usize * 4);
    for (y0, y1, wy) in ys {
        let top = &src[y0..y0 + stride];
        let bottom = &src[y1..y1 + stride];
        for &(x0, x1, wx) in &xs {
            let channel = |c: usize| {
                let row = |r: &[u8]| mix(r[x0 + c] as u32, r[x1 + c] as u32, wx);
                mix(row(top), row(bottom), wy) as u8
            };
            dst.extend_from_slice(&[channel(0), channel(1), channel(2), 255]);
        }
    }
    dst
}

impl ScrubPack {
    fn serialize(&self, src: Source) -> Vec<u8> {
        let payload = &self.data[self.payload_start..];
        let mut b = Vec::with_capacity(HEADER + self.entries.len() * ENTRY + payload.len());
        b.extend(SCRUB_CACHE_MAGIC);
        b.extend(SCRUB_CACHE_VERSION.to_le_bytes());
        for v in [src.0, src.1, self.duration_ms] {
            b.extend(v.to_le_bytes());
        }
        for v in [
            self.width,
            self.height,
            (self.fps * 1000.).round() as u32,
            self.entries.len() as u32,
            self.has_audio as u32,
        ] {
            b.extend(v.to_le_bytes());
        }
        for e in &self.entries {
            b.extend(e.pts_ms.to_le_bytes());
            b.extend(((e.offset - self.payload_start) as u32).to_le_bytes());
            b.extend((e.len as u32).to_le_bytes());
        }
        b.extend_from_slice(payload);
        b
    }
    #[cfg(test)]
    fn from_bytes(b: &[u8], src: Source) -> Option<Self> {
        Self::from_owned(b.to_vec(), src)
    }
    fn from_owned(data: Vec<u8>, src: Source) -> Option<Self> {
        let b = &data[..];
        if !valid_header(b, src) {
            return None;
        }
        let n = read32(b, 44) as usize;
        let start = HEADER + n * ENTRY;
        let payload = b.get(start..)?;
        let entries = Self::parse_entries(&b[HEADER..start], payload.len() as u64)?;
        Some(Self {
            duration_ms: read64(b, 24),
            width: read32(b, 32),
            height: read32(b, 36),
            fps: read32(b, 40) as f32 / 1000.,
            has_audio: read32(b, 48) & 1 != 0,
            entries,
            data,
            payload_start: start,
        })
    }
    fn parse_entries(table: &[u8], payload_len: u64) -> Option<Vec<ScrubEntry>> {
        let mut entries = Vec::with_capacity(table.len() / ENTRY);
        for row in table.as_chunks::<ENTRY>().0 {
            let pts_ms = read64(row, 0);
            let offset = read32(row, 8) as usize;
            let len = read32(row, 12) as usize;
            if len == 0
                || offset.checked_add(len)? as u64 > payload_len
                || entries
                    .last()
                    .is_some_and(|e: &ScrubEntry| e.pts_ms >= pts_ms)
            {
                return None;
            }
            entries.push(ScrubEntry {
                pts_ms,
                offset: (HEADER + table.len()).checked_add(offset)?,
                len,
            });
        }
        Some(entries)
    }
    pub fn load(clip_path: &Path) -> Option<Self> {
        let path = scrub_cache_path(clip_path);
        let pack = Self::from_owned(fs::read(&path).ok()?, source(clip_path).ok()?)?;
        if fs::metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > SCRUB_TOUCH_AFTER))
        {
            let _ = File::options()
                .write(true)
                .open(path)
                .and_then(|f| f.set_modified(SystemTime::now()));
        }
        Some(pack)
    }
    pub fn frame_count(&self) -> usize {
        self.entries.len()
    }
    #[cfg(test)]
    fn pts_at(&self, index: usize) -> Option<u64> {
        Some(self.entries.get(index)?.pts_ms)
    }
    pub fn nearest_index(&self, target_ms: u64) -> Option<usize> {
        let i = self.entries.partition_point(|e| e.pts_ms < target_ms);
        if i == 0 {
            return self.entries.first().map(|_| 0);
        }
        if i == self.entries.len()
            || target_ms - self.entries[i - 1].pts_ms <= self.entries[i].pts_ms - target_ms
        {
            Some(i - 1)
        } else {
            Some(i)
        }
    }
    pub fn decode_rgba(&self, index: usize) -> Result<(u64, u32, u32, Vec<u8>), String> {
        let e = self.entries.get(index).ok_or("Invalid scrub frame index")?;
        let slice = &self.data[e.offset..e.offset + e.len];
        let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
        let mut decoder = JpegDecoder::new_with_options(Cursor::new(slice), options);
        decoder.decode_headers().map_err(|e| e.to_string())?;
        let (w, h) = (self.width as usize, self.height as usize);
        if decoder.dimensions() != Some((w, h)) {
            return Err("Invalid scrub frame dimensions".into());
        }
        let rgba = decoder.decode().map_err(|e| e.to_string())?;
        if rgba.len() != w * h * 4 {
            return Err("Invalid scrub frame length".into());
        }
        Ok((e.pts_ms, self.width, self.height, rgba))
    }
    fn cell(&self, index: usize, max_width: u32) -> Option<FilmstripRgbaCell> {
        let (pts_ms, w, h, rgba) = self.decode_rgba(index).ok()?;
        let width = w.min(max_width.max(1));
        let height = ((width as u64 * h as u64) / w as u64).max(1) as u32;
        let rgba = if width < w {
            downscale_rgba_bilinear(&rgba, w, h, width, height)
        } else {
            rgba
        };
        Some(FilmstripRgbaCell {
            pts_ms,
            width,
            height,
            rgba: rgba.into(),
        })
    }
    pub fn decode_filmstrip_cells(
        &self,
        count: usize,
        max_width: u32,
    ) -> Vec<Option<FilmstripRgbaCell>> {
        let mut cells = vec![None; self.frame_count()];
        trim::filmstrip_targets(count, self.duration_ms)
            .into_iter()
            .map(|t| {
                let i = self.nearest_index(t)?;
                cells[i]
                    .get_or_insert_with(|| self.cell(i, max_width))
                    .clone()
            })
            .collect()
    }
    pub fn timeline_meta(&self) -> TimelineMeta {
        TimelineMeta {
            duration_ms: self.duration_ms,
            width: self.width,
            height: self.height,
            fps: self.fps,
            has_audio: self.has_audio,
        }
    }
}

pub fn build_scrub_cache(
    clip_path: &Path,
    pause_per_frame: Duration,
    cancel: impl Fn() -> bool,
) -> Result<Option<ScrubPack>, String> {
    if cancel() {
        return Ok(None);
    }
    let src = source(clip_path).map_err(|e| e.to_string())?;
    let mut reader = ClipPlayerReader::open_scaled(clip_path, SCRUB_WIDTH)?;
    let TimelineMeta {
        duration_ms,
        fps,
        has_audio,
        ..
    } = reader.timeline_meta();
    let total_frames = ((duration_ms as f64 * fps as f64) / 1000.).ceil().max(1.) as usize;
    let target_count = (duration_ms as f64 / 1000. * SCRUB_TARGET_FPS as f64)
        .ceil()
        .clamp(1., SCRUB_MAX_FRAMES as f64) as usize;
    let stride = total_frames.div_ceil(target_count).max(1) as u64;
    let mut pack = ScrubPack {
        duration_ms,
        width: 0,
        height: 0,
        fps,
        has_audio,
        entries: Vec::with_capacity(target_count),
        payload_start: 0,
        data: Vec::with_capacity(target_count.saturating_mul(48 * 1024)),
    };
    let (mut rgb, mut jpeg) = (Vec::new(), Vec::with_capacity(64 * 1024));
    let mut error = None;
    let mut selected = 0;
    let mut last = None;
    let outcome = reader.advance_frames_nv12_filtered(
        None,
        &cancel,
        |pts, _, eos| {
            let idx = (pts as f64 * fps as f64 / 1000.).round().max(0.) as u64;
            if last.is_some_and(|p| p >= pts)
                || !(eos || (idx.is_multiple_of(stride) && selected < SCRUB_MAX_FRAMES - 1))
            {
                return false;
            }
            last = Some(pts);
            selected += 1;
            true
        },
        |frame, _, _| {
            if pack.entries.is_empty() {
                pack.width = frame.width;
                pack.height = frame.height;
            }
            if (pack.width, pack.height) != (frame.width, frame.height) {
                error = Some("Scrub frame dimensions changed".into());
                return true;
            }
            trim::nv12_to_rgb_into(frame, &mut rgb);
            jpeg.clear();
            if let Err(e) = JpegEncoder::new_with_quality(&mut jpeg, SCRUB_JPEG_QUALITY).encode(
                &rgb,
                frame.width,
                frame.height,
                image::ExtendedColorType::Rgb8,
            ) {
                error = Some(e.to_string());
                return true;
            }
            pack.entries.push(ScrubEntry {
                pts_ms: frame.pts_ms,
                offset: pack.data.len(),
                len: jpeg.len(),
            });
            pack.data.extend_from_slice(&jpeg);
            if !pause_per_frame.is_zero() && !cancel() {
                thread::sleep(pause_per_frame);
            }
            false
        },
    )?;
    drop(reader);
    if matches!(outcome, ScanOutcome::Cancelled { .. }) || cancel() {
        return Ok(None);
    }
    if let Some(e) = error {
        return Err(e);
    }
    if pack.entries.is_empty() {
        return Err("No scrub frames decoded".into());
    }
    if source(clip_path).map_err(|e| e.to_string())? != src {
        return Ok(None);
    }
    fs::create_dir_all(scrub_cache_dir()).map_err(|e| e.to_string())?;
    let path = scrub_cache_path(clip_path);
    let tmp = path.with_extension(format!("scrb.{}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<bool> {
        fs::write(&tmp, pack.serialize(src))?;
        if cancel() || source(clip_path)? != src {
            return Ok(false);
        }
        fs::rename(&tmp, path)?;
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(tmp);
    }
    result
        .map(|saved| saved.then_some(pack))
        .map_err(|e| e.to_string())
}

type Ready = Box<dyn FnOnce(Arc<ScrubPack>) + Send>;
type Visible = Arc<dyn Fn() -> bool + Send + Sync>;
#[derive(Default)]
struct State {
    queue: VecDeque<PathBuf>,
    modal: bool,
    priority: Option<(PathBuf, Ready)>,
    generation: u64,
    pauses: usize,
    pending_open_checks: u8,
    busy: bool,
    stop: bool,
}
#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    notified_visible: AtomicBool,
}
pub struct ScrubBuilder {
    shared: Arc<Shared>,
    worker: Option<thread::JoinHandle<()>>,
}
impl ScrubBuilder {
    pub fn new(is_visible: Visible) -> Self {
        let shared = Arc::new(Shared::default());
        let inner = shared.clone();
        let worker = thread::spawn(move || run_worker(&inner, is_visible));
        Self {
            shared,
            worker: Some(worker),
        }
    }
    pub fn set_queue(&self, paths: Vec<PathBuf>) {
        let mut s = self.shared.state.lock().unwrap();
        s.pending_open_checks = 10;
        s.queue = paths.into();
        if !s.modal {
            s.generation += 1;
        }
        self.shared.changed.notify_all();
    }
    pub fn set_modal_active(&self, active: bool, priority: Option<(PathBuf, Ready)>) {
        let mut s = self.shared.state.lock().unwrap();
        s.pending_open_checks = 10;
        s.modal = active;
        s.priority = if active { priority } else { None };
        s.generation += 1;
        self.shared.changed.notify_all();
    }
    pub fn pause_and_release(&self) {
        let mut s = self.shared.state.lock().unwrap();
        s.pauses += 1;
        s.generation += 1;
        while s.busy {
            s = self.shared.changed.wait(s).unwrap();
        }
    }
    pub fn resume_after_release(&self) {
        let mut s = self.shared.state.lock().unwrap();
        s.pauses = s.pauses.saturating_sub(1);
        self.shared.changed.notify_all();
    }
    pub fn note_visible(&self) {
        if !self.shared.notified_visible.swap(true, Ordering::Relaxed) {
            self.wake();
        }
    }
    pub fn note_hidden(&self) {
        self.shared.notified_visible.store(false, Ordering::Relaxed);
        self.wake();
    }
    pub fn wake(&self) {
        self.shared.state.lock().unwrap().pending_open_checks = 10;
        self.shared.changed.notify_all();
    }
}
impl Drop for ScrubBuilder {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().stop = true;
        self.shared.changed.notify_all();
        if let Some(worker) = self.worker.take() {
            if worker.thread().id() != thread::current().id() {
                let _ = worker.join();
            }
        }
    }
}

fn run_worker(shared: &Shared, visible: Visible) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    let mut failed = HashSet::new();
    loop {
        // Keep the request in place until completion so interruptions can resume it.
        let mut s = shared.state.lock().unwrap();
        let path = loop {
            if s.stop {
                return;
            }
            let next = if s.modal {
                s.priority.as_ref().map(|p| &p.0)
            } else {
                s.queue.front()
            };
            if let Some(path) = next.filter(|_| s.pauses == 0) {
                if visible() {
                    break path.clone();
                }
                if s.pending_open_checks > 0 {
                    s.pending_open_checks -= 1;
                    s = shared
                        .changed
                        .wait_timeout(s, Duration::from_millis(200))
                        .unwrap()
                        .0;
                    continue;
                }
            }
            s = shared.changed.wait(s).unwrap();
        };
        let (generation, modal) = (s.generation, s.modal);
        s.busy = true;
        drop(s);
        let cancel = || {
            let s = shared.state.lock().unwrap();
            s.stop || generation != s.generation || !visible()
        };
        let key = source(&path)
            .ok()
            .map(|(size, modified)| (path.clone(), size, modified));
        let cached = modal.then(|| ScrubPack::load(&path)).flatten();
        let skip = key.as_ref().is_some_and(|k| failed.contains(k))
            || (!modal && has_valid_scrub_cache(&path));
        let result = if cached.is_some() || skip {
            Ok(cached)
        } else {
            build_scrub_cache(
                &path,
                Duration::from_millis(if modal { 2 } else { 10 }),
                cancel,
            )
        };
        let mut s = shared.state.lock().unwrap();
        s.busy = false;
        shared.changed.notify_all();
        if s.stop || generation != s.generation || !visible() {
            continue;
        }
        // A source change during a build leaves the request queued for its new fingerprint.
        if !skip && matches!(result, Ok(None)) {
            continue;
        }
        let ready = if modal {
            s.priority.take().map(|p| p.1)
        } else {
            s.queue.pop_front();
            None
        };
        drop(s);
        match result {
            Err(_) => {
                if let Some(key) = key {
                    failed.insert(key);
                }
            }
            Ok(Some(pack)) => {
                if let Some(callback) = ready {
                    callback(Arc::new(pack))
                }
            }
            Ok(None) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SRC: Source = (123, 456);
    fn fixture() -> Vec<u8> {
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 85)
            .encode(&[125; 8 * 4 * 3], 8, 4, image::ExtendedColorType::Rgb8)
            .unwrap();
        let len = jpeg.len();
        ScrubPack {
            duration_ms: 1000,
            width: 8,
            height: 4,
            fps: 29.97,
            has_audio: true,
            entries: vec![
                ScrubEntry {
                    pts_ms: 0,
                    offset: 0,
                    len,
                },
                ScrubEntry {
                    pts_ms: 900,
                    offset: len,
                    len,
                },
            ],
            payload_start: 0,
            data: jpeg.repeat(2),
        }
        .serialize(SRC)
    }
    #[test]
    fn bilinear_preserves_uniform_color() {
        let pixel = [43, 87, 231, 255];
        let dst = downscale_rgba_bilinear(&pixel.repeat(11 * 7), 11, 7, 5, 3);
        assert_eq!(dst.len(), 5 * 3 * 4);
        assert_eq!(dst, pixel.repeat(5 * 3));
        assert!(dst.as_chunks::<4>().0.iter().all(|p| p[3] != 0));
    }

    #[test]
    fn owned_pack_reuses_file_buffer() {
        let bytes = fixture();
        let ptr = bytes.as_ptr();
        let pack = ScrubPack::from_owned(bytes, SRC).unwrap();
        assert_eq!(ptr, pack.data.as_ptr());
        assert_eq!(pack.serialize(SRC), pack.data);
    }

    #[test]
    fn round_trip() {
        let pack = ScrubPack::from_bytes(&fixture(), SRC).unwrap();
        let m = pack.timeline_meta();
        assert_eq!(
            (m.duration_ms, m.width, m.height, m.fps, m.has_audio),
            (1000, 8, 4, 29.97, true)
        );
        assert_eq!(pack.frame_count(), 2);
        assert_eq!(pack.pts_at(1), Some(900));
        assert_eq!(pack.nearest_index(450), Some(0));
        assert_eq!(pack.nearest_index(451), Some(1));
        assert_eq!(pack.nearest_index(u64::MAX), Some(1));
        let (pts, w, h, rgba) = pack.decode_rgba(1).unwrap();
        assert_eq!((pts, w, h, rgba.len()), (900, 8, 4, 128));
        let cells = pack.decode_filmstrip_cells(12, 4);
        assert_eq!(cells.len(), 12);
        let first = cells[0].as_ref().unwrap();
        assert_eq!((first.width, first.height, first.rgba.len()), (4, 2, 32));
        assert!(Arc::ptr_eq(&first.rgba, &cells[1].as_ref().unwrap().rgba));
    }
    #[test]
    fn rejects_invalid_data() {
        let bytes = fixture();
        for n in 0..=HEADER + 2 * ENTRY {
            assert!(ScrubPack::from_bytes(&bytes[..n], SRC).is_none());
        }
        for src in [(124, 456), (123, 457)] {
            assert!(ScrubPack::from_bytes(&bytes, src).is_none());
        }
        for (i, v) in [
            (0, 0u32),
            (4, 2),
            (32, 0),
            (36, 0),
            (44, 0),
            (44, u32::MAX),
            (60, u32::MAX),
            (64, 0),
            (64, u32::MAX),
            (68, 0),
        ] {
            let mut b = bytes.clone();
            b[i..i + 4].copy_from_slice(&v.to_le_bytes());
            assert!(ScrubPack::from_bytes(&b, SRC).is_none());
        }
    }
    #[test]
    fn migrate_and_remove() {
        let old = std::env::temp_dir().join(format!(
            "scrub-{}-{}.mp4",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let new = old.with_extension("new.mp4");
        fs::create_dir_all(scrub_cache_dir()).unwrap();
        fs::write(&old, b"test").unwrap();
        let bytes = ScrubPack::from_bytes(&fixture(), SRC)
            .unwrap()
            .serialize(source(&old).unwrap());
        for end in [HEADER, bytes.len() - 1] {
            fs::write(scrub_cache_path(&old), &bytes[..end]).unwrap();
            assert!(!has_valid_scrub_cache(&old));
            assert!(ScrubPack::load(&old).is_none());
        }
        fs::write(scrub_cache_path(&old), bytes).unwrap();
        assert!(has_valid_scrub_cache(&old));
        fs::rename(&old, &new).unwrap();
        migrate_scrub_cache(&old, &new);
        assert!(!scrub_cache_path(&old).exists());
        assert!(ScrubPack::load(&new).is_some());
        remove_scrub_cache(&new);
        assert!(!scrub_cache_path(&new).exists());
        fs::remove_file(new).unwrap();
    }
}
