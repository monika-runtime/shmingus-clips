//! The clip index shared with the Tauri app.
//!
//! The library screen shows the same `library.json` the Tauri backend writes.
//! This module owns every mutation the Slint interface offers and keeps that
//! file as the single source of truth: each change reloads the index, applies
//! itself, and writes the result back atomically (temporary file + rename), so
//! a crash can never leave half a library behind.
//!
//! The capture engine registers a finished clip through [`upsert_clip`]. Every
//! change calls [`notify_changed`], so a screen can reload without polling;
//! [`revision`] is there for callers that prefer to compare a counter.
//!
//! `media.rs` is declared here because this task owns it; when the module list
//! in `backend/mod.rs` is next opened, move this declaration there and replace
//! `self::media` with `super::media` below. Declaring it in both places would
//! compile the same file twice.

#![allow(dead_code)]

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};

use super::{BackendError, Result};

// Declared in this file only until `backend/mod.rs` lists it; see the note above.
#[path = "media.rs"]
pub mod media;

use self::media as media_impl;

/// Width of generated thumbnails in pixels (height follows the aspect ratio).
pub const THUMB_WIDTH: u32 = 640;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Clip {
    pub id: String,
    pub title: String,
    pub game: Option<String>,
    /// Absolute path to the MP4.
    pub path: String,
    /// Absolute path to a JPEG thumbnail, if one has been generated.
    pub thumbnail: Option<String>,
    /// RFC 3339 timestamp.
    pub created_at: String,
    pub duration_ms: u64,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub favorite: bool,
}

pub fn path() -> PathBuf {
    crate::backend::settings::config_dir().join("library.json")
}

/// Folders the library owns outside the index.
pub fn thumbnail_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("shmingus-clips")
        .join("thumbnails")
}

/// The clip folder configured in Settings.
pub fn save_dir() -> PathBuf {
    PathBuf::from(crate::backend::settings::SettingsStore::load().view().save_dir)
}

/// Where Export puts a clip unless the user picks another folder.
fn default_export_dir() -> PathBuf {
    dirs::video_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Shmingus Clips")
        .join("Exports")
}

// ---------------------------------------------------------------------------
// Change notification
// ---------------------------------------------------------------------------

static REVISION: AtomicU64 = AtomicU64::new(0);

type Listener = Arc<dyn Fn() + Send + Sync + 'static>;
static LISTENERS: Mutex<Vec<Listener>> = Mutex::new(Vec::new());

/// A counter that grows with every change to the index.
pub fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}

/// Call `listener` after any change, whoever made it. The listener runs on a
/// background thread (the index watcher or the thread that made the change), so
/// a screen should marshal back to its own loop (`slint::invoke_from_event_loop`)
/// before touching the interface.
pub fn add_listener(listener: impl Fn() + Send + Sync + 'static) {
    let listener: Listener = Arc::new(listener);
    let mut listeners = LISTENERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    listeners.push(listener);
    drop(listeners);
    ensure_watcher();
}

/// Watch the index file so a clip written by another process (the capture
/// engine saves straight into `library.json`) reaches a screen without a
/// polling timer of its own. Started when the first listener registers.
fn ensure_watcher() {
    static WATCHER: OnceLock<()> = OnceLock::new();
    WATCHER.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("shmingus-clips-library-watch".into())
            .spawn(|| {
                let mut last = index_stamp();
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(1000));
                    let current = index_stamp();
                    if current != last {
                        last = current;
                        notify_changed();
                    }
                }
            });
    });
}

/// Size and modification time of the index file, which is all it takes to tell
/// that a save happened.
fn index_stamp() -> Option<(std::time::SystemTime, u64)> {
    let metadata = fs::metadata(path()).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

/// Tell every listener that the index changed. Library mutations do this
/// themselves; the capture engine calls it after `upsert_clip`.
pub fn notify_changed() {
    REVISION.fetch_add(1, Ordering::AcqRel);
    let listeners: Vec<Listener> = LISTENERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    for listener in listeners {
        listener();
    }
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// The current index, newest first is not guaranteed: callers sort for display.
pub fn load_clips() -> Vec<Clip> {
    read_index()
}

fn read_index() -> Vec<Clip> {
    read_index_at(&path())
}

fn read_index_at(target: &Path) -> Vec<Clip> {
    let mut clips: Vec<Clip> = fs::read_to_string(target)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    // Files deleted outside the app never reach a screen. They are also left out
    // of the next write, which matches what the Tauri library does on `list`.
    clips.retain(|clip| Path::new(&clip.path).is_file());
    clips
}

pub fn find(id: &str) -> Option<Clip> {
    read_index().into_iter().find(|clip| clip.id == id)
}

pub fn find_path(id: &str) -> Option<PathBuf> {
    find(id).map(|clip| PathBuf::from(clip.path))
}

fn index_lock() -> MutexGuard<'static, ()> {
    INDEX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

static INDEX_LOCK: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

fn write_index(clips: &[Clip]) -> Result<()> {
    write_index_at(&path(), clips)
}

/// Atomically replace the index file with `clips`.
fn write_index_at(target: &Path, clips: &[Clip]) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            BackendError::Message(format!(
                "could not create {}: {error}",
                parent.display()
            ))
        })?;
    }
    let json = serde_json::to_string_pretty(clips)
        .map_err(|error| BackendError::Message(format!("could not encode the clip index: {error}")))?;

    static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "library.json".into());
    let temporary = target.with_file_name(format!("{name}.{}.{seq}.tmp", std::process::id()));

    fs::write(&temporary, json).map_err(|error| {
        BackendError::Message(format!(
            "could not write {}: {error}",
            temporary.display()
        ))
    })?;
    fs::rename(&temporary, target).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        BackendError::Message(format!(
            "could not replace {}: {error}",
            target.display()
        ))
    })
}

/// Run `change` against the current index and persist the result. Nothing is
/// written when `change` returns an error.
fn mutate<T>(change: impl FnOnce(&mut Vec<Clip>) -> Result<T>) -> Result<T> {
    let guard = index_lock();
    let mut clips = read_index();
    let value = change(&mut clips)?;
    write_index(&clips)?;
    // Listeners may read or mutate the index; never call them under the lock.
    drop(guard);
    notify_changed();
    Ok(value)
}

fn not_found() -> BackendError {
    BackendError::Message("clip not found".into())
}

// ---------------------------------------------------------------------------
// Mutations
// ---------------------------------------------------------------------------

/// Register a clip the capture engine just wrote. A clip with the same id or
/// path replaces the old entry, so saving over a file never duplicates a card.
pub fn upsert_clip(clip: Clip) -> Result<()> {
    mutate(move |clips| {
        if let Some(slot) = clips.iter_mut().find(|known| known.id == clip.id) {
            *slot = clip;
        } else if let Some(slot) = clips.iter_mut().find(|known| known.path == clip.path) {
            *slot = clip;
        } else {
            clips.push(clip);
        }
        sort_newest_first(clips);
        Ok(())
    })
}

/// Delete a clip and the file behind it.
pub fn delete_clip(id: &str) -> Result<()> {
    let guard = index_lock();
    let mut clips = read_index();
    let position = clips
        .iter()
        .position(|clip| clip.id == id)
        .ok_or_else(not_found)?;
    let clip = clips[position].clone();

    // Only ever remove the exact file the index recorded, and only when it
    // still looks like a clip.
    let file = PathBuf::from(&clip.path);
    if !is_clip_file(&file) {
        return Err(BackendError::Message(
            "refusing to delete a path that is not a clip".into(),
        ));
    }
    if file.exists() {
        fs::remove_file(&file).map_err(|error| {
            BackendError::Message(format!("could not delete {}: {error}", file.display()))
        })?;
    }

    // Thumbnails live in the library's own cache folder; never remove a file
    // outside it.
    if let Some(thumbnail) = clip.thumbnail.as_deref() {
        let thumbnail = PathBuf::from(thumbnail);
        if thumbnail.starts_with(thumbnail_dir()) {
            let _ = fs::remove_file(&thumbnail);
        }
    }

    clips.remove(position);
    write_index(&clips)?;
    drop(guard);
    notify_changed();
    Ok(())
}

/// Rename a clip: the display title and the file on disk stay in step.
pub fn rename_clip(id: &str, title: &str) -> Result<Clip> {
    mutate(|clips| {
        let position = clips
            .iter()
            .position(|clip| clip.id == id)
            .ok_or_else(not_found)?;
        let mut clip = clips[position].clone();
        let cleaned = sanitise_title(title);

        let old_path = PathBuf::from(&clip.path);
        let folder = old_path
            .parent()
            .ok_or_else(|| BackendError::Message("clip path has no folder".into()))?
            .to_path_buf();
        let same = folder.join(format!("{cleaned}.mp4"));
        // Renaming to the same title must not turn Foo.mp4 into Foo-2.mp4.
        let target = if same == old_path {
            old_path.clone()
        } else {
            unique_path(&folder, &cleaned, "mp4")
        };

        if target != old_path {
            if !old_path.exists() {
                return Err(BackendError::Message("the clip file is missing".into()));
            }
            fs::rename(&old_path, &target).map_err(|error| {
                BackendError::Message(format!(
                    "could not rename {}: {error}",
                    old_path.display()
                ))
            })?;
            clip.path = target.to_string_lossy().into_owned();
        }
        clip.title = cleaned;

        clips[position] = clip.clone();
        Ok(clip)
    })
}

/// Rename through a small native input dialog, with the current title filled in.
pub fn rename_via_dialog(id: &str) -> Result<Option<Clip>> {
    let Some(clip) = find(id) else {
        return Err(not_found());
    };
    let Some(title) = prompt_text("Rename clip", "New name", &clip.title)? else {
        return Ok(None);
    };
    rename_clip(id, &title).map(Some)
}

pub fn set_favorite(id: &str, favorite: bool) -> Result<Clip> {
    mutate(|clips| {
        let clip = clips
            .iter_mut()
            .find(|clip| clip.id == id)
            .ok_or_else(not_found)?;
        clip.favorite = favorite;
        Ok(clip.clone())
    })
}

pub fn toggle_favorite(id: &str) -> Result<Clip> {
    mutate(|clips| {
        let clip = clips
            .iter_mut()
            .find(|clip| clip.id == id)
            .ok_or_else(not_found)?;
        clip.favorite = !clip.favorite;
        Ok(clip.clone())
    })
}

/// Open the folder that holds a clip in the desktop's file manager.
pub fn reveal(id: &str) -> Result<()> {
    let file = find_path(id).ok_or_else(not_found)?;
    let folder = file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    Command::new("xdg-open")
        .arg(&folder)
        .spawn()
        .map(|_| ())
        .map_err(|error| {
            BackendError::Message(format!(
                "could not open {}: {error}",
                folder.display()
            ))
        })
}

/// Copy a clip into `destination`, or into the default Exports folder. Returns
/// the path of the copy, so the interface can tell the user where it went.
/// Write a new clip containing `start_ms..end_ms` of the original.
///
/// Re-encodes the range so the cut is frame accurate; both audio tracks are
/// kept. The new clip is added to the index and its title gets a "(trim)"
/// suffix.
pub fn trim_clip(id: &str, start_ms: u64, end_ms: u64) -> Result<Clip> {
    let source = find(id).ok_or_else(|| BackendError::Message("clip not found".into()))?;
    if end_ms <= start_ms {
        return Err(BackendError::Message(
            "the trim end must be after its start".into(),
        ));
    }
    if source.duration_ms > 0 && start_ms >= source.duration_ms {
        return Err(BackendError::Message(
            "the trim start is past the end of the clip".into(),
        ));
    }
    let end_ms = if source.duration_ms > 0 {
        end_ms.min(source.duration_ms)
    } else {
        end_ms
    };
    if end_ms <= start_ms {
        return Err(BackendError::Message("the trim has no length".into()));
    }

    let input = PathBuf::from(&source.path);
    if !input.exists() {
        return Err(BackendError::Message("the clip file is missing".into()));
    }
    let folder = input
        .parent()
        .ok_or_else(|| BackendError::Message("clip path has no parent folder".into()))?;
    let stem = input
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "clip".into());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_millis())
        .unwrap_or(0);
    let out = folder.join(format!("{stem}-trim-{stamp}.mp4"));
    let wanted_ms = end_ms - start_ms;

    let status = Command::new("ffmpeg")
        .arg("-y")
        .arg("-v")
        .arg("error")
        .arg("-ss")
        .arg(format!("{:.3}", start_ms as f64 / 1000.0))
        .arg("-t")
        .arg(format!("{:.3}", wanted_ms as f64 / 1000.0))
        .arg("-i")
        .arg(&input)
        .args([
            "-map", "0:v:0", "-map", "0:a?", "-c:v", "libx264", "-preset", "veryfast",
            "-crf", "20", "-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart",
        ])
        .arg(&out)
        .status()
        .map_err(|error| BackendError::Message(format!("could not run ffmpeg: {error}")))?;
    if !status.success() {
        let _ = fs::remove_file(&out);
        return Err(BackendError::Message(format!(
            "trim failed: ffmpeg exited with {status}"
        )));
    }

    let probe = media::probe(&out)?;
    let new_id = format!("trim-{}-{stamp}", std::process::id());
    let thumbnail = thumbnail_dir().join(format!("{new_id}.jpg"));
    let thumb_path = if media::thumbnail(&out, &thumbnail, probe.duration_ms / 2, 480).is_ok() {
        Some(thumbnail.to_string_lossy().to_string())
    } else {
        None
    };
    let clip = Clip {
        id: new_id,
        title: format!("{} (trim)", source.title),
        game: source.game.clone(),
        path: out.to_string_lossy().to_string(),
        thumbnail: thumb_path,
        created_at: chrono::Utc::now().to_rfc3339(),
        duration_ms: probe.duration_ms,
        size_bytes: media::file_size(&out),
        width: probe.width,
        height: probe.height,
        favorite: false,
    };
    upsert_clip(clip.clone())?;
    Ok(clip)
}

pub fn export(id: &str, destination: Option<&str>) -> Result<String> {
    let clip = find(id).ok_or_else(not_found)?;
    let source = PathBuf::from(&clip.path);
    if !source.is_file() {
        return Err(BackendError::Message("the clip file is missing".into()));
    }

    let destination = match destination.map(str::trim).filter(|dir| !dir.is_empty()) {
        Some(dir) => std::path::absolute(dir).map_err(|error| {
            BackendError::Message(format!("could not use {dir}: {error}"))
        })?,
        None => default_export_dir(),
    };
    fs::create_dir_all(&destination).map_err(|error| {
        BackendError::Message(format!(
            "could not create {}: {error}",
            destination.display()
        ))
    })?;

    let out = reserve_path(&destination, &sanitise_title(&clip.title), "mp4")?;
    if let Err(error) = media_impl::copy_clip(&source, &out) {
        let _ = fs::remove_file(&out);
        return Err(error);
    }
    Ok(out.to_string_lossy().into_owned())
}

/// Export through a folder picker. Cancel means nothing is copied; when no
/// folder picker is installed the default Exports folder is used instead.
pub fn export_via_dialog(id: &str) -> Result<Option<String>> {
    if folder_dialog_available() {
        let start = find_path(id)
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .unwrap_or_else(save_dir);
        let Some(folder) = crate::backend::settings::choose_folder_dialog(&start)? else {
            return Ok(None);
        };
        let folder = folder.to_string_lossy().into_owned();
        return export(id, Some(&folder)).map(Some);
    }
    export(id, None).map(Some)
}

/// Regenerate a clip's thumbnail, for a broken or missing frame.
pub fn refresh_thumbnail(id: &str) -> Result<Clip> {
    mutate(|clips| {
        let position = clips
            .iter()
            .position(|clip| clip.id == id)
            .ok_or_else(not_found)?;
        let mut clip = clips[position].clone();
        let source = PathBuf::from(&clip.path);
        if !source.is_file() {
            return Err(BackendError::Message("the clip file is missing".into()));
        }
        let thumbnail = thumbnail_dir().join(format!("{}.jpg", clip.id));
        media_impl::thumbnail(
            &source,
            &thumbnail,
            thumbnail_time(clip.duration_ms),
            THUMB_WIDTH,
        )?;
        clip.thumbnail = Some(thumbnail.to_string_lossy().into_owned());
        clips[position] = clip.clone();
        Ok(clip)
    })
}

/// Rebuild the index from the save folder: refresh sizes and missing
/// thumbnails, add files that appeared without an index entry, and forget
/// entries whose file is gone. Used at startup and after a clip is saved.
pub fn refresh() -> Result<Vec<Clip>> {
    let guard = index_lock();
    let mut clips = read_index();
    let save_dir = save_dir();
    let thumbnails = thumbnail_dir();

    for clip in &mut clips {
        let source = PathBuf::from(&clip.path);
        let has_thumbnail = clip
            .thumbnail
            .as_deref()
            .map(|thumb| Path::new(thumb).is_file())
            .unwrap_or(false);
        if !has_thumbnail {
            let thumbnail = thumbnails.join(format!("{}.jpg", clip.id));
            if media_impl::thumbnail(
                &source,
                &thumbnail,
                thumbnail_time(clip.duration_ms),
                THUMB_WIDTH,
            )
            .is_ok()
            {
                clip.thumbnail = Some(thumbnail.to_string_lossy().into_owned());
            }
        }
        clip.size_bytes = media_impl::file_size(&source);
    }

    let known: HashSet<PathBuf> = clips.iter().map(|clip| PathBuf::from(&clip.path)).collect();
    for path in scan_videos(&save_dir, &default_export_dir()) {
        if known.contains(&path) {
            continue;
        }
        let Ok(probe) = media_impl::probe(&path) else {
            // A file that is still being written is picked up next time.
            continue;
        };
        let id = new_id();
        let thumbnail = thumbnails.join(format!("{id}.jpg"));
        let thumbnail = media_impl::thumbnail(
            &path,
            &thumbnail,
            thumbnail_time(probe.duration_ms),
            THUMB_WIDTH,
        )
        .ok()
        .map(|_| thumbnail.to_string_lossy().into_owned());
        clips.push(Clip {
            id,
            title: title_from_path(&path),
            game: game_from_path(&path, &save_dir),
            path: path.to_string_lossy().into_owned(),
            thumbnail,
            created_at: modified_rfc3339(&path),
            duration_ms: probe.duration_ms,
            size_bytes: probe.size_bytes,
            width: probe.width,
            height: probe.height,
            favorite: false,
        });
    }

    sort_newest_first(&mut clips);
    write_index(&clips)?;
    drop(guard);
    notify_changed();
    Ok(clips)
}

// ---------------------------------------------------------------------------
// Dialogs
// ---------------------------------------------------------------------------

fn dialog_available(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn folder_dialog_available() -> bool {
    dialog_available("kdialog") || dialog_available("zenity")
}

fn prompt_text(title: &str, label: &str, initial: &str) -> Result<Option<String>> {
    match Command::new("kdialog")
        .args(["--title", title, "--inputbox", label, initial])
        .output()
    {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            return Ok((!text.is_empty()).then_some(text));
        }
        // A non-zero exit is how the dialog reports Cancel.
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(BackendError::Message(format!("kdialog failed: {error}")));
        }
    }

    match Command::new("zenity")
        .args([
            "--title".to_owned(),
            title.into(),
            "--entry".into(),
            format!("--text={label}"),
            format!("--entry-text={initial}"),
        ])
        .output()
    {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            Ok((!text.is_empty()).then_some(text))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(BackendError::Message(
            "renaming a clip needs kdialog or zenity".into(),
        )),
        Err(error) => Err(BackendError::Message(format!("zenity failed: {error}"))),
    }
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// All `.mp4` files below `root`, without following symlinks. The export folder
/// is skipped: copied clips there would otherwise be indexed twice.
fn scan_videos(root: &Path, export_dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];

    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if path == export_dir || is_exports_child(&path, root) {
                    continue;
                }
                pending.push(path);
            } else if file_type.is_file() && has_mp4_extension(&path) && !is_hidden(&path) {
                found.push(path);
            }
        }
    }

    found.sort();
    found
}

fn is_exports_child(path: &Path, save_dir: &Path) -> bool {
    path.parent() == Some(save_dir)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.eq_ignore_ascii_case("exports"))
            .unwrap_or(false)
}

fn has_mp4_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false)
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.starts_with('.'))
        .unwrap_or(false)
}

fn is_clip_file(path: &Path) -> bool {
    path.file_name().is_some() && has_mp4_extension(path)
}

/// Human title from a file name: drop the extension, turn `-`/`_` into spaces.
fn title_from_path(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let spaced = stem.replace(['-', '_'], " ");
    let collapsed = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "Clip".into()
    } else {
        collapsed
    }
}

/// A clip in a game sub-folder is tagged with that folder's name; clips at the
/// save-dir root are untagged.
fn game_from_path(path: &Path, save_dir: &Path) -> Option<String> {
    let parent = path.parent()?;
    if parent == save_dir {
        return None;
    }
    parent
        .file_name()
        .map(|name| name.to_string_lossy().trim().to_owned())
        .filter(|name| !name.is_empty())
}

fn thumbnail_time(duration_ms: u64) -> u64 {
    if duration_ms < 1000 {
        duration_ms / 5
    } else {
        1000
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Make a title safe for use as a file name and sane to display.
fn sanitise_title(input: &str) -> String {
    let mut cleaned = String::with_capacity(input.len());
    for character in input.chars() {
        if character.is_control() || matches!(character, '/' | '\\' | ':') {
            cleaned.push(' ');
        } else {
            cleaned.push(character);
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let title: String = collapsed.chars().take(80).collect();
    let title = title.trim().trim_end_matches('.').trim();
    if title.is_empty() {
        "Clip".into()
    } else {
        title.to_owned()
    }
}

/// `<dir>/<stem>.<ext>`, then `-2`, `-3`… until the name is free.
fn unique_path(dir: &Path, stem: &str, extension: &str) -> PathBuf {
    let mut candidate = dir.join(format!("{stem}.{extension}"));
    let mut suffix = 2;
    while candidate.exists() {
        candidate = dir.join(format!("{stem}-{suffix}.{extension}"));
        suffix += 1;
    }
    candidate
}

/// Like [`unique_path`], but claims the name by creating an empty placeholder,
/// so two exports cannot pick the same target. The copy overwrites it.
fn reserve_path(dir: &Path, stem: &str, extension: &str) -> Result<PathBuf> {
    let mut suffix = 1;
    loop {
        let name = if suffix == 1 {
            format!("{stem}.{extension}")
        } else {
            format!("{stem}-{suffix}.{extension}")
        };
        let candidate = dir.join(name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => suffix += 1,
            Err(error) => {
                return Err(BackendError::Message(format!(
                    "could not create {}: {error}",
                    candidate.display()
                )));
            }
        }
    }
}

fn sort_newest_first(clips: &mut [Clip]) {
    clips.sort_by(|a, b| {
        match (
            parse_timestamp(&a.created_at),
            parse_timestamp(&b.created_at),
        ) {
            (Some(left), Some(right)) => right.cmp(&left),
            _ => b.created_at.cmp(&a.created_at),
        }
    });
}

fn parse_timestamp(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn modified_rfc3339(path: &Path) -> String {
    match fs::metadata(path).and_then(|meta| meta.modified()) {
        Ok(time) => chrono::DateTime::<chrono::Utc>::from(time)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        Err(_) => now_rfc3339(),
    }
}

/// A fresh random id in UUID v4 shape. `/dev/urandom` is the normal source; the
/// fallback still never repeats within this process.
fn new_id() -> String {
    static ID_SEQ: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 16];
    let random = fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !random {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
        let seed = format!("{}-{now}-{seq}", std::process::id());
        for (slot, byte) in bytes.iter_mut().zip(seed.bytes()) {
            *slot = byte;
        }
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "shmingus-library-{name}-{}-{}",
            std::process::id(),
            new_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn clip_at(dir: &Path, id: &str, title: &str) -> Clip {
        let file = dir.join(format!("{title}.mp4"));
        fs::write(&file, b"not really a movie").unwrap();
        Clip {
            id: id.into(),
            title: title.into(),
            path: file.to_string_lossy().into_owned(),
            created_at: now_rfc3339(),
            thumbnail: None,
            ..Clip::default()
        }
    }

    #[test]
    fn sanitises_titles_for_file_names() {
        assert_eq!(sanitise_title("  my clip  "), "my clip");
        assert_eq!(sanitise_title("a/b:c\\d"), "a b c d");
        assert_eq!(sanitise_title("tab\there"), "tab here");
        assert_eq!(sanitise_title("   "), "Clip");
        assert_eq!(sanitise_title("ends with dots..."), "ends with dots");
        assert_eq!(sanitise_title(&"x".repeat(120)).chars().count(), 80);
    }

    #[test]
    fn titles_and_games_come_from_the_path() {
        let path = Path::new("/clips/Valorant/ace-rank_number-1.mp4");
        assert_eq!(title_from_path(path), "ace rank number 1");
        assert_eq!(
            game_from_path(path, Path::new("/clips")),
            Some("Valorant".into())
        );
        assert_eq!(game_from_path(Path::new("/clips/root.mp4"), Path::new("/clips")), None);
    }

    #[test]
    fn unique_and_reserved_paths_do_not_collide() {
        let dir = temp_dir("paths");
        fs::write(dir.join("clip.mp4"), b"one").unwrap();
        let next = unique_path(&dir, "clip", "mp4");
        assert_eq!(next.file_name().unwrap(), "clip-2.mp4");

        let first = reserve_path(&dir, "export", "mp4").unwrap();
        let second = reserve_path(&dir, "export", "mp4").unwrap();
        assert_eq!(first.file_name().unwrap(), "export.mp4");
        assert_eq!(second.file_name().unwrap(), "export-2.mp4");
        assert!(first.exists() && second.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_index_round_trips_and_forgets_missing_files() {
        let dir = temp_dir("index");
        let index = dir.join("library.json");
        let kept = clip_at(&dir, "kept", "kept");
        let mut gone = clip_at(&dir, "gone", "gone");
        fs::remove_file(&gone.path).unwrap();
        gone.path = dir.join("vanished.mp4").to_string_lossy().into_owned();

        write_index_at(&index, &[kept.clone(), gone]).unwrap();
        // The file on disk still has both entries.
        let raw: Vec<Clip> = serde_json::from_str(&fs::read_to_string(&index).unwrap()).unwrap();
        assert_eq!(raw.len(), 2);

        // Reading drops the one whose file is gone.
        let clips = read_index_at(&index);
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].id, "kept");
        assert_eq!(clips[0].path, kept.path);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ids_are_unique_and_uuid_shaped() {
        let first = new_id();
        let second = new_id();
        assert_ne!(first, second);
        assert_eq!(first.len(), 36);
        assert_eq!(first.chars().filter(|character| *character == '-').count(), 4);
    }
}
