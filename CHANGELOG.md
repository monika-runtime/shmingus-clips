# Changelog

## 0.6.14

- The microphone branch has a limiter after the gate: peaks are held 2 dB below full scale and the gain recovers slowly, so a shout cannot clip the encoded track. It only controls the gain the app applies; clipping at the microphone itself still needs a lower system input volume.

## 0.6.13

- The microphone gate ramps its gain instead of jumping: it opens as soon as your voice crosses the marker, waits until the input has stayed clearly below it before closing, and fades out gently. That removes the hard cuts and the chatter around the threshold.

## 0.6.12

### Microphone
- Noise suppression now uses RNNoise, bundled in the app as the pure-Rust `nnnoiseless` crate. It removes keyboards, cups and rustling that WebRTC's suppressor let through, and it runs before the gate.
- The input sensitivity gate is laid out like Discord's: a live level bar, a draggable marker, and a dimmed region showing exactly what is muted. It applies without restarting the buffer, and the value reads "Mutes below N dB".
- Fixed the gate measuring its own muted output, which let one quiet moment mute the microphone for the rest of a recording. Only the microphone's own probe drives it now.
- The meter shows the level after denoising and after the microphone volume, and it restarts whenever the Audio page is shown, including when returning from the Library.
- The microphone device picker works again. Its rows never received the click because the selection ran after the popup closed; it now opens as a full-window menu and reports the choice first.

### Interface
- Page notices sit above the page content as a strip that starts at the sidebar edge. The blocking "This version can no longer upload" banner is visually urgent instead of blending in.
- The app checks the update feed shortly after launch and every twelve hours, and the recommended update banner no longer mentions uploads.
- "Maximum width" is now Resolution, listed as Native, 1280×720, 1920×1080, 2560×1440 and 3840×2160.
- Encoder names match everywhere: Auto resolves to `NVENC H.264` or `x264`, the same labels as the options.
- The window sets the correct XDG application id, so KWin shows the app icon in the window menu instead of a generic Wayland icon.

### Packaging
- The AppImage carries `THIRD-PARTY-NOTICES.md` with the notice required by `nnnoiseless` (BSD-3-Clause).

## 0.6.11

- The tray icon is the app's own icon instead of a red recording dot, so it no longer looks like the recorder indicator KDE adds while the buffer runs.
- The window sets its own icon too, which covers X11 and window menus that read the icon property. On Wayland the title bar still resolves the icon from the desktop entry, which points at the same image.
- Updating now guarantees the previous build exits within a few seconds, so an update cannot leave two sessions running at once.

## 0.6.10

- Page notices sit above the page content as a full-width strip that starts at the sidebar edge, instead of scrolling with the body.
- The blocking "This version can no longer upload" banner uses a stronger red fill, a thicker border and a larger marker, so it stands out from the theme the way an urgent notice should.

## 0.6.9

- Updating no longer leaves the previous AppImage mount server running. The relaunch inherited the AppImage runtime's mount descriptor (fd 1023), which kept every old mount busy so its FUSE server could never unmount. The new build is now started with only stdin, stdout and stderr.

## 0.6.8

- The update banners put their buttons at the right edge of the banner, instead of leaving a wide gap after them. The layout inside the banner kept its content width, so the flexible text never pushed the buttons across.

## 0.6.7

- The recommended update banner no longer mentions uploads; only the blocking banner does, and only when the server actually refuses the build.
- Experimental microphone noise suppression under Settings > Audio, using WebRTC's noise suppressor for fans, hum and keyboard noise. It restarts the buffer when switched.

## 0.6.6

- The app checks the update feed shortly after launch and every twelve hours, so the update banner appears on its own instead of waiting for Settings.
- Two distinct update banners: "Shmingus Clips X is available" when uploads and sharing still work on this build, and "This version can no longer upload" when the share server refuses it. The blocking one takes priority.

## 0.6.5

- Signing out keeps the sign-in button in the same place beside the account name instead of sending it to the far edge, and the account row is vertically centred.
- "Choose a running program" and "Add game manually" sit side by side, since they are two ways to do the same thing.

## 0.6.4

- Installing an update now quits the app through its normal shutdown and starts the new build a second later, instead of exiting abruptly. The hard exit could crash inside the NVIDIA driver while the window was torn down (SIGSEGV in `_glViewport`), which left a crash report even though the update itself had worked.

## 0.6.3

- A failed signature check removes the downloaded update file instead of leaving it beside the AppImage.
- Release used to exercise the in-app updater from 0.6.2.

## 0.6.2

- The updater decodes Tauri's base64-wrapped minisign public key and signature before checking them. Signed AppImage updates now install instead of failing with "bad update public key".
- The error shown by an unpackaged build now reads "this build is not the packaged AppImage, so it cannot update itself".

## 0.6.1

- The replay buffer bar on the Dashboard fills with the accent gradient from the original app instead of a flat colour.
- Launcher entries left by earlier builds (the Tauri product name and the development "(Slint)" entries) are removed on launch, so the menu keeps one Shmingus Clips shortcut.

## 0.6.0

The native Rust + Slint rewrite of the desktop app. It keeps the same application id, settings file, clip library, desktop entry and update feed as 0.5.14, so an existing install updates in place and keeps its clips and preferences.

### Capture
- Screen capture, encoding and the one second replay buffer run in the native app through the ScreenCast portal, with NVENC or x264.
- Desktop audio and microphone are separate AAC tracks plus a mixed track every player understands.
- The microphone and desktop audio switches mute their track in place. They no longer restart the pipeline or clear the buffer.
- Held seconds, buffer meter and status update live from the capture engine.

### Hotkeys
- Global hotkeys bind at startup through one portal session: `Alt+C` saves a clip, `Ctrl+Alt+B` toggles the buffer, `Ctrl+Alt+M` mutes the microphone.
- Verified while a game has focus, with and without the game window targeted.

### Library and player
- Native library with thumbnails, search, filters, favorites, rename, reveal, export, delete and shared badges.
- Embedded player with seek, mute, favorite, share, delete, and inline trim with a range preview.
- Menu actions no longer stall the window: thumbnails are cached, and delete and thumbnail refresh run off the interface thread.

### Sharing
- Authentik sign in and uploads to the self hosted share service from the player or a card menu.
- Account panel with the Authentik profile picture, a compact server row with its Test button, and a Remove button per clip.
- Deleting or unsharing a clip removes it from the server as well.

### Settings
- Capture, audio, hotkeys, storage, sharing, app, updates and diagnostics, laid out like the original and tightened throughout.
- Custom games pick from a searchable list of running programs.
- Maximum width and encoding live under Capture, where they belong.
- Reset to defaults appears only on the App page.

### Desktop integration
- Tray with Open, Save clip, Start or stop the buffer, and Quit, plus close to tray, launch at login and a single instance.
- The app runs in its own systemd app scope, so the portals resolve the `shmingus` identity.

### Diagnostics and updates
- Live environment checks, a headless encode and remux self test, and a copyable bug report that reuses the last self test and confirms the copy.
- Signed AppImage updates through `latest.json`, installed in place.
- Game detection covers Steam, Heroic, Epic and custom process names.

### Packaging
- CI builds, signs and publishes only the Slint AppImage, and each release carries this changelog.
