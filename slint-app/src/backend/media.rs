//! Everything the library and player screens need from media files.
//!
//! Slint has no video surface of its own, so a clip is decoded by a GStreamer
//! `playbin` here: the video branch ends in an `appsink` that hands raw RGBA
//! frames back to the interface, which draws them in the player window. Audio
//! goes to the normal sink. `ffmpeg` and `ffprobe` keep doing what they did in
//! the Tauri app (probe, thumbnail, copy).

#![allow(dead_code)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use serde_json::Value;

use super::{BackendError, Result};

/// The longest edge of a preview frame handed to the interface.
const PREVIEW_MAX: i32 = 960;
/// Frames are pushed to the UI at most this often; 30 fps is plenty for a
/// preview and keeps the copies between GStreamer and Slint small.
const PREVIEW_INTERVAL: Duration = Duration::from_millis(33);

// ---------------------------------------------------------------------------
// ffmpeg / ffprobe
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MediaProbe {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub audio_streams: usize,
    pub size_bytes: u64,
}

pub fn ffmpeg_available() -> bool {
    binary_available("ffmpeg")
}

pub fn ffprobe_available() -> bool {
    binary_available("ffprobe")
}

fn binary_available(program: &str) -> bool {
    Command::new(program)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Run a media tool and return its standard output. On failure the last lines
/// of standard error are included, which is where ffmpeg explains itself.
pub fn run(program: &str, args: &[&std::ffi::OsStr]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| BackendError::Message(format!("could not run {program}: {error}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(8).collect();
        let tail = tail.into_iter().rev().collect::<Vec<_>>().join(" | ");
        return Err(BackendError::Message(format!(
            "{program} exited with {}: {tail}",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Probe duration, dimensions, audio track count and size of a media file.
pub fn probe(path: &Path) -> Result<MediaProbe> {
    let raw = run(
        "ffprobe",
        &[
            "-v".as_ref(),
            "error".as_ref(),
            "-print_format".as_ref(),
            "json".as_ref(),
            "-show_format".as_ref(),
            "-show_streams".as_ref(),
            path.as_os_str(),
        ],
    )?;

    let json: Value = serde_json::from_str(&raw)
        .map_err(|error| BackendError::Message(format!("could not read ffprobe output: {error}")))?;
    let duration = json
        .pointer("/format/duration")
        .and_then(Value::as_str)
        .and_then(|seconds| seconds.parse::<f64>().ok())
        .unwrap_or(0.0);
    let size_bytes = json
        .pointer("/format/size")
        .and_then(Value::as_str)
        .and_then(|bytes| bytes.parse::<u64>().ok())
        .or_else(|| std::fs::metadata(path).ok().map(|meta| meta.len()))
        .unwrap_or(0);

    let mut width = 0;
    let mut height = 0;
    let mut audio_streams = 0;
    if let Some(streams) = json.get("streams").and_then(Value::as_array) {
        for stream in streams {
            match stream.get("codec_type").and_then(Value::as_str) {
                Some("video") if width == 0 => {
                    width = stream.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
                    height = stream.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
                }
                Some("audio") => audio_streams += 1,
                _ => {}
            }
        }
    }

    Ok(MediaProbe {
        duration_ms: (duration * 1000.0).round() as u64,
        width,
        height,
        audio_streams,
        size_bytes,
    })
}

/// Extract a single JPEG frame at `at_ms`, scaled to `width` px (keeps aspect).
pub fn thumbnail(video: &Path, out: &Path, at_ms: u64, width: u32) -> Result<()> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| BackendError::Message(format!("could not create {}: {error}", parent.display())))?;
    }
    let seconds = format!("{:.3}", at_ms as f64 / 1000.0);
    let scale = format!("scale={width}:-2");
    run(
        "ffmpeg",
        &[
            "-y".as_ref(),
            "-ss".as_ref(),
            seconds.as_ref(),
            "-i".as_ref(),
            video.as_os_str(),
            "-frames:v".as_ref(),
            "1".as_ref(),
            "-vf".as_ref(),
            scale.as_ref(),
            "-q:v".as_ref(),
            "3".as_ref(),
            out.as_os_str(),
        ],
    )?;
    Ok(())
}

/// Copy a finished clip somewhere else, keeping every stream intact.
pub fn copy_clip(input: &Path, out: &Path) -> Result<()> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| BackendError::Message(format!("could not create {}: {error}", parent.display())))?;
    }
    std::fs::copy(input, out).map(|_| ()).map_err(|error| {
        BackendError::Message(format!(
            "could not copy {} to {}: {error}",
            input.display(),
            out.display()
        ))
    })
}

pub fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Player
// ---------------------------------------------------------------------------

/// A decoded preview frame, ready to be turned into a Slint image.
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    /// RGBA, `width * height * 4` bytes.
    pub data: Vec<u8>,
}

static PLAYER_SEQ: AtomicU64 = AtomicU64::new(0);

/// An embedded GStreamer player for one clip.
///
/// The pipeline decodes the file with `playbin`; the video branch scales each
/// frame down to at most [`PREVIEW_MAX`] pixels and drops it into an `appsink`,
/// while audio goes to the default sink. The interface polls
/// [`take_frame`](Self::take_frame) from its timer and draws the newest frame.
pub struct Player {
    pipeline: gst::Element,
    frames: Arc<Mutex<Option<RawFrame>>>,
    finished: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
}

impl Player {
    /// Start a clip in this process and let its audio play through the normal
    /// sink.
    pub fn start(path: &Path) -> Result<Self> {
        gst::init().map_err(|error| {
            BackendError::Message(format!("could not initialise GStreamer: {error}"))
        })?;

        let uri = gst::glib::filename_to_uri(path, None).map_err(|error| {
            BackendError::Message(format!(
                "could not address the clip {}: {error}",
                path.display()
            ))
        })?;

        // Scale in the pipeline rather than the interface: copying full HD
        // frames into Slint would dwarf the cost of decoding them.
        let video_sink = gst::parse::bin_from_description(
            &format!(
                "videoconvert ! videoscale ! \
                 video/x-raw,format=RGBA,width=[1,{PREVIEW_MAX}],height=[1,{PREVIEW_MAX}],\
                 pixel-aspect-ratio=1/1 ! \
                 appsink name=shmingus-video max-buffers=2 drop=true sync=true"
            ),
            true,
        )
        .map_err(|error| {
            BackendError::Message(format!("could not build the video pipeline: {error}"))
        })?;

        let pipeline = gst::ElementFactory::make("playbin")
            .property("uri", uri.as_str())
            .build()
            .map_err(|error| {
                BackendError::Message(format!("could not build the clip player: {error}"))
            })?;
        pipeline.set_property("video-sink", &video_sink);

        let appsink = video_sink
            .by_name("shmingus-video")
            .and_then(|element| element.downcast::<AppSink>().ok())
            .ok_or_else(|| {
                BackendError::Message("the video pipeline has no appsink".into())
            })?;

        let frames: Arc<Mutex<Option<RawFrame>>> = Arc::new(Mutex::new(None));
        let finished = Arc::new(AtomicBool::new(false));
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        {
            let frames = frames.clone();
            let mut last = Instant::now() - PREVIEW_INTERVAL;
            appsink.set_callbacks(
                AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = match sink.pull_sample() {
                            Ok(sample) => sample,
                            Err(_) => return Err(gst::FlowError::Eos),
                        };
                        let Some(buffer) = sample.buffer() else {
                            return Ok(gst::FlowSuccess::Ok);
                        };
                        let Some(caps) = sample.caps() else {
                            return Ok(gst::FlowSuccess::Ok);
                        };
                        let Some(structure) = caps.structure(0) else {
                            return Ok(gst::FlowSuccess::Ok);
                        };
                        let Ok(width) = structure.get::<i32>("width") else {
                            return Ok(gst::FlowSuccess::Ok);
                        };
                        let Ok(height) = structure.get::<i32>("height") else {
                            return Ok(gst::FlowSuccess::Ok);
                        };
                        if width <= 0 || height <= 0 {
                            return Ok(gst::FlowSuccess::Ok);
                        }

                        // The interface only draws a few frames a second, so
                        // there is no point copying (and allocating) the rest.
                        let now = Instant::now();
                        if now.duration_since(last) < PREVIEW_INTERVAL {
                            return Ok(gst::FlowSuccess::Ok);
                        }
                        last = now;

                        let Ok(map) = buffer.map_readable() else {
                            return Ok(gst::FlowSuccess::Ok);
                        };
                        let expected = width as usize * height as usize * 4;
                        if map.len() < expected {
                            return Ok(gst::FlowSuccess::Ok);
                        }
                        if let Ok(mut slot) = frames.lock() {
                            *slot = Some(RawFrame {
                                width: width as u32,
                                height: height as u32,
                                data: map[..expected].to_vec(),
                            });
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        }

        pipeline.set_state(gst::State::Playing).map_err(|error| {
            BackendError::Message(format!("could not start playback: {error}"))
        })?;

        Ok(Self {
            pipeline,
            frames,
            finished,
            error,
        })
    }

    /// The newest frame since the last call, if one arrived.
    pub fn take_frame(&self) -> Option<RawFrame> {
        self.frames
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    /// Turn bus messages into an error once the clip ended or failed.
    fn poll_end(&self) -> Result<()> {
        if let Some(error) = self.error.lock().ok().and_then(|error| error.clone()) {
            return Err(BackendError::Message(error));
        }

        let Some(bus) = self.pipeline.bus() else {
            return Ok(());
        };
        while let Some(message) = bus.pop() {
            match message.view() {
                gst::MessageView::Eos(..) => {
                    self.finished.store(true, Ordering::Relaxed);
                }
                gst::MessageView::Error(failure) => {
                    let debug = failure
                        .debug()
                        .map(|debug| format!(" ({debug})"))
                        .unwrap_or_default();
                    if let Ok(mut slot) = self.error.lock() {
                        *slot = Some(format!(
                            "Playback failed: {}{debug}",
                            failure.error()
                        ));
                    }
                    self.finished.store(true, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn paused(&self) -> Result<bool> {
        Ok(self.pipeline.current_state() == gst::State::Paused)
    }

    pub fn set_paused(&self, paused: bool) -> Result<()> {
        let state = if paused {
            gst::State::Paused
        } else {
            gst::State::Playing
        };
        self.pipeline
            .set_state(state)
            .map(|_| ())
            .map_err(|error| {
                BackendError::Message(format!("could not change playback state: {error}"))
            })
    }

    /// Whether the player is muted.
    pub fn muted(&self) -> bool {
        self.pipeline.property::<bool>("mute")
    }

    /// Mute or unmute the audio without touching the video pipeline.
    pub fn set_muted(&self, muted: bool) -> Result<()> {
        self.pipeline.set_property("mute", muted);
        Ok(())
    }

    /// Flip play/pause and return whether playback is now paused.
    pub fn toggle_pause(&self) -> Result<bool> {
        if self.finished.load(Ordering::Relaxed) {
            self.finished.store(false, Ordering::Relaxed);
            self.seek(0.0)?;
            self.set_paused(false)?;
            return Ok(false);
        }
        let paused = !self.paused()?;
        self.set_paused(paused)?;
        Ok(paused)
    }

    /// Seek to an absolute position in seconds.
    pub fn seek(&self, seconds: f64) -> Result<()> {
        self.finished.store(false, Ordering::Relaxed);
        let position = gst::ClockTime::from_seconds_f64(seconds.max(0.0));
        self.pipeline
            .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, position)
            .map(|_| ())
            .map_err(|error| {
                BackendError::Message(format!("could not seek in the clip: {error}"))
            })
    }

    /// Current position in seconds, or 0 before the pipeline knows it.
    pub fn position(&self) -> Result<f64> {
        self.poll_end()?;
        Ok(self
            .pipeline
            .query_position::<gst::ClockTime>()
            .map(|position| position.seconds_f64())
            .unwrap_or(0.0))
    }

    /// Total length in seconds, or 0 before the pipeline knows it.
    pub fn duration(&self) -> Result<f64> {
        Ok(self
            .pipeline
            .query_duration::<gst::ClockTime>()
            .map(|duration| duration.seconds_f64())
            .unwrap_or(0.0))
    }

    pub fn is_playing(&self) -> Result<bool> {
        self.poll_end()?;
        Ok(self.pipeline.current_state() == gst::State::Playing)
    }

    /// Position, length and play/pause in one round of questions, for a UI
    /// timer that redraws the transport.
    pub fn state(&mut self) -> Result<PlaybackState> {
        self.poll_end()?;
        let finished = self.finished.load(Ordering::Relaxed);
        let duration = self.duration()?;
        Ok(PlaybackState {
            position: if finished { duration } else { self.position_unchecked() },
            duration,
            playing: !finished && self.pipeline.current_state() == gst::State::Playing,
        })
    }

    fn position_unchecked(&self) -> f64 {
        self.pipeline
            .query_position::<gst::ClockTime>()
            .map(|position| position.seconds_f64())
            .unwrap_or(0.0)
    }
}

/// A snapshot of the player for the window's transport.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlaybackState {
    pub position: f64,
    pub duration: f64,
    pub playing: bool,
}

/// `1:02` or `1:02:03`, for the transport labels.
pub fn format_seconds(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // Tearing the pipeline down joins the decoding threads and closes the
        // audio stream.
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_seconds_for_the_transport() {
        assert_eq!(format_seconds(0.0), "0:00");
        assert_eq!(format_seconds(65.4), "1:05");
        assert_eq!(format_seconds(3723.0), "1:02:03");
        assert_eq!(format_seconds(-4.0), "0:00");
    }

    #[test]
    fn probes_and_thumbnails_a_generated_clip() {
        if !ffmpeg_available() || !ffprobe_available() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "shmingus-media-probe-{}-{}",
            std::process::id(),
            PLAYER_SEQ.fetch_add(1, Ordering::Relaxed)        ));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        run(
            "ffmpeg",
            &[
                "-y".as_ref(),
                "-v".as_ref(),
                "error".as_ref(),
                "-f".as_ref(),
                "lavfi".as_ref(),
                "-i".as_ref(),
                "testsrc=size=320x240:rate=30".as_ref(),
                "-t".as_ref(),
                "1".as_ref(),
                video.as_os_str(),
            ],
        )
        .expect("ffmpeg can write a test clip");

        let probe = probe(&video).expect("the generated clip probes");
        assert!(probe.duration_ms >= 900, "duration {}", probe.duration_ms);
        assert_eq!((probe.width, probe.height), (320, 240));
        assert!(probe.size_bytes > 0);

        let thumbnail_path = dir.join("thumb.jpg");
        thumbnail(&video, &thumbnail_path, 500, 160).expect("a frame can be extracted");
        let thumbnail_size = std::fs::metadata(&thumbnail_path).unwrap().len();
        assert!(thumbnail_size > 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decodes_a_generated_clip_into_preview_frames() {
        if !ffmpeg_available() {
            return;
        }
        if gst::init().is_err() {
            return;
        }
        for factory in ["playbin", "videoconvert", "videoscale", "appsink"] {
            if gst::ElementFactory::find(factory).is_none() {
                return;
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "shmingus-media-play-{}-{}",
            std::process::id(),
            PLAYER_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        run(
            "ffmpeg",
            &[
                "-y".as_ref(),
                "-v".as_ref(),
                "error".as_ref(),
                "-f".as_ref(),
                "lavfi".as_ref(),
                "-i".as_ref(),
                "testsrc=size=640x360:rate=30".as_ref(),
                "-t".as_ref(),
                "1".as_ref(),
                video.as_os_str(),
            ],
        )
        .expect("ffmpeg can write a test clip");

        let player = Player::start(&video).expect("the embedded player starts");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut frame = None;
        while Instant::now() < deadline {
            if let Some(next) = player.take_frame() {
                frame = Some(next);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let frame = frame.expect("a decoded frame reaches the interface");
        assert_eq!(
            frame.data.len(),
            frame.width as usize * frame.height as usize * 4
        );
        assert!(player.duration().unwrap_or(0.0) > 0.5);

        drop(player);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
