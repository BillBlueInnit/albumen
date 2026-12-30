# Windows release requirements

Use this checklist for every official release, including rebuilds. The Release workflow builds the tagged commit separately on Windows x64 and ARM64. Each architecture must be measured independently.

| Artifact | Target per architecture |
| --- | ---: |
| Standalone `albumen.exe` | ≤ 20,000,000 bytes |
| Portable ZIP downloaded by users | ≤ 10,000,000 bytes |

MB is decimal. Compare exact byte counts before rounding. The portable ZIP contains the single executable, README and license. Package the matching PDB separately. Keep the executable portable without requiring a separately installed runtime. Do not ship codec packs or external DLLs.

## Release checklist

- [ ] Confirm the tag matches the workspace version, the commit passed CI, and both builds use the locked dependencies and pinned toolchain.
- [ ] Build the `release` profile for both MSVC targets with static CRT, full LTO, one codegen unit, size optimization and linker deduplication. Keep panic unwinding and separate crash symbols.
- [ ] Run `scripts/package_windows.py` on the final binaries. Verify PE architecture, imported DLLs, ZIP contents, CRCs and PDB separation. Archive both JSON reports and publish their checksums together with the ZIP checksums.
- [ ] Extract the user ZIP into a clean directory. Check launch without developer tools or the Visual C++ redistributable on clean supported Windows systems. Exercise hardware rendering, forced software rendering, automatic fallback, high DPI and high contrast. Check JPEG, PNG, GIF, WebP, WIC formats with available OS codecs and a mixed photo/video folder.
- [ ] Record renderer, first viewport, average FPS, p95, memory and idle redraws for the 100k grid. Compare like-for-like with the previous official build on the same hardware. Repeat after each optimization. Review any regression, especially below 60 FPS, above 200 MB working set or nonzero idle redraws.
- [ ] Record exact EXE and portable ZIP sizes for **both** architectures in the release notes. Review any warning before sign-off. Report the excess in bytes, identify contributing dependencies, code or resources with evidence, and document the next optimization and its measured effect. Keep tracking misses until resolved.
- [ ] Prioritize trimming unused dependency features, tuning compile and link settings, then eliminating duplicated embedded resources. Preserve hardware acceleration, software fallback, image decoding, accessibility and OS compatibility. Avoid executable packers.

## Local reproduction

Run on the matching Windows build host. For ARM64 use `arm64` and `aarch64-pc-windows-msvc`. Substitute the workspace version when it changes.

```powershell
$env:RUSTFLAGS = "-C target-feature=+crt-static -C link-arg=/OPT:REF,ICF"
cargo build --release --locked --target x86_64-pc-windows-msvc -p albumen
python scripts/package_windows.py x64 0.0.1-beta.1
./target/x86_64-pc-windows-msvc/release/albumen.exe --smoke-test
./target/x86_64-pc-windows-msvc/release/albumen.exe --smoke-test --renderer software
./target/x86_64-pc-windows-msvc/release/albumen.exe --bench-grid
```

Development builds such as `release-fast` do not qualify for release size reporting. Section sizes in JSON describe raw PE layout. Use symbol or linker analysis before attributing excess bytes to a particular library.

## Mixed-library regression fixture

Create a disposable portable directory and put a local 320×180, two-second H.264 MP4 in its test folder. Set `ALBUMEN_VIDEO_FIXTURE` to the absolute movie path. Check the duration, poster, playback controls and frame delivery through both renderers.

```powershell
cargo test -p albumen-platform-win local_video_fixture -- --ignored
cargo run -p albumen -- --smoke-test --renderer femtovg "$env:ALBUMEN_VIDEO_FIXTURE"
cargo run -p albumen -- --smoke-test --renderer software "$env:ALBUMEN_VIDEO_FIXTURE"
```

The video smoke test requires a decoded frame and a moving playhead within 20 seconds. Use `--smoke-library` on both renderers and check the video has a cached poster. Open a local clip with audio to check audible volume changes, mute, looping and silence on navigation or close. Never include the fixture, portable configuration, or personal photos in a release archive.
