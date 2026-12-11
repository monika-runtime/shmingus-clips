//! Global hotkeys through the XDG GlobalShortcuts portal.
//!
//! A dedicated Tokio runtime owns the portal session: it binds the accelerators
//! from the settings file, keeps them bound for the process lifetime and runs
//! every activation through the capture engine. Rebinding closes the previous
//! session first, because the portal allows one `BindShortcuts` per session.

// The window registers these once its start-up wiring lands.
#![allow(dead_code)]

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut};
use ashpd::desktop::{CreateSessionOptions, Session};
use futures_util::StreamExt;
use tokio::sync::Mutex;

use super::{BackendError, Result};
use crate::backend::capture;
use crate::backend::capture::config::Hotkeys;

/// Application-provided shortcut ids, as sent to the portal.
pub const SAVE_CLIP: &str = "net.shmingus.clips.save-clip";
pub const TOGGLE_BUFFER: &str = "net.shmingus.clips.toggle-buffer";
pub const TOGGLE_MIC: &str = "net.shmingus.clips.toggle-mic";

/// How long the shortcut approval request may wait for a person. KDE answers
/// within seconds when the shortcuts were approved before; a fresh install asks
/// once, and an unanswered dialog must not hold the binding forever.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(180);

/// What an activated shortcut does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    SaveClip,
    ToggleBuffer,
    ToggleMic,
}

impl HotkeyAction {
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            SAVE_CLIP => Some(Self::SaveClip),
            TOGGLE_BUFFER => Some(Self::ToggleBuffer),
            TOGGLE_MIC => Some(Self::ToggleMic),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::SaveClip => SAVE_CLIP,
            Self::ToggleBuffer => TOGGLE_BUFFER,
            Self::ToggleMic => TOGGLE_MIC,
        }
    }
}

/// The live portal session, kept so the portal keeps the shortcuts bound.
struct Binding {
    portal: GlobalShortcuts,
    session: Session<GlobalShortcuts>,
}

fn binding_slot() -> &'static Mutex<Option<Binding>> {
    static BINDING: OnceLock<Mutex<Option<Binding>>> = OnceLock::new();
    BINDING.get_or_init(|| Mutex::new(None))
}

#[derive(Debug)]
enum Job {
    Register,
    Rebind(HotkeyAction),
}

fn worker() -> &'static tokio::sync::mpsc::UnboundedSender<Job> {
    static WORKER: OnceLock<tokio::sync::mpsc::UnboundedSender<Job>> = OnceLock::new();
    WORKER.get_or_init(spawn_worker)
}

fn spawn_worker() -> tokio::sync::mpsc::UnboundedSender<Job> {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let spawned = std::thread::Builder::new()
        .name("shmingus-slint-shortcuts".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    log::error!("could not start the shortcut runtime: {error}");
                    return;
                }
            };
            runtime.block_on(async move {
                log::debug!("shortcut worker started");
                start_dispatcher().await;
                log::debug!("shortcut worker ready for jobs");
                while let Some(job) = receiver.recv().await {
                    log::debug!("shortcut worker received a job");
                    match job {
                        Job::Register | Job::Rebind(_) => {
                            if let Err(error) = apply().await {
                                log::warn!("global hotkeys could not be bound: {error}");
                                capture::events::push(capture::BackendEvent::Toast {
                                    level: "error".into(),
                                    message: format!(
                                        "Global hotkeys could not be bound: {error}"
                                    ),
                                });
                            }
                        }
                    }
                }
            });
        });
    if let Err(error) = spawned {
        log::error!("could not start the shortcut thread: {error}");
    }
    sender
}

/// Register every hotkey from the settings.
///
/// Everything D-Bus happens on the worker thread, on one runtime: an earlier
/// version probed the portal from a second temporary runtime, and the proxy
/// created there left the session bus in a state where the worker's first call
/// never returned. One runtime owns the portal for the whole process.
pub fn register() -> Result<()> {
    worker()
        .send(Job::Register)
        .map_err(|_| BackendError::Message("the shortcut worker is not running".into()))
}

/// Re-register every binding from the current settings. The previous session is
/// closed first; the portal permits one `BindShortcuts` per session.
pub fn rebind(_action: HotkeyAction) -> Result<()> {
    worker()
        .send(Job::Rebind(_action))
        .map_err(|_| BackendError::Message("the shortcut worker is not running".into()))
}

/// Listen for `Activated` once for the process lifetime.
async fn start_dispatcher() {
    static DISPATCHER: AtomicBool = AtomicBool::new(false);
    if DISPATCHER.swap(true, Ordering::SeqCst) {
        return;
    }

    // The setup runs in its own task: waiting on a D-Bus proxy must never stop
    // the worker from picking up the first bind job.
    log::debug!("subscribing to GlobalShortcuts Activated");
    tokio::spawn(async move {
        let portal = match GlobalShortcuts::new().await {
            Ok(portal) => portal,
            Err(error) => {
                DISPATCHER.store(false, Ordering::SeqCst);
                log::warn!("could not listen for global shortcuts: {error}");
                return;
            }
        };
        log::debug!("GlobalShortcuts proxy ready for the dispatcher");
        let mut stream = match portal.receive_activated().await {
            Ok(stream) => stream,
            Err(error) => {
                DISPATCHER.store(false, Ordering::SeqCst);
                log::warn!("could not listen for global shortcuts: {error}");
                return;
            }
        };

        log::debug!("listening for Activated signals");
        let _portal = portal;
        while let Some(activated) = stream.next().await {
            let Some(action) = HotkeyAction::from_id(activated.shortcut_id()) else {
                log::debug!("unknown global shortcut '{}'", activated.shortcut_id());
                continue;
            };
            log::info!("global shortcut '{}' activated", action.id());
            dispatch(action);
        }
        log::warn!("the GlobalShortcuts Activated signal stream ended");
        DISPATCHER.store(false, Ordering::SeqCst);
    });
}

/// Run the action behind a hotkey. All capture calls are non-blocking sends to
/// the engine, so one activation never delays the next signal.
fn dispatch(action: HotkeyAction) {
    match action {
        HotkeyAction::SaveClip => {
            if let Err(error) = capture::save_clip() {
                toast_error(format!("Could not save a clip: {error}"));
            }
        }
        HotkeyAction::ToggleBuffer => {
            let result = if capture::is_running() {
                capture::stop()
            } else {
                capture::start()
            };
            if let Err(error) = result {
                toast_error(format!("Could not toggle the replay buffer: {error}"));
            }
        }
        HotkeyAction::ToggleMic => {
            if let Err(error) = capture::toggle_mic() {
                toast_error(format!("Could not toggle the microphone: {error}"));
            }
        }
    }
}

fn toast_error(message: String) {
    capture::events::push(capture::BackendEvent::Toast {
        level: "error".into(),
        message,
    });
}

fn portal_error(error: ashpd::Error) -> String {
    format!("GlobalShortcuts: {error}")
}

/// Re-register every binding from the current settings.
async fn apply() -> std::result::Result<(), String> {
    let hotkeys = capture::config::CaptureSettings::load().hotkeys;

    let mut slot = binding_slot().lock().await;
    if let Some(previous) = slot.take() {
        if let Err(error) = previous.session.close().await {
            log::debug!("could not close the previous GlobalShortcuts session: {error}");
        }
    }

    log::info!("binding global hotkeys");
    let binding = create_binding().await?;
    match binding.bind(&hotkeys).await {
        Ok(()) => {
            *slot = Some(binding);
            Ok(())
        }
        Err(error) => {
            // Do not keep a session whose shortcuts were rejected.
            if let Err(close_error) = binding.session.close().await {
                log::debug!("could not close the failed GlobalShortcuts session: {close_error}");
            }
            Err(error)
        }
    }
}

async fn create_binding() -> std::result::Result<Binding, String> {
    log::info!("creating the GlobalShortcuts proxy");
    let portal = tokio::time::timeout(Duration::from_secs(15), GlobalShortcuts::new())
        .await
        .map_err(|_| "the GlobalShortcuts portal did not answer".to_string())?
        .map_err(portal_error)?;
    log::info!("GlobalShortcuts portal version {}", portal.version());
    log::info!("creating the GlobalShortcuts session");
    let session = tokio::time::timeout(
        Duration::from_secs(15),
        portal.create_session(CreateSessionOptions::default()),
    )
    .await
    .map_err(|_| "the desktop did not create a shortcut session".to_string())?
    .map_err(portal_error)?;
    log::info!("GlobalShortcuts session created");
    Ok(Binding { portal, session })
}

impl Binding {
    async fn bind(&self, hotkeys: &Hotkeys) -> std::result::Result<(), String> {
        let specs = shortcut_specs(hotkeys);
        // `None` = no parent window identifier; KDE accepts that for this portal.
        // The request only returns once the desktop answers, and the first time
        // it asks a person to approve the shortcuts, so bound the wait: without
        // this a dialog nobody sees leaves the binding silent forever.
        log::info!("waiting for the desktop to approve the global hotkeys");
        let request = tokio::time::timeout(
            Duration::from_secs(APPROVAL_TIMEOUT.as_secs()),
            self.portal
                .bind_shortcuts(&self.session, &specs, None, BindShortcutsOptions::default()),
        )
        .await
        .map_err(|_| {
            format!(
                "the desktop did not answer the shortcut approval request within {}s",
                APPROVAL_TIMEOUT.as_secs()
            )
        })?
        .map_err(portal_error)?;
        let reply = request.response().map_err(portal_error)?;
        log::info!("the desktop answered the shortcut approval request");
        let mut bound = 0usize;
        for shortcut in reply.shortcuts() {
            if shortcut.trigger_description().trim().is_empty() {
                log::warn!(
                    "global hotkey '{}' was not bound (no trigger reported)",
                    shortcut.id()
                );
            } else {
                bound += 1;
            }
        }
        if bound == 0 {
            return Err(
                "the desktop did not activate any shortcut - enable Shmingus Clips under \
                 System Settings → Shortcuts, then save the hotkey settings again"
                    .into(),
            );
        }
        log::info!(
            "global hotkeys bound ({bound}/3): save={}, buffer={}, mic={}",
            hotkeys.save_clip,
            hotkeys.toggle_buffer,
            hotkeys.toggle_mic
        );
        Ok(())
    }
}

/// The portal descriptors for the three hotkeys. A blank accelerator is sent
/// without a preferred trigger.
pub fn shortcut_specs(hotkeys: &Hotkeys) -> Vec<NewShortcut> {
    [
        (SAVE_CLIP, "Save a clip", hotkeys.save_clip.as_str()),
        (
            TOGGLE_BUFFER,
            "Start or stop the replay buffer",
            hotkeys.toggle_buffer.as_str(),
        ),
        (
            TOGGLE_MIC,
            "Mute or unmute the microphone",
            hotkeys.toggle_mic.as_str(),
        ),
    ]
    .into_iter()
    .map(|(id, description, accelerator)| {
        NewShortcut::new(id, description).preferred_trigger(trigger(accelerator))
    })
    .collect()
}

fn trigger(accelerator: &str) -> Option<&str> {
    let trimmed = accelerator.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_portal_ids_to_actions_and_back() {
        for action in [
            HotkeyAction::SaveClip,
            HotkeyAction::ToggleBuffer,
            HotkeyAction::ToggleMic,
        ] {
            assert_eq!(HotkeyAction::from_id(action.id()), Some(action));
        }
        assert_eq!(HotkeyAction::from_id("unknown"), None);
        assert_eq!(HotkeyAction::from_id(""), None);
    }

    #[test]
    fn every_hotkey_gets_a_portal_shortcut() {
        let specs = shortcut_specs(&Hotkeys::default());
        assert_eq!(specs.len(), 3);
        let debug = format!("{specs:?}");
        for wanted in [
            "save-clip",
            "ALT+c",
            "toggle-buffer",
            "CTRL+ALT+b",
            "toggle-mic",
            "CTRL+ALT+m",
        ] {
            assert!(debug.contains(wanted), "'{wanted}' missing from {debug}");
        }
    }

    #[test]
    fn trims_accelerators_and_drops_blank_ones() {
        assert_eq!(trigger("  CTRL+ALT+c "), Some("CTRL+ALT+c"));
        assert_eq!(trigger(""), None);
        assert_eq!(trigger("   "), None);

        let specs = shortcut_specs(&Hotkeys {
            save_clip: "   ".into(),
            ..Hotkeys::default()
        });
        assert!(!format!("{:?}", specs[0]).contains("preferred_trigger: Some"));
        assert!(format!("{:?}", specs[1]).contains("preferred_trigger: Some"));
    }
}
