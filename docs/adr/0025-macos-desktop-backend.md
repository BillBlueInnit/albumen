# ADR 0025: macOS Desktop Backend

- **Status:** Accepted, experimental
- **Date:** 2026-12-30

## Context & Pitfalls
The owner wants a macOS version in the style of the system, for Apple silicon only. Nobody who works on Albumen has a Mac, so everything has to be proven by CI, which does have them.

- **The Finder does not pass files as arguments.** It sends a message to the application's delegate, which belongs to winit, and winit ignores it.
- **HEVC needs a licensed decoder**, as everywhere else (ADR 0003).
- **There is no certificate.** An app that is not notarized is blocked the first time it is opened.
- **`FSEvents` and `AVFoundation`** need callbacks and queues whose mistakes only show on a Mac.

## Decision
1. **`crates/platform-mac`** holds all services behind safe functions, like the other platform crates (ADR 0022). It uses the `objc2` bindings that winit already brings.
2. **HEIF and AVIF** through Image I/O, which also turns the picture and converts its colors to sRGB. A smaller picture is decoded for the window.
3. **Files from the Finder:** the method `application:openURLs:` is added to the class of winit's delegate before the event loop runs. Launch Services takes care that there is only one instance.
4. **Window:** the content reaches up to the top edge, and an empty unified toolbar gives the title bar the height in which the system centers its buttons. Colors, corners and controls follow the [design guide](../NATIVE-UI.md#macos).
5. **Appearance:** dark mode, accent color and reduced motion are read every two seconds. That costs a few microseconds and avoids observers.
6. **Folders** are watched by comparing the times of all known folders every ten seconds (`crates/scan/src/poll.rs`). This is plain Rust and is tested on every system. A file that is overwritten in place is only noticed by a scan.
7. **Everything else** uses `/usr/bin/open`, `NSFileManager` for the trash and `NSOpenPanel` for folders.
8. **Video and Live Photos** use AVFoundation in the shared viewer. AVPlayer owns playback and audio. AVPlayerItemVideoOutput supplies frames. Release requires real codec and interaction checks.
9. **Drawing** uses the software renderer. With OpenGL, the first photo makes the rows of the whole window as long as those of the photo on the Macs of our CI, which have no graphics hardware. FemtoVG puts the row length back after every upload, so this looks like a fault of that driver, but nobody can check it on a real Mac. `--renderer femtovg` still selects OpenGL.
10. **Package:** `Albumen.app` in a ZIP, signed without a certificate. It is an alternate viewer in "Open With" and does not make itself the default.

## Enforcement
`macos.yml` builds the package on macOS, runs the tests of `platform-mac` there (a HEIF file that the system made, the trash), opens a photo in the running app with `open -a` and keeps pictures of the window. Passing tests are not enough: the fault in the drawing was only found in a picture.

## Consequences
- The app is labeled experimental in the release, and a release does not wait for it.
- The updater is disabled.

## Re-evaluation Triggers
- Somebody with a Mac joins: OpenGL, notarization, `FSEvents`, VoiceOver.
- winit passes on files that are opened from the Finder.
