//! Keep using the handle checked by open_local_readonly_no_recall. Giving MF
//! the original path would let it reopen a replacement or hydrate a placeholder.
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::Mutex;

use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::core::{HRESULT, Ref, Result, implement};

#[implement(IStream)]
struct LocalStream {
    file: Mutex<File>,
    /// What the stream consists of. Its positions count from the start of this.
    part: Range<u64>,
}

/// Streams a file, or only `part` of it. The rest cannot be reached through the stream.
pub(super) fn from_file(mut file: File, part: Option<Range<u64>>) -> std::io::Result<IStream> {
    let len = file.metadata()?.len();
    let part = part.unwrap_or(0..len);
    if part.start > part.end || part.end > len {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    file.seek(SeekFrom::Start(part.start))?;
    Ok(LocalStream {
        file: Mutex::new(file),
        part,
    }
    .into())
}

impl ISequentialStream_Impl for LocalStream_Impl {
    fn Read(&self, dst: *mut c_void, count: u32, read: *mut u32) -> HRESULT {
        // SAFETY: A COM caller supplies a writable count-byte buffer and an
        // optional output count. Initialize the buffer before forming a Rust
        // slice, and borrow it only for this synchronous call.
        unsafe {
            if !read.is_null() {
                read.write(0);
            }
            if count == 0 {
                return S_OK;
            }
            if dst.is_null() {
                return E_POINTER;
            }
            let bytes = dst.cast::<u8>();
            bytes.write_bytes(0, count as usize);
            let buffer = std::slice::from_raw_parts_mut(bytes, count as usize);
            let Ok(mut file) = self.file.lock() else {
                return STG_E_READFAULT;
            };
            let Ok(position) = file.stream_position() else {
                return STG_E_READFAULT;
            };
            let left = self.part.end.saturating_sub(position).min(u64::from(count));
            let Ok(n) = file.read(&mut buffer[..left as usize]) else {
                return STG_E_READFAULT;
            };
            if !read.is_null() {
                read.write(n as u32);
            }
            if n == count as usize { S_OK } else { S_FALSE }
        }
    }

    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for LocalStream_Impl {
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, position: *mut u64) -> Result<()> {
        let mut file = self.file.lock().map_err(|_| STG_E_READFAULT)?;
        let from = match origin {
            STREAM_SEEK_SET => self.part.start,
            STREAM_SEEK_CUR => file.stream_position().map_err(|_| STG_E_READFAULT)?,
            STREAM_SEEK_END => self.part.end,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let target = from
            .checked_add_signed(offset)
            .filter(|target| *target >= self.part.start)
            .ok_or(STG_E_INVALIDFUNCTION)?;
        file.seek(SeekFrom::Start(target))
            .map_err(|_| STG_E_INVALIDFUNCTION)?;
        let n = target - self.part.start;
        if !position.is_null() {
            // SAFETY: The optional COM out parameter points to a writable ULARGE_INTEGER.
            unsafe { position.write(n) };
        }
        Ok(())
    }

    fn Stat(&self, out: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        if out.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: The caller provides a writable STATSTG. No filename or
        // allocated strings are exposed.
        unsafe {
            out.write(STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.part.end - self.part.start,
                grfMode: STGM_READ,
                ..Default::default()
            });
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Commit(&self, _: &STGC) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Revert(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Clone(&self) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_handle_is_read_only_and_reports_short_reads() {
        let file = File::open(std::env::current_exe().expect("test executable")).expect("open");
        let len = file.metadata().expect("metadata").len();
        let stream = from_file(file, None).expect("wrap file");
        let mut stat = STATSTG::default();
        let mut bytes = [0u8; 2];
        let mut count = 0;
        let mut position = 0;
        // SAFETY: All counts match the local buffers and the stream, inputs
        // and output pointers remain live for each synchronous call.
        unsafe {
            stream.Stat(&mut stat, STATFLAG_NONAME).expect("stat");
            assert_eq!(stat.cbSize, len);
            assert_eq!(stat.grfMode, STGM_READ);
            assert_eq!(
                stream.Read(bytes.as_mut_ptr().cast(), 2, Some(&mut count)),
                S_OK
            );
            assert_eq!(&bytes, b"MZ");
            assert_eq!(count, 2);
            assert!(stream.Seek(-1, STREAM_SEEK_SET, None).is_err());
            stream
                .Seek(-1, STREAM_SEEK_END, Some(&mut position))
                .expect("last byte");
            assert_eq!(position, len - 1);
            assert_eq!(
                stream.Read(bytes.as_mut_ptr().cast(), 2, Some(&mut count)),
                S_FALSE
            );
            assert_eq!(count, 1);
            assert_eq!(
                stream.Write(bytes.as_ptr().cast(), 2, None),
                STG_E_ACCESSDENIED
            );
            assert_eq!(
                stream.SetSize(0).expect_err("read only").code(),
                STG_E_ACCESSDENIED
            );
        }
    }

    #[test]
    fn a_part_of_a_file_hides_the_rest() {
        let open = || File::open(std::env::current_exe().expect("test executable")).expect("open");
        let len = open().metadata().expect("metadata").len();
        assert!(from_file(open(), Some(0..len + 1)).is_err());
        let stream = from_file(open(), Some(1..4)).expect("part");
        let mut stat = STATSTG::default();
        let mut bytes = [9u8; 8];
        let mut count = 0;
        let mut position = 0;
        // SAFETY: All counts match the local buffers, and the stream and output pointers
        // remain live for each synchronous call.
        unsafe {
            stream.Stat(&mut stat, STATFLAG_NONAME).expect("stat");
            assert_eq!(stat.cbSize, 3);
            let read = stream.Read(bytes.as_mut_ptr().cast(), 8, Some(&mut count));
            assert_eq!((read, count), (S_FALSE, 3));
            assert_eq!(bytes[0], b'Z');
            assert!(stream.Seek(-4, STREAM_SEEK_CUR, None).is_err());
            stream
                .Seek(-2, STREAM_SEEK_END, Some(&mut position))
                .expect("inside");
            assert_eq!(position, 1);
        }
    }
}
