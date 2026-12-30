# ADR 0024: Linux Desktop Backend

- **Status:** Accepted
- **Date:** 2026-12-29

## Context & Pitfalls
The core was written behind platform seams, but on Linux most of them returned "unsupported". HEIF files did not open, every double-click started another process, no folder could be added from the UI, and "Follow System" was always light.

- **HEIF needs a patented codec.** Building `libheif` from source breaks ADR 0004. Linking it breaks machines without it and mixes LGPL code into the binary (ADR 0003).
- **There is no single native look.** GNOME and KDE differ. Slint fixes the widget style at compile time and has announced that every built-in style except Fluent will be deprecated.
- **Wayland forbids stealing focus.** A running instance cannot raise its window when a second launch forwards a file to it.
- **Home folders contain symlinks**, which the scanner refuses on purpose.

## Decision
1. **`crates/platform-linux`** holds all Linux services behind safe functions. `unsafe` is limited to `heif`, `playback`, `activate` and `memory`.
2. **HEIF and AVIF:** open the distribution's `libheif.so.1` with `dlopen` on the first such file. Nothing is linked or bundled. Without the library the viewer reports a missing codec, as it does on Windows without the HEVC extension.
3. **Image viewer:**
   - A Unix socket in `$XDG_RUNTIME_DIR` forwards launches to the running instance. A lock file decides who owns the socket.
   - The second launch passes on its `XDG_ACTIVATION_TOKEN`, and the first instance redeems it with `xdg-activation-v1`.
   - *Settings → System Integration* installs a desktop entry and icon, and can put Albumen first in `mimeapps.list`. Removing it restores the previous defaults.
4. **Look and feel:** one layout and the Fluent widget style on every platform. `theme.slint` takes the color scheme, accent color, contrast and reduced motion from the XDG desktop portal and follows changes. The window manager draws the frame. Do not imitate Adwaita or Breeze. All text is sans-serif: the desktop's own choice when it is one, and a Chinese sans-serif (黑体) for Han characters.
5. **Files:** the portal's folder dialog, the FreeDesktop trash, and XDG directories (`~/.local/share/albumen` for precious data, `~/.cache/albumen` for the rest). Paths chosen by the user are resolved to their real location first.
6. **Drives** are identified by filesystem UUID from `/proc/self/mountinfo`, so an unplugged drive is offline instead of empty (ADR 0007).
7. **D-Bus** uses `zbus` 6 from plain threads with `block_on`. No `tokio` (ADR 0012).

8. **Video** through GStreamer, see [ADR 0013](0013-video-and-live-photo-os-media-backend.md).
9. **Packages** are built once on Ubuntu 22.04 with `nfpm`, see [RELEASE.md](../RELEASE.md).
10. **Scanning.** Live mode watches subdirectories with inotify and coalesces changes for 700 ms. After an overflow, everything is scanned and new folders are watched. A folder that is gone is looked for every three seconds. Startup mode scans once and manual mode waits for an explicit request. Scan workers lower their scheduling priority with `nice(10)` (ADR 0021).

## Consequences
- The first HEIF file costs one library load. Startup costs nothing.
- `zbus` is compiled twice on Linux until Slint moves to version 6.
- Self-update is disabled. The `.deb`, `.rpm` and Arch packages are updated by the package manager.
- An app from a package does not offer to register itself, because the package brings the desktop entry.
- A bare window manager without a portal starts in light mode and cannot show the folder dialog.

## Not done yet
- Raising the window on X11 when a file is forwarded.

## Re-evaluation Triggers
- Slint ships native-looking styles again, or drops Fluent.
- HEIF crashes in `libheif` become common enough to need the separate decoder process from ADR 0012.
