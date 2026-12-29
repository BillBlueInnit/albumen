//! Keep using the handle checked by open_local_readonly_no_recall. Giving MF
//! the original path would let it reopen a replacement or hydrate a placeholder.
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;

use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::core::{HRESULT, Ref, Result, implement};

#[implement(IStream)]
struct LocalStream {
    file: Mutex<File>,
    size: u64,
}

pub(super) fn from_file(file: File) -> std::io::Result<IStream> {
    Ok(LocalStream {
        size: file.metadata()?.len(),
        file: Mutex::new(file),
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
            let Ok(n) = file.read(buffer) else {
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
        let target = match origin {
            STREAM_SEEK_SET if offset >= 0 => SeekFrom::Start(offset as u64),
            STREAM_SEEK_CUR => SeekFrom::Current(offset),
            STREAM_SEEK_END => SeekFrom::End(offset),
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let n = self
            .file
            .lock()
            .map_err(|_| STG_E_READFAULT)?
            .seek(target)
            .map_err(|_| STG_E_INVALIDFUNCTION)?;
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
                cbSize: self.size,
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
        let stream = from_file(file).expect("wrap file");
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
}
