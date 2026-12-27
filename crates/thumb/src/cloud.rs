//! Cached shell thumbnail adapter for dehydrated cloud placeholders (M1 WP2, ADR 0007).
//!
//! Background scan/thumbnail paths must query only OS thumbnail caches (e.g.
//! Windows `IShellItemImageFactory::GetImage` with `SIIGBF_THUMBNAILONLY |
//! SIIGBF_INCACHEONLY`) and never open or hydrate the underlying file stream.

#![forbid(unsafe_code)]

use std::path::Path;

use crate::checked_rgba_len;

/// Result of attempting to retrieve a provider-cached thumbnail without hydration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudThumbOutcome {
    /// Tightly packed sRGB `RGBA8` pixels retrieved strictly from OS cache.
    Cached {
        width: u32,
        height: u32,
        rgba8: Vec<u8>,
    },
    /// No cached thumbnail is currently available; callers must NOT open the file.
    NotCached,
    /// Platform or caller does not provide a cached shell thumbnail backend.
    Unsupported,
}

/// Validates and returns a cached cloud thumbnail retrieved via `fetcher`.
///
/// Rejects `max_edge == 0` without invoking `fetcher` and downgrades malformed
/// pixel buffers whose length does not match `width * height * 4` to
/// [`CloudThumbOutcome::Unsupported`].
pub fn fetch_cached_cloud_thumbnail_with<F>(
    path: &Path,
    max_edge: u32,
    fetcher: F,
) -> CloudThumbOutcome
where
    F: FnOnce(&Path, u32) -> CloudThumbOutcome,
{
    if max_edge == 0 {
        return CloudThumbOutcome::Unsupported;
    }

    match fetcher(path, max_edge) {
        CloudThumbOutcome::Cached {
            width,
            height,
            rgba8,
        } => match checked_rgba_len(width, height) {
            Ok(expected) if rgba8.len() == expected => CloudThumbOutcome::Cached {
                width,
                height,
                rgba8,
            },
            _ => CloudThumbOutcome::Unsupported,
        },
        other => other,
    }
}

/// Retrieves a cached cloud-placeholder thumbnail without hydrating the file.
///
/// Returns [`CloudThumbOutcome::Unsupported`] in `albumen-thumb` because
/// `crates/thumb/Cargo.toml` does not currently depend on `albumen-platform-win`.
/// Callers with platform access (such as `albumen_core_api::cloud::fetch_cached_cloud_thumbnail`)
/// invoke [`fetch_cached_cloud_thumbnail_with`] backed by
/// `albumen_platform_win::shell_thumb::fetch_cached_shell_thumbnail` directly,
/// and never fall back to `File::open`.
pub fn fetch_cached_cloud_thumbnail(path: &Path, max_edge: u32) -> CloudThumbOutcome {
    fetch_cached_cloud_thumbnail_with(path, max_edge, |_p, _edge| CloudThumbOutcome::Unsupported)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn missing_or_non_cached_path_returns_without_reading_bytes() {
        let missing = Path::new(r"Z:\does-not-exist\cloud-photo.heic");
        assert_eq!(
            fetch_cached_cloud_thumbnail(missing, 256),
            CloudThumbOutcome::Unsupported
        );

        let not_cached = fetch_cached_cloud_thumbnail_with(missing, 256, |_p, _edge| {
            CloudThumbOutcome::NotCached
        });
        assert_eq!(not_cached, CloudThumbOutcome::NotCached);
    }

    #[test]
    fn zero_max_edge_skips_fetcher() {
        let called = Cell::new(false);
        let outcome = fetch_cached_cloud_thumbnail_with(Path::new("cloud.heic"), 0, |_p, _edge| {
            called.set(true);
            CloudThumbOutcome::NotCached
        });
        assert!(!called.get());
        assert_eq!(outcome, CloudThumbOutcome::Unsupported);
    }

    #[test]
    fn cached_outcome_validates_rgba_length() {
        let bad = fetch_cached_cloud_thumbnail_with(Path::new("a.heic"), 64, |_p, _edge| {
            CloudThumbOutcome::Cached {
                width: 2,
                height: 2,
                rgba8: vec![0u8; 4],
            }
        });
        assert_eq!(bad, CloudThumbOutcome::Unsupported);

        let good_pixels = vec![12u8; 16];
        let good = fetch_cached_cloud_thumbnail_with(Path::new("a.heic"), 64, |_p, _edge| {
            CloudThumbOutcome::Cached {
                width: 2,
                height: 2,
                rgba8: good_pixels.clone(),
            }
        });
        assert_eq!(
            good,
            CloudThumbOutcome::Cached {
                width: 2,
                height: 2,
                rgba8: good_pixels,
            }
        );
    }
}
