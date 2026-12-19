//! Tauri-agnostic application runtime: the state every UI shell drives, the background threads
//! that keep it current, and the domain operations the shell's commands delegate to.
//!
//! The only channel to a UI is [`AppSink`]: the shell decides how state, config, clip and update
//! events reach it, how the tray looks, and how the app window and process lifecycle work.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_HOTKEY, WM_QUIT,
};

use crate::app::clips::{
    canonicalize_plain, count_clips, is_share_configured, migrate_thumb_cache,
    normalized_share_base, read_clip_thumb, resolve_clip_in_dir, thumb_cache_paths, ClipEntry,
    ClipPreview, ClipUploadStateEvent, DeleteClipFailure, DeleteClipsResult, ShareClipResult,
    ShareSnapshot, ThumbStore, UploadTracker,
};
use crate::app::hotkeys::{
    register_hotkeys, unregister_all_hotkeys, WM_HOTKEY_RELOAD, WM_HOTKEY_SUSPEND,
};
use crate::app::instance::{self, close_instance_mutex};
use crate::app::keys::hotkey_name;
use crate::app::state::{
    make_notify, wait_for_update_shutdown, FrontendConfig, MicDevice, RecorderState, RecorderStatus,
    UpdateManagerState, WindowGeometry,
};
use crate::app::{autostart, install, update};
use crate::config::{self, CaptureMode, Config, GlobalAction};
use crate::library;
use crate::log::{app_dir, log};
use crate::record::audio;
use crate::record::recorder::{Event, Recorder};
use crate::share::{
    self, DeletedClips, PurgeScope, R2Friend, R2Stats, RevokeClips, ShareResult, ShareStore,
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
    /// Shells that support automatic handoff report their live tray visibility.
    fn update_in_background(&self) -> Option<bool> {
        None
    }
    fn request_exit(&self);
}

/// The global-hotkey message thread and whether its registrations are live. A thread id and its
/// registrations always travel together, so "suspended with no thread" cannot be represented.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Hotkeys {
    /// No thread yet: setup pending, or a tray-only run.
    #[default]
    Off,
    /// Thread owns the live registrations.
    Live(u32),
    /// Thread is up but every hotkey is unregistered, for a hotkey capture in Settings.
    Suspended(u32),
}

impl Hotkeys {
    /// Runtime id of the message thread, `0` while there is none.
    #[must_use]
    pub fn tid(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::Live(tid) | Self::Suspended(tid) => tid,
        }
    }

    fn is_suspended(self) -> bool {
        matches!(self, Self::Suspended(_))
    }

    /// This thread `tid`, flagged suspended or live. A thread id of `0` is `Off`.
    fn retag(tid: u32, suspended: bool) -> Self {
        match (tid, suspended) {
            (0, _) => Self::Off,
            (tid, false) => Self::Live(tid),
            (tid, true) => Self::Suspended(tid),
        }
    }
}

/// Values state snapshots need that must never be read from the disk or the registry while the
/// state lock is held.
#[derive(Default)]
pub struct Cached {
    pub clips_count: usize,
    pub autostart: bool,
}

pub struct AppCore {
    pub cfg: Config,
    pub running: bool,
    pub rec: Option<Recorder>,
    pub error: Option<String>,
    pub game: Option<String>,
    pub encoder: Option<String>,
    pub cached: Cached,
    pub thumbs: ThumbStore,
    /// Uploads remembered across restarts so an unchanged clip is never shared twice.
    pub shares: ShareStore,
    /// In-flight uploads: one leader per clip path, everyone else waits for its result.
    pub uploads: UploadTracker,
    pub hotkeys: Hotkeys,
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

impl AppCore {
    /// The snapshot every view renders from. Computed from cached values only, so it is safe to
    /// build while the state lock is held.
    #[must_use]
    pub fn state_snapshot(&self) -> RecorderState {
        let idle_waiting = self.running
            && self.cfg.enabled
            && self.cfg.capture_mode == CaptureMode::GamesOnly
            && self.game.is_none();
        let status = if !self.running {
            RecorderStatus::Closed
        } else if idle_waiting {
            RecorderStatus::WaitingForGame
        } else if self.cfg.enabled {
            RecorderStatus::Recording
        } else {
            RecorderStatus::Paused
        };
        RecorderState {
            status,
            seconds: self.cfg.seconds,
            clips_count: self.cached.clips_count,
            hotkey_label: hotkey_name(self.cfg.hotkey_vk, self.cfg.hotkey_mods),
            game: self.game.clone(),
            error: self.error.clone(),
            encoder: self.encoder.clone(),
            autostart: self.cached.autostart,
            app_dir: app_dir().display().to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    /// Upload store view of the current config, for the gallery and the share operations.
    #[must_use]
    pub fn share_snapshot(&self) -> ShareSnapshot {
        ShareSnapshot {
            configured: is_share_configured(&self.cfg),
            base_url: normalized_share_base(&self.cfg.share_url),
            share_url: self.cfg.share_url.clone(),
            share_key: self.cfg.share_key.clone(),
            thumbs: self.thumbs.clone(),
            shares: self.shares.clone(),
            uploads: self.uploads.clone(),
        }
    }

    /// Forgets what the previous recorder reported: call it whenever the recorder stops.
    fn clear_recorder(&mut self) {
        self.error = None;
        self.game = None;
        self.encoder = None;
    }

    /// Pushes the current state to the shell's tray. Called with the state mutex held, so the sink
    /// must never touch [`AppCore`].
    fn sync_tray(&self) {
        let sink = self.sink.clone();
        sink.sync_tray(&self.state_snapshot(), &self.cfg);
    }
}

#[derive(Clone)]
pub struct SharedApp(pub Arc<Mutex<AppCore>>);

impl SharedApp {
    #[must_use]
    pub fn new(core: AppCore) -> Self {
        Self(Arc::new(Mutex::new(core)))
    }

    /// The app state. A poisoned lock is recovered instead of panicking: a writer that panicked in
    /// one command must not wedge the recorder, the hotkeys and the shell for good.
    pub fn lock(&self) -> MutexGuard<'_, AppCore> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn sink(&self) -> Arc<dyn AppSink> {
        self.lock().sink.clone()
    }

    #[must_use]
    pub fn setup_pending(&self) -> bool {
        self.lock().setup_pending
    }

    #[must_use]
    pub fn exiting(&self) -> Arc<AtomicBool> {
        self.lock().exiting.clone()
    }

    #[must_use]
    pub fn output_dir(&self) -> PathBuf {
        self.lock().cfg.output_dir.clone()
    }

    /// Clips folder plus the upload stores: every clip operation needs both, and neither may be
    /// read again while disk or network work runs.
    fn share_ctx(&self) -> (PathBuf, ShareSnapshot) {
        let st = self.lock();
        (st.cfg.output_dir.clone(), st.share_snapshot())
    }

    #[must_use]
    pub fn share_snapshot(&self) -> ShareSnapshot {
        self.lock().share_snapshot()
    }

    #[must_use]
    pub fn state_snapshot(&self) -> RecorderState {
        self.lock().state_snapshot()
    }

    pub fn emit_state(&self) {
        let (sink, snapshot) = {
            let st = self.lock();
            (st.sink.clone(), st.state_snapshot())
        };
        sink.emit_state(snapshot);
    }

    pub fn emit_config_and_state(&self) {
        let (sink, cfg, snapshot) = {
            let st = self.lock();
            (
                st.sink.clone(),
                FrontendConfig::from_config(&st.cfg),
                st.state_snapshot(),
            )
        };
        sink.emit_config_and_state(cfg, snapshot);
    }

    pub fn emit_clips_changed(&self) {
        self.sink().emit_clips_changed();
    }

    /// Rescans the clips folder outside the state lock and refreshes the cached count used by
    /// [`AppCore::state_snapshot`] (which must never touch the disk while holding the mutex).
    pub fn refresh_clips_count(&self) {
        let dir = self.output_dir();
        let count = count_clips(&dir);
        let mut st = self.lock();
        if st.cfg.output_dir == dir {
            st.cached.clips_count = count;
        }
    }

    pub fn apply_config(&self, mut new_cfg: Config, new_running: Option<bool>) {
        new_cfg.sanitize();
        let plan = self.plan_config(new_cfg, new_running);
        // Drop the previous recorder outside the mutex so Recorder::drop never deadlocks with
        // notify.
        drop(plan.old_rec);
        if plan.start {
            self.spawn_recorder_for(plan.cfg);
        }
        if let Some(tid) = plan.reload_tid {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_HOTKEY_RELOAD, WPARAM(0), LPARAM(0));
            }
        }
        if plan.dir_changed {
            self.refresh_clips_count();
        }
        self.emit_config_and_state();
    }

    /// Applies a config change to the state and reports what has to happen outside the lock.
    fn plan_config(&self, cfg: Config, running: Option<bool>) -> ConfigPlan {
        let mut st = self.lock();
        let was_running = st.running;
        if let Some(running) = running {
            st.running = running;
        }
        let is_running = st.running;

        let video_changed = cfg.video_params() != st.cfg.video_params() || is_running != was_running;
        let keys_of =
            |c: &Config, run: bool| (GlobalAction::ALL.map(|a| c.hotkey(a)), c.enabled, run);
        let hotkey_changed = keys_of(&cfg, is_running) != keys_of(&st.cfg, was_running);
        let dir_changed = cfg.output_dir != st.cfg.output_dir;

        st.cfg.clone_from(&cfg);
        let should_record = st.running && st.cfg.enabled;
        let restart = should_record && (video_changed || st.rec.is_none());
        let old_rec = if should_record && !restart {
            // Same format: the running recorder just takes the new settings.
            if let Some(r) = &st.rec {
                r.update(st.cfg.clone());
            }
            None
        } else {
            st.clear_recorder();
            st.rec.take()
        };
        st.sync_tray();
        let reload_tid = if hotkey_changed && !st.hotkeys.is_suspended() {
            Some(st.hotkeys.tid()).filter(|&tid| tid != 0)
        } else {
            None
        };
        ConfigPlan { cfg, old_rec, start: restart, reload_tid, dir_changed }
    }

    /// Builds a recorder for `cfg` and keeps it only if the app still wants to record: the config
    /// may have changed again while the recorder was being created.
    fn spawn_recorder_for(&self, cfg: Config) {
        let notify_tx = self.lock().ev_tx.clone();
        let rec = Recorder::start(cfg, make_notify(notify_tx));
        let mut st = self.lock();
        if st.running && st.cfg.enabled && st.rec.is_none() {
            st.rec = Some(rec);
        } else {
            // Never drop a recorder under the state lock.
            drop(st);
            drop(rec);
        }
    }

    pub fn trigger_save(&self) {
        let mut st = self.lock();
        if st.updates.activity.can_save() && st.rec.as_ref().is_some_and(Recorder::save) {
            st.updates.activity.saves += 1;
        }
    }

    pub fn perform_toggle_recording(&self, play_sound: bool) {
        let mut cfg = {
            let st = self.lock();
            let mut cfg = st.cfg.clone();
            // A closed recorder has to start recording; a running one just flips.
            cfg.enabled = !st.running || !cfg.enabled;
            cfg
        };
        cfg.sanitize();
        let _ = config::save(&cfg);
        let enabled = cfg.enabled;
        self.apply_config(cfg, Some(true));
        if play_sound {
            if enabled {
                sound::play_resumed();
            } else {
                sound::play_paused();
            }
        }
    }

    /// Frees the shared thumbnail-decoding GPU device while the gallery is hidden; the next cover
    /// decode recreates it.
    pub fn release_idle_gpu(&self) {
        library::release_d3d_manager();
    }

    /// Marks the process as exiting and wakes the shell's show thread. `ExitRequested` prevents the
    /// default exit while this flag is clear (tray mode), so every exit path goes through here
    /// first.
    pub fn begin_exit(&self) {
        self.exiting().store(true, Ordering::Relaxed);
        instance::signal_show_event();
    }

    /// Stops the recorder, the hotkey thread, the capture flag and the update checker, closes the
    /// instance mutex and then asks the shell to exit the process.
    pub fn shutdown_core(&self) {
        self.begin_exit();
        let (old_rec, hotkey_tid, cancel_flag) = {
            let mut st = self.lock();
            st.running = false;
            (st.rec.take(), st.hotkeys.tid(), st.capture_cancel.take())
        };
        // Wakes the background update checker immediately instead of letting it sleep out the
        // polling interval.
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
        if let Some(raw) = self.lock().instance_mutex.take() {
            // Safe: the handle was stored by `instance::acquire_instance_mutex` and is taken once.
            unsafe { close_instance_mutex(raw) };
        }
    }

    /// Registers the global hotkeys from the live config, unless a hotkey capture has them
    /// suspended.
    fn reload_hotkeys(&self) {
        let (cfg, running, suspended) = {
            let st = self.lock();
            (st.cfg.clone(), st.running, st.hotkeys.is_suspended())
        };
        if !suspended {
            let _ = register_hotkeys(&cfg, running);
        }
    }

    /// Starts a hotkey capture: unregisters the global hotkeys and hands back the flag the capture
    /// thread polls plus the message thread to post the suspend to (`0` when there is none).
    #[must_use]
    pub fn begin_hotkey_capture(&self) -> (Arc<AtomicBool>, u32) {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut st = self.lock();
        if let Some(prev) = st.capture_cancel.replace(cancel.clone()) {
            prev.store(true, Ordering::Relaxed);
        }
        let hotkeys = st.hotkeys;
        st.hotkeys = Hotkeys::retag(hotkeys.tid(), true);
        let tid = st.hotkeys.tid();
        (cancel, tid)
    }

    /// Ends a hotkey capture, waking any thread still polling for a key, and puts the global
    /// hotkeys back on the keyboard.
    #[must_use]
    pub fn end_hotkey_capture(&self) -> (Option<Arc<AtomicBool>>, u32) {
        let mut st = self.lock();
        let cancel = st.capture_cancel.take();
        st.hotkeys = Hotkeys::retag(st.hotkeys.tid(), false);
        (cancel, st.hotkeys.tid())
    }

    /// Starts the hotkey message thread and remembers where to post to it.
    pub fn spawn_hotkey_thread(&self) {
        let (tid_tx, tid_rx) = mpsc::sync_channel(1);
        spawn_thread("clip-hotkeys", self.clone(), move |shared| hotkey_thread(&shared, &tid_tx));
        let tid = tid_rx.recv().unwrap_or(0);
        self.lock().hotkeys = Hotkeys::retag(tid, false);
    }

    pub fn spawn_event_thread(&self, ev_rx: mpsc::Receiver<Event>) {
        spawn_thread("clip-events", self.clone(), move |shared| {
            for ev in ev_rx {
                shared.apply_event(ev);
            }
        });
    }

    /// Folds one recorder event into the state and forwards it to the shell.
    fn apply_event(&self, ev: Event) {
        if matches!(ev, Event::Saved(_) | Event::SaveFailed(_)) {
            let mut st = self.lock();
            let saves = &mut st.updates.activity.saves;
            *saves = saves.saturating_sub(1);
        }
        match ev {
            Event::Started(enc) => self.patch(|st| {
                st.error = None;
                st.encoder = Some(enc);
            }),
            Event::Game(game) => self.patch(|st| st.game = game),
            Event::Error(e) => self.patch(|st| st.error = Some(e)),
            Event::SaveFailed(e) => {
                log(&format!("save failed: {e}"));
                return;
            }
            Event::Saved(_) => {
                self.refresh_clips_count();
                self.emit_state();
                self.emit_clips_changed();
                return;
            }
        }
        self.emit_state();
    }

    /// Mutates the state under one lock and pushes the result to the tray.
    fn patch(&self, f: impl FnOnce(&mut AppCore)) {
        let mut st = self.lock();
        f(&mut st);
        st.sync_tray();
    }

    /// Uploads (or reuses) the share for `clip_path`, reporting progress to the UI.
    /// # Errors
    /// Fails when the upload fails, or a concurrent upload of the same clip failed.
    pub fn upload_or_get_clip(&self, clip_path: &Path) -> Result<(ShareResult, bool), String> {
        let snapshot = self.share_snapshot();
        let sink = self.sink();
        snapshot.upload_or_get_clip(clip_path, move |ev| sink.emit_clip_upload_state(ev))
    }

    // ---- domain operations, shared by every shell's command layer ----

    /// # Errors
    /// Fails when the Share URL is not valid or the config cannot be saved.
    pub fn set_config(&self, mut cfg: Config) -> Result<FrontendConfig, String> {
        {
            let st = self.lock();
            // `enabled`, `output_dir`, and `share_key` have dedicated operations and must never be
            // reverted by a settings save.
            cfg.enabled = st.cfg.enabled;
            cfg.output_dir.clone_from(&st.cfg.output_dir);
            cfg.share_key.clone_from(&st.cfg.share_key);
        }
        cfg.sanitize();
        if cfg.share_url.trim().is_empty() {
            cfg.share_url.clear();
        } else {
            cfg.share_url = share::normalize_base_url(&cfg.share_url)?;
        }
        self.save_and_apply(cfg, None)
    }

    /// Persists `cfg`, applies it and returns the redacted view the UI renders.
    fn save_and_apply(&self, mut cfg: Config, new_running: Option<bool>) -> Result<FrontendConfig, String> {
        cfg.sanitize();
        config::save(&cfg).map_err(|e| format!("Failed to save config: {e}"))?;
        let frontend = FrontendConfig::from_config(&cfg);
        self.apply_config(cfg, new_running);
        Ok(frontend)
    }

    /// Clones the live config, runs `mutate`, then persists and applies it.
    fn update_saved_config(
        &self,
        new_running: Option<bool>,
        mutate: impl FnOnce(&mut Config),
    ) -> Result<FrontendConfig, String> {
        let mut cfg = self.lock().cfg.clone();
        mutate(&mut cfg);
        self.save_and_apply(cfg, new_running)
    }

    /// Write-only upload key: the value is never sent back to the UI, only `has_share_key`.
    /// # Errors
    /// Fails when the key spans several lines or the config cannot be saved.
    pub fn set_share_key(&self, share_key: &str) -> Result<FrontendConfig, String> {
        let key = share_key.trim();
        if key.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
            return Err("Upload key must be a single line.".into());
        }
        self.update_saved_config(None, |cfg| cfg.share_key = key.to_string())
    }

    /// Both halves of the share target, or the error every R2 admin call should surface.
    /// # Errors
    /// Fails while the Share URL or the Upload key is unset.
    pub fn require_share_target(&self) -> Result<(String, String), String> {
        let st = self.lock();
        if !is_share_configured(&st.cfg) {
            return Err("Set Share URL and Upload key first.".into());
        }
        Ok((st.cfg.share_url.clone(), st.cfg.share_key.clone()))
    }

    /// # Errors
    /// Fails when the share target is unset or the Worker request fails.
    pub fn get_r2_stats(&self) -> Result<R2Stats, String> {
        let (share_url, share_key) = self.require_share_target()?;
        let stats = share::fetch_r2_stats(&share_url, &share_key)?;
        let shares = self.lock().shares.clone();
        let app = self.clone();
        // Keep the storage panel responsive even for a large upload history.
        std::thread::spawn(move || {
            if shares.reconcile(&normalized_share_base(&share_url), &share_key).is_ok_and(|n| n > 0) {
                app.emit_clips_changed();
            }
        });
        Ok(stats)
    }

    /// # Errors
    /// Fails when the share target is unset or the Worker request fails.
    pub fn set_r2_ttl(&self, ttl_seconds: u64) -> Result<u64, String> {
        let (share_url, share_key) = self.require_share_target()?;
        share::set_r2_ttl(&share_url, &share_key, ttl_seconds)
    }

    /// # Errors
    /// Fails when the share target is unset or the Worker request fails.
    pub fn delete_all_r2_clips(&self, scope: PurgeScope) -> Result<DeletedClips, String> {
        let (share_url, share_key, base_url, shares) = {
            let st = self.lock();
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
        let result = share::delete_all_r2_clips(&share_url, &share_key, scope)?;
        // Every clip this PC uploaded belongs to the caller, so both scopes invalidate the cached
        // links here. Local .mp4 files stay either way.
        shares.remove_for_base(&base_url);
        // Card share state is cached, so the gallery has to re-list to fall back to "Share link".
        self.emit_clips_changed();
        Ok(result)
    }

    /// Imports a `clip-cf:` friend invite: saves its base URL and key, without echoing the key back.
    /// # Errors
    /// Fails when the invite code is malformed or the config cannot be saved.
    pub fn import_cf_invite(&self, invite: &str) -> Result<FrontendConfig, String> {
        let (share_url, share_key) = share::decode_invite_code(invite)?;
        self.update_saved_config(None, move |cfg| {
            cfg.share_url = share_url;
            cfg.share_key = share_key;
        })
    }

    /// Mints a friend invite; the raw token stays here and only the invite code reaches the
    /// clipboard.
    /// # Errors
    /// Fails when the share target is unset, the Worker refuses, or the clipboard write fails.
    pub fn create_r2_invite(&self, label: &str, quota_bytes: u64) -> Result<R2Friend, String> {
        let (share_url, share_key) = self.require_share_target()?;
        let created = share::create_r2_invite(&share_url, &share_key, label, quota_bytes)?;
        share::copy_to_clipboard(&created.invite_code)?;
        Ok(created.friend)
    }

    /// Revokes a friend invite, optionally deleting the clips that friend uploaded.
    /// # Errors
    /// Fails when the share target is unset or the Worker request fails.
    pub fn revoke_r2_invite(&self, id: &str, clips: RevokeClips) -> Result<DeletedClips, String> {
        let (share_url, share_key) = self.require_share_target()?;
        share::revoke_r2_invite(&share_url, &share_key, id, clips)
    }

    /// Saves a normalized Share URL (an empty value disconnects), never echoing the upload key.
    /// # Errors
    /// Fails when the URL is not valid or the config cannot be saved.
    pub fn set_share_url(&self, share_url: &str) -> Result<FrontendConfig, String> {
        let url = if share_url.trim().is_empty() {
            String::new()
        } else {
            share::normalize_base_url(share_url)?
        };
        self.update_saved_config(None, move |cfg| cfg.share_url = url)
    }

    /// Forgets the saved Worker credentials, leaving the bucket and cached links untouched.
    /// # Errors
    /// Fails when the config cannot be saved.
    pub fn disconnect_r2(&self) -> Result<FrontendConfig, String> {
        self.update_saved_config(None, |cfg| {
            cfg.share_url.clear();
            cfg.share_key.clear();
        })
    }

    /// # Errors
    /// Fails when the config cannot be saved.
    pub fn start_recorder(&self) -> Result<RecorderState, String> {
        self.update_saved_config(Some(true), |cfg| cfg.enabled = true)?;
        Ok(self.state_snapshot())
    }

    /// # Errors
    /// Fails when the config cannot be saved.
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

    #[must_use]
    pub fn list_mics() -> Vec<MicDevice> {
        // `capture_devices` initializes MTA COM on the calling thread itself.
        audio::capture_devices()
            .into_iter()
            .map(|(id, name)| MicDevice { id, name })
            .collect()
    }

    /// # Errors
    /// Fails when the config cannot be saved.
    pub fn set_mic_device(&self, device_id: &str) -> Result<FrontendConfig, String> {
        let device = device_id.to_owned();
        self.update_saved_config(None, |cfg| cfg.mic_device = device)
    }

    pub fn test_sound(&self, volume: Option<u32>) {
        let vol = volume.unwrap_or_else(|| self.lock().cfg.sound_volume);
        sound::play_saved(vol);
    }

    #[must_use]
    pub fn player_audio(&self) -> (f32, bool) {
        let st = self.lock();
        (st.cfg.player_volume as f32 / 100.0, st.cfg.player_muted)
    }

    pub fn set_player_audio(&self, volume: f32, muted: bool) {
        let vol = (volume.clamp(0.0, 1.0) * 100.0).round() as u32;
        let mut st = self.lock();
        if st.cfg.player_volume == vol && st.cfg.player_muted == muted {
            return;
        }
        st.cfg.player_volume = vol;
        st.cfg.player_muted = muted;
        let _ = crate::config::save(&st.cfg);
    }

    #[must_use]
    pub fn list_clips(&self) -> Vec<ClipEntry> {
        let (dir, share) = self.share_ctx();
        // Canonicalize the folder once per scan: thumbnail keys and entry paths are then already
        // canonical, so no per-file `canonicalize`/`is_file` syscalls are needed.
        let Some(scan_dir) = canonicalize_plain(&dir) else {
            return Vec::new();
        };
        let clips = share.scan_clips(&scan_dir);
        // This scan already enumerated the folder: refresh the cached count here instead of
        // making the UI trigger a second, separate folder scan.
        let mut st = self.lock();
        if st.cfg.output_dir == dir {
            st.cached.clips_count = clips.len();
        }
        clips
    }

    /// Returns the cached (or freshly decoded) cover PNG bytes alongside clip metadata in a single
    /// disk read, avoiding a second read in the caller.
    /// # Errors
    /// Fails when the path is not a clip inside the clips folder.
    pub fn get_clip_preview(&self, path: &str) -> Result<ClipPreviewPayload, String> {
        let (output_dir, thumbs) = {
            let st = self.lock();
            (st.cfg.output_dir.clone(), st.thumbs.clone())
        };
        let clip_path = resolve_clip_in_dir(&output_dir, path)?;
        Ok(match read_clip_thumb(&clip_path, &thumbs) {
            Ok((png, meta)) => (png, ClipPreview::of(path.to_owned(), &meta)),
            Err(e) => (None, ClipPreview::failed(path.to_owned(), e)),
        })
    }

    /// # Errors
    /// Fails when the clip cannot be resolved or the rename fails.
    pub fn rename_clip(&self, path: &str, new_name: &str) -> Result<ClipEntry, String> {
        let (output_dir, share) = self.share_ctx();
        let old_path = resolve_clip_in_dir(&output_dir, path)?;
        let (old_meta, old_png) = thumb_cache_paths(&old_path);
        let new_path = library::rename_clip(&old_path, new_name)?;
        let new_path = canonicalize_plain(&new_path).unwrap_or(new_path);
        migrate_thumb_cache(&old_meta, &old_png, &new_path);
        share.rename_share(&old_path, &new_path);
        share.thumbs.forget(&old_path);
        let entry = share
            .build_clip_entry_at(&new_path)
            .ok_or_else(|| "Renamed clip could not be read.".to_string())?;
        self.refresh_clips_count();
        self.emit_state();
        Ok(entry)
    }

    /// # Errors
    /// Fails when the clip cannot be resolved, the range is invalid, or the export fails.
    pub fn trim_clip(
        &self,
        path: &str,
        start_ms: u64,
        end_ms: u64,
        replace: bool,
        on_progress: impl FnMut(f32),
    ) -> Result<ClipEntry, String> {
        let (output_dir, share) = self.share_ctx();
        let clip_path = resolve_clip_in_dir(&output_dir, path)?;
        // `replace` rewrites the clip in place; otherwise the trimmed copy gets a free `_trim` name.
        let dst = crate::trim::trimmed_copy_path(&clip_path);
        let out = crate::trim::trim_clip(&clip_path, &dst, start_ms, end_ms, replace, on_progress)?;
        // The source bytes changed either way (in place, or the clip is the new file), so its
        // cached cover and metadata are stale.
        share.forget_thumb(&clip_path);
        share.forget_thumb(&out);
        if replace {
            discard_share(&share, &clip_path);
        }
        let out = canonicalize_plain(&out).unwrap_or(out);
        let entry = share
            .build_clip_entry_at(&out)
            .ok_or_else(|| "Trimmed clip could not be read.".to_string())?;
        self.refresh_clips_count();
        self.emit_clips_changed();
        Ok(entry)
    }

    #[must_use]
    pub fn delete_clips(&self, paths: Vec<String>) -> DeleteClipsResult {
        let (output_dir, share) = self.share_ctx();
        let mut result = DeleteClipsResult { deleted: Vec::new(), failed: Vec::new() };
        for raw in paths {
            let recycled = resolve_clip_in_dir(&output_dir, &raw)
                .and_then(|clip| library::recycle(&clip).map(|()| clip).map_err(|e| e.to_string()));
            match recycled {
                Ok(clip) => {
                    share.forget_clip(&clip);
                    result.deleted.push(raw);
                }
                Err(error) => result.failed.push(DeleteClipFailure::new(raw, error)),
            }
        }
        self.refresh_clips_count();
        self.emit_state();
        result
    }

    /// # Errors
    /// Fails when the clip cannot be resolved or File Explorer cannot start.
    pub fn reveal_clip(&self, path: &str) -> Result<(), String> {
        let output_dir = self.output_dir();
        let clip_path = resolve_clip_in_dir(&output_dir, path)?;
        std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", clip_path.display()))
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Failed to open File Explorer: {e}"))
    }

    /// # Errors
    /// Fails when the clip cannot be resolved or reaches the clipboard.
    pub fn copy_clip_file(&self, path: &str) -> Result<(), String> {
        let output_dir = self.output_dir();
        let clip_path = resolve_clip_in_dir(&output_dir, path)?;
        share::copy_file_to_clipboard(&clip_path)
    }

    /// # Errors
    /// Fails when sharing is unset, the clip cannot be resolved, or the upload fails.
    pub fn share_clip(&self, path: &str) -> Result<ShareClipResult, String> {
        let (output_dir, share) = self.share_ctx();
        if !share.configured {
            return Err("Set Share URL and Upload key in the Cloudflare tab first.".into());
        }
        let clip_path = resolve_clip_in_dir(&output_dir, path)?;
        let (res, _) = self.upload_or_get_clip(&clip_path)?;
        let copied = share::copy_to_clipboard(&res.url).is_ok();
        Ok(ShareClipResult { url: res.url, slug: res.slug, copied })
    }

    #[must_use]
    pub fn set_autostart(&self, on: bool) -> bool {
        autostart::set(on);
        let enabled = autostart::enabled();
        self.lock().cached.autostart = enabled;
        self.emit_state();
        enabled
    }

    /// Everything the install wizard's command does, except launching the installed copy and
    /// exiting this one: the shell owns both. `Some((exe, dir))` means the shell has to launch the
    /// installed executable and stop this process.
    /// # Errors
    /// Fails when the install folder is unusable or the executable cannot be copied.
    pub fn install_app_core(
        &self,
        current_exe: &Path,
        req: &InstallRequest,
    ) -> Result<Option<Handoff>, String> {
        let target = PathBuf::from(req.dir.trim());
        let outcome = install::install_into(
            current_exe,
            &target,
            install::InstallOptions { create_shortcut: req.shortcut, start_with_windows: req.start_with_windows },
        )?;

        if outcome.mode == install::InstallMode::Copied {
            return Ok(Some((outcome.installed_exe, outcome.installed_dir)));
        }

        let cfg = {
            let mut st = self.lock();
            st.setup_pending = false;
            st.cfg.clone_from(&outcome.config);
            st.running = st.cfg.enabled;
            st.cached.clips_count = count_clips(&outcome.clips_dir);
            st.cached.autostart = autostart::enabled();
            st.sync_tray();
            st.cfg.clone()
        };
        self.spawn_hotkey_thread();
        if cfg.enabled {
            self.spawn_recorder_for(cfg);
        }
        log("clip installed & started");
        self.emit_config_and_state();
        // The setup path skipped the updater (nothing was installed yet); start it now.
        self.spawn_update_checker();
        Ok(None)
    }

    // ---- in-app updates ----

    #[must_use]
    pub fn perform_update_check(&self, manual: bool) -> update::UpdateStatus {
        let Some((etag, current_version)) = self.begin_update_task(manual) else {
            return self.get_update_status();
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
        let sink = self.sink();
        let automatic = sink.update_in_background().is_some();
        let mut download = None;
        let status = {
            let mut st = self.lock();
            let manager = &mut st.updates;
            manager.busy = false;
            if let Ok(outcome) = &result {
                manager.etag.clone_from(&outcome.etag);
                match &outcome.status {
                    update::CheckStatus::Available(info) => {
                        manager.info = Some(info.clone());
                        if automatic {
                            download = Some(info.clone());
                        }
                    }
                    update::CheckStatus::UpToDate => manager.info = None,
                    _ => {}
                }
            }
            if download.is_some() {
                // Retain ownership across discovery and download so a manual check cannot race.
                manager.busy = true;
                manager.status.state = update::UpdateState::Downloading;
            } else {
                manager.status = manager.status.after_check(&result, manual);
            }
            manager.status.clone()
        };
        if let Some(info) = download {
            return self.apply_update(info, |info| self.auto_restart(info))
                .unwrap_or_else(|_| self.get_update_status());
        }
        sink.emit_update_status(status.clone());
        status
    }

    /// Claims the update manager for one check or download. `None` means it may not start: the
    /// wizard is still pending, or another task is in flight.
    fn begin_update_task(&self, manual: bool) -> Option<(Option<String>, String)> {
        let mut st = self.lock();
        if st.setup_pending || st.updates.busy || st.exiting.load(Ordering::Relaxed) {
            return None;
        }
        st.updates.busy = true;
        if manual {
            st.updates.status.state = update::UpdateState::Checking;
        }
        Some((st.updates.etag.clone(), st.updates.status.current_version.clone()))
    }

    /// Manual "Check for updates": reports a clear status (or error) instead of failing silently.
    /// # Errors
    /// Fails while setup is pending.
    pub fn check_for_updates(&self) -> Result<update::UpdateStatus, String> {
        if self.setup_pending() {
            return Err("Finish setting up clip first.".to_string());
        }
        Ok(self.perform_update_check(true))
    }

    #[must_use]
    pub fn get_update_status(&self) -> update::UpdateStatus {
        self.lock().updates.status.clone()
    }

    /// Downloads, verifies and installs the pending update. Blocking: call it off the UI thread.
    /// # Errors
    /// Fails when no update is available, one is already in flight, or it cannot be installed.
    pub fn apply_update_blocking(
        &self,
        current_exe: &Path,
    ) -> Result<update::UpdateStatus, String> {
        self.apply_update(self.begin_update_download()?, |info| update::download_and_apply_update(current_exe, info, false))
    }

    fn auto_restart(&self, info: &update::UpdateInfo) -> Result<String, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        if matches!(info.checksum, update::Checksum::Inline(_)) {
            return Err("Waiting for the clip.exe.sha256 release asset.".into());
        }
        let bytes = update::download_verified(info, false)?;
        let shutdown = self.lock().updates.shutdown_handle();
        loop {
            {
                let mut st = self.lock();
                if st.exiting.load(Ordering::Relaxed) {
                    return Err("Shutting down.".into());
                }
                if st.updates.activity.claim_restart() {
                    break;
                }
            }
            if wait_for_update_shutdown(&shutdown, std::time::Duration::from_millis(250)) {
                return Err("Shutting down.".into());
            }
        }
        let hidden = self.sink().update_in_background().unwrap_or(false);
        if let Err(error) = update::install_and_restart(&exe, &bytes, hidden, |cmd| cmd.spawn().map(drop)) {
            self.lock().updates.activity.cancel_restart();
            return Err(error);
        }
        self.shutdown_core();
        Ok(info.version.clone())
    }

    fn apply_update(
        &self,
        info: update::UpdateInfo,
        install: impl FnOnce(&update::UpdateInfo) -> Result<String, String>,
    ) -> Result<update::UpdateStatus, String> {
        self.emit_update_status();

        let outcome = install(&info);

        let status = {
            let mut st = self.lock();
            let manager = &mut st.updates;
            manager.busy = false;
            manager.status.state = match &outcome {
                Ok(version) => update::UpdateState::Ready { version: version.clone() },
                Err(e) => {
                    // Retry a failed download even when the release itself has not changed.
                    manager.etag = None;
                    update::UpdateState::Failed { message: e.clone() }
                }
            };
            manager.status.clone()
        };
        self.sink().emit_update_status(status.clone());
        match outcome {
            Ok(_) => Ok(status),
            Err(e) => Err(e),
        }
    }

    /// Claims the update manager for the pending download.
    fn begin_update_download(&self) -> Result<update::UpdateInfo, String> {
        let mut st = self.lock();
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
        st.updates.status.state = update::UpdateState::Downloading;
        Ok(info)
    }

    fn emit_update_status(&self) {
        let status = self.lock().updates.status.clone();
        self.sink().emit_update_status(status);
    }

    /// Checks shortly after launch and then every [`update::CHECK_INTERVAL`], waking at once on
    /// shutdown.
    pub fn spawn_update_checker(&self) {
        let shutdown = self.lock().updates.shutdown_handle();
        spawn_thread("clip-update-check", self.clone(), move |shared| {
            if wait_for_update_shutdown(&shutdown, update::STARTUP_CHECK_DELAY) {
                return;
            }
            loop {
                let _ = shared.perform_update_check(false);
                if wait_for_update_shutdown(&shutdown, update::CHECK_INTERVAL) {
                    return;
                }
            }
        });
    }

    pub fn signal_update_shutdown(&self) {
        self.lock().updates.signal_shutdown();
    }

    // ---- window placement, persisted by the shells ----

    #[must_use]
    pub fn window_state_path() -> PathBuf {
        app_dir().join("window.json")
    }

    #[must_use]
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

/// `(installed executable, working directory)` of a copy the shell has to launch.
pub type Handoff = (PathBuf, PathBuf);

/// Everything the gallery needs for one card: its cover PNG bytes and its metadata.
pub type ClipPreviewPayload = (Option<Vec<u8>>, ClipPreview);

/// The clip's bytes changed, so its old share link now serves the untrimmed video: forget it
/// locally and delete the uploaded object. R2 cleanup is best effort and off-thread so a network
/// failure never fails the local trim.
fn discard_share(share: &ShareSnapshot, path: &Path) {
    let Some(record) = share.take_share(path) else {
        return;
    };
    let base = normalized_share_base(&share.share_url);
    if !share.configured || base != record.base_url.trim_end_matches('/') {
        return;
    }
    let (share_url, share_key, slug) =
        (share.share_url.clone(), share.share_key.clone(), record.slug);
    std::thread::spawn(move || {
        if let Err(e) = share::delete_r2_clip(&share_url, &share_key, &slug) {
            log(&format!("Could not delete shared clip {slug} from R2: {e}"));
        }
    });
}

/// What one config change has to do outside the state lock.
struct ConfigPlan {
    cfg: Config,
    /// The recorder that has to stop before the new one starts.
    old_rec: Option<Recorder>,
    /// A recorder has to be started with `cfg`.
    start: bool,
    /// Hotkey message thread to wake for a re-registration.
    reload_tid: Option<u32>,
    dir_changed: bool,
}

/// What the install wizard collected, handed to [`SharedApp::install_app_core`].
pub struct InstallRequest {
    pub dir: String,
    pub shortcut: bool,
    pub start_with_windows: bool,
}

/// Runs `body` on a named background thread that owns its own [`SharedApp`] handle.
fn spawn_thread(name: &str, shared: SharedApp, body: impl FnOnce(SharedApp) + Send + 'static) {
    let _ = std::thread::Builder::new().name(name.into()).spawn(move || body(shared));
}

/// Message loop of the global-hotkey thread: registers the bindings, then serves Win32 messages
/// posted to this thread.
fn hotkey_thread(shared: &SharedApp, tid_tx: &mpsc::SyncSender<u32>) {
    let mut msg = MSG::default();
    unsafe {
        // A message queue has to exist before another thread can post to this one.
        let _ = PeekMessageW(&raw mut msg, None, 0, 0, PM_NOREMOVE);
        let _ = tid_tx.send(GetCurrentThreadId());
    }
    shared.reload_hotkeys();
    while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.as_bool() {
        shared.on_hotkey_message(&msg);
    }
    unregister_all_hotkeys();
}

impl SharedApp {
    /// Serves one message posted to the hotkey thread.
    fn on_hotkey_message(&self, msg: &MSG) {
        match msg.message {
            WM_HOTKEY => {
                let id = i32::try_from(msg.wParam.0).unwrap_or_default();
                self.run_hotkey(GlobalAction::from_id(id));
            }
            WM_HOTKEY_SUSPEND if msg.wParam.0 == 1 => unregister_all_hotkeys(),
            WM_HOTKEY_RELOAD | WM_HOTKEY_SUSPEND => self.reload_hotkeys(),
            _ => {}
        }
    }

    /// Runs one global hotkey.
    fn run_hotkey(&self, action: Option<GlobalAction>) {
        match action {
            Some(GlobalAction::SaveClip) => self.trigger_save(),
            Some(GlobalAction::ToggleRecording) => {
                self.perform_toggle_recording(true);
            }
            Some(GlobalAction::OpenFolder) => self.open_folder(),
            None => {}
        }
    }
}
