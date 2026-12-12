//! Persistence for the settings file shared with the Tauri app.
//!
//! The store keeps the whole document as a `serde_json::Value` and merges each
//! change into it, so fields this frontend does not model (and anything a newer
//! build adds) survive a save untouched.
//!
//! # Wiring the settings screen (main.rs)
//!
//! * Read everything through [`SettingsStore::view`]; [`SettingsView`] carries
//!   the capture settings (bitrate, fps, size), both audio volumes, the mic
//!   device and auto gain, the monitor name and its portal restore token, all
//!   three hotkeys and the custom game list.
//! * Call the matching `set_*` method from each UI callback. Every capture or
//!   audio setter writes `settings.json` and then sends the capture engine a
//!   reload (`capture::apply_settings`), so bitrate, fps, volumes and the mic
//!   device reach the running pipeline without a restart.
//! * Hotkeys: `set_hotkey(action, accelerator)` writes the field that belongs
//!   to the action (`saveClip`, `toggleBuffer`, `toggleMic`) and asks
//!   `shortcuts::rebind` to re-register it.
//! * Audio panel: [`list_devices`] fills the picker, [`start_mic_monitor`] /
//!   [`stop_monitor`] run the level meter while the panel is visible and
//!   [`mic_level`] returns the latest RMS/peak for each repaint.
//! * [`add_custom_game`] / [`remove_custom_game`] / [`SettingsStore::set_custom_games`]
//!   edit the detected game overrides; game detection re-reads the file on
//!   every poll.

// The settings screen and the Audio panel are wired from the UI task; keep the
// full API compile-checked until then.
#![allow(dead_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};

use super::capture::config::{parse_custom_games, CustomGame};
use super::shortcuts::HotkeyAction;
use super::{BackendError, Result};

#[allow(unused_imports)] // main.rs reaches the meter and picker through this module
pub use super::capture::audio::{
    list_devices, mic_level, start_monitor as start_mic_monitor, stop_monitor, AudioDevice,
    MicLevel,
};

/// `~/.config/shmingus-clips`, the directory the Tauri app also uses.
pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("shmingus-clips")
}

pub fn default_save_dir() -> String {
    dirs::video_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_default()
        .join("Shmingus Clips")
        .to_string_lossy()
        .into_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EncoderKind {
    #[default]
    Auto,
    Nvenc,
    X264,
}

impl EncoderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Nvenc => "nvenc",
            Self::X264 => "x264",
        }
    }

    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "nvenc" => Self::Nvenc,
            "x264" => Self::X264,
            _ => Self::Auto,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::Auto => 0,
            Self::Nvenc => 1,
            Self::X264 => 2,
        }
    }
}

/// A typed snapshot of the fields the settings screen displays.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsView {
    pub save_dir: String,
    pub buffer_seconds: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub max_width: u32,
    pub encoder: EncoderKind,
    pub share_base_url: String,
    pub auto_detect_games: bool,
    pub auto_start_on_game: bool,
    pub save_on_game_exit: bool,
    pub start_buffer_on_launch: bool,
    pub minimize_to_tray: bool,
    pub launch_at_login: bool,
    pub notify_on_clip: bool,
    pub clip_sound: bool,
    pub software_rendering: bool,
    pub mic_enabled: bool,
    pub desktop_enabled: bool,
    /// `None` = the server's default source.
    pub mic_device: Option<String>,
    /// Linear gain, 0.0 ..= 2.0.
    pub mic_volume: f32,
    /// Linear gain, 0.0 ..= 2.0.
    pub desktop_volume: f32,
    /// Lift a quiet microphone in the mixed track at save time.
    pub mic_auto_gain: bool,
    /// Experimental: suppress steady background noise on the microphone.
    pub mic_noise_suppression: bool,
    /// Suppression strength: 0 low, 1 moderate, 2 high, 3 very high.
    pub mic_noise_suppression_level: u8,
    /// Microphone gate threshold in dBFS; -60 is off.
    pub mic_gate_db: f32,
    /// Display name of the monitor the portal captured.
    pub capture_monitor: Option<String>,
    /// PipeWire node id of the captured monitor, when one is saved.
    pub capture_monitor_id: Option<u32>,
    /// Portal restore token that skips the picker on the next start.
    pub capture_monitor_restore_token: Option<String>,
    pub save_clip_hotkey: String,
    pub toggle_buffer_hotkey: String,
    pub toggle_mic_hotkey: String,
    /// Processes the person added by hand, for game detection.
    pub custom_games: Vec<CustomGame>,
}

pub struct SettingsStore {
    dir: PathBuf,
    raw: Value,
    theme: usize,
}

impl SettingsStore {
    pub fn load() -> Self {
        Self::open_at(config_dir())
    }

    /// Testable constructor: reads `settings.json` and `slint-ui.json` from `dir`.
    pub fn open_at(dir: impl AsRef<Path>) -> Self {
        let dir = dir.as_ref().to_path_buf();
        let raw = fs::read_to_string(dir.join("settings.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::Object(Map::new()));
        let theme = read_theme(&dir.join("slint-ui.json"));
        Self { dir, raw, theme }
    }

    pub fn view(&self) -> SettingsView {
        let audio = self.raw.get("audio");
        let capture_monitor = self
            .raw
            .get("captureMonitor")
            .filter(|monitor| monitor.is_object());
        let hotkeys = self.raw.get("hotkeys");
        SettingsView {
            save_dir: self.string("saveDir").unwrap_or_else(default_save_dir),
            buffer_seconds: self.u32("bufferSeconds", 30).clamp(5, 300),
            fps: self.u32("fps", 60).clamp(15, 120),
            bitrate_mbps: self.u32("bitrateMbps", 20).clamp(2, 100),
            max_width: self.u32("maxWidth", 1920),
            encoder: EncoderKind::from_name(self.string("encoder").as_deref().unwrap_or("")),
            share_base_url: self
                .string("shareBaseUrl")
                .unwrap_or_else(|| "https://clips.shmingus.net".into()),
            auto_detect_games: self.boolean("autoDetectGames", true),
            auto_start_on_game: self.boolean("autoStartOnGame", true),
            save_on_game_exit: self.boolean("saveOnGameExit", true),
            start_buffer_on_launch: self.boolean("startBufferOnLaunch", false),
            minimize_to_tray: self.boolean("minimizeToTray", true),
            launch_at_login: self.boolean("launchAtLogin", false),
            notify_on_clip: self.boolean("notifyOnClip", true),
            clip_sound: self.boolean("clipSound", true),
            software_rendering: self.boolean("softwareRendering", false),
            mic_enabled: audio
                .and_then(|audio| audio.get("micEnabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true),
            desktop_enabled: audio
                .and_then(|audio| audio.get("desktopEnabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true),
            mic_device: audio
                .and_then(|audio| audio.get("micDevice"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|device| !device.is_empty())
                .map(str::to_owned),
            mic_volume: audio_gain(audio, "micVolume", 1.0),
            desktop_volume: audio_gain(audio, "desktopVolume", 1.0),
            mic_auto_gain: audio
                .and_then(|audio| audio.get("micAutoGain"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            mic_noise_suppression: audio
                .and_then(|audio| audio.get("micNoiseSuppression"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            mic_noise_suppression_level: audio
                .and_then(|audio| audio.get("micNoiseSuppressionLevel"))
                .and_then(Value::as_u64)
                .unwrap_or(2)
                .min(3) as u8,
            mic_gate_db: audio
                .and_then(|audio| audio.get("micGateDb"))
                .and_then(Value::as_f64)
                .map(|value| value as f32)
                .unwrap_or(-60.0)
                .clamp(-60.0, -6.0),
            capture_monitor: capture_monitor
                .and_then(|monitor| monitor.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
            capture_monitor_id: capture_monitor
                .and_then(|monitor| monitor.get("id"))
                .and_then(Value::as_u64)
                .map(|id| id.min(u64::from(u32::MAX)) as u32),
            capture_monitor_restore_token: capture_monitor
                .and_then(|monitor| monitor.get("restoreToken"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            save_clip_hotkey: hotkey(hotkeys, "saveClip", "ALT+c"),
            toggle_buffer_hotkey: hotkey(hotkeys, "toggleBuffer", "CTRL+ALT+b"),
            toggle_mic_hotkey: hotkey(hotkeys, "toggleMic", "CTRL+ALT+m"),
            custom_games: parse_custom_games(&self.raw),
        }
    }

    pub fn theme(&self) -> usize {
        self.theme
    }

    /// Replace every known setting with the built-in default, keeping the theme.
    pub fn reset_to_defaults(&mut self) -> io::Result<()> {
        self.raw = json!({
            "saveDir": default_save_dir(),
            "bufferSeconds": 30,
            "fps": 60,
            "bitrateMbps": 20,
            "encoder": "auto",
            "audio": {
                "desktopEnabled": true,
                "desktopVolume": 1.0,
                "micEnabled": true,
                "micDevice": null,
                "micVolume": 1.0,
                "micAutoGain": false
            },
            "hotkeys": {
                "saveClip": "ALT+c",
                "toggleBuffer": "CTRL+ALT+b",
                "toggleMic": "CTRL+ALT+m"
            },
            "captureMonitor": null,
            "autoDetectGames": true,
            "autoStartOnGame": true,
            "saveOnGameExit": true,
            "startBufferOnLaunch": false,
            "minimizeToTray": true,
            "launchAtLogin": false,
            "notifyOnClip": true,
            "clipSound": true,
            "customGames": [],
            "shareBaseUrl": "https://clips.shmingus.net",
            "softwareRendering": false,
            "maxWidth": 1920
        });
        self.write()?;
        // The engine may be buffering with the old capture, audio and hotkey
        // values; ask it to reload, and ask the portal to rebind the defaults.
        self.notify_capture_reload();
        if let Err(error) = super::shortcuts::rebind(HotkeyAction::SaveClip) {
            log::warn!("could not rebind the default hotkeys: {error}");
        }
        Ok(())
    }

    pub fn set_theme(&mut self, theme: usize) -> io::Result<()> {
        let theme = theme.min(3);
        fs::create_dir_all(&self.dir)?;
        let json = serde_json::to_string_pretty(&json!({ "theme": theme }))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        fs::write(self.dir.join("slint-ui.json"), json)?;
        self.theme = theme;
        Ok(())
    }

    pub fn set_buffer_seconds(&mut self, seconds: u32) -> io::Result<()> {
        self.put("bufferSeconds", json!(seconds.clamp(5, 300)))?;
        self.notify_capture_reload();
        Ok(())
    }

    pub fn set_fps(&mut self, fps: u32) -> io::Result<()> {
        self.put("fps", json!(fps.clamp(15, 120)))?;
        self.notify_capture_reload();
        Ok(())
    }

    pub fn set_bitrate_mbps(&mut self, mbps: u32) -> io::Result<()> {
        self.put("bitrateMbps", json!(mbps.clamp(2, 100)))?;
        self.notify_capture_reload();
        Ok(())
    }

    pub fn set_max_width(&mut self, width: u32) -> io::Result<()> {
        self.put("maxWidth", json!(width))?;
        self.notify_capture_reload();
        Ok(())
    }

    pub fn set_encoder(&mut self, encoder: EncoderKind) -> io::Result<()> {
        self.put("encoder", json!(encoder.as_str()))?;
        self.notify_capture_reload();
        Ok(())
    }

    pub fn set_share_base_url(&mut self, url: &str) -> io::Result<()> {
        self.put("shareBaseUrl", json!(url.trim()))
    }

    pub fn set_save_dir(&mut self, dir: &str) -> io::Result<()> {
        let dir = dir.trim();
        if dir.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the clips folder cannot be empty",
            ));
        }
        fs::create_dir_all(dir)?;
        self.put("saveDir", json!(dir))
    }

    pub fn set_auto_detect_games(&mut self, value: bool) -> io::Result<()> {
        self.put("autoDetectGames", json!(value))
    }

    pub fn set_auto_start_on_game(&mut self, value: bool) -> io::Result<()> {
        self.put("autoStartOnGame", json!(value))
    }

    pub fn set_save_on_game_exit(&mut self, value: bool) -> io::Result<()> {
        self.put("saveOnGameExit", json!(value))
    }

    pub fn set_start_buffer_on_launch(&mut self, value: bool) -> io::Result<()> {
        self.put("startBufferOnLaunch", json!(value))
    }

    pub fn set_minimize_to_tray(&mut self, value: bool) -> io::Result<()> {
        self.put("minimizeToTray", json!(value))
    }

    pub fn set_launch_at_login(&mut self, value: bool) -> io::Result<()> {
        self.put("launchAtLogin", json!(value))
    }

    pub fn set_notify_on_clip(&mut self, value: bool) -> io::Result<()> {
        self.put("notifyOnClip", json!(value))
    }

    pub fn set_clip_sound(&mut self, value: bool) -> io::Result<()> {
        self.put("clipSound", json!(value))
    }

    pub fn set_software_rendering(&mut self, value: bool) -> io::Result<()> {
        self.put("softwareRendering", json!(value))
    }

    // Audio ---------------------------------------------------------------

    pub fn set_mic_enabled(&mut self, value: bool) -> io::Result<()> {
        self.put_audio("micEnabled", json!(value))?;
        self.notify_capture_reload();
        Ok(())
    }

    pub fn set_desktop_enabled(&mut self, value: bool) -> io::Result<()> {
        self.put_audio("desktopEnabled", json!(value))?;
        self.notify_capture_reload();
        Ok(())
    }

    /// Linear microphone gain, clamped to 0.0 ..= 2.0.
    pub fn set_mic_volume(&mut self, volume: f32) -> io::Result<()> {
        self.put_audio("micVolume", json!(gain(volume)))?;
        self.notify_capture_reload();
        Ok(())
    }

    /// Linear desktop (loopback) gain, clamped to 0.0 ..= 2.0.
    pub fn set_desktop_volume(&mut self, volume: f32) -> io::Result<()> {
        self.put_audio("desktopVolume", json!(gain(volume)))?;
        self.notify_capture_reload();
        Ok(())
    }

    /// Select a microphone source by PulseAudio/PipeWire name; `None` (or a
    /// blank name) means the server default.
    pub fn set_mic_device(&mut self, device: Option<&str>) -> io::Result<()> {
        let device = device.map(str::trim).filter(|device| !device.is_empty());
        self.put_audio("micDevice", json!(device))?;
        self.notify_capture_reload();
        Ok(())
    }

    /// Lift a quiet microphone in the mixed track at save time.
    pub fn set_mic_auto_gain(&mut self, value: bool) -> io::Result<()> {
        self.put_audio("micAutoGain", json!(value))?;
        self.notify_capture_reload();
        Ok(())
    }

    /// Experimental: suppress steady background noise on the microphone.
    pub fn set_mic_noise_suppression(&mut self, value: bool) -> io::Result<()> {
        self.put_audio("micNoiseSuppression", json!(value))?;
        self.notify_capture_reload();
        Ok(())
    }

    /// Noise suppression strength: 0 low, 1 moderate, 2 high, 3 very high.
    pub fn set_mic_noise_suppression_level(&mut self, value: u8) -> io::Result<()> {
        self.put_audio("micNoiseSuppressionLevel", json!(value.min(3)))?;
        self.notify_capture_reload();
        Ok(())
    }

    /// Microphone gate threshold in dBFS; -60 is off.
    pub fn set_mic_gate_db(&mut self, value: f32) -> io::Result<()> {
        let value = value.clamp(-60.0, -6.0);
        self.put_audio("micGateDb", json!(value))?;
        self.notify_capture_reload();
        Ok(())
    }

    // Hotkeys -------------------------------------------------------------

    pub fn set_save_clip_hotkey(&mut self, accelerator: &str) -> io::Result<()> {
        self.set_hotkey(HotkeyAction::SaveClip, accelerator)
    }

    pub fn set_toggle_buffer_hotkey(&mut self, accelerator: &str) -> io::Result<()> {
        self.set_hotkey(HotkeyAction::ToggleBuffer, accelerator)
    }

    pub fn set_toggle_mic_hotkey(&mut self, accelerator: &str) -> io::Result<()> {
        self.set_hotkey(HotkeyAction::ToggleMic, accelerator)
    }

    /// Write the `hotkeys` field that belongs to `action`, then ask the portal
    /// session to rebind from the file. A blank accelerator unbinds nothing by
    /// itself but is stored as-is, matching the Tauri app.
    pub fn set_hotkey(
        &mut self,
        action: HotkeyAction,
        accelerator: &str,
    ) -> io::Result<()> {
        self.put_hotkey(hotkey_field(action), accelerator.trim())?;
        if let Err(error) = super::shortcuts::rebind(action) {
            log::warn!("could not rebind {action:?} after saving the hotkey: {error}");
        }
        Ok(())
    }

    // Custom games --------------------------------------------------------

    /// Add a process detection should recognise. A matching process (compared
    /// case-insensitively) is updated in place, so the list cannot duplicate.
    pub fn add_custom_game(&mut self, process: &str, name: &str) -> io::Result<()> {
        let process = process.trim();
        if process.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the game process name cannot be empty",
            ));
        }
        let name = name.trim();
        let name = if name.is_empty() { process } else { name };

        let games = self.custom_games_array();
        match games.iter_mut().find(|game| {
            game_process(game).is_some_and(|existing| existing.eq_ignore_ascii_case(process))
        }) {
            Some(existing) => {
                if let Some(map) = existing.as_object_mut() {
                    map.insert("name".to_owned(), json!(name));
                } else {
                    *existing = json!({ "process": process, "name": name });
                }
            }
            None => games.push(json!({ "process": process, "name": name })),
        }
        self.write()
    }

    /// Forget a hand-added process. Unknown entries and other fields in the
    /// file are kept.
    pub fn remove_custom_game(&mut self, process: &str) -> io::Result<()> {
        let process = process.trim();
        if process.is_empty() {
            return Ok(());
        }
        let games = self.custom_games_array();
        games.retain(|game| {
            !game_process(game).is_some_and(|existing| existing.eq_ignore_ascii_case(process))
        });
        self.write()
    }

    /// Replace the whole custom game list, e.g. after editing it in a dialog.
    pub fn set_custom_games(&mut self, games: &[CustomGame]) -> io::Result<()> {
        let values = games
            .iter()
            .filter(|game| !game.process.trim().is_empty())
            .map(CustomGame::to_value)
            .collect();
        self.put("customGames", Value::Array(values))
    }

    /// The `customGames` array as raw JSON, created when missing, so entries a
    /// newer build wrote keep fields this frontend does not model.
    fn custom_games_array(&mut self) -> &mut Vec<Value> {
        let root = object(&mut self.raw);
        let entry = root
            .entry("customGames")
            .or_insert_with(|| Value::Array(Vec::new()));
        if !entry.is_array() {
            *entry = Value::Array(Vec::new());
        }
        entry.as_array_mut().expect("customGames is an array")
    }

    fn string(&self, key: &str) -> Option<String> {
        self.raw.get(key).and_then(Value::as_str).map(str::to_owned)
    }

    fn u32(&self, key: &str, default: u32) -> u32 {
        let stored = self.raw.get(key);
        stored
            .and_then(Value::as_u64)
            .map(|value| value.min(u64::from(u32::MAX)) as u32)
            .or_else(|| stored.and_then(Value::as_str).and_then(|text| text.parse().ok()))
            .unwrap_or(default)
    }

    fn boolean(&self, key: &str, default: bool) -> bool {
        self.raw
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(default)
    }

    /// Re-read the file before merging a change. The capture engine writes
    /// `captureMonitor` and the hotkey toggle writes `micEnabled` behind this
    /// store's back, and a stale snapshot would drop those updates (and any
    /// field a newer build added).
    fn refresh(&mut self) {
        let raw = fs::read_to_string(self.dir.join("settings.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_object);
        if let Some(raw) = raw {
            self.raw = raw;
        }
    }

    fn put(&mut self, key: &str, value: Value) -> io::Result<()> {
        self.refresh();
        object(&mut self.raw).insert(key.to_owned(), value);
        self.write()
    }

    fn put_audio(&mut self, key: &str, value: Value) -> io::Result<()> {
        self.refresh();
        let root = object(&mut self.raw);
        let audio = root
            .entry("audio")
            .or_insert_with(|| Value::Object(Map::new()));
        if !audio.is_object() {
            *audio = Value::Object(Map::new());
        }
        audio
            .as_object_mut()
            .expect("audio is an object")
            .insert(key.to_owned(), value);
        self.write()
    }

    fn put_hotkey(&mut self, key: &str, accelerator: &str) -> io::Result<()> {
        let root = object(&mut self.raw);
        let hotkeys = root
            .entry("hotkeys")
            .or_insert_with(|| Value::Object(Map::new()));
        if !hotkeys.is_object() {
            *hotkeys = Value::Object(Map::new());
        }
        hotkeys
            .as_object_mut()
            .expect("hotkeys is an object")
            .insert(key.to_owned(), json!(accelerator));
        self.write()
    }

    /// Ask the capture engine to re-read the file. A capture or audio change
    /// only reaches the running pipeline through this, so it runs after the
    /// write succeeded. Nothing is running yet: the engine still refreshes its
    /// idle status from the new settings.
    fn notify_capture_reload(&self) {
        match super::capture::apply_settings() {
            Ok(()) => {
                CAPTURE_RELOADS.fetch_add(1, Ordering::Relaxed);
            }
            Err(error) => {
                log::warn!("could not ask the capture engine to reload its settings: {error}");
            }
        }
    }

    /// Write the merged document, replacing the file atomically.
    fn write(&self) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let json = serde_json::to_string_pretty(&self.raw)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let path = self.dir.join("settings.json");
        let temporary = self.dir.join("settings.json.tmp");
        fs::write(&temporary, json)?;
        fs::rename(temporary, path)
    }
}

/// Successful capture-engine reload requests since start-up, for diagnostics
/// and tests.
static CAPTURE_RELOADS: AtomicU64 = AtomicU64::new(0);

/// How many times a settings change successfully asked the capture engine to
/// reload. The interface does not need it; tests use it to prove that a save
/// reaches the engine.
#[allow(dead_code)]
pub fn capture_reloads() -> u64 {
    CAPTURE_RELOADS.load(Ordering::Relaxed)
}

/// Linear gain, kept inside the 0.0 ..= 2.0 range both frontends accept. A
/// non-finite value falls back to unity so a bad parse cannot mute the audio.
fn gain(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 2.0)
    } else {
        1.0
    }
}

fn audio_gain(audio: Option<&Value>, key: &str, default: f32) -> f32 {
    let stored = audio.and_then(|audio| audio.get(key));
    let parsed = stored.and_then(|value| {
        value
            .as_f64()
            .map(|number| number as f32)
            .or_else(|| value.as_str().and_then(|text| text.trim().parse::<f32>().ok()))
    });
    parsed.map(gain).unwrap_or(default)
}

fn hotkey(hotkeys: Option<&Value>, key: &str, default: &str) -> String {
    hotkeys
        .and_then(|hotkeys| hotkeys.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| default.to_owned())
}

fn hotkey_field(action: HotkeyAction) -> &'static str {
    match action {
        HotkeyAction::SaveClip => "saveClip",
        HotkeyAction::ToggleBuffer => "toggleBuffer",
        HotkeyAction::ToggleMic => "toggleMic",
    }
}

fn game_process(value: &Value) -> Option<&str> {
    value
        .get("process")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|process| !process.is_empty())
}

fn object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value.as_object_mut().expect("value is an object")
}

fn read_theme(path: &Path) -> usize {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|ui| ui.get("theme").and_then(Value::as_u64))
        .map(|theme| (theme as usize).min(3))
        .unwrap_or(0)
}

fn run_dialog(program: &str, args: &[String]) -> io::Result<Option<PathBuf>> {
    let output = std::process::Command::new(program).args(args).output()?;
    if !output.status.success() {
        // A non-zero exit is how both dialogs report Cancel.
        return Ok(None);
    }
    let selected = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(if selected.is_empty() {
        None
    } else {
        Some(PathBuf::from(selected))
    })
}

/// Ask for a folder with kdialog, falling back to zenity.
pub fn choose_folder_dialog(start: &Path) -> Result<Option<PathBuf>> {
    let start = start.to_string_lossy();
    match run_dialog(
        "kdialog",
        &["--getexistingdirectory".to_owned(), start.clone().into_owned()],
    ) {
        Ok(folder) => return Ok(folder),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(BackendError::Message(format!("kdialog failed: {error}"))),
    }

    let separator = if start.ends_with('/') { "" } else { "/" };
    let zenity_start = format!("--filename={start}{separator}");
    match run_dialog(
        "zenity",
        &[
            "--file-selection".to_owned(),
            "--directory".to_owned(),
            zenity_start,
        ],
    ) {
        Ok(folder) => Ok(folder),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(BackendError::Message(
            "no folder dialog is available: install kdialog or zenity".into(),
        )),
        Err(error) => Err(BackendError::Message(format!("zenity failed: {error}"))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "shmingus-clips-settings-{}-{name}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn read(dir: &Path, name: &str) -> Value {
        serde_json::from_str(&fs::read_to_string(dir.join(name)).expect("read file"))
            .expect("valid json")
    }

    #[test]
    fn missing_file_uses_defaults() {
        let dir = temp_dir("defaults");
        let store = SettingsStore::open_at(&dir);
        let view = store.view();
        assert_eq!(view.buffer_seconds, 30);
        assert_eq!(view.fps, 60);
        assert_eq!(view.max_width, 1920);
        assert_eq!(view.encoder, EncoderKind::Auto);
        assert!(view.mic_enabled);
        assert!(view.desktop_enabled);
        assert!(view.auto_start_on_game);
        assert_eq!(store.theme(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unmodeled_fields_survive_a_save() {
        let dir = temp_dir("preserve");
        fs::write(
            dir.join("settings.json"),
            r#"{
                "saveDir": "/tmp/shmingus",
                "bitrateMbps": 24,
                "customGames": [{"process": "a.exe", "name": "A"}],
                "futureSetting": {"nested": true},
                "audio": {"micEnabled": true, "micVolume": 0.5, "micAutoGain": true},
                "hotkeys": {"saveClip": "ALT+c", "toggleBuffer": "CTRL+ALT+b"}
            }"#,
        )
        .unwrap();

        let mut store = SettingsStore::open_at(&dir);
        assert_eq!(store.view().buffer_seconds, 30);
        store.set_fps(30).unwrap();
        store.set_mic_enabled(false).unwrap();

        let raw = read(&dir, "settings.json");
        assert_eq!(raw["fps"], 30);
        assert_eq!(raw["bitrateMbps"], 24);
        assert_eq!(raw["customGames"][0]["process"], "a.exe");
        assert_eq!(raw["futureSetting"]["nested"], true);
        assert_eq!(raw["audio"]["micEnabled"], false);
        assert_eq!(raw["audio"]["micVolume"], 0.5);
        assert_eq!(raw["audio"]["micAutoGain"], true);
        assert_eq!(raw["hotkeys"]["toggleBuffer"], "CTRL+ALT+b");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn theme_survives_a_restart() {
        let dir = temp_dir("theme");
        {
            let mut store = SettingsStore::open_at(&dir);
            store.set_theme(2).unwrap();
        }
        let reopened = SettingsStore::open_at(&dir);
        assert_eq!(reopened.theme(), 2);
        assert_eq!(read(&dir, "slint-ui.json")["theme"], 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn modeled_values_round_trip() {
        let dir = temp_dir("roundtrip");
        {
            let mut store = SettingsStore::open_at(&dir);
            store.set_buffer_seconds(90).unwrap();
            store.set_max_width(2560).unwrap();
            store.set_encoder(EncoderKind::X264).unwrap();
            store.set_share_base_url("https://example.test").unwrap();
            store.set_auto_detect_games(false).unwrap();
            store.set_save_on_game_exit(false).unwrap();
            store.set_minimize_to_tray(false).unwrap();
            store.set_launch_at_login(true).unwrap();
            store.set_notify_on_clip(false).unwrap();
            store.set_clip_sound(false).unwrap();
            store.set_software_rendering(true).unwrap();
            store.set_mic_enabled(false).unwrap();
            store.set_desktop_enabled(false).unwrap();
        }
        let view = SettingsStore::open_at(&dir).view();
        assert_eq!(view.buffer_seconds, 90);
        assert_eq!(view.max_width, 2560);
        assert_eq!(view.encoder, EncoderKind::X264);
        assert_eq!(view.share_base_url, "https://example.test");
        assert!(!view.auto_detect_games);
        assert!(!view.save_on_game_exit);
        assert!(!view.minimize_to_tray);
        assert!(view.launch_at_login);
        assert!(!view.notify_on_clip);
        assert!(!view.clip_sound);
        assert!(view.software_rendering);
        assert!(!view.mic_enabled);
        assert!(!view.desktop_enabled);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_file_uses_capture_and_audio_defaults() {
        let dir = temp_dir("capture-defaults");
        let view = SettingsStore::open_at(&dir).view();
        assert_eq!(view.bitrate_mbps, 20);
        assert!((view.desktop_volume - 1.0).abs() < 1e-6);
        assert!((view.mic_volume - 1.0).abs() < 1e-6);
        assert_eq!(view.mic_device, None);
        assert!(!view.mic_auto_gain);
        assert!(!view.start_buffer_on_launch);
        assert_eq!(view.capture_monitor, None);
        assert_eq!(view.capture_monitor_id, None);
        assert_eq!(view.capture_monitor_restore_token, None);
        assert_eq!(view.save_clip_hotkey, "ALT+c");
        assert_eq!(view.toggle_buffer_hotkey, "CTRL+ALT+b");
        assert_eq!(view.toggle_mic_hotkey, "CTRL+ALT+m");
        assert!(view.custom_games.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn capture_audio_monitor_and_games_round_trip() {
        let dir = temp_dir("capture-roundtrip");
        fs::write(
            dir.join("settings.json"),
            r#"{
                "bitrateMbps": 50,
                "captureMonitor": {"id": 9, "name": "DP-1", "restoreToken": "tok"},
                "customGames": [{"process": "P.exe", "name": "P"}],
                "futureSetting": {"n": 1},
                "audio": {
                    "desktopVolume": 0.25,
                    "micVolume": 1.75,
                    "micDevice": "mic-3",
                    "micAutoGain": true,
                    "futureAudio": true
                }
            }"#,
        )
        .unwrap();

        let view = SettingsStore::open_at(&dir).view();
        assert_eq!(view.bitrate_mbps, 50);
        assert!((view.desktop_volume - 0.25).abs() < 1e-6);
        assert!((view.mic_volume - 1.75).abs() < 1e-6);
        assert_eq!(view.mic_device.as_deref(), Some("mic-3"));
        assert!(view.mic_auto_gain);
        assert_eq!(view.capture_monitor.as_deref(), Some("DP-1"));
        assert_eq!(view.capture_monitor_id, Some(9));
        assert_eq!(view.capture_monitor_restore_token.as_deref(), Some("tok"));
        assert_eq!(
            view.custom_games,
            vec![CustomGame {
                process: "P.exe".into(),
                name: "P".into(),
            }]
        );

        {
            let mut store = SettingsStore::open_at(&dir);
            store.set_bitrate_mbps(10).unwrap();
            store.set_desktop_volume(2.5).unwrap(); // clamps to 2.0
            store.set_mic_volume(-1.0).unwrap(); // clamps to 0.0
            store.set_mic_device(Some("  ")).unwrap(); // blank = default source
            store.set_mic_auto_gain(false).unwrap();
        }

        let raw = read(&dir, "settings.json");
        assert_eq!(raw["futureSetting"]["n"], 1);
        assert_eq!(raw["audio"]["futureAudio"], true);
        assert_eq!(raw["bitrateMbps"], 10);
        assert_eq!(raw["audio"]["desktopVolume"], 2.0);
        assert_eq!(raw["audio"]["micVolume"], 0.0);
        assert_eq!(raw["audio"]["micDevice"], Value::Null);

        let view = SettingsStore::open_at(&dir).view();
        assert_eq!(view.bitrate_mbps, 10);
        assert!((view.desktop_volume - 2.0).abs() < 1e-6);
        assert!((view.mic_volume - 0.0).abs() < 1e-6);
        assert_eq!(view.mic_device, None);
        assert!(!view.mic_auto_gain);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn custom_games_are_added_updated_and_removed() {
        let dir = temp_dir("custom-games");
        fs::write(
            dir.join("settings.json"),
            r#"{
                "customGames": [{"process": "Old.exe", "name": "Old", "extra": 1}],
                "futureSetting": true
            }"#,
        )
        .unwrap();

        {
            let mut store = SettingsStore::open_at(&dir);
            store.add_custom_game("New.exe", "New Game").unwrap();
            // A matching process updates in place instead of duplicating.
            store.add_custom_game("old.EXE", "Renamed Old").unwrap();
            // A blank display name falls back to the process name.
            store.add_custom_game("  Blank.exe ", "").unwrap();
            assert!(store.add_custom_game("   ", "x").is_err());
        }

        let view = SettingsStore::open_at(&dir).view();
        assert_eq!(
            view.custom_games,
            vec![
                CustomGame {
                    process: "Old.exe".into(),
                    name: "Renamed Old".into(),
                },
                CustomGame {
                    process: "New.exe".into(),
                    name: "New Game".into(),
                },
                CustomGame {
                    process: "Blank.exe".into(),
                    name: "Blank.exe".into(),
                },
            ]
        );
        let raw = read(&dir, "settings.json");
        // Unknown fields survive, both at the root and inside a game entry.
        assert_eq!(raw["customGames"][0]["extra"], 1);
        assert_eq!(raw["futureSetting"], true);

        {
            let mut store = SettingsStore::open_at(&dir);
            store.remove_custom_game("new.exe").unwrap();
        }
        let games = SettingsStore::open_at(&dir).view().custom_games;
        assert_eq!(games.len(), 2);
        assert!(!games.iter().any(|game| game.process == "New.exe"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hotkeys_save_to_their_own_fields() {
        let dir = temp_dir("hotkeys");
        fs::write(
            dir.join("settings.json"),
            r#"{"hotkeys": {"saveClip": "ALT+c", "futureHotkey": "X"}}"#,
        )
        .unwrap();

        {
            let mut store = SettingsStore::open_at(&dir);
            store.set_save_clip_hotkey(" CTRL+ALT+s ").unwrap();
            store
                .set_hotkey(HotkeyAction::ToggleBuffer, "Ctrl+F9")
                .unwrap();
            store.set_toggle_mic_hotkey("").unwrap();
        }

        let raw = read(&dir, "settings.json");
        assert_eq!(raw["hotkeys"]["saveClip"], "CTRL+ALT+s");
        assert_eq!(raw["hotkeys"]["toggleBuffer"], "Ctrl+F9");
        assert_eq!(raw["hotkeys"]["toggleMic"], "");
        assert_eq!(raw["hotkeys"]["futureHotkey"], "X");

        let view = SettingsStore::open_at(&dir).view();
        assert_eq!(view.save_clip_hotkey, "CTRL+ALT+s");
        assert_eq!(view.toggle_buffer_hotkey, "Ctrl+F9");
        assert_eq!(view.toggle_mic_hotkey, "");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reset_restores_capture_and_audio_defaults() {
        let dir = temp_dir("reset");
        {
            let mut store = SettingsStore::open_at(&dir);
            store.set_bitrate_mbps(80).unwrap();
            store.set_desktop_volume(0.2).unwrap();
            store.set_mic_volume(1.9).unwrap();
            store.set_mic_device(Some("mic-9")).unwrap();
            store.set_mic_auto_gain(true).unwrap();
            store.set_start_buffer_on_launch(true).unwrap();
            store.add_custom_game("A.exe", "A").unwrap();
            store.set_toggle_mic_hotkey("CTRL+m").unwrap();
            store.reset_to_defaults().unwrap();
        }

        let view = SettingsStore::open_at(&dir).view();
        assert_eq!(view.bitrate_mbps, 20);
        assert!((view.desktop_volume - 1.0).abs() < 1e-6);
        assert!((view.mic_volume - 1.0).abs() < 1e-6);
        assert_eq!(view.mic_device, None);
        assert!(!view.mic_auto_gain);
        assert!(!view.start_buffer_on_launch);
        assert_eq!(view.capture_monitor, None);
        assert_eq!(view.capture_monitor_restore_token, None);
        assert_eq!(view.toggle_mic_hotkey, "CTRL+ALT+m");
        assert!(view.custom_games.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn capture_changes_ask_the_engine_to_reload() {
        let dir = temp_dir("engine");
        let mut store = SettingsStore::open_at(&dir);
        let before = capture_reloads();
        store.set_bitrate_mbps(30).unwrap();
        store.set_fps(30).unwrap();
        store.set_mic_volume(0.5).unwrap();
        store.set_desktop_volume(0.5).unwrap();
        store.set_mic_device(Some("mic-1")).unwrap();
        store.set_mic_auto_gain(true).unwrap();
        store.set_mic_enabled(false).unwrap();
        store.set_desktop_enabled(false).unwrap();
        store.set_buffer_seconds(45).unwrap();
        store.reset_to_defaults().unwrap();
        let after = capture_reloads();
        // Nine capture setters plus the reset; other tests may add to the same
        // counter, never subtract.
        assert!(
            after >= before + 10,
            "expected a reload after every capture change, got {}",
            after - before
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn choosing_a_folder_creates_it_and_persists() {
        let dir = temp_dir("folder");
        let clips = dir.join("clips");
        let mut store = SettingsStore::open_at(&dir);
        store.set_save_dir(&clips.to_string_lossy()).unwrap();
        assert!(clips.is_dir());
        assert_eq!(
            SettingsStore::open_at(&dir).view().save_dir,
            clips.to_string_lossy()
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
