//! Replay-buffer capture engine for the Slint frontend.
//!
//! The interface owns no capture state: everything runs behind a single engine
//! thread with its own Tokio runtime, fed by a command channel. State changes
//! are published to [`STATUS`] and pushed onto the [`events`] queue so the
//! interface can reflect real recorder state without the Tauri runtime.

// The engine exposes a larger surface than today's window binds (the settings
// and library screens arrive from other tasks); keep the public API complete.
#![allow(dead_code)]

pub mod audio;
pub mod clip;
pub mod config;
pub mod denoise;
pub mod events;
pub mod media;
pub mod pipeline;
pub mod portal;
pub mod ring;
pub mod sound;

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::RwLock;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::{BackendError, Result};
use config::{CaptureSettings, SavedMonitor};

pub use events::BackendEvent;

/// One second per MPEG-TS fragment.
const SEGMENT_SECONDS: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecorderState {
    #[default]
    Off,
    Starting,
    Buffering,
    Saving,
    Error,
}

impl RecorderState {
    /// True while a session owns the capture.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Starting | Self::Buffering | Self::Saving)
    }
}

#[derive(Debug, Clone, Default)]
pub struct RecorderStatus {
    pub state: RecorderState,
    /// Human readable encoder actually in use, e.g. "NVENC H.264 (hardware)".
    pub encoder: Option<String>,
    pub hardware_encoding: bool,
    pub capture_label: Option<String>,
    /// Seconds currently held in the replay buffer.
    pub buffered_seconds: u32,
    pub buffer_target_seconds: u32,
    pub mic_active: bool,
    pub desktop_audio_active: bool,
    pub error: Option<String>,
}

fn status_slot() -> &'static RwLock<RecorderStatus> {
    static STATUS: OnceLock<RwLock<RecorderStatus>> = OnceLock::new();
    STATUS.get_or_init(|| RwLock::new(RecorderStatus::default()))
}

/// The live recorder snapshot.
pub fn status() -> RecorderStatus {
    status_slot().read().clone()
}

/// True while a session is starting, buffering or saving.
pub fn is_running() -> bool {
    status().state.is_live()
}

fn publish(next: RecorderStatus) {
    *status_slot().write() = next.clone();
    events::push(BackendEvent::Status(next));
}

// ---------------------------------------------------------------------------
// Public actions (the contract `backend/mod.rs` already calls)
// ---------------------------------------------------------------------------

/// Start the replay buffer because the person asked for it. A session started
/// this way is never stopped by game detection.
pub fn start() -> Result<()> {
    send(Command::Start)
}

/// Start the replay buffer because a game was detected.
pub fn start_auto() -> Result<()> {
    send(Command::StartAuto)
}

pub fn stop() -> Result<()> {
    send(Command::Stop)
}

/// Stop only if the running session was started automatically.
pub fn stop_auto() -> Result<()> {
    send(Command::StopAuto)
}

/// Save the buffered moments and stop an automatically started session. The
/// exiting game's name is passed by the detector so the clip keeps its tag even
/// though detection has already cleared.
pub fn save_and_stop_auto(game: Option<String>) -> Result<()> {
    send(Command::SaveAndStopAuto(game))
}

pub fn save_clip() -> Result<()> {
    send(Command::Save)
}

/// Show the portal picker and remember the chosen monitor.
pub fn choose_screen() -> Result<()> {
    send(Command::ChooseScreen)
}

/// Mute or unmute the microphone track.
pub fn toggle_mic() -> Result<()> {
    send(Command::ToggleMic)
}

/// Turn the microphone track on or off without restarting the buffer.
pub fn set_mic_enabled(enabled: bool) -> Result<()> {
    send(Command::SetMic(enabled))
}

/// Turn the desktop audio track on or off without restarting the buffer.
pub fn set_desktop_enabled(enabled: bool) -> Result<()> {
    send(Command::SetDesktop(enabled))
}

/// Set the microphone gate threshold (None turns it off) without restarting.
pub fn set_mic_gate_db(gate_db: f32) -> Result<()> {
    let gate = (gate_db > -59.5).then_some(gate_db.clamp(-60.0, -6.0));
    send(Command::SetGate(gate))
}

/// Re-read the settings file and restart the pipeline when a capture field
/// changed (fps, bitrate, encoder, width, audio selection or monitor). Volumes
/// and the mic mute state are applied live.
pub fn apply_settings() -> Result<()> {
    send(Command::ApplySettings)
}

/// Every queued backend event, oldest first.
pub fn drain_events() -> Vec<BackendEvent> {
    events::drain()
}

fn send(command: Command) -> Result<()> {
    engine()
        .send(command)
        .map_err(|_| BackendError::Message("the capture engine is not running".into()))
}

// ---------------------------------------------------------------------------
// Engine channel
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Command {
    Start,
    StartAuto,
    Stop,
    StopAuto,
    Save,
    SaveAndStopAuto(Option<String>),
    ChooseScreen,
    ToggleMic,
    SetMic(bool),
    SetDesktop(bool),
    SetGate(Option<f32>),
    ApplySettings,
}

fn engine() -> &'static UnboundedSender<Command> {
    static ENGINE: OnceLock<UnboundedSender<Command>> = OnceLock::new();
    ENGINE.get_or_init(spawn_engine)
}

fn spawn_engine() -> UnboundedSender<Command> {
    let (sender, receiver) = unbounded_channel();
    let spawned = std::thread::Builder::new()
        .name("shmingus-slint-capture".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    log::error!("could not start the capture runtime: {error}");
                    return;
                }
            };
            runtime.block_on(run(receiver));
        });
    if let Err(error) = spawned {
        log::error!("could not start the capture thread: {error}");
    }
    sender
}

async fn run(mut commands: UnboundedReceiver<Command>) {
    let mut engine = Engine::default();
    while let Some(command) = commands.recv().await {
        engine.handle(command).await;
    }
}

#[derive(Default)]
struct Engine {
    session: Option<Session>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Manual,
    Auto,
}

enum StartError {
    Cancelled,
    Other(String),
}

impl From<portal::PortalError> for StartError {
    fn from(error: portal::PortalError) -> Self {
        if error.is_cancelled() {
            StartError::Cancelled
        } else {
            StartError::Other(error.to_string())
        }
    }
}

struct Session {
    pipeline: pipeline::RunningPipeline,
    ring: ring::SegmentRing,
    config: CaptureSettings,
    /// Keeps the portal session (and therefore the PipeWire stream) alive.
    portal: Option<portal::PortalStream>,
    ticker: Option<tokio::task::JoinHandle<()>>,
    ticker_flag: std::sync::Arc<AtomicBool>,
    /// False once teardown started, so pipeline errors no longer flip the UI.
    alive: std::sync::Arc<AtomicBool>,
    mic_enabled: bool,
    desktop_enabled: bool,
    origin: Origin,
}

impl Session {
    async fn shutdown(mut self) {
        self.alive.store(false, Ordering::SeqCst);
        self.ticker_flag.store(false, Ordering::SeqCst);
        if let Some(ticker) = self.ticker.take() {
            ticker.abort();
        }
        self.pipeline.stop().await;
        // Nothing is writing to the segment directory any more.
        self.ring.clear();
        if let Some(portal) = self.portal.take() {
            portal.close().await;
        }
    }
}

impl Engine {
    async fn handle(&mut self, command: Command) {
        match command {
            Command::Start => self.start_from(Origin::Manual).await,
            Command::StartAuto => self.start_from(Origin::Auto).await,
            Command::Stop => self.stop().await,
            Command::StopAuto => self.stop_auto().await,
            Command::Save => {
                let game = current_game_name();
                if let Err(error) = self.save(game).await {
                    log::warn!("could not save a clip: {error}");
                }
            }
            Command::SaveAndStopAuto(game) => self.save_and_stop_auto(game).await,
            Command::ChooseScreen => {
                if let Err(error) = self.choose_screen().await {
                    events::push(BackendEvent::Toast {
                        level: "error".into(),
                        message: format!("Could not choose a screen: {error}"),
                    });
                }
            }
            Command::ToggleMic => self.toggle_mic().await,
            Command::SetMic(enabled) => self.set_mic(enabled).await,
            Command::SetDesktop(enabled) => self.set_desktop_audio(enabled).await,
            Command::SetGate(gate) => {
                if let Some(session) = self.session.as_mut() {
                    if let Err(error) = session.pipeline.set_mic_gate(gate) {
                        log::warn!("could not set the microphone gate: {error}");
                    }
                }
            }
            Command::ApplySettings => self.apply_settings().await,
        }
    }

    async fn start_from(&mut self, origin: Origin) {
        let live = self
            .session
            .as_ref()
            .map(|session| status_slot().read().state.is_live() && !session.pipeline.is_finished())
            .unwrap_or(false);
        if live {
            if origin == Origin::Manual {
                // An explicit Start takes ownership of an auto-started session,
                // so a later game exit must not stop it.
                if let Some(session) = self.session.as_mut() {
                    session.origin = Origin::Manual;
                }
            }
            return;
        }
        if let Some(dead) = self.session.take() {
            log::info!("replacing a stopped capture session");
            dead.shutdown().await;
        }

        let mut settings = CaptureSettings::load();
        publish(starting_status(&settings));

        let mut attempt = 0;
        let spawned = loop {
            match self.spawn_session(settings.clone(), origin).await {
                Ok(session) => break Ok(session),
                Err(StartError::Other(message)) if attempt == 0 && is_stream_loss(&message) => {
                    attempt += 1;
                    // The saved restore token can point at the stream that just
                    // vanished; drop it so the portal makes a fresh one.
                    if let Some(monitor) = settings.capture_monitor.as_mut() {
                        monitor.restore_token = None;
                    }
                    log::warn!(
                        "screen capture stream was lost while starting ({message}); asking the portal again"
                    );
                    tokio::time::sleep(Duration::from_millis(700)).await;
                }
                Err(StartError::Other(message)) => break Err(StartError::Other(message)),
                Err(StartError::Cancelled) => break Err(StartError::Cancelled),
            }
        };

        match spawned {
            Ok(session) => {
                let settings = session.config.clone();
                let mic_active = session.mic_enabled;
                let status = buffering_status(&settings, session.pipeline.info(), mic_active);
                log::info!(
                    "{} capture started",
                    match origin {
                        Origin::Manual => "manual",
                        Origin::Auto => "automatic",
                    }
                );
                self.session = Some(session);
                publish(status);
            }
            Err(StartError::Cancelled) => {
                // The person dismissed the picker; leave the app idle without
                // an error toast for an automatic start.
                if origin == Origin::Manual {
                    events::push(BackendEvent::Toast {
                        level: "info".into(),
                        message: "Screen selection was cancelled".into(),
                    });
                }
                publish(idle_status());
            }
            Err(StartError::Other(message)) => {
                let mut status = starting_status(&settings);
                status.state = RecorderState::Error;
                status.error = Some(message.clone());
                status.buffered_seconds = 0;
                publish(status);
                events::push(BackendEvent::Toast {
                    level: "error".into(),
                    message: format!("Could not start the replay buffer: {message}"),
                });
            }
        }
    }

    async fn stop(&mut self) {
        if let Some(session) = self.session.take() {
            session.shutdown().await;
        }
        publish(idle_status());
    }

    async fn stop_auto(&mut self) {
        let origin = self.session.as_ref().map(|session| session.origin);
        if origin != Some(Origin::Auto) {
            log::debug!("game exited; the running capture session was started manually");
            return;
        }
        if let Some(session) = self.session.take() {
            session.shutdown().await;
        }
        log::info!("game exited; stopped the auto-started replay buffer");
        publish(idle_status());
    }

    async fn save_and_stop_auto(&mut self, game: Option<String>) {
        if self.session.as_ref().map(|session| session.origin) != Some(Origin::Auto) {
            return;
        }
        if let Err(error) = self.save(game).await {
            log::warn!("could not save the replay buffer before stopping: {error}");
        }
        self.stop_auto().await;
    }

    async fn save(
        &mut self,
        game: Option<String>,
    ) -> std::result::Result<clip::SavedClip, String> {
        let Some(session) = self.session.as_mut() else {
            return Err("the replay buffer is not running".into());
        };
        if session.pipeline.is_finished() {
            return Err("the capture pipeline has stopped".into());
        }
        let current = status_slot().read().clone();
        if current.state == RecorderState::Error {
            return Err(current
                .error
                .clone()
                .unwrap_or_else(|| "the capture pipeline failed".into()));
        }

        let settings = CaptureSettings::load();

        // Confirm the request immediately: encoding and remuxing take a moment,
        // and the hotkey should feel instant.
        if settings.clip_sound {
            sound::play_clip_saved();
        }
        publish(RecorderStatus {
            state: RecorderState::Saving,
            ..current
        });

        let result = clip::save(&session.pipeline, &session.ring, &settings, game).await;

        let mut next = status_slot().read().clone();
        let stopped = session.pipeline.is_finished();
        next.state = if stopped {
            RecorderState::Error
        } else {
            RecorderState::Buffering
        };
        next.buffer_target_seconds = settings.buffer_seconds;
        next.buffered_seconds = session
            .ring
            .buffered_seconds()
            .min(settings.buffer_seconds);
        match &result {
            Ok(saved) => {
                next.error = None;
                events::push(BackendEvent::ClipSaved {
                    id: saved.id.clone(),
                    title: saved.title.clone(),
                    path: saved.path.clone(),
                });
            }
            Err(error) => {
                next.error = Some(if stopped {
                    "the capture pipeline stopped".into()
                } else {
                    error.clone()
                });
                events::push(BackendEvent::Toast {
                    level: "error".into(),
                    message: format!("Could not save the clip: {error}"),
                });
            }
        }
        publish(next);
        result
    }

    async fn choose_screen(&mut self) -> std::result::Result<(), String> {
        let stream = portal::open(None).await.map_err(|error| error.to_string())?;
        let saved = SavedMonitor {
            id: stream.node_id,
            name: stream.label.clone(),
            restore_token: stream.restore_token.clone(),
        };
        stream.close().await;
        config::persist_monitor(&saved);

        let origin = self.session.as_ref().map(|session| session.origin);
        if let Some(origin) = origin {
            if let Some(session) = self.session.take() {
                session.shutdown().await;
            }
            self.start_from(origin).await;
        }
        Ok(())
    }

    async fn toggle_mic(&mut self) {
        let settings = CaptureSettings::load();
        let enabled = !settings.audio.mic_enabled;
        self.set_mic(enabled).await;
    }

    /// Turn the microphone track on or off without touching the buffer.
    ///
    /// The track is part of the pipeline from the start; this only changes its
    /// gain. Restarting here used to throw away every buffered second, which is
    /// exactly what somebody reaching for the switch does not want.
    async fn set_mic(&mut self, enabled: bool) {
        let mut settings = CaptureSettings::load();
        settings.audio.mic_enabled = enabled;
        config::persist_mic_enabled(enabled);

        if let Some(session) = self.session.as_mut() {
            if session.pipeline.has_mic() {
                if let Err(error) = session.pipeline.set_mic_enabled(enabled) {
                    log::warn!("could not set the microphone state: {error}");
                }
            }
            session.mic_enabled = enabled && session.pipeline.has_mic();
            session.config.audio.mic_enabled = enabled;
        }

        let mut current = status_slot().read().clone();
        current.mic_active = enabled;
        publish(current);
    }

    /// Turn the desktop audio track on or off without touching the buffer.
    async fn set_desktop_audio(&mut self, enabled: bool) {
        let mut settings = CaptureSettings::load();
        settings.audio.desktop_enabled = enabled;
        config::persist_desktop_enabled(enabled);

        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.pipeline.set_desktop_enabled(enabled) {
                log::warn!("could not set the desktop audio state: {error}");
            }
            session.desktop_enabled = enabled;
            session.config.audio.desktop_enabled = enabled;
        }

        let mut current = status_slot().read().clone();
        current.desktop_audio_active = enabled;
        publish(current);
    }

    /// Re-read the settings and restart the pipeline when something that only
    /// affects its construction changed. Volumes and the mic mute state are
    /// applied live instead.
    async fn apply_settings(&mut self) {
        let settings = CaptureSettings::load();
        if self.session.is_none() {
            // Nothing is running, but the interface should still reflect the
            // new capture settings.
            publish(idle_status());
            return;
        }

        let (needs_restart, mic_changed, desktop_changed) = {
            let session = self.session.as_ref().expect("checked above");
            let mic_changed = session.mic_enabled != settings.audio.mic_enabled;
            let desktop_changed = session.desktop_enabled != settings.audio.desktop_enabled;
            let needs_restart = capture_fields_changed(&session.config, &settings);
            (needs_restart, mic_changed, desktop_changed)
        };

        if needs_restart {
            let origin = self
                .session
                .as_ref()
                .map(|session| session.origin)
                .unwrap_or(Origin::Manual);
            if let Some(session) = self.session.take() {
                session.shutdown().await;
            }
            log::info!("capture settings changed; restarting the replay buffer");
            self.start_from(origin).await;
            return;
        }

        let session = self.session.as_mut().expect("still present");
        if let Err(error) = session.pipeline.set_volumes(
            Some(settings.audio.desktop_volume),
            Some(settings.audio.mic_volume),
        ) {
            log::warn!("could not apply the audio volume: {error}");
        }
        if mic_changed && session.pipeline.has_mic() {
            if let Err(error) = session.pipeline.set_mic_enabled(settings.audio.mic_enabled) {
                log::warn!("could not apply the microphone mute state: {error}");
            }
            session.mic_enabled = settings.audio.mic_enabled;
        }
        if desktop_changed {
            if let Err(error) = session
                .pipeline
                .set_desktop_enabled(settings.audio.desktop_enabled)
            {
                log::warn!("could not apply the desktop audio mute state: {error}");
            }
            session.desktop_enabled = settings.audio.desktop_enabled;
        }

        session.config = settings.clone();
        let mut current = status_slot().read().clone();
        current.buffer_target_seconds = settings.buffer_seconds;
        current.mic_active = session.mic_enabled;
        current.desktop_audio_active = session.desktop_enabled;
        publish(current);
    }

    async fn spawn_session(
        &self,
        mut settings: CaptureSettings,
        origin: Origin,
    ) -> std::result::Result<Session, StartError> {
        // 1. Portal: restore the previous monitor, re-ask if the token expired.
        let token = settings
            .capture_monitor
            .as_ref()
            .and_then(|monitor| monitor.restore_token.clone());
        log::info!("capture: opening the ScreenCast portal (restore token: {})", token.is_some());
        let mut portal_stream = match portal::open(token.as_deref()).await {
            Ok(stream) => stream,
            Err(error) if error.is_cancelled() => return Err(StartError::Cancelled),
            Err(error) if token.is_some() => {
                log::warn!("could not restore the previous monitor ({error}); showing the picker");
                portal::open(None).await?
            }
            Err(error) => return Err(StartError::Other(error.to_string())),
        };

        log::info!("capture: portal stream ready, node {}", portal_stream.node_id);
        let saved = SavedMonitor {
            id: portal_stream.node_id,
            name: portal_stream.label.clone(),
            restore_token: portal_stream.restore_token.clone(),
        };
        if settings.capture_monitor.as_ref() != Some(&saved) {
            settings.capture_monitor = Some(saved.clone());
            config::persist_monitor(&saved);
        }

        // 2. Ring buffer directory, empty for this session.
        let segment_dir = sound::cache_dir().join("segments");
        let ring = ring::SegmentRing::new(segment_dir.clone());
        ring.prepare()
            .map_err(|error| StartError::Other(format!("could not prepare the buffer: {error}")))?;

        // 3. Pipeline.
        let fd = portal_stream
            .take_fd()
            .map_err(|error| StartError::Other(error.to_string()))?;

        // Both tracks are always built when their source exists, and a disabled
        // one starts at zero gain. Turning a source on or off then mutes the
        // track instead of rebuilding the pipeline, so the buffered footage
        // survives the switch.
        let desktop_audio = Some(pipeline::AudioBranch {
            source: pipeline::AudioSource::Pulse {
                device: Some(audio::desktop_source()),
            },
            volume: settings.audio.desktop_volume,
            enabled: settings.audio.desktop_enabled,
            noise_suppression: false,
            noise_suppression_level: 0,
            gate_db: None,
        });
        let mic_device = settings
            .audio
            .mic_device
            .clone()
            .map(|device| device.trim().to_string())
            .filter(|device| !device.is_empty());
        let mic_audio = (audio::default_source().is_some()
            || mic_device.is_some()
            || settings.audio.mic_enabled)
            .then(|| pipeline::AudioBranch {
                source: pipeline::AudioSource::Pulse {
                    device: mic_device.clone(),
                },
                volume: settings.audio.mic_volume,
                enabled: settings.audio.mic_enabled,
                noise_suppression: settings.audio.mic_noise_suppression,
                noise_suppression_level: settings.audio.mic_noise_suppression_level,
                gate_db: (settings.audio.mic_gate_db > -59.5)
                    .then_some(settings.audio.mic_gate_db),
            });

        let spec = pipeline::PipelineSpec {
            video: pipeline::VideoSource::PipeWire {
                node_id: portal_stream.node_id,
                fd,
                size: portal_stream.size,
            },
            desktop_audio,
            mic_audio,
            fps: settings.fps,
            bitrate_mbps: settings.bitrate_mbps,
            max_width: settings.max_width,
            encoder: settings.encoder,
            segment_dir,
            segment_seconds: SEGMENT_SECONDS,
        };

        let alive = std::sync::Arc::new(AtomicBool::new(true));
        let on_error = {
            let alive = alive.clone();
            let callback: pipeline::ErrorCallback =
                std::sync::Arc::new(move |message: String| {
                    if !alive.load(Ordering::SeqCst) {
                        return;
                    }
                    let mut current = status_slot().write();
                    if current.state == RecorderState::Off {
                        return;
                    }
                    current.state = RecorderState::Error;
                    current.error = Some(message.clone());
                    current.buffered_seconds = 0;
                    let snapshot = current.clone();
                    drop(current);
                    events::push(BackendEvent::Status(snapshot));
                    events::push(BackendEvent::Toast {
                        level: "error".into(),
                        message: format!("Capture stopped: {message}"),
                    });
                });
            callback
        };

        log::info!("capture: building the pipeline");
        let started = tokio::task::spawn_blocking(move || {
            pipeline::RunningPipeline::start(spec, on_error)
        })
        .await
        .map_err(|error| StartError::Other(format!("capture start task failed: {error}")))?;

        let started = match started {
            Ok(pipeline) => pipeline,
            Err(error) => {
                portal_stream.close().await;
                return Err(StartError::Other(error));
            }
        };

        let mic_enabled = settings.audio.mic_enabled && started.has_mic();
        let desktop_enabled = settings.audio.desktop_enabled;

        // 4. Keep the status' buffered-seconds fresh and evict old fragments.
        let ticker_flag = std::sync::Arc::new(AtomicBool::new(true));
        let ticker = tokio::spawn({
            let flag = ticker_flag.clone();
            let ring = ring.clone();
            async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    if !flag.load(Ordering::SeqCst) {
                        break;
                    }
                    let buffer_seconds = CaptureSettings::load().buffer_seconds;
                    ring.evict(buffer_seconds + 5);
                    let mut current = status_slot().write();
                    if current.state != RecorderState::Buffering {
                        continue;
                    }
                    current.buffered_seconds = ring.buffered_seconds().min(buffer_seconds);
                    current.buffer_target_seconds = buffer_seconds;
                    let snapshot = current.clone();
                    drop(current);
                    events::push(BackendEvent::Status(snapshot));
                }
            }
        });

        Ok(Session {
            pipeline: started,
            ring,
            config: settings,
            portal: Some(portal_stream),
            ticker: Some(ticker),
            ticker_flag,
            alive,
            mic_enabled,
            desktop_enabled,
            origin,
        })
    }
}

/// The detected game's display name, used to tag and name clips.
fn current_game_name() -> Option<String> {
    super::detect::current().map(|game| game.name)
}

/// Fields that force a pipeline rebuild. Volumes and the mic mute state are
/// applied live instead.
fn capture_fields_changed(previous: &CaptureSettings, next: &CaptureSettings) -> bool {
    previous.fps != next.fps
        || previous.bitrate_mbps != next.bitrate_mbps
        || previous.encoder != next.encoder
        || previous.max_width != next.max_width
        || previous.audio.mic_device != next.audio.mic_device
        || previous.audio.mic_noise_suppression != next.audio.mic_noise_suppression
        || previous
            .capture_monitor
            .as_ref()
            .map(|monitor| monitor.id)
            != next
                .capture_monitor
                .as_ref()
                .map(|monitor| monitor.id)
}

/// A PipeWire screen stream that vanished (portal session ended, node gone).
fn is_stream_loss(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("target not found") || lower.contains("stream error")
}

fn idle_status() -> RecorderStatus {
    let settings = CaptureSettings::load();
    RecorderStatus {
        state: RecorderState::Off,
        capture_label: settings
            .capture_monitor
            .as_ref()
            .map(|monitor| monitor.name.clone()),
        buffer_target_seconds: settings.buffer_seconds,
        mic_active: settings.audio.mic_enabled,
        desktop_audio_active: settings.audio.desktop_enabled,
        ..RecorderStatus::default()
    }
}

fn starting_status(settings: &CaptureSettings) -> RecorderStatus {
    RecorderStatus {
        state: RecorderState::Starting,
        encoder: None,
        hardware_encoding: false,
        capture_label: settings
            .capture_monitor
            .as_ref()
            .map(|monitor| monitor.name.clone()),
        buffered_seconds: 0,
        buffer_target_seconds: settings.buffer_seconds,
        mic_active: settings.audio.mic_enabled,
        desktop_audio_active: settings.audio.desktop_enabled,
        error: None,
    }
}

fn buffering_status(
    settings: &CaptureSettings,
    info: &pipeline::PipelineInfo,
    mic_active: bool,
) -> RecorderStatus {
    RecorderStatus {
        state: RecorderState::Buffering,
        encoder: Some(info.encoder_label.clone()),
        hardware_encoding: info.hardware_encoding,
        capture_label: settings
            .capture_monitor
            .as_ref()
            .map(|monitor| monitor.name.clone()),
        buffered_seconds: 0,
        buffer_target_seconds: settings.buffer_seconds,
        mic_active,
        desktop_audio_active: settings.audio.desktop_enabled,
        error: None,
    }
}

/// Cache directory used for segments, thumbnails and the chime.
pub fn cache_dir() -> PathBuf {
    sound::cache_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_states_are_starting_buffering_and_saving() {
        for state in [
            RecorderState::Starting,
            RecorderState::Buffering,
            RecorderState::Saving,
        ] {
            assert!(state.is_live(), "{state:?} should be live");
        }
        assert!(!RecorderState::Off.is_live());
        assert!(!RecorderState::Error.is_live());
    }

    #[test]
    fn stream_loss_is_recognised() {
        assert!(is_stream_loss("target not found"));
        assert!(is_stream_loss("Stream error from pipewiresrc"));
        assert!(!is_stream_loss("no such encoder"));
    }

    #[test]
    fn only_capture_fields_restart_the_pipeline() {
        let base = CaptureSettings::default();
        let mut toggled = base.clone();
        toggled.auto_start_on_game = !base.auto_start_on_game;
        toggled.buffer_seconds = base.buffer_seconds + 10;
        toggled.notify_on_clip = !base.notify_on_clip;
        assert!(!capture_fields_changed(&base, &toggled));

        let mut resized = base.clone();
        resized.max_width = base.max_width / 2;
        assert!(capture_fields_changed(&base, &resized));

        let mut encoder = base.clone();
        encoder.encoder = crate::backend::settings::EncoderKind::X264;
        assert!(capture_fields_changed(&base, &encoder));
    }
}
