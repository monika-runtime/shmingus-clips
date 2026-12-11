//! Thin, synchronous wrappers around the `ffmpeg` / `ffprobe` binaries.
//!
//! These block, so the engine calls them from `tokio::task::spawn_blocking`.

use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone)]
pub struct MediaProbe {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub audio_streams: usize,
    pub size_bytes: u64,
}

#[cfg(test)]
pub fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

pub fn run(program: &str, args: &[&OsStr]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("could not run {program}: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr
            .lines()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(format!("{program} exited with {}: {tail}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Probe duration, dimensions, audio track count and size of a media file.
pub fn probe(path: &Path) -> Result<MediaProbe, String> {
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

    let json: serde_json::Value =
        serde_json::from_str(&raw).map_err(|error| format!("could not parse ffprobe: {error}"))?;
    let duration = json
        .pointer("/format/duration")
        .and_then(|value| value.as_str())
        .and_then(|text| text.parse::<f64>().ok())
        .unwrap_or(0.0);
    let size_bytes = json
        .pointer("/format/size")
        .and_then(|value| value.as_str())
        .and_then(|text| text.parse::<u64>().ok())
        .or_else(|| std::fs::metadata(path).ok().map(|meta| meta.len()))
        .unwrap_or(0);

    let mut width = 0;
    let mut height = 0;
    let mut audio_streams = 0;
    if let Some(streams) = json.get("streams").and_then(|value| value.as_array()) {
        for stream in streams {
            match stream.get("codec_type").and_then(|value| value.as_str()) {
                Some("video") if width == 0 => {
                    width = stream.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                    height = stream
                        .get("height")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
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
pub fn thumbnail(video: &Path, out: &Path, at_ms: u64, width: u32) -> Result<(), String> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create the thumbnail folder: {error}"))?;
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

/// Remux a TS/MP4 file into an MP4, copying every stream (all audio tracks).
/// `duration_ms == 0` means "to the end".
pub fn remux_mp4(
    input: &Path,
    out: &Path,
    start_ms: u64,
    duration_ms: u64,
) -> Result<(), String> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create the clip folder: {error}"))?;
    }

    let start = format!("{:.3}", start_ms as f64 / 1000.0);
    let duration = format!("{:.3}", duration_ms as f64 / 1000.0);

    let mut args: Vec<&OsStr> = vec!["-y".as_ref(), "-ss".as_ref(), start.as_ref()];
    if duration_ms > 0 {
        args.push("-t".as_ref());
        args.push(duration.as_ref());
    }
    args.extend_from_slice(&[
        "-i".as_ref(),
        input.as_os_str(),
        "-map".as_ref(),
        "0".as_ref(),
        "-c".as_ref(),
        "copy".as_ref(),
        "-movflags".as_ref(),
        "+faststart".as_ref(),
        "-avoid_negative_ts".as_ref(),
        "make_zero".as_ref(),
        out.as_os_str(),
    ]);

    run("ffmpeg", &args)?;
    Ok(())
}

/// Remux an assembled clip and put a desktop + microphone mix first, so
/// ordinary players (which only play the first audio track) hear both. The
/// isolated tracks follow it for editing.
pub fn remux_clip_mp4(
    input: &Path,
    out: &Path,
    start_ms: u64,
    duration_ms: u64,
    audio_streams: usize,
    auto_gain: bool,
) -> Result<(), String> {
    if audio_streams != 2 {
        return remux_mp4(input, out, start_ms, duration_ms);
    }
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create the clip folder: {error}"))?;
    }

    let start = format!("{:.3}", start_ms as f64 / 1000.0);
    let duration = format!("{:.3}", duration_ms as f64 / 1000.0);

    let gain_db = if auto_gain { auto_gain_db(input) } else { 0.0 };
    let filter = if gain_db > 0.05 {
        format!(
            "[0:a:1]volume={gain_db:.1}dB[mic];\
             [0:a:0][mic]amix=inputs=2:duration=longest:normalize=0,\
             alimiter=limit=0.95:level=false[mix]"
        )
    } else {
        "[0:a:0][0:a:1]amix=inputs=2:duration=longest:normalize=0,\
         alimiter=limit=0.95:level=false[mix]"
            .to_string()
    };

    let mut args: Vec<&OsStr> = vec!["-y".as_ref(), "-ss".as_ref(), start.as_ref()];
    if duration_ms > 0 {
        args.push("-t".as_ref());
        args.push(duration.as_ref());
    }
    args.extend_from_slice(&[
        "-i".as_ref(),
        input.as_os_str(),
        "-filter_complex".as_ref(),
        filter.as_ref(),
        "-map".as_ref(),
        "0:v:0".as_ref(),
        "-map".as_ref(),
        "[mix]".as_ref(),
        "-map".as_ref(),
        "0:a:0".as_ref(),
        "-map".as_ref(),
        "0:a:1".as_ref(),
        "-c:v".as_ref(),
        "copy".as_ref(),
        "-c:a:0".as_ref(),
        "aac".as_ref(),
        "-b:a:0".as_ref(),
        "192k".as_ref(),
        "-c:a:1".as_ref(),
        "copy".as_ref(),
        "-c:a:2".as_ref(),
        "copy".as_ref(),
        "-metadata:s:a:0".as_ref(),
        "handler_name=Mixed audio".as_ref(),
        "-metadata:s:a:1".as_ref(),
        "handler_name=Desktop audio".as_ref(),
        "-metadata:s:a:2".as_ref(),
        "handler_name=Microphone".as_ref(),
        "-movflags".as_ref(),
        "+faststart".as_ref(),
        "-avoid_negative_ts".as_ref(),
        "make_zero".as_ref(),
        out.as_os_str(),
    ]);

    run("ffmpeg", &args)?;
    Ok(())
}

/// How much to lift the microphone in the mix, in dB. Zero when either track
/// cannot be measured or the mic is effectively silent.
fn auto_gain_db(input: &Path) -> f32 {
    const SILENT_DB: f32 = -55.0;
    const MAX_GAIN_DB: f32 = 12.0;

    let (Some(desktop), Some(mic)) = (mean_volume_db(input, 0), mean_volume_db(input, 1)) else {
        return 0.0;
    };
    if mic < SILENT_DB {
        return 0.0;
    }
    let gain = (desktop - mic).clamp(0.0, MAX_GAIN_DB);
    if gain >= 0.5 {
        log::info!("microphone auto gain: {desktop:.1} dB desktop, {mic:.1} dB mic, boosting {gain:.1} dB");
    }
    gain
}

fn mean_volume_db(input: &Path, track: usize) -> Option<f32> {
    let map = format!("0:a:{track}");
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostats", "-i"])
        .arg(input)
        .args(["-map", &map, "-af", "volumedetect", "-f", "null", "-"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stderr);
    text.lines()
        .find_map(|line| line.split("mean_volume:").nth(1))
        .and_then(|value| value.trim().strip_suffix(" dB"))
        .and_then(|value| value.trim().parse::<f32>().ok())
}

pub fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}
