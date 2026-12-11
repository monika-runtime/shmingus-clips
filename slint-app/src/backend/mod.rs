//! Backend facade for the Slint frontend.
//!
//! The interface talks to this struct and nothing else, so a later task can
//! fill one module file at a time. Settings are real; everything that still
//! belongs to the Tauri backend (capture, detection, shortcuts, sharing, auth,
//! diagnostics, updates) answers with a clearly labelled "not implemented"
//! error instead of pretending to work.

pub mod auth;
pub mod capture;
pub mod desktop;
pub mod detect;
pub mod diagnostics;
pub mod library;
pub mod runtime;
pub mod selftest;
pub mod settings;
pub mod sharing;
pub mod shortcuts;
pub mod updater;

use std::fmt;
use std::path::Path;

pub use settings::{SettingsStore, SettingsView};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    /// A real backend operation failed.
    Message(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for BackendError {}

pub type Result<T> = std::result::Result<T, BackendError>;

pub struct Backend {
    pub settings: SettingsStore,
}

impl Backend {
    pub fn new() -> Self {
        Self {
            settings: SettingsStore::load(),
        }
    }

    pub fn view(&self) -> SettingsView {
        self.settings.view()
    }

    // Capture -----------------------------------------------------------------

    pub fn start_buffer(&mut self) -> Result<()> {
        capture::start()
    }

    pub fn stop_buffer(&mut self) -> Result<()> {
        capture::stop()
    }

    /// Returns whether the buffer is running after the toggle.
    pub fn toggle_buffer(&mut self) -> Result<bool> {
        if capture::is_running() {
            self.stop_buffer()?;
            Ok(false)
        } else {
            self.start_buffer()?;
            Ok(true)
        }
    }

    pub fn save_clip(&mut self) -> Result<()> {
        capture::save_clip()
    }

    pub fn choose_screen(&mut self) -> Result<()> {
        capture::choose_screen()
    }

    // Settings ----------------------------------------------------------------

    pub fn choose_folder(&mut self) -> Result<Option<std::path::PathBuf>> {
        let view = self.view();
        settings::choose_folder_dialog(Path::new(&view.save_dir))
    }

    // Everything else ---------------------------------------------------------

    pub fn change_hotkey(&mut self, action: shortcuts::HotkeyAction) -> Result<()> {
        shortcuts::rebind(action)
    }

    /// Kept for callers that do not need the link; the interface uses
    /// [`sharing::upload_clip`] directly so it can show the short URL.
    #[allow(dead_code)]
    pub fn share_clip(&mut self, clip_id: &str) -> Result<()> {
        sharing::upload(clip_id)
    }

    #[allow(dead_code)]
    pub fn detect_game(&mut self) -> Result<Option<detect::DetectedGame>> {
        detect::poll()
    }
}

impl Default for Backend {
    fn default() -> Self {
        Self::new()
    }
}
