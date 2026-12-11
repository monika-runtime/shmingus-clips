//! Desktop integration for the Slint build.
//!
//! Ported from `src-tauri/src/tray.rs`, the `setup` and `on_window_event`
//! halves of `src-tauri/src/lib.rs`, and the Tauri autostart / single-instance
//! plugins. This closes the gap that kept the Slint build from replacing the
//! Tauri one: a StatusNotifierItem tray, close-to-tray, launch at login,
//! single instance, a launch-time buffer start and freedesktop notifications.
//!
//! The module deliberately knows nothing about the generated `AppWindow`: the
//! functions that need the window take a `slint::Weak<W>` where
//! `W: slint::ComponentHandle`, so `main.rs` hands over `ui.as_weak()` and this
//! module can show it from the tray or from a second launch.
//!
//! Wiring in `main.rs` (after `AppWindow::new()` and before `ui.run()`):
//!
//! ```ignore
//! // Before creating the window: if another copy runs, it comes to the front
//! // and this process returns without building the UI.
//! let single_instance = match desktop::single_instance::start(ui.as_weak())? {
//!     desktop::single_instance::Startup::Primary(instance) => instance,
//!     desktop::single_instance::Startup::AlreadyRunning => return Ok(()),
//! };
//!
//! // Start the tray first: close-to-tray only hides when a tray exists.
//! let tray = desktop::tray::start(ui.as_weak())?;
//! let close = desktop::install_close_to_tray(&ui, settings.minimize_to_tray);
//!
//! // Keep the autostart entry in step with the setting, also after each edit.
//! desktop::autostart::sync(settings.launch_at_login)?;
//!
//! // Start the buffer once when the setting asks for it.
//! desktop::start_buffer_on_launch(settings.start_buffer_on_launch)?;
//! ```
//!
//! `single_instance`, `tray` and `close` must stay alive for the whole run;
//! dropping `tray` removes the icon and lets the app exit when the window
//! closes.

#![allow(dead_code)]

pub mod autostart;
pub mod single_instance;
pub mod tray;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{BackendError, Result};
use crate::backend::capture;

/// Name shown in the notification popup and on the tray.
pub const APP_NAME: &str = "Shmingus Clips";

/// D-Bus name of the notification service.
const NOTIFICATIONS_SERVICE: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFICATIONS_INTERFACE: &str = "org.freedesktop.Notifications";

/// Set while a tray is running. Close-to-tray only hides the window when it is
/// true: with no tray icon there would be no way to bring the window back.
static TRAY_AVAILABLE: AtomicBool = AtomicBool::new(false);

/// Whether the tray service started and is currently running.
pub fn tray_available() -> bool {
    TRAY_AVAILABLE.load(Ordering::SeqCst)
}

pub(crate) fn set_tray_available(available: bool) {
    TRAY_AVAILABLE.store(available, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// Close to tray
// ---------------------------------------------------------------------------

/// The installed close-request handler. Keep it alive while the window does.
///
/// The Settings screen can call [`CloseToTray::set_enabled`] when the
/// `minimizeToTray` toggle changes; there is no need to reinstall the handler.
pub struct CloseToTray {
    minimize: Arc<AtomicBool>,
}

impl CloseToTray {
    /// Follow the `minimizeToTray` setting.
    pub fn set_enabled(&self, enabled: bool) {
        self.minimize.store(enabled, Ordering::Relaxed);
    }

    /// Whether closing the window currently hides it instead of quitting.
    pub fn is_enabled(&self) -> bool {
        self.minimize.load(Ordering::Relaxed)
    }
}

/// Intercept the window close button.
///
/// With `minimize_to_tray` on and a tray running, the window is hidden and the
/// app keeps running; the tray's Open action shows it again. Otherwise the
/// close quits the app, exactly as before this module existed.
///
/// Slint's close callback cannot say "close normally", only "hide". Quitting
/// is therefore done explicitly with [`quit`] before returning `HideWindow`.
pub fn install_close_to_tray<W: slint::ComponentHandle + 'static>(
    ui: &W,
    minimize_to_tray: bool,
) -> CloseToTray {
    let state = CloseToTray {
        minimize: Arc::new(AtomicBool::new(minimize_to_tray)),
    };
    let minimize = state.minimize.clone();
    ui.window().on_close_requested(move || {
        if minimize.load(Ordering::Relaxed) && tray_available() {
            // First-time users may think the app closed for good; say once per
            // run where it went and how to quit.
            tray_hint_once();
            slint::CloseRequestResponse::HideWindow
        } else {
            if minimize.load(Ordering::Relaxed) {
                log::warn!("minimize_to_tray is on but no tray is running; closing normally");
            }
            quit();
            slint::CloseRequestResponse::HideWindow
        }
    });
    state
}

fn tray_hint_once() {
    static SHOWN: AtomicBool = AtomicBool::new(false);
    if SHOWN.swap(true, Ordering::SeqCst) {
        return;
    }
    notify_async(
        APP_NAME,
        "It lives in the system tray. Quit from the tray menu.",
    );
}

// ---------------------------------------------------------------------------
// Window and quit
// ---------------------------------------------------------------------------

/// Bring the window back, from any thread.
///
/// The work is queued on the Slint event loop because the Slint window belongs
/// to the UI thread. Used by the tray's Open action and by a second launch.
pub(crate) fn show_window<W: slint::ComponentHandle + 'static>(ui: slint::Weak<W>) {
    let queued = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            let _ = ui.show();
            ui.window().set_minimized(false);
            ui.window().request_redraw();
        }
    });
    if let Err(error) = queued {
        log::warn!("could not bring the window back: {error}");
    }
}

/// Stop the Slint event loop. Falls back to `std::process::exit` when the loop
/// is not running, so the tray's Quit always ends the process.
pub fn quit() {
    match slint::quit_event_loop() {
        Ok(()) => log::info!("quitting at the person's request"),
        Err(error) => {
            log::warn!("the Slint event loop is not running; exiting directly: {error}");
            std::process::exit(0);
        }
    }
}

// ---------------------------------------------------------------------------
// Launch-time buffer
// ---------------------------------------------------------------------------

/// Start the replay buffer once at launch when `startBufferOnLaunch` is set.
///
/// A launch-time start is manual, like the Tauri setup: game detection never
/// stops it when the game exits. An already running session is left alone.
/// Returns whether a session was started.
pub fn start_buffer_on_launch(enabled: bool) -> Result<bool> {
    if !enabled || capture::is_running() {
        return Ok(false);
    }
    capture::start()?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

/// Show a desktop notification through `org.freedesktop.Notifications`.
///
/// Blocks while the D-Bus call runs. Capture uses its own helper on its save
/// thread; this one is for the tray, close-to-tray and window code. Use
/// [`notify_async`] when the caller must not wait.
pub fn notify(summary: &str, body: &str) -> Result<()> {
    let connection = zbus::blocking::Connection::session().map_err(|error| {
        BackendError::Message(format!("no session bus for notifications: {error}"))
    })?;
    let hints: HashMap<String, zbus::zvariant::Value<'_>> = HashMap::new();
    connection
        .call_method(
            Some(NOTIFICATIONS_SERVICE),
            NOTIFICATIONS_PATH,
            Some(NOTIFICATIONS_INTERFACE),
            "Notify",
            &(
                APP_NAME,
                0u32, // replaces_id: always a new popup
                "media-record",
                summary,
                body,
                Vec::<&str>::new(),
                hints,
                -1i32, // expire_timeout: let the notification daemon decide
            ),
        )
        .map_err(|error| {
            BackendError::Message(format!("could not show a notification: {error}"))
        })?;
    Ok(())
}

/// Show a notification on a worker thread. Failures are logged, never fatal.
pub fn notify_async(
    summary: impl Into<String> + Send + 'static,
    body: impl Into<String> + Send + 'static,
) {
    let summary = summary.into();
    let body = body.into();
    let spawned = std::thread::Builder::new()
        .name("shmingus-slint-notify".into())
        .spawn(move || {
            if let Err(error) = notify(&summary, &body) {
                log::debug!("could not show a desktop notification: {error}");
            }
        });
    if let Err(error) = spawned {
        log::warn!("could not start the notification thread: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disabled_launch_setting_does_not_touch_the_buffer() {
        assert!(!start_buffer_on_launch(false).unwrap());
    }
}
