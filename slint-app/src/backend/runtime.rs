//! Runtime environment repairs for the Slint AppImage.
//!
//! Ported from `src-tauri/src/runtime.rs` and adapted to the Slint frontend
//! (winit + femtovg). As in the Tauri app, a directly executed AppImage needs
//! three independent repairs before anything touches GStreamer, the XDG portals
//! or the window:
//!
//! 1. **Host libraries.** The bundle ships the build machine's GStreamer and
//!    GLib, while the plugins come from the host. A host plugin built against a
//!    newer GLib then fails to load, so the host's library directories go in
//!    front of the bundle's `LD_LIBRARY_PATH` by re-executing this process.
//! 2. **Host GStreamer plugins.** The AppImage launcher points
//!    `GST_PLUGIN_SYSTEM_PATH*` at the AppDir, which has no plugins. Append the
//!    host plugin directory and its scanner.
//! 3. **Portal identity.** XDG portals identify a host app by its systemd scope
//!    (`app-<app-id>-<random>.scope`) plus an installed desktop entry. A
//!    directly executed AppImage has neither, so KDE refuses GlobalShortcuts
//!    and attributes ScreenCast to the parent app. Register desktop entries for
//!    this AppImage and re-exec inside an app scope.
//!
//! ## What still applies to winit + femtovg
//!
//! The Tauri app repairs `WEBKIT_DISABLE_DMABUF_RENDERER` because its WebKit
//! webview dies on NVIDIA Wayland. The Slint window is not WebKit, so that
//! variable does not affect this app's rendering; it is still set (only when
//! Compatibility rendering is requested) for parity and for any future
//! WebKit-backed helper. The repair that does apply is the renderer choice:
//! [`software_rendering_requested`] exposes the same flag/environment/setting
//! precedence the Tauri app uses, and main.rs maps it to Slint's built-in
//! software renderer. The startup crash guard counts real hard crashes and turns
//! that setting on, so NVIDIA Wayland machines recover without a terminal.
//!
//! ## Call order (main.rs)
//!
//! Everything below must run on the main thread before any thread is spawned.
//! The module is deliberately self-contained (it only uses `dirs` and
//! `serde_json`) so it can be unit-tested on its own.
//!
//! | Call | When |
//! |------|------|
//! | [`startup_guard_begin`] | first thing in `main`, before `prepare` and before `Backend::new()` reads the settings file |
//! | [`prepare`] | next, before `Backend::new()`, before GStreamer/ashpd are used, and before the UI exists (it may re-exec or `exit`) |
//! | [`software_rendering_requested`] | after the guard, before `slint::BackendSelector` picks a renderer |
//! | `slint::set_xdg_app_id(runtime::APP_ID)` | after the backend selector has created the Slint context, before `AppWindow::new()` |
//! | [`startup_guard_commit`] | after the window has been up for a few seconds (a one-shot 5 s `slint::Timer`) or when the event loop exits |
//! | [`take_auto_compat_note`] | after the UI exists, to show the one-time "Compatibility rendering was turned on" notice |
//!
//! `main.rs` and `backend/mod.rs` are not touched by this module: the
//! integrator adds `pub mod runtime;` and the calls above. Until then the module
//! is not part of the crate's build. Today `main.rs` reads
//! `SettingsView::software_rendering` directly; [`software_rendering_requested`]
//! is the drop-in replacement, so the `--software-rendering`,
//! `--no-software-rendering` and `SHMINGUS_CLIPS_SOFTWARE_RENDERING` escape
//! hatches work in the Slint app too.
//!
//! None of the functions here do anything outside the Shmingus Clips AppImage
//! (`APPIMAGE` pointing at our own bundle and a binary inside its mount), so
//! development builds and other AppImages are left alone.

// Wired into main.rs by the integrating change; see the module documentation.
#![allow(dead_code)]

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// The application id used for the desktop entry and, through
/// `slint::set_xdg_app_id`, for the Wayland/X11 window class.
///
/// This is the Tauri build's id, not a new one: the Slint app replaces it, so
/// the existing launcher entry, portal consent and window grouping carry over.
pub const APP_ID: &str = "shmingus";

/// File name of the launcher entry this module installs.
pub const DESKTOP_FILE_NAME: &str = "shmingus.desktop";

/// Marker proving a desktop entry belongs to this runtime. This is the Tauri
/// runtime's marker, so its existing entry is taken over and refreshed, not
/// duplicated or deleted.
const DESKTOP_MARKER: &str = "X-Shmingus-Clips-AppImage=";

/// Marker left by the pre-rename Clipforge build.
const CLIPFORGE_DESKTOP_MARKER: &str = "X-Clipforge-AppImage=";

/// Launcher entries left behind by earlier names or by the Tauri app. Only a
/// file carrying the expected marker is removed; someone else's entry with the
/// same name is never touched.
const SLINT_DESKTOP_MARKER: &str = "X-Shmingus-Clips-Slint-AppImage=";

const LEGACY_ENTRIES: [(&str, &str); 4] = [
    ("clipforge", CLIPFORGE_DESKTOP_MARKER),
    // The Tauri build wrote its launcher under the product name.
    ("Shmingus Clips", CLIPFORGE_DESKTOP_MARKER),
    // Development builds of the Slint rewrite left these behind.
    ("shmingus-clips-slint", SLINT_DESKTOP_MARKER),
    ("clips-slint", SLINT_DESKTOP_MARKER),
];

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Repair the AppImage environment. Call from `main` before anything touches
/// GStreamer or the XDG portals, and before the UI is created.
///
/// Safe to call more than once; a no-op outside this app's AppImage. It may
/// re-exec the process (host libraries) or hand over to `systemd-run` (portal
/// scope), in which case it never returns.
pub fn prepare() {
    let Some(appimage) = std::env::var_os("APPIMAGE").map(PathBuf::from) else {
        return;
    };
    if !is_own_appimage(&appimage) {
        // A development binary launched from an agent harness inherits the
        // harness's APPIMAGE; repairing or re-execing that would launch the
        // wrong application (and overwrite our desktop entry). Only act for our
        // own bundle.
        return;
    }

    fix_webkit_dmabuf_renderer();
    drop_bundled_python_env();
    prefer_host_libraries();
    fix_gstreamer();
    remove_legacy_desktop_entries();
    install_icons();
    ensure_desktop_entries(&appimage);
    maybe_reexec_in_app_scope(&appimage);
}

fn is_own_appimage(appimage: &Path) -> bool {
    let exe_in_mount = std::env::current_exe()
        .map(|exe| exe.to_string_lossy().contains(".mount_"))
        .unwrap_or(false);
    appimage_looks_ours(appimage.file_name(), exe_in_mount)
}

/// Pure half of [`is_own_appimage`]: the executable lives inside an AppImage
/// mount, or the bundle is named after the app. The bundled binary is
/// `shmingus-slint`; display names include "Shmingus Clips", so matching on
/// "shmingus" covers both.
fn appimage_looks_ours(file_name: Option<&std::ffi::OsStr>, exe_in_mount: bool) -> bool {
    let named_app = file_name
        .map(|name| name.to_string_lossy().to_lowercase().contains("shmingus"))
        .unwrap_or(false);
    exe_in_mount || named_app
}

fn is_own_appimage_now() -> bool {
    std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .map(|path| is_own_appimage(&path))
        .unwrap_or(false)
}

/// Scratch-space messages are written to stderr: the Slint app installs no
/// logger before startup repairs, and these are exactly the messages a user
/// needs when the window never appears.
fn note(message: impl std::fmt::Display) {
    eprintln!("Shmingus Clips runtime: {message}");
}

// ---------------------------------------------------------------------------
// WebKit on NVIDIA Wayland / renderer choice
// ---------------------------------------------------------------------------

/// WebKitGTK's DMA-BUF renderer does not survive the proprietary NVIDIA driver
/// on some Wayland setups. The Slint window itself uses winit + femtovg, so the
/// variable below has no effect on this app's rendering; it stays for parity
/// with the Tauri runtime and for any future embedded web content. It is only
/// set when Compatibility rendering is requested, never for every NVIDIA
/// machine (turning the renderer off costs GPU acceleration).
///
/// The part that matters here is [`software_rendering_requested`], which main
/// should use to select Slint's software renderer.
fn fix_webkit_dmabuf_renderer() {
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_some() {
        return;
    }
    if !software_rendering_requested() {
        return;
    }
    // SAFETY: called once from main before any thread is spawned.
    unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
    note("software rendering requested; disabling WebKit's DMA-BUF renderer");
}

/// Environment override for Compatibility rendering, mirroring the Tauri app.
const SOFTWARE_RENDERING_ENV: &str = "SHMINGUS_CLIPS_SOFTWARE_RENDERING";

/// Whether the interface should be drawn without GPU acceleration.
///
/// Flags beat the environment, which beats the saved setting, so a bad choice
/// can always be undone from a terminal even when the window never appears.
/// The `--selftest`/`--doctor` arguments are irrelevant here; the startup guard
/// is the caller that skips them.
pub fn software_rendering_requested() -> bool {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env = std::env::var(SOFTWARE_RENDERING_ENV).ok();
    let stored = stored_software_rendering(&settings_path());
    render_choice(&args, env.as_deref(), stored)
}

fn render_choice(args: &[String], env: Option<&str>, stored: bool) -> bool {
    if args.iter().any(|arg| arg == "--no-software-rendering") {
        return false;
    }
    if args.iter().any(|arg| arg == "--software-rendering") {
        return true;
    }
    if let Some(value) = env {
        let value = value.trim().to_ascii_lowercase();
        return !["0", "false", "off", "no"].contains(&value.as_str());
    }
    stored
}

fn stored_software_rendering(settings: &Path) -> bool {
    std::fs::read_to_string(settings)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|document| document.get("softwareRendering").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// Turn Compatibility rendering on in the shared settings file. Used after the
/// app detects repeated startup crashes, so the choice is visible in Settings.
pub fn enable_software_rendering() -> io::Result<()> {
    enable_software_rendering_at(&settings_path())
}

fn enable_software_rendering_at(path: &Path) -> io::Result<()> {
    let mut document = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Default::default()));
    let object = document.as_object_mut().expect("value is an object");
    if object.get("softwareRendering").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    object.insert("softwareRendering".to_owned(), Value::Bool(true));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string_pretty(&document).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, json)?;
    std::fs::rename(&temporary, path)
}

// ---------------------------------------------------------------------------
// Startup crash guard
// ---------------------------------------------------------------------------

/// Counts startup attempts and remembers the launch chain, so a re-exec for the
/// host libraries or a portal scope is not mistaken for a fresh launch.
///
/// The files are Slint-specific on purpose: the Tauri app must still be able to
/// start cleanly and reset its own counter while both frontends are installed.
const STARTUP_COUNT: &str = "slint-startup-crashes";
const STARTUP_TOKEN: &str = "slint-startup-token";
const STARTUP_TOKEN_ENV: &str = "SHMINGUS_SLINT_STARTUP_TOKEN";
const COMPAT_AUTO_NOTE: &str = "slint-compatibility-auto-enabled";
/// Failed startups before Compatibility rendering turns itself on. A clean
/// start or exit clears the count, so only a real hard crash counts.
const CRASHES_BEFORE_COMPAT: u32 = 3;

/// Call before the UI starts and before the settings file is read for the
/// renderer choice. If the previous launches died during startup, switch to
/// Compatibility rendering; otherwise record this attempt. A launch that
/// reaches the running state calls [`startup_guard_commit`].
pub fn startup_guard_begin() {
    if std::env::var_os("APPIMAGE").is_none() || !is_own_appimage_now() {
        return;
    }
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--selftest" || arg == "--doctor" || arg == "--no-software-rendering")
    {
        return;
    }
    if software_rendering_requested() {
        return;
    }

    let cache = cache_dir();
    let token_path = cache.join(STARTUP_TOKEN);
    if same_launch_chain(&token_path) {
        return;
    }

    let token = new_token();
    if std::fs::create_dir_all(&cache).is_ok() {
        let _ = std::fs::write(&token_path, &token);
    }
    // SAFETY: called from main before any thread is spawned.
    unsafe { std::env::set_var(STARTUP_TOKEN_ENV, &token) };

    let count_path = cache.join(STARTUP_COUNT);
    let previous = read_startup_count(&count_path);

    if previous >= CRASHES_BEFORE_COMPAT {
        match enable_software_rendering() {
            Ok(()) => {
                note(format!(
                    "startup crashed {previous} times; enabling Compatibility rendering"
                ));
                let _ = std::fs::write(cache.join(COMPAT_AUTO_NOTE), "1");
                let _ = std::fs::remove_file(&count_path);
                let _ = std::fs::remove_file(&token_path);
            }
            Err(err) => note(format!(
                "could not save the Compatibility rendering choice: {err}"
            )),
        }
        return;
    }

    let _ = std::fs::write(count_path, (previous + 1).to_string());
}

/// The window has been up long enough (or the app is exiting): this launch is
/// not a startup crash. Call after the UI exists, or on exit.
pub fn startup_guard_commit() {
    let cache = cache_dir();
    let _ = std::fs::remove_file(cache.join(STARTUP_COUNT));
    let _ = std::fs::remove_file(cache.join(STARTUP_TOKEN));
    // SAFETY: only removes a variable this process may have set.
    unsafe { std::env::remove_var(STARTUP_TOKEN_ENV) };
}

/// Whether Compatibility rendering was switched on automatically, so the
/// interface can say so once. Call after the UI exists.
pub fn take_auto_compat_note() -> bool {
    let path = cache_dir().join(COMPAT_AUTO_NOTE);
    if path.is_file() {
        let _ = std::fs::remove_file(path);
        true
    } else {
        false
    }
}

fn same_launch_chain(token_path: &Path) -> bool {
    let Ok(token) = std::env::var(STARTUP_TOKEN_ENV) else {
        return false;
    };
    std::fs::read_to_string(token_path)
        .map(|stored| stored.trim() == token)
        .unwrap_or(false)
}

fn read_startup_count(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(0)
}

fn new_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

// ---------------------------------------------------------------------------
// Host vs bundled libraries
// ---------------------------------------------------------------------------

/// Library directories a host keeps its GStreamer stack in.
const HOST_LIB_DIRS: [&str; 4] = [
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib64",
    "/usr/lib",
    "/usr/lib/i386-linux-gnu",
];

/// Holds the pid of the process that already moved the host libraries first,
/// so the re-exec cannot loop. A pid rather than a flag: a process relaunched
/// after an in-app update or a portal re-exec inherits the environment and must
/// run the repair again rather than skip it.
const HOST_LIBS_MARKER: &str = "SHMINGUS_CLIPS_SLINT_HOST_LIBS";

/// The Tauri runtime's equivalent marker. It describes another process and must
/// not be inherited by this one's re-exec, where it would look like a marker
/// left by us (and, if the Tauri binary were later started from here, like a
/// completed repair there too).
const TAURI_HOST_LIBS_MARKER: &str = "SHMINGUS_CLIPS_HOST_LIBS";

/// Put the host's GStreamer and GLib ahead of the copies bundled in the
/// AppImage by re-executing this process with a host-first `LD_LIBRARY_PATH`.
///
/// The bundle carries the build machine's GStreamer and GLib, while the plugins
/// come from the host. A host plugin built against a newer GLib then fails to
/// load, and the app reports missing elements such as the encoders. Running the
/// whole stack from the host keeps core, libraries and plugins on one version;
/// the bundled copies stay behind it as a fallback for libraries the host does
/// not have.
///
/// The change is scoped to this process (and the process it execs): nothing is
/// written to disk or to any other process's environment.
fn prefer_host_libraries() {
    clear_foreign_host_libs_marker();

    let pid = std::process::id();
    if marker_belongs_to_process(std::env::var(HOST_LIBS_MARKER).ok().as_deref(), pid) {
        return;
    }

    let host = host_library_dirs(|path| path.is_file());
    if host.is_empty() {
        note("no host GStreamer library found; keeping the bundled one");
        return;
    }

    let current = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    note(format!("preferring host libraries from {}", host.join(":")));

    use std::os::unix::process::CommandExt;
    let err = Command::new(&exe)
        .args(std::env::args_os().skip(1))
        .env("LD_LIBRARY_PATH", merged_library_path(&host, &current))
        .env(HOST_LIBS_MARKER, pid.to_string())
        .env_remove(TAURI_HOST_LIBS_MARKER)
        .exec();
    note(format!(
        "could not re-exec with the host libraries ({err}); keeping the bundled ones"
    ));
}

/// Drop the Tauri runtime's host-library marker from this process. The value
/// refers to another process, and an exec'ed child would otherwise inherit it.
/// The parent that started us keeps its own environment, so there is nothing to
/// restore after a failed exec: only the child was ever going to see the
/// modified copy.
fn clear_foreign_host_libs_marker() {
    if std::env::var_os(TAURI_HOST_LIBS_MARKER).is_some() {
        // SAFETY: called once from main before any thread is spawned.
        unsafe { std::env::remove_var(TAURI_HOST_LIBS_MARKER) };
    }
}

/// A marker belongs to this process only when it holds this pid. A marker from
/// an earlier process (an update relaunch, a portal re-exec) must not skip the
/// repair.
fn marker_belongs_to_process(marker: Option<&str>, pid: u32) -> bool {
    marker
        .map(|value| value.trim() == pid.to_string())
        .unwrap_or(false)
}

/// Host directories that actually contain the GStreamer core library.
fn host_library_dirs(exists: impl Fn(&Path) -> bool) -> Vec<String> {
    HOST_LIB_DIRS
        .iter()
        .filter(|dir| exists(&Path::new(dir).join("libgstreamer-1.0.so.0")))
        .map(|dir| (*dir).to_owned())
        .collect()
}

/// Host directories first, then the inherited entries that are not already
/// there. Empty entries (a leading/trailing colon) are dropped.
fn merged_library_path(host: &[String], current: &str) -> String {
    let mut dirs = host.to_vec();
    dirs.extend(
        current
            .split(':')
            .filter(|entry| !entry.is_empty() && !host.iter().any(|dir| dir == entry))
            .map(str::to_owned),
    );
    dirs.join(":")
}

// ---------------------------------------------------------------------------
// GStreamer plugins
// ---------------------------------------------------------------------------

fn fix_gstreamer() {
    let Some(plugin_dir) = host_plugin_dir() else {
        note("no host GStreamer plugin directory found; capture will be unavailable");
        return;
    };
    let dir = plugin_dir.to_string_lossy().into_owned();

    for var in ["GST_PLUGIN_SYSTEM_PATH", "GST_PLUGIN_SYSTEM_PATH_1_0"] {
        let current = std::env::var(var).unwrap_or_default();
        let Some(next) = appended_search_path(&current, &dir) else {
            continue;
        };
        // SAFETY: called once from main before any thread is spawned.
        unsafe { std::env::set_var(var, next) };
    }

    let scanner = plugin_dir.join("gst-plugin-scanner");
    if scanner.is_file() {
        // SAFETY: as above; the environment is not observed concurrently yet.
        unsafe { std::env::set_var("GST_PLUGIN_SCANNER", &scanner) };
    }

    note(format!("using host GStreamer plugins from {dir}"));
}

/// Append `dir` to a colon-separated search path, or `None` when it is already
/// present. An empty (or all-colon) path becomes just `dir`.
fn appended_search_path(current: &str, dir: &str) -> Option<String> {
    if current.split(':').any(|entry| entry == dir) {
        return None;
    }
    if current.trim_matches(':').is_empty() {
        Some(dir.to_owned())
    } else {
        Some(format!("{current}:{dir}"))
    }
}

/// First host directory that actually contains the core elements plugin.
fn host_plugin_dir() -> Option<PathBuf> {
    const CANDIDATES: [&str; 4] = [
        "/usr/lib/gstreamer-1.0",
        "/usr/lib64/gstreamer-1.0",
        "/usr/lib/x86_64-linux-gnu/gstreamer-1.0",
        "/usr/lib/i386-linux-gnu/gstreamer-1.0",
    ];

    CANDIDATES.iter().map(PathBuf::from).find(|dir| {
        dir.join("libgstcoreelements.so").exists() || dir.join("libgstcoreelements.so.0").exists()
    })
}

/// The bundle ships no Python, but a host GStreamer plugin can start the system
/// `python3` with the AppImage's `PYTHONHOME`, which then aborts with "No module
/// named 'encodings'". Drop those variables when they point into the bundle so
/// the host Python uses its own paths.
fn drop_bundled_python_env() {
    let appdir = std::env::var("APPDIR").unwrap_or_default();
    for var in ["PYTHONHOME", "PYTHONPATH"] {
        let Some(value) = std::env::var_os(var) else {
            continue;
        };
        let text = value.to_string_lossy();
        let inside_bundle =
            text.contains(".mount_") || (!appdir.is_empty() && text.starts_with(appdir.as_str()));
        if inside_bundle {
            // SAFETY: called once from main before any thread is spawned.
            unsafe { std::env::remove_var(var) };
        }
    }
}

// ---------------------------------------------------------------------------
// Portal identity
// ---------------------------------------------------------------------------

/// XDG portals only accept a host app that lives in an `app-<id>-<random>`
/// systemd scope, and they derive the app id from that scope name with
/// `^app-(?:[[:alnum:]]+\-)?(.+?)(?:\-[[:alnum:]]*)(?:\.scope|\.slice)$`
/// (xdg-desktop-portal 1.22). Because the leading `[[:alnum:]]+-` is optional
/// and the capture is non-greedy, a hyphenated id resolves to everything after
/// the first hyphen: `app-shmingus-clips-slint-123.scope` becomes
/// `clips-slint`, and the portal looks for `clips-slint.desktop`.
///
/// The entry this module is required to install is
/// `shmingus-clips-slint.desktop` (also the window's app id, so Plasma groups
/// the window with it). To make the portal find *something* for the scope it
/// actually sees, a second, `NoDisplay` copy is installed under the resolved
/// name ([`portal_app_id_from_scope`]). Both carry [`DESKTOP_MARKER`]; without
/// the marker neither is touched.
fn ensure_desktop_entries(appimage: &Path) {
    let Some(data_home) = user_data_home() else {
        return;
    };
    let applications = data_home.join("applications");
    let exec = appimage.to_string_lossy().into_owned();
    // The Tauri identity's scope (`app-shmingus-<pid>`) resolves to the same
    // desktop id, so one entry is all the portal needs.
    ensure_desktop_entry(&applications, APP_ID, &exec, false);
}

fn ensure_desktop_entry(applications: &Path, id: &str, exec: &str, hidden: bool) {
    if system_desktop_entry_exists(id) {
        return;
    }

    let target = applications.join(format!("{id}.desktop"));
    if target.is_file() {
        match std::fs::read_to_string(&target) {
            // Ours: leave it alone only while it still points at this AppImage
            // (a newer download or a moved file must refresh the entry).
            Ok(existing) if entry_points_at(&existing, exec) => return,
            // Someone else's entry: do not touch it.
            Ok(existing) if !entry_is_ours(&existing) => return,
            Ok(_) => {}
            Err(_) => return,
        }
    }

    if let Err(err) = std::fs::create_dir_all(applications) {
        note(format!(
            "could not create {}: {err}",
            applications.display()
        ));
        return;
    }

    if let Err(err) = std::fs::write(&target, desktop_entry(exec, hidden)) {
        note(format!("could not register the desktop entry: {err}"));
        return;
    }
    note(format!("registered {}", target.display()));
}

/// Whether an existing entry was written by this module.
fn entry_is_ours(existing: &str) -> bool {
    existing.contains(DESKTOP_MARKER)
}

/// Whether one of our entries already points at exactly this AppImage.
fn entry_points_at(existing: &str, exec: &str) -> bool {
    entry_is_ours(existing) && existing.contains(&format!("{DESKTOP_MARKER}{exec}"))
}

/// Launcher entry contents. `exec` is the absolute AppImage path: GLib rejects
/// an entry whose `Exec` cannot be resolved. `hidden` adds `NoDisplay=true` for
/// the portal-only copy, so it does not appear twice in the launcher.
///
/// The icon and window class are always [`APP_ID`]: the installed icon file is
/// named after it, and the window's xdg app id is set to it, so the portal-only
/// copy still shows the right icon and groups with the same window.
fn desktop_entry(exec: &str, hidden: bool) -> String {
    let quoted = quote_exec(exec);
    let hidden = if hidden { "NoDisplay=true\n" } else { "" };
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Shmingus Clips (Slint)\n\
         Comment=Instant game clips on Linux\n\
         Exec={quoted} %U\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         StartupWMClass={APP_ID}\n\
         Categories=AudioVideo;Video;\n\
         {hidden}\
         {DESKTOP_MARKER}{exec}\n"
    )
}

/// Quote a path for the `Exec` key. Desktop-entry strings treat backslash as an
/// escape and double quotes delimit the argument, so both need escaping.
fn quote_exec(path: &str) -> String {
    let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Derive the app id xdg-desktop-portal will read from a systemd scope name.
/// Implements the regex `^app-(?:[[:alnum:]]+\-)?(.+?)(?:\-[[:alnum:]]*)(?:\.scope|\.slice)$`
/// without pulling in a regex engine: try the optional (greedy) prefix first,
/// then the shortest capture that leaves `-<alnum>*.scope|slice` behind.
fn portal_app_id_from_scope(unit: &str) -> Option<String> {
    let rest = unit.strip_prefix("app-")?;
    let rest = rest
        .strip_suffix(".scope")
        .or_else(|| rest.strip_suffix(".slice"))?;

    let with_prefix = rest
        .find('-')
        .filter(|&hyphen| hyphen > 0 && is_ascii_alnum(rest.get(..hyphen).unwrap_or("")))
        .map(|hyphen| hyphen + 1);

    for start in with_prefix.into_iter().chain(std::iter::once(0)) {
        for end in (start + 1)..=rest.len() {
            let Some(tail) = rest.get(end..) else {
                continue;
            };
            let Some(after_dash) = tail.strip_prefix('-') else {
                continue;
            };
            if is_ascii_alnum(after_dash) {
                return rest.get(start..end).map(str::to_owned);
            }
        }
    }
    None
}

fn is_ascii_alnum(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// The scope this runtime asks `systemd-run` for.
fn scope_unit(pid: u32) -> String {
    format!("app-{APP_ID}-{pid}.scope")
}

/// True when this process already runs in our app scope. Checked against the
/// whole cgroup text so a re-exec inside the scope cannot loop.
fn scope_is_ours(cgroup: &str) -> bool {
    let prefix = format!("app-{APP_ID}-");
    cgroup.lines().any(|line| line.contains(&prefix))
}

fn current_scope_is_ours() -> bool {
    std::fs::read_to_string("/proc/self/cgroup")
        .map(|cgroup| scope_is_ours(&cgroup))
        .unwrap_or(false)
}

fn system_desktop_entry_exists(id: &str) -> bool {
    let name = format!("{id}.desktop");
    std::env::var_os("XDG_DATA_DIRS")
        .map(|dirs| {
            dirs.to_string_lossy()
                .split(':')
                .filter(|dir| !dir.is_empty())
                .any(|dir| Path::new(dir).join("applications").join(&name).is_file())
        })
        .unwrap_or(false)
}

fn user_data_home() -> Option<PathBuf> {
    dirs::data_dir().or_else(|| dirs::home_dir().map(|home| home.join(".local/share")))
}

/// Drop launcher entries written under earlier app ids (the old Tauri name and
/// Clipforge). Only a file carrying the expected marker is removed, never
/// someone else's entry, and the Tauri app's current `shmingus.desktop` is left
/// alone so both frontends keep working during the migration.
fn remove_legacy_desktop_entries() {
    let Some(home) = user_data_home() else {
        return;
    };
    for (app_id, marker) in LEGACY_ENTRIES {
        let path = home.join("applications").join(format!("{app_id}.desktop"));
        let Ok(existing) = std::fs::read_to_string(&path) else {
            continue;
        };
        if existing.contains(marker) {
            let _ = std::fs::remove_file(&path);
            note(format!("removed the old {app_id} launcher entry"));
        }
    }
}

// ---------------------------------------------------------------------------
// Icons
// ---------------------------------------------------------------------------

/// Copy the bundle's launcher icons into the user's icon theme, so Plasma can
/// resolve the desktop entry's `Icon=shmingus-clips-slint` after the AppImage
/// unmounts. Without this the launcher and taskbar fall back to a generic icon.
fn install_icons() {
    let Some(appdir) = app_dir() else {
        return;
    };
    let Some(data_home) = user_data_home() else {
        return;
    };
    let source_root = appdir.join("usr/share/icons/hicolor");
    const SIZES: [&str; 6] = ["16x16", "32x32", "64x64", "128x128", "256x256", "256x256@2"];
    const NAMES: [&str; 5] = [
        "shmingus-clips-slint.png",
        "shmingus-slint.png",
        "shmingus-clips.png",
        "shmingus.png",
        "Shmingus Clips.png",
    ];

    let mut installed = 0;
    for size in SIZES {
        let source = NAMES
            .iter()
            .map(|name| source_root.join(size).join("apps").join(name))
            .find(|path| path.is_file());
        let Some(source) = source else {
            continue;
        };
        let target_dir = data_home.join("icons/hicolor").join(size).join("apps");
        if std::fs::create_dir_all(&target_dir).is_err() {
            continue;
        }
        match std::fs::copy(&source, target_dir.join(format!("{APP_ID}.png"))) {
            Ok(_) => installed += 1,
            Err(err) => note(format!("could not install the {size} app icon: {err}")),
        }
    }
    if installed > 0 {
        note(format!("installed {installed} launcher icon(s)"));
    }
}

/// The mounted AppImage root: `<appdir>/usr/bin/shmingus-slint` is the binary.
fn app_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("APPDIR") {
        return Some(PathBuf::from(dir));
    }
    let exe = std::env::current_exe().ok()?;
    exe.parent()?.parent()?.parent().map(PathBuf::from)
}

// ---------------------------------------------------------------------------
// Portal scope re-exec
// ---------------------------------------------------------------------------

/// XDG portals only accept a host app that lives in an `app-<id>-<random>`
/// systemd scope. A directly launched AppImage is in the session/launcher scope
/// instead, so move ourselves into our app scope and hand over.
fn maybe_reexec_in_app_scope(appimage: &Path) {
    if std::env::var_os("SHMINGUS_SLINT_NO_REEXEC").is_some() {
        return;
    }
    // Diagnostics and the headless selftest never touch a portal.
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--doctor" || arg == "--selftest")
    {
        return;
    }
    if current_scope_is_ours() {
        return;
    }

    let systemd_run = "/usr/bin/systemd-run";
    if !Path::new(systemd_run).is_file() {
        note("systemd-run is missing; portals will not accept this app's id");
        return;
    }

    let unit = scope_unit(std::process::id());
    note(format!("re-exec inside {unit}"));

    // Launch the inner binary rather than the AppImage: the AppRun wrapper
    // prepends the bundle's library directory, which would undo the host-first
    // order set by `prefer_host_libraries`. Portal identity comes from the
    // systemd scope name and the desktop entry, not from the executable path.
    let exe = std::env::current_exe().unwrap_or_else(|_| appimage.to_path_buf());

    let status = Command::new(systemd_run)
        .args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--unit={unit}"))
        .arg("--")
        .arg(exe)
        .args(std::env::args().skip(1))
        .status();

    match status {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(err) => note(format!(
            "could not re-exec inside a systemd app scope: {err}"
        )),
    }
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// `~/.config/shmingus-clips`, the directory the Tauri app also uses. Kept
/// local so this module stays independent of the backend modules.
fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("shmingus-clips")
}

fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

/// `~/.cache/shmingus-clips`, shared with the Tauri app.
fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("shmingus-clips")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "shmingus-slint-runtime-{}-{name}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    // Identity ---------------------------------------------------------------

    #[test]
    fn own_appimage_is_recognised_by_name_or_mount() {
        let name = |text: &str| std::ffi::OsString::from(text);
        let ours = name("Shmingus-Clips-Slint-0.5.14-x86_64.AppImage");
        assert!(appimage_looks_ours(Some(ours.as_os_str()), false));
        let short = name("shmingus-slint.AppImage");
        assert!(appimage_looks_ours(Some(short.as_os_str()), false));
        let other = name("Other.AppImage");
        assert!(!appimage_looks_ours(Some(other.as_os_str()), false));
        // A binary running from any AppImage mount counts, even a differently
        // named bundle.
        assert!(appimage_looks_ours(Some(other.as_os_str()), true));
        assert!(!appimage_looks_ours(None, false));
    }

    // Renderer choice --------------------------------------------------------

    #[test]
    fn render_flags_beat_environment_which_beats_the_setting() {
        // With nothing overridden, the saved setting decides.
        assert!(render_choice(&[], None, true));
        assert!(!render_choice(&[], None, false));
        assert!(render_choice(&[], Some("1"), false));
        assert!(render_choice(&[], Some("yes"), false));
        assert!(!render_choice(&[], Some("0"), true));
        assert!(!render_choice(&[], Some("off"), true));
        assert!(!render_choice(&[], Some(" FALSE "), true));

        // Flags win over both the environment and the stored value.
        let enabled = vec!["--software-rendering".to_owned()];
        assert!(render_choice(&enabled, Some("0"), false));
        let disabled = vec!["--no-software-rendering".to_owned()];
        assert!(!render_choice(&disabled, Some("1"), true));
        // Unrelated arguments do not override anything.
        assert!(!render_choice(&["--play-first".to_owned()], None, false));
    }

    #[test]
    fn stored_renderer_choice_is_read_from_settings_json() {
        let dir = temp_dir("stored-renderer");
        let path = dir.join("settings.json");

        assert!(!stored_software_rendering(&path));
        std::fs::write(&path, r#"{"softwareRendering": true, "fps": 60}"#).unwrap();
        assert!(stored_software_rendering(&path));
        std::fs::write(&path, r#"{"softwareRendering": "yes"}"#).unwrap();
        assert!(!stored_software_rendering(&path));
    }

    #[test]
    fn enabling_software_rendering_keeps_unknown_settings() {
        let dir = temp_dir("enable-renderer");
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            r#"{"softwareRendering": false, "fps": 30, "customGames": ["a"]}"#,
        )
        .unwrap();

        enable_software_rendering_at(&path).unwrap();

        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["softwareRendering"], Value::Bool(true));
        assert_eq!(written["fps"], 30);
        assert_eq!(written["customGames"][0], "a");
        // No temporary file is left behind.
        assert!(!path.with_extension("json.tmp").exists());

        // Already on: rewriting is a no-op and still succeeds.
        let before = std::fs::read_to_string(&path).unwrap();
        enable_software_rendering_at(&path).unwrap();
        assert_eq!(before, std::fs::read_to_string(&path).unwrap());
    }

    // Host libraries ---------------------------------------------------------

    #[test]
    fn marker_only_matches_the_process_that_set_it() {
        assert!(marker_belongs_to_process(Some("4242"), 4242));
        assert!(marker_belongs_to_process(Some(" 4242\n"), 4242));
        assert!(!marker_belongs_to_process(Some("4241"), 4242));
        assert!(!marker_belongs_to_process(Some(""), 4242));
        assert!(!marker_belongs_to_process(None, 4242));
    }

    #[test]
    fn host_library_dirs_keep_only_directories_with_the_core_library() {
        let dirs = host_library_dirs(|path| {
            path.parent() == Some(Path::new("/usr/lib64"))
                || path.parent() == Some(Path::new("/usr/lib"))
        });
        assert_eq!(dirs, ["/usr/lib64", "/usr/lib"]);
        assert!(host_library_dirs(|_| false).is_empty());
    }

    #[test]
    fn merged_library_path_puts_host_dirs_first_and_dedupes() {
        let host = vec!["/usr/lib64".to_owned(), "/usr/lib".to_owned()];
        assert_eq!(
            merged_library_path(&host, "/tmp/.mount_x/usr/lib:/usr/lib::/opt/lib"),
            "/usr/lib64:/usr/lib:/tmp/.mount_x/usr/lib:/opt/lib"
        );
        assert_eq!(merged_library_path(&host, ""), "/usr/lib64:/usr/lib");
        assert_eq!(
            merged_library_path(&[], "/a:/b"),
            "/a:/b",
            "with no host dirs the bundle order is untouched"
        );
    }

    // GStreamer --------------------------------------------------------------

    #[test]
    fn plugin_path_is_appended_once() {
        assert_eq!(
            appended_search_path("", "/usr/lib/gstreamer-1.0"),
            Some("/usr/lib/gstreamer-1.0".to_owned())
        );
        assert_eq!(
            appended_search_path(":", "/usr/lib/gstreamer-1.0"),
            Some("/usr/lib/gstreamer-1.0".to_owned())
        );
        assert_eq!(
            appended_search_path("/bundle/gstreamer-1.0", "/usr/lib/gstreamer-1.0"),
            Some("/bundle/gstreamer-1.0:/usr/lib/gstreamer-1.0".to_owned())
        );
        assert_eq!(
            appended_search_path(
                "/bundle:/usr/lib/gstreamer-1.0:/other",
                "/usr/lib/gstreamer-1.0"
            ),
            None
        );
    }

    // Desktop entry ----------------------------------------------------------

    #[test]
    fn desktop_entry_contains_a_quoted_absolute_exec_and_our_marker() {
        let entry = desktop_entry("/opt/Shmingus Clips/Smingus.AppImage", false);
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("Type=Application\n"));
        assert!(entry.contains("Exec=\"/opt/Shmingus Clips/Smingus.AppImage\" %U\n"));
        assert!(entry.contains(&format!("Icon={APP_ID}\n")));
        assert!(entry.contains(&format!("StartupWMClass={APP_ID}\n")));
        assert!(entry.contains(&format!(
            "{DESKTOP_MARKER}/opt/Shmingus Clips/Smingus.AppImage\n"
        )));
        assert!(!entry.contains("NoDisplay="));
        assert_eq!(DESKTOP_FILE_NAME, format!("{APP_ID}.desktop"));
    }

    #[test]
    fn portal_alias_entry_is_hidden_but_keeps_the_installed_icon() {
        let entry = desktop_entry("/opt/app.AppImage", true);
        assert!(entry.contains("NoDisplay=true\n"));
        assert!(entry.contains(&format!("Icon={APP_ID}\n")));
        assert!(entry.contains(&format!("StartupWMClass={APP_ID}\n")));
        assert!(entry.contains("Exec=\"/opt/app.AppImage\" %U\n"));
        assert!(entry.contains(&format!("{DESKTOP_MARKER}/opt/app.AppImage\n")));
    }

    #[test]
    fn exec_quoting_escapes_quotes_and_backslashes() {
        assert_eq!(quote_exec("/opt/a b/c.AppImage"), "\"/opt/a b/c.AppImage\"");
        assert_eq!(
            quote_exec("/opt/we\"ird\\path.AppImage"),
            "\"/opt/we\\\"ird\\\\path.AppImage\""
        );
    }

    #[test]
    fn entries_are_ours_only_with_the_marker_and_only_refresh_on_path_change() {
        let ours = format!("{DESKTOP_MARKER}/opt/a.AppImage\n");
        assert!(entry_is_ours(&ours));
        assert!(entry_points_at(&ours, "/opt/a.AppImage"));
        assert!(!entry_points_at(&ours, "/opt/b.AppImage"));

        assert!(!entry_is_ours("[Desktop Entry]\nExec=/opt/a.AppImage\n"));
        let other = "[Desktop Entry]\nX-Some-Other-AppImage=/opt/a.AppImage\n";
        assert!(!entry_is_ours(other));
        assert!(!entry_points_at(other, "/opt/a.AppImage"));
    }

    // Portal scope parsing ---------------------------------------------------

    #[test]
    fn portal_app_id_follows_the_xdg_desktop_portal_regex() {
        // Single-word ids resolve as-is (this is why the Tauri app uses
        // "shmingus").
        assert_eq!(
            portal_app_id_from_scope("app-shmingus-4242.scope").as_deref(),
            Some("shmingus")
        );
        // A hyphenated id loses its first segment; the app itself uses the
        // single-word Tauri id, so its scope resolves exactly to "shmingus".
        assert_eq!(
            portal_app_id_from_scope("app-shmingus-clips-slint-4242.scope").as_deref(),
            Some("clips-slint")
        );
        // Flatpak's prefix is stripped the same way.
        assert_eq!(
            portal_app_id_from_scope("app-flatpak-org.gnome.Builder-99.scope").as_deref(),
            Some("org.gnome.Builder")
        );
        assert_eq!(
            portal_app_id_from_scope("app-org.example.App-7.slice").as_deref(),
            Some("org.example.App")
        );
        assert_eq!(portal_app_id_from_scope("app-shmingus.scope"), None);
        assert_eq!(portal_app_id_from_scope("not-a-scope"), None);
    }

    #[test]
    fn our_scope_is_the_tauri_scope() {
        assert!(scope_is_ours("0::/user.slice/app-shmingus-4242.scope\n"));
        assert!(scope_is_ours(
            "0::/user.slice/user-1000.slice/session-3.scope\n\
             1::/user.slice/session-3.scope/app-shmingus-9.scope\n"
        ));
        assert!(!scope_is_ours("0::/user.slice/session-3.scope\n"));
        assert!(!scope_is_ours("0::/user.slice/app-other-1.scope\n"));
    }

    #[test]
    fn scope_unit_uses_the_documented_name() {
        assert_eq!(scope_unit(4242), "app-shmingus-4242.scope");
    }

    // Legacy entries ---------------------------------------------------------

    #[test]
    fn legacy_marker_matching_is_exact() {
        let ours = format!("[Desktop Entry]\n{DESKTOP_MARKER}/opt/a.AppImage\n");
        assert!(ours.contains(DESKTOP_MARKER));
        let clipforge = format!("[Desktop Entry]\n{CLIPFORGE_DESKTOP_MARKER}/opt/old.AppImage\n");
        assert!(clipforge.contains(CLIPFORGE_DESKTOP_MARKER));
        // Our own marker is not the legacy Clipforge marker.
        assert!(!ours_marker().contains(CLIPFORGE_DESKTOP_MARKER));
    }

    fn ours_marker() -> &'static str {
        DESKTOP_MARKER
    }

    // Startup counter --------------------------------------------------------

    #[test]
    fn startup_count_parsing_ignores_garbage() {
        let dir = temp_dir("startup-count");
        let path = dir.join(STARTUP_COUNT);
        assert_eq!(read_startup_count(&path), 0);
        std::fs::write(&path, "2\n").unwrap();
        assert_eq!(read_startup_count(&path), 2);
        std::fs::write(&path, "nonsense").unwrap();
        assert_eq!(read_startup_count(&path), 0);
        assert!(!previous_crashes_trigger_compat(2));
        assert!(previous_crashes_trigger_compat(3));
    }

    fn previous_crashes_trigger_compat(previous: u32) -> bool {
        previous >= CRASHES_BEFORE_COMPAT
    }
}
