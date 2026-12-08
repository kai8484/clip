//! Tauri-agnostic application runtime: the state every UI shell drives, the background threads
//! that keep it current, and the domain operations the shell's commands delegate to.
//!
//! The only channel to a UI is [`AppSink`]: the shell decides how state, config, clip and update
//! events reach it, how the tray looks, and how the app window and process lifecycle work.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_HOTKEY, WM_QUIT,
};

use crate::app::clips::{
    canonicalize_plain, count_clips, is_share_configured, migrate_thumb_cache,
    normalized_share_base, read_clip_thumb, remove_thumb_cache, resolve_clip_in_dir,
    thumb_cache_paths, ClipEntry, ClipPreview, ClipUploadStateEvent,
    DeleteClipFailure, DeleteClipsResult, ShareClipResult, ShareSnapshot, ThumbMeta, ThumbStore,
    UploadTracker,
};
use crate::app::hotkeys::{
    register_hotkeys, unregister_all_hotkeys, WM_HOTKEY_RELOAD, WM_HOTKEY_SUSPEND,
};
use crate::app::instance::{self, close_instance_mutex};
use crate::app::keys::hotkey_name;
use crate::app::state::{
    make_notify, wait_for_update_shutdown, FrontendConfig, MicDevice, RecorderState,
    UpdateManagerState, WindowGeometry,
};
use crate::app::{autostart, install, update};
use crate::config::{self, CaptureMode, Config, GlobalAction};
use crate::library;
use crate::log::{app_dir, log};
use crate::record::audio;
use crate::record::recorder::{Event, Recorder};
use crate::share::{
    self, PurgeR2Result, R2Friend, R2Stats, RevokeInviteResult, ShareResult, ShareStore,
};
use crate::ui_kit::sound;
use crate::ui_kit::window::open_folder as open_explorer;

/// Everything the runtime needs from the UI shell it is hosted in.
pub trait AppSink: Send + Sync + 'static {
    fn emit_state(&self, state: RecorderState);
    fn emit_config_and_state(&self, cfg: FrontendConfig, state: RecorderState);
    fn emit_clips_changed(&self);
    fn emit_clip_upload_state(&self, ev: ClipUploadStateEvent);
    fn emit_update_status(&self, status: update::UpdateStatus);
    fn sync_tray(&self, state: &RecorderState, cfg: &Config);
    fn show_window(&self);
    fn request_exit(&self);
}

pub struct AppCore {
    pub cfg: Config,
    pub running: bool,
    pub rec: Option<Recorder>,
    pub error: Option<String>,
    pub game: Option<String>,
    pub encoder: Option<String>,
    /// Cached clip count so state snapshots never touch the disk under the mutex.
    pub clips_count: usize,
    /// Cached autostart flag so snapshots never read the registry under the mutex.
    pub autostart: bool,
    pub thumbs: ThumbStore,
    /// Uploads remembered across restarts so an unchanged clip is never shared twice.
    pub shares: ShareStore,
    /// In-flight uploads: one leader per clip path, everyone else waits for its result.
    pub uploads: UploadTracker,
    pub hotkey_tid: u32,
    pub hotkeys_suspended: bool,
    pub capture_cancel: Option<Arc<AtomicBool>>,
    pub ev_tx: mpsc::Sender<Event>,
    /// First run: no `data\config.json` yet, so nothing may be written before the user installs.
    pub setup_pending: bool,
    /// Raw `Local\clip.Main` mutex handle, released before handing off to the installed copy.
    pub instance_mutex: Option<usize>,
    /// In-app update checking: status, HTTP validators and the background checker's wake signal.
    pub updates: UpdateManagerState,
    /// Set before the UI host exits so `ExitRequested` stops holding the tray alive.
    pub exiting: Arc<AtomicBool>,
    pub sink: Arc<dyn AppSink>,
}

#[derive(Clone)]
pub struct SharedApp(pub Arc<Mutex<AppCore>>);

impl SharedApp {
    pub fn new(core: AppCore) -> Self {
        Self(Arc::new(Mutex::new(core)))
    }

    pub fn sink(&self) -> Arc<dyn AppSink> {
        self.0.lock().unwrap().sink.clone()
    }

    pub fn setup_pending(&self) -> bool {
        self.0.lock().unwrap().setup_pending
    }

    pub fn exiting(&self) -> Arc<AtomicBool> {
        self.0.lock().unwrap().exiting.clone()
    }

    pub fn output_dir(&self) -> PathBuf {
        self.0.lock().unwrap().cfg.output_dir.clone()
    }

    /// Upload store view of the current config, for the gallery and the share operations.
    pub fn share_snapshot(&self) -> ShareSnapshot {
        share_snapshot_of(&self.0.lock().unwrap())
    }

    /// Live hotkey label (`"Ctrl+Shift+F10"`), for shells that render the hint without taking a
    /// whole recorder state snapshot.
    pub fn hotkey_label(&self) -> String {
        let st = self.0.lock().unwrap();
        hotkey_name(st.cfg.hotkey_vk, st.cfg.hotkey_mods)
    }

    pub fn state_snapshot(&self) -> RecorderState {
        build_state_snapshot(&self.0.lock().unwrap())
    }

    pub fn emit_state(&self) {
        let (sink, snapshot) = {
            let st = self.0.lock().unwrap();
            (st.sink.clone(), build_state_snapshot(&st))
        };
        sink.emit_state(snapshot);
    }

    pub fn emit_config_and_state(&self) {
        let (sink, cfg, snapshot) = {
            let st = self.0.lock().unwrap();
            (
                st.sink.clone(),
                FrontendConfig::from_config(&st.cfg),
                build_state_snapshot(&st),
            )
        };
        sink.emit_config_and_state(cfg, snapshot);
    }

    /// Rescans the clips folder outside the state lock and refreshes the cached count used by
    /// [`build_state_snapshot`] (which must never touch the disk while holding the mutex).
    pub fn refresh_clips_count(&self) {
        let dir = self.output_dir();
        let count = count_clips(&dir);
        let mut st = self.0.lock().unwrap();
        if st.cfg.output_dir == dir {
            st.clips_count = count;
        }
    }

    pub fn apply_config(&self, mut new_cfg: Config, new_running: Option<bool>) {
        new_cfg.sanitize();

        let (old_rec, need_start, notify_tx, reload_tid, dir_changed) = {
            let mut st = self.0.lock().unwrap();
            let prev_running = st.running;
            if let Some(r) = new_running {
                st.running = r;
            }
            let now_running = st.running;

            let video_changed =
                new_cfg.video_params() != st.cfg.video_params() || now_running != prev_running;
            let keys_of =
                |c: &Config, run: bool| (GlobalAction::ALL.map(|a| c.hotkey(a)), c.enabled, run);
            let hotkey_changed = keys_of(&new_cfg, now_running) != keys_of(&st.cfg, prev_running);

            let dir_changed = new_cfg.output_dir != st.cfg.output_dir;
            st.cfg = new_cfg.clone();
            let should_record = st.running && st.cfg.enabled;

            let mut old_rec = None;
            let mut need_start = false;
            if !should_record {
                old_rec = st.rec.take();
                st.error = None;
                st.game = None;
                st.encoder = None;
            } else if video_changed || st.rec.is_none() {
                old_rec = st.rec.take();
                st.error = None;
                st.game = None;
                st.encoder = None;
                need_start = true;
            } else if let Some(r) = &st.rec {
                r.update(st.cfg.clone());
            }

            sync_tray_locked(&st);
            let reload_tid = if hotkey_changed && !st.hotkeys_suspended && st.hotkey_tid != 0 {
                Some(st.hotkey_tid)
            } else {
                None
            };
            (
                old_rec,
                need_start,
                st.ev_tx.clone(),
                reload_tid,
                dir_changed,
            )
        };

        // Drop previous recorder outside the mutex so Recorder::drop never deadlocks with notify.
        drop(old_rec);

        if need_start {
            let rec = Recorder::start(new_cfg.clone(), make_notify(notify_tx));
            let mut extra_rec = None;
            {
                let mut st = self.0.lock().unwrap();
                if st.running && st.cfg.enabled && st.rec.is_none() {
                    st.rec = Some(rec);
                } else {
                    extra_rec = Some(rec);
                }
            }
            drop(extra_rec);
        }

        if let Some(tid) = reload_tid {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_HOTKEY_RELOAD, WPARAM(0), LPARAM(0));
            }
        }

        if dir_changed {
            self.refresh_clips_count();
        }
        self.emit_config_and_state();
    }

    pub fn trigger_save(&self) {
        let st = self.0.lock().unwrap();
        if let Some(r) = &st.rec {
            r.save();
        }
    }

    pub fn perform_toggle_recording(&self, play_sound: bool) -> RecorderState {
        let (mut cfg, next_running) = {
            let st = self.0.lock().unwrap();
            let mut c = st.cfg.clone();
            if !st.running {
                c.enabled = true;
                (c, true)
            } else {
                c.enabled = !c.enabled;
                (c, true)
            }
        };
        cfg.sanitize();
        let _ = config::save(&cfg);
        self.apply_config(cfg.clone(), Some(next_running));
        if play_sound {
            if cfg.enabled {
                sound::play_resumed();
            } else {
                sound::play_paused();
            }
        }
        self.state_snapshot()
    }

    /// Frees the shared thumbnail-decoding GPU device while the gallery is hidden; the next
    /// cover decode recreates it.
    pub fn release_idle_gpu(&self) {
        library::release_d3d_manager();
    }

    /// Marks the process as exiting and wakes the shell's show thread. `ExitRequested` prevents
    /// the default exit while this flag is clear (tray mode), so every exit path goes through here
    /// first.
    pub fn begin_exit(&self) {
        let exiting = self.exiting();
        exiting.store(true, Ordering::Relaxed);
        instance::signal_show_event();
    }

    /// Stops the recorder, the hotkey thread, the capture flag and the update checker, closes the
    /// instance mutex and then asks the shell to exit the process.
    pub fn shutdown_core(&self) {
        self.begin_exit();
        let (old_rec, hotkey_tid, cancel_flag) = {
            let mut st = self.0.lock().unwrap();
            st.running = false;
            (st.rec.take(), st.hotkey_tid, st.capture_cancel.take())
        };
        // Wakes the background update checker immediately instead of letting it sleep out the
        // six-hour interval.
        self.signal_update_shutdown();
        if let Some(c) = cancel_flag {
            c.store(true, Ordering::Relaxed);
        }
        if hotkey_tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(hotkey_tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        drop(old_rec);
        self.release_instance_mutex();
        self.sink().request_exit();
    }

    /// Closes the single-instance mutex so the installed copy can acquire it during handoff.
    pub fn release_instance_mutex(&self) {
        if let Some(raw) = self.0.lock().unwrap().instance_mutex.take() {
            // Safe: the handle was stored by `instance::acquire_instance_mutex` and is taken once.
            unsafe { close_instance_mutex(raw) };
        }
    }

    pub fn spawn_hotkey_thread(&self) -> u32 {
        let shared = self.clone();
        let (tid_tx, tid_rx) = mpsc::sync_channel(1);
        let _ = std::thread::Builder::new()
            .name("clip-hotkeys".into())
            .spawn(move || unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                let tid = GetCurrentThreadId();
                let _ = tid_tx.send(tid);

                let (cfg, running, suspended) = {
                    let st = shared.0.lock().unwrap();
                    (st.cfg.clone(), st.running, st.hotkeys_suspended)
                };
                if !suspended {
                    let _ = register_hotkeys(&cfg, running);
                }

                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    match msg.message {
                        WM_HOTKEY => match GlobalAction::from_id(msg.wParam.0 as i32) {
                            Some(GlobalAction::SaveClip) => shared.trigger_save(),
                            Some(GlobalAction::ToggleRecording) => {
                                shared.perform_toggle_recording(true);
                            }
                            Some(GlobalAction::OpenFolder) => {
                                let dir = shared.output_dir();
                                open_explorer(&dir);
                            }
                            None => {}
                        },
                        WM_HOTKEY_RELOAD => {
                            let (cfg, running, suspended) = {
                                let st = shared.0.lock().unwrap();
                                (st.cfg.clone(), st.running, st.hotkeys_suspended)
                            };
                            if !suspended {
                                let _ = register_hotkeys(&cfg, running);
                            }
                        }
                        WM_HOTKEY_SUSPEND => {
                            if msg.wParam.0 == 1 {
                                unregister_all_hotkeys();
                            } else {
                                let (cfg, running) = {
                                    let st = shared.0.lock().unwrap();
                                    (st.cfg.clone(), st.running)
                                };
                                let _ = register_hotkeys(&cfg, running);
                            }
                        }
                        _ => {}
                    }
                }
                unregister_all_hotkeys();
            });
        tid_rx.recv().unwrap_or(0)
    }

    pub fn spawn_event_thread(&self, ev_rx: mpsc::Receiver<Event>) {
        let shared = self.clone();
        let _ = std::thread::Builder::new()
            .name("clip-events".into())
            .spawn(move || {
                for ev in ev_rx {
                    match ev {
                        Event::Started(enc) => {
                            {
                                let mut st = shared.0.lock().unwrap();
                                st.error = None;
                                st.encoder = Some(enc);
                                sync_tray_locked(&st);
                            }
                            shared.emit_state();
                        }
                        Event::Game(g) => {
                            {
                                let mut st = shared.0.lock().unwrap();
                                st.game = g;
                                sync_tray_locked(&st);
                            }
                            shared.emit_state();
                        }
                        Event::Saved(_) => {
                            shared.refresh_clips_count();
                            shared.emit_state();
                            let sink = shared.sink();
                            sink.emit_clips_changed();
                        }
                        Event::SaveFailed(e) => {
                            log(&format!("save failed: {e}"));
                        }
                        Event::Error(e) => {
                            {
                                let mut st = shared.0.lock().unwrap();
                                st.error = Some(e);
                                sync_tray_locked(&st);
                            }
                            shared.emit_state();
                        }
                    }
                }
            });
    }

    /// Uploads (or reuses) the share for `clip_path`, reporting progress to the UI.
    pub fn upload_or_get_clip(&self, clip_path: &Path) -> Result<(ShareResult, bool), String> {
        let snapshot = self.share_snapshot();
        let sink = self.sink();
        snapshot.upload_or_get_clip(clip_path, move |ev| sink.emit_clip_upload_state(ev))
    }

    // ---- domain operations, shared by every shell's command layer ----

    pub fn set_config(&self, mut cfg: Config) -> Result<FrontendConfig, String> {
        // `enabled`, `output_dir`, and `share_key` have dedicated operations and must never be
        // reverted by a settings save.
        {
            let st = self.0.lock().unwrap();
            cfg.enabled = st.cfg.enabled;
            cfg.output_dir = st.cfg.output_dir.clone();
            cfg.share_key = st.cfg.share_key.clone();
        }
        cfg.sanitize();
        if cfg.share_url.trim().is_empty() {
            cfg.share_url.clear();
        } else {
            cfg.share_url = share::normalize_base_url(&cfg.share_url)?;
        }
        config::save(&cfg).map_err(|e| format!("Failed to save config: {e}"))?;
        self.apply_config(cfg.clone(), None);
        Ok(FrontendConfig::from_config(&cfg))
    }

    /// Clones the live config, runs `mutate`, sanitizes, persists and applies it.
    fn update_saved_config(
        &self,
        new_running: Option<bool>,
        mutate: impl FnOnce(&mut Config),
    ) -> Result<Config, String> {
        let mut cfg = { self.0.lock().unwrap().cfg.clone() };
        mutate(&mut cfg);
        cfg.sanitize();
        config::save(&cfg).map_err(|e| format!("Failed to save config: {e}"))?;
        self.apply_config(cfg.clone(), new_running);
        Ok(cfg)
    }

    /// Write-only upload key: the value is never sent back to the UI, only `has_share_key`.
    pub fn set_share_key(&self, share_key: String) -> Result<FrontendConfig, String> {
        let key = share_key.trim();
        if key.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
            return Err("Upload key must be a single line.".into());
        }
        let cfg = self.update_saved_config(None, |cfg| cfg.share_key = key.to_string())?;
        Ok(FrontendConfig::from_config(&cfg))
    }

    /// Both halves of the share target, or the error every R2 admin call should surface.
    pub fn require_share_target(&self) -> Result<(String, String), String> {
        let st = self.0.lock().unwrap();
        if !is_share_configured(&st.cfg) {
            return Err("Set Share URL and Upload key first.".into());
        }
        Ok((st.cfg.share_url.clone(), st.cfg.share_key.clone()))
    }

    pub fn get_r2_stats(&self) -> Result<R2Stats, String> {
        let (share_url, share_key) = self.require_share_target()?;
        share::fetch_r2_stats(&share_url, &share_key)
    }

    pub fn set_r2_ttl(&self, ttl_seconds: u64) -> Result<u64, String> {
        let (share_url, share_key) = self.require_share_target()?;
        share::set_r2_ttl(&share_url, &share_key, ttl_seconds)
    }

    pub fn delete_all_r2_clips(&self, scope: Option<String>) -> Result<PurgeR2Result, String> {
        // Default to the caller's own clips: "all" is an Owner-only extra.
        let scope = scope.unwrap_or_else(|| "mine".to_string());
        let (share_url, share_key, base_url, shares) = {
            let st = self.0.lock().unwrap();
            if !is_share_configured(&st.cfg) {
                return Err("Set Share URL and Upload key first.".into());
            }
            (
                st.cfg.share_url.clone(),
                st.cfg.share_key.clone(),
                normalized_share_base(&st.cfg.share_url),
                st.shares.clone(),
            )
        };
        let result = share::delete_all_r2_clips(&share_url, &share_key, &scope)?;
        // Every clip this PC uploaded belongs to the caller, so both scopes invalidate the cached
        // links here. Local .mp4 files stay either way.
        shares.remove_for_base(&base_url);
        // Card share state is cached, so the gallery has to re-list to fall back to "Share link".
        self.sink().emit_clips_changed();
        Ok(result)
    }

    /// Imports a `clip-cf:` friend invite: saves its base URL and key, without echoing the key back.
    pub fn import_cf_invite(&self, invite: String) -> Result<FrontendConfig, String> {
        let (share_url, share_key) = share::decode_invite_code(&invite)?;
        let cfg = self.update_saved_config(None, |cfg| {
            cfg.share_url = share_url;
            cfg.share_key = share_key;
        })?;
        Ok(FrontendConfig::from_config(&cfg))
    }

    /// Mints a friend invite; the raw token stays here and only the invite code reaches the clipboard.
    pub fn create_r2_invite(&self, label: String, quota_bytes: u64) -> Result<R2Friend, String> {
        let (share_url, share_key) = self.require_share_target()?;
        let created = share::create_r2_invite(&share_url, &share_key, &label, quota_bytes)?;
        share::copy_to_clipboard(&created.invite_code)?;
        Ok(created.friend)
    }

    /// Revokes a friend invite, optionally deleting the clips that friend uploaded.
    pub fn revoke_r2_invite(
        &self,
        id: String,
        delete_clips: bool,
    ) -> Result<RevokeInviteResult, String> {
        let (share_url, share_key) = self.require_share_target()?;
        share::revoke_r2_invite(&share_url, &share_key, &id, delete_clips)
    }

    /// Forgets the saved Worker credentials, leaving the bucket and cached links untouched.
    pub fn disconnect_r2(&self) -> Result<FrontendConfig, String> {
        let cfg = self.update_saved_config(None, |cfg| {
            cfg.share_url.clear();
            cfg.share_key.clear();
        })?;
        Ok(FrontendConfig::from_config(&cfg))
    }

    pub fn start_recorder(&self) -> Result<RecorderState, String> {
        self.update_saved_config(Some(true), |cfg| cfg.enabled = true)?;
        Ok(self.state_snapshot())
    }

    pub fn pause_resume(&self) -> Result<RecorderState, String> {
        self.update_saved_config(Some(true), |cfg| cfg.enabled = !cfg.enabled)?;
        Ok(self.state_snapshot())
    }

    pub fn open_folder(&self) {
        if self.setup_pending() {
            return;
        }
        let dir = self.output_dir();
        open_explorer(&dir);
    }

    pub fn list_mics() -> Vec<MicDevice> {
        // `capture_devices` initializes MTA COM on the calling thread itself.
        audio::capture_devices()
            .into_iter()
            .map(|(id, name)| MicDevice { id, name })
            .collect()
    }

    pub fn set_mic_device(&self, device_id: String) -> Result<FrontendConfig, String> {
        let cfg = self.update_saved_config(None, |cfg| cfg.mic_device = device_id)?;
        Ok(FrontendConfig::from_config(&cfg))
    }

    pub fn test_sound(&self, volume: Option<u32>) {
        let vol = volume.unwrap_or_else(|| self.0.lock().unwrap().cfg.sound_volume);
        sound::play_saved(vol);
    }

    pub fn list_clips(&self) -> Vec<ClipEntry> {
        let (dir, share) = {
            let st = self.0.lock().unwrap();
            (st.cfg.output_dir.clone(), share_snapshot_of(&st))
        };
        // Canonicalize the folder once per scan: thumbnail keys and entry paths are then already
        // canonical, so no per-file `canonicalize`/`is_file` syscalls are needed.
        let Some(scan_dir) = canonicalize_plain(&dir) else {
            return Vec::new();
        };
        let clips = share.scan_clips(&scan_dir);
        // This scan already enumerated the folder: refresh the cached count here instead of
        // making the UI trigger a second, separate folder scan.
        let mut st = self.0.lock().unwrap();
        if st.cfg.output_dir == dir {
            st.clips_count = clips.len();
        }
        clips
    }

    /// Returns the cached (or freshly decoded) cover PNG bytes alongside clip metadata in a single
    /// disk read, avoiding a second read in the caller.
    pub fn get_clip_preview(&self, path: String) -> Result<(Option<Vec<u8>>, ClipPreview), String> {
        let (output_dir, thumbs) = {
            let st = self.0.lock().unwrap();
            (st.cfg.output_dir.clone(), st.thumbs.clone())
        };
        let clip_path = resolve_clip_in_dir(&output_dir, &path)?;
        match read_clip_thumb(&clip_path, &thumbs) {
            Ok((png, meta)) => Ok((png, clip_preview(path, &meta))),
            Err(e) => Ok((
                None,
                ClipPreview {
                    path,
                    duration_ms: None,
                    width: None,
                    height: None,
                    error: Some(e),
                },
            )),
        }
    }

    pub fn rename_clip(&self, path: String, new_name: String) -> Result<ClipEntry, String> {
        let (output_dir, share) = {
            let st = self.0.lock().unwrap();
            (st.cfg.output_dir.clone(), share_snapshot_of(&st))
        };
        let old_path = resolve_clip_in_dir(&output_dir, &path)?;
        let (old_meta, old_png) = thumb_cache_paths(&old_path);
        let new_path = library::rename_clip(&old_path, &new_name)?;
        let new_path = canonicalize_plain(&new_path).unwrap_or(new_path);
        migrate_thumb_cache(&old_meta, &old_png, &new_path);
        share.shares.migrate(&old_path, &new_path);
        share.thumbs.forget(&old_path);
        let entry = share
            .build_clip_entry_at(&new_path)
            .ok_or_else(|| "Renamed clip could not be read.".to_string())?;
        self.refresh_clips_count();
        self.emit_state();
        Ok(entry)
    }

    pub fn trim_clip(
        &self,
        path: String,
        start_ms: u64,
        end_ms: u64,
        replace: bool,
        on_progress: impl FnMut(f32),
    ) -> Result<ClipEntry, String> {
        let (output_dir, share) = {
            let st = self.0.lock().unwrap();
            (st.cfg.output_dir.clone(), share_snapshot_of(&st))
        };
        let clip_path = resolve_clip_in_dir(&output_dir, &path)?;
        // `replace` rewrites the clip in place; otherwise the trimmed copy gets a free `_trim` name.
        let dst = crate::trim::trimmed_copy_path(&clip_path);
        let out = crate::trim::trim_clip(&clip_path, &dst, start_ms, end_ms, replace, on_progress)?;
        // The source bytes changed either way (in place, or the clip is the new file), so its
        // cached cover and metadata are stale.
        remove_thumb_cache(&clip_path);
        share.thumbs.forget(&clip_path);
        share.thumbs.forget(&out);
        if replace {
            // The clip's bytes changed, so its old share link now serves the untrimmed video:
            // forget it locally and delete the uploaded object. R2 cleanup is best effort and
            // off-thread so a network failure never fails the local trim.
            if let Some(record) = share.shares.remove(&clip_path) {
                let base = normalized_share_base(&share.share_url);
                if share.configured && base == record.base_url.trim_end_matches('/') {
                    let (share_url, share_key, slug) =
                        (share.share_url.clone(), share.share_key.clone(), record.slug);
                    std::thread::spawn(move || {
                        if let Err(e) = crate::share::delete_r2_clip(&share_url, &share_key, &slug) {
                            log(&format!("Could not delete shared clip {slug} from R2: {e}"));
                        }
                    });
                }
            }
        }
        let out = canonicalize_plain(&out).unwrap_or(out);
        let entry = share
            .build_clip_entry_at(&out)
            .ok_or_else(|| "Trimmed clip could not be read.".to_string())?;
        self.refresh_clips_count();
        self.sink().emit_clips_changed();
        Ok(entry)
    }

    pub fn delete_clips(&self, paths: Vec<String>) -> DeleteClipsResult {
        let (output_dir, thumbs, shares) = {
            let st = self.0.lock().unwrap();
            (
                st.cfg.output_dir.clone(),
                st.thumbs.clone(),
                st.shares.clone(),
            )
        };
        let mut targets = Vec::with_capacity(paths.len());
        let mut failed = Vec::new();
        for raw in paths {
            match resolve_clip_in_dir(&output_dir, &raw) {
                Ok(p) => targets.push((raw, p)),
                Err(e) => {
                    let name = library::pretty_name(Path::new(&raw));
                    failed.push(DeleteClipFailure {
                        path: raw,
                        name,
                        error: e,
                    });
                }
            }
        }

        let mut deleted = Vec::new();
        for (raw, p) in targets {
            match library::recycle(&p) {
                Ok(()) => {
                    remove_thumb_cache(&p);
                    thumbs.forget(&p);
                    shares.remove(&p);
                    deleted.push(raw);
                }
                Err(e) => {
                    failed.push(DeleteClipFailure {
                        path: raw,
                        name: library::pretty_name(&p),
                        error: e.to_string(),
                    });
                }
            }
        }

        self.refresh_clips_count();
        self.emit_state();
        DeleteClipsResult { deleted, failed }
    }

    pub fn reveal_clip(&self, path: String) -> Result<(), String> {
        let output_dir = self.output_dir();
        let clip_path = resolve_clip_in_dir(&output_dir, &path)?;
        std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", clip_path.display()))
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Failed to open File Explorer: {e}"))
    }

    pub fn copy_clip_file(&self, path: String) -> Result<(), String> {
        let output_dir = self.output_dir();
        let clip_path = resolve_clip_in_dir(&output_dir, &path)?;
        share::copy_file_to_clipboard(&clip_path)
    }

    pub fn share_clip(&self, path: String) -> Result<ShareClipResult, String> {
        let (output_dir, share) = {
            let st = self.0.lock().unwrap();
            (st.cfg.output_dir.clone(), share_snapshot_of(&st))
        };
        if !share.configured {
            return Err("Set Share URL and Upload key in the Cloudflare tab first.".into());
        }
        let clip_path = resolve_clip_in_dir(&output_dir, &path)?;
        let (res, _) = self.upload_or_get_clip(&clip_path)?;
        let copied = share::copy_to_clipboard(&res.url).is_ok();
        Ok(ShareClipResult {
            url: res.url,
            slug: res.slug,
            copied,
        })
    }

    pub fn set_autostart(&self, on: bool) -> bool {
        autostart::set(on);
        let enabled = autostart::enabled();
        self.0.lock().unwrap().autostart = enabled;
        self.emit_state();
        enabled
    }

    /// Everything the install wizard's command does, except launching the installed copy and
    /// exiting this one: the shell owns both. `handoff` is set when the shell has to launch the
    /// installed executable and stop this process.
    pub fn install_app_core(
        &self,
        current_exe: PathBuf,
        install_dir: String,
        create_shortcut: bool,
        start_with_windows: bool,
    ) -> Result<InstallStep, String> {
        let target = PathBuf::from(install_dir.trim());
        let outcome =
            install::install_into(&current_exe, &target, create_shortcut, start_with_windows)?;

        if !outcome.in_place {
            return Ok(InstallStep {
                handoff: Some((outcome.installed_exe, outcome.installed_dir)),
            });
        }

        let cfg = outcome.config.clone();
        {
            let mut st = self.0.lock().unwrap();
            st.setup_pending = false;
            st.cfg = cfg.clone();
            st.running = cfg.enabled;
            st.clips_count = count_clips(&outcome.clips_dir);
            st.autostart = autostart::enabled();
            sync_tray_locked(&st);
        }
        let tid = self.spawn_hotkey_thread();
        self.0.lock().unwrap().hotkey_tid = tid;
        if cfg.enabled {
            let notify_tx = self.0.lock().unwrap().ev_tx.clone();
            let rec = Recorder::start(cfg.clone(), make_notify(notify_tx));
            self.0.lock().unwrap().rec = Some(rec);
        }
        log("clip installed & started");
        self.emit_config_and_state();
        // The setup path skipped the updater (nothing was installed yet); start it now.
        self.spawn_update_checker();
        Ok(InstallStep { handoff: None })
    }

    // ---- in-app updates ----

    pub fn perform_update_check(&self, manual: bool) -> update::UpdateStatus {
        let (etag, current_version) = {
            let mut st = self.0.lock().unwrap();
            if st.setup_pending || st.updates.busy {
                return st.updates.status.clone();
            }
            st.updates.busy = true;
            if manual {
                st.updates.status.phase = update::UpdatePhase::Checking;
                st.updates.status.error = None;
            }
            (
                st.updates.etag.clone(),
                st.updates.status.current_version.clone(),
            )
        };
        if manual {
            self.emit_update_status();
        }

        let result = update::check_for_update(
            update::RELEASES_LATEST_URL,
            &current_version,
            etag.as_deref(),
            false,
        );

        let status = {
            let mut st = self.0.lock().unwrap();
            let manager = &mut st.updates;
            manager.busy = false;
            match result {
                Ok(outcome) => {
                    manager.etag = outcome.etag;
                    match outcome.status {
                        update::CheckStatus::NotModified => {
                            if manager.info.is_some() {
                                // A 304 means the release we already found is still current; keep
                                // offering it instead of downgrading the status to UpToDate.
                                manager.status.phase = update::UpdatePhase::Available;
                                manager.status.error = None;
                            } else if manual {
                                manager.status.phase = update::UpdatePhase::UpToDate;
                                manager.status.error = None;
                            }
                        }
                        update::CheckStatus::UpToDate { latest } => {
                            manager.info = None;
                            manager.status.phase = update::UpdatePhase::UpToDate;
                            manager.status.latest_version = Some(latest);
                            manager.status.notes_url = None;
                            manager.status.error = None;
                        }
                        update::CheckStatus::Available(info) => {
                            manager.status.phase = update::UpdatePhase::Available;
                            manager.status.latest_version = Some(info.version.clone());
                            manager.status.notes_url = Some(info.notes_url.clone());
                            manager.status.error = None;
                            manager.info = Some(info);
                        }
                        update::CheckStatus::NotPublished => {
                            if manual {
                                manager.status.phase = update::UpdatePhase::Error;
                                manager.status.error =
                                    Some("No clip release is published yet.".into());
                            }
                        }
                        update::CheckStatus::Restricted => {
                            if manual {
                                manager.status.phase = update::UpdatePhase::Error;
                                manager.status.error = Some(
                                    "GitHub did not allow the update check (the repository may be private)."
                                        .into(),
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    if manual {
                        manager.status.phase = update::UpdatePhase::Error;
                        manager.status.error = Some(e);
                    }
                }
            }
            manager.status.clone()
        };

        self.sink().emit_update_status(status.clone());
        status
    }

    /// Manual "Check for updates": reports a clear status (or error) instead of failing silently.
    pub fn check_for_updates(&self) -> Result<update::UpdateStatus, String> {
        if self.setup_pending() {
            return Err("Finish setting up clip first.".to_string());
        }
        Ok(self.perform_update_check(true))
    }

    pub fn get_update_status(&self) -> update::UpdateStatus {
        self.0.lock().unwrap().updates.status.clone()
    }

    /// Downloads, verifies and installs the pending update. Blocking: call it off the UI thread.
    pub fn apply_update_blocking(
        &self,
        current_exe: &Path,
    ) -> Result<update::UpdateStatus, String> {
        let info = {
            let mut st = self.0.lock().unwrap();
            if st.setup_pending {
                return Err("Finish setting up clip first.".into());
            }
            if st.updates.busy {
                return Err("An update is already in progress.".into());
            }
            let Some(info) = st.updates.info.clone() else {
                return Err("No update is available yet.".into());
            };
            st.updates.busy = true;
            st.updates.status.phase = update::UpdatePhase::Downloading;
            st.updates.status.error = None;
            info
        };
        self.emit_update_status();

        let outcome = update::download_and_apply_update(current_exe, &info, false);

        let status = {
            let mut st = self.0.lock().unwrap();
            let manager = &mut st.updates;
            manager.busy = false;
            match &outcome {
                Ok(version) => {
                    manager.status.phase = update::UpdatePhase::Ready;
                    manager.status.latest_version = Some(version.clone());
                    manager.status.error = None;
                }
                Err(e) => {
                    manager.status.phase = update::UpdatePhase::Error;
                    manager.status.error = Some(e.clone());
                }
            }
            manager.status.clone()
        };
        self.sink().emit_update_status(status.clone());
        match outcome {
            Ok(_) => Ok(status),
            Err(e) => Err(e),
        }
    }

    fn emit_update_status(&self) {
        let status = self.0.lock().unwrap().updates.status.clone();
        self.sink().emit_update_status(status);
    }

    /// Checks shortly after launch and then every [`update::CHECK_INTERVAL`], waking at once on
    /// shutdown.
    pub fn spawn_update_checker(&self) {
        let shutdown = self.0.lock().unwrap().updates.shutdown_handle();
        let shared = self.clone();
        let _ = std::thread::Builder::new()
            .name("clip-update-check".into())
            .spawn(move || {
                if wait_for_update_shutdown(&shutdown, update::STARTUP_CHECK_DELAY) {
                    return;
                }
                loop {
                    shared.perform_update_check(false);
                    if wait_for_update_shutdown(&shutdown, update::CHECK_INTERVAL) {
                        return;
                    }
                }
            });
    }

    pub fn signal_update_shutdown(&self) {
        self.0.lock().unwrap().updates.signal_shutdown();
    }

    // ---- window placement, persisted by the shells ----

    pub fn window_state_path() -> PathBuf {
        app_dir().join("window.json")
    }

    pub fn load_window_geo() -> WindowGeometry {
        std::fs::read_to_string(Self::window_state_path())
            .ok()
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
    }

    /// Atomic write (temp file + rename, like `clip::config::save_to`). Losing the saved placement
    /// is never fatal, so failures are ignored. Callers skip it while setup is pending.
    pub fn save_window_geo(geo: WindowGeometry) {
        let path = Self::window_state_path();
        let Some(dir) = path.parent() else { return };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let tmp = dir.join("window.json.tmp");
        let Ok(json) = serde_json::to_string_pretty(&geo) else {
            return;
        };
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Result of [`SharedApp::install_app_core`]: the installed copy the shell has to launch when it
/// cannot keep running in place.
pub struct InstallStep {
    /// `(executable, working directory)` of the installed copy.
    pub handoff: Option<(PathBuf, PathBuf)>,
}

fn share_snapshot_of(st: &AppCore) -> ShareSnapshot {
    ShareSnapshot {
        configured: is_share_configured(&st.cfg),
        base_url: normalized_share_base(&st.cfg.share_url),
        share_url: st.cfg.share_url.clone(),
        share_key: st.cfg.share_key.clone(),
        thumbs: st.thumbs.clone(),
        shares: st.shares.clone(),
        uploads: st.uploads.clone(),
    }
}

pub fn build_state_snapshot(st: &AppCore) -> RecorderState {
    let idle_waiting = st.running
        && st.cfg.enabled
        && st.cfg.capture_mode == CaptureMode::GamesOnly
        && st.game.is_none();
    RecorderState {
        running: st.running,
        enabled: st.cfg.enabled,
        idle_waiting,
        seconds: st.cfg.seconds,
        clips_count: st.clips_count,
        hotkey_label: hotkey_name(st.cfg.hotkey_vk, st.cfg.hotkey_mods),
        game: st.game.clone(),
        error: st.error.clone(),
        encoder: st.encoder.clone(),
        autostart: st.autostart,
        app_dir: app_dir().display().to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// Pushes the current state to the shell's tray. Called with the state mutex held, so the sink
/// must never touch [`AppCore`].
fn sync_tray_locked(st: &AppCore) {
    let sink = st.sink.clone();
    sink.sync_tray(&build_state_snapshot(st), &st.cfg);
}

/// Preview payload with the clip's cached metadata.
fn clip_preview(path: String, meta: &ThumbMeta) -> ClipPreview {
    ClipPreview {
        path,
        duration_ms: Some(meta.duration_ms),
        width: Some(meta.width),
        height: Some(meta.height),
        error: None,
    }
}
