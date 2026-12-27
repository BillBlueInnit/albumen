//! Thread-safe TTL self-write watcher suppression registry (M1 WP4, ADR 0009).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Tracks paths recently written by Albumen itself so live filesystem watchers
/// ignore redundant self-triggered events during atomic metadata write-back.
#[derive(Debug, Default)]
pub struct SelfWriteSuppressor {
    entries: Mutex<HashMap<String, Instant>>,
}

impl SelfWriteSuppressor {
    /// Creates an empty suppressor.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `path` as suppressed for `ttl` from now.
    pub fn register(&self, path: &Path, ttl: Duration) {
        let key = normalize_key(path);
        let expires_at = Instant::now() + ttl;
        if let Ok(mut map) = self.entries.lock() {
            prune_expired(&mut map, Instant::now());
            map.insert(key, expires_at);
        }
    }

    /// Returns `true` if `path` is currently suppressed (and lazily prunes expired entries).
    pub fn is_suppressed(&self, path: &Path) -> bool {
        let key = normalize_key(path);
        let now = Instant::now();
        let Ok(mut map) = self.entries.lock() else {
            return false;
        };
        prune_expired(&mut map, now);
        map.get(&key).is_some_and(|&deadline| now < deadline)
    }

    /// Removes all active suppression entries.
    pub fn clear(&self) {
        if let Ok(mut map) = self.entries.lock() {
            map.clear();
        }
    }

    /// Returns the number of currently active (unexpired) entries.
    pub fn len(&self) -> usize {
        let now = Instant::now();
        let Ok(mut map) = self.entries.lock() else {
            return 0;
        };
        prune_expired(&mut map, now);
        map.len()
    }

    /// Returns `true` when no unexpired suppression entries exist.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn prune_expired(map: &mut HashMap<String, Instant>, now: Instant) {
    map.retain(|_, &mut deadline| now < deadline);
}

fn normalize_key(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let stripped = raw
        .strip_prefix("//?/UNC/")
        .map(|rest| format!("//{rest}"))
        .or_else(|| raw.strip_prefix("//?/").map(str::to_owned))
        .unwrap_or(raw);
    if cfg!(windows) {
        stripped.to_ascii_lowercase()
    } else {
        stripped
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    #[test]
    fn suppresses_matching_path_and_expires_after_ttl() {
        let sup = SelfWriteSuppressor::new();
        sup.register(
            Path::new(r"C:\Photos\IMG_001.JPG"),
            Duration::from_millis(80),
        );
        assert!(sup.is_suppressed(Path::new(r"C:\Photos\IMG_001.JPG")));
        #[cfg(windows)]
        assert!(sup.is_suppressed(Path::new("c:/photos/img_001.jpg")));
        assert!(!sup.is_suppressed(Path::new(r"C:\Photos\IMG_002.JPG")));
        assert_eq!(sup.len(), 1);

        thread::sleep(Duration::from_millis(120));
        assert!(!sup.is_suppressed(Path::new(r"C:\Photos\IMG_001.JPG")));
        assert!(sup.is_empty());
    }
}
