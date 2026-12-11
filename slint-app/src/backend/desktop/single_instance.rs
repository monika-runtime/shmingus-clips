//! One copy of the app per login session.
//!
//! The first launch owns the same D-Bus name and protocol as the Tauri
//! `single_instance` plugin (`net.shmingus.clips.SingleInstance`,
//! `org.SingleInstance.DBus.ExecuteCallback`). A second launch, including one
//! from the old Tauri build during the migration, cannot request the name,
//! calls that method so the first window comes back, and exits.
//!
//! Without a session bus the name cannot be claimed. The app then starts as if
//! it were the first copy instead of refusing to launch, exactly like the
//! Tauri build when its plugin cannot reach the bus.

#![allow(dead_code)]

use std::sync::Arc;

use zbus::fdo::{RequestNameFlags, RequestNameReply};

use super::{BackendError, Result};

/// Well-known D-Bus name the running copy owns.
pub const APP_ID: &str = "net.shmingus.clips.SingleInstance";
/// Object path the running copy serves.
pub const OBJECT_PATH: &str = "/net/shmingus/clips/SingleInstance";
/// Interface carrying the `Show` method.
pub const INTERFACE: &str = "org.SingleInstance.DBus";

/// What a launch learned about other copies.
#[derive(Debug)]
pub enum Startup {
    /// This process owns the name. Keep the value alive for the whole run.
    Primary(SingleInstance),
    /// Another copy owns the name and was asked to show its window. The caller
    /// should return from `main` (or exit) without starting the window.
    AlreadyRunning,
}

/// Keeps the claimed D-Bus name alive. Dropping it lets the bus release it.
#[derive(Debug)]
pub struct SingleInstance {
    connection: Option<zbus::blocking::Connection>,
}

impl SingleInstance {
    /// False when the session bus was unavailable and the app runs without
    /// single-instance protection.
    pub fn is_active(&self) -> bool {
        self.connection.is_some()
    }
}

/// Claim the name and start listening for `Show` requests.
///
/// `ui` is only used to bring the window back when another launch signals this
/// one. The request is marshalled onto the Slint event loop, so this may be
/// called before `ui.run()`.
pub fn start<W: slint::ComponentHandle + 'static>(ui: slint::Weak<W>) -> Result<Startup> {
    let on_show: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        super::show_window(ui.clone());
    });

    let connection = match zbus::blocking::Connection::session() {
        Ok(connection) => connection,
        Err(error) => {
            log::warn!("single instance is unavailable without a session bus: {error}");
            return Ok(Startup::Primary(SingleInstance { connection: None }));
        }
    };

    // Register the object before requesting the name: a second launch that
    // arrives right after this one must already find the method.
    connection
        .object_server()
        .at(OBJECT_PATH, ShowInterface { on_show })
        .map_err(|error| {
            BackendError::Message(format!(
                "could not serve the single-instance method: {error}"
            ))
        })?;

    let reply = match connection
        .request_name_with_flags(APP_ID, RequestNameFlags::DoNotQueue.into())
    {
        Ok(reply) => reply,
        Err(error) => {
            // Some zbus versions report an owned name as an error instead of
            // RequestNameReply::Exists. Ask the owner to come forward; if it
            // answers, this really is a second launch.
            if request_show(&connection).unwrap_or(false) {
                log::info!("single instance: another copy is running; exiting");
                return Ok(Startup::AlreadyRunning);
            }
            return Err(BackendError::Message(format!(
                "could not claim the single-instance name: {error}"
            )));
        }
    };

    if becomes_primary(reply) {
        log::info!("single instance: this copy owns {APP_ID}");
        Ok(Startup::Primary(SingleInstance {
            connection: Some(connection),
        }))
    } else {
        // Another copy owns the name. Do not queue for it: ask it to show its
        // window and let the caller exit.
        let _ = connection.release_name(APP_ID);
        let signalled = match request_show(&connection) {
            Ok(signalled) => signalled,
            Err(error) => {
                log::warn!("single instance: could not signal the running copy: {error}");
                false
            }
        };
        log::info!("single instance: another copy is running (signalled: {signalled}); exiting");
        Ok(Startup::AlreadyRunning)
    }
}

/// Ask a running copy to show its window. Returns whether one answered.
///
/// Useful on its own for launchers that do not want to take part in the name
/// protocol.
pub fn signal_running_instance() -> Result<bool> {
    let connection = zbus::blocking::Connection::session().map_err(|error| {
        BackendError::Message(format!("single instance needs a session bus: {error}"))
    })?;
    request_show(&connection)
}

/// Whether a `RequestName` reply means this process owns the name.
fn becomes_primary(reply: RequestNameReply) -> bool {
    matches!(
        reply,
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner
    )
}

fn request_show(connection: &zbus::blocking::Connection) -> Result<bool> {
    let argv: Vec<String> = std::env::args().collect();
    let cwd = std::env::current_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    match connection.call_method(
        Some(APP_ID),
        OBJECT_PATH,
        Some(INTERFACE),
        "ExecuteCallback",
        &(argv, cwd),
    ) {
        Ok(_) => Ok(true),
        Err(zbus::Error::MethodError(name, _, _))
            if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown" =>
        {
            Ok(false)
        }
        Err(error) => Err(BackendError::Message(format!(
            "could not signal the running copy: {error}"
        ))),
    }
}

/// `Show` method served on [`OBJECT_PATH`].
///
/// The interface name must match [`INTERFACE`]; zbus asks for it as a literal.
struct ShowInterface {
    on_show: Arc<dyn Fn() + Send + Sync>,
}

#[zbus::interface(name = "org.SingleInstance.DBus")]
impl ShowInterface {
    /// The Tauri plugin's method; the arguments are not used to show the
    /// window, but keeping the signature lets either build signal the other.
    fn execute_callback(&self, _argv: Vec<String>, _cwd: String) {
        (self.on_show)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_owner_replies_mean_this_is_the_only_copy() {
        assert!(becomes_primary(RequestNameReply::PrimaryOwner));
        // A relaunch after a crash can already own the name on its connection.
        assert!(becomes_primary(RequestNameReply::AlreadyOwner));
    }

    #[test]
    fn an_existing_owner_means_another_copy_is_running() {
        assert!(!becomes_primary(RequestNameReply::Exists));
        assert!(!becomes_primary(RequestNameReply::InQueue));
    }

    #[test]
    fn app_id_is_a_valid_well_known_name() {
        assert!(zbus::names::WellKnownName::try_from(APP_ID).is_ok());
    }

    #[test]
    fn object_path_and_interface_are_valid() {
        assert!(zbus::zvariant::ObjectPath::try_from(OBJECT_PATH).is_ok());
        assert!(zbus::names::InterfaceName::try_from(INTERFACE).is_ok());
    }
}
