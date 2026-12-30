# ADR 0001: Product Scope — Non-Destructive Local Library & Windows-First Roadmap

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
"A desktop photo gallery that feels like a phone gallery" can mean four very different things:
1. A stateless quick image viewer (Honeyview / ImageGlass) — fast, no library/timeline.
2. A non-destructive local library indexer + quick viewer — watches user-chosen folders without moving files.
3. A managed library that copies/reorganizes files into a private vault (Apple Photos) — users distrust opaque vaults on Windows, and bugs risk losing irreplaceable originals.
4. A self-hosted cloud sync gallery (Immich) — explodes scope for a solo developer.

Similarly, targeting Windows, macOS, Linux, and mobile simultaneously from day one spreads a solo developer too thin, whereas mobile OSes already have strong built-in galleries.

## Decision
1. **Positioning:** Local non-destructive photo library manager **plus** a fast double-click image viewer.
   - Users add existing folders as library roots; indexing does not move or rename directories. Only an explicit album rename changes the directory name.
   - All indexes, thumbnails, favorites, and user overrides live in Albumen's own storage (`library.db`, `index.db`, `thumbs/*.pack`), except when the user explicitly triggers EXIF write-back, lossless rotation, or Recycle Bin deletion.
2. **Platform rollout.** Windows is primary. Maintain Linux parity and an experimental Apple silicon build. No mobile apps.
3. **Future-proofing:** All core crates (`model`, `db`, `jobs`, `scan`, `decode`, `metadata`, `thumb`, `media`, `core-api`) are OS-agnostic; OS APIs sit behind traits implemented in `crates/platform-win` (and later `platform-mac`, `platform-linux`). Photos carry a stable `ContentHash` (BLAKE3) so multi-device sync remains possible in `v2+` without schema redesign.

## Consequences
- Zero risk of mangling a user's folder hierarchy on first import; instant trust.
- Every milestone only maintains one platform backend (`platform-win`) until `v1.0` stabilizes.

## Re-evaluation Triggers
- Begin `platform-mac` only after Windows `v1.0` hits all stability and performance budgets.
- **Amended 2026-12-29:** `platform-linux` started early at the owner's request ([ADR 0024](0024-linux-desktop-backend.md)). Windows remains the release target.
