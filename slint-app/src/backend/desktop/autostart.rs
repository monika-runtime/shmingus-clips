//! Launch at login through a freedesktop autostart entry.
//!
//! Ported from the `tauri_plugin_autostart` setup. It writes the same entry the
//! Tauri build writes ("Shmingus Clips.desktop"), so the replacement keeps the
//! person's launch-at-login state instead of adding a second entry.
//!
//! The entry follows the [Desktop Entry specification][spec]: the `Exec` value
//! is a quoted argv, literal percent signs are doubled, and inside quotes the
//! characters `"`, `$`, `` ` `` and `\` are backslash-escaped.
//!
//! [spec]: https://specifications.freedesktop.org/desktop-entry-spec/latest/

#![allow(dead_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{BackendError, Result};

/// File name inside `~/.config/autostart`.
pub const DESKTOP_FILE_NAME: &str = "Shmingus Clips.desktop";

/// `~/.config/autostart`, created on demand.
pub fn autostart_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("autostart")
}

/// `~/.config/autostart/Shmingus Clips.desktop`.
pub fn desktop_file_path() -> PathBuf {
    autostart_dir().join(DESKTOP_FILE_NAME)
}

/// The program an autostart entry should start.
///
/// Inside an AppImage `current_exe` points into the temporary mount, which is
/// gone after this run, so the AppImage path itself is the only stable target.
pub fn executable() -> PathBuf {
    if let Some(appimage) = std::env::var_os("APPIMAGE") {
        let path = PathBuf::from(appimage);
        if path.is_file() {
            return path;
        }
    }
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("shmingus-slint"))
}

/// The full contents of the autostart entry for `exec`.
pub fn desktop_entry(exec: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.5\n\
         Name=Shmingus Clips\n\
         Comment=Replay buffer for your last moments\n\
         Exec={}\n\
         Icon=shmingus\n\
         Terminal=false\n\
         StartupNotify=false\n\
         X-GNOME-Autostart-enabled=true\n",
        quote_exec(exec)
    )
}

/// Create the autostart entry when `enabled`, remove it otherwise.
///
/// Errors are reported as [`BackendError::Message`] so the settings screen can
/// show them next to the toggle.
pub fn sync(enabled: bool) -> Result<()> {
    let dir = autostart_dir();
    let exec = executable();
    sync_at(&dir, enabled, &exec).map_err(|error| {
        BackendError::Message(format!("could not update launch at login: {error}"))
    })
}

/// Whether an autostart entry currently exists.
pub fn is_enabled() -> bool {
    is_enabled_at(&autostart_dir())
}

/// Testable form of [`sync`]: writes into `dir` and starts `exec`.
pub(crate) fn sync_at(dir: &Path, enabled: bool, exec: &Path) -> io::Result<()> {
    let path = dir.join(DESKTOP_FILE_NAME);
    if enabled {
        fs::create_dir_all(dir)?;
        let temporary = dir.join(format!("{DESKTOP_FILE_NAME}.tmp"));
        fs::write(&temporary, desktop_entry(exec))?;
        fs::rename(temporary, path)
    } else {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Testable form of [`is_enabled`].
pub(crate) fn is_enabled_at(dir: &Path) -> bool {
    match fs::read_to_string(dir.join(DESKTOP_FILE_NAME)) {
        Ok(text) => !text
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("Hidden=true")),
        Err(_) => false,
    }
}

/// Quote one `Exec` argument the way the desktop entry specification asks.
fn quote_exec(exec: &Path) -> String {
    let raw = exec.to_string_lossy();
    let mut quoted = String::with_capacity(raw.len() + 2);
    quoted.push('"');
    for character in raw.chars() {
        match character {
            '%' => quoted.push_str("%%"),
            '"' | '`' | '$' | '\\' => {
                quoted.push('\\');
                quoted.push(character);
            }
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "shmingus-clips-autostart-{}-{name}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn enabling_writes_a_complete_entry() {
        let dir = temp_dir("enable");
        let exec = Path::new("/usr/bin/shmingus-slint");
        sync_at(&dir, true, exec).unwrap();

        let text = fs::read_to_string(dir.join(DESKTOP_FILE_NAME)).unwrap();
        assert!(text.starts_with("[Desktop Entry]\n"));
        assert!(text.contains("Type=Application\n"));
        assert!(text.contains("Name=Shmingus Clips\n"));
        assert!(text.contains("Exec=\"/usr/bin/shmingus-slint\"\n"));
        assert!(text.contains("Terminal=false\n"));
        assert!(is_enabled_at(&dir));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disabling_removes_the_entry_and_is_idempotent() {
        let dir = temp_dir("disable");
        let exec = Path::new("/usr/bin/shmingus-slint");
        sync_at(&dir, true, exec).unwrap();
        assert!(is_enabled_at(&dir));

        sync_at(&dir, false, exec).unwrap();
        assert!(!is_enabled_at(&dir));
        // Removing an entry that is already gone must not fail.
        sync_at(&dir, false, exec).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exec_is_quoted_for_spaces_dollar_backslash_and_percent() {
        let text = desktop_entry(Path::new("/opt/My Clips/$app\\shmingus%20"));
        assert!(text.contains("Exec=\"/opt/My Clips/\\$app\\\\shmingus%%20\"\n"));
    }

    #[test]
    fn hidden_entry_counts_as_disabled() {
        let dir = temp_dir("hidden");
        fs::write(
            dir.join(DESKTOP_FILE_NAME),
            "[Desktop Entry]\nType=Application\nHidden=true\n",
        )
        .unwrap();
        assert!(!is_enabled_at(&dir));
        fs::remove_dir_all(dir).unwrap();
    }
}
