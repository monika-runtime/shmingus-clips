//! GStreamer pipeline construction: portal video + desktop audio + mic, encoded
//! with NVENC when available and x264 otherwise, muxed into short MPEG-TS
//! segments for the ring buffer.
//!
//! The pipeline runs on its own thread. That thread polls the GStreamer bus for
//! errors/EOS and drains a command channel (split-now, mute the mic, change
//! volumes, stop), so no other thread ever touches GStreamer objects.

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use crate::backend::settings::EncoderKind;

use super::ring::SEGMENT_PATTERN;

type Result<T> = std::result::Result<T, String>;

/// Called once when the pipeline stops because of a fatal error. Runs on the
/// capture thread, so it must not block.
pub type ErrorCallback = Arc<dyn Fn(String) + Send + Sync + 'static>;

#[derive(Debug, Clone)]
pub enum AudioSource {
    /// A PulseAudio source name; `None` means the server default.
    Pulse { device: Option<String> },
}

#[derive(Debug, Clone)]
pub struct AudioBranch {
    pub source: AudioSource,
    /// Linear gain, 0.0 ..= 2.0.
    pub volume: f32,
    /// Whether the track starts audible. A disabled track is still built and
    /// stays in the mix at zero gain, so turning it on later never has to
    /// rebuild the pipeline (which would throw away the buffered footage).
    pub enabled: bool,
    /// Experimental: clean the microphone with WebRTC's noise suppressor.
    pub noise_suppression: bool,
    /// 0 low, 1 moderate, 2 high, 3 very high.
    pub noise_suppression_level: u8,
    /// Gate threshold in dBFS: quieter input is muted. None leaves the track
    /// open.
    pub gate_db: Option<f32>,
}

pub enum VideoSource {
    PipeWire {
        node_id: u32,
        /// Must stay open until the pipeline is torn down.
        fd: OwnedFd,
        /// Size reported by the portal, used to cap the output width.
        size: Option<(i32, i32)>,
    },
}

pub struct PipelineSpec {
    pub video: VideoSource,
    pub desktop_audio: Option<AudioBranch>,
    pub mic_audio: Option<AudioBranch>,
    pub fps: u32,
    pub bitrate_mbps: u32,
    /// Downscale anything wider than this. 0 = native.
    pub max_width: u32,
    pub encoder: EncoderKind,
    pub segment_dir: PathBuf,
    pub segment_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct PipelineInfo {
    /// "NVENC H.264" or "x264", matching the encoder options.
    pub encoder_label: String,
    pub hardware_encoding: bool,
}

#[derive(Debug, Clone, Copy)]
enum Command {
    Stop,
    SplitNow,
    SetMic(bool),
    SetDesktop(bool),
    SetGate(Option<f32>),
    SetVolumes {
        desktop: Option<f32>,
        mic: Option<f32>,
    },
}

/// A pipeline running on its own thread.
pub struct RunningPipeline {
    commands: Sender<Command>,
    info: PipelineInfo,
    join: Option<JoinHandle<()>>,
    finished: Arc<AtomicBool>,
    has_mic: bool,
}

impl RunningPipeline {
    /// Build and start the pipeline. Blocks until it reaches PLAYING or fails.
    /// Call from a blocking context.
    pub fn start(spec: PipelineSpec, on_error: ErrorCallback) -> Result<Self> {
        let (command_tx, command_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<std::result::Result<PipelineInfo, String>>();
        let finished = Arc::new(AtomicBool::new(false));
        let has_mic = spec.mic_audio.is_some();
        let finished_thread = finished.clone();

        let join = std::thread::Builder::new()
            .name("shmingus-slint-gst".into())
            .spawn(move || pipeline_thread(spec, command_rx, ready_tx, finished_thread, on_error))
            .map_err(|error| format!("could not start the capture thread: {error}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(25)) {
            Ok(Ok(info)) => Ok(Self {
                commands: command_tx,
                info,
                join: Some(join),
                finished,
                has_mic,
            }),
            Ok(Err(message)) => {
                let _ = join.join();
                Err(message)
            }
            Err(error) => {
                let _ = command_tx.send(Command::Stop);
                let _ = join.join();
                Err(format!("the capture pipeline did not start: {error}"))
            }
        }
    }

    pub fn info(&self) -> &PipelineInfo {
        &self.info
    }

    pub fn has_mic(&self) -> bool {
        self.has_mic
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    /// Ask splitmuxsink to close the fragment it is writing and open a new one,
    /// so the last fragment becomes readable right away.
    pub fn split_now(&self) -> Result<()> {
        self.send(Command::SplitNow)
    }

    /// Mute/unmute the microphone track without restarting the pipeline.
    pub fn set_mic_enabled(&self, enabled: bool) -> Result<()> {
        if !self.has_mic {
            return Err("this capture has no microphone track".into());
        }
        self.send(Command::SetMic(enabled))
    }

    /// Mute/unmute the desktop track without restarting the pipeline.
    pub fn set_desktop_enabled(&self, enabled: bool) -> Result<()> {
        self.send(Command::SetDesktop(enabled))
    }

    /// Change the microphone gate threshold without restarting the pipeline.
    pub fn set_mic_gate(&self, gate_db: Option<f32>) -> Result<()> {
        self.send(Command::SetGate(gate_db))
    }

    pub fn set_volumes(&self, desktop: Option<f32>, mic: Option<f32>) -> Result<()> {
        self.send(Command::SetVolumes { desktop, mic })
    }

    fn send(&self, command: Command) -> Result<()> {
        self.commands
            .send(command)
            .map_err(|_| "the capture pipeline is no longer running".to_string())
    }

    /// Stop the pipeline, its thread and every GStreamer object. Joins the
    /// thread, so all file handles have been released on return.
    pub async fn stop(mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(join) = self.join.take() {
            let _ = tokio::task::spawn_blocking(move || join.join()).await;
        }
    }
}

impl Drop for RunningPipeline {
    fn drop(&mut self) {
        // Best-effort: a dropped pipeline must not leave its thread running.
        let _ = self.commands.send(Command::Stop);
    }
}

// ---------------------------------------------------------------------------
// Capture thread
// ---------------------------------------------------------------------------

fn pipeline_thread(
    spec: PipelineSpec,
    commands: Receiver<Command>,
    ready: Sender<std::result::Result<PipelineInfo, String>>,
    finished: Arc<AtomicBool>,
    on_error: ErrorCallback,
) {
    log::info!("capture pipeline thread entered");
    let built = match build(&spec) {
        Ok(built) => built,
        Err(error) => {
            let _ = ready.send(Err(error));
            finished.store(true, Ordering::SeqCst);
            return;
        }
    };

    let Built {
        pipeline,
        sink,
        desktop_volume,
        mic_volume,
        mic_level,
        bridges,
        info,
    } = built;

    log::debug!("capture pipeline built; starting");
    let starting = pipeline.set_state(gst::State::Playing);
    let (state_result, current, _pending) = pipeline.state(gst::ClockTime::from_seconds(15));
    log::info!(
        "capture pipeline state {current:?} (set_state ok={}, state query ok={})",
        starting.is_ok(),
        state_result.is_ok()
    );
    let playing = starting.is_ok() && state_result.is_ok() && current == gst::State::Playing;
    if !playing {
        let message = format!(
            "the capture pipeline could not start (state {current:?}): {}",
            state_result
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| starting
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_default())
        );
        let _ = pipeline.set_state(gst::State::Null);
        let _ = pipeline.state(gst::ClockTime::from_seconds(5));
        let _ = ready.send(Err(message));
        finished.store(true, Ordering::SeqCst);
        return;
    }

    if ready.send(Ok(info)).is_err() {
        // The caller vanished while we were starting.
        let bus = pipeline.bus();
        drain_and_stop(&pipeline, bus.as_ref());
        finished.store(true, Ordering::SeqCst);
        return;
    }

    // The pipeline is playing; start a denoising thread for each bridge.
    let mut denoisers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    for bridge in bridges {
        match super::denoise::spawn(&bridge) {
            Ok(handle) => denoisers.push(handle),
            Err(error) => log::warn!("could not start the denoiser: {error}"),
        }
    }

    let mut mic_gain = spec
        .mic_audio
        .as_ref()
        .map(|branch| branch.volume as f64)
        .unwrap_or(0.0);
    let mut mic_enabled = spec
        .mic_audio
        .as_ref()
        .map(|branch| branch.enabled)
        .unwrap_or(false);
    let mut mic_gate_db = spec.mic_audio.as_ref().and_then(|branch| branch.gate_db);
    // Smoothed gate gain and how long the input has stayed below the gate.
    let mut mic_applied = if mic_enabled { mic_gain } else { 0.0 };
    let mut mic_below = 0u32;
    // Extra gain reduction from the limiter, always 1.0 at rest.
    let mut limiter_gain = 1.0f64;
    // Peaks are held this far below full scale so the encoder cannot clip.
    const CEILING_DB: f64 = -2.0;
    let mut desktop_gain = spec
        .desktop_audio
        .as_ref()
        .map(|branch| branch.volume as f64)
        .unwrap_or(0.0);
    let mut desktop_enabled = spec
        .desktop_audio
        .as_ref()
        .map(|branch| branch.enabled)
        .unwrap_or(false);
    let bus = pipeline.bus();
    let mut running = true;

    while running {
        if let Some(bus) = bus.as_ref() {
            if let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) {
                match message.view() {
                    gst::MessageView::Error(error) => {
                        let detail = format!(
                            "{} ({})",
                            error.error(),
                            error.debug().unwrap_or_else(|| "no details".into())
                        );
                        log::error!("capture pipeline error: {detail}");
                        on_error(detail);
                        running = false;
                    }
                    gst::MessageView::Eos(_) => {
                        log::info!("capture pipeline reached EOS");
                        running = false;
                    }
                    gst::MessageView::Element(element) => {
                        if let Some(structure) = element.structure() {
                            // Only the microphone's own probe may open or close
                            // the gate. The desktop branch posts level messages
                            // too, and a quiet desktop was closing the mic.
                            let from_mic = match (element.src(), mic_level.as_ref()) {
                                (Some(src), Some(probe)) => src == probe,
                                _ => false,
                            };
                            if structure.name() == "level" && from_mic {
                                if let (Some(gate), Some(volume)) = (mic_gate_db, mic_volume.as_ref())
                                {
                                    if let Some(peak) = peak_db(structure) {
                                        let gate = gate as f64;
                                        // Open as soon as the voice crosses the
                                        // gate, but only close after it has
                                        // stayed clearly below it, and ramp the
                                        // gain both ways instead of jumping.
                                        if peak > gate {
                                            mic_below = 0;
                                        } else if peak <= gate - 4.0 {
                                            mic_below = mic_below.saturating_add(1);
                                        }
                                        let target = if mic_enabled && mic_below < 6 {
                                            mic_gain
                                        } else {
                                            0.0
                                        };
                                        let coefficient = if target > mic_applied {
                                            0.5
                                        } else {
                                            0.18
                                        };
                                        mic_applied += (target - mic_applied) * coefficient;

                                        // Limiter: pull the gain down when the
                                        // post-gain peak would exceed the
                                        // ceiling, and let it back up slowly.
                                        if mic_applied > 0.0 {
                                            let output_peak =
                                                peak + 20.0 * mic_applied.log10();
                                            if output_peak > CEILING_DB {
                                                limiter_gain *=
                                                    10f64.powf((CEILING_DB - output_peak) / 20.0);
                                            } else {
                                                limiter_gain += (1.0 - limiter_gain) * 0.08;
                                            }
                                        } else {
                                            limiter_gain = 1.0;
                                        }
                                        volume.set_property(
                                            "volume",
                                            (mic_applied * limiter_gain).max(0.0),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    gst::MessageView::Warning(warning) => {
                        log::warn!(
                            "capture pipeline warning from {:?}: {} ({})",
                            message.src().map(|src| src.path_string().to_string()),
                            warning.error(),
                            warning.debug().unwrap_or_else(|| "no details".into())
                        );
                    }
                    _ => {}
                }
            }
        }

        loop {
            match commands.try_recv() {
                Ok(Command::Stop) => {
                    running = false;
                    break;
                }
                Ok(Command::SplitNow) => {
                    let _ = sink.emit_by_name::<()>("split-now", &[]);
                }
                Ok(Command::SetMic(enabled)) => {
                    mic_enabled = enabled;
                    mic_below = 0;
                    if let Some(volume) = mic_volume.as_ref() {
                        mic_applied = if enabled { mic_gain } else { 0.0 };
                        limiter_gain = 1.0;
                        volume.set_property("volume", mic_applied);
                    }
                }
                Ok(Command::SetGate(gate)) => {
                    mic_gate_db = gate;
                    mic_below = 0;
                    if mic_enabled {
                        if let Some(volume) = mic_volume.as_ref() {
                            mic_applied = mic_gain;
                            limiter_gain = 1.0;
                            volume.set_property("volume", mic_applied);
                        }
                    }
                }
                Ok(Command::SetDesktop(enabled)) => {
                    desktop_enabled = enabled;
                    if let Some(volume) = desktop_volume.as_ref() {
                        let gain = if enabled { desktop_gain } else { 0.0 };
                        volume.set_property("volume", gain);
                    }
                }
                Ok(Command::SetVolumes { desktop, mic }) => {
                    if let Some(gain) = desktop {
                        // Remember the level even while muted.
                        desktop_gain = gain as f64;
                        if desktop_enabled {
                            if let Some(volume) = desktop_volume.as_ref() {
                                volume.set_property("volume", desktop_gain);
                            }
                        }
                    }
                    if let Some(gain) = mic {
                        // Remember the new level even while muted, so unmuting
                        // uses it.
                        mic_gain = gain as f64;
                        if mic_enabled {
                            if let Some(volume) = mic_volume.as_ref() {
                                mic_applied = mic_gain;
                                volume.set_property("volume", mic_applied);
                            }
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    running = false;
                    break;
                }
            }
        }
    }

    log::info!("stopping the capture pipeline");
    drain_and_stop(&pipeline, bus.as_ref());
    for handle in denoisers {
        let _ = handle.join();
    }
    finished.store(true, Ordering::SeqCst);
    log::debug!("capture pipeline stopped");
    drop(spec); // keeps the PipeWire fd open until the elements are gone
}

/// EOS first: it lets splitmuxsink finalise the fragment and every streaming
/// thread drain. Going straight to NULL on a live pipeline can block forever.
fn drain_and_stop(pipeline: &gst::Pipeline, bus: Option<&gst::Bus>) {
    let _ = pipeline.send_event(gst::event::Eos::new());
    if let Some(bus) = bus {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
                continue;
            };
            match message.view() {
                gst::MessageView::Eos(_) | gst::MessageView::Error(_) => break,
                _ => {}
            }
        }
    }
    log::debug!("capture pipeline sending NULL");
    let _ = pipeline.set_state(gst::State::Null);
    let _ = pipeline.state(gst::ClockTime::from_seconds(5));
}

// ---------------------------------------------------------------------------
// Pipeline construction
// ---------------------------------------------------------------------------

struct Built {
    pipeline: gst::Pipeline,
    sink: gst::Element,
    desktop_volume: Option<gst::Element>,
    mic_volume: Option<gst::Element>,
    /// The level probe on the microphone branch. The desktop branch has one
    /// too, and its messages must not drive the microphone gate.
    mic_level: Option<gst::Element>,
    /// The denoiser bridges to start once the pipeline plays.
    bridges: Vec<super::denoise::Bridge>,
    info: PipelineInfo,
}

fn build(spec: &PipelineSpec) -> Result<Built> {
    gst::init().map_err(|error| format!("could not initialise GStreamer: {error}"))?;

    let encoder = choose_encoder(spec.encoder)?;
    let pipeline = gst::Pipeline::new();

    // --- video -----------------------------------------------------------
    let source = match &spec.video {
        VideoSource::PipeWire { node_id, fd, .. } => {
            let source = element("pipewiresrc")?;
            source.set_property("path", node_id.to_string());
            source.set_property("fd", fd.as_raw_fd());
            source.set_property("client-name", "Shmingus Clips");
            source.set_property("autoconnect", true);
            source
        }
    };

    let videorate = element("videorate")?;
    let rate_caps = capsfilter(
        gst::Caps::builder("video/x-raw")
            .field("framerate", gst::Fraction::new(spec.fps as i32, 1))
            .build(),
    )?;
    let videoconvert = element("videoconvert")?;

    let source_size = match &spec.video {
        VideoSource::PipeWire { size, .. } => *size,
    };
    let target = scale_target(source_size, spec.max_width);

    let mut video_chain = vec![source, videorate, rate_caps, videoconvert];
    if let Some((width, height)) = target {
        video_chain.push(element("videoscale")?);
        video_chain.push(capsfilter(
            gst::Caps::builder("video/x-raw")
                .field("format", "NV12")
                .field("width", width)
                .field("height", height)
                .build(),
        )?);
    } else {
        video_chain.push(capsfilter(
            gst::Caps::builder("video/x-raw")
                .field("format", "NV12")
                .build(),
        )?);
    }

    let video_encoder = element(encoder.factory)?;
    if encoder.hardware {
        video_encoder.set_property("bitrate", spec.bitrate_mbps * 1000);
        video_encoder.set_property("gop-size", spec.fps as i32);
        video_encoder.set_property("zerolatency", true);
    } else {
        video_encoder.set_property("bitrate", spec.bitrate_mbps * 1000);
        video_encoder.set_property("key-int-max", spec.fps);
        video_encoder.set_property("bframes", 0u32);
        video_encoder.set_property_from_str("tune", "zerolatency");
        video_encoder.set_property_from_str("speed-preset", "veryfast");
    }
    video_chain.push(video_encoder);

    let h264parse = element("h264parse")?;
    h264parse.set_property("config-interval", -1i32);
    video_chain.push(h264parse);

    let video_queue = element("queue")?;
    video_chain.push(video_queue.clone());

    // --- muxer / segmenter ----------------------------------------------
    let sink = element("splitmuxsink")?;
    // splitmuxsink expands the location with printf-style formatting, so any
    // literal `%` in the directory has to be escaped - but the `%05u` in our
    // file name pattern must stay a format directive.
    let directory = spec.segment_dir.to_string_lossy().replace('%', "%%");
    let location = format!("{directory}/{SEGMENT_PATTERN}");
    sink.set_property("location", location);
    sink.set_property(
        "max-size-time",
        spec.segment_seconds.max(1) * 1_000_000_000u64,
    );
    sink.set_property("start-index", 0i32);
    let muxer = element("mpegtsmux")?;
    sink.set_property("muxer", &muxer);

    pipeline
        .add_many(std::iter::once(&sink))
        .map_err(|error| format!("could not build the pipeline: {error}"))?;
    pipeline
        .add_many(video_chain.iter())
        .map_err(|error| format!("could not build the pipeline: {error}"))?;
    gst::Element::link_many(video_chain.iter())
        .map_err(|error| format!("could not link the video chain: {error}"))?;
    let video_pad = sink
        .request_pad_simple("video")
        .ok_or_else(|| "splitmuxsink has no video pad".to_string())?;
    video_queue
        .static_pad("src")
        .ok_or_else(|| "video queue has no source pad".to_string())?
        .link(&video_pad)
        .map_err(|error| format!("could not link video: {error:?}"))?;

    // --- audio -----------------------------------------------------------
    let mut desktop_volume = None;
    let mut mic_volume = None;
    let mut mic_level = None;
    let mut bridges = Vec::new();
    let mut audio_index = 0u32;
    for (branch, role) in [
        (spec.desktop_audio.as_ref(), "desktop"),
        (spec.mic_audio.as_ref(), "mic"),
    ] {
        let Some(branch) = branch else { continue };
        let chain = audio_chain(branch)?;
        pipeline
            .add_many(chain.head.iter())
            .map_err(|error| format!("could not build the {role} audio pipeline: {error}"))?;
        pipeline
            .add_many(chain.tail.iter())
            .map_err(|error| format!("could not build the {role} audio pipeline: {error}"))?;
        gst::Element::link_many(chain.head.iter())
            .map_err(|error| format!("could not link the {role} audio: {error}"))?;
        if !chain.tail.is_empty() {
            gst::Element::link_many(chain.tail.iter())
                .map_err(|error| format!("could not link the {role} audio: {error}"))?;
        }
        let last = chain.tail.last().or(chain.head.last());
        let pad_name = format!("audio_{audio_index}");
        let pad = sink
            .request_pad_simple(&pad_name)
            .ok_or_else(|| format!("splitmuxsink has no {pad_name} pad"))?;
        last
            .and_then(|element| element.static_pad("src"))
            .ok_or_else(|| format!("{role} queue has no source pad"))?
            .link(&pad)
            .map_err(|error| format!("could not link {role} audio: {error:?}"))?;
        if let Some(bridge) = chain.bridge {
            bridges.push(bridge);
        }
        match role {
            "desktop" => desktop_volume = Some(chain.volume),
            _ => {
                mic_volume = Some(chain.volume);
                let all: Vec<&gst::Element> = chain.head.iter().chain(chain.tail.iter()).collect();
                mic_level = all
                    .iter()
                    .find(|element| {
                        element
                            .factory()
                            .map(|factory| factory.name() == "level")
                            .unwrap_or(false)
                    })
                    .map(|element| (*element).clone());
            }
        }
        audio_index += 1;
    }

    Ok(Built {
        pipeline,
        sink,
        desktop_volume,
        mic_volume,
        mic_level,
        bridges,
        info: PipelineInfo {
            encoder_label: encoder.label.to_string(),
            hardware_encoding: encoder.hardware,
        },
    })
}


/// Loudest channel in a `level` message, in dBFS.
fn peak_db(structure: &gst::StructureRef) -> Option<f64> {
    let peaks = structure.get::<gst::glib::ValueArray>("peak").ok()?;
    peaks
        .as_slice()
        .iter()
        .filter_map(|value| value.get::<f64>().ok())
        .fold(None, |loudest: Option<f64>, db| {
            Some(loudest.map_or(db, |current| current.max(db)))
        })
}

/// One audio branch, split at the denoiser bridge when there is one: `head`
/// ends at the `appsink`, `tail` starts at the `appsrc`, and the caller links
/// each part on its own.
struct AudioChain {
    head: Vec<gst::Element>,
    tail: Vec<gst::Element>,
    bridge: Option<super::denoise::Bridge>,
    volume: gst::Element,
}

fn audio_chain(branch: &AudioBranch) -> Result<AudioChain> {
    let source = match &branch.source {
        AudioSource::Pulse { device } => {
            let source = element("pulsesrc")?;
            if let Some(device) = device {
                source.set_property("device", device.as_str());
            }
            source
        }
    };

    let volume = element("volume")?;
    let gain = if branch.enabled { branch.volume as f64 } else { 0.0 };
    volume.set_property("volume", gain);

    let convert = element("audioconvert")?;
    let resample = element("audioresample")?;
    let encoder = element("avenc_aac")?;
    encoder.set_property("bitrate", 192_000i32);
    let queue = element("queue")?;

    let mut head = vec![source, convert, resample];
    let mut tail: Vec<gst::Element> = Vec::new();
    let mut bridge = None;

    if branch.noise_suppression {
        // RNNoise takes mono 48 kHz, so downmix before the bridge and let the
        // converter after it put the microphone back into the stereo layout
        // the encoder expects.
        head.push(capsfilter(
            gst::Caps::builder("audio/x-raw")
                .field("format", "F32LE")
                .field("layout", "interleaved")
                .field("rate", 48_000i32)
                .field("channels", 1i32)
                .build(),
        )?);
        let built = super::denoise::bridge()?;
        head.push(built.sink.clone());
        tail.push(built.src.clone());
        tail.push(element("audioconvert")?);
        tail.push(capsfilter(
            gst::Caps::builder("audio/x-raw")
                .field("format", "F32LE")
                .field("layout", "interleaved")
                .field("rate", 48_000i32)
                .field("channels", 2i32)
                .build(),
        )?);
        bridge = Some(built);
    }

    // The probe measures the signal the gate is about to judge: after the
    // denoiser, before the volume the gate controls.
    let level = element("level")?;
    level.set_property("post-messages", true);
    level.set_property("interval", 50_000_000u64);

    let tail_is_used = !tail.is_empty();
    let mut active = if tail_is_used {
        std::mem::take(&mut tail)
    } else {
        std::mem::take(&mut head)
    };
    active.push(level);
    active.push(volume.clone());
    active.push(capsfilter(
        gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("rate", 48_000i32)
            .field("channels", 2i32)
            .build(),
    )?);
    active.push(encoder);
    active.push(queue);
    if tail_is_used {
        tail = active;
    } else {
        head = active;
    }

    Ok(AudioChain {
        head,
        tail,
        bridge,
        volume,
    })
}

fn element(factory: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory).build().map_err(|error| {
        format!("the GStreamer element `{factory}` is not available: {error}")
    })
}

fn capsfilter(caps: gst::Caps) -> Result<gst::Element> {
    let filter = element("capsfilter")?;
    filter.set_property("caps", &caps);
    Ok(filter)
}

struct Encoder {
    factory: &'static str,
    label: &'static str,
    hardware: bool,
}

fn choose_encoder(kind: EncoderKind) -> Result<Encoder> {
    let nvenc = match kind {
        EncoderKind::X264 => false,
        EncoderKind::Auto | EncoderKind::Nvenc => {
            gst::ElementFactory::find("nvh264enc").is_some() && probe_encoder("nvh264enc")
        }
    };
    if nvenc {
        return Ok(Encoder {
            factory: "nvh264enc",
            label: "NVENC H.264",
            hardware: true,
        });
    }
    if gst::ElementFactory::find("x264enc").is_some() {
        if kind == EncoderKind::Nvenc {
            log::warn!("NVENC is not usable, falling back to x264");
        }
        return Ok(Encoder {
            factory: "x264enc",
            label: "x264",
            hardware: false,
        });
    }
    Err("neither nvh264enc nor x264enc is installed".into())
}

/// Quick headless encode to prove the encoder can actually open its device.
fn probe_encoder(factory: &str) -> bool {
    let build = || -> Result<gst::Pipeline> {
        let pipeline = gst::Pipeline::new();
        let source = element("videotestsrc")?;
        source.set_property("num-buffers", 3i32);
        let convert = element("videoconvert")?;
        let caps = capsfilter(
            gst::Caps::builder("video/x-raw")
                .field("format", "NV12")
                .build(),
        )?;
        let encoder = element(factory)?;
        let sink = element("fakesink")?;
        sink.set_property("sync", false);
        pipeline
            .add_many([&source, &convert, &caps, &encoder, &sink])
            .map_err(|error| format!("encoder probe: {error}"))?;
        gst::Element::link_many([&source, &convert, &caps, &encoder, &sink])
            .map_err(|error| format!("encoder probe: {error}"))?;
        Ok(pipeline)
    };

    let Ok(pipeline) = build() else {
        return false;
    };
    if pipeline.set_state(gst::State::Playing).is_err() {
        let _ = pipeline.set_state(gst::State::Null);
        return false;
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ok = false;
    if let Some(bus) = pipeline.bus() {
        while Instant::now() < deadline {
            let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
                continue;
            };
            match message.view() {
                gst::MessageView::Eos(_) => {
                    ok = true;
                    break;
                }
                gst::MessageView::Error(error) => {
                    log::warn!("{factory} is not usable: {}", error.error());
                    break;
                }
                _ => {}
            }
        }
    }

    let _ = pipeline.set_state(gst::State::Null);
    let _ = pipeline.state(gst::ClockTime::from_seconds(5));
    ok
}

/// Pick an even output size, preserving the source aspect ratio, capped at
/// `max_width`.
fn scale_target(size: Option<(i32, i32)>, max_width: u32) -> Option<(i32, i32)> {
    let (width, height) = size?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let max_width = max_width as i32;
    if max_width == 0 || width <= max_width {
        return Some((width, height));
    }
    let scaled_width = (max_width & !1).max(2);
    let scaled_height =
        (((height as f64 * scaled_width as f64 / width as f64).round() as i32) & !1).max(2);
    Some((scaled_width, scaled_height))
}

#[cfg(test)]
mod tests {
    use super::scale_target;

    #[test]
    fn keeps_native_when_small_enough() {
        assert_eq!(scale_target(Some((1280, 720)), 1920), Some((1280, 720)));
        assert_eq!(scale_target(Some((1280, 720)), 0), Some((1280, 720)));
    }

    #[test]
    fn scales_with_aspect_ratio() {
        assert_eq!(scale_target(Some((2560, 1440)), 1920), Some((1920, 1080)));
        assert_eq!(scale_target(Some((3440, 1440)), 2560), Some((2560, 1072)));
        assert_eq!(scale_target(Some((3840, 2160)), 1921), Some((1920, 1080)));
    }

    #[test]
    fn missing_size_means_native() {
        assert_eq!(scale_target(None, 1920), None);
    }
}
