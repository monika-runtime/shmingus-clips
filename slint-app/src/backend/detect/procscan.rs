//! Scanning a `/proc`-shaped directory for running games.
//!
//! Everything here takes the proc root as a parameter so the scanner can run
//! against a fixture directory in tests. Entries disappearing between listing
//! and reading a file are expected (processes exit); every read is fallible and
//! skipped, never panicked on.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::backend::capture::config::CustomGame;

use super::{GameInfo, GameSource};

/// A running process that looks like a game, with the data needed to pick
/// between several of them.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub pid: u32,
    /// `/proc/<pid>/stat` field 22, in clock ticks since boot. Orders launches.
    pub start_time: u64,
    pub info: GameInfo,
}

/// Environment variables Steam exports into the processes of a launched game,
/// most specific first.
const STEAM_ID_VARS: [&str; 3] = ["SteamAppId", "SteamGameId", "SteamOverlayGameId"];

/// Process names that are part of a launcher or a runtime rather than a game.
/// Compared case-insensitively as prefixes.
const IGNORED_PREFIXES: [&str; 19] = [
    "steam",
    "wine",
    "proton",
    "pressure-vessel",
    "pv-bwrap",
    "reaper",
    "bwrap",
    "gamescope",
    "heroic",
    "lutris",
    "shmingus-clips",
    "epicgameslauncher",
    "epicwebhelper",
    "epiconlineservices",
    "easyanticheat",
    "eac_",
    "eosoverlay",
    "start_protected_game",
    "legendary",
];

/// Parse a NUL-separated `/proc/<pid>/environ` block.
pub fn parse_environ(block: &[u8]) -> HashMap<String, String> {
    block
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let text = std::str::from_utf8(entry).ok()?;
            let (key, value) = text.split_once('=')?;
            if key.is_empty() {
                return None;
            }
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

/// PIDs listed in `<proc_root>`, skipping anything that is not a numeric
/// directory.
pub fn list_pids(proc_root: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let pid = name.to_str()?.parse::<u32>().ok()?;
            Some(pid)
        })
        .collect()
}

fn read_file(proc_root: &Path, pid: u32, name: &str) -> Option<Vec<u8>> {
    std::fs::read(proc_root.join(pid.to_string()).join(name)).ok()
}

pub fn read_environ(proc_root: &Path, pid: u32) -> Option<HashMap<String, String>> {
    let block = read_file(proc_root, pid, "environ")?;
    Some(parse_environ(&block))
}

pub fn read_comm(proc_root: &Path, pid: u32) -> Option<String> {
    let bytes = read_file(proc_root, pid, "comm")?;
    let text = String::from_utf8_lossy(&bytes);
    Some(text.trim_end_matches('\n').to_string())
}

/// The process command line, NUL separators replaced by spaces. May be empty
/// for a kernel-protected process.
pub fn read_cmdline(proc_root: &Path, pid: u32) -> Option<String> {
    let raw = std::fs::read(proc_root.join(pid.to_string()).join("cmdline")).ok()?;
    let text = raw
        .split(|byte| *byte == 0)
        .filter_map(|part| std::str::from_utf8(part).ok())
        .collect::<Vec<_>>()
        .join(" ");
    (!text.trim().is_empty()).then_some(text)
}

pub fn read_exe(proc_root: &Path, pid: u32) -> Option<PathBuf> {
    std::fs::read_link(proc_root.join(pid.to_string()).join("exe")).ok()
}

/// Field 22 of `/proc/<pid>/stat`: the process start time. The `comm` field is
/// wrapped in parentheses and may itself contain spaces or parentheses, so it
/// is stripped from the last `)` before splitting the numeric fields.
pub fn parse_start_time(stat: &str) -> Option<u64> {
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    rest.split_whitespace().nth(19)?.parse().ok()
}

pub fn read_start_time(proc_root: &Path, pid: u32) -> Option<u64> {
    let bytes = read_file(proc_root, pid, "stat")?;
    parse_start_time(&String::from_utf8_lossy(&bytes))
}

/// The Steam app id exported into `env`, if any. `0` and non-numeric values
/// (Steam sets `SteamAppId=0` for its own helpers) are rejected.
pub fn steam_app_id(env: &HashMap<String, String>) -> Option<u32> {
    for key in STEAM_ID_VARS {
        let Some(value) = env.get(key) else { continue };
        let Ok(id) = value.trim().parse::<u32>() else {
            continue;
        };
        if id > 0 {
            return Some(id);
        }
    }
    None
}

/// Title Heroic exports to a launched game.
pub fn heroic_title(env: &HashMap<String, String>) -> Option<String> {
    for key in ["HEROIC_GAME_TITLE", "HEROIC_APP_NAME"] {
        let Some(value) = env.get(key).map(|value| value.trim()) else {
            continue;
        };
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// Whether an environment is worth reading further.
pub fn looks_like_game(env: &HashMap<String, String>) -> bool {
    steam_app_id(env).is_some() || heroic_title(env).is_some()
}

pub fn is_ignored_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    IGNORED_PREFIXES.iter().any(|prefix| {
        // `/proc/<pid>/comm` is truncated to 15 characters, so an ignored name
        // that is longer must still match its truncated form.
        lower.starts_with(prefix) || (lower.len() >= 6 && prefix.starts_with(&lower))
    })
}

/// Proton/wine wrappers that carry the game's command line. Epic's launcher
/// starts Fortnite through a wrapper literally named `steam.exe`, which the
/// generic ignore list would otherwise drop.
fn is_wrapper_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "steam",
        "wine",
        "proton",
        "pressure-vessel",
        "pv-bwrap",
        "reaper",
        "bwrap",
        "gamescope",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// Launchers, runtimes and Shmingus Clips itself inherit the same environment as
/// the game (Proton even reuses `SteamAppId`), so they must not be reported as
/// the running game.
pub fn is_ignored_process(comm: &str, exe: Option<&Path>) -> bool {
    if is_ignored_name(comm) {
        return true;
    }
    if let Some(exe) = exe {
        if let Some(file) = exe.file_name().and_then(|file| file.to_str()) {
            if is_ignored_name(file) {
                return true;
            }
        }
        if let Some(dir) = exe.to_str() {
            if dir.to_ascii_lowercase().contains("/shmingus-clips/") {
                return true;
            }
        }
    }
    false
}

/// Turn the environment of one process into the game it belongs to.
pub fn candidate_from_env(pid: u32, env: &HashMap<String, String>) -> Option<GameInfo> {
    if let Some(app_id) = steam_app_id(env) {
        return Some(GameInfo {
            id: format!("steam:{app_id}"),
            // Replaced by the manifest name in `resolve_steam_names`.
            name: format!("Steam App {app_id}"),
            source: GameSource::Steam,
            pid: Some(pid),
        });
    }
    if let Some(title) = heroic_title(env) {
        let app = env
            .get("HEROIC_GAME_APP_NAME")
            .map(|app| app.trim())
            .filter(|app| !app.is_empty())
            .unwrap_or(title.as_str());
        return Some(GameInfo {
            id: format!("heroic:{app}"),
            name: title,
            source: GameSource::Heroic,
            pid: Some(pid),
        });
    }
    None
}

/// Match a person's own process list before anything else, so a game with no
/// launcher manifest still counts.
pub fn candidate_from_custom(
    pid: u32,
    comm: &str,
    exe: Option<&Path>,
    cmdline: Option<&str>,
    custom: &[CustomGame],
) -> Option<GameInfo> {
    let comm = comm.to_ascii_lowercase();
    let file = exe
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let command = cmdline.unwrap_or_default().to_ascii_lowercase();
    for game in custom {
        let needle = game.process.trim().to_ascii_lowercase();
        if needle.is_empty() {
            continue;
        }
        let hit = comm == needle
            || file == needle
            || comm.starts_with(&needle)
            || file.starts_with(&needle)
            || (!command.is_empty() && command.contains(&needle));
        if hit {
            let name = game.name.trim();
            return Some(GameInfo {
                id: format!("custom:{needle}"),
                name: if name.is_empty() {
                    game.process.trim().to_string()
                } else {
                    name.to_string()
                },
                source: GameSource::Custom,
                pid: Some(pid),
            });
        }
    }
    None
}

/// Games recognised by their process name, for launchers that export no usable
/// environment (Epic's Linux client, or processes a kernel anti-cheat makes
/// unreadable).
pub fn candidate_from_process(
    pid: u32,
    comm: &str,
    exe: Option<&Path>,
    cmdline: Option<&str>,
) -> Option<GameInfo> {
    let command = cmdline.unwrap_or_default().to_ascii_lowercase();
    let comm = comm.to_ascii_lowercase();
    let file = exe
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if comm.starts_with("fortniteclient")
        || file.starts_with("fortniteclient")
        || command.contains("fortnitebootstrapper")
        || command.contains("/fortnitegame/")
        || command.contains("-epicapp=fortnite")
    {
        return Some(GameInfo {
            id: "epic:fortnite".into(),
            name: "Fortnite".into(),
            source: GameSource::Epic,
            pid: Some(pid),
        });
    }

    // Another Epic title launched through Proton: the launcher passes
    // `-epicapp=<slug>` to the wrapper's command line.
    if let Some(app) = command
        .split_whitespace()
        .find_map(|word| word.strip_prefix("-epicapp="))
    {
        let app = app.trim_matches('"');
        if !app.is_empty() && app != "epicportal" {
            let display = display_name(app);
            return Some(GameInfo {
                id: format!("epic:{}", app.to_ascii_lowercase()),
                name: display,
                source: GameSource::Epic,
                pid: Some(pid),
            });
        }
    }

    // Other Epic Linux builds: <Dir>/<Game>-Shipping[-Linux]/<Game>-Shipping.
    let looks_epic = exe
        .map(|path| {
            let lower = path.to_string_lossy().to_ascii_lowercase();
            lower.contains("/epic games/") || lower.contains("/com.epicgames/")
        })
        .unwrap_or(false);
    if !looks_epic {
        return None;
    }
    let stem = file
        .split("-shipping")
        .next()
        .unwrap_or(&file)
        .trim_end_matches(".exe");
    if stem.is_empty() || (stem == file && !comm.contains("shipping")) {
        return None;
    }
    Some(GameInfo {
        id: format!("epic:{}", stem.to_ascii_lowercase()),
        name: display_name(stem),
        source: GameSource::Epic,
        pid: Some(pid),
    })
}

fn display_name(slug: &str) -> String {
    slug.split(['-', '_'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every process under `proc_root` that belongs to a game.
pub fn scan(proc_root: &Path, custom: &[CustomGame]) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    for pid in list_pids(proc_root) {
        // A process may exit between `read_dir` and this read: skip it.
        let comm = read_comm(proc_root, pid).unwrap_or_default();
        let exe = read_exe(proc_root, pid);
        let cmdline = read_cmdline(proc_root, pid);
        if let Some(info) =
            candidate_from_custom(pid, &comm, exe.as_deref(), cmdline.as_deref(), custom)
        {
            let start_time = read_start_time(proc_root, pid).unwrap_or(0);
            candidates.push(Candidate {
                pid,
                start_time,
                info,
            });
            continue;
        }
        let ignored = is_ignored_process(&comm, exe.as_deref());
        if ignored {
            // A Proton wrapper named like a launcher can still be the game
            // process; its command line says so. Real anti-cheat and Epic
            // helper names are never rescued this way.
            let wrapper = is_wrapper_name(&comm)
                || exe
                    .as_deref()
                    .and_then(|path| path.file_name())
                    .map(|name| is_wrapper_name(&name.to_string_lossy()))
                    .unwrap_or(false);
            let Some(info) = wrapper
                .then(|| candidate_from_process(pid, &comm, exe.as_deref(), cmdline.as_deref()))
                .flatten()
            else {
                continue;
            };
            let start_time = read_start_time(proc_root, pid).unwrap_or(0);
            candidates.push(Candidate {
                pid,
                start_time,
                info,
            });
            continue;
        }
        // The environment is the richest signal (Steam, Heroic). Some
        // processes hide it from kernel anti-cheat, so a known process name is
        // the fallback rather than giving up.
        let from_env = read_environ(proc_root, pid)
            .filter(|env| looks_like_game(env))
            .and_then(|env| candidate_from_env(pid, &env));
        let Some(info) = from_env
            .or_else(|| candidate_from_process(pid, &comm, exe.as_deref(), cmdline.as_deref()))
        else {
            continue;
        };
        let start_time = read_start_time(proc_root, pid).unwrap_or(0);
        candidates.push(Candidate {
            pid,
            start_time,
            info,
        });
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::detect::test_support::TempDir;

    fn env_of(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn parses_nul_separated_environ() {
        let block = b"PATH=/usr/bin\0SteamAppId=570\0BADENTRY\0=nameless\0";
        let env = parse_environ(block);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(env.get("SteamAppId").map(String::as_str), Some("570"));
        assert_eq!(env.len(), 2);
    }

    #[test]
    fn steam_id_prefers_the_most_specific_variable() {
        let env = env_of(&[
            ("SteamOverlayGameId", "999"),
            ("SteamGameId", "570"),
            ("SteamAppId", "570"),
        ]);
        assert_eq!(steam_app_id(&env), Some(570));
        assert_eq!(steam_app_id(&env_of(&[("SteamAppId", "0")])), None);
        assert_eq!(steam_app_id(&env_of(&[("SteamAppId", "nonsteam")])), None);
    }

    #[test]
    fn builds_launcher_candidates() {
        let steam = candidate_from_env(42, &env_of(&[("SteamAppId", "570")])).expect("steam");
        assert_eq!(steam.id, "steam:570");
        assert_eq!(steam.source, GameSource::Steam);

        let heroic = candidate_from_env(
            7,
            &env_of(&[
                ("HEROIC_GAME_TITLE", "Celeste"),
                ("HEROIC_GAME_APP_NAME", "celeste-gog"),
            ]),
        )
        .expect("heroic");
        assert_eq!(heroic.id, "heroic:celeste-gog");
        assert_eq!(heroic.name, "Celeste");
        assert_eq!(heroic.source, GameSource::Heroic);

        assert!(candidate_from_env(1, &env_of(&[("PATH", "/usr/bin")])).is_none());
        assert!(!looks_like_game(&env_of(&[("PATH", "/usr/bin")])));
    }

    #[test]
    fn launchers_and_anti_cheat_are_ignored() {
        for comm in [
            "steam",
            "steamwebhelper",
            "wine64-preloader",
            "proton",
            "pressure-vessel",
            "heroic",
            "lutris",
            "shmingus-clips",
            "EasyAntiCheat",
            "EpicGamesLauncher",
            "EOSOverlayRende",
            "start_protected_game",
        ] {
            assert!(is_ignored_process(comm, None), "{comm} should be ignored");
        }
        assert!(!is_ignored_process("Celeste.exe", None));
        assert!(is_ignored_process(
            "something",
            Some(Path::new(
                "/home/user/shmingus-clips/src-tauri/target/debug/shmingus-clips"
            ))
        ));
    }

    #[test]
    fn recognises_fortnite_and_epic_builds() {
        let fortnite = candidate_from_process(7, "FortniteClient-", None, None).expect("fortnite");
        assert_eq!(fortnite.id, "epic:fortnite");
        assert_eq!(fortnite.source, GameSource::Epic);

        let exe = Path::new("/games/Epic Games/Alan Wake 2/AlanWake2-Shipping/AlanWake2-Shipping");
        let epic = candidate_from_process(9, "AlanWake2-Shipp", Some(exe), None).expect("epic");
        assert_eq!(epic.name, "Alanwake2");

        let from_cmdline = candidate_from_process(
            5,
            "steam.exe",
            Some(Path::new("/usr/lib/proton/steam.exe")),
            Some("/mnt/games/Fortnite/FortniteGame/Binaries/Win64/FortniteBootstrapper.exe -epicapp=Fortnite"),
        )
        .expect("fortnite from cmdline");
        assert_eq!(from_cmdline.id, "epic:fortnite");

        let rocket = candidate_from_process(
            6,
            "steam.exe",
            None,
            Some("wrapper -epicapp=rocket-league"),
        )
        .expect("epic app");
        assert_eq!(rocket.id, "epic:rocket-league");
        assert_eq!(rocket.name, "Rocket League");

        assert!(candidate_from_process(11, "bash", Some(Path::new("/usr/bin/bash")), None).is_none());
    }

    #[test]
    fn custom_processes_are_matched_case_insensitively() {
        let custom = vec![CustomGame {
            process: "MyGame.exe".into(),
            name: "My Game".into(),
        }];
        let hit = candidate_from_custom(3, "mygame.exe", None, None, &custom).expect("match");
        assert_eq!(hit.name, "My Game");
        assert_eq!(hit.source, GameSource::Custom);

        let from_cmdline = candidate_from_custom(
            4,
            "wine-preloader",
            None,
            Some("/games/MyGame.exe --run"),
            &custom,
        )
        .expect("cmdline match");
        assert_eq!(from_cmdline.name, "My Game");
        assert!(candidate_from_custom(5, "other", None, None, &custom).is_none());
    }

    #[test]
    fn start_time_ignores_braces_and_spaces_in_comm() {
        let stat =
            "4242 (My Game (beta)) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 180000 20 21";
        assert_eq!(parse_start_time(stat), Some(180_000));
        assert_eq!(parse_start_time("garbage"), None);
    }

    fn fake_process(root: &Path, pid: u32, comm: &str, start_time: u64, env: &[(&str, &str)]) {
        let dir = root.join(pid.to_string());
        std::fs::create_dir_all(&dir).expect("proc dir");
        let environ: Vec<u8> = env
            .iter()
            .flat_map(|(key, value)| format!("{key}={value}\0").into_bytes())
            .collect();
        std::fs::write(dir.join("environ"), environ).expect("environ");
        std::fs::write(dir.join("comm"), format!("{comm}\n")).expect("comm");
        let stat = format!("{pid} ({comm}) S {} {start_time} 0 0", "1 ".repeat(18));
        std::fs::write(dir.join("stat"), stat).expect("stat");
    }

    #[test]
    fn scans_a_fixture_proc_tree() {
        let root = TempDir::new("scan");
        fake_process(root.path(), 100, "Game.exe", 500, &[("SteamAppId", "570")]);
        fake_process(
            root.path(),
            101,
            "Celeste.exe",
            700,
            &[("HEROIC_GAME_TITLE", "Celeste")],
        );
        fake_process(
            root.path(),
            102,
            "wineserver",
            900,
            &[("SteamAppId", "570")],
        );
        std::fs::create_dir_all(root.path().join("103")).expect("empty pid dir");
        std::fs::create_dir_all(root.path().join("self")).ok();

        let mut candidates = scan(root.path(), &[]);
        candidates.sort_by_key(|candidate| candidate.pid);
        assert_eq!(
            candidates.iter().map(|c| c.pid).collect::<Vec<_>>(),
            vec![100, 101]
        );
        assert_eq!(candidates[0].start_time, 500);
        assert_eq!(candidates[1].info.name, "Celeste");
    }

    #[test]
    fn scan_tolerates_a_missing_proc_root() {
        let root = TempDir::new("missing");
        assert!(scan(&root.path().join("does-not-exist"), &[]).is_empty());
    }
}
