//! Client for the self-hosted clip share service.
//!
//! Ported from `src-tauri/src/sharing/`. Uploads are manual and account-only:
//! the app posts the MP4 (and its thumbnail, when one exists) to
//! `<share_base_url>/api/upload` with the Authentik access token from
//! [`super::auth`], remembers the server-issued delete token in
//! `~/.config/shmingus-clips/shares.json`, and can list or delete the account's
//! shares through `/api/shares`.
//!
//! The Slint app has no HTTP crate (and this task must not add one), so the
//! requests go through the `curl` binary, the same way the app already relies
//! on `ffmpeg` and `xdg-open`. The delete token never leaves this module: the
//! interface only ever sees [`ShareInfo`] / [`ServerShare`].

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::auth;
use super::library;
use super::settings::SettingsStore;
use super::{BackendError, Result};

/// Uploading a large clip can take minutes on a slow upstream.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Deleting is a tiny request; don't let a stuck server hang the UI.
const DELETE_TIMEOUT: Duration = Duration::from_secs(60);
/// The health check must fail fast so Settings can show a result immediately.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Listing the account's shares.
const LIST_TIMEOUT: Duration = Duration::from_secs(12);
/// How much of an error body is shown back to the user.
const SNIPPET_CHARS: usize = 200;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// The public part of a share the app uploaded. Never contains the delete
/// token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareInfo {
    pub id: String,
    pub url: String,
    pub embed_url: String,
    pub video_url: String,
    pub created_at: String,
}

/// One share as the server lists it for the signed-in account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ServerShare {
    pub id: String,
    pub title: String,
    pub game: String,
    pub url: String,
    pub embed_url: String,
    pub video_url: String,
    pub created_at: String,
}

/// What the share server says this client must be to keep uploading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRequirement {
    pub required: bool,
    pub current_version: String,
    pub min_version: Option<String>,
    pub server_version: Option<String>,
}

/// The upload endpoint's JSON body. `delete_token` is kept here and in the
/// local store; it is deliberately absent from [`ShareInfo`].
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadResponse {
    id: String,
    url: String,
    embed_url: String,
    video_url: String,
    delete_token: String,
    created_at: String,
}

/// Everything needed to manage a share the app created.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShareRecord {
    share: ShareInfo,
    /// Never sent to the frontend; only used to delete the share.
    delete_token: String,
    /// The server the share was uploaded to, so a later settings change does
    /// not strand the record.
    base_url: String,
}

// ---------------------------------------------------------------------------
// Upload
// ---------------------------------------------------------------------------

/// Upload `clip_id` (a library id) and remember the result.
///
/// Kept for the `Backend::share_clip` facade, which discards the returned
/// value; [`upload_clip`] gives the caller the short link.
pub fn upload(clip_id: &str) -> Result<()> {
    upload_clip(clip_id).map(|_| ())
}

/// Upload the clip and return its public share, including the short link.
///
/// A clip that already has a share on the configured server is never uploaded
/// twice: the stored record is authoritative even when the interface lost
/// track of it.
pub fn upload_clip(clip_id: &str) -> Result<ShareInfo> {
    upload_clip_with_progress(clip_id, &|_| {})
}

// ---------------------------------------------------------------------------
// Share preset
// ---------------------------------------------------------------------------

/// Chat clients will not fetch a large og:video, so anything over this is
/// re-encoded on this machine before it is uploaded.
const SHARE_PRESET_BYTES: u64 = 10 * 1024 * 1024;
const SHARE_PRESET_TARGET: u64 = 9_500_000;
const SHARE_PRESET_AUDIO_KBPS: f64 = 64.0;
const SHARE_PRESET_MIN_VIDEO_KBPS: f64 = 200.0;

struct TempCopy(PathBuf);

impl Drop for TempCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct ShareSource {
    path: PathBuf,
    _guard: Option<TempCopy>,
}

/// The file to upload: the clip itself, or a compact copy for large clips.
fn share_source(clip: &library::Clip, on_stage: &dyn Fn(&str)) -> ShareSource {
    let original = PathBuf::from(&clip.path);
    let size = std::fs::metadata(&original).map(|meta| meta.len()).unwrap_or(0);
    if size <= SHARE_PRESET_BYTES {
        return ShareSource { path: original, _guard: None };
    }

    on_stage("Compressing the clip for sharing…");
    let dir = std::env::temp_dir().join("shmingus-clips-share");
    let _ = std::fs::create_dir_all(&dir);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_millis())
        .unwrap_or(0);
    let out = dir.join(format!("{}-{stamp}.mp4", std::process::id()));

    match transcode_for_share(&original, &out) {
        Ok(()) => {
            let compact = std::fs::metadata(&out).map(|meta| meta.len()).unwrap_or(u64::MAX);
            if compact <= SHARE_PRESET_BYTES {
                ShareSource { path: out.clone(), _guard: Some(TempCopy(out)) }
            } else {
                let _ = std::fs::remove_file(&out);
                ShareSource { path: original, _guard: None }
            }
        }
        Err(_) => {
            let _ = std::fs::remove_file(&out);
            ShareSource { path: original, _guard: None }
        }
    }
}

fn preset_bitrate(duration_ms: u64) -> Option<(u32, u32)> {
    let seconds = (duration_ms as f64 / 1000.0).max(0.5);
    let total_kbps = SHARE_PRESET_TARGET as f64 * 8.0 / seconds / 1000.0;
    let video = total_kbps - SHARE_PRESET_AUDIO_KBPS;
    if video < SHARE_PRESET_MIN_VIDEO_KBPS {
        return None;
    }
    Some(if video >= 600.0 {
        (video as u32, 1280)
    } else if video >= 300.0 {
        (video as u32, 960)
    } else {
        (video as u32, 854)
    })
}

fn transcode_for_share(input: &Path, out: &Path) -> Result<()> {
    let probe = crate::media::probe(input)?;
    let Some((mut video_kbps, mut width)) = preset_bitrate(probe.duration_ms) else {
        return Err(message("the clip is too long to fit the 10 MB share preset"));
    };

    for attempt in 0..2 {
        let scale = format!(
            "scale='if(gt(iw,ih),min({width},iw),-2)':'if(gt(iw,ih),-2,min({width},ih))'"
        );
        let bitrate = format!("{video_kbps}k");
        let maxrate = format!("{}k", video_kbps * 2);
        let bufsize = format!("{}k", video_kbps * 4);
        crate::media::run(
            "ffmpeg",
            &[
                "-y".as_ref(),
                "-v".as_ref(),
                "error".as_ref(),
                "-i".as_ref(),
                input.as_os_str(),
                "-map".as_ref(),
                "0:v:0".as_ref(),
                "-map".as_ref(),
                "0:a:0?".as_ref(),
                "-vf".as_ref(),
                scale.as_ref(),
                "-c:v".as_ref(),
                "libx264".as_ref(),
                "-preset".as_ref(),
                "veryfast".as_ref(),
                "-b:v".as_ref(),
                bitrate.as_ref(),
                "-maxrate".as_ref(),
                maxrate.as_ref(),
                "-bufsize".as_ref(),
                bufsize.as_ref(),
                "-pix_fmt".as_ref(),
                "yuv420p".as_ref(),
                "-c:a".as_ref(),
                "aac".as_ref(),
                "-b:a".as_ref(),
                "64k".as_ref(),
                "-ac".as_ref(),
                "2".as_ref(),
                "-movflags".as_ref(),
                "+faststart".as_ref(),
                out.as_os_str(),
            ],
        )?;
        let size = std::fs::metadata(out).map(|meta| meta.len()).unwrap_or(u64::MAX);
        if size <= SHARE_PRESET_BYTES {
            return Ok(());
        }
        if attempt == 0 {
            let ratio = SHARE_PRESET_TARGET as f64 / size as f64 * 0.85;
            video_kbps = ((video_kbps as f64 * ratio).max(120.0)) as u32;
            width = width.min(854);
            let _ = std::fs::remove_file(out);
        }
    }
    Ok(())
}

/// Start uploading `clip_id` on a worker thread, reporting coarse stages.
pub fn upload_clip_with_progress(
    clip_id: &str,
    on_stage: &dyn Fn(&str),
) -> Result<ShareInfo> {
    let clip = library::load_clips()
        .into_iter()
        .find(|clip| clip.id == clip_id)
        .ok_or_else(|| message(format!("The clip {clip_id} is not in the library.")))?;

    on_stage("Checking your account and the share server…");
    let base = normalize_base_url(&share_base_url())?;

    if let Some(record) = record(clip_id) {
        if record.base_url == base {
            return Ok(record.share);
        }
    }

    // Catch a server that has moved on before any upload is attempted.
    if let Ok(requirement) = server_requirement_for(&base) {
        if requirement.required {
            return Err(too_old_error(&requirement));
        }
    }

    if !auth::is_signed_in() {
        return Err(message(sign_in_required()));
    }
    let mut token = auth::access_token()?;
    let source = share_source(&clip, on_stage);
    on_stage("Uploading the clip to the share server…");
    let mut response = send_upload(&base, &clip, &source.path, &token)?;

    // An Authentik access token can be retired between two uploads. Refresh
    // once and retry; the multipart body is rebuilt because it cannot be sent
    // twice.
    if response.status == 401 {
        token = auth::refreshed_access_token(&token)?;
        response = send_upload(&base, &clip, &source.path, &token)?;
    }

    if !(200..300).contains(&response.status) {
        return Err(upload_error(response.status, &response.body));
    }

    let upload: UploadResponse = serde_json::from_str(&response.body).map_err(|err| {
        message(format!(
            "The share server replied with something unexpected (HTTP {}): {err}",
            response.status
        ))
    })?;

    let info = ShareInfo {
        id: upload.id,
        url: upload.url,
        embed_url: upload.embed_url,
        video_url: upload.video_url,
        created_at: upload.created_at,
    };
    let saved = ShareRecord {
        share: info.clone(),
        delete_token: upload.delete_token,
        base_url: base,
    };
    if let Err(err) = remember(clip_id, saved) {
        // The upload itself succeeded; say so rather than pretending nothing
        // reached the server (and give the user the link they can still use).
        return Err(message(format!(
            "The clip was uploaded to {} but the share could not be saved locally: {err}",
            info.url
        )));
    }
    Ok(info)
}

fn send_upload(
    base: &str,
    clip: &library::Clip,
    source: &Path,
    token: &str,
) -> Result<auth::http::HttpResponse> {
    let url = format!("{base}/api/upload");
    let game = clip.game.clone().unwrap_or_default();
    let text_fields = [
        ("title", clip.title.as_str()),
        ("game", game.as_str()),
    ];

    let mut files: Vec<(&str, &Path)> = vec![("file", source)];
    let thumbnail_path = clip
        .thumbnail
        .as_deref()
        .map(Path::new)
        .filter(|path| path.is_file());
    if let Some(thumbnail_path) = thumbnail_path {
        files.push(("thumbnail", thumbnail_path));
    }

    auth::http::multipart(
        &url,
        Some(token),
        &text_fields,
        &files,
        UPLOAD_TIMEOUT,
    )
    .map_err(|err| {
        message(format!(
            "Could not reach the share server at {base}: {err}"
        ))
    })
}

fn upload_error(status: u16, body: &str) -> BackendError {
    match status {
        401 | 403 => message(
            "The share server rejected your Authentik sign-in. Sign in again, then retry the upload.",
        ),
        413 => message("The share server refused the clip because it is too large."),
        code => with_snippet(format!("Upload failed (HTTP {code})"), body),
    }
}

fn sign_in_required() -> &'static str {
    "Sign in with your Shmingus account to upload clips."
}

// ---------------------------------------------------------------------------
// The account's shares
// ---------------------------------------------------------------------------

/// Every share the signed-in account owns, as the server sees it.
pub fn list_account() -> Result<Vec<ServerShare>> {
    let base = normalize_base_url(&share_base_url())?;
    if !auth::is_signed_in() {
        return Err(message(
            "Sign in with your Shmingus account to see your shares.",
        ));
    }
    let token = auth::access_token()?;
    let url = format!("{base}/api/shares");
    let response = auth::http::get(&url, Some(&token), LIST_TIMEOUT).map_err(|err| {
        message(format!(
            "Could not reach the share server at {base}: {err}"
        ))
    })?;

    if response.status == 401 || response.status == 403 {
        return Err(message(
            "Sign in with your Shmingus account to see your shares.",
        ));
    }
    if !(200..300).contains(&response.status) {
        return Err(with_snippet(
            format!(
                "Could not list your shares (HTTP {})",
                response.status
            ),
            &response.body,
        ));
    }
    serde_json::from_str::<Vec<ServerShare>>(&response.body).map_err(|err| {
        message(format!(
            "The share server sent an unexpected list: {err}"
        ))
    })
}

/// Kept for the `Backend` facade.
pub fn list() -> Result<()> {
    list_account().map(|_| ())
}

/// Delete a share by its server id using the account's own session.
///
/// When this computer still holds the upload's delete token, that is used as a
/// fallback, so a share can be removed even after signing out.
pub fn delete(share_id: &str) -> Result<()> {
    let base = normalize_base_url(&share_base_url())?;
    let encoded = auth::urlencode(share_id);
    let url = format!("{base}/api/shares/{encoded}");

    let response = if auth::is_signed_in() {
        let token = auth::access_token()?;
        auth::http::delete(&url, Some(&token), &[], DELETE_TIMEOUT)
    } else if let Some(record) = records()
        .values()
        .find(|record| record.share.id == share_id)
        .cloned()
    {
        auth::http::delete(
            &url,
            None,
            &[("X-Delete-Token", record.delete_token.as_str())],
            DELETE_TIMEOUT,
        )
    } else {
        return Err(message(
            "Sign in with your Shmingus account to delete your shared clips.",
        ));
    };

    let response = response.map_err(|err| {
        message(format!(
            "Could not reach the share server at {base}: {err}"
        ))
    })?;

    match response.status {
        200..=299 | 404 => {
            forget_server_share(share_id);
            Ok(())
        }
        401 | 403 => Err(message(
            "The share server refused to delete this share. Sign in again and retry.",
        )),
        code => Err(with_snippet(
            format!("Could not delete the share (HTTP {code})"),
            &response.body,
        )),
    }
}

// ---------------------------------------------------------------------------
// Server health and version
// ---------------------------------------------------------------------------

/// Ask the configured server which client it still supports.
pub fn server_requirement() -> Result<ServerRequirement> {
    let base = normalize_base_url(&share_base_url())?;
    server_requirement_for(&base)
}

fn server_requirement_for(base: &str) -> Result<ServerRequirement> {
    let url = format!("{base}/healthz");
    let response = auth::http::get(&url, None, HEALTH_TIMEOUT).map_err(|err| {
        message(format!(
            "Could not reach the share server at {base}: {err}"
        ))
    })?;
    if !(200..300).contains(&response.status) {
        return Err(message(format!(
            "The share server health check failed (HTTP {})",
            response.status
        )));
    }
    let body: serde_json::Value = serde_json::from_str(&response.body).map_err(|err| {
        message(format!(
            "The share server health reply was unreadable: {err}"
        ))
    })?;
    let min_version = body
        .get("minClientVersion")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let server_version = body
        .get("version")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let current_version = env!("CARGO_PKG_VERSION").to_string();
    let required = min_version
        .as_deref()
        .map(|minimum| !version_at_least(&current_version, minimum))
        .unwrap_or(false);
    Ok(ServerRequirement {
        required,
        current_version,
        min_version,
        server_version,
    })
}

fn too_old_error(requirement: &ServerRequirement) -> BackendError {
    let minimum = requirement.min_version.as_deref().unwrap_or_default();
    message(format!(
        "This share server needs Shmingus Clips {minimum} or newer (this build is {}). \
         Update Shmingus Clips to share clips.",
        requirement.current_version
    ))
}

/// Compare dotted versions numerically; pre-release suffixes are ignored.
fn version_at_least(current: &str, minimum: &str) -> bool {
    let parse = |value: &str| -> Vec<u64> {
        value
            .split('.')
            .map(|part| {
                part.chars()
                    .take_while(|ch| ch.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0)
            })
            .collect()
    };
    let mut current = parse(current);
    let mut minimum = parse(minimum);
    current.resize(3, 0);
    minimum.resize(3, 0);
    current >= minimum
}

// ---------------------------------------------------------------------------
// Local share records
// ---------------------------------------------------------------------------

fn shares_path() -> PathBuf {
    super::settings::config_dir().join("shares.json")
}

fn records() -> HashMap<String, ShareRecord> {
    let path = shares_path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn record(clip_id: &str) -> Option<ShareRecord> {
    records().remove(clip_id)
}

/// Every clip that already has a share, with its public URL. The library menu
/// uses this to show "Manage share" instead of "Share".
pub fn share_urls() -> HashMap<String, String> {
    records()
        .into_iter()
        .map(|(clip_id, record)| (clip_id, record.share.url))
        .collect()
}

/// The stored share for `clip_id`, if this account already published it.
pub fn share_for(clip_id: &str) -> Option<ShareInfo> {
    record(clip_id).map(|record| record.share)
}

/// Open the already-published page for `clip_id` in the browser.
pub fn open_share(clip_id: &str) -> Result<()> {
    let url = records()
        .get(clip_id)
        .map(|record| record.share.url.clone())
        .ok_or_else(|| message("This clip has not been shared yet."))?;
    std::process::Command::new("xdg-open")
        .arg(&url)
        .spawn()
        .map(|_| ())
        .map_err(|error| message(format!("could not open the share link: {error}")))
}

fn remember(clip_id: &str, record: ShareRecord) -> std::result::Result<(), String> {
    let mut all = records();
    all.insert(clip_id.to_string(), record);
    save_records(&all)
}

fn forget_server_share(share_id: &str) {
    let mut all = records();
    let before = all.len();
    all.retain(|_, record| record.share.id != share_id);
    if all.len() != before {
        let _ = save_records(&all);
    }
}

/// Write the whole index through a temp file so readers never see a
/// half-written JSON document.
fn save_records(all: &HashMap<String, ShareRecord>) -> std::result::Result<(), String> {
    let path = shares_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let json = serde_json::to_string_pretty(all).map_err(|err| err.to_string())?;
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, json).map_err(|err| err.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temp, &path).map_err(|err| {
        let _ = std::fs::remove_file(&temp);
        err.to_string()
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn share_base_url() -> String {
    SettingsStore::load().view().share_base_url
}

/// Validate and normalise a user-entered share server URL.
///
/// Returns the base without a trailing slash, ready to append `/api/...` to.
/// Empty input is by far the common case (sharing was never configured), so it
/// gets its own message pointing at the settings screen.
pub fn normalize_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(message(
            "Set the share server URL in Settings → Sharing.",
        ));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(invalid_base_url());
    }

    let rest = if let Some(rest) = trimmed.strip_prefix("https://") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        rest
    } else {
        return Err(invalid_base_url());
    };

    if rest.is_empty() || rest.starts_with('/') {
        return Err(invalid_base_url());
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err(message(
            "The share server URL must not contain a query or fragment (Settings → Sharing).",
        ));
    }

    Ok(trimmed.trim_end_matches('/').to_string())
}

fn invalid_base_url() -> BackendError {
    message(
        "The share server URL must be a full http:// or https:// address (Settings → Sharing).",
    )
}

fn with_snippet(prefix: String, body: &str) -> BackendError {
    let snippet = snippet(body);
    if snippet.is_empty() {
        message(prefix)
    } else {
        message(format!("{prefix}: {snippet}"))
    }
}

/// A one-line, length-limited excerpt of an HTTP error body.
fn snippet(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= SNIPPET_CHARS {
        return collapsed;
    }
    let mut cut = collapsed.chars().take(SNIPPET_CHARS).collect::<String>();
    cut.push('…');
    cut
}

fn message(text: impl Into<String>) -> BackendError {
    BackendError::Message(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare_handles_short_and_suffixed_versions() {
        assert!(version_at_least("0.5.10", "0.5.9"));
        assert!(!version_at_least("0.5.9", "0.5.10"));
        assert!(version_at_least("1.0", "1.0.0"));
        assert!(version_at_least("0.6.0", "0.5.9"));
        assert!(!version_at_least("0.5.9-beta", "0.5.10"));
    }

    #[test]
    fn an_empty_base_url_points_at_the_settings_screen() {
        let err = normalize_base_url("   ").unwrap_err().to_string();
        assert!(err.contains("Settings → Sharing"), "{err}");
    }

    #[test]
    fn a_base_url_must_be_http_or_https_with_a_host() {
        for bad in [
            "example.com",
            "ftp://clips.example.com",
            "file:///tmp/clips",
            "http://",
            "https://",
            "https:///clips",
            "https:// clips.example.com",
        ] {
            assert!(
                normalize_base_url(bad).is_err(),
                "{bad} should have been rejected"
            );
        }
    }

    #[test]
    fn a_base_url_must_not_carry_a_query_or_fragment() {
        assert!(normalize_base_url("https://clips.example.com/?debug=1").is_err());
        assert!(normalize_base_url("https://clips.example.com/#top").is_err());
    }

    #[test]
    fn a_base_url_is_trimmed_and_loses_trailing_slashes() {
        assert_eq!(
            normalize_base_url(" https://clips.example.com/ ").unwrap(),
            "https://clips.example.com"
        );
        assert_eq!(
            normalize_base_url("http://localhost:21020").unwrap(),
            "http://localhost:21020"
        );
        assert_eq!(
            normalize_base_url("https://example.com/clips/").unwrap(),
            "https://example.com/clips"
        );
    }

    #[test]
    fn error_bodies_are_collapsed_and_shortened() {
        assert_eq!(snippet("  bad\n\nrequest  "), "bad request");
        let long = "x".repeat(SNIPPET_CHARS + 50);
        let short = snippet(&long);
        assert_eq!(short.chars().count(), SNIPPET_CHARS + 1);
        assert!(short.ends_with('…'));
    }

    #[test]
    fn an_upload_response_round_trips_into_a_share() {
        let upload: UploadResponse = serde_json::from_str(
            r#"{
                "id": "4c0f3c5e",
                "url": "https://clips.shmingus.net/mafio/abc",
                "embedUrl": "https://clips.shmingus.net/embed/4c0f3c5e",
                "videoUrl": "https://clips.shmingus.net/media/4c0f3c5e.mp4",
                "deleteToken": "secret",
                "createdAt": "2026-11-22T12:00:00.000Z"
            }"#,
        )
        .expect("upload response");
        assert_eq!(upload.url, "https://clips.shmingus.net/mafio/abc");
        let info = ShareInfo {
            id: upload.id,
            url: upload.url,
            embed_url: upload.embed_url,
            video_url: upload.video_url,
            created_at: upload.created_at,
        };
        let stored = serde_json::to_string(&info).expect("json");
        assert!(stored.contains("\"embedUrl\""), "{stored}");
        assert!(!stored.contains("secret"), "{stored}");
    }

    #[test]
    fn a_rejected_authentik_upload_asks_to_sign_in_again() {
        let err = upload_error(401, "").to_string();
        assert!(err.contains("rejected your Authentik sign-in"), "{err}");
    }

    #[test]
    fn a_signed_out_upload_has_a_useful_message() {
        assert!(sign_in_required().contains("Sign in with your Shmingus account"));
    }

    /// Serve one health reply from an OS-assigned loopback port, so the test
    /// exercises the real curl request without touching the network.
    fn health_server(body: &'static str) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().expect("address").port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        (port, handle)
    }

    #[test]
    fn the_health_endpoint_can_require_a_newer_build() {
        let (port, server) = health_server(
            r#"{"ok":true,"version":"0.2.0","minClientVersion":"99.0.0"}"#,
        );
        let requirement = server_requirement_for(&format!("http://127.0.0.1:{port}"))
            .expect("health reply");
        server.join().expect("server");
        assert_eq!(requirement.server_version.as_deref(), Some("0.2.0"));
        assert_eq!(requirement.min_version.as_deref(), Some("99.0.0"));
        assert_eq!(requirement.current_version, env!("CARGO_PKG_VERSION"));
        assert!(requirement.required);
    }

    #[test]
    fn a_server_without_a_minimum_version_accepts_this_build() {
        let (port, server) = health_server(
            r#"{"ok":true,"version":"0.2.0","minClientVersion":""}"#,
        );
        let requirement = server_requirement_for(&format!("http://127.0.0.1:{port}"))
            .expect("health reply");
        server.join().expect("server");
        assert!(requirement.min_version.is_none());
        assert!(!requirement.required);
    }

    #[test]
    fn a_server_minimum_version_above_this_build_requires_an_update() {
        let requirement = ServerRequirement {
            required: true,
            current_version: "0.5.14".into(),
            min_version: Some("0.6.0".into()),
            server_version: Some("0.2.0".into()),
        };
        let err = too_old_error(&requirement).to_string();
        assert!(err.contains("0.6.0"), "{err}");
        assert!(err.contains("this build is 0.5.14"), "{err}");
    }
}
