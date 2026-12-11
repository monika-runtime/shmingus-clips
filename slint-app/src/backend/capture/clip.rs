//! Turning buffered segments into a finished MP4 clip: split-now, concat the
//! last N seconds, remux to MP4 keeping separate audio tracks, thumbnail,
//! library index entry and notification.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::backend::capture::config::CaptureSettings;
use crate::backend::capture::media::{self, MediaProbe};
use crate::backend::settings::config_dir;

use super::pipeline::RunningPipeline;
use super::ring::SegmentRing;

pub struct SavedClip {
    pub id: String,
    pub title: String,
    pub game: Option<String>,
    pub path: String,
    pub thumbnail: Option<String>,
    pub created_at: String,
    pub duration_ms: u64,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
}

/// Build the clip file for the buffered segments: split the live fragment
/// open, wait until it is closed, concat everything, remux (keeping all audio
/// tracks), generate a thumbnail and register the result in the library index.
pub async fn save(
    pipeline: &RunningPipeline,
    ring: &SegmentRing,
    settings: &CaptureSettings,
    game: Option<String>,
) -> Result<SavedClip, String> {
    let last_index = ring
        .latest_index()
        .ok_or_else(|| "the replay buffer has no footage yet".to_string())?;

    pipeline.split_now()?;
    let split = wait_for_new_segment(ring, last_index, Duration::from_millis(2500)).await;
    if !split {
        log::warn!("splitmuxsink did not open a new fragment in time; saving what is closed");
    }
    // Give the sink a moment to finish writing the fragment it just closed.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let parts = ring.tail_up_to(settings.buffer_seconds, last_index);
    if parts.is_empty() {
        return Err("the replay buffer is empty".into());
    }

    // Name it after the game (or the desktop) so two clips saved minutes apart
    // are distinguishable in the library.
    let source = game.as_deref().unwrap_or("Desktop");
    let title = format!("{source} clip");

    let dest_dir = PathBuf::from(&settings.save_dir).join(sanitize_component(
        game.as_deref().unwrap_or("General"),
    ));
    std::fs::create_dir_all(&dest_dir)
        .map_err(|error| format!("could not create the clip folder: {error}"))?;

    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let slug = slugify(&title);
    let mut out_path = dest_dir.join(format!("{slug}-{stamp}.mp4"));
    if out_path.exists() {
        out_path = dest_dir.join(format!(
            "{slug}-{stamp}-{}.mp4",
            &uuid::Uuid::new_v4().to_string()[..8]
        ));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let thumbnail = super::sound::cache_dir()
        .join("thumbnails")
        .join(format!("{id}.jpg"));
    let work_dir = super::sound::cache_dir()
        .join("clips")
        .join(uuid::Uuid::new_v4().to_string());

    let requested_ms = settings.buffer_seconds as u64 * 1000;
    let probe = {
        let parts = parts.clone();
        let work_dir = work_dir.clone();
        let out_path = out_path.clone();
        let thumbnail = thumbnail.clone();
        let auto_gain = settings.audio.mic_auto_gain;
        tokio::task::spawn_blocking(move || {
            assemble(
                &parts,
                &work_dir,
                &out_path,
                &thumbnail,
                requested_ms,
                auto_gain,
            )
        })
        .await
        .map_err(|error| format!("clip render task failed: {error}"))??
    };

    let clip = SavedClip {
        id,
        title,
        game: game.clone(),
        path: out_path.to_string_lossy().to_string(),
        thumbnail: Some(thumbnail.to_string_lossy().to_string()),
        created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        duration_ms: probe.duration_ms,
        size_bytes: probe.size_bytes,
        width: probe.width,
        height: probe.height,
    };

    upsert_library(&clip).map_err(|error| format!("could not update the library: {error}"))?;

    if settings.notify_on_clip {
        notify(&clip);
    }
    // The chime is played once when the save starts (engine side), so the
    // hotkey confirms instantly and only once.

    Ok(clip)
}

/// Concat `parts` into a single TS, remux it to `out_mp4` and write a JPEG
/// thumbnail.
pub fn assemble(
    parts: &[PathBuf],
    work_dir: &Path,
    out_mp4: &Path,
    thumbnail: &Path,
    requested_ms: u64,
    auto_gain: bool,
) -> Result<MediaProbe, String> {
    if parts.is_empty() {
        return Err("there are no segments to save".into());
    }
    std::fs::create_dir_all(work_dir)
        .map_err(|error| format!("could not create the work folder: {error}"))?;
    if let Some(parent) = out_mp4.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create the clip folder: {error}"))?;
    }

    let result = (|| {
        let concat_path = work_dir.join("concat.ts");
        concat_all(parts, &concat_path)?;

        let joined = media::probe(&concat_path)?;
        if joined.duration_ms == 0 {
            return Err("the concatenated buffer has no duration".to_string());
        }
        let duration_ms = if requested_ms == 0 {
            joined.duration_ms
        } else {
            requested_ms.min(joined.duration_ms)
        };
        media::remux_clip_mp4(
            &concat_path,
            out_mp4,
            0,
            duration_ms,
            joined.audio_streams,
            auto_gain,
        )?;
        let _ = std::fs::remove_file(&concat_path);

        let probe = media::probe(out_mp4)?;
        let frame_at = 500.min(probe.duration_ms / 2);
        media::thumbnail(out_mp4, thumbnail, frame_at, 640)?;
        Ok(probe)
    })();

    let _ = std::fs::remove_dir_all(work_dir);
    if result.is_err() {
        // Never leave a half-written clip behind.
        let _ = std::fs::remove_file(out_mp4);
    }
    result
}

/// ffmpeg's default stream selection keeps only one audio stream, which would
/// silently drop the microphone track. `-map 0` keeps every stream.
fn concat_all(parts: &[PathBuf], out: &Path) -> Result<(), String> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create the concat folder: {error}"))?;
    }
    let list_path = out.with_extension("concat.txt");
    let mut list = String::new();
    for part in parts {
        let display = part.to_string_lossy().replace('\'', "'\\''");
        list.push_str(&format!("file '{display}'\n"));
    }
    std::fs::write(&list_path, list)
        .map_err(|error| format!("could not write the concat list: {error}"))?;

    let result = media::run(
        "ffmpeg",
        &[
            "-y".as_ref(),
            "-f".as_ref(),
            "concat".as_ref(),
            "-safe".as_ref(),
            "0".as_ref(),
            "-i".as_ref(),
            list_path.as_os_str(),
            "-map".as_ref(),
            "0".as_ref(),
            "-c".as_ref(),
            "copy".as_ref(),
            out.as_os_str(),
        ],
    );
    let _ = std::fs::remove_file(&list_path);
    result.map(|_| ())
}

/// Poll until splitmuxsink has opened a fragment after `previous`. Returns
/// false on timeout (the caller then saves the fragments that are closed).
pub async fn wait_for_new_segment(ring: &SegmentRing, previous: u32, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if ring
            .latest_index()
            .map(|index| index > previous)
            .unwrap_or(false)
        {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Add or replace the clip in `library.json`, keeping every other entry and
/// other fields intact. The library screen reads the same file.
fn upsert_library(clip: &SavedClip) -> std::io::Result<()> {
    upsert_library_at(&config_dir().join("library.json"), clip)
}

fn upsert_library_at(path: &Path, clip: &SavedClip) -> std::io::Result<()> {
    let mut entries: Vec<Value> = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| match value {
            Value::Array(entries) => Some(entries),
            _ => None,
        })
        .unwrap_or_default();

    let entry = json!({
        "id": clip.id,
        "title": clip.title,
        "game": clip.game,
        "path": clip.path,
        "thumbnail": clip.thumbnail,
        "createdAt": clip.created_at,
        "durationMs": clip.duration_ms,
        "sizeBytes": clip.size_bytes,
        "width": clip.width,
        "height": clip.height,
        "favorite": false,
    });

    let existing = entries.iter().position(|slot| {
        slot.get("id").and_then(Value::as_str) == Some(clip.id.as_str())
            || slot.get("path").and_then(Value::as_str) == Some(clip.path.as_str())
    });
    match existing {
        Some(index) => entries[index] = entry,
        None => entries.push(entry),
    }

    entries.sort_by(|left, right| {
        let left = left.get("createdAt").and_then(Value::as_str).unwrap_or("");
        let right = right.get("createdAt").and_then(Value::as_str).unwrap_or("");
        right.cmp(left)
    });

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let text = serde_json::to_string_pretty(&entries)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    std::fs::write(&temporary, text)?;
    std::fs::rename(temporary, path)
}

/// Desktop notification. Spawned, never blocks the save.
fn notify(clip: &SavedClip) {
    let body = clip.title.clone();
    if let Err(error) = std::process::Command::new("notify-send")
        .args(["--app-name=Shmingus Clips", "Clip saved", &body])
        .spawn()
    {
        log::debug!("could not show the clip notification: {error}");
    }
}

fn sanitize_component(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' | '\0' => '_',
            character if character.is_control() => '_',
            character => character,
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').trim();
    if cleaned.is_empty() {
        "General".to_string()
    } else {
        cleaned.to_string()
    }
}

fn slugify(value: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 60 {
            break;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "clip".to_string()
    } else {
        slug
    }
}

#[cfg(test)]
mod tests {
    use super::{sanitize_component, slugify, upsert_library_at, SavedClip};
    use serde_json::Value;

    #[test]
    fn slugs_are_filesystem_safe() {
        assert_eq!(slugify("Elden Ring - Boss Fight!"), "elden-ring-boss-fight");
        assert_eq!(slugify("///"), "clip");
        assert_eq!(sanitize_component("A/B:C"), "A_B_C");
        assert_eq!(sanitize_component("   "), "General");
    }

    fn sample_clip(id: &str, created_at: &str) -> SavedClip {
        SavedClip {
            id: id.into(),
            title: "A clip".into(),
            game: Some("Game".into()),
            path: format!("/tmp/{id}.mp4"),
            thumbnail: None,
            created_at: created_at.into(),
            duration_ms: 1000,
            size_bytes: 10,
            width: 1280,
            height: 720,
        }
    }

    #[test]
    fn upsert_keeps_the_newest_first_and_other_fields() {
        let dir = std::env::temp_dir().join(format!(
            "shmingus-slint-clip-index-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let index = dir.join("library.json");
        std::fs::write(
            &index,
            r#"[{"id":"old","title":"Old","path":"/tmp/old.mp4","createdAt":"2026-01-01T00:00:00.000Z","futureField":true}]"#,
        )
        .unwrap();

        upsert_library_at(&index, &sample_clip("new", "2026-02-01T00:00:00.000Z")).unwrap();
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&index).unwrap()).unwrap();
        let entries = raw.as_array().expect("array");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["id"], "new");
        assert_eq!(entries[1]["id"], "old");
        assert_eq!(entries[1]["futureField"], true);

        // Re-upserting the same id replaces instead of appending.
        let mut changed = sample_clip("new", "2026-03-01T00:00:00.000Z");
        changed.title = "Renamed".into();
        upsert_library_at(&index, &changed).unwrap();
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&index).unwrap()).unwrap();
        let entries = raw.as_array().expect("array");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["title"], "Renamed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
