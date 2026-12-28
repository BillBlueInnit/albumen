# ADR 0007: Cloud Placeholders & Removable / Network Volumes

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
Two classic Windows photo-app disasters:
1. **OneDrive / iCloud / Dropbox Hydration Storm:** Windows 10/11 defaults the user's `Pictures` folder to OneDrive Files On-Demand. Opening a dehydrate placeholder file to compute a BLAKE3 hash, read EXIF, or decode a thumbnail causes the Windows Cloud Files filter (`cldflt.sys`) to silently download the full image. Scanning a 200 GB cloud photo folder will fill the user's SSD and saturate their bandwidth.
2. **Unplugged External Drives Wiping Albums:** Photographers keep libraries on external SSDs or NAS shares. If a scan runs while drive `E:\` is unplugged and treats missing paths as deleted, all index entries, cached thumbnails, and album memberships vanish; or if Windows mounts the drive as `F:\` next time, everything re-imports as duplicates.

## Decision
1. **Cloud Placeholder Non-Hydration Rule:**
   - Inspect `dwFileAttributes` directly from `WIN32_FIND_DATAW` during directory walking (zero file-open cost).
   - Treat a file as a dehydrated cloud placeholder if any of `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` (`0x00400000`), `FILE_ATTRIBUTE_RECALL_ON_OPEN` (`0x00040000`), or `FILE_ATTRIBUTE_OFFLINE` (`0x00001000`) is set. Do **not** treat `FILE_ATTRIBUTE_PINNED` (`0x00080000`) or `FILE_ATTRIBUTE_UNPINNED` (`0x00100000`) alone as non-resident — synced, locally resident OneDrive files carry those attributes.
   - For placeholders: index **filename, size, timestamps, and placeholder flag only**; **never** open the file stream during background scanning, hashing, or EXIF extraction.
   - Request thumbnails from the Windows Shell via `IShellItemImageFactory::GetImage` using cache/thumbnail flags that return the cloud provider's cached thumbnail without hydrating the file.
   - Only download/open the full file when the user **explicitly clicks to view/edit** it, showing a download indicator.
2. **Volume-Identity Tracking & Offline State:**
   - Store a `volumes` table in `index.db` keyed by **Volume GUID (`\\?\Volume{...}\`) / Volume Serial Number** (or UNC share root for network drives), recording the most recent mount point (`E:\`).
   - File paths in `index.db` reference `(volume_id, relative_path)`. If `E:\` remounts as `F:\`, Albumen recognizes the volume GUID and updates the mount prefix seamlessly.
   - A file is marked **deleted** *only* when its volume is currently online/reachable and the file path no longer exists. When a volume is unmounted, its items stay in the timeline/albums with an **Offline** badge and remain browseable via cached thumbnails.

## Consequences
- Safe to point Albumen straight at default Windows 11 OneDrive `Pictures` folders and removable camera SSDs.

## Re-evaluation Triggers
- When adding macOS (`NSURLUbiquitousItemDownloadingStatusKey`) and Linux (FUSE/rclone mount heuristics), implement the equivalent placeholder and volume-UUID traits.
