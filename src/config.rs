//! Persistent configuration (`data\config.json`).

use serde::de::{self, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::path::PathBuf;

use crate::log::{app_dir, exe_dir};

/// Video capture target. Stored in config.json as `"screen"` / `"games"` (accepts legacy `"juegos"`).
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
#[serde(from = "String", into = "&'static str")]
pub enum CaptureMode {
    /// Full monitor of the game (or of the active window when no game is running).
    Screen,
    /// Fullscreen game only while visible (black frame otherwise).
    #[default]
    GamesOnly,
}

impl From<String> for CaptureMode {
    fn from(s: String) -> Self {
        if s == "screen" {
            CaptureMode::Screen
        } else {
            CaptureMode::GamesOnly
        }
    }
}

impl From<CaptureMode> for &'static str {
    fn from(m: CaptureMode) -> Self {
        match m {
            CaptureMode::Screen => "screen",
            CaptureMode::GamesOnly => "games",
        }
    }
}

pub const MAX_SECONDS: u32 = 3600;
/// Shortest clip length the UI can pick, in seconds.
pub const MIN_BUFFER_SECS: u32 = 5;

/// Manual video bitrate range (Mbps) for custom quality.
pub const MIN_MBPS: u32 = 2;
pub const MAX_MBPS: u32 = 150;

/// Share of physical memory the replay buffer may use, and its bounds.
const RAM_SHARE: u64 = 4;
const MIN_BUFFER_BYTES: u64 = 512 << 20;
const MAX_BUFFER_BYTES: u64 = 16 << 30;

/// Longest clip (seconds) whose replay buffer fits in this PC's memory at `bitrate_mbps`.
#[must_use]
pub fn max_seconds(bitrate_mbps: u32) -> u32 {
    static BUDGET: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let budget = *BUDGET.get_or_init(|| {
        use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut status = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        let total = unsafe { GlobalMemoryStatusEx(&mut status) }.map_or(0, |()| status.ullTotalPhys);
        (total / RAM_SHARE).clamp(MIN_BUFFER_BYTES, MAX_BUFFER_BYTES)
    });
    max_seconds_in(budget, bitrate_mbps)
}

fn max_seconds_in(budget: u64, bitrate_mbps: u32) -> u32 {
    // The encoder may peak 25% above the mean bitrate; every audio source is kept as raw PCM.
    let video = u64::from(bitrate_mbps) * 1_000_000 / 8 * 5 / 4;
    let audio = 3 * crate::mf::RATE as u64 * crate::mf::FRAME_BYTES as u64;
    // Whole steps of 5 s.
    let seconds = (budget / (video + audio)).min(u64::from(MAX_SECONDS)) as u32 / 5 * 5;
    seconds.max(MIN_BUFFER_SECS)
}

/// One audio capture source that can be recorded with a clip.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AudioChannel {
    /// Audio of the detected fullscreen game process.
    Game,
    /// Everything else playing on the system (Discord, music, ...).
    Desktop,
    /// Microphone.
    Mic,
}

impl AudioChannel {
    const fn bit(self) -> u8 {
        match self {
            Self::Game => 1 << 0,
            Self::Desktop => 1 << 1,
            Self::Mic => 1 << 2,
        }
    }
}

/// Set of audio sources recorded with a clip. Serializes flat as the legacy
/// `game_audio` / `desktop_audio` / `mic_audio` booleans in `config.json`, so
/// existing config files keep loading unchanged.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AudioChannels(u8);

impl Default for AudioChannels {
    fn default() -> Self {
        Self(AudioChannel::Game.bit() | AudioChannel::Desktop.bit())
    }
}

impl AudioChannels {
    /// Channel set containing only `channel`.
    #[must_use]
    pub const fn only(channel: AudioChannel) -> Self {
        Self(channel.bit())
    }

    #[must_use]
    pub fn contains(self, channel: AudioChannel) -> bool {
        self.0 & channel.bit() != 0
    }

    pub fn set(&mut self, channel: AudioChannel, on: bool) {
        if on {
            self.0 |= channel.bit();
        } else {
            self.0 &= !channel.bit();
        }
    }

    pub fn toggle(&mut self, channel: AudioChannel) {
        self.0 ^= channel.bit();
    }

    #[must_use]
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl Serialize for AudioChannels {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("game_audio", &self.contains(AudioChannel::Game))?;
        map.serialize_entry("desktop_audio", &self.contains(AudioChannel::Desktop))?;
        map.serialize_entry("mic_audio", &self.contains(AudioChannel::Mic))?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for AudioChannels {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AudioChannelsVisitor;

        impl<'de> Visitor<'de> for AudioChannelsVisitor {
            type Value = AudioChannels;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("audio channel booleans")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut channels = AudioChannels::default();
                while let Some(key) = map.next_key::<String>()? {
                    // Unknown keys (fields dropped from older configs) are skipped whatever their
                    // type, so an old `config.json` still loads.
                    match key.as_str() {
                        "game_audio" => channels.set(AudioChannel::Game, map.next_value::<bool>()?),
                        "desktop_audio" => channels.set(AudioChannel::Desktop, map.next_value::<bool>()?),
                        "mic_audio" => channels.set(AudioChannel::Mic, map.next_value::<bool>()?),
                        _ => {
                            map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(channels)
            }
        }

        deserializer.deserialize_map(AudioChannelsVisitor)
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub output_dir: PathBuf,
    /// Length of a saved clip (seconds).
    pub seconds: u32,
    pub hotkey_vk: u32,
    /// MOD_ALT = 1, MOD_CONTROL = 2, MOD_SHIFT = 4
    pub hotkey_mods: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    /// Maximum output height (0 = native, 1080 = 1080p, 720 = 720p).
    pub max_height: u32,
    /// Enabled audio sources (game, desktop, microphone), stored flat in `config.json`.
    #[serde(flatten)]
    pub audio_channels: AudioChannels,
    pub game_volume: u32,
    pub desktop_volume: u32,
    /// Microphone volume. Empty `mic_device` = Windows default.
    pub mic_volume: u32,
    pub mic_device: String,
    pub capture_mode: CaptureMode,
    pub sound_on_save: bool,
    pub sound_volume: u32,
    /// In-app clip player playback volume (`0..=100`) and mute state, persisted across clips.
    pub player_volume: u32,
    pub player_muted: bool,
    /// Global hotkey to pause/resume recording (vk 0 = unassigned).
    pub toggle_vk: u32,
    pub toggle_mods: u32,
    /// Global hotkey to open the clips folder (vk 0 = unassigned).
    pub folder_vk: u32,
    pub folder_mods: u32,
    /// Base URL of the Cloudflare Worker for sharing clips (e.g. `https://clips.example.com`).
    pub share_url: String,
    /// Secret upload key expected by the Cloudflare Worker (`UPLOAD_KEY`).
    pub share_key: String,
}

/// Global hotkeys: active at any time, including inside fullscreen games.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GlobalAction {
    SaveClip,
    ToggleRecording,
    OpenFolder,
}

impl GlobalAction {
    pub const ALL: [GlobalAction; 3] =
        [GlobalAction::SaveClip, GlobalAction::ToggleRecording, GlobalAction::OpenFolder];

    /// ID for RegisterHotKey / WM_HOTKEY.
    pub fn id(self) -> i32 {
        self as i32 + 1
    }

    pub fn from_id(id: i32) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            GlobalAction::SaveClip => "Save clip",
            GlobalAction::ToggleRecording => "Pause / resume recording",
            GlobalAction::OpenFolder => "Open the clips folder",
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            output_dir: default_output_dir(),
            seconds: 15,
            hotkey_vk: 0x78, // F9
            hotkey_mods: 0,
            fps: 30,
            bitrate_mbps: 2,
            max_height: 720,
            audio_channels: AudioChannels::default(),
            game_volume: 100,
            desktop_volume: 100,
            mic_volume: 100,
            mic_device: String::new(),
            capture_mode: CaptureMode::GamesOnly,
            sound_on_save: true,
            sound_volume: 100,
            player_volume: 100,
            player_muted: false,
            toggle_vk: 0,
            toggle_mods: 0,
            folder_vk: 0,
            folder_mods: 0,
            share_url: String::new(),
            share_key: String::new(),
        }
    }
}

impl Config {
    /// Parameters that require restarting video capture when changed (resets the buffer). The clip
    /// length is not one of them: the running recorder just keeps a longer or shorter window.
    pub fn video_params(&self) -> (bool, u32, u32, u32) {
        (self.enabled, self.fps, self.bitrate_mbps, self.max_height)
    }

    #[must_use]
    pub fn audio_enabled(&self, channel: AudioChannel) -> bool {
        self.audio_channels.contains(channel)
    }

    pub fn audio_on(&self) -> bool {
        !self.audio_channels.is_empty()
    }

    pub fn sanitize(&mut self) {
        if !matches!(self.fps, 30 | 60 | 120) {
            self.fps = 60;
        }
        self.bitrate_mbps = self.bitrate_mbps.clamp(MIN_MBPS, MAX_MBPS);
        self.seconds = self.seconds.clamp(MIN_BUFFER_SECS, max_seconds(self.bitrate_mbps));
        if !matches!(self.max_height, 0 | 720 | 1080) {
            self.max_height = 0;
        }
        self.game_volume = self.game_volume.min(100);
        self.desktop_volume = self.desktop_volume.min(100);
        self.mic_volume = self.mic_volume.min(200);
        self.sound_volume = self.sound_volume.min(100);
        self.player_volume = self.player_volume.min(100);
        if self.output_dir.as_os_str().is_empty() {
            self.output_dir = default_output_dir();
        }
        if self.hotkey_vk == 0 || self.hotkey_vk > 0xFE {
            self.hotkey_vk = 0x78;
        }
        self.hotkey_mods &= 0x7;
        self.toggle_mods &= 0x7;
        for a in GlobalAction::ALL {
            if a == GlobalAction::SaveClip {
                continue;
            }
            let (vk, mods) = self.hotkey_mut(a);
            *mods &= 0x7;
            if *vk > 0xFE {
                *vk = 0;
            }
        }
        self.share_url = self.share_url.trim().trim_end_matches('/').to_string();
        self.share_key = self.share_key.trim().to_string();
    }

    /// Key `(vk, mods)` for a global hotkey; `vk == 0` means unassigned.
    pub fn hotkey(&self, a: GlobalAction) -> (u32, u32) {
        match a {
            GlobalAction::SaveClip => (self.hotkey_vk, self.hotkey_mods),
            GlobalAction::ToggleRecording => (self.toggle_vk, self.toggle_mods),
            GlobalAction::OpenFolder => (self.folder_vk, self.folder_mods),
        }
    }

    pub fn hotkey_mut(&mut self, a: GlobalAction) -> (&mut u32, &mut u32) {
        match a {
            GlobalAction::SaveClip => (&mut self.hotkey_vk, &mut self.hotkey_mods),
            GlobalAction::ToggleRecording => (&mut self.toggle_vk, &mut self.toggle_mods),
            GlobalAction::OpenFolder => (&mut self.folder_vk, &mut self.folder_mods),
        }
    }
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.json")
}

pub fn exists() -> bool {
    config_path().exists()
}

/// Loads the config. When some of it could not be used, also returns a message for the user: the
/// original file is kept as `config.broken.json`, since the next save replaces `config.json`.
pub fn load() -> (Config, Option<String>) {
    load_from(&app_dir())
}

fn load_from(dir: &std::path::Path) -> (Config, Option<String>) {
    let path = dir.join("config.json");
    // Another program (antivirus, backup) can hold the file for a moment.
    let mut read = std::fs::read(&path);
    for _ in 0..10 {
        if !read.as_ref().is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        read = std::fs::read(&path);
    }
    let (mut cfg, problem) = match read {
        Ok(bytes) => match parse(&String::from_utf8_lossy(&bytes), Config::default()) {
            (cfg, true) => (cfg, None),
            (cfg, false) => (cfg, Some("Some settings were damaged and have been reset".to_string())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Config::default(), None),
        Err(e) => (Config::default(), Some(format!("Settings could not be read ({e}) and have been reset"))),
    };
    cfg.sanitize();
    let warning = problem.map(|problem| {
        let kept = dir.join("config.broken.json");
        let saved = std::fs::copy(&path, &kept).is_ok() || std::fs::rename(&path, &kept).is_ok();
        if saved {
            // Repair the file now, so the next start neither warns again nor replaces the backup.
            let _ = save_to(dir, &cfg);
        }
        let note = if saved { format!(" The old file is {}.", kept.display()) } else { String::new() };
        let message = format!("{problem}.{note}");
        crate::log::log(&message);
        message
    });
    (cfg, warning)
}

/// Parses `config.json`. If it does not parse as a whole, keeps every setting that is still valid on
/// its own and takes the rest from `fallback`; the flag is `false` when anything was lost.
pub(crate) fn parse(text: &str, fallback: Config) -> (Config, bool) {
    let text = text.trim_start_matches('\u{feff}');
    if let Ok(cfg) = serde_json::from_str(text) {
        return (cfg, true);
    }
    let mut cfg = fallback;
    if let (Ok(serde_json::Value::Object(stored)), Ok(serde_json::Value::Object(mut good))) =
        (serde_json::from_str(text), serde_json::to_value(&cfg))
    {
        for (key, value) in stored {
            let previous = good.insert(key.clone(), value);
            match serde_json::from_value(good.clone().into()) {
                Ok(next) => cfg = next,
                Err(_) => {
                    match previous {
                        Some(previous) => good.insert(key, previous),
                        None => good.remove(&key),
                    };
                }
            }
        }
    }
    (cfg, false)
}

pub fn save(cfg: &Config) -> std::io::Result<()> {
    save_to(&app_dir(), cfg)
}

/// Atomically writes `config.json` into an arbitrary data folder (used by the installer).
pub fn save_to(dir: &std::path::Path, cfg: &Config) -> std::io::Result<()> {
    static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SAVE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join("config.json.tmp");
    let json = serde_json::to_string_pretty(cfg)?;
    // Flush before the rename: otherwise a power cut can leave an empty file under the final name.
    let mut file = std::fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut file, json.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, dir.join("config.json"))
}

fn default_output_dir() -> PathBuf {
    // Store clips next to the executable so the directory stays self-contained.
    exe_dir().join("clips")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_use_lightweight_clip_settings() {
        let cfg = Config::default();
        assert_eq!(cfg.capture_mode, CaptureMode::GamesOnly);
        assert_eq!(cfg.fps, 30);
        assert_eq!(cfg.max_height, 720);
        assert_eq!((cfg.bitrate_mbps, cfg.seconds), (2, 15));

        // Defaults must survive `sanitize()` unchanged (loaded configs go through it).
        let mut sanitized = cfg.clone();
        sanitized.sanitize();
        assert_eq!(sanitized.video_params(), cfg.video_params());
    }

    #[test]
    fn buffer_length_is_bounded_by_memory() {
        const GB: u64 = 1 << 30;
        assert_eq!(max_seconds_in(4 * GB, 2), MAX_SECONDS);
        for mbps in [MIN_MBPS, 20, MAX_MBPS] {
            for budget in [MIN_BUFFER_BYTES, 4 * GB, MAX_BUFFER_BYTES] {
                let seconds = max_seconds_in(budget, mbps);
                assert!(seconds >= MIN_BUFFER_SECS && seconds.is_multiple_of(5));
                assert!(u64::from(seconds) * u64::from(mbps) * 1_000_000 / 8 <= budget);
            }
        }
        let mut cfg = Config { seconds: MAX_SECONDS, bitrate_mbps: MAX_MBPS, ..Default::default() };
        cfg.sanitize();
        assert_eq!(cfg.seconds, max_seconds(MAX_MBPS));
        assert!(cfg.seconds < MAX_SECONDS);
    }

    #[test]
    fn damaged_config_keeps_valid_settings_and_the_original_file() {
        let dir = std::env::temp_dir().join(format!("clip-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load_from(&dir).1.is_none(), "a missing file is a first run, not damage");

        // One field of the wrong type must not take the others down with it.
        let text = r#"{"fps":"sixty","seconds":45,"share_key":"secret","mic_audio":true,"game_audio":3}"#;
        std::fs::write(dir.join("config.json"), text).unwrap();
        let (cfg, warning) = load_from(&dir);
        assert_eq!((cfg.seconds, cfg.share_key.as_str(), cfg.fps), (45, "secret", Config::default().fps));
        assert!(cfg.audio_enabled(AudioChannel::Mic) && cfg.audio_enabled(AudioChannel::Game));
        assert!(warning.is_some());
        assert_eq!(std::fs::read_to_string(dir.join("config.broken.json")).unwrap(), text);

        let (again, warning) = load_from(&dir);
        assert!(warning.is_none() && again == cfg, "the file is repaired once");

        // Truncated JSON falls back to defaults, and the file is still kept.
        std::fs::write(dir.join("config.json"), "{\"seconds\":4").unwrap();
        assert!(load_from(&dir).1.is_some());
        assert_eq!(std::fs::read_to_string(dir.join("config.broken.json")).unwrap(), "{\"seconds\":4");

        save_to(&dir, &cfg).unwrap();
        let (reloaded, warning) = load_from(&dir);
        assert!(warning.is_none() && reloaded == cfg);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_config_without_dvr_fields_still_loads() {
        // Unknown keys from older configs are ignored (Config has no `deny_unknown_fields`).
        let legacy = r#"{"seconds":120,"dvr_storage_mode":"ram","dvr_max_gb":8,"dvr_buffer_secs":60,"ssd_idle_skip":false,"ssd_auto_pause_idle":false}"#;
        let mut cfg: Config = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.seconds, 120);
        cfg.sanitize();
        assert_eq!(cfg.seconds, 120);
        let saved = serde_json::to_string(&cfg).unwrap();
        assert!(!saved.contains("dvr"), "saved: {saved}");
    }

    #[test]
    fn capture_mode_defaults_to_games_only() {
        assert_eq!(Config::default().capture_mode, CaptureMode::GamesOnly);

        // Accepts the stored names and the legacy Spanish one; anything unknown is a game mode.
        for (name, mode) in [("games", CaptureMode::GamesOnly), ("juegos", CaptureMode::GamesOnly), ("screen", CaptureMode::Screen)] {
            assert_eq!(CaptureMode::from(name.to_string()), mode, "from {name}");
            let parsed: CaptureMode = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(parsed, mode, "deserializing {name}");
            let stored = serde_json::to_string(&mode).unwrap();
            assert_eq!(stored, format!("\"{}\"", <&'static str>::from(mode)), "serializing {name}");
            assert_eq!(serde_json::from_str::<CaptureMode>(&stored).unwrap(), mode, "round-trip {name}");
        }
        assert_eq!(CaptureMode::from("unknown".to_string()), CaptureMode::GamesOnly);
    }

    #[test]
    fn audio_channels_keep_flat_legacy_json_shape() {
        let legacy = r#"{"enabled":true,"game_audio":false,"desktop_audio":true,"mic_audio":true}"#;
        let cfg: Config = serde_json::from_str(legacy).unwrap();
        assert!(!cfg.audio_enabled(AudioChannel::Game));
        assert!(cfg.audio_enabled(AudioChannel::Desktop));
        assert!(cfg.audio_enabled(AudioChannel::Mic));

        let saved = serde_json::to_string(&cfg).unwrap();
        assert!(saved.contains("\"game_audio\":false"), "saved: {saved}");
        assert!(saved.contains("\"desktop_audio\":true"), "saved: {saved}");
        assert!(saved.contains("\"mic_audio\":true"), "saved: {saved}");
        let reloaded: Config = serde_json::from_str(&saved).unwrap();
        assert_eq!(reloaded.audio_channels, cfg.audio_channels);

        // Missing channel keys fall back to the defaults (game + desktop on, mic off).
        let partial: Config = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert!(partial.audio_enabled(AudioChannel::Game));
        assert!(partial.audio_enabled(AudioChannel::Desktop));
        assert!(!partial.audio_enabled(AudioChannel::Mic));
    }
}
