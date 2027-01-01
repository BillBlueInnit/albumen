# Release requirements

A release has few files, and each of them is for somebody. Everything that only helps us, such as debug symbols and size reports, stays in the CI run.

| For | File |
| --- | --- |
| Windows 10 and 11 | `albumen-<version>-windows-x64.zip` |
| Windows on ARM | `albumen-<version>-windows-arm64.zip` |
| 32-bit Windows 10 | `albumen-<version>-windows-x86.zip` |
| macOS 13 or newer on Apple silicon, experimental | `albumen-<version>-macos-arm64.zip` |
| Debian, Ubuntu | `albumen-<version>-linux-x64.deb` |
| Fedora, openSUSE | `albumen-<version>-linux-x64.rpm` |
| Arch Linux | `albumen-<version>-linux-x64.pkg.tar.zst` |
| Any other Linux, without installing | `albumen-<version>-linux-x64.tar.gz` |
| Checking a download | `SHA256SUMS.txt` |

- Every package contains one program, `LICENSE` and `THIRD_PARTY_NOTICES.md`. The program does not depend on files next to it. There are no codec packs and no external DLLs.
- The Linux packages add a menu entry, the icon and the file types for "Open with". They contain the same program as the archive.
- `Albumen.app` is signed without a certificate, so macOS asks before it opens the app for the first time. Nobody who works on Albumen has a Mac: `macos.yml` runs the tests of the system services there, opens a photo like the Finder does and keeps pictures of the window in `debug-macos-pictures`. Look at them before a release. GitHub often has no free Mac, so nothing waits for this workflow. A release contains the package if there is one for its commit. Otherwise start `macos.yml` again and then the Release workflow for the same tag.
- The updater looks for the names of the Windows archives, so they must not change.
- Linux builds run on Ubuntu 22.04, so they start on every system with glibc 2.35 or newer. HEIF needs `libheif`, which the packages recommend.

## Beta 5 checks

Verify the first-launch prompt with an isolated user profile, a redirected Pictures folder, missing Pictures, cancellation and an explicit all-drive grant. Reopen after migration, removing the last folder and resetting. Check originals, favorites where retained, unrelated files and alternate data locations. Verify Windows inactive Space with partial overlap, a translucent topmost window, focus changes, rapid paging, repeated edge resize, maximize, restore and snap on both renderers. Inspect consecutive frames. Check video rate support, Space tap and hold, focus loss and mixed media. Report hardware, codec and refresh-rate gaps separately.

## Recommended sizes

| Artifact | Recommended |
| --- | ---: |
| `albumen.exe` | up to about 20,000,000 bytes |
| Windows ZIP | up to about 10,000,000 bytes |

These are a guide and not a limit. A larger program is fine if that is what it takes to show photos correctly, to support HDR and more formats, to stay fluid or to keep the code easy to maintain. Do not leave out features or make things worse for people to stay below. They are here so that growth without a reason gets noticed.

MB is decimal. Judge official MSVC builds only: local builds for `windows-gnu` are smaller. In 0.0.1-beta.4, only `albumen.exe` for x64 is above, by 4 %:

| Bytes | x64 | ARM64 | x86 |
| --- | ---: | ---: | ---: |
| `albumen.exe` | 20,802,048 | 18,513,408 | 16,144,384 |
| ZIP | 8,128,543 | 7,538,949 | 7,448,374 |
| `albumen.exe` in 0.0.1-beta.3 | 20,868,096 | not noted | not noted |
| `albumen.exe` in 0.0.1-beta.1 | 21,336,064 | 19,247,104 | not built |

HDR and streaming photos from disk came with 0.0.1-beta.4. The decoders are generic over what they read from, so the JPEG decoder was in the program eight times before all of them read through one buffer. `nm -S --size-sort -C` on a Linux release build shows such copies. The interface that Slint generates and Slint itself are the largest parts by now.

## How a release is made

1. `ci.yml` checks every commit on `main` and calls `build.yml`, which builds, packages and starts all variants.
2. Set the version in `Cargo.toml` and get that commit onto `main`. Wait until CI has passed.
3. Push the tag `v<version>`. `release.yml` compares it with `Cargo.toml` and publishes the packages that CI has already built for this commit, so the published files are the tested ones. It builds them itself only if CI has none, for example because they are older than 90 days.

A version with a suffix such as `0.2.0-beta.1` becomes a pre-release. To publish a tag again, start the Release workflow by hand and enter the tag.

### Why CI is fast

- Lints, tests and packages run at the same time, and nothing is compiled twice for a release.
- Clippy for Windows runs on Linux, which is about twice as fast.
- Pull requests only build the Windows x64 package. `main` builds all of them, and so does a pull request with the label `all-platforms`.
- Only `main` writes caches. GitHub keeps 10 GB per repository, and caches of every branch used to displace each other, which made most builds start from nothing.

## Release checklist

- [ ] The tag matches the workspace version, and CI has passed for the commit.
- [ ] The packages come from the `release` profile with static CRT on Windows, full LTO, one codegen unit and size optimization. Panics unwind, and symbols are kept as `debug-*` artifacts of the CI run.
- [ ] Save the `debug-*` artifacts of that CI run. GitHub deletes them after 90 days, and crash reports cannot be read without them.
- [ ] Extract the ZIP into a clean directory. Check launch without developer tools or the Visual C++ redistributable on clean supported Windows systems. Exercise hardware rendering, forced software rendering, automatic fallback, high DPI and high contrast. Check JPEG, PNG, GIF, WebP, WIC formats with available OS codecs and a mixed photo/video folder.
- [ ] Install one Linux package, open a photo with it from the file manager and remove it again.
- [ ] Record renderer, first viewport, average FPS, p95, memory and idle redraws for the 100k grid. Compare like-for-like with the previous official build on the same hardware. Review any regression, especially below 60 FPS, above 200 MB working set or nonzero idle redraws.
- [ ] Read the sizes in the summary of the CI run. If one grew noticeably, find out why and write it down. Being above the recommended size does not stop a release.
- [ ] Keep hardware acceleration, software fallback, image decoding, accessibility and OS compatibility. No executable packers.

### Beta 3 hardware and data gates

- Launch with no roots. Expect an empty timeline and no scan. Click Start scanning, cancel, verify no configuration write, restart and try again. Use only isolated, synthetic volumes for the all-disk check. Check custom scope, last-folder confirmation, pause, cancel, remount and direct file open.
- Hover a different photo while several are selected. Hold Space and let go, after a moment and at once. End it with Escape, with a click outside and by switching to another window while Space is held. Verify no close button, unchanged selection and scroll position, playback on entry for videos and Live Photos and silence on exit. Check the first and subsequent hide delays, rapid direction changes, key release, trackpad, pinch, drag and reduced motion.
- Check crop handles, dragging the angle ruler both ways, quarter turns, real output dimensions, drawing and the mosaic. Save must offer a copy first. Confirm that cancel preserves the original, replacement asks again and redaction cannot replace. Inspect the RGB and luminance plot below the details in both themes and verify that the editor has no plot.
- Test real folder renames, collisions, disconnection and favorites. Reopen the last metadata batch in a new process, replace a file and check conflict handling. Run the independent ABI tests.
- Verify 6944 × 9280 and landscape JPEG through the packaged executable. Zoom, pan, switch files, cross DPI boundaries and resize on Windows with both renderers. Inspect low-memory behavior, ghosting and missing tiles.
- Open PNG, JPEG and HEIC through Finder. Inspect light and dark captures, movie frames and real Live Photos. Test pause, seek, mute, volume, replay and navigation with Media Foundation, GStreamer and AVFoundation. Check unsupported codecs.
- Check ICC, PQ, HLG and gain map samples against reference output on SDR and HDR hardware. Verify Windows Advanced Color, macOS EDR and Wayland per-surface negotiation independently. X11 and unsupported compositors must show SDR. A screenshot alone cannot establish HDR luminance.
- Record package and executable sizes, cold start, idle CPU and peak RSS. Treat missing hardware evidence as an open release gate.

## Local reproduction

Windows, on a matching host. For the other variants use `arm64` with `aarch64-pc-windows-msvc` or `x86` with `i686-pc-windows-msvc`.

```powershell
$env:RUSTFLAGS = "-C target-feature=+crt-static -C link-arg=/OPT:REF,ICF"
cargo build --release --locked --target x86_64-pc-windows-msvc -p albumen
python scripts/package_windows.py x64
./target/x86_64-pc-windows-msvc/release/albumen.exe --smoke-test
./target/x86_64-pc-windows-msvc/release/albumen.exe --smoke-test --renderer software
./target/x86_64-pc-windows-msvc/release/albumen.exe --bench-grid
```

Linux, with [nfpm](https://nfpm.goreleaser.com) in `PATH`:

```sh
cargo build --release --locked -p albumen
python3 scripts/package_linux.py
```

macOS, on Apple silicon:

```sh
cargo build --release --locked -p albumen
python3 scripts/package_macos.py
./scripts/test_macos.sh target/packages/*.zip pictures
```

Development builds such as `release-fast` do not qualify for size reports. Section sizes in the JSON report describe the raw PE layout. Use symbol or linker analysis before attributing bytes to a library.

## Mixed-library regression fixture

For the numbered navigation check, use a disposable portable library restricted to the 24 numbered JPEGs that `python3 scripts/make_fixtures.py --out <dir>` creates, copied with their timestamps. Keep the strip enabled. Set `ALBUMEN_TEST_NAVIGATION` to a new empty output directory and run `albumen --smoke-library --locale zh_CN`. The harness sends window activation and input events to its own Slint window. It opens Quick Look, returns, clicks the first tile, dispatches 25 arrow steps at 32 ms intervals, and checks title, position and strip. The last photo should be 08. It then opens Info, starts editing, tests redaction and undo, drags the ruler and opens Save without writing a photo. Inspect the frames with `scripts/frames_png.py`. Repeat with `--renderer software` in a fresh directory. On Linux, `xvfb-run` or a headless compositor is enough. Test physical keys, focus loss, touchpad and cross-display behavior separately.

Create a disposable portable directory and put a local 320×180, two-second H.264 MP4 in its test folder. Set `ALBUMEN_VIDEO_FIXTURE` to the absolute movie path. Check the duration, poster, playback controls and frame delivery through both renderers.

```powershell
cargo test -p albumen-platform-win local_video_fixture -- --ignored
cargo run -p albumen -- --smoke-test --renderer femtovg "$env:ALBUMEN_VIDEO_FIXTURE"
cargo run -p albumen -- --smoke-test --renderer software "$env:ALBUMEN_VIDEO_FIXTURE"
```

The video smoke test requires a decoded frame and a moving playhead within 20 seconds. Use `--smoke-library` on both renderers and check the video has a cached poster. Open a local clip with audio to check audible volume changes, mute, looping and silence on navigation or close. Never include the fixture, portable configuration, or personal photos in a release archive.
