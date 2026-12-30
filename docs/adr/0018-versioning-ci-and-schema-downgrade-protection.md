# ADR 0018: Versioning, Branching, Pinned Toolchain & DB Downgrade Protection

> **Beta 3 update.** Folder albums supersede manual collections. Never delete media in a migration. Preserve content-based favorites and reject writes to newer schemas. The original decision follows for context.

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
1. Using a floating `stable` toolchain in CI combined with `cargo clippy -- -D warnings` breaks unrelated PRs every 6 weeks whenever a new Rust release adds lints.
2. Users testing a `-beta` portable zip often revert to the previous stable `.exe` if they hit a bug. If the beta migrated `library.db` to schema v5 and the old v4 binary opens and writes to it blindly, user albums can be silently corrupted.

## Decision
1. **Trunk-Based Workflow:**
   - `main` is protected; changes land via short-lived feature branches + Pull Requests + green CI + **Squash Merge** (linear history).
   - Commit messages follow **Conventional Commits** (`feat:`, `fix:`, `perf:`, `refactor:`, `docs:`, `chore:`), feeding **`git-cliff`** for automated `CHANGELOG.md` and GitHub Release notes.
2. **Application SemVer (`[workspace.package].version`):**
   - Single version in root `Cargo.toml`; release workflow asserts `v$VERSION == $GITHUB_REF_NAME`.
   - Pre-releases use `0.2.0-beta.1` tags (`prerelease: true` on GitHub Release).
3. **Pinned Rust Toolchain (`rust-toolchain.toml`):**
   - Pin an explicit patch version (currently `1.100.1`) with `rustfmt`, `clippy`, and both `x86_64-pc-windows-msvc` + `aarch64-pc-windows-msvc` targets. Upgrade deliberately in dedicated toolchain PRs.
4. **Decoupled Database Schema Version & Downgrade Guard (`crates/db`):**
   - `library.db` and `index.db` each track an integer `PRAGMA user_version` (`LIBRARY_SCHEMA_VERSION`, `INDEX_SCHEMA_VERSION`), completely independent of SemVer.
   - **Forward-only migrations on `library.db`:** If `db_version < LIBRARY_SCHEMA_VERSION`, first copy `library.db` -> `data/backups/library-v{db_version}-{timestamp}.db` (keeping the last N backups), then run migration SQL inside an exclusive transaction.
   - **Downgrade protection on `library.db`:** If `db_version > LIBRARY_SCHEMA_VERSION`, **refuse to open `library.db` for writes** and display a clear dialog (*"This library was updated by a newer version of Albumen. Please upgrade Albumen or restore from data/backups/"*).
   - **`index.db` policy:** If `db_version != INDEX_SCHEMA_VERSION` and no trivial forward migration applies, simply recreate `index.db` and trigger a background rescan.

## Consequences
- Reproducible CI builds year-round and zero catastrophic `library.db` corruption across beta/stable hops.

## Re-evaluation Triggers
- Bump `rust-toolchain.toml` roughly once per milestone or when an upstream security advisory requires it.
