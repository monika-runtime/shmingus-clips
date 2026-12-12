//! Audio device lookup (PulseAudio protocol on PipeWire) and the microphone
//! level meter used by the Audio settings panel.
//!
//! The meter runs on its own thread with a tiny GStreamer pipeline so the
//! interface can poll [`mic_level`] whenever it repaints, without blocking.

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use parking_lot::{Mutex, RwLock};

use crate::backend::{BackendError, Result};

/// A PulseAudio/PipeWire source, as offered in the microphone picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    /// Source name, e.g. `alsa_input.usb-Mic-00.mono-fallback`.
    pub id: String,
    /// Readable name derived from the source id.
    pub label: String,
    /// True for monitor (loopback) sources - these carry desktop audio.
    pub is_monitor: bool,
    /// Whether this is the server's default source.
    pub is_default: bool,
}

/// Level of the selected microphone, in dBFS. `-90.0` stands for silence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicLevel {
    /// Mean level over the last sample window, in dBFS (negative).
    pub rms_db: f32,
    /// Highest sample in the last sample window, in dBFS (negative).
    pub peak_db: f32,
}

/// The monitor source of the default output sink, which carries desktop audio.
/// Falls back to PulseAudio's special source name when the sink cannot be
/// resolved.
pub fn desktop_source() -> String {
    if let Ok(output) = Command::new("pactl").args(["get-default-sink"]).output() {
        if output.status.success() {
            let sink = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !sink.is_empty() && sink != "@DEFAULT_SINK@" {
                return format!("{sink}.monitor");
            }
        }
    }
    "@DEFAULT_MONITOR@".to_string()
}

/// The default microphone source, if the server answers. Used to describe the
/// capture status; `None` means the pipeline asks for the server default.
pub fn default_source() -> Option<String> {
    let output = Command::new("pactl")
        .args(["get-default-source"])
        .output()
        .ok()?;
    if output.status.success() {
        let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !name.is_empty() && name != "@DEFAULT_SOURCE@" {
            return Some(name);
        }
    }
    let output = Command::new("pactl").arg("info").output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| line.strip_prefix("Default Source:"))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// Every source the audio server knows: microphones and monitor loopbacks.
/// Returns an empty list when `pactl` is unavailable, so the picker can fall
/// back to the server default.
pub fn list_devices() -> Vec<AudioDevice> {
    let Ok(output) = Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        log::warn!("`pactl list short sources` failed: {}", output.status);
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_sources(&text, default_source().as_deref())
}

/// Parse `pactl list short sources`: `id \t name \t module \t spec \t state`.
fn parse_sources(text: &str, default: Option<&str>) -> Vec<AudioDevice> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            fields.next()?; // id
            let name = fields.next()?.trim();
            if name.is_empty() {
                return None;
            }
            let is_monitor = name.ends_with(".monitor");
            let label = match name.strip_suffix(".monitor") {
                Some(sink) => format!("Monitor of {}", prettify(sink)),
                None => prettify(name),
            };
            Some(AudioDevice {
                id: name.to_string(),
                label,
                is_monitor,
                is_default: default == Some(name),
            })
        })
        .collect()
}

/// Turn `alsa_input.usb-Razer_Inc_Razer_Seiren_Mini_UC2046L03404794-00.mono-fallback`
/// into something close to readable. Falls back to the raw name.
fn prettify(name: &str) -> String {
    let mut rest = name;
    for prefix in [
        "alsa_input.",
        "alsa_output.",
        "bluez_input.",
        "bluez_output.",
    ] {
        if let Some(stripped) = rest.strip_prefix(prefix) {
            rest = stripped;
            break;
        }
    }
    rest = rest.strip_suffix(".mono-fallback").unwrap_or(rest);
    rest = rest.strip_suffix(".analog-stereo").unwrap_or(rest);
    rest = rest.strip_suffix(".analog-mono").unwrap_or(rest);
    let cleaned: String = rest
        .replace(['_', '.'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        name.to_string()
    } else {
        cleaned
    }
}

// ---------------------------------------------------------------------------
// Microphone level meter
// ---------------------------------------------------------------------------

/// The running meter thread, if any.
struct RunningMonitor {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

static MONITOR: Mutex<Option<RunningMonitor>> = Mutex::new(None);
static LEVEL: RwLock<Option<MicLevel>> = RwLock::new(None);

/// Start streaming the selected microphone's level in the background. Calling
/// it again replaces the previous meter. `device` is a PulseAudio/PipeWire
/// source name; `None` asks for the server default.
pub fn start_monitor(
    device: Option<String>,
    noise_suppression: bool,
    suppression_level: u8,
) -> Result<()> {
    stop_monitor();
    let probe = LevelProbe::build(device.as_deref(), noise_suppression, suppression_level)?;
    probe.start()?;

    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let join = std::thread::Builder::new()
        .name("shmingus-slint-mic-meter".into())
        .spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(80));
                if let Some(level) = probe.take_level() {
                    *LEVEL.write() = Some(level);
                }
            }
            probe.stop();
        })
        .map_err(|error| {
            BackendError::Message(format!("could not start the microphone meter: {error}"))
        })?;

    *MONITOR.lock() = Some(RunningMonitor {
        stop,
        join: Some(join),
    });
    Ok(())
}

/// Stop the meter thread and forget the last level.
pub fn stop_monitor() {
    let previous = MONITOR.lock().take();
    if let Some(mut monitor) = previous {
        monitor.stop.store(true, Ordering::Relaxed);
        if let Some(join) = monitor.join.take() {
            let _ = join.join();
        }
    }
    *LEVEL.write() = None;
}

/// The latest level the meter measured, or `None` while it is stopped or the
/// microphone has not delivered samples yet.
pub fn mic_level() -> Option<MicLevel> {
    *LEVEL.read()
}

#[derive(Default)]
struct LevelStats {
    sum_squares: f64,
    peak: f64,
    samples: u64,
}

struct LevelProbe {
    pipeline: gst::Pipeline,
    stats: Arc<Mutex<LevelStats>>,
    bridge: Option<super::denoise::Bridge>,
}

impl LevelProbe {
    fn build(
        device: Option<&str>,
        noise_suppression: bool,
        suppression_level: u8,
    ) -> Result<Self> {
        gst::init().map_err(|error| {
            BackendError::Message(format!("could not initialise GStreamer: {error}"))
        })?;

        let src = gst::ElementFactory::make("pulsesrc").build().map_err(|_| {
            BackendError::Message(
                "the microphone meter needs GStreamer's pulsesrc plugin".into(),
            )
        })?;
        if let Some(device) = device {
            src.set_property("device", device);
        }
        let convert = gst::ElementFactory::make("audioconvert")
            .build()
            .map_err(|error| {
                BackendError::Message(format!("audioconvert is unavailable: {error}"))
            })?;
        let resample = gst::ElementFactory::make("audioresample")
            .build()
            .map_err(|error| {
                BackendError::Message(format!("audioresample is unavailable: {error}"))
            })?;
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("format", "F32LE")
                    .field("layout", "interleaved")
                    .field("rate", 48_000i32)
                    .field("channels", 2i32)
                    .build(),
            )
            .build()
            .map_err(|error| BackendError::Message(format!("capsfilter is unavailable: {error}")))?;
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            // The denoiser's appsrc has no data until the sink is playing, so
            // the sink must not hold preroll open waiting for it.
            .property("async", false)
            .build()
            .map_err(|error| BackendError::Message(format!("fakesink is unavailable: {error}")))?;

        // The meter has to hear what the recording hears, so it runs the same
        // suppressor in front of the probe.
        let _ = suppression_level;
        let mut head = vec![src, convert, resample];
        let mut tail: Vec<gst::Element> = Vec::new();
        let mut bridge = None;
        if noise_suppression {
            // Same processing as the recording path: RNNoise on mono 48 kHz,
            // then back to the stereo layout.
            head.push(
                gst::ElementFactory::make("capsfilter")
                    .property(
                        "caps",
                        gst::Caps::builder("audio/x-raw")
                            .field("format", "F32LE")
                            .field("layout", "interleaved")
                            .field("rate", 48_000i32)
                            .field("channels", 1i32)
                            .build(),
                    )
                    .build()
                    .map_err(|error| {
                        BackendError::Message(format!("capsfilter is unavailable: {error}"))
                    })?,
            );
            let built = super::denoise::bridge()
                .map_err(|error| BackendError::Message(format!("denoiser: {error}")))?;
            head.push(built.sink.clone());
            tail.push(built.src.clone());
            tail.push(gst::ElementFactory::make("audioconvert").build().map_err(
                |error| BackendError::Message(format!("audioconvert is unavailable: {error}")),
            )?);
            tail.push(caps);
            tail.push(sink.clone());
            bridge = Some(built);
        } else {
            head.push(caps);
            head.push(sink.clone());
        }

        let pipeline = gst::Pipeline::new();
        pipeline.add_many(head.iter()).map_err(|error| {
            BackendError::Message(format!("could not build the microphone meter: {error}"))
        })?;
        pipeline.add_many(tail.iter()).map_err(|error| {
            BackendError::Message(format!("could not build the microphone meter: {error}"))
        })?;
        gst::Element::link_many(head.iter()).map_err(|error| {
            BackendError::Message(format!("could not link the microphone meter: {error}"))
        })?;
        if !tail.is_empty() {
            gst::Element::link_many(tail.iter()).map_err(|error| {
                BackendError::Message(format!("could not link the microphone meter: {error}"))
            })?;
        }
        let stats = Arc::new(Mutex::new(LevelStats::default()));
        let sink_pad = sink.static_pad("sink").ok_or_else(|| {
            BackendError::Message("the microphone meter has no sink pad".into())
        })?;
        let probe_stats = stats.clone();
        sink_pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            if let Some(buffer) = info.buffer() {
                if let Ok(map) = buffer.map_readable() {
                    let mut stats = probe_stats.lock();
                    for chunk in map.as_slice().chunks_exact(4) {
                        let sample =
                            f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64;
                        stats.sum_squares += sample * sample;
                        stats.peak = stats.peak.max(sample.abs());
                        stats.samples += 1;
                    }
                }
            }
            gst::PadProbeReturn::Ok
        });

        Ok(Self {
            pipeline,
            stats,
            bridge,
        })
    }

    fn start(&self) -> Result<()> {
        self.pipeline
            .set_state(gst::State::Playing)
            .map_err(|error| {
                BackendError::Message(format!("could not start the microphone meter: {error}"))
            })?;
        // Wait until the pipeline is actually playing before the denoiser
        // pulls from the sink.
        let _ = self.pipeline.state(gst::ClockTime::from_seconds(2));
        if let Some(bridge) = self.bridge.as_ref() {
            if let Err(error) = super::denoise::spawn(bridge) {
                log::warn!("could not start the metering denoiser: {error}");
            }
        }
        Ok(())
    }

    fn stop(&self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }

    /// Level since the previous call, then reset the window.
    fn take_level(&self) -> Option<MicLevel> {
        let mut stats = self.stats.lock();
        if stats.samples == 0 {
            return None;
        }
        let level = level_from(&stats);
        *stats = LevelStats::default();
        Some(level)
    }
}

fn level_from(stats: &LevelStats) -> MicLevel {
    let rms = (stats.sum_squares / stats.samples.max(1) as f64).sqrt();
    let to_db = |amplitude: f64| {
        if amplitude <= 1e-6 {
            -90.0
        } else {
            (20.0 * amplitude.log10()).clamp(-90.0, 0.0) as f32
        }
    };
    MicLevel {
        rms_db: to_db(rms),
        peak_db: to_db(stats.peak),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sources_and_marks_defaults_and_monitors() {
        let text = concat!(
            "52\talsa_input.usb-Mic-00.mono-fallback\tmodule-alsa-card.c\ts16le 2ch 48000Hz\tSUSPENDED\n",
            "60\talsa_output.pci-0000_00_1f.3.analog-stereo.monitor\tmodule-always-sink.c\ts16le 2ch 48000Hz\tIDLE\n",
            "61\t\tmodule-x.c\ts16le 2ch 48000Hz\tIDLE\n",
        );
        let devices = parse_sources(text, Some("alsa_output.pci-0000_00_1f.3.analog-stereo.monitor"));
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, "alsa_input.usb-Mic-00.mono-fallback");
        assert!(!devices[0].is_monitor);
        assert!(!devices[0].is_default);
        assert_eq!(devices[0].label, "usb-Mic-00");
        assert!(devices[1].is_monitor);
        assert!(devices[1].is_default);
        assert!(devices[1].label.starts_with("Monitor of "));
    }

    #[test]
    fn prettifies_device_names() {
        assert_eq!(
            prettify("alsa_input.usb-Razer_Seiren_Mini-00.mono-fallback"),
            "usb-Razer Seiren Mini-00"
        );
        assert_eq!(
            prettify("alsa_output.pci-0000_00_1f.3.analog-stereo"),
            "pci-0000 00 1f 3"
        );
        assert_eq!(prettify("bluez_input.headset"), "headset");
    }

    #[test]
    fn converts_amplitudes_to_dbfs() {
        let half_scale = level_from(&LevelStats {
            sum_squares: 0.5,
            peak: 1.0,
            samples: 2,
        });
        assert!((half_scale.rms_db - -6.0206).abs() < 0.01);
        assert_eq!(half_scale.peak_db, 0.0);

        let silence = level_from(&LevelStats::default());
        assert_eq!(silence.rms_db, -90.0);
        assert_eq!(silence.peak_db, -90.0);
    }

    #[test]
    fn stopping_an_unstarted_meter_is_harmless() {
        stop_monitor();
        assert_eq!(mic_level(), None);
    }
}
