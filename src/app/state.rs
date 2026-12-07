//! Pure application state: serializable payloads shared with the UI, window geometry, the update
//! manager and the small helpers computed from [`Config`].
//!
//! No Tauri types live here, so both the Tauri shell and a future GPUI shell can use them.

use std::path::PathBuf;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

use serde::Serialize;

use crate::app::keys::hotkey_name;
use crate::app::update;
use crate::config::{CaptureMode, Config};
use crate::record::recorder::{Event, Notify};
use crate::ui_kit::theme::fmt_secs;

#[derive(Clone, Serialize)]
pub struct RecorderState {
    pub running: bool,
    pub enabled: bool,
    pub idle_waiting: bool,
    pub seconds: u32,
    pub clips_count: usize,
    pub hotkey_label: String,
    pub game: Option<String>,
    pub error: Option<String>,
    pub encoder: Option<String>,
    pub autostart: bool,
    pub app_dir: String,
    pub version: String,
}

#[derive(Clone, Serialize)]
pub struct MicDevice {
    pub id: String,
    pub name: String,
}

/// Redacted view of [`Config`] handed to the UI. The upload key never crosses into UI state;
/// the UI only learns whether one is configured.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct FrontendConfig {
    pub enabled: bool,
    pub output_dir: PathBuf,
    pub seconds: u32,
    pub hotkey_vk: u32,
    pub hotkey_mods: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub max_height: u32,
    pub game_audio: bool,
    pub game_volume: u32,
    pub desktop_audio: bool,
    pub desktop_volume: u32,
    pub mic_audio: bool,
    pub mic_volume: u32,
    pub mic_device: String,
    pub capture_mode: CaptureMode,
    pub sound_on_save: bool,
    pub sound_volume: u32,
    pub share_url: String,
    pub has_share_key: bool,
}

impl FrontendConfig {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            enabled: cfg.enabled,
            output_dir: cfg.output_dir.clone(),
            seconds: cfg.seconds,
            hotkey_vk: cfg.hotkey_vk,
            hotkey_mods: cfg.hotkey_mods,
            fps: cfg.fps,
            bitrate_mbps: cfg.bitrate_mbps,
            max_height: cfg.max_height,
            game_audio: cfg.game_audio,
            game_volume: cfg.game_volume,
            desktop_audio: cfg.desktop_audio,
            desktop_volume: cfg.desktop_volume,
            mic_audio: cfg.mic_audio,
            mic_volume: cfg.mic_volume,
            mic_device: cfg.mic_device.clone(),
            capture_mode: cfg.capture_mode,
            sound_on_save: cfg.sound_on_save,
            sound_volume: cfg.sound_volume,
            share_url: cfg.share_url.clone(),
            has_share_key: !cfg.share_key.trim().is_empty(),
        }
    }
}

/// Placement of the `main` window plus the last fitted content height, persisted in
/// `data\window.json` so the window reopens where it was closed and is pre-sized before it is
/// ever shown.
#[derive(Default, Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct WindowGeometry {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub clips_height: Option<f64>,
}

/// Update state shared by the background checker, the commands and the webview.
pub struct UpdateManagerState {
    /// Latest status shown in Settings and on the titlebar pill.
    pub status: update::UpdateStatus,
    /// HTTP validator from the last release check, so polling stays a cheap `304`.
    pub etag: Option<String>,
    /// Verified release waiting for `apply_update`.
    pub info: Option<update::UpdateInfo>,
    /// A check or download is in flight; a second one is never started.
    pub busy: bool,
    /// `(stopped, wake)`: the checker waits out the interval, but shutdown wakes it at once.
    pub shutdown: Arc<(Mutex<bool>, Condvar)>,
}

impl UpdateManagerState {
    pub fn new() -> Self {
        Self {
            status: update::UpdateStatus::default(),
            etag: None,
            info: None,
            busy: false,
            shutdown: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    /// Handle the update thread keeps: cloned so shutdown never needs the state mutex.
    pub fn shutdown_handle(&self) -> Arc<(Mutex<bool>, Condvar)> {
        self.shutdown.clone()
    }

    /// Tells the background update checker to stop waiting and exit its thread.
    pub fn signal_shutdown(&self) {
        signal_update_shutdown(&self.shutdown);
    }
}

/// Tells the background update checker (waiting on `shutdown`) to stop at once.
pub fn signal_update_shutdown(shutdown: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, wake) = &**shutdown;
    *lock.lock().unwrap() = true;
    wake.notify_all();
}

/// Waits up to `timeout` for shutdown. `true` means clip is exiting.
pub fn wait_for_update_shutdown(
    shutdown: &Arc<(Mutex<bool>, Condvar)>,
    timeout: Duration,
) -> bool {
    let (lock, wake) = &**shutdown;
    let guard = lock.lock().unwrap();
    match wake.wait_timeout(guard, timeout) {
        Ok((guard, _)) => *guard,
        // A panicked checker must not keep this thread alive.
        Err(_) => true,
    }
}

pub fn tray_tooltip(cfg: &Config, running: bool, error: Option<&str>, game: Option<&str>) -> String {
    if !running {
        return "clip · closed".into();
    }
    if let Some(e) = error {
        return format!("clip · error: {e}");
    }
    if cfg.enabled {
        if cfg.capture_mode == CaptureMode::GamesOnly && game.is_none() {
            return format!(
                "clip · waiting for game · {} saves {}",
                hotkey_name(cfg.hotkey_vk, cfg.hotkey_mods),
                fmt_secs(cfg.seconds)
            );
        }
        let mut s = format!(
            "clip · recording · {} saves {}",
            hotkey_name(cfg.hotkey_vk, cfg.hotkey_mods),
            fmt_secs(cfg.seconds)
        );
        if let Some(g) = game {
            s.push_str(&format!(" · game: {g}"));
        }
        s
    } else {
        "clip · paused".into()
    }
}

pub fn make_notify(tx: mpsc::Sender<Event>) -> Notify {
    Arc::new(move |ev| {
        let _ = tx.send(ev);
    })
}
