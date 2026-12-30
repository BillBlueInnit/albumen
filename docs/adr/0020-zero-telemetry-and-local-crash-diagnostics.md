# ADR 0020: Zero Telemetry, Privacy-Safe Local Logs, Minidumps & PDB Archiving

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
1. Users rightfully scrutinize photo managers for hidden analytics; file paths (`C:\Users\Alice\Trips\2025-Honeymoon\...`) and EXIF GPS coordinates are sensitive personal data.
2. Standard Rust `std::panic::set_hook` **cannot catch native C++ access violations** inside `WindowsCodecs.dll` (WIC), `mfplat.dll` (Media Foundation), or OpenGL GPU drivers.
3. Stripping symbols (`strip = true` without split PDB) makes user-submitted crash dumps impossible to symbolize.

## Decision
1. **Strict Zero Telemetry:**
   - Albumen makes **zero** analytics, crash-upload, or phone-home network requests. The **only** network request is the optional GitHub Releases update check (ADR 0017).
2. **Privacy-Redacted Local Rolling Logs (`tracing`):**
   - Stored in `cache/logs/`, size-capped and rotated (e.g., max 5 x 2 MB).
   - **Privacy rule:** Default `INFO`/`WARN`/`ERROR` logs record internal item IDs, volume IDs, format extensions, dimensions, and error codes — **never full user directory names/filenames unless redacted or hashed, and NEVER GPS coordinates**.
3. **Out-of-Handler Native Crash Minidumps:**
   - Catch both Rust panics and Windows SEH native exceptions (WIC / MF / OpenGL driver crashes) to write compact `.dmp` minidumps into `cache/crashes/` (using pure-Rust `crash-handler` + `minidumper` or Win32 `MiniDumpWriteDump` wrapper in `platform-win`, keeping the last 5 dumps).
4. **One-Click Redacted Diagnostic Bundle:**
   - Settings provides *"Export Diagnostic Zip"* which packages OS/GPU/codec availability info, sanitized `config.toml`, redacted recent logs, and optional latest `.dmp` onto the user's Desktop so the user can inspect it before attaching to a GitHub Issue.
5. **Release PDB Archiving (`Cargo.toml` + `release.yml`):**
   - `[profile.release]` sets `debug = "line-tables-only"` and `split-debuginfo = "packed"` so `albumen.exe` stays small while `albumen.pdb` is emitted alongside it and kept as the artifact `debug-windows-<arch>` of the CI run that built it. GitHub deletes artifacts after 90 days, so save them when a version is released.

## Consequences
- Uncompromising privacy posture that doubles as a user trust feature, while retaining full C++/Rust stack-trace visibility when obscure codec crashes happen in the wild.

## Re-evaluation Triggers
- Verify `albumen.exe` size impact of `strip = "none"` + `split-debuginfo = "packed"` on MSVC in M0; ensure `.pdb` path string embedded in PE header contains no local developer username (CI builds run in clean workspace paths).
