# Shmingus Clips

Instant game clips for Linux. Shmingus Clips keeps a rolling replay buffer of
your screen and audio, and saves the last N seconds to an MP4 the moment you
hit a hotkey - no recording session to start, no cloud account.

The application is a native Rust binary with a Slint interface. It is built for
KDE Plasma on Wayland and uses the XDG desktop portals for screen capture and
global shortcuts.

Version 0.6 is the native rewrite that replaced the original Tauri build. It
keeps the same application id, settings file, clip library, desktop entry and
update feed, so an existing 0.5.14 install updates in place and keeps its clips
and preferences.

## What it does

- **Replay buffer** - captures one monitor through the ScreenCast portal via
  PipeWire, encodes with NVENC when available (x264 fallback), and keeps 5-300s
  of footage in 1-second MPEG-TS fragments.
- **Mixed audio, separate tracks** - clips start with a desktop + microphone mix
  that every player understands, followed by the isolated desktop and microphone
  AAC tracks for editing. Volumes, input device and an experimental makeup gain
  are configurable, with a live level meter.
- **Global hotkey** - saves the last N seconds (`ALT+c` by default) through the
  GlobalShortcuts portal, so it works while a game has focus.
- **Audible and desktop confirmation** - a short chime plays and a notification
  appears when a clip is saved, so you know it worked even when a fullscreen
  game hides notifications.
- **Game detection and auto-capture** - recognises Steam games, Heroic titles,
  Epic builds (Fortnite included) and process names you add yourself. With
  auto-start on, the buffer starts when a game launches, saves the buffered
  moments when it exits or crashes, and stops.
- **Library** - thumbnails, search, sorting, All/Favorites/Shared/game filters,
  favorites, rename, reveal, export, delete and a shared badge.
- **Player** - embedded in the main window: play, seek, skip, mute, favorite,
  share and delete. Trim clip puts two draggable handles on the timeline,
  previews only the selected range and saves it as a new clip.
- **Sharing** - upload a clip to the self-hosted share service from the player
  or context menu. You get a short link, a viewer page, Discord embeds, Range
  streaming, account-only uploads through Authentik, and removal from the
  server when you delete or unshare the clip.
- **Themes** - Lime, Violet, Cyan lab and Amber tape, applied instantly and
  remembered.
- **Tray** - open the app, save a clip, start/stop the buffer, or quit. Closing
  the window can leave the app in the tray. Launch at login is supported.
- **Updates** - signed AppImage updates, verified with the project key and
  installed in place.
- **Diagnostics** - live environment checks, a copyable bug report and a
  headless encode/remux self-test.

## Requirements

- Wayland session with `xdg-desktop-portal` and a ScreenCast backend
  (`xdg-desktop-portal-kde` or `-gnome`)
- PipeWire with the PulseAudio compatibility layer (`pipewire-pulse`,
  `pulseaudio-utils` for `pactl`)
- GStreamer 1.24+ with `pipewiresrc`, `x264enc`, `mpegtsmux`, `splitmuxsink`
  (plus `nvcodec`/`nvh264enc` for NVIDIA hardware encoding)
- FFmpeg and FFprobe
- `curl` for sign-in, sharing and update checks
- `wl-clipboard` or `xclip` so Diagnostics can copy a bug report
- A working OpenGL or software renderer for the Slint window

On Arch:

```bash
sudo pacman -S --needed pipewire pipewire-pulse pipewire-audio \
  gst-plugins-base gst-plugins-good gst-plugins-bad gst-plugin-pipewire \
  gst-plugins-ugly gst-libav nvidia-utils ffmpeg curl wl-clipboard \
  xdg-desktop-portal xdg-desktop-portal-kde
```

## Build and run

```bash
cargo run --manifest-path slint-app/Cargo.toml
cargo build --release --manifest-path slint-app/Cargo.toml
cargo test --manifest-path slint-app/Cargo.toml
```

Tagged releases are built by GitHub Actions as a signed AppImage. `latest.json`
in the release is the update feed; the in-app updater verifies the signature,
replaces the AppImage and relaunches. Each release page carries the change log
generated from the commits since the previous tag.

The development binary only receives a portal identity when it runs as its own
desktop app. Launch it through a transient systemd unit named after the app
(`systemd-run --user --unit="app-shmingus@dev" ...`) rather than from a shell,
or the packaged AppImage, which repairs its identity itself.

## First run

1. Open Shmingus Clips, go to **Settings > Capture** and press **Choose screen**.
   KDE asks which monitor to share and remembers it next time.
2. Press **Start replay buffer** (or the tray item). The first start may open the
   screen-share dialog; later starts reuse the authorisation.
3. KDE asks once to approve the global hotkeys. After that `Alt+C` saves a clip,
   `Ctrl+Alt+B` toggles the buffer and `Ctrl+Alt+M` mutes the mic.
4. Clips land in `~/Videos/Shmingus Clips/<Game>/`.

## Architecture

```
slint-app/
  ui/                 Slint screens: app, rail, dashboard, library, player,
                      settings, share/rename/trim dialogs
  src/main.rs         state, models, timers and the bridge to the backend
  src/backend/
    capture/          portal ScreenCast, GStreamer pipeline, TS ring, saving
    detect/           /proc, Steam/Heroic/Epic and custom game detection
    shortcuts.rs      GlobalShortcuts portal bindings
    library.rs        JSON clip index, thumbnails, trim, export, delete
    media.rs          embedded GStreamer player
    sharing.rs        share server client
    auth.rs           Authentik OIDC with PKCE
    settings.rs       shared settings.json
    desktop/          tray, close-to-tray, autostart, single instance
    runtime.rs        AppImage and portal environment repairs
    diagnostics.rs    environment checks and bug report
    selftest.rs       headless encode/remux self-test
    updater.rs        signed update check, download and install
```

Capture pipeline (one GStreamer thread, no GTK main loop):

```
pipewiresrc -> videorate -> videoconvert -> [videoscale] -> nvh264enc|x264enc
                                                        -> h264parse -> queue -+
pulsesrc (sink.monitor) -> volume -> audioconvert -> audioresample -> avenc_aac -+ splitmuxsink (1s MPEG-TS)
pulsesrc (mic)          -> volume -> audioconvert -> audioresample -> avenc_aac -+
```

Saving a clip asks `splitmuxsink` to split immediately, concatenates the last N
fragments (keeping every stream with `-map 0`), remuxes to MP4 with
`-c copy -movflags +faststart`, and writes a thumbnail.

## Data locations

| What | Path |
|------|------|
| Settings | `~/.config/shmingus-clips/settings.json` |
| Slint UI state (theme) | `~/.config/shmingus-clips/slint-ui.json` |
| Library index | `~/.config/shmingus-clips/library.json` |
| Thumbnails, temp segments | `~/.cache/shmingus-clips/` |
| Clips | `~/Videos/Shmingus Clips/` (configurable) |
| Exports | `~/Videos/Shmingus Clips/Exports/` |

## Known limitations

- Wayland only; X11 sessions are not supported.
- Monitor capture, not per-window capture: the portal owns window selection.
- No in-game overlay.
- Game detection covers Steam (full), Heroic via its launch environment, and
  Epic/Fortnite by process name or launcher command line. Other launchers can
  be added by process name.
- **Anti-cheat friendly**: Shmingus Clips never injects into a game, draws an
  overlay inside it, reads its memory or simulates input. Detection reads only
  `/proc` names and environments, and capture goes through the desktop portal,
  so EAC-protected titles such as Fortnite run alongside it. The game and the
  anti-cheat still decide whether screen capture is allowed.
- The replay buffer is held on disk as 1-second TS fragments, so a clip can be
  up to ~1s shorter than the configured window.

## Sharing

`share-server/` is a standalone Rust service (Axum + SQLite + disk) that turns
clips into links. It is separate from the desktop app.

```bash
cd share-server
cargo run --release            # http://0.0.0.0:8080, data in ./data
# or: docker compose up -d --build
```

Set `SHARE_PUBLIC_URL` to the public HTTPS address (for example
`https://clips.shmingus.net`), put that address in **Settings > Sharing**, and
upload a clip from the player or its right-click menu. Links use
`/{username}/{slug}`.

Uploads are authenticated with Authentik. The service is provisioned with the
public OIDC client `Clips` on `https://auth.shmingus.net`; set
`SHARE_AUTHENTIK_ISSUER`, `SHARE_AUTHENTIK_CLIENT_ID` and optionally
`SHARE_AUTHENTIK_REQUIRED_GROUP`. Sign in from **Settings > Sharing**; the
system browser handles the login with authorization code + PKCE. Viewing links
never requires an account.

## Verification

```bash
cargo test --manifest-path slint-app/Cargo.toml
```

In the app, **Settings > Diagnostics** runs the live environment checks and a
headless self-test that exercises the real encoder, segment, remux and thumbnail
path without the portal.

## Licence

Shmingus Clips is proprietary software. Copyright (c) 2026 Shmingus.net. All
rights reserved. It may not be copied, modified or distributed without written
permission. See [`LICENSE`](LICENSE).

The microphone denoiser is `nnnoiseless` (BSD-3-Clause, a Rust port of RNNoise),
statically linked. Its required notice is in
[`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md) and ships inside the AppImage.
