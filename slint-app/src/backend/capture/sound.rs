//! Audible confirmation when a clip is saved.
//!
//! Desktop notifications are often suppressed while a fullscreen game has
//! focus, so the app plays a short chime itself. The WAV is the same asset the
//! Tauri build embeds; it is included here at compile time and written to the
//! cache on first use, then played on a dedicated thread so nothing blocks the
//! save.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gstreamer::prelude::*;

const CHIME: &[u8] = include_bytes!("../../../../src-tauri/resources/clip-saved.wav");

/// Play the clip-saved chime. Never blocks the caller and never fails loudly.
pub fn play_clip_saved() {
    let spawned = std::thread::Builder::new()
        .name("shmingus-slint-sound".into())
        .spawn(|| {
            if let Err(error) = play() {
                log::warn!("could not play the clip sound: {error}");
            }
        });
    if let Err(error) = spawned {
        log::warn!("could not start the sound thread: {error}");
    }
}

fn play() -> Result<(), String> {
    let path = ensure_chime()?;

    gstreamer::init().map_err(|error| format!("could not initialise GStreamer: {error}"))?;

    let uri = gstreamer::glib::filename_to_uri(&path, None)
        .map_err(|error| format!("invalid sound path: {error}"))?;

    let playbin = gstreamer::ElementFactory::make("playbin")
        .property("uri", uri.as_str())
        .build()
        .map_err(|error| format!("could not build the sound player: {error}"))?;
    playbin.set_property("volume", 0.6f64);
    playbin
        .set_state(gstreamer::State::Playing)
        .map_err(|error| format!("could not start the sound: {error}"))?;

    let bus = playbin
        .bus()
        .ok_or_else(|| "the sound player has no bus".to_string())?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let Some(message) = bus.timed_pop(gstreamer::ClockTime::from_mseconds(100)) else {
            continue;
        };
        match message.view() {
            gstreamer::MessageView::Eos(_) => break,
            gstreamer::MessageView::Error(error) => {
                let _ = playbin.set_state(gstreamer::State::Null);
                return Err(format!(
                    "sound playback failed: {} ({})",
                    error.error(),
                    error.debug().unwrap_or_else(|| "no details".into())
                ));
            }
            _ => {}
        }
    }

    let _ = playbin.set_state(gstreamer::State::Null);
    Ok(())
}

/// Write the embedded chime to the cache once (or when the asset changes).
fn ensure_chime() -> Result<PathBuf, String> {
    let dir = cache_dir().join("sounds");
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("could not create the sound folder: {error}"))?;
    let path = dir.join("clip-saved.wav");

    let current = std::fs::metadata(&path).map(|meta| meta.len()).ok();
    if current != Some(CHIME.len() as u64) {
        std::fs::write(&path, CHIME)
            .map_err(|error| format!("could not write the sound: {error}"))?;
    }
    Ok(path)
}

/// `~/.cache/shmingus-clips`, the directory the Tauri app also uses.
pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("shmingus-clips")
}

#[cfg(test)]
mod tests {
    use super::CHIME;

    #[test]
    fn the_embedded_chime_is_a_wav() {
        assert!(CHIME.len() > 1_000, "chime looks empty");
        assert_eq!(&CHIME[0..4], b"RIFF");
        assert_eq!(&CHIME[8..12], b"WAVE");
    }
}
