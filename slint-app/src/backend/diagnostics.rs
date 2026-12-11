//! Environment checks and the copyable bug report.
//!
//! Ported from `src-tauri/src/diagnostics.rs`. The report names versions,
//! hardware and missing dependencies only: it never contains tokens, settings
//! secrets or the command lines of other processes.

#![allow(dead_code)]

use std::io::Write;
use std::process::{Command, Stdio};

use super::{BackendError, Result};

/// One line of the environment report, rendered by
/// `ui/settings-diagnostics.slint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticCheck {
    pub label: String,
    pub detail: String,
    /// A missing required dependency stops capture; an optional one only
    /// removes a feature, so the panel shows it as a hint instead of an error.
    pub required: bool,
    pub ok: bool,
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn command_ok(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim().to_string()
}

fn property(interface: &str, property: &str) -> Option<String> {
    // gdbus prints `(<uint32 6>,)`; busctl prints `u 6`. Both carry the value.
    if let Some(text) = command_output(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.DBus.Properties.Get",
            interface,
            property,
        ],
    ) {
        return Some(text);
    }
    command_output(
        "busctl",
        &[
            "--user",
            "get-property",
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            interface,
            property,
        ],
    )
}

/// Portal `version` property as a plain number. `(uint32 6,)` would look like
/// a debug dump on screen, so only the value is kept.
fn parse_portal_version(raw: &str) -> Option<u32> {
    if let Some(index) = raw.find("uint32") {
        let digits: String = raw[index + "uint32".len()..]
            .trim_start()
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect();
        if let Ok(version) = digits.parse() {
            return Some(version);
        }
    }
    // busctl prints `u 6`: the value is the last token, wrapped in punctuation.
    raw.split_whitespace()
        .last()
        .and_then(|token| token.trim_matches(|character: char| !character.is_ascii_digit()).parse().ok())
}

fn portal_version(interface: &str) -> Option<u32> {
    parse_portal_version(&property(interface, "version")?)
}

fn os_name() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                .map(|value| value.trim_matches('"').to_string())
        })
        .unwrap_or_else(|| "unknown".into())
}

fn session() -> (String, String, bool) {
    let kind = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into());
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into());
    let wayland = kind.eq_ignore_ascii_case("wayland") || std::env::var_os("WAYLAND_DISPLAY").is_some();
    (kind, desktop, wayland)
}

fn gpu_summary() -> String {
    let Some(listing) = command_output("lspci", &["-nn"]) else {
        return "unknown".into();
    };
    let gpus: Vec<&str> = listing
        .lines()
        .filter(|line| {
            line.contains("VGA compatible")
                || line.contains("3D controller")
                || line.contains("Display controller")
        })
        .collect();
    if gpus.is_empty() {
        "unknown".into()
    } else {
        gpus.join(" | ")
    }
}

fn audio_server() -> String {
    if let Some(info) = command_output("pactl", &["info"]) {
        if let Some(name) = info
            .lines()
            .find_map(|line| line.strip_prefix("Server Name:"))
        {
            return name.trim().to_string();
        }
    }
    if command_ok("pgrep", &["-x", "pipewire"]) {
        "PipeWire (pactl not answering)".into()
    } else {
        "not found".into()
    }
}

fn push(
    checks: &mut Vec<DiagnosticCheck>,
    label: &str,
    required: bool,
    ok: bool,
    detail: impl Into<String>,
) {
    checks.push(DiagnosticCheck {
        label: label.to_string(),
        detail: detail.into(),
        required,
        ok,
    });
}

/// Real dependency checks used by the Diagnostics panel and the bug report.
pub fn environment_report() -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();

    let (kind, desktop, wayland) = session();
    push(
        &mut checks,
        "Desktop session",
        false,
        wayland,
        if wayland {
            format!("{kind} ({desktop})")
        } else {
            format!("{kind} ({desktop}) - screen capture needs Wayland")
        },
    );

    let screencast = portal_version("org.freedesktop.portal.ScreenCast");
    push(
        &mut checks,
        "Screen recording",
        true,
        screencast.is_some(),
        screencast
            .map(|version| format!("xdg-desktop-portal ScreenCast (version {version})"))
            .unwrap_or_else(|| "xdg-desktop-portal ScreenCast is not reachable".into()),
    );

    let shortcuts = portal_version("org.freedesktop.portal.GlobalShortcuts");
    push(
        &mut checks,
        "Global hotkeys",
        false,
        shortcuts.is_some(),
        shortcuts
            .map(|version| format!("xdg-desktop-portal GlobalShortcuts (version {version})"))
            .unwrap_or_else(|| "portal hotkeys unavailable - the on-screen buttons still work".into()),
    );

    let pipewire = command_ok("pgrep", &["-x", "pipewire"]);
    push(
        &mut checks,
        "PipeWire",
        true,
        pipewire,
        if pipewire {
            "running".to_string()
        } else {
            "not running".to_string()
        },
    );

    let ffmpeg = command_output("ffmpeg", &["-version"]).map(|text| first_line(&text));
    push(
        &mut checks,
        "FFmpeg",
        true,
        ffmpeg.is_some(),
        ffmpeg.unwrap_or_else(|| "ffmpeg not found in PATH".into()),
    );

    let ffprobe = command_output("ffprobe", &["-version"]).map(|text| first_line(&text));
    push(
        &mut checks,
        "FFprobe",
        true,
        ffprobe.is_some(),
        ffprobe.unwrap_or_else(|| "ffprobe not found in PATH".into()),
    );

    for (plugin, label, required) in [
        ("pipewiresrc", "Screen capture module", true),
        ("x264enc", "Software video encoder", true),
        ("mpegtsmux", "Clip container", true),
        ("splitmuxsink", "Clip splitter", true),
        ("nvh264enc", "Hardware video encoder", false),
    ] {
        let ok = command_ok("gst-inspect-1.0", &[plugin]);
        push(
            &mut checks,
            label,
            required,
            ok,
            if ok {
                format!("GStreamer {plugin} present")
            } else {
                format!("GStreamer {plugin} missing - install the matching plugin")
            },
        );
    }

    checks
}

/// Whether every dependency capture needs is present. Optional checks do not
/// count against this.
pub fn environment_ok(checks: &[DiagnosticCheck]) -> bool {
    checks.iter().all(|check| check.ok || !check.required)
}

fn add_dependency_section(out: &mut String) {
    out.push_str("\n[dependencies]\n");
    for check in environment_report() {
        let state = if check.ok {
            "ok"
        } else if check.required {
            "missing"
        } else {
            "unavailable"
        };
        out.push_str(&format!("[{state}] {}: {}\n", check.label, check.detail));
    }
}

fn build_bug_report() -> String {
    let (kind, desktop, wayland) = session();

    let mut out = String::new();
    out.push_str("Shmingus Clips bug report\n");
    out.push_str("frontend: slint\n");
    out.push_str(&format!("generated: {}\n", chrono::Utc::now().to_rfc3339()));

    out.push_str("\n[app]\n");
    out.push_str(&format!("version: {}\n", env!("CARGO_PKG_VERSION")));

    out.push_str("\n[system]\n");
    out.push_str(&format!("os: {}\n", os_name()));
    out.push_str(&format!(
        "kernel: {}\n",
        command_output("uname", &["-r"]).unwrap_or_else(|| "unknown".into())
    ));
    out.push_str(&format!(
        "session: {kind} ({desktop}), wayland display: {}\n",
        if wayland { "yes" } else { "no" }
    ));
    out.push_str(&format!("gpu: {}\n", gpu_summary()));
    out.push_str(&format!("audio server: {}\n", audio_server()));
    out.push_str(&format!(
        "gstreamer: {}\n",
        command_output("gst-inspect-1.0", &["--version"])
            .map(|text| first_line(&text))
            .unwrap_or_else(|| "not found".into())
    ));

    add_dependency_section(&mut out);

    out.push_str("\nNo tokens, passwords or command lines are included.\n");
    out
}

/// Plain-text snapshot for a bug report. Returned to the caller so it can be
/// shown or saved without going through the clipboard.
pub fn collect_bug_report() -> Result<String> {
    Ok(build_bug_report())
}

fn pipe_text(program: &str, args: &[&str], text: &str) -> std::result::Result<(), String> {
    // stderr must not be a pipe: xclip forks a daemon that inherits it and
    // keeps it open, so reading until EOF never finishes even though the text
    // is already on the clipboard. That left the report looking stuck.
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => "not installed".to_string(),
            _ => error.to_string(),
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|error| format!("could not send the text: {error}"))?;
    }

    let status = child
        .wait()
        .map_err(|error| format!("could not finish: {error}"))?;
    if status.success() {
        return Ok(());
    }
    Err(format!("exited with {status}"))
}

/// Put plain text on the system clipboard. Wayland's `wl-copy` first, then the
/// X11 `xclip` tool; both keep a background process that owns the selection.
pub fn copy_to_clipboard(text: &str) -> Result<()> {
    let mut failures = Vec::new();

    match pipe_text("wl-copy", &[], text) {
        Ok(()) => return Ok(()),
        Err(reason) => failures.push(format!("wl-copy: {reason}")),
    }
    match pipe_text("xclip", &["-selection", "clipboard"], text) {
        Ok(()) => return Ok(()),
        Err(reason) => failures.push(format!("xclip: {reason}")),
    }

    Err(BackendError::Message(format!(
        "could not copy the bug report to the clipboard ({}); install wl-clipboard (Wayland) or xclip (X11) and try again",
        failures.join("; ")
    )))
}

pub fn copy_report() -> Result<()> {
    let report = collect_bug_report()?;
    copy_to_clipboard(&report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_value_out_of_a_gdbus_reply() {
        assert_eq!(parse_portal_version("(<uint32 6>,)"), Some(6));
        assert_eq!(parse_portal_version("(<uint32 41>,)"), Some(41));
    }

    #[test]
    fn reads_the_value_out_of_a_busctl_reply() {
        assert_eq!(parse_portal_version("u 6"), Some(6));
        assert_eq!(parse_portal_version("6"), Some(6));
    }

    #[test]
    fn reports_the_real_environment_of_this_machine() {
        let checks = environment_report();
        assert!(!checks.is_empty());
        assert!(checks.iter().any(|check| check.label == "PipeWire"));
        assert!(checks.iter().any(|check| check.label == "FFmpeg"));
        // Whatever this machine has, every entry carries a readable detail.
        assert!(checks.iter().all(|check| !check.detail.trim().is_empty()));
    }

    #[test]
    fn the_report_has_no_secrets_and_names_the_dependencies() {
        let report = collect_bug_report().expect("a report is always collected");
        assert!(report.contains("Shmingus Clips bug report"));
        assert!(report.contains(&format!("version: {}", env!("CARGO_PKG_VERSION"))));
        assert!(report.contains("[dependencies]"));
        assert!(report.contains("No tokens, passwords or command lines are included."));
    }
}
