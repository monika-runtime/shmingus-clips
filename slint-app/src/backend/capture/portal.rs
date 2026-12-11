//! xdg-desktop-portal ScreenCast session: monitor picker, restore token and the
//! PipeWire file descriptor handed to `pipewiresrc`.

use std::fmt;
use std::os::fd::OwnedFd;

use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    StartCastOptions,
};
use ashpd::desktop::{PersistMode, ResponseError, Session};

/// A failed portal round trip. `cancelled` records the user dismissing the
/// picker, which is not an error worth reporting.
#[derive(Debug, Clone)]
pub struct PortalError {
    message: String,
    cancelled: bool,
}

impl PortalError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: false,
        }
    }

    pub fn cancelled() -> Self {
        Self {
            message: CANCELLED.into(),
            cancelled: true,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }
}

impl fmt::Display for PortalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// A started ScreenCast session. Keep it (and therefore the portal session)
/// alive for as long as the pipeline reads from the PipeWire fd.
pub struct PortalStream {
    /// PipeWire node id of the selected monitor.
    pub node_id: u32,
    /// Token the portal issued so later sessions can skip the picker.
    pub restore_token: Option<String>,
    /// Human readable description of the selection, e.g. "Monitor 2560×1440".
    pub label: String,
    /// Reported stream size in compositor coordinates, if the portal sent it.
    pub size: Option<(i32, i32)>,
    fd: Option<OwnedFd>,
    session: Session<Screencast>,
    _proxy: Screencast,
}

impl PortalStream {
    /// Hand the PipeWire fd to the capture pipeline. It must stay open (and be
    /// passed as an integer property) for the lifetime of `pipewiresrc`.
    pub fn take_fd(&mut self) -> Result<OwnedFd, PortalError> {
        self.fd
            .take()
            .ok_or_else(|| PortalError::new("the PipeWire fd was already taken"))
    }

    /// Close the portal session (ends the share and any picker dialog).
    pub async fn close(mut self) {
        self.fd.take();
        if let Err(error) = self.session.close().await {
            log::debug!("could not close the ScreenCast session: {error}");
        }
    }
}

const CANCELLED: &str = "screen selection was cancelled";

/// Run the full ScreenCast flow. With a `restore_token` the portal normally
/// skips the picker; without one it shows it.
pub async fn open(restore_token: Option<&str>) -> Result<PortalStream, PortalError> {
    log::info!("portal: creating the ScreenCast proxy");
    let proxy = Screencast::new().await.map_err(map_error)?;
    log::info!("portal: creating the session");
    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(map_error)?;

    let options = SelectSourcesOptions::default()
        .set_cursor_mode(CursorMode::EMBEDDED)
        .set_sources(SourceType::MONITOR)
        .set_multiple(false)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(restore_token);

    log::info!("portal: selecting monitor sources");
    proxy
        .select_sources(&session, options)
        .await
        .map_err(map_error)?
        .response()
        .map_err(map_error)?;
    log::info!("portal: sources selected");

    log::info!("portal: starting the cast");
    let request = proxy
        .start(&session, None, StartCastOptions::default())
        .await
        .map_err(map_error)?;
    log::info!("portal: waiting for the cast response");
    let streams = request.response().map_err(map_error)?;
    log::info!("portal: cast started");

    let stream = streams
        .streams()
        .iter()
        .find(|stream| {
            stream
                .source_type()
                .map(|kind| kind.contains(SourceType::MONITOR))
                .unwrap_or(true)
        })
        .or_else(|| streams.streams().first())
        .ok_or_else(|| PortalError::new("the screen picker returned no stream"))?;

    let node_id = stream.pipe_wire_node_id();
    let size = stream.size().filter(|(width, height)| *width > 0 && *height > 0);
    let label = match size {
        Some((width, height)) => format!("Monitor {width}×{height}"),
        None => "Monitor".to_string(),
    };
    let restore_token = streams.restore_token().map(str::to_string);

    log::info!("portal: opening the PipeWire remote");
    let fd = proxy
        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
        .await
        .map_err(map_error)?;
    log::info!("portal: PipeWire remote open");

    Ok(PortalStream {
        node_id,
        restore_token,
        label,
        size,
        fd: Some(fd),
        session,
        _proxy: proxy,
    })
}

fn map_error(error: ashpd::Error) -> PortalError {
    match error {
        ashpd::Error::Response(ResponseError::Cancelled)
        | ashpd::Error::Portal(ashpd::PortalError::Cancelled(_)) => PortalError::cancelled(),
        other => PortalError::new(format!("screen capture portal failed: {other}")),
    }
}
