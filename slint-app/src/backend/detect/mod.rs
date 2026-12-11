//! Game detection: which game is running right now.
//!
//! A background loop polls a `/proc`-shaped directory every few seconds, keeps
//! the most plausible game, and publishes a change event only when the answer
//! changes. Steam is the main source; Heroic, Epic and the person's own process
//! list are best effort.

// The detector is started by the window once it is wired up; the API is kept
// complete here for that integration.
#![allow(dead_code)]

mod procscan;
mod steam;

#[cfg(test)]
mod test_support;

use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::RwLock;

use crate::backend::capture::config::CaptureSettings;
use crate::backend::capture::events::{self, BackendEvent};
use crate::backend::capture::{self};

/// How often `/proc` is scanned. Detection is cheap and a game showing up within
/// three seconds is fast enough for clip naming.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedGame {
    pub id: String,
    pub name: String,
    pub pid: Option<u32>,
}

/// The source a game was recognised through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameSource {
    Steam,
    Heroic,
    Epic,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameInfo {
    pub id: String,
    pub name: String,
    pub source: GameSource,
    pub pid: Option<u32>,
}

impl From<GameInfo> for DetectedGame {
    fn from(game: GameInfo) -> Self {
        Self {
            id: game.id,
            name: game.name,
            pid: game.pid,
        }
    }
}

/// What a game change should do to the replay buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureTrigger {
    None,
    Start,
    Stop,
}

fn current_slot() -> &'static RwLock<Option<GameInfo>> {
    static CURRENT: OnceLock<RwLock<Option<GameInfo>>> = OnceLock::new();
    CURRENT.get_or_init(|| RwLock::new(None))
}

fn current_info() -> Option<GameInfo> {
    current_slot().read().clone()
}

/// The game detected by the most recent poll, if any.
pub fn current() -> Option<DetectedGame> {
    current_info().map(DetectedGame::from)
}

/// Every running process that could be chosen as a custom game, unique and
/// sorted. Launchers and runtimes are left out, so the list reads like the
/// programs the person actually sees running.
pub fn running_processes() -> Vec<String> {
    let root = std::path::Path::new("/proc");
    let mut names: Vec<String> = procscan::list_pids(root)
        .into_iter()
        .filter_map(|pid| procscan::read_comm(root, pid))
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .filter(|name| !procscan::is_ignored_name(name))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Run one detection pass against the real process list. No side effects; the
/// background loop is what publishes changes and drives capture.
pub fn poll() -> super::Result<Option<DetectedGame>> {
    let settings = CaptureSettings::load();
    let libraries = steam::SteamLibraries::new();
    let next = detect_in(
        Path::new("/proc"),
        &libraries,
        settings.auto_detect_games,
        current_info().as_ref(),
        &settings.custom_games,
    );
    Ok(next.map(DetectedGame::from))
}

/// Start the background polling loop once. Publishes [`BackendEvent::GameChanged`]
/// on a change and starts/stops the replay buffer when the settings ask for it.
pub fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }

    let spawned = std::thread::Builder::new()
        .name("shmingus-slint-detect".into())
        .spawn(|| {
            let libraries = steam::SteamLibraries::new();
            log::info!(
                "game detection started ({} Steam steamapps directories)",
                libraries.steamapps_dirs().len()
            );
            loop {
                let settings = CaptureSettings::load();
                let enabled = settings.auto_detect_games;
                let previous = current_info();
                let next = detect_in(
                    Path::new("/proc"),
                    &libraries,
                    enabled,
                    previous.as_ref(),
                    &settings.custom_games,
                );
                // Only a change drives the capture trigger: a manual Stop while
                // a game is still running must not be undone by the next poll.
                if publish(next) {
                    apply_capture_trigger(&settings, previous);
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        });
    if let Err(error) = spawned {
        STARTED.store(false, Ordering::SeqCst);
        log::warn!("could not start game detection: {error}");
    }
}

/// React to a detected game change without blocking the polling loop.
fn apply_capture_trigger(settings: &CaptureSettings, previous: Option<GameInfo>) {
    let next = current_info();
    match capture_trigger(
        settings.auto_detect_games,
        settings.auto_start_on_game,
        next.as_ref(),
    ) {
        CaptureTrigger::None => {}
        CaptureTrigger::Start => {
            if let Some(game) = next.as_ref() {
                log::info!("{} detected; starting the replay buffer", game.name);
            }
            let _ = capture::start_auto();
        }
        CaptureTrigger::Stop => {
            match previous.as_ref() {
                Some(game) if settings.save_on_game_exit => log::info!(
                    "{} exited; saving the buffered moments before stopping",
                    game.name
                ),
                Some(game) => log::info!("{} exited; stopping the replay buffer", game.name),
                None => {}
            }
            let result = if settings.save_on_game_exit {
                // Pass the exiting game so the clip keeps its tag.
                capture::save_and_stop_auto(previous.map(|game| game.name))
            } else {
                capture::stop_auto()
            };
            if let Err(error) = result {
                log::warn!("automatic replay-buffer stop failed: {error}");
            }
        }
    }
}

/// Replace the current game and publish a change, but only when it changed.
///
/// The process id is deliberately not part of the comparison: one game normally
/// owns several processes, and which one the scan reports can change from poll
/// to poll. Only a different game counts as a change.
fn publish(next: Option<GameInfo>) -> bool {
    {
        let mut current = current_slot().write();
        if same_game(current.as_ref(), next.as_ref()) {
            // Same game: refresh the pid without bothering the interface.
            *current = next;
            return false;
        }
        *current = next.clone();
    }
    match &next {
        Some(game) => log::info!(
            "detected {} ({:?}, pid {:?})",
            game.name,
            game.source,
            game.pid
        ),
        None => log::info!("no game detected"),
    }
    events::push(BackendEvent::GameChanged {
        name: next.map(|game| game.name),
    });
    true
}

/// What a game change should do to the capture session.
///
/// A game exit always asks for a stop; the engine itself decides whether the
/// session was auto-started. A game appearing only starts the buffer while
/// `autoStartOnGame` is on. When detection is disabled the empty answer is not a
/// game exit, so nothing is touched.
fn capture_trigger(
    detection_enabled: bool,
    auto_start_on_game: bool,
    next: Option<&GameInfo>,
) -> CaptureTrigger {
    if !detection_enabled {
        return CaptureTrigger::None;
    }
    match next {
        Some(_) if auto_start_on_game => CaptureTrigger::Start,
        Some(_) => CaptureTrigger::None,
        None => CaptureTrigger::Stop,
    }
}

/// Whether two (possibly absent) detections name the same game.
fn same_game(left: Option<&GameInfo>, right: Option<&GameInfo>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.id == right.id && left.name == right.name && left.source == right.source
        }
        _ => false,
    }
}

/// One detection pass. `enabled` mirrors `settings.auto_detect_games`.
fn detect_in(
    proc_root: &Path,
    libraries: &steam::SteamLibraries,
    enabled: bool,
    previous: Option<&GameInfo>,
    custom: &[crate::backend::capture::config::CustomGame],
) -> Option<GameInfo> {
    if !enabled {
        return None;
    }
    let mut candidates = procscan::scan(proc_root, custom);
    resolve_steam_names(&mut candidates, libraries);
    select(&candidates, previous)
}

/// Swap the provisional `Steam App <id>` name for the manifest name.
fn resolve_steam_names(candidates: &mut [procscan::Candidate], libraries: &steam::SteamLibraries) {
    for candidate in candidates {
        if candidate.info.source != GameSource::Steam {
            continue;
        }
        if let Some(app_id) = steam::app_id_from_game_id(&candidate.info.id) {
            candidate.info.name = libraries.display_name(app_id);
        }
    }
}

/// Pick the game to report: the previous one while it is still running,
/// otherwise the most recently started candidate.
fn select(candidates: &[procscan::Candidate], previous: Option<&GameInfo>) -> Option<GameInfo> {
    if let Some(previous) = previous {
        if let Some(found) = candidates.iter().find(|c| c.info.id == previous.id) {
            return Some(found.info.clone());
        }
    }
    candidates
        .iter()
        .max_by(|left, right| {
            left.start_time
                .cmp(&right.start_time)
                .then_with(|| right.pid.cmp(&left.pid))
        })
        .map(|candidate| candidate.info.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::detect::test_support::TempDir;

    fn candidate(pid: u32, start_time: u64, id: &str) -> procscan::Candidate {
        procscan::Candidate {
            pid,
            start_time,
            info: GameInfo {
                id: id.to_string(),
                name: id.to_string(),
                source: GameSource::Steam,
                pid: Some(pid),
            },
        }
    }

    fn game(id: &str) -> GameInfo {
        GameInfo {
            id: id.to_string(),
            name: id.to_string(),
            source: GameSource::Steam,
            pid: None,
        }
    }

    #[test]
    fn picks_the_most_recently_started_game() {
        let candidates = vec![
            candidate(10, 100, "steam:570"),
            candidate(11, 900, "steam:730"),
            candidate(12, 500, "steam:440"),
        ];
        assert_eq!(
            select(&candidates, None).map(|game| game.id),
            Some("steam:730".into())
        );
    }

    #[test]
    fn keeps_the_current_game_while_it_is_running() {
        let previous = game("steam:570");
        let candidates = vec![
            candidate(10, 100, "steam:570"),
            candidate(11, 900, "steam:730"),
        ];
        assert_eq!(
            select(&candidates, Some(&previous)).map(|game| game.id),
            Some("steam:570".into())
        );
    }

    #[test]
    fn clears_when_nothing_runs() {
        assert!(select(&[], None).is_none());
        assert!(select(&[], Some(&game("steam:570"))).is_none());
    }

    #[test]
    fn a_changed_pid_is_not_a_changed_game() {
        let mut first = game("steam:570");
        first.pid = Some(10);
        let mut second = game("steam:570");
        second.pid = Some(11);
        assert!(same_game(Some(&first), Some(&second)));
        assert!(!same_game(Some(&first), Some(&game("steam:730"))));
        assert!(!same_game(Some(&first), None));
        assert!(same_game(None, None));
    }

    #[test]
    fn a_resolved_name_counts_as_a_change() {
        let mut placeholder = game("steam:1091500");
        placeholder.name = "Steam App 1091500".into();
        let mut resolved = game("steam:1091500");
        resolved.name = "Cyberpunk 2077".into();
        assert!(!same_game(Some(&placeholder), Some(&resolved)));
    }

    #[test]
    fn a_disabled_setting_stops_detection() {
        let root = TempDir::new("disabled");
        let dir = root.path().join("200");
        std::fs::create_dir_all(&dir).expect("pid dir");
        std::fs::write(dir.join("environ"), b"SteamAppId=570\0").expect("environ");
        let libraries = steam::SteamLibraries::from_roots(Vec::new());

        assert_eq!(
            detect_in(&root.path(), &libraries, true, None, &[]).map(|game| game.id),
            Some("steam:570".into())
        );
        assert!(detect_in(&root.path(), &libraries, false, None, &[]).is_none());
    }

    #[test]
    fn capture_triggers_follow_the_settings() {
        let game = game("steam:570");
        assert_eq!(
            capture_trigger(true, true, Some(&game)),
            CaptureTrigger::Start
        );
        assert_eq!(
            capture_trigger(true, false, Some(&game)),
            CaptureTrigger::None
        );
        assert_eq!(capture_trigger(true, true, None), CaptureTrigger::Stop);
        assert_eq!(capture_trigger(true, false, None), CaptureTrigger::Stop);
        assert_eq!(capture_trigger(false, true, None), CaptureTrigger::None);
        assert_eq!(
            capture_trigger(false, true, Some(&game)),
            CaptureTrigger::None
        );
    }

    #[test]
    fn fixture_proc_tree_resolves_the_manifest_name() {
        let proc_root = TempDir::new("pipeline-proc");
        let steam_root = TempDir::new("pipeline-steam");
        std::fs::create_dir_all(steam_root.path().join("steamapps")).expect("steamapps");
        std::fs::write(
            steam_root.path().join("steamapps/appmanifest_1091500.acf"),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"1091500\"\n\t\"name\"\t\t\"Cyberpunk 2077\"\n}\n",
        )
        .expect("manifest");

        let pid_dir = proc_root.path().join("300");
        std::fs::create_dir_all(&pid_dir).expect("pid dir");
        std::fs::write(
            pid_dir.join("environ"),
            b"PATH=/usr/bin\0SteamAppId=1091500\0",
        )
        .expect("environ");
        std::fs::write(pid_dir.join("comm"), b"Cyberpunk2077.exe\n").expect("comm");
        let stat = format!("300 (Cyberpunk2077.exe) S {} 4000 0 0", "1 ".repeat(18));
        std::fs::write(pid_dir.join("stat"), stat).expect("stat");

        let libraries = steam::SteamLibraries::from_roots(vec![steam_root.path().to_path_buf()]);
        let detected =
            detect_in(&proc_root.path(), &libraries, true, None, &[]).expect("a game");
        assert_eq!(detected.name, "Cyberpunk 2077");
        assert_eq!(detected.source, GameSource::Steam);
        assert_eq!(detected.pid, Some(300));
    }
}
