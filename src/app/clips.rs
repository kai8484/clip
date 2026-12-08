//! Clip library: gallery entries, thumbnail cache and share/upload bookkeeping.
//!
//! Pure domain code: nothing here knows about Tauri. Upload progress is reported through the
//! `on_upload_state` callback so a UI layer (Tauri webview, GPUI view, …) can forward it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::library;
use crate::log::app_dir;
use crate::share::{self, ShareMeta, ShareRecord, ShareResult, ShareStore};

#[derive(Clone, Serialize)]
pub struct ClipEntry {
    pub path: String,
    pub file_name: String,
    pub stem: String,
    pub ext: String,
    pub display_name: String,
    pub size_bytes: u64,
    pub modified_ms: u64,
    pub duration_ms: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub uploaded_url: Option<String>,
    pub uploading: bool,
}

#[derive(Clone, Serialize)]
pub struct ClipPreview {
    pub path: String,
    pub duration_ms: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct DeleteClipFailure {
    pub path: String,
    pub name: String,
    pub error: String,
}

#[derive(Clone, Serialize)]
pub struct DeleteClipsResult {
    pub deleted: Vec<String>,
    pub failed: Vec<DeleteClipFailure>,
}

#[derive(Clone, Serialize)]
pub struct ShareClipResult {
    pub url: String,
    pub slug: String,
    pub copied: bool,
}

#[derive(Clone, Serialize)]
pub struct ClipUploadStateEvent {
    pub path: String,
    pub uploading: bool,
    pub uploaded_url: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ThumbMeta {
    pub v: u32,
    pub size: u64,
    pub modified_ms: u64,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    /// `false` when no cover frame could be decoded: the gallery then skips the `thumb` request.
    #[serde(default = "default_true")]
    pub has_thumb: bool,
}

pub fn default_true() -> bool {
    true
}

pub const THUMB_CACHE_VERSION: u32 = 2;
pub const THUMB_WIDTH: u32 = 320;
pub const THUMB_UNUSED_FOR: Duration = Duration::from_secs(60 * 24 * 60 * 60);
/// Only bump the cache file's mtime when it has not been used for this long: keeps reads free of
/// write-on-read churn while still protecting hot files from the prune sweep.
pub const THUMB_TOUCH_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

pub fn is_clip_name(name: &str) -> bool {
    !name.contains("clip-tmp") && !name.contains("clippy-tmp") && library::is_video(Path::new(name))
}

pub fn count_clips(dir: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| {
            e.file_type().is_ok_and(|t| t.is_file())
                && e.file_name().to_str().is_some_and(is_clip_name)
        })
        .count()
}

pub fn thumb_cache_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| app_dir().join("cache").join("thumbs"))
}

pub fn thumb_cache_key(p: &Path) -> String {
    // Callers pass canonical paths (the resolved clip or a canonical scan dir), so this stays
    // disk-free: no per-file `canonicalize` during gallery scans.
    let raw = p.to_string_lossy();
    let h = if raw.is_ascii() {
        raw.bytes().fold(0xcbf2_9ce4_8422_2325u64, |acc, b| {
            (acc ^ b.to_ascii_lowercase() as u64).wrapping_mul(0x0100_0000_01b3)
        })
    } else {
        raw.to_lowercase().bytes().fold(0xcbf2_9ce4_8422_2325u64, |acc, b| {
            (acc ^ b as u64).wrapping_mul(0x0100_0000_01b3)
        })
    };
    format!("{h:016x}")
}

fn thumb_cache_paths_for_key(key: &str) -> (PathBuf, PathBuf) {
    let dir = thumb_cache_dir();
    (dir.join(format!("{key}.json")), dir.join(format!("{key}.png")))
}

pub fn thumb_cache_paths(p: &Path) -> (PathBuf, PathBuf) {
    thumb_cache_paths_for_key(&thumb_cache_key(p))
}

pub fn remove_thumb_cache(p: &Path) {
    let (meta_p, png_p) = thumb_cache_paths(p);
    let _ = std::fs::remove_file(meta_p);
    let _ = std::fs::remove_file(png_p);
}

pub fn migrate_thumb_cache(old_meta: &Path, old_png: &Path, to: &Path) {
    let (new_meta, new_png) = thumb_cache_paths(to);
    if old_meta == new_meta {
        return;
    }
    if old_meta.exists() {
        let _ = std::fs::remove_file(&new_meta);
        if std::fs::rename(old_meta, &new_meta).is_err() {
            let _ = std::fs::remove_file(old_meta);
        }
    }
    if old_png.exists() {
        let _ = std::fs::remove_file(&new_png);
        if std::fs::rename(old_png, &new_png).is_err() {
            let _ = std::fs::remove_file(old_png);
        }
    }
}

pub fn prune_thumb_cache() {
    let Some(limit) = SystemTime::now().checked_sub(THUMB_UNUSED_FOR) else {
        return;
    };
    let Ok(rd) = std::fs::read_dir(thumb_cache_dir()) else {
        return;
    };
    for e in rd.flatten() {
        if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < limit) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

pub fn modified_ms_of(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

fn read_thumb_meta_for_key(key: &str, size: u64, modified_ms: u64) -> Option<ThumbMeta> {
    let meta_p = thumb_cache_dir().join(format!("{key}.json"));
    let raw = std::fs::read_to_string(meta_p).ok()?;
    let m: ThumbMeta = serde_json::from_str(&raw).ok()?;
    (m.v == THUMB_CACHE_VERSION && m.size == size && m.modified_ms == modified_ms).then_some(m)
}

/// In-memory index of the thumbnail cache. Repeated gallery scans resolve metadata from here
/// instead of re-opening one JSON file per clip; misses fall back to disk once.
#[derive(Clone, Default)]
pub struct ThumbStore(Arc<Mutex<HashMap<String, ThumbMeta>>>);

impl ThumbStore {
    pub fn cached(&self, p: &Path, size: u64, modified_ms: u64) -> Option<ThumbMeta> {
        let key = thumb_cache_key(p);
        {
            let map = self.0.lock().unwrap();
            if let Some(m) = map.get(&key) {
                if m.v == THUMB_CACHE_VERSION && m.size == size && m.modified_ms == modified_ms {
                    return Some(m.clone());
                }
            }
        }
        let meta = read_thumb_meta_for_key(&key, size, modified_ms)?;
        self.0.lock().unwrap().insert(key, meta.clone());
        Some(meta)
    }

    pub fn remember(&self, p: &Path, meta: &ThumbMeta) {
        self.0.lock().unwrap().insert(thumb_cache_key(p), meta.clone());
    }

    pub fn forget(&self, p: &Path) {
        self.0.lock().unwrap().remove(&thumb_cache_key(p));
    }
}

/// Tracker key: verbatim prefixes stripped and case folded, matching `ShareStore`'s own keys.
pub fn upload_key(path: &Path) -> String {
    // Strip on the string form instead of cloning into a PathBuf first, and keep the ASCII fast
    // path: Windows paths are ASCII in practice and `to_lowercase` walks Unicode tables.
    let raw = path.to_string_lossy();
    let plain = match raw.strip_prefix(r"\\?\UNC\") {
        Some(rest) => std::borrow::Cow::Owned(format!(r"\\{rest}")),
        None => match raw.strip_prefix(r"\\?\") {
            Some(rest) => std::borrow::Cow::Borrowed(rest),
            None => raw,
        },
    };
    if plain.is_ascii() {
        plain.to_ascii_lowercase()
    } else {
        plain.to_lowercase()
    }
}

pub type UploadSlots = Arc<Mutex<HashMap<String, Arc<UploadSlot>>>>;

/// Single-flight uploads: the first caller for a clip uploads, later ones wait for its result.
#[derive(Clone, Default)]
pub struct UploadTracker(UploadSlots, Arc<Condvar>);

#[derive(Default)]
pub struct UploadSlot {
    done: AtomicBool,
}

pub enum UploadRole {
    Leader(UploadGuard),
    Follower(Arc<UploadSlot>),
}

/// RAII leader marker: dropping it always frees the slot and wakes every follower, including on
/// an early `?` return, an error path or a panic.
pub struct UploadGuard {
    tracker: UploadTracker,
    key: String,
    slot: Arc<UploadSlot>,
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        // Flag first, then unlink: a follower that grabs the lock in between sees `done` and
        // returns instead of waiting for an upload that already ended.
        self.slot.done.store(true, Ordering::SeqCst);
        {
            let mut slots = self
                .tracker
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slots.get(&self.key).is_some_and(|s| Arc::ptr_eq(s, &self.slot)) {
                slots.remove(&self.key);
            }
        }
        self.tracker.1.notify_all();
    }
}

impl UploadTracker {
    pub fn begin(&self, key: String) -> UploadRole {
        let mut slots = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = slots.get(&key) {
            return UploadRole::Follower(slot.clone());
        }
        let slot = Arc::new(UploadSlot::default());
        slots.insert(key.clone(), slot.clone());
        UploadRole::Leader(UploadGuard { tracker: self.clone(), key, slot })
    }

    /// Blocks until the leader holding `slot` released the tracker.
    pub fn wait_for(&self, slot: &Arc<UploadSlot>) {
        let mut slots = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while !slot.done.load(Ordering::SeqCst) {
            slots = self
                .1
                .wait(slots)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    pub fn is_uploading(&self, path: &Path) -> bool {
        let slots = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        !slots.is_empty() && slots.contains_key(&upload_key(path))
    }

    pub fn active_keys(&self) -> HashSet<String> {
        let slots = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if slots.is_empty() {
            return HashSet::new();
        }
        slots.keys().cloned().collect()
    }
}

pub fn encode_png_bytes(w: u32, h: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    // Thumbnails are disposable and re-generated on demand: speed beats a few KB.
    enc.set_compression(png::Compression::Fast);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgb).map_err(|e| e.to_string())?;
    drop(writer);
    Ok(out)
}

pub fn touch_thumb_if_stale(png: &Path) {
    let Ok(modified) = std::fs::metadata(png).and_then(|m| m.modified()) else {
        return;
    };
    let stale = SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age > THUMB_TOUCH_AFTER);
    if !stale {
        return;
    }
    if let Ok(f) = std::fs::File::options().write(true).open(png) {
        let _ = f.set_modified(SystemTime::now());
    }
}

/// Returns the cached (or freshly generated) PNG plus clip metadata. Metadata is cached even when
/// no cover frame could be decoded, so the gallery still shows duration and resolution.
pub fn read_clip_thumb(
    clip: &Path,
    thumbs: &ThumbStore,
) -> Result<(Option<Vec<u8>>, ThumbMeta), String> {
    let meta = std::fs::metadata(clip).map_err(|e| e.to_string())?;
    let size = meta.len();
    let modified_ms = modified_ms_of(&meta);
    let (meta_p, png_p) = thumb_cache_paths(clip);

    if let Some(cached) = thumbs.cached(clip, size, modified_ms) {
        if !cached.has_thumb {
            return Ok((None, cached));
        }
        if let Ok(bytes) = std::fs::read(&png_p) {
            touch_thumb_if_stale(&png_p);
            return Ok((Some(bytes), cached));
        }
    }

    // `probe_and_cover` initializes Media Foundation itself.
    let info = library::probe_and_cover(clip, THUMB_WIDTH)?;
    let png = info
        .cover_rgb
        .and_then(|(w, h, rgb)| encode_png_bytes(w, h, &rgb).ok());
    let cached = ThumbMeta {
        v: THUMB_CACHE_VERSION,
        size,
        modified_ms,
        duration_ms: info.duration_ms,
        width: info.width,
        height: info.height,
        has_thumb: png.is_some(),
    };

    let _ = std::fs::create_dir_all(thumb_cache_dir());
    let _ = std::fs::write(&meta_p, serde_json::to_string(&cached).unwrap_or_default());
    if let Some(bytes) = &png {
        let _ = std::fs::write(&png_p, bytes);
    }
    thumbs.remember(clip, &cached);
    Ok((png, cached))
}

/// `std::fs::canonicalize` yields `\\?\` verbatim paths on Windows: they break `explorer`
/// arguments and would not match the paths produced by directory scans, so strip the prefix.
pub fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy().into_owned();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => p,
    }
}

pub fn canonicalize_plain(p: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(p).ok().map(strip_verbatim)
}

/// Fails closed: the clip must canonicalize inside the canonical clips folder, be a real file
/// (never a symlink/junction) and have no `:` in its name (NTFS alternate data streams).
pub fn resolve_clip_in_dir(output_dir: &Path, raw: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(raw);
    if p.file_name()
        .and_then(|n| n.to_str())
        .is_none_or(|n| n.contains(':'))
    {
        return Err("Invalid clip path.".into());
    }
    let meta = std::fs::symlink_metadata(&p).map_err(|_| "Clip file not found.".to_string())?;
    if !meta.file_type().is_file() {
        return Err("Clip file not found.".into());
    }
    let canon_dir =
        canonicalize_plain(output_dir).ok_or_else(|| "Clips folder is unavailable.".to_string())?;
    let canon_file = canonicalize_plain(&p).ok_or_else(|| "Clip file not found.".to_string())?;
    if canon_file.parent() != Some(canon_dir.as_path()) {
        return Err("Clip is outside the configured clips folder.".into());
    }
    if !canon_file
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_clip_name)
    {
        return Err("Clip file not found.".into());
    }
    Ok(canon_file)
}

/// Whether both halves of the share target are set: otherwise uploading is impossible.
pub fn is_share_configured(cfg: &Config) -> bool {
    !cfg.share_url.trim().is_empty() && !cfg.share_key.trim().is_empty()
}

/// Canonical base URL used as the `ShareRecord` key. Falls back to the raw trimmed URL so an
/// unparsable setting still yields a stable key instead of disabling caching entirely.
pub fn normalized_share_base(share_url: &str) -> String {
    share::normalize_base_url(share_url)
        .unwrap_or_else(|_| share_url.trim().trim_end_matches('/').to_string())
}

/// Snapshot of everything sharing needs, taken under one brief state lock so uploads and gallery
/// scans never hold the application state mutex across disk, network or condvar work.
#[derive(Clone)]
pub struct ShareSnapshot {
    pub configured: bool,
    pub base_url: String,
    pub share_url: String,
    pub share_key: String,
    pub thumbs: ThumbStore,
    pub shares: ShareStore,
    pub uploads: UploadTracker,
}

impl ShareSnapshot {
    pub fn uploaded_url(&self, path: &Path, size_bytes: u64, modified_ms: u64) -> Option<String> {
        if !self.configured {
            return None;
        }
        self.shares
            .get_matching(path, size_bytes, modified_ms, &self.base_url)
            .map(|rec| rec.url)
    }

    pub fn uploading(&self, path: &Path) -> bool {
        self.uploads.is_uploading(path)
    }

    /// Stored share for an unchanged clip, if any.
    pub fn cached_share(&self, clip_path: &Path) -> Option<ShareResult> {
        let meta = std::fs::metadata(clip_path).ok()?;
        let rec = self.shares.get_matching(
            clip_path,
            meta.len(),
            modified_ms_of(&meta),
            &self.base_url,
        )?;
        Some(ShareResult {
            url: rec.url,
            video_url: rec.video_url,
            slug: rec.slug,
        })
    }

    pub fn upload_and_record(&self, clip_path: &Path) -> Result<ShareResult, String> {
        let thumb = read_clip_thumb(clip_path, &self.thumbs).ok();
        let width = thumb.as_ref().map(|(_, m)| m.width);
        let height = thumb.as_ref().map(|(_, m)| m.height);
        let thumb_png = thumb.and_then(|(png, _)| png);

        let title = library::pretty_name(clip_path);
        let res = share::upload_clip(
            &self.share_url,
            &self.share_key,
            clip_path,
            &ShareMeta {
                title: &title,
                width,
                height,
                thumb_png: thumb_png.as_deref(),
            },
        )?;

        // Only remember clips that still exist: a deleted or renamed file must not be re-linked.
        if let Ok(meta) = std::fs::metadata(clip_path) {
            self.shares.record(
                clip_path,
                ShareRecord {
                    url: res.url.clone(),
                    video_url: res.video_url.clone(),
                    slug: res.slug.clone(),
                    base_url: self.base_url.clone(),
                    size_bytes: meta.len(),
                    modified_ms: modified_ms_of(&meta),
                },
            );
        }
        Ok(res)
    }

    /// Single entry point for the Share button: returns the share plus
    /// whether it was already uploaded (cached, or finished by a concurrent upload of the same
    /// clip). `on_upload_state` reports in-flight uploads to the UI.
    pub fn upload_or_get_clip(
        &self,
        clip_path: &Path,
        on_upload_state: impl Fn(ClipUploadStateEvent),
    ) -> Result<(ShareResult, bool), String> {
        if let Some(res) = self.cached_share(clip_path) {
            return Ok((res, true));
        }
        match self.uploads.begin(upload_key(clip_path)) {
            UploadRole::Follower(slot) => {
                self.uploads.wait_for(&slot);
                let res = self
                    .cached_share(clip_path)
                    .ok_or_else(|| "The upload of this clip did not finish.".to_string())?;
                Ok((res, true))
            }
            UploadRole::Leader(guard) => {
                let path = clip_path.display().to_string();
                on_upload_state(ClipUploadStateEvent {
                    path: path.clone(),
                    uploading: true,
                    uploaded_url: None,
                });
                let uploaded = self.upload_and_record(clip_path);
                // The slot has to leave the tracker before the UI is told the upload ended,
                // otherwise a refresh could still report the clip as busy.
                drop(guard);
                match uploaded {
                    Ok(res) => {
                        on_upload_state(ClipUploadStateEvent {
                            path,
                            uploading: false,
                            uploaded_url: Some(res.url.clone()),
                        });
                        Ok((res, false))
                    }
                    Err(e) => {
                        on_upload_state(ClipUploadStateEvent {
                            path,
                            uploading: false,
                            uploaded_url: None,
                        });
                        Err(e)
                    }
                }
            }
        }
    }

    pub fn build_clip_entry(
        &self,
        path: &Path,
        file_name: &str,
        meta: &std::fs::Metadata,
    ) -> Option<ClipEntry> {
        let size_bytes = meta.len();
        let modified_ms = modified_ms_of(meta);
        let cached = self.thumbs.cached(path, size_bytes, modified_ms);
        let uploaded_url = self.uploaded_url(path, size_bytes, modified_ms);
        let uploading = self.uploading(path);
        Some(make_clip_entry(
            path,
            file_name.to_owned(),
            size_bytes,
            modified_ms,
            cached,
            uploaded_url,
            uploading,
        ))
    }

    pub fn build_clip_entry_at(&self, path: &Path) -> Option<ClipEntry> {
        let meta = std::fs::metadata(path).ok()?;
        let file_name = path.file_name()?.to_string_lossy().into_owned();
        self.build_clip_entry(path, &file_name, &meta)
    }

    pub fn scan_clips(&self, dir: &Path) -> Vec<ClipEntry> {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut raw = Vec::new();
        for entry in rd.flatten() {
            // `DirEntry::file_type` reads the type from the directory entry: no extra stat, and
            // symlinks/junctions are rejected without following them.
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !is_clip_name(name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            raw.push((entry.path(), name.to_owned(), meta.len(), modified_ms_of(&meta)));
        }
        if raw.is_empty() {
            return Vec::new();
        }

        // Batch thumbnail-cache lookups under one lock; disk misses are read without holding it.
        let mut thumb_hits: Vec<Option<ThumbMeta>> = Vec::with_capacity(raw.len());
        let mut thumb_misses: Vec<(usize, String)> = Vec::new();
        {
            let map = self.thumbs.0.lock().unwrap();
            for (idx, (path, _, size, modified_ms)) in raw.iter().enumerate() {
                let key = thumb_cache_key(path);
                let hit = map
                    .get(&key)
                    .filter(|m| m.v == THUMB_CACHE_VERSION && m.size == *size && m.modified_ms == *modified_ms)
                    .cloned();
                if hit.is_none() {
                    thumb_misses.push((idx, key));
                }
                thumb_hits.push(hit);
            }
        }
        if !thumb_misses.is_empty() {
            let mut loaded = Vec::new();
            for (idx, key) in thumb_misses {
                let (_, _, size, modified_ms) = &raw[idx];
                if let Some(meta) = read_thumb_meta_for_key(&key, *size, *modified_ms) {
                    thumb_hits[idx] = Some(meta.clone());
                    loaded.push((key, meta));
                }
            }
            if !loaded.is_empty() {
                let mut map = self.thumbs.0.lock().unwrap();
                for (key, meta) in loaded {
                    map.insert(key, meta);
                }
            }
        }

        // Batch share-URL and in-flight upload lookups with a single lock each. The tracker key
        // is computed once per clip and reused by both lookups.
        let active_uploads = self.uploads.active_keys();
        let upload_keys: Vec<String> = if self.configured || !active_uploads.is_empty() {
            raw.iter().map(|(path, ..)| upload_key(path)).collect()
        } else {
            Vec::new()
        };
        let wanted_base = self.base_url.trim().trim_end_matches('/');
        let uploaded_urls: Vec<Option<String>> = if self.configured {
            self.shares.with_records(|records| {
                if records.is_empty() {
                    vec![None; raw.len()]
                } else {
                    upload_keys
                        .iter()
                        .zip(&raw)
                        .map(|(key, (_, _, size, modified_ms))| {
                            records
                                .get(key)
                                .filter(|rec| {
                                    rec.size_bytes == *size
                                        && rec.modified_ms == *modified_ms
                                        && rec.base_url.trim_end_matches('/') == wanted_base
                                })
                                .map(|rec| rec.url.clone())
                        })
                        .collect()
                }
            })
        } else {
            vec![None; raw.len()]
        };

        let mut clips: Vec<ClipEntry> = raw
            .into_iter()
            .zip(thumb_hits)
            .zip(uploaded_urls)
            .enumerate()
            .map(|(idx, (((path, file_name, size_bytes, modified_ms), cached), uploaded_url))| {
                let uploading = upload_keys
                    .get(idx)
                    .is_some_and(|key| active_uploads.contains(key));
                make_clip_entry(
                    &path,
                    file_name,
                    size_bytes,
                    modified_ms,
                    cached,
                    uploaded_url,
                    uploading,
                )
            })
            .collect();
        // Newest first, file name as the tie-breaker: a total order, so the unstable sort is
        // equivalent and skips the temporary buffer a stable merge sort allocates.
        clips.sort_unstable_by(|a, b| {
            b.modified_ms
                .cmp(&a.modified_ms)
                .then_with(|| b.file_name.cmp(&a.file_name))
        });
        clips
    }
}

fn make_clip_entry(
    path: &Path,
    file_name: String,
    size_bytes: u64,
    modified_ms: u64,
    cached: Option<ThumbMeta>,
    uploaded_url: Option<String>,
    uploading: bool,
) -> ClipEntry {
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), e.to_string()),
        _ => (file_name.clone(), String::new()),
    };
    let display_name = library::pretty_stem(&stem);
    ClipEntry {
        path: path.display().to_string(),
        file_name,
        stem,
        ext,
        display_name,
        size_bytes,
        modified_ms,
        duration_ms: cached.as_ref().map(|c| c.duration_ms),
        width: cached.as_ref().map(|c| c.width),
        height: cached.as_ref().map(|c| c.height),
        uploaded_url,
        uploading,
    }
}

/// Reproducible idle/library benchmark: folder scan, thumbnail metadata refresh and the
/// per-clip entry build, with wall time and the heap footprint each result retains.
///
/// Allocation events cannot be counted here: this crate's test binary already installs the
/// counting `#[global_allocator]` in `src/record/recorder.rs`, and only one may exist. The
/// reported `allocs`/`bytes` are therefore the allocations still reachable from a scan result
/// (outer buffer capacity plus every non-empty string), which is deterministic and directly
/// reflects per-clip string churn.
///
/// `cargo test --release --lib bench_idle_and_library -- --ignored --nocapture`
#[cfg(test)]
mod benches {
    use super::*;
    use std::time::Instant;

    const CLIPS: usize = 200;
    const SCAN_ITERS: usize = 40;
    const COUNT_ITERS: usize = 200;
    const META_ITERS: usize = 8;

    fn measure(iters: usize, mut f: impl FnMut()) -> f64 {
        f(); // warm-up, not measured
        // Best of three keeps scheduler noise out of sub-millisecond rows.
        let mut best = f64::INFINITY;
        for _ in 0..3 {
            let t0 = Instant::now();
            for _ in 0..iters {
                f();
            }
            best = best.min(t0.elapsed().as_secs_f64() * 1000.0 / iters as f64);
        }
        best
    }

    /// Heap an entries vector keeps alive: its buffer plus every non-empty string.
    fn footprint(entries: &[ClipEntry], capacity: usize) -> (usize, usize) {
        let mut allocs = usize::from(capacity > 0);
        let mut bytes = capacity * std::mem::size_of::<ClipEntry>();
        let mut one = |s: &String| {
            if s.capacity() > 0 {
                allocs += 1;
                bytes += s.capacity();
            }
        };
        for e in entries {
            one(&e.path);
            one(&e.file_name);
            one(&e.stem);
            one(&e.ext);
            one(&e.display_name);
            if let Some(url) = &e.uploaded_url {
                one(url);
            }
        }
        (allocs, bytes)
    }

    /// A clips folder with [`CLIPS`] files, a warm thumbnail store and a share store holding a
    /// record for every fourth clip: the shape of a real library at rest.
    fn fixture(dir: &Path) -> ShareSnapshot {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let thumbs = ThumbStore::default();
        let mut records = HashMap::new();
        for i in 0..CLIPS {
            let path = dir.join(format!("clip_2026-11-15_23-38-{i:02}.mp4"));
            std::fs::write(&path, vec![0u8; 4096]).unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let (size, modified) = (meta.len(), modified_ms_of(&meta));
            thumbs.remember(
                &path,
                &ThumbMeta {
                    v: THUMB_CACHE_VERSION,
                    size,
                    modified_ms: modified,
                    duration_ms: 12_000,
                    width: 1920,
                    height: 1080,
                    has_thumb: true,
                },
            );
            if i % 4 == 0 {
                records.insert(
                    upload_key(&path),
                    ShareRecord {
                        url: format!("https://bench.test/v/{i}"),
                        video_url: format!("https://bench.test/v/{i}.mp4"),
                        slug: format!("v{i}"),
                        base_url: "https://bench.test".into(),
                        size_bytes: size,
                        modified_ms: modified,
                    },
                );
            }
        }
        let shares_path = dir.join("shares.json");
        std::fs::write(&shares_path, serde_json::to_vec(&records).unwrap()).unwrap();
        ShareSnapshot {
            configured: true,
            base_url: "https://bench.test".into(),
            share_url: "https://bench.test".into(),
            share_key: "bench".into(),
            thumbs,
            shares: ShareStore::load(shares_path),
            uploads: UploadTracker::default(),
        }
    }

    #[test]
    #[ignore = "benchmark: cargo test --release --lib bench_idle_and_library -- --ignored --nocapture"]
    fn bench_idle_and_library() {
        // A fixed name keeps the reported byte footprint comparable between runs.
        let dir = std::env::temp_dir().join("clip-bench-idle-library");
        let snap = fixture(&dir);
        // One in-flight upload so the scan takes the uploading path too.
        let uploading = match snap.uploads.begin(upload_key(&dir.join("clip_2026-11-15_23-38-00.mp4"))) {
            UploadRole::Leader(guard) => guard,
            UploadRole::Follower(_) => unreachable!(),
        };

        let cold = {
            let t0 = Instant::now();
            let clips = snap.scan_clips(&dir);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let fp = footprint(&clips, clips.capacity());
            (ms, fp)
        };
        let scan_ms = measure(SCAN_ITERS, || {
            std::hint::black_box(snap.scan_clips(&dir));
        });
        let scanned = snap.scan_clips(&dir);
        let scan_fp = footprint(&scanned, scanned.capacity());
        let count_ms = measure(COUNT_ITERS, || {
            std::hint::black_box(count_clips(&dir));
        });
        // Stat once, then time only the in-memory entry build (thumb + share + upload lookups
        // and the per-clip string allocations) with no file I/O in the loop.
        let metas: Vec<(PathBuf, String, std::fs::Metadata)> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                is_clip_name(&name)
                    .then(|| (entry.path(), name, entry.metadata().unwrap()))
            })
            .collect();
        let meta_ms = measure(META_ITERS, || {
            let mut n = 0usize;
            for (path, name, meta) in &metas {
                n += snap.build_clip_entry(path, name, meta).is_some() as usize;
            }
            std::hint::black_box(n);
        });

        println!("BENCH idle_library: clips={CLIPS} scan_iters={SCAN_ITERS}");
        println!(
            "BENCH   scan_cold   = {:.3} ms, {} allocs, {} bytes",
            cold.0, cold.1 .0, cold.1 .1
        );
        println!(
            "BENCH   scan_warm   = {scan_ms:.3} ms, {} allocs, {} bytes",
            scan_fp.0, scan_fp.1
        );
        println!("BENCH   count_clips = {count_ms:.3} ms");
        println!("BENCH   metadata    = {meta_ms:.3} ms");

        drop(uploading);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
