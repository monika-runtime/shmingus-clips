//! Capture-facing view of the settings file shared with the Tauri app.
//!
//! The foundation's [`crate::backend::settings::SettingsStore`] models the
//! fields the settings screen shows. The capture engine additionally needs the
//! bitrate, audio volumes, every hotkey and the monitor's restore token, so it
//! reads the same JSON directly and merges its own changes back without
//! touching fields it does not know.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::backend::settings::{config_dir, default_save_dir, EncoderKind};

/// A monitor authorised through the ScreenCast portal. The restore token lets a
/// later session skip the picker and reopen the same stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedMonitor {
    pub id: u32,
    pub name: String,
    pub restore_token: Option<String>,
}

/// A process the person added by hand so detection does not need a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomGame {
    pub process: String,
    pub name: String,
}

impl CustomGame {
    /// The JSON shape both frontends store under `customGames`.
    pub fn to_value(&self) -> Value {
        json!({ "process": self.process, "name": self.name })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioSettings {
    pub desktop_enabled: bool,
    pub desktop_volume: f32,
    pub mic_enabled: bool,
    pub mic_device: Option<String>,
    pub mic_volume: f32,
    pub mic_auto_gain: bool,
    /// Experimental: run the microphone through WebRTC's noise suppressor.
    pub mic_noise_suppression: bool,
    /// Noise suppression strength: 0 low, 1 moderate, 2 high, 3 very high.
    pub mic_noise_suppression_level: u8,
    /// Microphone gate threshold in dBFS. -60 means the gate is off.
    pub mic_gate_db: f32,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            desktop_enabled: true,
            desktop_volume: 1.0,
            mic_enabled: true,
            mic_device: None,
            mic_volume: 1.0,
            mic_auto_gain: false,
            mic_noise_suppression: false,
            mic_noise_suppression_level: 2,
            mic_gate_db: -60.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hotkeys {
    pub save_clip: String,
    pub toggle_buffer: String,
    pub toggle_mic: String,
}

impl Default for Hotkeys {
    fn default() -> Self {
        Self {
            save_clip: "ALT+c".into(),
            toggle_buffer: "CTRL+ALT+b".into(),
            toggle_mic: "CTRL+ALT+m".into(),
        }
    }
}

/// The subset of `settings.json` the capture engine and game detection use.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureSettings {
    pub save_dir: String,
    pub buffer_seconds: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub max_width: u32,
    pub encoder: EncoderKind,
    pub notify_on_clip: bool,
    pub clip_sound: bool,
    pub auto_detect_games: bool,
    pub auto_start_on_game: bool,
    pub save_on_game_exit: bool,
    pub capture_monitor: Option<SavedMonitor>,
    pub audio: AudioSettings,
    pub hotkeys: Hotkeys,
    pub custom_games: Vec<CustomGame>,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            save_dir: default_save_dir(),
            buffer_seconds: 30,
            fps: 60,
            bitrate_mbps: 20,
            max_width: 1920,
            encoder: EncoderKind::Auto,
            notify_on_clip: true,
            clip_sound: true,
            auto_detect_games: true,
            auto_start_on_game: true,
            save_on_game_exit: true,
            capture_monitor: None,
            audio: AudioSettings::default(),
            hotkeys: Hotkeys::default(),
            custom_games: Vec::new(),
        }
    }
}

impl CaptureSettings {
    /// Read the live settings file, falling back to defaults.
    pub fn load() -> Self {
        Self::from_path(&settings_path())
    }

    pub fn from_path(path: &Path) -> Self {
        let raw = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::Object(Map::new()));
        Self::from_value(&raw)
    }

    fn from_value(raw: &Value) -> Self {
        let defaults = Self::default();
        let audio = raw.get("audio");
        let hotkeys = raw.get("hotkeys");

        Self {
            save_dir: string(raw, "saveDir").unwrap_or(defaults.save_dir),
            buffer_seconds: number(raw, "bufferSeconds")
                .unwrap_or(defaults.buffer_seconds)
                .clamp(5, 300),
            fps: number(raw, "fps").unwrap_or(defaults.fps).clamp(15, 120),
            bitrate_mbps: number(raw, "bitrateMbps")
                .unwrap_or(defaults.bitrate_mbps)
                .clamp(2, 100),
            max_width: number(raw, "maxWidth")
                .unwrap_or(defaults.max_width)
                .min(7680),
            encoder: EncoderKind::from_name(string(raw, "encoder").as_deref().unwrap_or("")),
            notify_on_clip: boolean(raw, "notifyOnClip", defaults.notify_on_clip),
            clip_sound: boolean(raw, "clipSound", defaults.clip_sound),
            auto_detect_games: boolean(raw, "autoDetectGames", defaults.auto_detect_games),
            auto_start_on_game: boolean(raw, "autoStartOnGame", defaults.auto_start_on_game),
            save_on_game_exit: boolean(raw, "saveOnGameExit", defaults.save_on_game_exit),
            capture_monitor: raw
                .get("captureMonitor")
                .filter(|value| value.is_object())
                .and_then(|value| serde_json::from_value::<SavedMonitor>(value.clone()).ok()),
            audio: AudioSettings {
                desktop_enabled: boolean(
                    audio.unwrap_or(&Value::Null),
                    "desktopEnabled",
                    defaults.audio.desktop_enabled,
                ),
                desktop_volume: number_f32(audio.unwrap_or(&Value::Null), "desktopVolume")
                    .unwrap_or(defaults.audio.desktop_volume)
                    .clamp(0.0, 2.0),
                mic_enabled: boolean(
                    audio.unwrap_or(&Value::Null),
                    "micEnabled",
                    defaults.audio.mic_enabled,
                ),
                mic_device: audio
                    .and_then(|value| value.get("micDevice"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|device| !device.trim().is_empty()),
                mic_volume: number_f32(audio.unwrap_or(&Value::Null), "micVolume")
                    .unwrap_or(defaults.audio.mic_volume)
                    .clamp(0.0, 2.0),
                mic_auto_gain: boolean(
                    audio.unwrap_or(&Value::Null),
                    "micAutoGain",
                    defaults.audio.mic_auto_gain,
                ),
                mic_noise_suppression: boolean(
                    audio.unwrap_or(&Value::Null),
                    "micNoiseSuppression",
                    defaults.audio.mic_noise_suppression,
                ),
                mic_noise_suppression_level: audio
                    .and_then(|audio| audio.get("micNoiseSuppressionLevel"))
                    .and_then(Value::as_u64)
                    .unwrap_or(defaults.audio.mic_noise_suppression_level as u64)
                    .min(3) as u8,
                mic_gate_db: number_f32(audio.unwrap_or(&Value::Null), "micGateDb")
                    .unwrap_or(defaults.audio.mic_gate_db)
                    .clamp(-60.0, -6.0),
            },
            hotkeys: Hotkeys {
                save_clip: string(hotkeys.unwrap_or(&Value::Null), "saveClip")
                    .unwrap_or(defaults.hotkeys.save_clip),
                toggle_buffer: string(hotkeys.unwrap_or(&Value::Null), "toggleBuffer")
                    .unwrap_or(defaults.hotkeys.toggle_buffer),
                toggle_mic: string(hotkeys.unwrap_or(&Value::Null), "toggleMic")
                    .unwrap_or(defaults.hotkeys.toggle_mic),
            },
            custom_games: parse_custom_games(raw),
        }
    }
}

/// Read the `customGames` array, skipping entries without a usable process and
/// defaulting a blank display name to the process name.
pub(crate) fn parse_custom_games(raw: &Value) -> Vec<CustomGame> {
    raw.get("customGames")
        .and_then(Value::as_array)
        .map(|games| {
            games
                .iter()
                .filter_map(|game| {
                    let process = game.get("process").and_then(Value::as_str)?.trim();
                    if process.is_empty() {
                        return None;
                    }
                    let name = game
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .unwrap_or(process);
                    Some(CustomGame {
                        process: process.to_owned(),
                        name: name.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `~/.config/shmingus-clips/settings.json`, the file both frontends use.
pub fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

/// Remember the monitor the portal handed back so the next start can reuse it.
pub fn persist_monitor(monitor: &SavedMonitor) {
    let _ = persist_monitor_at(&settings_path(), monitor);
}

pub(crate) fn persist_monitor_at(path: &Path, monitor: &SavedMonitor) -> io::Result<()> {
    let value = serde_json::to_value(monitor)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    update(path, move |root| {
        root.insert("captureMonitor".to_owned(), value);
    })
}

/// Persist the microphone mute state toggled by the global hotkey.
pub fn persist_mic_enabled(enabled: bool) {
    let _ = update(&settings_path(), move |root| {
        let audio = root
            .entry("audio".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !audio.is_object() {
            *audio = Value::Object(Map::new());
        }
        audio
            .as_object_mut()
            .expect("audio is an object")
            .insert("micEnabled".to_owned(), json!(enabled));
    });
}

/// Write the desktop audio switch, keeping every other field.
pub fn persist_desktop_enabled(enabled: bool) {
    let _ = update(&settings_path(), move |root| {
        let audio = root
            .entry("audio".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !audio.is_object() {
            *audio = Value::Object(Map::new());
        }
        audio
            .as_object_mut()
            .expect("audio is an object")
            .insert("desktopEnabled".to_owned(), json!(enabled));
    });
}

/// Read-modify-write the settings document, replacing it atomically and keeping
/// every field the caller did not touch.
fn update(path: &Path, change: impl FnOnce(&mut Map<String, Value>)) -> io::Result<()> {
    let mut raw = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()));
    let root = match raw.as_object_mut() {
        Some(root) => root,
        None => unreachable!("filtered to an object"),
    };
    change(root);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_extension(format!("json.{}.{sequence}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(&raw)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    fs::write(&temporary, text)?;
    fs::rename(temporary, path)
}

fn string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn number(value: &Value, key: &str) -> Option<u32> {
    let stored = value.get(key)?;
    stored
        .as_u64()
        .map(|number| number.min(u64::from(u32::MAX)) as u32)
        .or_else(|| stored.as_str().and_then(|text| text.trim().parse().ok()))
}

fn number_f32(value: &Value, key: &str) -> Option<f32> {
    let stored = value.get(key)?;
    stored
        .as_f64()
        .map(|number| number as f32)
        .or_else(|| stored.as_str().and_then(|text| text.trim().parse().ok()))
}

fn boolean(value: &Value, key: &str, default: bool) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "shmingus-slint-capture-config-{}-{name}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn missing_file_uses_tauri_defaults() {
        let dir = temp_dir("defaults");
        let settings = CaptureSettings::from_path(&dir.join("settings.json"));
        assert_eq!(settings.buffer_seconds, 30);
        assert_eq!(settings.fps, 60);
        assert_eq!(settings.bitrate_mbps, 20);
        assert_eq!(settings.max_width, 1920);
        assert_eq!(settings.encoder, EncoderKind::Auto);
        assert!(settings.audio.desktop_enabled);
        assert!(settings.audio.mic_enabled);
        assert_eq!(settings.hotkeys.save_clip, "ALT+c");
        assert_eq!(settings.hotkeys.toggle_buffer, "CTRL+ALT+b");
        assert!(settings.auto_start_on_game);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_capture_fields_and_custom_games() {
        let dir = temp_dir("fields");
        let path = dir.join("settings.json");
        fs::write(
            &path,
            r#"{
                "saveDir": "/tmp/clips",
                "bufferSeconds": 90,
                "fps": 30,
                "bitrateMbps": 12,
                "maxWidth": 2560,
                "encoder": "nvenc",
                "audio": {
                    "desktopEnabled": false,
                    "desktopVolume": 0.5,
                    "micEnabled": true,
                    "micDevice": "mic-1",
                    "micVolume": 1.5,
                    "micAutoGain": true
                },
                "hotkeys": {"saveClip": "CTRL+s", "toggleBuffer": "CTRL+b", "toggleMic": "CTRL+m"},
                "captureMonitor": {"id": 7, "name": "Monitor 2560x1440", "restoreToken": "token"},
                "customGames": [{"process": "MyGame.exe", "name": "My Game"}, {"process": "  "}]
            }"#,
        )
        .unwrap();

        let settings = CaptureSettings::from_path(&path);
        assert_eq!(settings.save_dir, "/tmp/clips");
        assert_eq!(settings.buffer_seconds, 90);
        assert_eq!(settings.fps, 30);
        assert_eq!(settings.bitrate_mbps, 12);
        assert_eq!(settings.max_width, 2560);
        assert_eq!(settings.encoder, EncoderKind::Nvenc);
        assert!(!settings.audio.desktop_enabled);
        assert!((settings.audio.desktop_volume - 0.5).abs() < 1e-6);
        assert_eq!(settings.audio.mic_device.as_deref(), Some("mic-1"));
        assert!(settings.audio.mic_auto_gain);
        assert_eq!(settings.hotkeys.save_clip, "CTRL+s");
        assert_eq!(settings.hotkeys.toggle_mic, "CTRL+m");
        assert_eq!(
            settings.capture_monitor,
            Some(SavedMonitor {
                id: 7,
                name: "Monitor 2560x1440".into(),
                restore_token: Some("token".into()),
            })
        );
        assert_eq!(settings.custom_games.len(), 1);
        assert_eq!(settings.custom_games[0].name, "My Game");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn persisting_the_monitor_keeps_unmodeled_fields() {
        let dir = temp_dir("persist");
        let path = dir.join("settings.json");
        fs::write(
            &path,
            r#"{"bitrateMbps": 24, "futureSetting": {"nested": true}, "audio": {"micVolume": 0.4}}"#,
        )
        .unwrap();

        persist_monitor_at(
            &path,
            &SavedMonitor {
                id: 3,
                name: "Monitor".into(),
                restore_token: Some("abc".into()),
            },
        )
        .unwrap();
        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["captureMonitor"]["id"], 3);
        assert_eq!(raw["captureMonitor"]["restoreToken"], "abc");
        assert_eq!(raw["bitrateMbps"], 24);
        assert_eq!(raw["futureSetting"]["nested"], true);
        assert_eq!(raw["audio"]["micVolume"], 0.4);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn persisting_the_mic_keeps_the_audio_section() {
        let dir = temp_dir("mic");
        let path = dir.join("settings.json");
        fs::write(&path, r#"{"audio": {"micEnabled": true, "micVolume": 0.5}}"#).unwrap();
        update(&path, |root| {
            let audio = root
                .entry("audio".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            audio["micEnabled"] = json!(false);
        })
        .unwrap();
        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["audio"]["micEnabled"], false);
        assert_eq!(raw["audio"]["micVolume"], 0.5);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn custom_games_skip_malformed_entries_and_default_names() {
        let raw = json!({
            "customGames": [
                {"process": "Game.exe", "name": "Game"},
                {"process": "  "},
                {"name": "no process"},
                "not an object",
                {"process": "Other.exe"}
            ]
        });
        let games = parse_custom_games(&raw);
        assert_eq!(games.len(), 2);
        assert_eq!(
            games[0],
            CustomGame {
                process: "Game.exe".into(),
                name: "Game".into(),
            }
        );
        assert_eq!(
            games[1],
            CustomGame {
                process: "Other.exe".into(),
                name: "Other.exe".into(),
            }
        );
        assert!(parse_custom_games(&json!({"customGames": "nope"})).is_empty());
        assert!(parse_custom_games(&json!({})).is_empty());
    }

    #[test]
    fn custom_game_values_round_trip_through_the_parser() {
        let game = CustomGame {
            process: "MyGame.exe".into(),
            name: "My Game".into(),
        };
        let raw = json!({ "customGames": [game.to_value()] });
        assert_eq!(parse_custom_games(&raw), vec![game]);
    }

    /// `apply_settings` in the engine re-reads the file through `from_path`, so
    /// every field it applies must be visible here after a change.
    #[test]
    fn apply_settings_reads_every_capture_change() {
        let dir = temp_dir("apply");
        let path = dir.join("settings.json");
        fs::write(
            &path,
            r#"{"fps": 60, "bitrateMbps": 20, "audio": {"micVolume": 1.0, "desktopVolume": 1.0}}"#,
        )
        .unwrap();
        let before = CaptureSettings::from_path(&path);

        fs::write(
            &path,
            r#"{"fps": 30, "bitrateMbps": 35,
                "audio": {"micVolume": 0.4, "desktopVolume": 1.5, "micDevice": "mic-2"}}"#,
        )
        .unwrap();
        let after = CaptureSettings::from_path(&path);

        assert_eq!(before.fps, 60);
        assert_eq!(after.fps, 30);
        assert_eq!(after.bitrate_mbps, 35);
        assert!((after.audio.mic_volume - 0.4).abs() < 1e-6);
        assert!((after.audio.desktop_volume - 1.5).abs() < 1e-6);
        assert_eq!(after.audio.mic_device.as_deref(), Some("mic-2"));
        assert_ne!(before.audio.mic_device, after.audio.mic_device);
        fs::remove_dir_all(dir).unwrap();
    }
}
