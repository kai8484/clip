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

pub const MAX_SECONDS: u32 = 300;
/// Manual video bitrate range (Mbps) for custom quality.
pub const MIN_MBPS: u32 = 2;
pub const MAX_MBPS: u32 = 150;

/// Video codec used when recording clips.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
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

    #[must_use]
    pub fn count(self) -> u32 {
        self.0.count_ones()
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
                while let Some(key) = map.next_key::<&str>()? {
                    let on = map.next_value::<bool>()?;
                    match key {
                        "game_audio" => channels.set(AudioChannel::Game, on),
                        "desktop_audio" => channels.set(AudioChannel::Desktop, on),
                        "mic_audio" => channels.set(AudioChannel::Mic, on),
                        _ => {}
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
    pub seconds: u32,
    pub hotkey_vk: u32,
    /// MOD_ALT = 1, MOD_CONTROL = 2, MOD_SHIFT = 4
    pub hotkey_mods: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub codec: VideoCodec,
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
            seconds: 30,
            hotkey_vk: 0x78, // F9
            hotkey_mods: 0,
            fps: 30,
            bitrate_mbps: 2,
            codec: VideoCodec::H264,
            max_height: 720,
            audio_channels: AudioChannels::default(),
            game_volume: 100,
            desktop_volume: 100,
            mic_volume: 100,
            mic_device: String::new(),
            capture_mode: CaptureMode::GamesOnly,
            sound_on_save: true,
            sound_volume: 100,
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
    /// Parameters that require restarting video capture when changed (resets the buffer).
    pub fn video_params(&self) -> (bool, u32, u32, VideoCodec, u32) {
        (self.enabled, self.fps, self.bitrate_mbps, self.codec, self.max_height)
    }

    #[must_use]
    pub fn audio_enabled(&self, channel: AudioChannel) -> bool {
        self.audio_channels.contains(channel)
    }

    pub fn audio_on(&self) -> bool {
        !self.audio_channels.is_empty()
    }

    pub fn sanitize(&mut self) {
        self.seconds = self.seconds.clamp(5, MAX_SECONDS);
        if !matches!(self.fps, 30 | 60 | 120) {
            self.fps = 60;
        }
        self.bitrate_mbps = self.bitrate_mbps.clamp(MIN_MBPS, MAX_MBPS);
        // H.264 is the only supported codec; force it even if an older config says otherwise.
        self.codec = VideoCodec::H264;
        if !matches!(self.max_height, 0 | 720 | 1080) {
            self.max_height = 0;
        }
        self.game_volume = self.game_volume.min(100);
        self.desktop_volume = self.desktop_volume.min(100);
        self.mic_volume = self.mic_volume.min(200);
        self.sound_volume = self.sound_volume.min(100);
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

    /// Estimated RAM usage while recording (MB), matching Task Manager: app overhead (~40 MB),
    /// raw audio, and encoded video (typical bitrate averages ~10% of the cap).
    pub fn typical_ram_mb(&self) -> u32 {
        let channels = self.audio_channels.count();
        let audio = channels * self.seconds * 192 / 1000;
        let video = self.bitrate_mbps * self.seconds / 80;
        (40 + audio + video).div_ceil(10) * 10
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

pub fn load() -> Config {
    let mut cfg: Config = std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default();
    cfg.sanitize();
    cfg
}

pub fn save(cfg: &Config) -> std::io::Result<()> {
    save_to(&app_dir(), cfg)
}

/// Atomically writes `config.json` into an arbitrary data folder (used by the installer).
pub fn save_to(dir: &std::path::Path, cfg: &Config) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join("config.json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(cfg).unwrap_or_default())?;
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
        assert_eq!(cfg.codec, VideoCodec::H264);
        assert_eq!(cfg.fps, 30);
        assert_eq!(cfg.max_height, 720);
        assert_eq!(cfg.bitrate_mbps, 2);

        // Defaults must survive `sanitize()` unchanged (loaded configs go through it).
        let mut sanitized = cfg.clone();
        sanitized.sanitize();
        assert_eq!(sanitized.video_params(), cfg.video_params());
    }

    #[test]
    fn sanitize_forces_h264() {
        let mut cfg = Config::default();
        cfg.codec = VideoCodec::Hevc;
        cfg.sanitize();
        assert_eq!(cfg.codec, VideoCodec::H264);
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
