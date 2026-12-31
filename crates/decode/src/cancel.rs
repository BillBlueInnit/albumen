//! Cooperative cancellation wrapper for streaming `std::io::Read` decoders.

use std::cell::Cell;
use std::io::{self, BufRead, Read, Seek, SeekFrom};

/// Check `cancelled()` roughly every 64 KiB (or on any large buffer refill),
/// keeping hot byte-oriented decoder loops free of per-byte indirect calls
/// while stopping within a fraction of a millisecond.
const CHECK_INTERVAL_BYTES: usize = 64 * 1024;
const ALWAYS_CHECK_READ_LEN: usize = 16 * 1024;

/// Wraps a reader and aborts reads with `ErrorKind::Other` once `cancelled()`
/// returns `true`, recording the cancellation flag so callers never confuse a
/// cancelled open with corrupt image data.
pub(crate) struct CancelReader<'a, R> {
    inner: R,
    cancelled: &'a dyn Fn() -> bool,
    hit: &'a Cell<bool>,
    until_check: usize,
}

impl<'a, R> CancelReader<'a, R> {
    pub(crate) fn new(inner: R, cancelled: &'a dyn Fn() -> bool, hit: &'a Cell<bool>) -> Self {
        Self {
            inner,
            cancelled,
            hit,
            until_check: 0,
        }
    }

    #[inline]
    fn check_now(&mut self) -> io::Result<()> {
        self.until_check = CHECK_INTERVAL_BYTES;
        if self.hit.get() || (self.cancelled)() {
            self.hit.set(true);
            Err(io::Error::other("decode cancelled"))
        } else {
            Ok(())
        }
    }

    #[inline]
    fn check_for(&mut self, len: usize) -> io::Result<()> {
        if self.until_check == 0 || len >= ALWAYS_CHECK_READ_LEN {
            self.check_now()
        } else {
            self.until_check = self.until_check.saturating_sub(len);
            Ok(())
        }
    }
}

impl<R: Read> Read for CancelReader<'_, R> {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check_for(buf.len())?;
        self.inner.read(buf)
    }
}

impl<R: BufRead> BufRead for CancelReader<'_, R> {
    #[inline]
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.until_check == 0 {
            self.check_now()?;
        }
        self.inner.fill_buf()
    }

    #[inline]
    fn consume(&mut self, amt: usize) {
        self.until_check = self.until_check.saturating_sub(amt);
        self.inner.consume(amt);
    }
}

impl<R: Seek> Seek for CancelReader<'_, R> {
    #[inline]
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.check_now()?;
        self.inner.seek(pos)
    }
}
