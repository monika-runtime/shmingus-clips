//! Headless self-test: prove that recording and saving work without asking the
//! portal for a screen.
//!
//! Ported from `src-tauri/src/capture/mod.rs` (`selftest`) and
//! `src-tauri/src/diagnostics.rs` (`--selftest`). The chain is the same shape as
//! a real recording:
//!
//! producer (test pattern + two tones) -> x264/AAC encoder -> one-second MPEG-TS
//! segments -> concat -> ffmpeg remux to MP4 with both audio tracks -> thumbnail.
//!
//! Only the sources differ: `videotestsrc` and two `audiotestsrc` branches
//! instead of `pipewiresrc` and `pulsesrc`. Everything after the segment ring is
//! the app's real save path (`capture::clip::assemble`), so a green self-test
//! also proves the concat/remux/thumbnail code a real clip uses.
//!
//! `capture::pipeline` only builds portal sources, so the test producer lives
//! here rather than in that module. It uses the same elements and encoder
//! settings, and the same one-second `splitmuxsink` fragment pattern as the live
//! pipeline.
//!
//! The check is blocking (GStreamer and ffmpeg run in this thread, about
//! 5-15 seconds), so the interface calls [`run`] from a worker thread and hands
//! the report back with `slint::invoke_from_event_loop`.
//!
//! ## Interface contract for `main.rs`
//!
//! The module is declared in `backend/mod.rs` with `pub mod selftest;`.
//!
//! * `run()` never fails: it always returns a [`SelfTestReport`]. A fatal
//!   problem sets `report.error` and adds one failed step; a clip that is
//!   saved but does not match the expected shape leaves `report.ok == false`
//!   and the failing step says why.
//! * On `DiagnosticsPanel.run-self-test`, set `self-test-busy = true`, spawn a
//!   thread that calls `backend::selftest::run()`, then set `self-test-busy =
//!   false`, `self-test-ran = true`, `self-test-ok = report.ok`,
//!   `self-test-error = report.error`, `self-test-steps` and
//!   `self-test-artifacts` from the returned report.
//! * The panel is in `ui/settings-diagnostics.slint`; its struct
//!   `SelfTestRow` maps to `report.steps`, and `self-test-artifacts` maps to
//!   `report.artifacts`.

#![allow(dead_code)]

use std::path::Path;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use super::capture::clip;
use super::capture::ring::{SegmentRing, SEGMENT_PATTERN};

/// One step of the report, rendered by `ui/settings-diagnostics.slint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfTestStep {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// The result of one self-test run. Mirrors the Tauri `SelfTestReport` shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfTestReport {
    /// Every step passed.
    pub ok: bool,
    pub steps: Vec<SelfTestStep>,
    /// Files kept as evidence: the MP4 and the thumbnail.
    pub artifacts: Vec<String>,
    /// Why the run could not finish, or why the clip had the wrong shape.
    pub error: Option<String>,
}

impl SelfTestReport {
    pub fn new() -> Self {
        Self {
            ok: true,
            steps: Vec::new(),
            artifacts: Vec::new(),
            error: None,
        }
    }

    /// Record one step. A failed step makes the whole report fail.
    pub fn step(&mut self, name: impl Into<String>, ok: bool, detail: impl Into<String>) {
        if !ok {
            self.ok = false;
        }
        self.steps.push(SelfTestStep {
            name: name.into(),
            ok,
            detail: detail.into(),
        });
    }
}

impl Default for SelfTestReport {
    fn default() -> Self {
        Self::new()
    }
}

// The test clip is deliberately small and short: 7 seconds of 720p30 encodes in
// a couple of seconds on any machine that can run the app.
const WIDTH: i32 = 1280;
const HEIGHT: i32 = 720;
const FPS: u32 = 30;
const SECONDS: i32 = 7;
const DESKTOP_TONE_HZ: f64 = 440.0;
const MIC_TONE_HZ: f64 = 880.0;
const CLIP_MS: u64 = 6_000;
/// Seconds of footage taken from the ring for the clip.
const CLIP_SECONDS: u32 = 6;
const AUDIO_RATE: i32 = 48_000;
const AUDIO_SAMPLES_PER_BUFFER: i32 = 1024;
/// Enough audio buffers to outlast the video by a few milliseconds, so both
/// streams reach EOS and splitmuxsink closes the final fragment.
const AUDIO_BUFFERS: i32 = AUDIO_RATE * SECONDS / AUDIO_SAMPLES_PER_BUFFER + 1;
/// A healthy run has at least this many closed one-second fragments.
const MIN_SEGMENTS: usize = 6;

/// Run the whole self-test and always return a report. Blocking; call it from a
/// worker thread, not the interface thread.
pub fn run() -> SelfTestReport {
    let mut report = SelfTestReport::new();

    match run_inner(&mut report) {
        Ok(()) => {}
        Err(error) => {
            if report.error.is_none() {
                report.error = Some(error.clone());
            }
            report.step("Self-test", false, error);
        }
    }

    if !report.ok && report.error.is_none() {
        report.error = Some(
            "the test clip was saved but did not have the expected shape: a 5-7 second MP4 with two audio tracks and a thumbnail"
                .into(),
        );
    }

    report
}

fn run_inner(report: &mut SelfTestReport) -> Result<(), String> {
    check_tool(report, "ffmpeg", "FFmpeg")?;
    check_tool(report, "ffprobe", "FFprobe")?;

    gst::init().map_err(|error| format!("could not initialise GStreamer: {error}"))?;
    report.step("GStreamer", true, "GStreamer runtime initialised");

    // A previous run's clip is no longer useful; keep the cache from growing.
    let selftest_root = super::capture::cache_dir().join("selftest");
    let _ = std::fs::remove_dir_all(&selftest_root);
    let root = selftest_root.join(format!(
        "{}-{}",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        &uuid::Uuid::new_v4().to_string()[..8]
    ));
    let segments_dir = root.join("segments");
    let work_dir = root.join("work");
    std::fs::create_dir_all(&segments_dir)
        .map_err(|error| format!("could not create the segment folder: {error}"))?;
    std::fs::create_dir_all(&work_dir)
        .map_err(|error| format!("could not create the work folder: {error}"))?;

    let outcome = run_steps(&root, &segments_dir, &work_dir, report);

    // Keep the finished clip and thumbnail as evidence; the intermediates go.
    let _ = std::fs::remove_dir_all(&segments_dir);
    let _ = std::fs::remove_dir_all(&work_dir);

    outcome
}

fn run_steps(
    root: &Path,
    segments_dir: &Path,
    work_dir: &Path,
    report: &mut SelfTestReport,
) -> Result<(), String> {
    let ring = SegmentRing::new(segments_dir);
    ring.prepare()
        .map_err(|error| format!("could not prepare the segment folder: {error}"))?;

    record_test_segments(segments_dir, report)?;

    let latest = ring.latest_index().unwrap_or(0);
    let parts = ring.tail_up_to(CLIP_SECONDS, latest);
    if parts.is_empty() {
        return Err("the segment ring is empty after recording".into());
    }

    let out = root.join("clip.mp4");
    let thumbnail = root.join("thumbnail.jpg");

    // The real save path: concat the fragments, remux to MP4 keeping every
    // audio stream (the remux adds a mixed track in front of the two originals)
    // and write the thumbnail. This is the same function a real clip uses.
    let probe = clip::assemble(&parts, work_dir, &out, &thumbnail, CLIP_MS, false)
        .map_err(|error| format!("could not assemble the test clip: {error}"))?;

    let file_ok = out.exists() && probe.size_bytes > 0;
    report.step(
        "MP4",
        file_ok,
        format!(
            "{} ({} bytes, {}x{}, {} ms)",
            out.display(),
            probe.size_bytes,
            probe.width,
            probe.height,
            probe.duration_ms
        ),
    );
    if !file_ok {
        return Err(format!("the test clip was not written to {}", out.display()));
    }

    let duration_ok = duration_ok(probe.duration_ms);
    report.step(
        "Duration",
        duration_ok,
        format!(
            "{} ms{}",
            probe.duration_ms,
            if duration_ok {
                String::new()
            } else {
                " (expected 5000-7000 ms)".into()
            }
        ),
    );

    let audio_ok = audio_ok(probe.audio_streams);
    report.step(
        "Audio tracks",
        audio_ok,
        format!(
            "{} audio stream{}{}",
            probe.audio_streams,
            if probe.audio_streams == 1 { "" } else { "s" },
            if audio_ok {
                " (mixed, desktop tone, microphone tone)"
            } else {
                " (expected the desktop and microphone tracks)"
            }
        ),
    );

    let thumbnail_ok = std::fs::metadata(&thumbnail)
        .map(|metadata| metadata.len() > 0)
        .unwrap_or(false);
    report.step("Thumbnail", thumbnail_ok, thumbnail.display().to_string());

    if thumbnail_ok {
        report.artifacts.push(thumbnail.to_string_lossy().to_string());
    }
    report.artifacts.insert(0, out.to_string_lossy().to_string());

    Ok(())
}

/// Record the test pattern and both tones through the encoder into one-second
/// MPEG-TS fragments, and wait until splitmuxsink has closed the last one.
fn record_test_segments(segments_dir: &Path, report: &mut SelfTestReport) -> Result<(), String> {
    let pipeline = build_test_pipeline(segments_dir)?;
    let bus = pipeline
        .bus()
        .ok_or_else(|| "the test pipeline has no message bus".to_string())?;

    let starting = pipeline.set_state(gst::State::Playing);
    let (state_result, current, _pending) = pipeline.state(gst::ClockTime::from_seconds(20));
    if starting.is_err() || state_result.is_err() || current != gst::State::Playing {
        stop_pipeline(&pipeline, false);
        return Err(format!(
            "the test pipeline did not reach PLAYING (state {current:?}): {}",
            state_result
                .err()
                .map(|error| error.to_string())
                .or_else(|| starting.err().map(|error| error.to_string()))
                .unwrap_or_default()
        ));
    }

    // The sources are rate-limited by num-buffers, not by the clock: the
    // pipeline ends with EOS once the video and both tones have been produced.
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut failure = None;
    let mut reached_eos = false;
    while Instant::now() < deadline {
        let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
            continue;
        };
        match message.view() {
            gst::MessageView::Eos(_) => {
                reached_eos = true;
                break;
            }
            gst::MessageView::Error(error) => {
                failure = Some(format!(
                    "{} ({})",
                    error.error(),
                    error.debug().unwrap_or_else(|| "no details".into())
                ));
                break;
            }
            _ => {}
        }
    }
    stop_pipeline(&pipeline, !reached_eos);

    if let Some(failure) = failure {
        report.step("Test signal", false, failure.clone());
        return Err(format!("the test encoder failed: {failure}"));
    }
    if !reached_eos {
        report.step(
            "Test signal",
            false,
            "the test pipeline did not finish within 40 seconds".to_string(),
        );
        return Err("the test pipeline timed out before writing the clip".into());
    }

    let ring = SegmentRing::new(segments_dir);
    let segments = ring.count();
    let segments_ok = segments >= MIN_SEGMENTS;
    report.step(
        "Test signal",
        true,
        format!(
            "x264 encoded a {WIDTH}x{HEIGHT} test pattern with two tone tracks"
        ),
    );
    report.step(
        "Segments",
        segments_ok,
        format!(
            "{segments} one-second MPEG-TS fragment{}{}",
            if segments == 1 { "" } else { "s" },
            if segments_ok {
                " written".to_string()
            } else {
                format!(" written (expected at least {MIN_SEGMENTS})")
            }
        ),
    );
    if !segments_ok {
        return Err(format!(
            "only {segments} segments were written (expected at least {MIN_SEGMENTS})"
        ));
    }

    Ok(())
}

/// Build the same graph the live pipeline builds, with test sources instead of
/// portal ones: test pattern -> x264 -> h264parse -> queue -> splitmuxsink
/// video pad, and each tone -> volume/convert/resample/AAC -> queue -> audio
/// pad. `splitmuxsink` writes the one-second fragments the ring expects.
fn build_test_pipeline(segments_dir: &Path) -> Result<gst::Pipeline, String> {
    let pipeline = gst::Pipeline::new();

    let sink = element("splitmuxsink")?;
    // splitmuxsink expands the location printf-style, so a literal `%` in the
    // cache path has to be escaped - but the `%05u` in the file name must stay
    // a format directive.
    let directory = segments_dir.to_string_lossy().replace('%', "%%");
    sink.set_property("location", format!("{directory}/{SEGMENT_PATTERN}"));
    sink.set_property("max-size-time", 1_000_000_000u64);
    sink.set_property("start-index", 0i32);
    sink.set_property("muxer", &element("mpegtsmux")?);

    pipeline
        .add_many(std::iter::once(&sink))
        .map_err(|error| format!("could not build the test pipeline: {error}"))?;

    // --- video -----------------------------------------------------------
    let source = element("videotestsrc")?;
    source.set_property("is-live", false);
    source.set_property_from_str("pattern", "smpte");
    source.set_property("num-buffers", FPS as i32 * SECONDS);
    // videotestsrc has no width/height properties: the capsfilter below picks
    // the output size and videoconvert negotiates it with the source.

    let convert = element("videoconvert")?;
    let caps = capsfilter(
        gst::Caps::builder("video/x-raw")
            .field("format", "I420")
            .field("width", WIDTH)
            .field("height", HEIGHT)
            .field("framerate", gst::Fraction::new(FPS as i32, 1))
            .build(),
    )?;

    let encoder = element("x264enc")?;
    encoder.set_property("bitrate", 8_000u32);
    encoder.set_property("key-int-max", FPS);
    encoder.set_property("bframes", 0u32);
    encoder.set_property_from_str("tune", "zerolatency");
    encoder.set_property_from_str("speed-preset", "veryfast");

    let parse = element("h264parse")?;
    parse.set_property("config-interval", -1i32);
    let queue = element("queue")?;

    let video_chain = [&source, &convert, &caps, &encoder, &parse, &queue];
    pipeline
        .add_many(video_chain)
        .map_err(|error| format!("could not build the video chain: {error}"))?;
    gst::Element::link_many(video_chain)
        .map_err(|error| format!("could not link the video chain: {error}"))?;
    link_to_sink(&sink, "video", &queue)?;

    // --- two tone tracks -------------------------------------------------
    for (index, frequency) in [DESKTOP_TONE_HZ, MIC_TONE_HZ].into_iter().enumerate() {
        let chain = tone_chain(frequency)?;
        pipeline
            .add_many(chain.iter())
            .map_err(|error| format!("could not build tone track {index}: {error}"))?;
        gst::Element::link_many(chain.iter())
            .map_err(|error| format!("could not link tone track {index}: {error}"))?;
        let queue = chain
            .last()
            .ok_or_else(|| "the tone chain is empty".to_string())?;
        link_to_sink(&sink, &format!("audio_{index}"), queue)?;
    }

    Ok(pipeline)
}

fn tone_chain(frequency: f64) -> Result<Vec<gst::Element>, String> {
    let source = element("audiotestsrc")?;
    source.set_property("is-live", false);
    source.set_property_from_str("wave", "sine");
    source.set_property("freq", frequency);
    source.set_property("samplesperbuffer", AUDIO_SAMPLES_PER_BUFFER);
    source.set_property("num-buffers", AUDIO_BUFFERS);

    let volume = element("volume")?;
    volume.set_property("volume", 0.8f64);
    let convert = element("audioconvert")?;
    let resample = element("audioresample")?;
    let caps = capsfilter(
        gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("rate", AUDIO_RATE)
            .field("channels", 2i32)
            .build(),
    )?;
    let encoder = element("avenc_aac")?;
    encoder.set_property("bitrate", 192_000i32);
    let queue = element("queue")?;

    Ok(vec![source, volume, convert, resample, caps, encoder, queue])
}

fn element(factory: &str) -> Result<gst::Element, String> {
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|error| format!("the GStreamer element `{factory}` is not available: {error}"))
}

fn capsfilter(caps: gst::Caps) -> Result<gst::Element, String> {
    let filter = element("capsfilter")?;
    filter.set_property("caps", &caps);
    Ok(filter)
}

fn link_to_sink(
    sink: &gst::Element,
    pad_name: &str,
    from: &gst::Element,
) -> Result<(), String> {
    let pad = sink
        .request_pad_simple(pad_name)
        .ok_or_else(|| format!("splitmuxsink has no {pad_name} pad"))?;
    from.static_pad("src")
        .ok_or_else(|| format!("{pad_name} queue has no source pad"))?
        .link(&pad)
        .map(|_| ())
        .map_err(|error| format!("could not link {pad_name}: {error:?}"))
}

/// EOS first, so splitmuxsink finalises the fragment and every streaming thread
/// drains. Going straight to NULL on a live pipeline can block. `wait_for_eos`
/// is false when the bus already delivered EOS, so the test does not spend
/// another three seconds waiting for a message that has been consumed.
fn stop_pipeline(pipeline: &gst::Pipeline, wait_for_eos: bool) {
    if wait_for_eos {
        let _ = pipeline.send_event(gst::event::Eos::new());
        if let Some(bus) = pipeline.bus() {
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
    }
    let _ = pipeline.set_state(gst::State::Null);
    let _ = pipeline.state(gst::ClockTime::from_seconds(5));
}

fn check_tool(
    report: &mut SelfTestReport,
    program: &str,
    label: &str,
) -> Result<(), String> {
    let output = std::process::Command::new(program)
        .arg("-version")
        .output()
        .ok()
        .filter(|output| output.status.success());
    let Some(output) = output else {
        report.step(label, false, format!("{program} is not installed or not in PATH"));
        return Err(format!(
            "{program} is not installed or not in PATH; the self-test needs it to build the clip"
        ));
    };
    let first = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    report.step(
        label,
        true,
        if first.is_empty() {
            format!("{program} available")
        } else {
            first
        },
    );
    Ok(())
}

/// A clip of 5-7 seconds is the expected selftest length: 6 seconds requested,
/// with container rounding at either end.
fn duration_ok(duration_ms: u64) -> bool {
    (5_000..=7_000).contains(&duration_ms)
}

/// Both tone tracks must survive the remux. `clip::assemble` also adds a mixed
/// track in front, so a healthy result is normally three audio streams.
fn audio_ok(audio_streams: usize) -> bool {
    audio_streams >= 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_report_passes_until_a_step_fails() {
        let mut report = SelfTestReport::new();
        assert!(report.ok);
        assert!(report.steps.is_empty());
        assert!(report.artifacts.is_empty());
        assert_eq!(report.error, None);

        report.step("GStreamer", true, "initialised");
        assert!(report.ok);
        assert_eq!(report.steps.len(), 1);
        assert_eq!(report.steps[0].name, "GStreamer");
        assert!(report.steps[0].ok);
        assert_eq!(report.steps[0].detail, "initialised");

        report.step("Audio tracks", false, "1 audio stream");
        assert!(!report.ok);
        assert_eq!(report.steps.len(), 2);
        assert!(!report.steps[1].ok);
    }

    #[test]
    fn the_expected_clip_shape_is_five_to_seven_seconds() {
        assert!(!duration_ok(4_999));
        assert!(duration_ok(5_000));
        assert!(duration_ok(6_000));
        assert!(duration_ok(7_000));
        assert!(!duration_ok(7_001));
    }

    #[test]
    fn both_audio_tracks_must_be_present() {
        assert!(!audio_ok(0));
        assert!(!audio_ok(1));
        assert!(audio_ok(2));
        // The remux puts a mixed track in front of the two originals.
        assert!(audio_ok(3));
    }

    #[test]
    fn the_audio_tone_tracks_last_at_least_as_long_as_the_video() {
        let audio_seconds = (AUDIO_BUFFERS as f64 * AUDIO_SAMPLES_PER_BUFFER as f64)
            / AUDIO_RATE as f64;
        assert!(
            audio_seconds >= SECONDS as f64,
            "audio runs {audio_seconds:.3}s but the video lasts {SECONDS}s"
        );
    }

    /// Runs the real GStreamer + ffmpeg chain. Skipped (not failed) where the
    /// tools are missing, e.g. a machine without x264 or ffmpeg.
    #[test]
    fn the_headless_selftest_produces_a_two_track_clip() {
        if let Some(missing) = missing_prerequisite() {
            eprintln!("skipping the self-test: {missing} is not available");
            return;
        }

        let report = run();
        assert!(report.ok, "the self-test reported a failure: {report:#?}");
        assert!(
            report.error.is_none(),
            "a passing report should have no error: {:?}",
            report.error
        );
        assert_eq!(report.artifacts.len(), 2, "expected the clip and thumbnail");

        let clip = Path::new(&report.artifacts[0]);
        let thumbnail = Path::new(&report.artifacts[1]);
        assert!(clip.extension().is_some_and(|extension| extension == "mp4"));
        assert!(
            std::fs::metadata(clip).map(|meta| meta.len() > 0).unwrap_or(false),
            "the clip is missing or empty: {}",
            clip.display()
        );
        assert!(
            std::fs::metadata(thumbnail)
                .map(|meta| meta.len() > 0)
                .unwrap_or(false),
            "the thumbnail is missing or empty: {}",
            thumbnail.display()
        );

        // The report must name the shape that was verified.
        assert!(report.steps.iter().any(|step| step.name == "Duration" && step.ok));
        assert!(report.steps.iter().any(|step| step.name == "Audio tracks" && step.ok));
    }

    fn missing_prerequisite() -> Option<String> {
        for program in ["ffmpeg", "ffprobe"] {
            let available = std::process::Command::new(program)
                .arg("-version")
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false);
            if !available {
                return Some(program.to_string());
            }
        }
        let _ = gst::init();
        for factory in [
            "videotestsrc",
            "videoconvert",
            "capsfilter",
            "x264enc",
            "h264parse",
            "queue",
            "audiotestsrc",
            "volume",
            "audioconvert",
            "audioresample",
            "avenc_aac",
            "mpegtsmux",
            "splitmuxsink",
        ] {
            if gst::ElementFactory::find(factory).is_none() {
                return Some(format!("the GStreamer element {factory}"));
            }
        }
        None
    }
}
