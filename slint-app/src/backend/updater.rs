//! Update checks against the signed release feed.
//!
//! Fetches the Slint release manifest, compares its version with the running
//! build, downloads the signed AppImage, verifies it and restarts into it.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::process::{Command, Stdio};

use serde::Deserialize;

use super::{BackendError, Result};

/// The single release feed; after cutover its Linux entry is the Slint AppImage.
pub const FEED_URL: &str =
    "https://github.com/monika-runtime/shmingus-clips/releases/latest/download/latest.json";

/// The minisign public key from `src-tauri/tauri.conf.json`.
const PUBLIC_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDFCNzk5Mjg2RjhEOTJDRDkKUldUWkxObjRocEo1RzlhMlVTUDRpak12aHFNbEVVb0tXdnJoWnNUTkJqeHRyVDVPWGFoRkNrL0wK";

const MAX_FEED_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    UpToDate,
    Available {
        version: String,
        url: String,
        signature: String,
    },
}

#[derive(Debug, Deserialize)]
struct ReleaseFeed {
    version: String,
    #[serde(default)]
    platforms: BTreeMap<String, ReleasePlatform>,
}

#[derive(Debug, Deserialize)]
struct ReleasePlatform {
    #[serde(default)]
    signature: String,
    #[serde(default)]
    url: String,
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn parse_version(text: &str) -> Option<Vec<u64>> {
    let core = text.trim().trim_start_matches(['v', 'V']);
    let core = core
        .split(['-', '+'])
        .next()
        .unwrap_or(core)
        .trim();
    if core.is_empty() {
        return None;
    }
    let parts: Option<Vec<u64>> = core.split('.').map(|part| part.parse::<u64>().ok()).collect();
    parts.filter(|parts| !parts.is_empty())
}

fn is_newer(candidate: &[u64], current: &[u64]) -> bool {
    let length = candidate.len().max(current.len());
    for index in 0..length {
        let candidate_part = candidate.get(index).copied().unwrap_or(0);
        let current_part = current.get(index).copied().unwrap_or(0);
        if candidate_part != current_part {
            return candidate_part > current_part;
        }
    }
    false
}

fn short_reason(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().next().unwrap_or_default().trim();
    if line.is_empty() {
        String::new()
    } else if line.chars().count() > 180 {
        format!("{}…", line.chars().take(180).collect::<String>())
    } else {
        line.to_string()
    }
}

fn run(program: &str, args: &[&str]) -> std::result::Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => "not installed".to_string(),
            _ => error.to_string(),
        })?;

    if !output.status.success() {
        let reason = short_reason(&output.stderr);
        return Err(if reason.is_empty() {
            format!("exited with {}", output.status)
        } else {
            reason
        });
    }
    if output.stdout.len() > MAX_FEED_BYTES {
        return Err("the release feed is unexpectedly large".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn fetch(url: &str) -> Result<String> {
    let user_agent = format!("Shmingus-Clips/{} (slint)", current_version());
    let mut failures = Vec::new();

    match run(
        "curl",
        &[
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--max-time",
            "15",
            "--retry",
            "1",
            "--user-agent",
            &user_agent,
            url,
        ],
    ) {
        Ok(body) => return Ok(body),
        Err(reason) => failures.push(format!("curl: {reason}")),
    }

    match run("wget", &["--quiet", "--timeout=15", "--output-document=-", url]) {
        Ok(body) => return Ok(body),
        Err(reason) => failures.push(format!("wget: {reason}")),
    }

    Err(BackendError::Message(format!(
        "could not reach the release feed ({})",
        failures.join("; ")
    )))
}

fn parse_feed(body: &str) -> Result<ReleaseFeed> {
    let feed: ReleaseFeed = serde_json::from_str(body)
        .map_err(|error| BackendError::Message(format!("could not read the release feed: {error}")))?;
    if parse_version(&feed.version).is_none() {
        return Err(BackendError::Message(format!(
            "the release feed names an unreadable version: {:?}",
            feed.version
        )));
    }
    // The feed is meant to be signed. Full minisign verification and download
    // are out of scope, but a feed without any signature would be a regression
    // worth reporting instead of silently accepting.
    if !feed
        .platforms
        .values()
        .any(|platform| !platform.signature.trim().is_empty())
    {
        return Err(BackendError::Message(
            "the release feed has no signed download for this release".into(),
        ));
    }
    Ok(feed)
}

/// Ask the release feed for a newer version and compare it with this build.
pub fn check() -> Result<UpdateStatus> {
    let body = fetch(FEED_URL)?;
    check_body(&body, current_version())
}

/// The comparison half of [`check`], split out so it can be tested without the
/// network.
pub fn check_body(body: &str, running: &str) -> Result<UpdateStatus> {
    let feed = parse_feed(body)?;
    let running_parts = parse_version(running).ok_or_else(|| {
        BackendError::Message(format!("this build has an unreadable version: {running:?}"))
    })?;
    let latest_parts = parse_version(&feed.version).ok_or_else(|| {
        BackendError::Message(format!("the release feed names an unreadable version: {:?}", feed.version))
    })?;

    if is_newer(&latest_parts, &running_parts) {
        let platform = feed
            .platforms
            .get("linux-x86_64")
            .ok_or_else(|| BackendError::Message("the release feed has no Linux build".into()))?;
        if platform.url.trim().is_empty() {
            return Err(BackendError::Message(
                "the release feed has no download URL for this build".into(),
            ));
        }
        Ok(UpdateStatus::Available {
            version: feed.version.trim().trim_start_matches(['v', 'V']).to_string(),
            url: platform.url.clone(),
            signature: platform.signature.trim().to_string(),
        })
    } else {
        Ok(UpdateStatus::UpToDate)
    }
}

/// The line the Updates panel shows after a check, and whether it is a failure.
pub fn status_message(status: &Result<UpdateStatus>) -> (String, bool) {
    match status {
        Ok(UpdateStatus::UpToDate) => ("You are up to date.".to_string(), false),
        Ok(UpdateStatus::Available { version, .. }) => {
            (format!("Version {version} is available to install."), false)
        }
        Err(error) => (format!("Could not check for updates: {error}"), true),
    }
}


/// Decode the base64 wrapper Tauri puts around minisign key and signature
/// files. The result is the text of the file itself.
fn decode_tauri_text(encoded: &str) -> std::result::Result<String, String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let bytes = STANDARD
        .decode(encoded.trim())
        .map_err(|error| format!("invalid base64: {error}"))?;
    String::from_utf8(bytes).map_err(|error| format!("not text: {error}"))
}


/// Start the new AppImage a moment from now, with nothing inherited from this
/// process but stdio.
///
/// The AppImage runtime keeps the squashfs mount open on descriptor 1023 for
/// the life of the app. A child that inherits it keeps the old mount busy, so
/// the old FUSE server can never unmount and lingers after every update. The
/// descriptor is closed in the child before it execs.
fn spawn_replacement(appimage: &std::path::Path) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("sleep 1; exec \"$0\" >/dev/null 2>&1")
        .arg(appimage)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe calls (close_range/close) run here, after
    // the fork and before the exec.
    unsafe {
        command.pre_exec(|| {
            let closed = libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32);
            if closed != 0 {
                for fd in 3..1024 {
                    libc::close(fd);
                }
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Download, verify and install the available update, then restart into it.
///
/// Only the packaged AppImage can replace itself. A developer build returns a
/// clear error instead of pretending to update.
pub fn install(status: &UpdateStatus, on_stage: &dyn Fn(&str)) -> Result<()> {
    let UpdateStatus::Available { version, url, signature } = status else {
        return Err(BackendError::Message("this build is already up to date".into()));
    };
    let appimage = std::env::var_os("APPIMAGE")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| {
            BackendError::Message(
                "this build is not the packaged AppImage, so it cannot update itself".into(),
            )
        })?;

    let staging = appimage.with_extension("appimage.new");
    let _ = std::fs::remove_file(&staging);

    on_stage(&format!("Downloading version {version}…"));
    let user_agent = format!("Shmingus-Clips/{} (slint)", current_version());
    let output = Command::new("curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--max-time",
            "300",
            "--user-agent",
            &user_agent,
            "--output",
        ])
        .arg(&staging)
        .arg(url)
        .output()
        .map_err(|error| BackendError::Message(format!("could not run curl: {error}")))?;
    if !output.status.success() {
        let _ = std::fs::remove_file(&staging);
        let reason = short_reason(&output.stderr);
        return Err(BackendError::Message(format!(
            "download failed: {}",
            if reason.is_empty() { output.status.to_string() } else { reason }
        )));
    }

    on_stage("Verifying the signature…");
    let data = std::fs::read(&staging)
        .map_err(|error| BackendError::Message(format!("could not read the download: {error}")))?;
    // Tauri stores both the key and the signature as base64 of the minisign
    // text file, so they have to be decoded once before minisign-verify parses
    // them.
    let verified = (|| -> std::result::Result<(), BackendError> {
        let key_text = decode_tauri_text(PUBLIC_KEY)
            .map_err(|error| BackendError::Message(format!("bad update public key: {error}")))?;
        let public_key = minisign_verify::PublicKey::decode(&key_text)
            .map_err(|error| BackendError::Message(format!("bad update public key: {error}")))?;
        let signature_text = decode_tauri_text(signature).map_err(|error| {
            BackendError::Message(format!("bad update signature: {error}"))
        })?;
        let signature = minisign_verify::Signature::decode(&signature_text)
            .map_err(|error| BackendError::Message(format!("bad update signature: {error}")))?;
        public_key
            .verify(&data, &signature, false)
            .map_err(|error| {
                BackendError::Message(format!("the update signature did not verify: {error}"))
            })
    })();
    if let Err(error) = verified {
        // Do not leave a half-downloaded AppImage beside the real one.
        let _ = std::fs::remove_file(&staging);
        return Err(error);
    }

    on_stage("Installing and restarting…");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))
        .map_err(|error| BackendError::Message(format!("could not mark the update executable: {error}")))?;
    std::fs::rename(&staging, &appimage)
        .map_err(|error| BackendError::Message(format!("could not replace the AppImage: {error}")))?;

    // Start the replacement after this process is gone. Spawning it first
    // races the single-instance name, and exiting hard with `process::exit`
    // tears the GL context down inside the driver's atexit hook, which has
    // crashed in `_glViewport` on NVIDIA. A detached shell waits, then execs
    // the new AppImage; this process quits through the normal event loop and
    // releases the name on the way out.
    spawn_replacement(&appimage)
        .map_err(|error| BackendError::Message(format!("could not restart: {error}")))?;
    // Backstop: if the event loop does not stop for any reason, end this
    // process a few seconds from now so an update cannot leave two sessions
    // running at once. The kill is a no-op once this process is gone.
    let pid = std::process::id();
    let _ = Command::new("sh")
        .arg("-c")
        .arg(format!("sleep 4; kill -TERM {pid} 2>/dev/null"))
        .spawn();
    match slint::quit_event_loop() {
        Ok(()) => Ok(()),
        Err(_) => {
            // No event loop to stop (a headless run): exit directly.
            std::process::exit(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_public_key_decodes_and_parses() {
        let text = decode_tauri_text(PUBLIC_KEY).expect("base64");
        assert!(text.starts_with("untrusted comment:"));
        minisign_verify::PublicKey::decode(&text).expect("minisign public key");
    }

    #[test]
    fn compares_versions_numerically_not_as_text() {
        assert!(is_newer(&[0, 5, 15], &[0, 5, 14]));
        assert!(is_newer(&[0, 6], &[0, 5, 14]));
        assert!(is_newer(&[1], &[0, 99, 99]));
        assert!(!is_newer(&[0, 5, 14], &[0, 5, 14]));
        assert!(!is_newer(&[0, 5, 9], &[0, 5, 14]));
    }

    #[test]
    fn reads_prefixed_and_suffixed_versions() {
        assert_eq!(parse_version("v0.5.14"), Some(vec![0, 5, 14]));
        assert_eq!(parse_version("0.5.14-beta.1"), Some(vec![0, 5, 14]));
        assert_eq!(parse_version("nope"), None);
    }

    #[test]
    fn reports_up_to_date_for_the_running_version() {
        let body = r#"{
            "version": "0.5.14",
            "platforms": { "linux-x86_64": { "signature": "abc", "url": "https://example.invalid/app" } }
        }"#;
        assert_eq!(check_body(body, "0.5.14"), Ok(UpdateStatus::UpToDate));
    }

    #[test]
    fn reports_an_available_newer_version() {
        let body = r#"{
            "version": "0.6.0",
            "platforms": { "linux-x86_64": { "signature": "abc", "url": "https://example.invalid/app" } }
        }"#;
        assert_eq!(
            check_body(body, "0.5.14"),
            Ok(UpdateStatus::Available {
                version: "0.6.0".into(),
                url: "https://example.invalid/app".into(),
                signature: "abc".into(),
            })
        );
    }

    #[test]
    fn refuses_a_feed_without_a_signature() {
        let body = r#"{ "version": "0.6.0", "platforms": { "linux-x86_64": { "url": "x" } } }"#;
        assert!(check_body(body, "0.5.14").is_err());
    }

    #[test]
    fn refuses_an_unreadable_feed() {
        assert!(check_body("not json", "0.5.14").is_err());
    }

    #[test]
    fn status_messages_match_each_outcome() {
        let (text, failed) = status_message(&Ok(UpdateStatus::UpToDate));
        assert_eq!(text, "You are up to date.");
        assert!(!failed);

        let available = Ok(UpdateStatus::Available {
            version: "0.6.0".into(),
            url: "https://example.invalid/app".into(),
            signature: "abc".into(),
        });
        let (text, failed) = status_message(&available);
        assert_eq!(text, "Version 0.6.0 is available to install.");
        assert!(!failed);

        let (text, failed) = status_message(&Err(BackendError::Message("offline".into())));
        assert_eq!(text, "Could not check for updates: offline");
        assert!(failed);
    }
}
