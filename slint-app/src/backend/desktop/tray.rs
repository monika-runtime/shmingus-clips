//! KDE/freedesktop StatusNotifierItem tray icon.
//!
//! Pure D-Bus through `ksni`, no GTK, so the same code works on KDE Wayland
//! where the Tauri build uses its own tray. The menu drives the same capture
//! actions as the window buttons: [`capture::save_clip`],
//! [`capture::start`] / [`capture::stop`], plus `Open` and `Quit`.
//!
//! The tray also keeps the Slint event loop alive while the window is hidden.
//! [`Window::hide`](slint::Window::hide) drops Slint's last keepalive, so a
//! close-to-tray window would otherwise end `ui.run()`; [`start`] takes a
//! keepalive on the UI thread and holds it for the lifetime of [`TrayHandle`].

#![allow(dead_code)]

use std::any::Any;
use std::sync::Arc;

use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};
use ksni::{ToolTip, Tray as KsniTray};

use super::{BackendError, Result};
use crate::backend::capture;

/// What a tray menu entry does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// Bring the main window back from the tray.
    Open,
    /// Save the last buffered moments, like the window's Save button.
    SaveClip,
    /// Start or stop the replay buffer, depending on the current state.
    ToggleBuffer,
    /// Really exit the process.
    Quit,
}

/// Runs one [`TrayAction`]. Called on the tray's D-Bus thread; callbacks that
/// touch the window must marshal with `slint::invoke_from_event_loop`.
pub type ActionHandler = Arc<dyn Fn(TrayAction) + Send + Sync>;

/// The StatusNotifierItem implementation.
pub struct Tray {
    actions: ActionHandler,
}

impl Tray {
    fn dispatch(&self, action: TrayAction) {
        (self.actions)(action);
    }

    fn buffering(&self) -> bool {
        capture::is_running()
    }
}

impl KsniTray for Tray {
    fn id(&self) -> String {
        // Stable across sessions; the tray host uses it to remember the item.
        "shmingus-clips-slint".into()
    }

    fn title(&self) -> String {
        "Shmingus Clips".into()
    }

    fn icon_name(&self) -> String {
        // The app's own icon. A red recording dot here made the tray
        // indistinguishable from the recorder indicator KDE shows while the
        // buffer runs.
        "shmingus".into()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            icon_name: "shmingus".into(),
            title: "Shmingus Clips".into(),
            description: if self.buffering() {
                "Replay buffer is running".into()
            } else {
                "Replay buffer is idle".into()
            },
            ..Default::default()
        }
    }

    /// Rebuild the menu whenever KDE is about to show it, so the buffer entry
    /// reflects a start or stop that happened since the last time.
    fn menu_about_to_show(&mut self) {}

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let buffering = self.buffering();
        vec![
            StandardItem {
                label: "Open Shmingus Clips".into(),
                icon_name: "window-new".into(),
                activate: Box::new(|tray: &mut Self| tray.dispatch(TrayAction::Open)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Save clip".into(),
                icon_name: "document-save".into(),
                activate: Box::new(|tray: &mut Self| tray.dispatch(TrayAction::SaveClip)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: if buffering {
                    "Stop replay buffer"
                } else {
                    "Start replay buffer"
                }
                .into(),
                icon_name: if buffering {
                    "media-playback-stop"
                } else {
                    "media-playback-start"
                }
                .into(),
                activate: Box::new(|tray: &mut Self| tray.dispatch(TrayAction::ToggleBuffer)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit Shmingus Clips".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|tray: &mut Self| tray.dispatch(TrayAction::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }

    /// A left click brings the window back, matching the Tauri tray.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.dispatch(TrayAction::Open);
    }
}

/// A running tray service plus the Slint keepalive that keeps the event loop
/// alive while the window is hidden.
///
/// Keep this value alive for the whole run (for example in `main`). Dropping it
/// removes the tray and releases the keepalive, so closing the window ends the
/// app again.
pub struct TrayHandle {
    service: ksni::blocking::Handle<Tray>,
    keep_alive: Option<Box<dyn Any>>,
}

impl TrayHandle {
    /// Ask the tray host to re-read the properties and menu now. The menu also
    /// refreshes by itself before it opens; this is for callers that update
    /// the tooltip when the buffer starts or stops.
    pub fn refresh(&self) {
        let _ = self.service.update(|_| {});
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        super::set_tray_available(false);
        // Send the shutdown request; the service thread finishes on its own.
        let _ = self.service.shutdown();
    }
}

/// Start the tray and wire its menu to `ui`.
///
/// Must be called from the Slint UI thread (it takes Slint's keepalive there).
/// Returns an error when no StatusNotifierHost or session bus is available;
/// the caller can then keep the window-close behaviour "quit" and carry on
/// without a tray.
pub fn start<W: slint::ComponentHandle + 'static>(ui: slint::Weak<W>) -> Result<TrayHandle> {
    let service = Tray {
        actions: action_handler(ui),
    }
    .spawn()
    .map_err(|error| BackendError::Message(format!("could not start the system tray: {error}")))?;

    super::set_tray_available(true);

    // `hide()` releases the window's keepalive; hold one for the tray so the
    // event loop survives until Quit (or a close with minimize_to_tray off).
    let keep_alive = slint::private_unstable_api::ensure_context()
        .ok()
        .map(|context| Box::new(context.keep_alive()) as Box<dyn Any>);

    Ok(TrayHandle {
        service,
        keep_alive,
    })
}

fn action_handler<W: slint::ComponentHandle + 'static>(ui: slint::Weak<W>) -> ActionHandler {
    Arc::new(move |action| match action {
        TrayAction::Open => super::show_window(ui.clone()),
        TrayAction::SaveClip => {
            if let Err(error) = capture::save_clip() {
                log::warn!("tray: could not save a clip: {error}");
                super::notify_async(
                    "Shmingus Clips",
                    format!("Could not save the clip: {error}"),
                );
            }
        }
        TrayAction::ToggleBuffer => {
            let result = if capture::is_running() {
                capture::stop()
            } else {
                capture::start()
            };
            if let Err(error) = result {
                log::warn!("tray: could not toggle the replay buffer: {error}");
                super::notify_async(
                    "Shmingus Clips",
                    format!("Could not toggle the replay buffer: {error}"),
                );
            }
        }
        TrayAction::Quit => super::quit(),
    })
}

/// Used by tests to prove every menu entry reaches the same handler.
#[cfg(test)]
fn tray_with(handler: ActionHandler) -> Tray {
    Tray { actions: handler }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn recording_tray() -> (Tray, Arc<Mutex<Vec<TrayAction>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let tray = tray_with(Arc::new(move |action| {
            sink.lock().expect("action log").push(action);
        }));
        (tray, log)
    }

    fn labels(tray: &Tray) -> Vec<String> {
        tray.menu()
            .into_iter()
            .filter_map(|item| match item {
                MenuItem::Standard(item) => Some(item.label),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn menu_offers_open_save_toggle_and_quit() {
        let (tray, _) = recording_tray();
        let labels = labels(&tray);
        assert_eq!(labels[0], "Open Shmingus Clips");
        assert_eq!(labels[1], "Save clip");
        // A test run has no capture engine, so the buffer is idle.
        assert_eq!(labels[2], "Start replay buffer");
        assert_eq!(labels[3], "Quit Shmingus Clips");
    }

    #[test]
    fn every_entry_reaches_the_action_handler() {
        let (mut tray, log) = recording_tray();
        let items: Vec<_> = tray
            .menu()
            .into_iter()
            .filter_map(|item| match item {
                MenuItem::Standard(item) => Some(item),
                _ => None,
            })
            .collect();
        for item in items {
            (item.activate)(&mut tray);
        }
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                TrayAction::Open,
                TrayAction::SaveClip,
                TrayAction::ToggleBuffer,
                TrayAction::Quit,
            ]
        );
    }

    #[test]
    fn left_click_opens_the_window() {
        let (mut tray, log) = recording_tray();
        tray.activate(10, 20);
        assert_eq!(*log.lock().unwrap(), vec![TrayAction::Open]);
    }
}
