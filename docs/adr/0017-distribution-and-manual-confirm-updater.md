# ADR 0017: Distribution & Manual-Confirm In-App Updater

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
1. Commercial OV/EV code-signing certificates cost hundreds of USD/year with hardware HSM token friction. Shipping unsigned portable `.zip` archives via **GitHub Releases** matches the user's existing **BoxPilot** workflow.
2. However, an unsigned silent auto-updater is an RCE vector if network transport or release parsing is sloppy; additionally, BoxPilot's `update.rs` had three gaps to improve for Albumen:
   - Hand-rolled `parse_version` stripped `-beta`, and `GET /releases/latest` ignores pre-releases, preventing an opt-in Beta channel.
   - BoxPilot already had `tokio` + `reqwest`; in Albumen, pulling in `tokio` + `reqwest` (`rustls` -> `aws-lc-sys` -> `cmake`/`nasm`) would violate ADR 0004 and ADR 0012.
   - GitHub API now exposes `digest` (`sha256:...`) on release assets, which should be verified before extracting and swapping executables.

## Decision
See the [release checklist](../RELEASE.md) for mandatory per-architecture measurements, portable runtime checks and recommended sizes. The Windows release profile uses static CRT linkage, size optimization and full LTO. Keep PDB archives separate from user downloads.

1. **Release Artifacts:** Publish `albumen-<version>-windows-{x64,arm64,x86}.zip` and the Linux packages listed in [RELEASE.md](../RELEASE.md) via GitHub Actions on `v*` tag push. The files are the ones that `ci.yml` built and tested for that exact commit. Symbols and size reports are not part of a release (ADR 0020). *(Changed for 0.1: before, only x64 and ARM64 were built, and symbols were release assets.)*
2. **Manual-Confirm Updater Workflow:**
   - Startup background check (can be disabled in Settings; **only network call in the entire app**): runs on a single std background thread using blocking **`ureq`** backed by OS TLS (**`native-tls` / Windows Schannel** — zero `tokio`, zero `aws-lc-sys`, zero `cmake`).
   - Version comparison uses the **`semver`** crate.
   - **Channels:** `Stable` queries `/repos/BillBlueInnit/albumen/releases/latest` (or filters non-prerelease); `Beta` queries `/repos/BillBlueInnit/albumen/releases?per_page=10` and accepts higher `vX.Y.Z-beta.N` versions.
   - **Never auto-download or auto-install silently.** Show a non-intrusive update badge/banner with release notes; only when the user clicks **"Update Now"** does Albumen download the matching platform `.zip`, verify its **SHA-256 `digest`** against the GitHub API metadata (and enforce HTTPS from `github.com` / `objects.githubusercontent.com`), extract `albumen.exe` into a sibling staging dir, rename running `albumen.exe` -> `albumen.old`, move the new binary into place (preserving registered `HKCU` exe path!), and offer **"Restart to finish"**. Clean up `albumen.old` on next startup.

## Consequences
- Zero runtime bloat for networking, native Windows TLS certificate store support, beta testing channel ready from M1, and consistent UX with BoxPilot.

## Re-evaluation Triggers
- Before adding any background/unattended update mode in `v1.x+`, embed an offline-held **Ed25519 public key** in the binary and verify a detached `.sig` release asset so even a compromised GitHub account cannot push unsigned binaries.
