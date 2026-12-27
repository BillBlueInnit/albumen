//! Cooperative cancellation tokens and viewport generation tracking (ADR 0012).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Monotonic viewport generation counter shared between the caller and queued jobs.
///
/// Bumping the generation invalidates all [`CancelToken`] instances issued for
/// earlier generations so stale jobs can be dropped before executing.
#[derive(Debug, Clone)]
pub struct ViewportGeneration(Arc<AtomicU64>);

impl ViewportGeneration {
    /// Creates a new generation counter starting at `0`.
    pub fn new() -> Self {
        Self(Arc::new(AtomicU64::new(0)))
    }

    /// Creates a new generation counter starting at `initial`.
    pub fn with_initial(initial: u64) -> Self {
        Self(Arc::new(AtomicU64::new(initial)))
    }

    /// Returns the current generation number.
    pub fn current(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// Increments the generation by 1 and returns the new value.
    pub fn bump(&self) -> u64 {
        self.0.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    }

    /// Returns a cloned handle to the underlying shared atomic counter.
    pub fn shared(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.0)
    }

    /// Creates a [`CancelToken`] bound to the current generation.
    pub fn token(&self) -> CancelToken {
        CancelToken::new(self.current(), Arc::clone(&self.0))
    }

    /// Creates a [`CancelToken`] bound to a specific `expected_gen`.
    pub fn token_at(&self, expected_gen: u64) -> CancelToken {
        CancelToken::new(expected_gen, Arc::clone(&self.0))
    }
}

impl Default for ViewportGeneration {
    fn default() -> Self {
        Self::new()
    }
}

/// Cooperative cancellation token carried by each scheduled job.
///
/// A token reports cancelled if either [`CancelToken::cancel`] was called or
/// the shared [`ViewportGeneration`] no longer equals `expected_gen`.
#[derive(Debug, Clone)]
pub struct CancelToken {
    expected_gen: u64,
    cancelled: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
}

impl CancelToken {
    /// Creates a token that stays active while `generation == expected_gen` and
    /// explicit cancellation has not been requested.
    pub fn new(expected_gen: u64, generation: Arc<AtomicU64>) -> Self {
        Self {
            expected_gen,
            cancelled: Arc::new(AtomicBool::new(false)),
            generation,
        }
    }

    /// Creates a standalone token unaffected by viewport generation bumps.
    pub fn standalone() -> Self {
        Self::new(0, Arc::new(AtomicU64::new(0)))
    }

    /// Returns the viewport generation this token was created for.
    pub fn expected_gen(&self) -> u64 {
        self.expected_gen
    }

    /// Marks this token (and all clones) as cancelled.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Returns `true` if explicitly cancelled or superseded by a newer generation.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
            || self.generation.load(Ordering::Acquire) != self.expected_gen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_bump_invalidates_older_tokens_only() {
        let vp = ViewportGeneration::new();
        assert_eq!(vp.current(), 0);

        let tok0 = vp.token();
        let tok0_clone = tok0.clone();
        assert_eq!(tok0.expected_gen(), 0);
        assert!(!tok0.is_cancelled());

        assert_eq!(vp.bump(), 1);
        assert_eq!(vp.current(), 1);
        assert!(tok0.is_cancelled());
        assert!(tok0_clone.is_cancelled());

        let tok1 = vp.token();
        assert_eq!(tok1.expected_gen(), 1);
        assert!(!tok1.is_cancelled());

        assert_eq!(vp.bump(), 2);
        assert!(tok1.is_cancelled());
    }

    #[test]
    fn explicit_cancel_affects_clones_only() {
        let vp = ViewportGeneration::with_initial(7);
        let tok_a = vp.token();
        let tok_a_clone = tok_a.clone();
        let tok_b = vp.token();

        tok_a.cancel();
        assert!(tok_a.is_cancelled());
        assert!(tok_a_clone.is_cancelled());
        assert!(!tok_b.is_cancelled());
        assert_eq!(vp.current(), 7);
    }

    #[test]
    fn standalone_token_ignores_viewport_bumps() {
        let vp = ViewportGeneration::new();
        let tok = CancelToken::standalone();
        vp.bump();
        assert!(!tok.is_cancelled());
        tok.cancel();
        assert!(tok.is_cancelled());
    }
}
