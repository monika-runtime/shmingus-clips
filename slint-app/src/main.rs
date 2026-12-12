//! Native Slint interface for Shmingus Clips.
//!
//! Reads the same settings file and clip index the Tauri app writes, so both
//! frontends show the same library. Settings changes are persisted by the
//! backend module; capture, hotkeys, sharing and updates still live in the
//! Tauri backend and answer through the stubs in `backend/`.

mod backend;

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use slint::{ModelRc, VecModel};

use crate::backend::auth::{self, Account};
use crate::backend::capture;
use crate::backend::library::{self, media, Clip};
use crate::backend::settings::{EncoderKind, SettingsView};
use crate::backend::sharing::{self, ServerShare};
use crate::backend::shortcuts::HotkeyAction;
use crate::backend::Backend;

slint::include_modules!();

struct State {
    clips: Vec<Clip>,
    cards: Vec<ClipCardData>,
    /// Positions in `clips` of the cards shown on the dashboard, newest first.
    recent: Vec<usize>,
    query: String,
    sort: usize,
    filter: String,
}

const SORT_LABELS: [&str; 3] = ["Newest first", "Oldest first", "Longest first"];

fn buffer_label(seconds: u32) -> String {
    match seconds {
        60 => "1 minute".into(),
        120 => "2 minutes".into(),
        s if s > 60 && s % 60 == 0 => format!("{} minutes", s / 60),
        s => format!("{s} seconds"),
    }
}

fn format_accelerator(accelerator: &str) -> String {
    let parts: Vec<String> = accelerator
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| match part.to_uppercase().as_str() {
            "CTRL" | "CONTROL" => "Ctrl".into(),
            "ALT" => "Alt".into(),
            "SHIFT" => "Shift".into(),
            "SUPER" | "LOGO" | "WIN" | "META" => "Super".into(),
            _ if part.chars().count() == 1 => part.to_uppercase(),
            _ => {
                let mut chars = part.chars();
                match chars.next() {
                    Some(first) => {
                        first.to_uppercase().collect::<String>() + chars.as_str()
                    }
                    None => String::new(),
                }
            }
        })
        .collect();
    if parts.is_empty() {
        "Alt + C".into()
    } else {
        parts.join(" + ")
    }
}

fn format_duration(ms: u64) -> String {
    let total = ms / 1000;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "0 MB".into();
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < 4 {
        value /= 1024.0;
        unit += 1;
    }
    let digits = if unit >= 3 {
        2
    } else if value >= 100.0 {
        0
    } else {
        1
    };
    let name = ["B", "KB", "MB", "GB", "TB"][unit];
    format!("{value:.digits$} {name}")
}

fn parse_created(clip: &Clip) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(&clip.created_at)
        .ok()
        .map(|date| date.with_timezone(&Local))
}

fn format_relative(clip: &Clip) -> String {
    let Some(created) = parse_created(clip) else {
        return String::new();
    };
    let diff = Utc::now().signed_duration_since(created.with_timezone(&Utc));
    let seconds = diff.num_seconds().max(0);
    if seconds < 60 {
        return "just now".into();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes} minute{} ago", plural(minutes));
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours} hour{} ago", plural(hours));
    }
    let days = hours / 24;
    if days < 30 {
        return if days == 1 {
            "yesterday".into()
        } else {
            format!("{days} days ago")
        };
    }
    let months = days / 30;
    if months < 12 {
        return format!("{months} month{} ago", plural(months));
    }
    let years = months / 12;
    format!("{years} year{} ago", plural(years))
}

fn recorded_label(clip: &Clip) -> String {
    parse_created(clip)
        .map(|date| date.format("%b %-d, %Y, %-I:%M %p").to_string())
        .unwrap_or_else(|| clip.created_at.clone())
}

fn plural(count: i64) -> &'static str {
    if count == 1 { "" } else { "s" }
}

// Decoded thumbnails, keyed by path and modification time.
//
// Every library refresh rebuilds the cards, and decoding a JPEG per card per
// refresh froze the interface for seconds after a menu action. The files
// rarely change, so the decoded images are kept for the process lifetime and
// reloaded only when the file's timestamp moves.
thread_local! {
    static POSTER_CACHE: RefCell<
        std::collections::HashMap<std::path::PathBuf, (Option<std::time::SystemTime>, slint::Image)>,
    > = RefCell::new(std::collections::HashMap::new());
}

fn cached_poster(path: &Path) -> slint::Image {
    let modified = std::fs::metadata(path).and_then(|meta| meta.modified()).ok();
    POSTER_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((stamp, image)) = cache.get(path) {
            if *stamp == modified {
                return image.clone();
            }
        }
        let image = slint::Image::load_from_path(path).unwrap_or_default();
        cache.insert(path.to_path_buf(), (modified, image.clone()));
        image
    })
}

fn card_for(clip: &Clip, shared: bool) -> ClipCardData {
    let thumb = clip
        .thumbnail
        .as_deref()
        .filter(|path| Path::new(path).is_file())
        .map(|path| cached_poster(Path::new(path)))
        .unwrap_or_default();
    ClipCardData {
        id: clip.id.clone().into(),
        title: clip.title.clone().into(),
        game: clip.game.clone().unwrap_or_default().into(),
        duration: format_duration(clip.duration_ms).into(),
        meta: format_relative(clip).into(),
        thumb,
        favorite: clip.favorite,
        shared,
    }
}

fn is_today(clip: &Clip) -> bool {
    parse_created(clip)
        .map(|created| created.date_naive() == Local::now().date_naive())
        .unwrap_or(false)
}

fn matches(clip: &Clip, query: &str, filter: &str) -> bool {
    if !query.is_empty() {
        let haystack = format!(
            "{} {}",
            clip.title.to_lowercase(),
            clip.game.clone().unwrap_or_default().to_lowercase()
        );
        if !haystack.contains(query) {
            return false;
        }
    }
    match filter {
        "all" => true,
        "favorites" => clip.favorite,
        "shared" => true,
        other => other
            .strip_prefix("game:")
            .map(|game| clip.game.as_deref() == Some(game))
            .unwrap_or(false),
    }
}

fn selected(state: &State) -> Vec<usize> {
    let query = state.query.trim().to_lowercase();
    let mut indices: Vec<usize> = state
        .clips
        .iter()
        .enumerate()
        .filter(|(index, clip)| {
            if !matches(clip, &query, &state.filter) {
                return false;
            }
            if state.filter == "shared" {
                return state
                    .cards
                    .get(*index)
                    .map(|card| card.shared)
                    .unwrap_or(false);
            }
            true
        })
        .map(|(index, _)| index)
        .collect();

    match state.sort {
        1 => indices.sort_by(|a, b| {
            state.clips[*a].created_at.cmp(&state.clips[*b].created_at)
        }),
        2 => indices.sort_by(|a, b| {
            state.clips[*b].duration_ms.cmp(&state.clips[*a].duration_ms)
        }),
        _ => indices.sort_by(|a, b| {
            state.clips[*b].created_at.cmp(&state.clips[*a].created_at)
        }),
    }
    indices
}

fn game_filters(state: &State) -> Vec<FilterChipData> {
    let mut games: Vec<(String, usize)> = Vec::new();
    for clip in &state.clips {
        let Some(game) = clip.game.as_ref().filter(|game| !game.is_empty()) else {
            continue;
        };
        match games.iter_mut().find(|(name, _)| name == game) {
            Some((_, count)) => *count += 1,
            None => games.push((game.clone(), 1)),
        }
    }
    games.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    games
        .into_iter()
        .take(4)
        .map(|(name, count)| FilterChipData {
            key: format!("game:{name}").into(),
            label: name.into(),
            count: count.to_string().into(),
        })
        .collect()
}

fn filter_chips(state: &State) -> Vec<FilterChipData> {
    let favorites = state.clips.iter().filter(|clip| clip.favorite).count();
    let mut chips = vec![
        FilterChipData {
            label: "All".into(),
            count: state.clips.len().to_string().into(),
            key: "all".into(),
        },
        FilterChipData {
            label: "Favorites".into(),
            count: favorites.to_string().into(),
            key: "favorites".into(),
        },
    ];
    chips.extend(game_filters(state));
    chips
}

fn chunks(cards: &[ClipCardData], indices: &[usize], per_row: usize) -> Vec<ModelRc<ClipCardData>> {
    indices
        .chunks(per_row)
        .map(|row| {
            let items: Vec<ClipCardData> = row.iter().map(|index| cards[*index].clone()).collect();
            ModelRc::new(VecModel::from(items))
        })
        .collect()
}

fn refresh(ui: &AppWindow, state: &mut State) {
    let indices = selected(state);
    let recent_indices: Vec<usize> = {
        let mut all: Vec<usize> = (0..state.clips.len()).collect();
        all.sort_by(|a, b| state.clips[*b].created_at.cmp(&state.clips[*a].created_at));
        all.truncate(4);
        all
    };

    let recent: Vec<ClipCardData> = recent_indices
        .iter()
        .map(|index| state.cards[*index].clone())
        .collect();
    let rows = chunks(&state.cards, &indices, 4);
    let filters = filter_chips(state);

    state.recent = recent_indices;

    ui.set_recent(ModelRc::new(VecModel::from(recent)));
    ui.set_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_filters(ModelRc::new(VecModel::from(filters)));
    ui.set_count_label(format!("{} of {}", indices.len(), state.clips.len()).into());
    ui.set_active_filter(state.filter.clone().into());
    ui.set_sort_label(SORT_LABELS[state.sort].into());
}

fn favorite_marks(state: &State) -> Vec<ModelRc<bool>> {
    selected(state)
        .chunks(4)
        .map(|row| {
            let marks: Vec<bool> = row.iter().map(|index| state.clips[*index].favorite).collect();
            ModelRc::new(VecModel::from(marks))
        })
        .collect()
}

fn poster_for(clip: &Clip) -> slint::Image {
    clip.thumbnail
        .as_deref()
        .filter(|path| Path::new(path).is_file())
        .and_then(|path| slint::Image::load_from_path(Path::new(path)).ok())
        .unwrap_or_default()
}

/// Re-read the index from disk and push it into the library screen. Used at
/// startup and whenever the backend reports a change.
fn apply_library(ui: &AppWindow, state: &mut State) {
    state.clips = library::load_clips();
    let shared = sharing::share_urls();
    state.cards = state
        .clips
        .iter()
        .map(|clip| card_for(clip, shared.contains_key(&clip.id)))
        .collect();
    ui.set_summary(summary(&state.clips).into());
    ui.set_shared_count(shared.len().to_string().into());
    ui.set_no_clips(state.clips.is_empty());
    ui.set_favorite_marks(ModelRc::new(VecModel::from(favorite_marks(state))));
    refresh(ui, state);
}

/// Perform one clip menu action and report where a result is worth showing.
/// Remove a clip locally and its published share from the server first.
fn delete_clip_and_share(clip_id: &str) -> crate::backend::Result<()> {
    if let Some(share) = sharing::share_for(clip_id) {
        sharing::delete(&share.id)?;
    }
    library::delete_clip(clip_id)
}

/// Reload the account's shared clips after a local delete removed a share.
fn refresh_shares_after_delete(ui: &AppWindow) {
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let snapshot = account_snapshot();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            apply_account(&ui, snapshot, "");
        });
    });
}

fn apply_clip_action(
    ui: &AppWindow,
    clip: &Clip,
    action: &str,
) -> crate::backend::Result<()> {
    match action {
        "favorite" => library::toggle_favorite(&clip.id).map(|_| ()),
        "rename" => {
            ui.set_rename_id(clip.id.clone().into());
            ui.set_rename_title(clip.title.clone().into());
            ui.set_rename_open(true);
            Ok(())
        }
        "reveal" => library::reveal(&clip.id),
        "export" => library::export_via_dialog(&clip.id).map(|path| {
            if let Some(path) = path {
                ui.set_library_status(format!("Exported to {path}").into());
            }
        }),
        "refresh-thumbnail" => library::refresh_thumbnail(&clip.id).map(|_| ()),
        "delete" => delete_clip_and_share(&clip.id),
        _ => Ok(()),
    }
}

/// Perform a clip menu action and keep the cards in step.
///
/// Every share entry goes through the same app-wide upload path the Share
/// buttons use, so a clip is uploaded once and its link is shown wherever the
/// person is looking. Other actions that change the library are followed by a
/// reload so the card, its badge and its menu labels stay correct.
fn run_clip_action(
    ui: &AppWindow,
    state: &Rc<RefCell<State>>,
    reload: &std::sync::mpsc::Sender<()>,
    clip: &Clip,
    action: &str,
) {
    if matches!(action, "share" | "manage-share") {
        start_share(ui, reload.clone(), clip.id.clone());
        return;
    }
    // Deleting also removes the published share (a network round trip) and a
    // thumbnail refresh re-encodes with ffmpeg. Both used to run on the
    // interface thread, freezing the window for seconds while the menu closed.
    if matches!(action, "delete" | "refresh-thumbnail") {
        let weak = ui.as_weak();
        let reload = reload.clone();
        let id = clip.id.clone();
        let action = action.to_string();
        std::thread::Builder::new()
            .name("shmingus-slint-clip-action".into())
            .spawn(move || {
                let result = if action == "delete" {
                    delete_clip_and_share(&id)
                } else {
                    library::refresh_thumbnail(&id).map(|_| ())
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    match result {
                        Ok(()) => {
                            if action == "delete" {
                                refresh_shares_after_delete(&ui);
                            }
                        }
                        Err(error) => {
                            ui.set_library_status(format!("{error}").into());
                        }
                    }
                    let _ = reload.send(());
                });
            })
            .ok();
        return;
    }
    match apply_clip_action(ui, clip, action) {
        Ok(()) => {
            if matches!(
                action,
                "favorite" | "rename" | "delete" | "refresh-thumbnail"
            ) {
                if let Ok(mut state) = state.try_borrow_mut() {
                    apply_library(ui, &mut state);
                }
                if action == "delete" {
                    refresh_shares_after_delete(ui);
                }
            }
        }
        Err(error) => ui.set_library_status(format!("{error}").into()),
    }
}

/// Set when the person cancels an upload; a late success is removed from the
/// server instead of being shown.
static SHARE_CANCEL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Fill and show the share dialog from a published share.
fn show_share_dialog(ui: &AppWindow, clip_id: &str, share: &sharing::ShareInfo) {
    let title = library::find(clip_id)
        .map(|clip| clip.title)
        .unwrap_or_default();
    ui.set_link_title(title.into());
    ui.set_link_url(share.url.clone().into());
    ui.set_link_embed(
        format!(
            "<iframe src=\"{}\" width=\"640\" height=\"360\" frameborder=\"0\" allowfullscreen></iframe>",
            share.embed_url
        )
        .into(),
    );
    ui.set_link_id(share.id.clone().into());
    ui.set_link_status("".into());
    ui.set_share_busy(false);
    ui.set_share_open(true);
}

/// Manage share: show the published link, uploading first when needed.
fn manage_share(ui: &AppWindow, reload: std::sync::mpsc::Sender<()>, clip_id: String) {
    SHARE_CANCEL.store(false, std::sync::atomic::Ordering::SeqCst);
    if let Some(share) = sharing::share_for(&clip_id) {
        show_share_dialog(ui, &clip_id, &share);
        return;
    }
    if !auth::is_signed_in() {
        let note = "Sign in with your Shmingus account to upload clips.";
        ui.set_message(note.into());
        ui.set_library_status(note.into());
        if ui.get_player_open() {
            ui.set_player_status(note.into());
        }
        return;
    }

    let title = library::find(&clip_id)
        .map(|clip| clip.title)
        .unwrap_or_default();
    ui.set_link_title(title.into());
    ui.set_link_url("Uploading the clip to the share server…".into());
    ui.set_link_embed("".into());
    ui.set_link_id("".into());
    ui.set_link_status("".into());
    ui.set_share_busy(true);
    ui.set_share_open(true);

    let weak = ui.as_weak();
    let weak_stage = ui.as_weak();
    std::thread::spawn(move || {
        let outcome = sharing::upload_clip_with_progress(&clip_id, &|stage| {
            let stage = stage.to_string();
            let weak = weak_stage.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_link_url(stage.into());
                }
            });
        });
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            match outcome {
                Ok(share) => {
                    if SHARE_CANCEL.load(std::sync::atomic::Ordering::SeqCst) {
                        let _ = sharing::delete(&share.id);
                        ui.set_library_status("Upload cancelled.".into());
                        return;
                    }
                    if ui.get_share_open() {
                        show_share_dialog(&ui, &clip_id, &share);
                    }
                    ui.set_library_status(format!("Shared at {}.", share.url).into());
                    let _ = reload.send(());
                }
                Err(error) => {
                    ui.set_share_busy(false);
                    if ui.get_share_open() {
                        ui.set_link_url("".into());
                        ui.set_link_status(format!("{error}").into());
                    }
                }
            }
        });
    });
}

/// Start uploading `clip_id` on a worker thread.
///
/// Progress and the resulting link (or the readable error) are written to the
/// sharing panel's message line, the library's status line and the embedded
/// player's status line, so a share is visible from whichever screen started
/// it. Signing out is refused up front instead of waiting for the server.
fn start_share(
    ui: &AppWindow,
    reload: std::sync::mpsc::Sender<()>,
    clip_id: String,
) {
    if ui.get_busy() {
        let note = "Wait for the current sharing step to finish.";
        ui.set_message(note.into());
        ui.set_library_status(note.into());
        if ui.get_player_open() {
            ui.set_player_status(note.into());
        }
        return;
    }
    if !auth::is_signed_in() {
        let note = "Sign in with your Shmingus account to upload clips.";
        ui.set_message(note.into());
        ui.set_library_status(note.into());
        if ui.get_player_open() {
            ui.set_player_status(note.into());
        }
        return;
    }

    ui.set_busy(true);
    let progress = "Uploading the clip to the share server…";
    ui.set_message(progress.into());
    if ui.get_player_open() {
        ui.set_player_status(progress.into());
    }

    let weak = ui.as_weak();
    std::thread::spawn(move || match sharing::upload_clip(&clip_id) {
        Ok(share) => {
            let AccountSnapshot {
                account,
                shares,
                note,
            } = account_snapshot();
            let mut message = format!("Shared at {}.", share.url);
            if let Some(note) = note {
                message.push(' ');
                message.push_str(&note);
            }
            let reload = reload.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                apply_account_state(&ui, &account, shares);
                ui.set_busy(false);
                ui.set_message(message.clone().into());
                ui.set_library_status(message.clone().into());
                if ui.get_player_open() {
                    ui.set_player_status(message.into());
                }
                // The card now shows as shared, so its menu says "Manage
                // share…"; the interface thread reloads the index from this
                // signal because the worker cannot touch the window's state.
                let _ = reload.send(());
            });
        }
        Err(error) => {
            let text = error.to_string();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                ui.set_busy(false);
                ui.set_message(text.clone().into());
                ui.set_library_status(text.clone().into());
                if ui.get_player_open() {
                    ui.set_player_status(text.into());
                }
            });
        }
    });
}

/// Stop playback and put the previous screen back.
fn close_player(
    ui: &AppWindow,
    player: &Rc<RefCell<Option<media::Player>>>,
    timer_slot: &Rc<RefCell<Option<slint::Timer>>>,
) {
    timer_slot.borrow_mut().take();
    player.borrow_mut().take();
    ui.set_player_open(false);
    ui.set_player_playing(false);
    ui.set_player_video(slint::Image::default());
    ui.set_player_status("".into());
    ui.set_player_delete_armed(false);
}

/// Open `clip` in the embedded player.
///
/// The player covers the content area beside the rail, so the route underneath
/// is untouched and closing it returns to that screen. GStreamer still decodes
/// in this process; the timer polls the newest frame and the transport.
fn open_player(
    app: &AppWindow,
    player: &Rc<RefCell<Option<media::Player>>>,
    timer_slot: &Rc<RefCell<Option<slint::Timer>>>,
    clip: Clip,
) {
    timer_slot.borrow_mut().take();
    player.borrow_mut().take();

    let player_handle = match media::Player::start(Path::new(&clip.path)) {
        Ok(player) => player,
        Err(error) => {
            let message = format!("Could not play this clip: {error}");
            app.set_library_status(message.clone().into());
            app.set_player_status(message.into());
            eprintln!("clip player: {error}");
            return;
        }
    };
    *player.borrow_mut() = Some(player_handle);

    app.set_player_clip_id(clip.id.clone().into());
    app.set_player_title(clip.title.clone().into());
    app.set_player_game(clip.game.clone().unwrap_or_default().into());
    app.set_player_meta(
        format!(
            "{} · {} · {}",
            format_duration(clip.duration_ms),
            format_bytes(clip.size_bytes),
            format_relative(&clip)
        )
        .into(),
    );
    app.set_player_recorded(recorded_label(&clip).into());
    app.set_player_resolution(format!("{}×{}", clip.width, clip.height).into());
    app.set_player_size(format_bytes(clip.size_bytes).into());
    app.set_player_path(clip.path.clone().into());
    app.set_player_duration_seconds(clip.duration_ms as f32 / 1000.0);
    app.set_player_poster(poster_for(&clip));
    app.set_player_video(slint::Image::default());
    app.set_player_favorite(clip.favorite);
    app.set_player_muted(false);
    app.set_player_position_label("0:00".into());
    app.set_player_duration_label(media::format_seconds(clip.duration_ms as f64 / 1000.0).into());
    app.set_player_progress(0.0);
    app.set_player_status("".into());
    app.set_player_playing(true);
    app.set_player_delete_armed(false);
    app.set_player_open(true);

    // Keep the transport and the video pane in step with the pipeline.
    let timer = slint::Timer::default();
    {
        let weak = app.as_weak();
        let player_slot = player.clone();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(33),
            move || {
                let Some(ui) = weak.upgrade() else { return };
                let mut slot = player_slot.borrow_mut();
                let Some(player) = slot.as_mut() else { return };

                if let Some(frame) = player.take_frame() {
                    let pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                        &frame.data,
                        frame.width,
                        frame.height,
                    );
                    ui.set_player_video(slint::Image::from_rgba8(pixels));
                }

                match player.state() {
                    Ok(playback) => {
                        ui.set_player_position_label(
                            media::format_seconds(playback.position).into(),
                        );
                        if playback.duration > 0.0 {
                            ui.set_player_duration_label(
                                media::format_seconds(playback.duration).into(),
                            );
                            ui.set_player_progress(
                                (playback.position / playback.duration).clamp(0.0, 1.0) as f32,
                            );
                        }
                        ui.set_player_playing(playback.playing);
                        if ui.get_player_trim_mode() && playback.duration > 0.0 {
                            let start = playback.duration * ui.get_player_trim_start() as f64;
                            let end = playback.duration * ui.get_player_trim_end() as f64;
                            if playback.position < start - 0.15 || playback.position >= end {
                                let _ = player.seek(start);
                            }
                        }
                    }
                    Err(error) => {
                        drop(slot);
                        player_slot.borrow_mut().take();
                        ui.set_player_playing(false);
                        ui.set_player_status(format!("{error}").into());
                    }
                }
            },
        );
    }
    *timer_slot.borrow_mut() = Some(timer);
}



fn summary(clips: &[Clip]) -> String {
    if clips.is_empty() {
        return "Everything you save lands here, ready to trim or export.".into();
    }
    let total: u64 = clips.iter().map(|clip| clip.size_bytes).sum();
    let today = clips.iter().filter(|clip| is_today(clip)).count();
    let noun = if clips.len() == 1 { "clip" } else { "clips" };
    format!(
        "{} {} · {} · {} today",
        clips.len(),
        noun,
        format_bytes(total),
        today
    )
}

fn encoder_label(encoder: EncoderKind) -> &'static str {
    match encoder {
        EncoderKind::Auto => "Auto",
        EncoderKind::Nvenc => "NVENC H.264",
        EncoderKind::X264 => "x264",
    }
}

fn preset_index<T: PartialEq>(options: &[T], value: &T) -> i32 {
    options
        .iter()
        .position(|option| option == value)
        .map(|index| index as i32)
        .unwrap_or(-1)
}

/// Buffer presets shown by the settings segmented control.
fn buffer_preset_index(seconds: u32) -> i32 {
    match seconds {
        15 => 0,
        30 => 1,
        60 => 2,
        120 => 3,
        _ => 4,
    }
}

/// Fill the microphone picker from the audio server.
fn apply_audio_devices(ui: &AppWindow, view: &SettingsView) {
    let devices = crate::backend::settings::list_devices();
    let mut labels = vec!["System default".to_string()];
    let mut selected = 0;
    for device in devices.iter().filter(|device| !device.is_monitor) {
        if view.mic_device.as_deref() == Some(device.id.as_str()) {
            selected = labels.len();
        }
        labels.push(device.label.clone());
    }
    let labels: Vec<slint::SharedString> = labels.into_iter().map(Into::into).collect();
    ui.set_mic_devices(ModelRc::new(VecModel::from(labels)));
    ui.set_mic_device_index(selected as i32);
}

/// Push a settings snapshot into the interface.

/// Rebuild the meter with the current processing, when the Audio page is the
/// one on screen. The bar must show what the recording path produces.
fn restart_meter_if_visible(ui: &AppWindow, view: &SettingsView) {
    if ui.get_route() != 2 || ui.get_settings_section() != 1 {
        return;
    }
    let _ = crate::backend::settings::stop_monitor();
    if let Err(error) = crate::backend::settings::start_mic_monitor(
        view.mic_device.clone(),
        view.mic_noise_suppression,
        view.mic_noise_suppression_level,
    ) {
        eprintln!("the microphone meter could not restart: {error}");
    }
}

fn apply_settings(ui: &AppWindow, view: &SettingsView) {
    let width = if view.max_width == 0 { 1920 } else { view.max_width };
    let height = ((width as f32) * 9.0 / 16.0).round() as u32;

    ui.set_buffer_label(buffer_label(view.buffer_seconds).into());
    ui.set_target_label(format!("{}s", view.buffer_seconds).into());
    ui.set_fps_label(format!("{} fps", view.fps).into());

    let hotkey = format_accelerator(&view.save_clip_hotkey);
    let keys: Vec<&str> = hotkey.split(" + ").collect();
    ui.set_hotkey(hotkey.clone().into());
    ui.set_hotkey_key1(keys.first().copied().unwrap_or("Alt").into());
    ui.set_hotkey_key2(keys.get(1).copied().unwrap_or("C").into());
    ui.set_hotkey_key3(keys.get(2).copied().unwrap_or("").into());

    let key_list = |accelerator: &str| -> ModelRc<slint::SharedString> {
        let parts: Vec<slint::SharedString> = format_accelerator(accelerator)
            .split(" + ")
            .map(|part| part.to_string().into())
            .collect();
        ModelRc::new(VecModel::from(parts))
    };
    ui.set_save_hotkey_keys(key_list(&view.save_clip_hotkey));
    ui.set_toggle_hotkey_keys(key_list(&view.toggle_buffer_hotkey));
    ui.set_mic_hotkey_keys(key_list(&view.toggle_mic_hotkey));

    ui.set_bitrate_mbps(view.bitrate_mbps as f32);
    ui.set_desktop_volume(view.desktop_volume);
    ui.set_mic_volume(view.mic_volume);
    ui.set_mic_auto_gain(view.mic_auto_gain);
    ui.set_mic_noise_suppression(view.mic_noise_suppression);
    ui.set_mic_gate_db(view.mic_gate_db);
    ui.set_start_buffer_on_launch(view.start_buffer_on_launch);
    let games: Vec<CustomGameEntry> = view
        .custom_games
        .iter()
        .map(|game| CustomGameEntry {
            process: game.process.clone().into(),
            name: game.name.clone().into(),
        })
        .collect();
    ui.set_custom_games(ModelRc::new(VecModel::from(games)));

    ui.set_monitor(
        view.capture_monitor
            .clone()
            .unwrap_or_else(|| "No screen selected".into())
            .into(),
    );
    ui.set_mic(
        if view.mic_enabled {
            "Mic on"
        } else {
            "Mic off"
        }
        .into(),
    );
    ui.set_desktop(
        if view.desktop_enabled {
            "Desktop audio on"
        } else {
            "Desktop audio off"
        }
        .into(),
    );
    ui.set_encoder(encoder_label(view.encoder).into());
    ui.set_resolution(format!("{width}×{height}").into());
    ui.set_save_dir(view.save_dir.clone().into());
    ui.set_share_url(view.share_base_url.clone().into());
    ui.set_auto_hint(view.auto_start_on_game);

    let preset = buffer_preset_index(view.buffer_seconds);
    ui.set_buffer_preset(preset);
    ui.set_buffer_custom_open(preset == 4);
    if preset == 4 {
        ui.set_buffer_custom_text(view.buffer_seconds.to_string().into());
    }
    ui.set_fps_preset(preset_index(&[30u32, 60, 120], &view.fps));
    ui.set_max_width_preset(preset_index(&[0u32, 1280, 1920, 2560, 3840], &view.max_width));
    ui.set_encoder_preset(view.encoder.index());

    ui.set_auto_detect(view.auto_detect_games);
    ui.set_start_on_game(view.auto_start_on_game);
    ui.set_save_on_exit(view.save_on_game_exit);
    ui.set_record_mic(view.mic_enabled);
    ui.set_record_desktop(view.desktop_enabled);
    ui.set_tray(view.minimize_to_tray);
    ui.set_launch_at_login(view.launch_at_login);
    ui.set_notifications(view.notify_on_clip);
    ui.set_clip_sound(view.clip_sound);
    ui.set_software_rendering(view.software_rendering);
}

// Sign-in and the account panel ---------------------------------------------

/// What the account panel shows after a refresh, loaded off the UI thread.
struct AccountSnapshot {
    account: Account,
    shares: Vec<ServerShare>,
    /// Why the shares could not be listed, or why this build is too old.
    note: Option<String>,
}

/// The account and, when signed in, the shares the server lists for it.
///
/// The health check and the share list are network calls, so this runs on a
/// worker thread: only this owned snapshot crosses back to the interface.
fn account_snapshot() -> AccountSnapshot {
    let account = auth::account();

    // The server can refuse this build outright; say so before asking for the
    // list, since an old client is not allowed to use it.
    let outdated = match sharing::server_requirement() {
        Ok(requirement) if requirement.required => Some(update_required(&requirement)),
        _ => None,
    };

    if !account.signed_in {
        return AccountSnapshot {
            account,
            shares: Vec::new(),
            note: outdated,
        };
    }
    if let Some(note) = outdated {
        return AccountSnapshot {
            account,
            shares: Vec::new(),
            note: Some(note),
        };
    }
    match sharing::list_account() {
        Ok(shares) => AccountSnapshot {
            account,
            shares,
            note: None,
        },
        Err(error) => AccountSnapshot {
            account,
            shares: Vec::new(),
            note: Some(error.to_string()),
        },
    }
}

/// The message shown when the server will not accept this build.
fn update_required(requirement: &sharing::ServerRequirement) -> String {
    match requirement.min_version.as_deref() {
        Some(minimum) => format!(
            "This share server needs Shmingus Clips {minimum} or newer (this build is {}). \
             Update this build to share clips.",
            requirement.current_version
        ),
        None => format!(
            "This share server needs a newer Shmingus Clips (this build is {}). \
             Update this build to share clips.",
            requirement.current_version
        ),
    }
}

/// Push the account state and its shares into the panel.
/// Download the Authentik profile picture once and show it in the account
/// panel. Failures leave the panel signed out of an avatar, never an error.
fn load_account_avatar(ui: &AppWindow, account: &Account) {
    let Some(url) = account
        .picture
        .clone()
        .filter(|url| url.starts_with("http"))
    else {
        ui.set_account_avatar(slint::Image::default());
        return;
    };
    let weak = ui.as_weak();
    std::thread::Builder::new()
        .name("shmingus-slint-avatar".into())
        .spawn(move || {
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            use std::hash::{Hash, Hasher};
            url.hash(&mut hash);
            let path = std::env::var_os("XDG_CACHE_HOME")
                .map(std::path::PathBuf::from)
                .or_else(|| dirs::cache_dir())
                .unwrap_or_else(std::env::temp_dir)
                .join("shmingus-clips")
                .join(format!("avatar-{:x}.img", hash.finish()));
            let downloaded = std::fs::create_dir_all(path.parent().unwrap_or(&path))
                .and_then(|_| {
                    std::process::Command::new("curl")
                        .args(["-fsSL", "--max-time", "15", "-o"])
                        .arg(&path)
                        .arg(&url)
                        .status()
                })
                .map(|status| status.success())
                .unwrap_or(false);
            if !downloaded {
                return;
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    if let Ok(image) = slint::Image::load_from_path(&path) {
                        ui.set_account_avatar(image);
                    }
                }
            });
        })
        .ok();
}


/// The last self-test's result, so copying a report can reuse it instead of
/// running another encode.
static LAST_SELF_TEST: std::sync::Mutex<Option<crate::backend::selftest::SelfTestReport>> =
    std::sync::Mutex::new(None);
static SELF_TEST_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn store_self_test(report: &crate::backend::selftest::SelfTestReport) {
    if let Ok(mut slot) = LAST_SELF_TEST.lock() {
        *slot = Some(report.clone());
    }
}

fn last_self_test() -> Option<crate::backend::selftest::SelfTestReport> {
    LAST_SELF_TEST.lock().ok().and_then(|slot| slot.clone())
}

fn append_self_test(text: &mut String, report: &crate::backend::selftest::SelfTestReport) {
    text.push_str("\n\n## Self-test\n");
    text.push_str(if report.ok { "passed\n" } else { "failed\n" });
    for step in &report.steps {
        text.push_str(&format!(
            "{} {}: {}\n",
            if step.ok { "OK" } else { "FAIL" },
            step.name,
            step.detail
        ));
    }
    for artifact in &report.artifacts {
        text.push_str(&format!("artifact: {artifact}\n"));
    }
    if let Some(error) = &report.error {
        text.push_str(&format!("error: {error}\n"));
    }
}

fn apply_self_test(ui: &AppWindow, report: &crate::backend::selftest::SelfTestReport) {
    let steps: Vec<SelfTestRow> = report
        .steps
        .iter()
        .map(|step| SelfTestRow {
            name: step.name.clone().into(),
            detail: step.detail.clone().into(),
            ok: step.ok,
        })
        .collect();
    let artifacts: Vec<slint::SharedString> =
        report.artifacts.iter().cloned().map(Into::into).collect();
    ui.set_self_test_busy(false);
    ui.set_self_test_ran(true);
    ui.set_self_test_ok(report.ok);
    ui.set_self_test_error(report.error.clone().unwrap_or_default().into());
    ui.set_self_test_steps(ModelRc::new(VecModel::from(steps)));
    ui.set_self_test_artifacts(ModelRc::new(VecModel::from(artifacts)));
}

/// Copy the finished report and say so, both in the panel and in a toast that
/// cannot be missed.
fn finish_copy(
    handle: slint::Weak<AppWindow>,
    text: String,
    report: crate::backend::selftest::SelfTestReport,
) {
    let copied = crate::backend::diagnostics::copy_to_clipboard(&text);
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = handle.upgrade() else { return };
        apply_self_test(&ui, &report);
        match copied {
            Ok(()) => {
                ui.set_diagnostics_status(
                    "Copied the bug report to the clipboard.".into(),
                );
                ui.set_diagnostics_failed(false);
                ui.set_toast_level("success".into());
                ui.set_toast_message("Bug report copied to the clipboard".into());
                ui.set_toast_visible(true);
            }
            Err(error) => {
                ui.set_diagnostics_status(
                    format!("Could not copy the bug report: {error}").into(),
                );
                ui.set_diagnostics_failed(true);
            }
        }
    });
}


/// The running programs last offered by the custom-game picker, so typing in
/// its search box filters this list instead of rescanning `/proc`.
static RUNNING_PROCESSES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn refresh_running_processes(ui: &AppWindow) {
    let processes = crate::backend::detect::running_processes();
    if let Ok(mut cache) = RUNNING_PROCESSES.lock() {
        *cache = processes.clone();
    }
    set_process_options(ui, &processes);
}

fn filter_running_processes(ui: &AppWindow, query: &str) {
    let query = query.trim().to_lowercase();
    let matches: Vec<String> = match RUNNING_PROCESSES.lock() {
        Ok(cache) => cache
            .iter()
            .filter(|process| query.is_empty() || process.to_lowercase().contains(&query))
            .cloned()
            .collect(),
        Err(_) => Vec::new(),
    };
    set_process_options(ui, &matches);
}

fn set_process_options(ui: &AppWindow, processes: &[String]) {
    let options: Vec<slint::SharedString> = processes.iter().cloned().map(Into::into).collect();
    ui.set_running_processes(ModelRc::new(VecModel::from(options)));
}


/// Ask the update feed whether a newer release exists and fold the answer into
/// the interface. A background check stays quiet while it runs, so the settings
/// page does not flicker every twelve hours.
fn run_update_check(ui: slint::Weak<AppWindow>, manual: bool) {
    let Some(window) = ui.upgrade() else { return };
    if manual {
        window.set_update_status("Checking for a new release…".into());
        window.set_update_failed(false);
        window.set_update_checked(false);
        window.set_update_available(false);
    }
    std::thread::spawn(move || {
        let status = crate::backend::updater::check();
        let (message, failed) = crate::backend::updater::status_message(&status);
        let available_version = match &status {
            Ok(crate::backend::updater::UpdateStatus::Available { version, .. }) => {
                Some(version.clone())
            }
            _ => None,
        };
        let available = available_version.is_some();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade() {
                if manual || available || failed {
                    ui.set_update_status(message.into());
                    ui.set_update_failed(failed);
                }
                ui.set_update_checked(true);
                ui.set_update_available(available);
                ui.set_update_version(available_version.unwrap_or_default().into());
            }
        });
    });
}

fn apply_account_state(ui: &AppWindow, account: &Account, shares: Vec<ServerShare>) {
    ui.set_signed_in(account.signed_in);
    ui.set_account_name(account.display_name().unwrap_or_default().into());
    load_account_avatar(ui, account);
    let items: Vec<ShareItem> = shares
        .into_iter()
        .map(|share| ShareItem {
            id: share.id.into(),
            title: share.title.into(),
            url: share.url.into(),
        })
        .collect();
    ui.set_shares(ModelRc::new(VecModel::from(items)));
}

/// Finish a panel action: show the account, then the note or success message.
fn apply_account(ui: &AppWindow, snapshot: AccountSnapshot, success: &str) {
    let AccountSnapshot {
        account,
        shares,
        note,
    } = snapshot;
    apply_account_state(ui, &account, shares);
    ui.set_busy(false);
    ui.set_message(note.unwrap_or_else(|| success.to_string()).into());
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,shmingus_slint=info"),
    )
    .init();
    crate::backend::runtime::startup_guard_begin();
    crate::backend::runtime::prepare();

    // Diagnostic: check the microphone meter without the window.
    if std::env::args().any(|arg| arg == "--mic-probe") {
        println!("devices: {:?}", crate::backend::settings::list_devices());
        match crate::backend::settings::start_mic_monitor(None, true, 2) {
            Ok(()) => println!("monitor started"),
            Err(error) => {
                println!("monitor error: {error}");
                return Ok(());
            }
        }
        for _ in 0..16 {
            std::thread::sleep(Duration::from_millis(250));
            println!("level: {:?}", crate::backend::settings::mic_level());
        }
        crate::backend::settings::stop_monitor();
        return Ok(());
    }

    let backend = Rc::new(RefCell::new(Backend::new()));
    let settings = backend.borrow().view();
    let clips = crate::backend::library::load_clips();
    let shared = sharing::share_urls();
    let cards: Vec<ClipCardData> = clips
        .iter()
        .map(|clip| card_for(clip, shared.contains_key(&clip.id)))
        .collect();
    let state = Rc::new(RefCell::new(State {
        clips,
        cards,
        recent: Vec::new(),
        query: String::new(),
        sort: 0,
        filter: "all".into(),
    }));

    if crate::backend::runtime::software_rendering_requested()
        || settings.software_rendering
    {
        if let Err(error) = slint::BackendSelector::new()
            .renderer_name("software".into())
            .select()
        {
            eprintln!("software rendering is unavailable: {error}");
        }
    }

    let ui = AppWindow::new()?;
    // The call needs a Slint context, which only exists once the component is
    // created. Setting it before that failed silently, and the window then took
    // its app id from the executable name (`shmingus-slint`), which no desktop
    // entry matches, so KWin drew a generic icon in the window menu.
    if let Err(error) = slint::set_xdg_app_id(crate::backend::runtime::APP_ID) {
        eprintln!("could not set the XDG app id: {error}");
    }
    ui.set_version(format!("v{}", env!("CARGO_PKG_VERSION")).into());
    let theme = backend.borrow().settings.theme();
    ui.invoke_apply_theme(theme as i32);
    apply_settings(&ui, &settings);

    let _single_instance = match crate::backend::desktop::single_instance::start(ui.as_weak()) {
        Ok(crate::backend::desktop::single_instance::Startup::Primary(instance)) => Some(instance),
        Ok(crate::backend::desktop::single_instance::Startup::AlreadyRunning) => return Ok(()),
        Err(error) => {
            eprintln!("single-instance check failed: {error}");
            None
        }
    };
    let _tray = match crate::backend::desktop::tray::start(ui.as_weak()) {
        Ok(tray) => Some(tray),
        Err(error) => {
            eprintln!("tray is unavailable: {error}");
            None
        }
    };
    let close_to_tray = Rc::new(crate::backend::desktop::install_close_to_tray(
        &ui,
        settings.minimize_to_tray,
    ));
    if let Err(error) = crate::backend::desktop::autostart::sync(settings.launch_at_login) {
        eprintln!("could not update the autostart entry: {error}");
    }
    let _compat_note = crate::backend::runtime::take_auto_compat_note();

    crate::backend::detect::start();

    let startup_guard = slint::Timer::default();
    startup_guard.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(5),
        || crate::backend::runtime::startup_guard_commit(),
    );

    // The Authentik session is stored locally, so the account name can appear
    // before the window is shown. The share list needs the server and loads in
    // the background once the interface is running.
    let account = auth::account();
    ui.set_signed_in(account.signed_in);
    ui.set_account_name(account.display_name().unwrap_or_default().into());
    if account.signed_in {
        // Pick up the profile picture (and any renamed account) without
        // making the person sign in again.
        let weak = ui.as_weak();
        std::thread::Builder::new()
            .name("shmingus-slint-profile".into())
            .spawn(move || {
                if let Ok(account) = auth::refresh_profile() {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_account_name(
                                account.display_name().unwrap_or_default().into(),
                            );
                            load_account_avatar(&ui, &account);
                        }
                    });
                }
            })
            .ok();
    }
    ui.set_mic_on(settings.mic_enabled);
    ui.set_desktop_on(settings.desktop_enabled);
    ui.set_sharing_enabled(!settings.share_base_url.trim().is_empty());
    apply_audio_devices(&ui, &settings);

    if settings.share_base_url.trim().is_empty() {
        ui.set_required_version_visible(false);
    } else {
        let handle = ui.as_weak();
        std::thread::spawn(move || {
            if let Ok(requirement) = sharing::server_requirement() {
                if requirement.required {
                    let message = format!(
                        "This build ({}) is older than the share server's minimum ({}). Update before uploading.",
                        requirement.current_version,
                        requirement.min_version.unwrap_or_default()
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = handle.upgrade() {
                            ui.set_required_version_message(message.into());
                            ui.set_required_version_visible(true);
                        }
                    });
                }
            }
        });
    }

    // Diagnostics: run the environment checks once and hand the real results
    // to the panel instead of hardcoded ticks.
    let environment = crate::backend::diagnostics::environment_report();
    let required_failures = environment
        .iter()
        .filter(|check| check.required && !check.ok)
        .count();
    let diagnostic_checks: Vec<DiagnosticRow> = environment
            .into_iter()
            .map(|check| DiagnosticRow {
                label: check.label.into(),
                detail: check.detail.into(),
                ok: check.ok,
                required: check.required,
            })
            .collect();
    ui.set_diagnostic_checks(ModelRc::new(VecModel::from(diagnostic_checks)));

    if settings.capture_monitor.is_none() || required_failures > 0 {
        let message = if required_failures > 0 {
            format!("{required_failures} required capture dependency missing. Open Capture to fix it.")
        } else {
            "Choose the screen to record before starting the replay buffer.".to_string()
        };
        ui.set_onboarding_visible(true);
        ui.set_onboarding_message(message.into());
    }

    {
        let mut state = state.borrow_mut();
        apply_library(&ui, &mut state);
    }

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--library") {
        ui.set_route(1);
    }
    if let Some(position) = args.iter().position(|arg| arg == "--settings") {
        ui.set_route(2);
        if let Some(section) = args
            .get(position + 1)
            .and_then(|value| value.parse::<i32>().ok())
        {
            ui.set_settings_section(section);
            // Opening straight on the Audio page has to start the meter the
            // same way the sidebar does, or the sensitivity bar reads
            // "no signal" forever.
            if section == 1 {
                let view = backend.borrow().view();
                apply_audio_devices(&ui, &view);
                if let Err(error) =
                    crate::backend::settings::start_mic_monitor(
                        view.mic_device.clone(),
                        view.mic_noise_suppression,
                        view.mic_noise_suppression_level,
                    )
                {
                    eprintln!("the microphone meter could not start: {error}");
                }
            }
        }
    }

    // Navigation --------------------------------------------------------------

    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_navigate(move |route| {
        if let Some(ui) = weak.upgrade() {
            ui.set_route(route);
            if route != 2 {
                crate::backend::settings::stop_monitor();
                ui.set_mic_level_live(false);
            } else if ui.get_settings_section() == 1 {
                // Coming back to Settings that was left on the Audio page does
                // not go through the sidebar handler, so the meter has to be
                // restarted here or the bar freezes.
                let view = shared.borrow().view();
                apply_audio_devices(&ui, &view);
                if let Err(error) = crate::backend::settings::start_mic_monitor(
                    view.mic_device.clone(),
                    view.mic_noise_suppression,
                    view.mic_noise_suppression_level,
                ) {
                    eprintln!("the microphone meter could not start: {error}");
                }
                ui.set_mic_level_live(true);
            }
        }
    });

    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_settings_go(move |section| {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_settings_section(section);
        if section == 0 {
            // Fresh process list every time the Capture page opens, so the
            // custom-game picker shows what is running right now.
            refresh_running_processes(&ui);
        }
        if section == 1 {
            let view = shared.borrow().view();
            apply_audio_devices(&ui, &view);
            if let Err(error) =
                crate::backend::settings::start_mic_monitor(
                    view.mic_device.clone(),
                    view.mic_noise_suppression,
                    view.mic_noise_suppression_level,
                )
            {
                eprintln!("the microphone meter could not start: {error}");
            }
            ui.set_mic_level_live(true);
        } else {
            crate::backend::settings::stop_monitor();
            ui.set_mic_level_live(false);
        }
    });

    let weak = ui.as_weak();
    let shared_state = state.clone();
    ui.on_rename_submit(move |title| {
        let Some(ui) = weak.upgrade() else { return };
        let id = ui.get_rename_id().to_string();
        let title = title.trim().to_string();
        if id.is_empty() || title.is_empty() {
            return;
        }
        match library::rename_clip(&id, &title) {
            Ok(updated) => {
                ui.set_rename_open(false);
                if ui.get_player_open() {
                    ui.set_player_title(updated.title.into());
                }
                if let Ok(mut state) = shared_state.try_borrow_mut() {
                    apply_library(&ui, &mut state);
                }
            }
            Err(error) => ui.set_library_status(format!("Could not rename the clip: {error}").into()),
        }
    });

    let weak = ui.as_weak();
    let shared_state = state.clone();
    ui.on_trim_submit(move |start_frac, end_frac| {
        let Some(ui) = weak.upgrade() else { return };
        let id = ui.get_trim_id().to_string();
        if id.is_empty() {
            return;
        }
        let duration = library::find(&id).map(|clip| clip.duration_ms).unwrap_or(0);
        if duration == 0 {
            ui.set_library_status("Could not read the clip duration.".into());
            return;
        }
        let start_ms = (start_frac.max(0.0).min(1.0) as f64 * duration as f64) as u64;
        let end_ms = (end_frac.max(0.0).min(1.0) as f64 * duration as f64) as u64;
        match library::trim_clip(&id, start_ms, end_ms) {
            Ok(clip) => {
                ui.set_trim_open(false);
                if let Ok(mut state) = shared_state.try_borrow_mut() {
                    apply_library(&ui, &mut state);
                }
                ui.set_library_status(format!("Saved {}.", clip.title).into());
            }
            Err(error) => ui.set_library_status(format!("Could not trim the clip: {error}").into()),
        }
    });

    let weak = ui.as_weak();
    ui.on_trim_cancel(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_trim_open(false);
        }
    });

    let weak = ui.as_weak();
    ui.on_rename_cancel(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_rename_open(false);
        }
    });

    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_settings_reset(move || {
        let Some(ui) = weak.upgrade() else { return };
        let mut backend = shared.borrow_mut();
        match backend.settings.reset_to_defaults() {
            Ok(()) => {
                let view = backend.view();
                apply_settings(&ui, &view);
                ui.set_library_status("Settings reset to defaults.".into());
            }
            Err(error) => ui.set_library_status(format!("Could not reset settings: {error}").into()),
        }
    });

    let weak = ui.as_weak();
    ui.on_open_diagnostics(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_route(2);
            ui.set_settings_section(7);
        }
    });

    // Capture (stubs until the capture task) ---------------------------------

    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_toggle_buffer(move || {
        let Some(ui) = weak.upgrade() else { return };
        if let Err(error) = shared.borrow_mut().toggle_buffer() {
            ui.set_library_status(format!("Could not change the replay buffer: {error}").into());
        }
        // The capture status bridge updates the button and meter from the
        // engine's real state, so stopping never flashes a fake state.
    });

    let shared = backend.clone();
    let weak = ui.as_weak();
    ui.on_save_clip(move || {
        let Some(ui) = weak.upgrade() else { return };
        if let Err(error) = shared.borrow_mut().save_clip() {
            ui.set_library_status(format!("Could not save a clip: {error}").into());
        }
    });

    // Every Share button (library card menu, dashboard card menu, player)
    // emits this one callback. An upload can take minutes on a slow
    // connection, so `start_share` moves it off the interface thread and
    // reports the link or the reason it could not be made. A finished upload
    // sends on this channel so the index reloads on the interface thread.
    let (share_tx, share_rx) = std::sync::mpsc::channel::<()>();
    let weak = ui.as_weak();
    let share_signal = share_tx.clone();
    ui.on_share_clip(move |clip_id| {
        let Some(ui) = weak.upgrade() else { return };
        manage_share(&ui, share_signal.clone(), clip_id.to_string());
    });

    let weak = ui.as_weak();
    ui.on_share_close(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_share_open(false);
            ui.set_link_status("".into());
        }
    });

    let weak = ui.as_weak();
    ui.on_share_copy(move |text| {
        let text = text.to_string();
        let weak = weak.clone();
        std::thread::spawn(move || {
            let outcome = crate::backend::diagnostics::copy_to_clipboard(&text);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                match outcome {
                    Ok(()) => ui.set_link_status("Copied.".into()),
                    Err(error) => ui.set_link_status(format!("{error}").into()),
                }
            });
        });
    });

    let weak = ui.as_weak();
    ui.on_share_open_browser(move || {
        if let Some(ui) = weak.upgrade() {
            let url = ui.get_link_url().to_string();
            if !url.is_empty() {
                let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
            }
        }
    });

    let weak = ui.as_weak();
    ui.on_share_cancel_upload(move || {
        if let Some(ui) = weak.upgrade() {
            SHARE_CANCEL.store(true, std::sync::atomic::Ordering::SeqCst);
            ui.set_share_open(false);
            ui.set_share_busy(false);
            ui.set_link_status("".into());
            ui.set_library_status("Upload cancelled.".into());
        }
    });

    let weak = ui.as_weak();
    ui.on_share_remove(move || {
        let Some(ui) = weak.upgrade() else { return };
        let id = ui.get_link_id().to_string();
        if id.is_empty() {
            return;
        }
        ui.set_share_busy(true);
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let outcome = sharing::delete(&id);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                ui.set_share_busy(false);
                match outcome {
                    Ok(()) => {
                        ui.set_share_open(false);
                        ui.set_link_status("".into());
                        ui.set_library_status("Removed the share from the server.".into());
                    }
                    Err(error) => ui.set_link_status(format!("{error}").into()),
                }
            });
        });
    });

    let shared = backend.clone();
    ui.on_choose_screen(move || {
        let _ = shared.borrow_mut().choose_screen();
    });

    // Settings ----------------------------------------------------------------

    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_buffer_preset_selected(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let mut backend = shared.borrow_mut();
        if index == 4 {
            let view = backend.view();
            ui.set_buffer_custom_open(true);
            ui.set_buffer_custom_text(view.buffer_seconds.to_string().into());
            ui.set_route(2);
            ui.set_settings_section(0);
            return;
        }
        let Some(seconds) = [15u32, 30, 60, 120]
            .get(index.max(0) as usize)
            .copied()
        else {
            return;
        };
        if backend.settings.set_buffer_seconds(seconds).is_ok() {
            let view = backend.view();
            apply_settings(&ui, &view);
        }
    });

    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_buffer_custom_edited(move |text| {
        let Ok(seconds) = text.trim().parse::<u32>() else {
            return;
        };
        if !(5..=300).contains(&seconds) {
            return;
        }
        let Some(ui) = weak.upgrade() else { return };
        let mut backend = shared.borrow_mut();
        if backend.settings.set_buffer_seconds(seconds).is_ok() {
            let view = backend.view();
            apply_settings(&ui, &view);
        }
    });

    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_fps_selected(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(fps) = [30u32, 60, 120].get(index.max(0) as usize).copied() else {
            return;
        };
        let mut backend = shared.borrow_mut();
        if backend.settings.set_fps(fps).is_ok() {
            let view = backend.view();
            apply_settings(&ui, &view);
        }
    });

    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_max_width_selected(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(width) = [0u32, 1280, 1920, 2560, 3840]
            .get(index.max(0) as usize)
            .copied()
        else {
            return;
        };
        let mut backend = shared.borrow_mut();
        if backend.settings.set_max_width(width).is_ok() {
            let view = backend.view();
            apply_settings(&ui, &view);
        }
    });

    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_encoder_selected(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let encoder = match index {
            0 => EncoderKind::Auto,
            1 => EncoderKind::Nvenc,
            2 => EncoderKind::X264,
            _ => return,
        };
        let mut backend = shared.borrow_mut();
        if backend.settings.set_encoder(encoder).is_ok() {
            let view = backend.view();
            apply_settings(&ui, &view);
        }
    });

    let shared = backend.clone();
    ui.on_share_url_changed(move |url| {
        let _ = shared.borrow_mut().settings.set_share_base_url(&url);
    });

    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_choose_folder(move || {
        let Some(ui) = weak.upgrade() else { return };
        let mut backend = shared.borrow_mut();
        let folder = match backend.choose_folder() {
            Ok(Some(folder)) => folder,
            Ok(None) => return,
            Err(error) => {
                eprintln!("choose folder: {error}");
                return;
            }
        };
        let path = folder.to_string_lossy().into_owned();
        if backend.settings.set_save_dir(&path).is_ok() {
            let view = backend.view();
            apply_settings(&ui, &view);
        }
    });

    // The folder field is typed directly; it goes through the same settings
    // call (and therefore the same validation) as the folder picker.
    let weak = ui.as_weak();
    let shared = backend.clone();
    ui.on_save_dir_changed(move |path| {
        let Some(ui) = weak.upgrade() else { return };
        let path = path.trim().to_owned();
        if path.is_empty() {
            return;
        }
        let mut backend = shared.borrow_mut();
        if backend.settings.set_save_dir(&path).is_ok() {
            let view = backend.view();
            apply_settings(&ui, &view);
        } else {
            eprintln!("save folder: could not use {path}");
        }
    });

    let shared = backend.clone();
    ui.on_theme_changed(move |theme| {
        let _ = shared.borrow_mut().settings.set_theme(theme.clamp(0, 3) as usize);
    });

    let shared = backend.clone();
    ui.on_change_hotkey(move |index| {
        let action = match index {
            0 => HotkeyAction::SaveClip,
            1 => HotkeyAction::ToggleBuffer,
            2 => HotkeyAction::ToggleMic,
            _ => return,
        };
        let _ = shared.borrow_mut().change_hotkey(action);
    });

    // Sign-in waits up to five minutes for the browser callback, so it runs on
    // a worker thread and its result is applied on the interface thread.
    let weak = ui.as_weak();
    ui.on_sign_in(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_busy() {
            return;
        }
        ui.set_busy(true);
        ui.set_message("Opening your browser to sign in with Authentik…".into());

        let handle = weak.clone();
        std::thread::spawn(move || match auth::sign_in() {
            Ok(()) => {
                let snapshot = account_snapshot();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = handle.upgrade() else { return };
                    let message = match snapshot.account.display_name() {
                        Some(name) => format!("Signed in as {name}."),
                        None => "Signed in.".to_string(),
                    };
                    apply_account(&ui, snapshot, &message);
                });
            }
            Err(error) => {
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = handle.upgrade() else { return };
                    ui.set_busy(false);
                    ui.set_message(format!("Sign-in failed: {error}").into());
                });
            }
        });
    });

    let weak = ui.as_weak();
    ui.on_sign_out(move || {
        let Some(ui) = weak.upgrade() else { return };
        // A background refresh would otherwise re-apply the old account after
        // this clears it.
        if ui.get_busy() {
            return;
        }
        match auth::sign_out() {
            Ok(()) => {
                ui.set_signed_in(false);
                ui.set_account_name("".into());
                ui.set_busy(false);
                ui.set_shares(ModelRc::new(VecModel::from(Vec::<ShareItem>::new())));
                ui.set_message(
                    "Signed out. Uploads are refused until you sign in again.".into(),
                );
            }
            Err(error) => {
                ui.set_busy(false);
                ui.set_message(format!("Could not sign out: {error}").into());
            }
        }
    });

    let weak = ui.as_weak();
    ui.on_test_server(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_share_test_busy() {
            return;
        }
        ui.set_share_test_busy(true);
        ui.set_share_test_status("Testing the share server…".into());
        let handle = ui.as_weak();
        std::thread::spawn(move || {
            let outcome = sharing::server_requirement();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = handle.upgrade() else { return };
                ui.set_share_test_busy(false);
                let message = match outcome {
                    Ok(requirement) => {
                        let server = requirement
                            .server_version
                            .clone()
                            .unwrap_or_else(|| "unknown".into());
                        let minimum = requirement
                            .min_version
                            .clone()
                            .unwrap_or_else(|| "none".into());
                        if requirement.required {
                            format!(
                                "Server {server} is reachable, but it requires client {minimum}. This build is too old."
                            )
                        } else {
                            format!(
                                "Server {server} is reachable. Minimum client: {minimum}."
                            )
                        }
                    }
                    Err(error) => format!("Could not reach the server: {error}"),
                };
                ui.set_share_test_status(message.into());
            });
        });
    });

    let weak = ui.as_weak();
    ui.on_refresh_shares(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_busy() {
            return;
        }
        if !ui.get_signed_in() {
            ui.set_message("Sign in with your Shmingus account to see your shares.".into());
            return;
        }
        ui.set_busy(true);
        ui.set_message("Refreshing your shared clips…".into());

        let handle = weak.clone();
        std::thread::spawn(move || {
            let snapshot = account_snapshot();
            let success = if snapshot.note.is_some() {
                ""
            } else {
                "Shared clips updated."
            };
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = handle.upgrade() else { return };
                apply_account(&ui, snapshot, success);
            });
        });
    });

    let weak = ui.as_weak();
    ui.on_remove_share(move |share_id| {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_busy() {
            return;
        }
        let share_id = share_id.to_string();
        ui.set_busy(true);
        ui.set_message("Removing the shared clip…".into());

        let handle = weak.clone();
        std::thread::spawn(move || match sharing::delete(&share_id) {
            Ok(()) => {
                let snapshot = account_snapshot();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = handle.upgrade() else { return };
                    apply_account(&ui, snapshot, "Removed the shared clip.");
                });
            }
            Err(error) => {
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = handle.upgrade() else { return };
                    ui.set_busy(false);
                    ui.set_message(format!("Could not remove the shared clip: {error}").into());
                });
            }
        });
    });

    let weak = ui.as_weak();
    ui.on_check_updates(move || {
        run_update_check(weak.clone(), true);
    });

    let weak = ui.as_weak();
    ui.on_install_update(move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_update_busy(true);
        ui.set_update_status("Preparing the update…".into());
        ui.set_update_failed(false);
        let handle = ui.as_weak();
        std::thread::spawn(move || {
            let stage_handle = handle.clone();
            let outcome = crate::backend::updater::check().and_then(|status| {
                crate::backend::updater::install(&status, &|message| {
                    let message = message.to_string();
                    let stage = stage_handle.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = stage.upgrade() {
                            ui.set_update_status(message.into());
                        }
                    });
                })
            });
            if let Err(error) = outcome {
                let text = format!("Could not install the update: {error}");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = handle.upgrade() {
                        ui.set_update_busy(false);
                        ui.set_update_status(text.into());
                        ui.set_update_failed(true);
                    }
                });
            }
        });
    });

    let weak = ui.as_weak();
    ui.on_copy_report(move || {
        let Some(ui) = weak.upgrade() else { return };
        // Keep whatever self-test already ran: collecting a report is not a
        // reason to encode another test clip. Run it once only if there is
        // nothing to reuse.
        if let Some(report) = last_self_test() {
            ui.set_diagnostics_status("Collecting the bug report…".into());
            ui.set_diagnostics_failed(false);
            let handle = ui.as_weak();
            std::thread::spawn(move || {
                let mut text = match crate::backend::diagnostics::collect_bug_report() {
                    Ok(text) => text,
                    Err(error) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = handle.upgrade() {
                                ui.set_self_test_busy(false);
                                ui.set_diagnostics_status(
                                    format!("Could not collect the report: {error}").into(),
                                );
                                ui.set_diagnostics_failed(true);
                            }
                        });
                        return;
                    }
                };
                append_self_test(&mut text, &report);
                finish_copy(handle, text, report);
            });
            return;
        }
        if SELF_TEST_RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
            ui.set_diagnostics_status("The self-test is already running…".into());
            return;
        }
        ui.set_diagnostics_status("Running the self-test and collecting the report…".into());
        ui.set_diagnostics_failed(false);
        ui.set_self_test_busy(true);
        let handle = ui.as_weak();
        std::thread::spawn(move || {
            let mut text = match crate::backend::diagnostics::collect_bug_report() {
                Ok(text) => text,
                Err(error) => {
                    SELF_TEST_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = handle.upgrade() {
                            ui.set_self_test_busy(false);
                            ui.set_diagnostics_status(
                                format!("Could not collect the report: {error}").into(),
                            );
                            ui.set_diagnostics_failed(true);
                        }
                    });
                    return;
                }
            };
            let report = crate::backend::selftest::run();
            SELF_TEST_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
            store_self_test(&report);
            append_self_test(&mut text, &report);
            finish_copy(handle, text, report);
        });
    });

    let weak = ui.as_weak();
    ui.on_run_self_test(move || {
        let Some(ui) = weak.upgrade() else { return };
        if SELF_TEST_RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        ui.set_self_test_busy(true);
        ui.set_self_test_error("".into());
        let handle = ui.as_weak();
        std::thread::spawn(move || {
            let report = crate::backend::selftest::run();
            SELF_TEST_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
            store_self_test(&report);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = handle.upgrade() {
                    apply_self_test(&ui, &report);
                }
            });
        });
    });

    // Parity controls --------------------------------------------------------

    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_bitrate_changed(move |value| {
            let Some(ui) = weak.upgrade() else { return };
            let mbps = value.round().clamp(2.0, 100.0) as u32;
            let mut backend = shared.borrow_mut();
            if backend.settings.set_bitrate_mbps(mbps).is_ok() {
                let view = backend.view();
                apply_settings(&ui, &view);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_desktop_volume_changed(move |value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            if backend.settings.set_desktop_volume(value.clamp(0.0, 2.0)).is_ok() {
                let view = backend.view();
                apply_settings(&ui, &view);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_mic_volume_changed(move |value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            if backend.settings.set_mic_volume(value.clamp(0.0, 2.0)).is_ok() {
                let view = backend.view();
                apply_settings(&ui, &view);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_mic_gate_db_changed(move |value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            if backend.settings.set_mic_gate_db(value).is_ok() {
                let view = backend.view();
                apply_settings(&ui, &view);
            }
            // Live: no pipeline restart while the marker is dragged.
            if let Err(error) = crate::backend::capture::set_mic_gate_db(value) {
                ui.set_library_status(format!("Could not set the microphone gate: {error}").into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_mic_noise_suppression_changed(move |value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            if backend.settings.set_mic_noise_suppression(value).is_ok() {
                let view = backend.view();
                apply_settings(&ui, &view);
                restart_meter_if_visible(&ui, &view);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_mic_auto_gain_changed(move |value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            if backend.settings.set_mic_auto_gain(value).is_ok() {
                let view = backend.view();
                apply_settings(&ui, &view);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_start_buffer_on_launch_changed(move |value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            if backend.settings.set_start_buffer_on_launch(value).is_ok() {
                let view = backend.view();
                apply_settings(&ui, &view);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_mic_device_selected(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            let devices: Vec<_> = crate::backend::settings::list_devices()
                .into_iter()
                .filter(|device| !device.is_monitor)
                .collect();
            let device = if index <= 0 {
                None
            } else {
                devices.get((index - 1) as usize).map(|device| device.id.clone())
            };
            if backend.settings.set_mic_device(device.as_deref()).is_ok() {
                let view = backend.view();
                apply_settings(&ui, &view);
                apply_audio_devices(&ui, &view);
                if ui.get_settings_section() == 1 {
                    let _ = crate::backend::settings::stop_monitor();
                    let _ = crate::backend::settings::start_mic_monitor(
                        view.mic_device.clone(),
                        view.mic_noise_suppression,
                        view.mic_noise_suppression_level,
                    );
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_custom_game_process_edited(move |index, text| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            let mut games = backend.view().custom_games;
            if let Some(game) = games.get_mut(index as usize) {
                game.process = text.to_string();
                if backend.settings.set_custom_games(&games).is_ok() {
                    let view = backend.view();
                    apply_settings(&ui, &view);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_custom_game_name_edited(move |index, text| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            let mut games = backend.view().custom_games;
            if let Some(game) = games.get_mut(index as usize) {
                game.name = text.to_string();
                if backend.settings.set_custom_games(&games).is_ok() {
                    let view = backend.view();
                    apply_settings(&ui, &view);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_custom_game_added(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            if backend.settings.add_custom_game("new-game.exe", "New game").is_ok() {
                let view = backend.view();
                apply_settings(&ui, &view);
            }
        });
    }
    {
        // Picking a running program adds it with the process name as both the
        // match and the label, and refreshes the list so it disappears from the
        // picker.
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_custom_game_add_process(move |process| {
            let Some(ui) = weak.upgrade() else { return };
            let process = process.trim().to_string();
            if process.is_empty() {
                return;
            }
            let mut backend = shared.borrow_mut();
            if backend
                .settings
                .add_custom_game(&process, &process)
                .is_ok()
            {
                let view = backend.view();
                apply_settings(&ui, &view);
                refresh_running_processes(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_refresh_processes(move || {
            if let Some(ui) = weak.upgrade() {
                refresh_running_processes(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_filter_processes(move |text| {
            if let Some(ui) = weak.upgrade() {
                filter_running_processes(&ui, &text);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_custom_game_removed(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            let process = backend
                .view()
                .custom_games
                .get(index as usize)
                .map(|game| game.process.clone());
            if let Some(process) = process {
                if backend.settings.remove_custom_game(&process).is_ok() {
                    let view = backend.view();
                    apply_settings(&ui, &view);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_desktop_audio_changed(move |value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            if backend.settings.set_desktop_enabled(value).is_ok() {
                let view = backend.view();
                apply_settings(&ui, &view);
            }
            // Mute the track in place: a restart would clear the buffer.
            if let Err(error) = capture::set_desktop_enabled(value) {
                ui.set_library_status(format!("Could not set the desktop audio: {error}").into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_toggle_mic(move || {
            let Some(ui) = weak.upgrade() else { return };
            let enabled = {
                let mut backend = shared.borrow_mut();
                let enabled = !backend.settings.view().mic_enabled;
                let _ = backend.settings.set_mic_enabled(enabled);
                enabled
            };
            // Mute the track in place: a restart would clear the buffer.
            if let Err(error) = capture::set_mic_enabled(enabled) {
                ui.set_library_status(format!("Could not set the microphone: {error}").into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_open_capture_settings(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_route(2);
                ui.set_settings_section(0);
            }
        });
        let weak = ui.as_weak();
        ui.on_open_sharing_settings(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_route(2);
                ui.set_settings_section(4);
            }
        });
        let weak = ui.as_weak();
        ui.on_dismiss_update(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_update_available(false);
            }
        });
        let weak = ui.as_weak();
        ui.on_dismiss_toast(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_visible(false);
            }
        });
        let weak = ui.as_weak();
        ui.on_onboarding_action(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_route(2);
                ui.set_settings_section(0);
            }
        });
        let weak = ui.as_weak();
        ui.on_dismiss_onboarding(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_onboarding_visible(false);
            }
        });
        let weak = ui.as_weak();
        let shared_state = state.clone();
        ui.on_library_clear_filters(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut state = shared_state.borrow_mut();
            state.query.clear();
            state.filter = "all".into();
            ui.set_query("".into());
            refresh(&ui, &mut state);
        });
    }

    // Setting toggles ---------------------------------------------------------

    macro_rules! wire_toggle {
        ($handler:ident, $setter:ident) => {{
            let weak = ui.as_weak();
            let shared = backend.clone();
            ui.$handler(move |value| {
                let Some(ui) = weak.upgrade() else { return };
                let mut backend = shared.borrow_mut();
                if backend.settings.$setter(value).is_ok() {
                    let view = backend.view();
                    apply_settings(&ui, &view);
                }
            });
        }};
    }

    wire_toggle!(on_auto_detect_changed, set_auto_detect_games);
    wire_toggle!(on_start_on_game_changed, set_auto_start_on_game);
    wire_toggle!(on_save_on_exit_changed, set_save_on_game_exit);
    wire_toggle!(on_record_mic_changed, set_mic_enabled);
    wire_toggle!(on_record_desktop_changed, set_desktop_enabled);
    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        let close = close_to_tray.clone();
        ui.on_tray_changed(move |value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            if backend.settings.set_minimize_to_tray(value).is_ok() {
                close.set_enabled(value);
                let view = backend.view();
                apply_settings(&ui, &view);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let shared = backend.clone();
        ui.on_launch_at_login_changed(move |value| {
            let Some(ui) = weak.upgrade() else { return };
            let mut backend = shared.borrow_mut();
            if backend.settings.set_launch_at_login(value).is_ok() {
                if let Err(error) = crate::backend::desktop::autostart::sync(value) {
                    eprintln!("could not update the autostart entry: {error}");
                }
                let view = backend.view();
                apply_settings(&ui, &view);
            }
        });
    }
    wire_toggle!(on_notifications_changed, set_notify_on_clip);
    wire_toggle!(on_clip_sound_changed, set_clip_sound);
    wire_toggle!(on_software_rendering_changed, set_software_rendering);

    // Library -----------------------------------------------------------------

    let weak = ui.as_weak();
    let shared = state.clone();
    ui.on_search(move |text| {
        let Some(ui) = weak.upgrade() else { return };
        let mut state = shared.borrow_mut();
        state.query = text.to_string();
        refresh(&ui, &mut state);
    });

    let weak = ui.as_weak();
    let shared = state.clone();
    ui.on_sort_clicked(move || {
        let Some(ui) = weak.upgrade() else { return };
        let mut state = shared.borrow_mut();
        state.sort = (state.sort + 1) % SORT_LABELS.len();
        refresh(&ui, &mut state);
    });

    let weak = ui.as_weak();
    let shared = state.clone();
    ui.on_filter_clicked(move |key| {
        let Some(ui) = weak.upgrade() else { return };
        let mut state = shared.borrow_mut();
        state.filter = key.to_string();
        refresh(&ui, &mut state);
    });

    let shared = backend.clone();
    ui.on_open_folder(move || {
        let folder = shared.borrow().view().save_dir;
        let _ = std::process::Command::new("xdg-open").arg(&folder).spawn();
    });

    // Refresh the account and its shared clips once the interface is running.
    // The health check and the list are network calls, so they stay off the
    // interface thread; a signed-out panel stays quiet.
    {
        let handle = ui.as_weak();
        std::thread::spawn(move || {
            let snapshot = account_snapshot();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = handle.upgrade() else { return };
                // The person may already have started a sign-in; never let the
                // slower startup read overwrite that.
                if ui.get_busy() {
                    return;
                }
                apply_account(&ui, snapshot, "");
            });
        });
    }

    // Clip cards and the player ------------------------------------------------

    let player: Rc<RefCell<Option<media::Player>>> = Rc::new(RefCell::new(None));
    let player_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));

    // The embedded player's controls. The player lives in the main window, so
    // these handlers are wired once and act on that window.
    {
        let weak = ui.as_weak();
        let player_slot = player.clone();
        let timer_slot = player_timer.clone();
        ui.on_player_dismissed(move || {
            if let Some(ui) = weak.upgrade() {
                close_player(&ui, &player_slot, &timer_slot);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let player_slot = player.clone();
        ui.on_player_toggle_play(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut slot = player_slot.borrow_mut();
            let Some(player) = slot.as_mut() else { return };
            match player.toggle_pause() {
                Ok(paused) => ui.set_player_playing(!paused),
                Err(error) => ui.set_player_status(format!("{error}").into()),
            }
        });
    }

    {
        let player_slot = player.clone();
        ui.on_player_seek(move |ratio| {
            let mut slot = player_slot.borrow_mut();
            let Some(player) = slot.as_mut() else { return };
            if let Ok(duration) = player.duration() {
                let seconds = (ratio as f64).clamp(0.0, 1.0) * duration;
                let _ = player.seek(seconds);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let shared_state = state.clone();
        ui.on_player_favorite_toggled(move || {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui.get_player_clip_id().to_string();
            if id.is_empty() {
                return;
            }
            match library::toggle_favorite(&id) {
                Ok(updated) => {
                    ui.set_player_favorite(updated.favorite);
                    if let Ok(mut state) = shared_state.try_borrow_mut() {
                        apply_library(&ui, &mut state);
                    }
                }
                Err(error) => ui.set_player_status(format!("{error}").into()),
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_player_rename_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui.get_player_clip_id().to_string();
            if id.is_empty() {
                return;
            }
            ui.set_rename_id(id.into());
            ui.set_rename_title(ui.get_player_title());
            ui.set_rename_open(true);
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_player_export_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui.get_player_clip_id().to_string();
            if id.is_empty() {
                return;
            }
            match library::export_via_dialog(&id) {
                Ok(Some(path)) => ui.set_player_status(format!("Exported to {path}").into()),
                Ok(None) => {}
                Err(error) => ui.set_player_status(format!("{error}").into()),
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_player_trim_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_player_clip_id().is_empty() {
                return;
            }
            ui.set_player_trim_start(0.0);
            ui.set_player_trim_end(1.0);
            ui.set_player_trim_mode(true);
        });

        let weak = ui.as_weak();
        ui.on_player_trim_cancel(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_player_trim_mode(false);
            }
        });

        let weak = ui.as_weak();
        let player_slot = player.clone();
        ui.on_player_toggle_mute(move || {
            let Some(ui) = weak.upgrade() else { return };
            let slot = player_slot.borrow();
            let Some(player) = slot.as_ref() else { return };
            let muted = !player.muted();
            if player.set_muted(muted).is_ok() {
                ui.set_player_muted(muted);
            }
        });

        let weak = ui.as_weak();
        let shared_state = state.clone();
        ui.on_player_trim_confirm(move || {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui.get_player_clip_id().to_string();
            if id.is_empty() {
                return;
            }
            let duration = library::find(&id).map(|clip| clip.duration_ms).unwrap_or(0);
            if duration == 0 {
                ui.set_player_status("Could not read the clip duration.".into());
                return;
            }
            let start_ms = (ui.get_player_trim_start().max(0.0).min(1.0) as f64 * duration as f64) as u64;
            let end_ms = (ui.get_player_trim_end().max(0.0).min(1.0) as f64 * duration as f64) as u64;
            match library::trim_clip(&id, start_ms, end_ms) {
                Ok(clip) => {
                    ui.set_player_trim_mode(false);
                    if let Ok(mut state) = shared_state.try_borrow_mut() {
                        apply_library(&ui, &mut state);
                    }
                    ui.set_library_status(format!("Saved {}.", clip.title).into());
                }
                Err(error) => ui.set_player_status(format!("Could not trim the clip: {error}").into()),
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_player_reveal_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui.get_player_clip_id().to_string();
            if id.is_empty() {
                return;
            }
            if let Err(error) = library::reveal(&id) {
                ui.set_player_status(format!("{error}").into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let player_slot = player.clone();
        let timer_slot = player_timer.clone();
        let shared_state = state.clone();
        ui.on_player_delete_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            let id = ui.get_player_clip_id().to_string();
            if id.is_empty() {
                return;
            }
            match delete_clip_and_share(&id) {
                Ok(()) => {
                    close_player(&ui, &player_slot, &timer_slot);
                    if let Ok(mut state) = shared_state.try_borrow_mut() {
                        apply_library(&ui, &mut state);
                    }
                    refresh_shares_after_delete(&ui);
                }
                Err(error) => ui.set_player_status(format!("{error}").into()),
            }
        });
    }

    let weak = ui.as_weak();
    let shared_state = state.clone();
    let player_slot = player.clone();
    let timer_slot = player_timer.clone();
    ui.on_clip_opened(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let clip = {
            let state = shared_state.borrow();
            selected(&state)
                .get(index.max(0) as usize)
                .map(|position| state.clips[*position].clone())
        };
        let Some(clip) = clip else { return };
        open_player(&ui, &player_slot, &timer_slot, clip);
    });

    let weak = ui.as_weak();
    let shared = state.clone();
    let share_signal = share_tx.clone();
    ui.on_clip_action(move |index, action| {
        let Some(ui) = weak.upgrade() else { return };
        let clip = {
            let state = shared.borrow();
            selected(&state)
                .get(index.max(0) as usize)
                .map(|position| state.clips[*position].clone())
        };
        let Some(clip) = clip else { return };
        run_clip_action(&ui, &shared, &share_signal, &clip, &action);
    });

    // The dashboard's recent cards are not filtered or sorted like the
    // library, so they resolve through `state.recent`.
    let weak = ui.as_weak();
    let shared_state = state.clone();
    let player_slot = player.clone();
    let timer_slot = player_timer.clone();
    ui.on_recent_opened(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let clip = {
            let state = shared_state.borrow();
            state
                .recent
                .get(index.max(0) as usize)
                .and_then(|position| state.clips.get(*position))
                .cloned()
        };
        let Some(clip) = clip else { return };
        open_player(&ui, &player_slot, &timer_slot, clip);
    });

    let weak = ui.as_weak();
    let shared = state.clone();
    let share_signal = share_tx.clone();
    ui.on_recent_action(move |index, action| {
        let Some(ui) = weak.upgrade() else { return };
        let clip = {
            let state = shared.borrow();
            state
                .recent
                .get(index.max(0) as usize)
                .and_then(|position| state.clips.get(*position))
                .cloned()
        };
        let Some(clip) = clip else { return };
        run_clip_action(&ui, &shared, &share_signal, &clip, &action);
    });

    // The capture engine writes straight into library.json; the library
    // watcher signals here, and the timer folds a burst of signals into one
    // reload on the interface thread.
    let (reload_tx, reload_rx) = std::sync::mpsc::channel::<()>();
    library::add_listener(move || {
        let _ = reload_tx.send(());
    });
    let reload_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let shared = state.clone();
        reload_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(300),
            move || {
                if reload_rx.try_recv().is_err() {
                    return;
                }
                while reload_rx.try_recv().is_ok() {}
                let Some(ui) = weak.upgrade() else { return };
                let mut state = shared.borrow_mut();
                apply_library(&ui, &mut state);
            },
        );
    }

    // A finished upload changes the card's "shared" badge and menu label, so
    // reload the index once the worker signals through `share_rx`.
    let share_reload_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let shared = state.clone();
        share_reload_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(200),
            move || {
                if share_rx.try_recv().is_err() {
                    return;
                }
                while share_rx.try_recv().is_ok() {}
                let Some(ui) = weak.upgrade() else { return };
                let mut state = shared.borrow_mut();
                apply_library(&ui, &mut state);
            },
        );
    }

    if backend.borrow().view().start_buffer_on_launch {
        let _ = crate::backend::desktop::start_buffer_on_launch(true);
    }

    // Global hotkeys are bound at start-up like the Tauri build. The portal
    // approval dialog waits for a person, so the work runs on its own thread and
    // a pending dialog never delays the window or the capture engine. Launched
    // inside this app's own systemd scope (`app-shmingus-*.scope`) the portal
    // resolves the id to `shmingus.desktop`, which is what lets it bind at all.
    std::thread::Builder::new()
        .name("shmingus-slint-hotkeys".into())
        .spawn(|| {
            if let Err(error) = crate::backend::shortcuts::register() {
                eprintln!("global hotkeys are unavailable: {error}");
            }
        })
        .ok();

    if args.iter().any(|arg| arg == "--play-first") {
        if let Some(clip) = state.borrow().clips.first().cloned() {
            open_player(&ui, &player, &player_timer, clip);
        }
    }

    let mic_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let shared_backend = backend.clone();
        mic_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(60),
            move || {
                let Some(ui) = weak.upgrade() else { return };
                let live = ui.get_route() == 2 && ui.get_settings_section() == 1;
                ui.set_mic_level_live(live);
                if !live {
                    return;
                }
                if let Some(level) = crate::backend::settings::mic_level() {
                    // Show the track as it will be recorded: the meter reads
                    // the raw source, so apply the microphone volume here.
                    let gain_db = {
                        let volume = shared_backend.borrow().view().mic_volume.max(0.0001);
                        20.0 * volume.log10()
                    };
                    ui.set_mic_rms_db(level.rms_db + gain_db);
                    ui.set_mic_peak_db(level.peak_db + gain_db);
                }
            },
        );
    }

    // Capture runs on its own thread and reports through the event queue and
    // the published recorder status. Drain both from the interface thread so
    // the dashboard shows the real state, errors and held seconds.
    let toast_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
    let capture_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let shared_state = state.clone();
        let shared_backend = backend.clone();
        let toast_timer = toast_timer.clone();
        capture_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(150),
            move || {
                let Some(ui) = weak.upgrade() else { return };
                for event in capture::events::drain() {
                    match event {
                        capture::BackendEvent::ClipSaved { title, .. } => {
                            ui.set_library_status(format!("Saved {title}.").into());
                            ui.set_toast_message(format!("Saved {title}").into());
                            ui.set_toast_level("success".into());
                            ui.set_toast_visible(true);
                            let handle = ui.as_weak();
                            let slot = toast_timer.clone();
                            let timer = slint::Timer::default();
                            timer.start(
                                slint::TimerMode::SingleShot,
                                Duration::from_secs(4),
                                move || {
                                    if let Some(ui) = handle.upgrade() {
                                        ui.set_toast_visible(false);
                                    }
                                },
                            );
                            *slot.borrow_mut() = Some(timer);
                            if let Ok(mut state) = shared_state.try_borrow_mut() {
                                apply_library(&ui, &mut state);
                            }
                        }
                        capture::BackendEvent::Toast { level, message } => {
                            ui.set_library_status(message.clone().into());
                            ui.set_toast_message(message.into());
                            ui.set_toast_level(level.into());
                            ui.set_toast_visible(true);
                            let handle = ui.as_weak();
                            let slot = toast_timer.clone();
                            let timer = slint::Timer::default();
                            timer.start(
                                slint::TimerMode::SingleShot,
                                Duration::from_secs(4),
                                move || {
                                    if let Some(ui) = handle.upgrade() {
                                        ui.set_toast_visible(false);
                                    }
                                },
                            );
                            *slot.borrow_mut() = Some(timer);
                        }
                        capture::BackendEvent::GameChanged { name } => {
                            ui.set_game_name(name.unwrap_or_default().into());
                        }
                        _ => {}
                    }
                }

                let status = capture::status();
                let running = status.state.is_live();
                ui.set_buffering(running);
                ui.set_status_label(
                    match status.state {
                        capture::RecorderState::Off => "Idle",
                        capture::RecorderState::Starting => "Starting",
                        capture::RecorderState::Buffering => "Recording",
                        capture::RecorderState::Saving => "Saving",
                        capture::RecorderState::Error => "Error",
                    }
                    .into(),
                );
                ui.set_buffered_label(format!("{}s", status.buffered_seconds).into());
                let target = status.buffer_target_seconds.max(1) as f32;
                ui.set_fill((status.buffered_seconds as f32 / target).min(1.0));
                if let Some(encoder) = status.encoder {
                    ui.set_encoder(encoder.into());
                }
                if let Some(label) = status.capture_label {
                    ui.set_monitor(label.into());
                }
                if running {
                    ui.set_mic_on(status.mic_active);
                    ui.set_desktop_on(status.desktop_audio_active);
                } else if let Ok(backend) = shared_backend.try_borrow() {
                    let view = backend.view();
                    ui.set_mic_on(view.mic_enabled);
                    ui.set_desktop_on(view.desktop_enabled);
                }
                if let Some(error) = status.error {
                    ui.set_library_status(error.into());
                }
            },
        );
    }

    // The old window checked the feed twice a day and showed a banner when a
    // release was waiting. Do the same: once shortly after launch, then every
    // twelve hours, without the person opening Settings.
    let update_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        update_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(12 * 60 * 60),
            move || run_update_check(weak.clone(), false),
        );
    }
    let first_update_check = slint::Timer::default();
    {
        let weak = ui.as_weak();
        first_update_check.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(15),
            move || run_update_check(weak.clone(), false),
        );
    }

    ui.run()?;
    Ok(())
}
