# ADR 0016: Data Directory Layout, Portable Mode & Windows Shell Integration

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
1. Because Albumen ships as a `.zip` (ADR 0017), users may extract it anywhere: `C:\Tools\Albumen`, `Desktop`, `Downloads`, a USB stick, or `C:\Program Files` (read-only to standard users). Storing data next to `albumen.exe` by default either fails with `Access Denied` or causes users to accidentally delete their albums when deleting an extracted folder.
2. Putting multi-gigabyte thumbnail caches in `%APPDATA%` (Roaming) breaks Active Directory roaming profiles; locking caches to `C:` frustrates users with small system SSDs.
3. Windows 10/11 blocks apps from programmatically overwriting `UserChoice` default file associations (protected by a kernel/shell hash), and Windows 11's top-level `IExplorerCommand` context menu requires a signed MSIX/sparse package identity (incompatible with unsigned distribution).
4. Portable apps that write `HKCU` registry keys leave dead *Open With* entries if moved or deleted, and cold-starting a heavy database before rendering a double-clicked image feels sluggish.

## Decision
1. **Default vs Portable Storage Root:**
   - **Installed / Standard Default:** `%LOCALAPPDATA%\Albumen\` split into `data/` (precious: `config.toml`, `library.db`, `backups/`) and `cache/` (rebuildable: `index.db`, `thumbs/`, `logs/`, `crashes/`, `poison.journal`).
   - **Opt-In Portable Mode:** If `<exe_dir>\portable.txt` exists alongside `albumen.exe`, use `<exe_dir>\data\` and `<exe_dir>\cache\` instead (disable `HKCU` registry writing by default in portable mode with a clear warning).
   - **Relocatable Cache:** `config.toml` supports `custom_cache_dir` so `thumbs/` can live on `D:\` while `library.db` stays safe on `C:\`.
   - **Atomic Settings (`config.toml`):** Include `schema_version`, preserve unknown TOML keys on round-trip (forward/backward version tolerance), and write via temp-file + atomic replace.
2. **Reversible `HKCU` Shell Integration (Settings Toggle):**
   - Zero elevation required: write only under `HKCU\Software\Classes\albumen.AssocFile.<ext>`, `HKCU\Software\RegisteredApplications`, and optional Start Menu `.lnk`.
   - Launch `ms-settings:defaultapps` to let the user select Albumen legitimately.
   - Provide a one-click **"Remove System Integration"** button that deletes every key/shortcut Albumen created. On startup, if integration is active but the registered `exe` path differs from `current_exe()`, prompt or auto-repair the path.
   - Do **not** attempt Win11 sparse-package context menus while unsigned.
3. **Single-Instance IPC & < 300 ms Viewer Fast Path:**
   - Acquire a per-user named pipe (`\\.\pipe\Albumen-<UserSID>`) with a current-user-only DACL.
   - If an instance is already running, `albumen.exe "D:\photo.jpg"` forwards the path over the pipe and exits in < 20 ms; the running window focuses and displays it immediately.
   - On cold start with a file argument, enter **Viewer Fast Path**: create window -> decode & paint target image on `Visible` lane (< 300 ms) -> defer opening `library.db`/`index.db` and enumerating folder siblings until after the first frame presents.

## Consequences
- Clean zero-installer footprint, safe user data across updates, snappy double-click viewing, and zero orphaned registry junk when unregistered.

## Re-evaluation Triggers
- If code signing is acquired in the future (e.g., SignPath Foundation or Microsoft Store MSIX), add Windows 11 modern context-menu / sparse-package registration as an optional packaging target.
