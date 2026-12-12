//! RNNoise microphone denoising.
//!
//! WebRTC's suppressor is built for stationary noise and lets keyboard clicks
//! through even at its highest level. RNNoise is a small recurrent network
//! trained for speech, and it removes those transients as well. The crate used
//! here is pure Rust, so the AppImage carries it with no system package.
//!
//! GStreamer has no Rust element API in this stack, so the denoiser sits in a
//! bridge: an `appsink` feeds mono 48 kHz samples to a thread, and an `appsrc`
//! hands the cleaned samples back to the pipeline. Timestamps are carried
//! through so the microphone stays in step with the desktop track.

use std::collections::VecDeque;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;



/// Samples per denoise frame (10 ms at 48 kHz).
const FRAME: usize = 480;

/// The two elements that bracket the denoising thread.
pub struct Bridge {
    pub sink: gst::Element,
    pub src: gst::Element,
}

/// Build the `appsink` and `appsrc` pair. The caller links everything before
/// the sink and everything after the source.
pub fn bridge() -> std::result::Result<Bridge, String> {
    let sink = gst::ElementFactory::make("appsink")
        .build()
        .map_err(|error| format!("appsink is unavailable: {error}"))?;
    sink.set_property("emit-signals", false);
    sink.set_property("sync", false);
    sink.set_property("max-buffers", 16u32);
    sink.set_property("drop", true);
    sink.set_property_from_str("caps", "audio/x-raw,format=F32LE,layout=interleaved,rate=48000,channels=1");

    let src = gst::ElementFactory::make("appsrc")
        .build()
        .map_err(|error| format!("appsrc is unavailable: {error}"))?;
    src.set_property("format", gst::Format::Time);
    src.set_property("is-live", true);
    src.set_property("do-timestamp", false);
    src.set_property_from_str("caps", "audio/x-raw,format=F32LE,layout=interleaved,rate=48000,channels=1");

    Ok(Bridge { sink, src })
}

/// Start the denoising thread. It ends when the pipeline stops and the sink
/// reports end of stream.
pub fn spawn(
    bridge: &Bridge,
) -> std::result::Result<std::thread::JoinHandle<()>, String> {
    let sink = bridge
        .sink
        .clone()
        .downcast::<gst_app::AppSink>()
        .map_err(|_| "the denoiser sink is not an appsink".to_string())?;
    let src = bridge
        .src
        .clone()
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| "the denoiser source is not an appsrc".to_string())?;

    std::thread::Builder::new()
        .name("shmingus-denoiser".into())
        .spawn(move || run(sink, src))
        .map_err(|error| format!("could not start the denoiser: {error}"))
}

fn run(sink: gst_app::AppSink, src: gst_app::AppSrc) {
    let mut denoise = nnnoiseless::DenoiseState::new();
    let mut pending: VecDeque<f32> = VecDeque::with_capacity(FRAME * 4);
    let mut output = [0.0f32; FRAME];
    let mut next_pts: Option<gst::ClockTime> = None;
    let mut primed = false;

    let mut idle = 0u32;
    let mut first = true;
    loop {
        let sample = match sink.pull_sample() {
            Ok(sample) => {
                idle = 0;
                sample
            }
            Err(error) => {
                // A sink that has not reached PLAYING yet reports an error;
                // give the pipeline a moment instead of ending the bridge.
                idle += 1;
                if idle > 40 {
                    log::debug!("denoiser: giving up on the sink: {error}");
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
        };
        let Some(buffer) = sample.buffer() else { continue };
        if first {
            log::debug!("denoiser: first sample");
            first = false;
        }
        let Ok(map) = buffer.map_readable() else { continue };
        for chunk in map.as_slice().chunks_exact(4) {
            pending.push_back(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        if next_pts.is_none() {
            next_pts = buffer.pts();
        }

        while pending.len() >= FRAME {
            let mut input = [0.0f32; FRAME];
            for slot in input.iter_mut() {
                // nnnoiseless works in the range of an i16 sample.
                *slot = pending.pop_front().unwrap_or(0.0) * i16::MAX as f32;
            }
            denoise.process_frame(&mut output, &input);

            // The first frame is the model warming up; drop it and keep the
            // timeline moving so the microphone does not drift.
            if !primed {
                primed = true;
                next_pts = next_pts.map(|pts| pts + gst::ClockTime::from_mseconds(10));
                continue;
            }

            let mut bytes = Vec::with_capacity(FRAME * 4);
            for value in output.iter() {
                bytes.extend_from_slice(&(value / i16::MAX as f32).to_le_bytes());
            }
            let mut out = gst::Buffer::from_slice(bytes);
            if let Some(pts) = next_pts {
                if let Some(buffer) = out.get_mut() {
                    buffer.set_pts(pts);
                }
            }
            if src.push_buffer(out).is_err() {
                return;
            }
            next_pts = next_pts.map(|pts| pts + gst::ClockTime::from_mseconds(10));
        }
    }

    let _ = src.end_of_stream();
}
