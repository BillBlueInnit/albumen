//! Safe Win32 file replacement (`ReplaceFileW`), no-clobber creation move
//! (`MoveFileExW`), and Recycle Bin (`IFileOperation`) helpers (M2 WP-M2-1,
//! M2 Wave 3a safety fixes, ADR 0007, ADR 0009, ADR 0022).
//!
//! * [`replace_file_atomic`] wraps `ReplaceFileW` with `REPLACE_FILE_FLAGS(0)`
//!   and extended-length path normalization (preserving unpaired UTF-16
//!   surrogates) while rejecting empty, NUL-containing, device (`\\.\`), and
//!   directory paths. Durability relies on the caller flushing the staged file
//!   with `sync_all()` beforehand (`REPLACEFILE_WRITE_THROUGH` is unsupported
//!   on `ReplaceFileW` per Microsoft docs).
//! * [`move_file_new_atomic`] wraps `MoveFileExW` with `MOVEFILE_WRITE_THROUGH`
//!   and **strictly without** `MOVEFILE_REPLACE_EXISTING`, mapping
//!   `ERROR_ALREADY_EXISTS` / `ERROR_FILE_EXISTS` to
//!   [`FileOpError::AlreadyExists`].
//! * [`move_to_recycle_bin`] wraps COM `IFileOperation` executed strictly on an
//!   STA apartment (spawning a short-lived STA thread when invoked from an MTA
//!   thread), guards every delete with an `IFileOperationProgressSink` that
//!   aborts (`E_ABORT`) if `TSF_DELETE_RECYCLE_IF_POSSIBLE` is not set, rejects
//!   cloud/offline, symlink/junction, directory, device, UNC, `DRIVE_REMOTE`,
//!   and `> MAX_PATH` paths upfront, and **never** falls back to permanent
//!   deletion (`std::fs::remove_file`).

#![deny(unsafe_op_in_unsafe_fn)]

use std::io;
use std::path::Path;

use thiserror::Error;

/// Errors returned by Windows atomic replace, no-clobber move, and Recycle Bin
/// operations.
#[derive(Debug, Error)]
pub enum FileOpError {
    /// Operation is unavailable on non-Windows targets.
    #[error("file operation is unsupported on this platform")]
    Unsupported,
    /// Caller supplied an empty, relative, device, directory, `> MAX_PATH`
    /// (for Shell), or NUL-containing path.
    #[error("invalid path argument: {reason}")]
    InvalidPath { reason: &'static str },
    /// [`move_file_new_atomic`] refused to overwrite an already-existing target.
    #[error("target file already exists")]
    AlreadyExists,
    /// Item cannot be guaranteed to go to the Windows Recycle Bin without risking
    /// permanent deletion or cloud hydration.
    #[error("item is not recyclable safely: {reason}")]
    NotRecyclable { reason: &'static str },
    /// Standard or Win32 I/O failure.
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
    /// `ReplaceFileW` returned `ERROR_UNABLE_TO_REMOVE_REPLACED` (1175).
    /// Neither file was replaced; `target` and `staged` remain intact.
    #[error(
        "unable to remove original target file during replacement (code {code}); target and staged files are unchanged"
    )]
    UnableToRemoveReplaced { code: u32 },
    /// `ReplaceFileW` returned `ERROR_UNABLE_TO_MOVE_REPLACEMENT` (1176).
    /// `staged` retains its original name; `target` may remain in place or at
    /// the backup path if one was supplied.
    #[error(
        "unable to move staged file into target (code {code}); staged retains its original name; original target may remain in place or at backup path"
    )]
    UnableToMoveReplacement { code: u32 },
    /// `ReplaceFileW` returned `ERROR_UNABLE_TO_MOVE_REPLACEMENT_2` (1177).
    /// `staged` remains at its original path and `target` was renamed to the
    /// backup path.
    #[error(
        "unable to complete replacement (code {code}); original target was moved to backup path and staged file remains at its original path"
    )]
    UnableToMoveReplacement2 { code: u32 },
    /// Windows COM / Shell failure preserving the raw `HRESULT`.
    #[error("windows shell operation failed (HRESULT 0x{0:08X})")]
    Shell(u32),
    /// `IFileOperation::GetAnyOperationsAborted` returned `TRUE`.
    #[error("recycle bin operation was aborted before completion")]
    Aborted,
}

/// Atomically replaces an existing `target` file with same-directory `staged`
/// using Win32 `ReplaceFileW` (`REPLACE_FILE_FLAGS(0)`), preserving NTFS ACLs,
/// alternate data streams (ADS), and original creation time.
///
/// Callers must call `sync_all()` on `staged` prior to invoking this function
/// because `REPLACEFILE_WRITE_THROUGH` is unsupported on `ReplaceFileW`.
///
/// If `backup` is `Some`, the original `target` is moved to that path (which
/// must reside on the same volume).
///
/// Note on parameter order: `(target, staged, backup)` matches Win32
/// `ReplaceFileW(lpReplacedFileName, lpReplacementFileName, lpBackupFileName)`
/// and `albumen_core_api::metadata_api`.
#[cfg(windows)]
pub fn replace_file_atomic(
    target: &Path,
    staged: &Path,
    backup: Option<&Path>,
) -> Result<(), FileOpError> {
    win::replace_file_atomic(target, staged, backup)
}

/// Non-Windows stub returning [`FileOpError::Unsupported`].
#[cfg(not(windows))]
pub fn replace_file_atomic(
    _target: &Path,
    _staged: &Path,
    _backup: Option<&Path>,
) -> Result<(), FileOpError> {
    Err(FileOpError::Unsupported)
}

/// Moves `staged` to a non-existent `target` atomically via Win32
/// `MoveFileExW(staged, target, MOVEFILE_WRITE_THROUGH)` **without**
/// `MOVEFILE_REPLACE_EXISTING`.
///
/// Returns [`FileOpError::AlreadyExists`] if `target` already exists, closing
/// the Windows `std::fs::rename` overwrite TOCTOU window.
#[cfg(windows)]
pub fn move_file_new_atomic(target: &Path, staged: &Path) -> Result<(), FileOpError> {
    win::move_new_atomic(target, staged, false)
}

/// Returns `true` when directory attributes indicate a name-surrogate link
/// (symlink or junction) or a reparse point whose tag could not be inspected.
/// Cloud Files reparse points (`0x9000_xxxx`, e.g. OneDrive) return `false`.
#[cfg(any(windows, test))]
fn is_disallowed_reparse_dir(attributes: u32, reparse_tag: Option<u32>) -> bool {
    if (attributes & crate::fs::FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
        return false;
    }
    match reparse_tag {
        Some(tag) => crate::fs::is_symlink_or_junction(attributes, tag),
        None => true,
    }
}

/// Move an existing ordinary directory to a new sibling. No replacement,
/// no copy fallback, and no junctions or volume roots.
#[cfg(windows)]
pub fn rename_directory_new(old: &Path, new: &Path) -> Result<(), FileOpError> {
    use std::os::windows::fs::MetadataExt;
    let extended_old = crate::fs::to_extended_length_path(old);
    let meta = std::fs::symlink_metadata(&extended_old)?;
    let attrs = meta.file_attributes();
    if !old.is_absolute()
        || old.parent() != new.parent()
        || old.file_name().is_none()
        || new.file_name().is_none()
        || !meta.is_dir()
    {
        return Err(FileOpError::InvalidPath {
            reason: "expected ordinary sibling directories",
        });
    }
    let reparse_tag = if (attrs & crate::fs::FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        win::inspect_reparse_tag_for_path(old)
    } else {
        None
    };
    if is_disallowed_reparse_dir(attrs, reparse_tag) {
        return Err(FileOpError::InvalidPath {
            reason: "expected ordinary sibling directories",
        });
    }
    win::move_new_atomic(new, old, true)
}

/// Non-Windows stub returning [`FileOpError::Unsupported`].
#[cfg(not(windows))]
pub fn move_file_new_atomic(_target: &Path, _staged: &Path) -> Result<(), FileOpError> {
    Err(FileOpError::Unsupported)
}

/// Moves `paths` to the Windows Recycle Bin via COM `IFileOperation` on an STA
/// apartment with `FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE` and a mandatory
/// `IFileOperationProgressSink::PreDeleteItem` guard requiring
/// `TSF_DELETE_RECYCLE_IF_POSSIBLE`.
///
/// * Passing an empty slice is a safe no-op returning `Ok(())`.
/// * Every path is validated upfront to be non-empty, absolute, NUL-free,
///   non-device (`\\.\`), non-UNC, `<= MAX_PATH - 1`, on a non-`DRIVE_REMOTE`
///   volume, existing via `symlink_metadata` (without hydrating cloud
///   placeholders), not a cloud/offline placeholder, not a directory, and not a
///   name-surrogate symlink/junction.
/// * **Never** falls back to permanent deletion (`std::fs::remove_file`).
#[cfg(windows)]
pub fn move_to_recycle_bin(paths: &[&Path]) -> Result<(), FileOpError> {
    win::move_to_recycle_bin(paths)
}

/// Non-Windows stub: returns `Ok(())` for an empty slice and
/// [`FileOpError::Unsupported`] otherwise.
#[cfg(not(windows))]
pub fn move_to_recycle_bin(paths: &[&Path]) -> Result<(), FileOpError> {
    if paths.is_empty() {
        return Ok(());
    }
    Err(FileOpError::Unsupported)
}

#[cfg(any(windows, test))]
const MAX_SHELL_PATH_CHARS: usize = 259;

#[cfg(any(windows, test))]
fn reject_embedded_nul(wide: &[u16]) -> Result<(), FileOpError> {
    if wide.contains(&0) {
        return Err(FileOpError::InvalidPath {
            reason: "path contains embedded NUL",
        });
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn replace_slashes_wide(raw: &[u16]) -> Vec<u16> {
    raw.iter()
        .map(|&u| {
            if u == u16::from(b'/') {
                u16::from(b'\\')
            } else {
                u
            }
        })
        .collect()
}

#[cfg(any(windows, test))]
fn is_device_namespace_prefix(slashed: &[u16]) -> bool {
    slashed.starts_with(&[b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16])
}

#[cfg(any(windows, test))]
fn is_ascii_drive_prefix(units: &[u16]) -> bool {
    units.len() >= 3
        && ((b'A' as u16..=b'Z' as u16).contains(&units[0])
            || (b'a' as u16..=b'z' as u16).contains(&units[0]))
        && units[1] == b':' as u16
        && units[2] == b'\\' as u16
}

#[cfg(any(windows, test))]
fn is_unc_extended_prefix(rest: &[u16]) -> bool {
    const UNC_PREFIX: [u8; 4] = *b"UNC\\";
    rest.len() >= 4
        && rest[..4]
            .iter()
            .zip(UNC_PREFIX.iter())
            .all(|(&a, &b)| u8::try_from(a).is_ok_and(|c| c.to_ascii_uppercase() == b))
}

#[cfg(any(windows, test))]
fn collapse_drive_dot_segments(drive_path: &[u16]) -> Vec<u16> {
    let mut parts: Vec<&[u16]> = Vec::new();
    for seg in drive_path[3..].split(|&u| u == b'\\' as u16) {
        if seg.is_empty() || seg == [b'.' as u16] {
            continue;
        }
        if seg == [b'.' as u16, b'.' as u16] {
            parts.pop();
        } else {
            parts.push(seg);
        }
    }

    let mut out = Vec::with_capacity(drive_path.len());
    out.extend_from_slice(&drive_path[..3]);
    for (i, seg) in parts.iter().enumerate() {
        if i > 0 {
            out.push(b'\\' as u16);
        }
        out.extend_from_slice(seg);
    }
    out
}

/// Validates and normalizes UTF-16 path units for Shell parsing APIs
/// (`SHCreateItemFromParsingName`) used by [`move_to_recycle_bin`]:
/// * Rejects embedded NULs and `\\.\` device namespace paths.
/// * Rejects UNC network paths (`\\server\share\...` and `\\?\UNC\...`) with
///   [`FileOpError::NotRecyclable`].
/// * Strips `\\?\X:\` only for local drive-letter paths, collapses `.` and `..`
///   lexically (pinned at `X:\`), preserves unpaired UTF-16 surrogates, and
///   rejects paths exceeding `MAX_PATH - 1` (`259`) code units instead of
///   silently passing an unparseable path to Shell.
#[cfg(any(windows, test))]
fn normalize_shell_parsing_wide(raw: &[u16]) -> Result<Vec<u16>, FileOpError> {
    reject_embedded_nul(raw)?;
    let slashed = replace_slashes_wide(raw);

    if is_device_namespace_prefix(&slashed) {
        return Err(FileOpError::InvalidPath {
            reason: "device namespace paths are not supported",
        });
    }

    const EXT_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let local_drive = if let Some(rest) = slashed.strip_prefix(&EXT_PREFIX) {
        if is_unc_extended_prefix(rest) {
            return Err(FileOpError::NotRecyclable {
                reason: "network UNC paths do not support the Windows Recycle Bin",
            });
        }
        if is_ascii_drive_prefix(rest) {
            rest
        } else {
            return Err(FileOpError::InvalidPath {
                reason: "extended non-drive device paths are not supported by Shell",
            });
        }
    } else if slashed.starts_with(&[b'\\' as u16, b'\\' as u16]) {
        return Err(FileOpError::NotRecyclable {
            reason: "network UNC paths do not support the Windows Recycle Bin",
        });
    } else if is_ascii_drive_prefix(&slashed) {
        &slashed
    } else {
        return Err(FileOpError::InvalidPath {
            reason: "recycle bin path must be a local drive-letter path",
        });
    };

    let collapsed = collapse_drive_dot_segments(local_drive);
    if collapsed.len() <= 3 {
        return Err(FileOpError::InvalidPath {
            reason: "cannot recycle a drive root",
        });
    }
    if collapsed.len() > MAX_SHELL_PATH_CHARS {
        return Err(FileOpError::InvalidPath {
            reason: "path exceeds MAX_PATH limit supported by Shell Recycle Bin",
        });
    }
    Ok(collapsed)
}

#[cfg(windows)]
pub use win::pick_library_folder;

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::fs;
    use std::io;
    use std::marker::PhantomData;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};
    use std::thread;

    use windows::Win32::Foundation::{
        E_ABORT, E_NOINTERFACE, E_POINTER, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS,
        ERROR_UNABLE_TO_MOVE_REPLACEMENT, ERROR_UNABLE_TO_MOVE_REPLACEMENT_2,
        ERROR_UNABLE_TO_REMOVE_REPLACED, HANDLE, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
    };
    use windows::Win32::Storage::FileSystem::{
        FindClose, FindFirstFileW, GetDriveTypeW, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        REPLACE_FILE_FLAGS, ReplaceFileW, WIN32_FIND_DATAW,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
        CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FILEOPERATION_FLAGS, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE, FileOperation, IFileOperation,
        IFileOperationProgressSink, IFileOperationProgressSink_Vtbl, IShellItem,
        SHCreateItemFromParsingName, TSF_DELETE_RECYCLE_IF_POSSIBLE,
    };
    use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR};

    use super::{FileOpError, is_device_namespace_prefix, normalize_shell_parsing_wide};
    use super::{reject_embedded_nul, replace_slashes_wide};

    /// `DRIVE_REMOTE` (`4`), defined locally to avoid adding
    /// `Win32_System_WindowsProgramming` to workspace `Cargo.toml`.
    const DRIVE_REMOTE: u32 = 4;

    /// RAII COM guard strictly initializing or joining an STA apartment
    /// (`COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE`).
    ///
    /// `!Send` and `!Sync` to enforce thread affinity.
    pub(super) struct StaComGuard {
        needs_uninit: bool,
        _not_send: PhantomData<*mut ()>,
    }

    enum StaInit {
        Ready(StaComGuard),
        WrongApartment,
    }

    /// Display the system folder chooser on the window's STA thread.
    pub fn pick_library_folder(owner: isize) -> Result<Option<std::path::PathBuf>, FileOpError> {
        use std::os::windows::ffi::OsStringExt;
        use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
        use windows::Win32::System::Com::CoTaskMemFree;
        use windows::Win32::UI::Shell::{
            FOS_DONTADDTORECENT, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
            FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
        };
        let StaInit::Ready(_guard) = StaComGuard::try_new_sta()? else {
            return Err(FileOpError::Shell(RPC_E_CHANGED_MODE.0 as u32));
        };
        let map = |e: windows::core::Error| hresult_to_io_or_shell(e.code());
        // SAFETY: The COM guard outlives the dialog and result. Show borrows the
        // owner HWND for the modal call. GetDisplayName returns a NUL-terminated
        // COM allocation which is copied into an owned OsString before freeing.
        unsafe {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).map_err(map)?;
            let flags = dialog.GetOptions().map_err(map)?;
            dialog
                .SetOptions(
                    flags
                        | FOS_PICKFOLDERS
                        | FOS_FORCEFILESYSTEM
                        | FOS_PATHMUSTEXIST
                        | FOS_DONTADDTORECENT,
                )
                .map_err(map)?;
            if let Err(e) = dialog.Show(Some(HWND(owner as *mut c_void))) {
                if e.code() == HRESULT::from_components(1, 7, ERROR_CANCELLED.0) {
                    return Ok(None);
                }
                return Err(map(e));
            }
            let result = dialog.GetResult().map_err(map)?;
            let name = result.GetDisplayName(SIGDN_FILESYSPATH).map_err(map)?;
            let path = std::ffi::OsString::from_wide(name.as_wide());
            CoTaskMemFree(Some(name.0.cast()));
            Ok(Some(path.into()))
        }
    }

    impl StaComGuard {
        fn try_new_sta() -> Result<StaInit, FileOpError> {
            let flags = COINIT(COINIT_APARTMENTTHREADED.0 | COINIT_DISABLE_OLE1DDE.0);
            // SAFETY: `pvreserved` is `None` (required by COM); `flags` requests a
            // single-threaded apartment with OLE1 DDE disabled.
            let hr = unsafe { CoInitializeEx(None, flags) };
            if hr == S_OK || hr == S_FALSE {
                Ok(StaInit::Ready(Self {
                    needs_uninit: true,
                    _not_send: PhantomData,
                }))
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(StaInit::WrongApartment)
            } else {
                Err(FileOpError::Shell(hr.0 as u32))
            }
        }
    }

    impl Drop for StaComGuard {
        fn drop(&mut self) {
            if self.needs_uninit {
                // SAFETY: Balances the successful `CoInitializeEx` (`S_OK` / `S_FALSE`)
                // on this exact thread (`!Send`, `!Sync`).
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    /// Owns an `IFileOperation` paired with its `StaComGuard`.
    ///
    /// Field declaration order guarantees `op` (`IFileOperation::Release`) drops
    /// **before** `_com` (`CoUninitialize`), preventing use-after-uninit UB.
    pub(super) struct ComFileOp {
        pub(super) op: IFileOperation,
        _com: StaComGuard,
    }

    impl ComFileOp {
        fn new_on_sta(com: StaComGuard) -> Result<Self, FileOpError> {
            // SAFETY: `com` guarantees an active STA apartment on this thread;
            // `FileOperation` is the documented Shell CLSID and `IFileOperation` its IID.
            let op: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }
                .map_err(|err| hresult_err(err.code()))?;
            Ok(Self { op, _com: com })
        }
    }

    struct AdviseGuard<'a> {
        op: &'a IFileOperation,
        cookie: u32,
    }

    impl Drop for AdviseGuard<'_> {
        fn drop(&mut self) {
            // SAFETY: `self.op` outlives this guard and `self.cookie` was obtained
            // from `IFileOperation::Advise` on this same interface.
            let _ = unsafe { self.op.Unadvise(self.cookie) };
        }
    }

    struct FindHandle(HANDLE);

    impl Drop for FindHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` was returned by `FindFirstFileW` and is closed once.
                let _ = unsafe { FindClose(self.0) };
            }
        }
    }

    /// Minimal hand-rolled COM `IFileOperationProgressSink` that aborts
    /// (`E_ABORT`) any delete whose `PreDeleteItem` flags do not include
    /// `TSF_DELETE_RECYCLE_IF_POSSIBLE`.
    ///
    /// Hand-rolled against `IFileOperationProgressSink_Vtbl` so no extra direct
    /// `windows-core` dependency is needed in `crates/platform-win/Cargo.toml`.
    #[repr(C)]
    struct RecycleOnlySinkObject {
        vtable: *const IFileOperationProgressSink_Vtbl,
        ref_count: AtomicU32,
        blocked_permanent: Arc<AtomicBool>,
    }

    impl RecycleOnlySinkObject {
        const VTABLE: IFileOperationProgressSink_Vtbl = IFileOperationProgressSink_Vtbl {
            base__: IUnknown_Vtbl {
                QueryInterface: Self::query_interface,
                AddRef: Self::add_ref,
                Release: Self::release,
            },
            StartOperations: Self::ok_0,
            FinishOperations: Self::ok_hr,
            PreRenameItem: Self::ok_item_str,
            PostRenameItem: Self::ok_post_rename,
            PreMoveItem: Self::ok_pre_move,
            PostMoveItem: Self::ok_post_move,
            PreCopyItem: Self::ok_pre_move,
            PostCopyItem: Self::ok_post_move,
            PreDeleteItem: Self::pre_delete_item,
            PostDeleteItem: Self::ok_post_delete,
            PreNewItem: Self::ok_item_str,
            PostNewItem: Self::ok_post_new,
            UpdateProgress: Self::ok_progress,
            ResetTimer: Self::ok_0,
            PauseTimer: Self::ok_0,
            ResumeTimer: Self::ok_0,
        };

        fn new_interface(blocked_permanent: Arc<AtomicBool>) -> IFileOperationProgressSink {
            let boxed = Box::new(Self {
                vtable: &Self::VTABLE,
                ref_count: AtomicU32::new(1),
                blocked_permanent,
            });
            let raw = Box::into_raw(boxed) as *mut c_void;
            // SAFETY: `raw` points to a `#[repr(C)]` allocation whose first field
            // is a valid `'static` `IFileOperationProgressSink_Vtbl` with refcount 1;
            // ownership transfers directly into the returned `IFileOperationProgressSink`.
            unsafe { IFileOperationProgressSink::from_raw(raw) }
        }

        // SAFETY: `this` must be a valid pointer to a live `RecycleOnlySinkObject`.
        unsafe extern "system" fn query_interface(
            this: *mut c_void,
            riid: *const GUID,
            interface: *mut *mut c_void,
        ) -> HRESULT {
            if riid.is_null() || interface.is_null() {
                return E_POINTER;
            }
            // SAFETY: Checked non-null above; caller provides valid out-pointer and GUID.
            unsafe {
                *interface = core::ptr::null_mut();
                let iid = *riid;
                if iid == IUnknown::IID || iid == IFileOperationProgressSink::IID {
                    let obj = &*(this as *const Self);
                    obj.ref_count.fetch_add(1, Ordering::Relaxed);
                    *interface = this;
                    S_OK
                } else {
                    E_NOINTERFACE
                }
            }
        }

        // SAFETY: `this` must be a valid pointer to a live `RecycleOnlySinkObject`.
        unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
            // SAFETY: Caller holds a live COM reference to `this`.
            let obj = unsafe { &*(this as *const Self) };
            obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
        }

        // SAFETY: `this` must be a valid pointer to a live `RecycleOnlySinkObject`.
        unsafe extern "system" fn release(this: *mut c_void) -> u32 {
            // SAFETY: Caller relinquishes one live COM reference to `this`.
            let prev = unsafe { &*(this as *const Self) }
                .ref_count
                .fetch_sub(1, Ordering::Release);
            if prev == 1 {
                fence(Ordering::Acquire);
                // SAFETY: Last reference dropped; `this` was allocated via `Box::into_raw`.
                let _ = unsafe { Box::from_raw(this as *mut Self) };
            }
            prev - 1
        }

        // SAFETY: Inspects `dw_flags` on a live `RecycleOnlySinkObject`.
        unsafe extern "system" fn pre_delete_item(
            this: *mut c_void,
            dw_flags: u32,
            _psi_item: *mut c_void,
        ) -> HRESULT {
            if (dw_flags & (TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32)) == 0 {
                // SAFETY: Caller holds a live COM reference to `this`.
                let obj = unsafe { &*(this as *const Self) };
                obj.blocked_permanent.store(true, Ordering::Relaxed);
                return E_ABORT;
            }
            S_OK
        }

        unsafe extern "system" fn ok_0(_this: *mut c_void) -> HRESULT {
            S_OK
        }
        unsafe extern "system" fn ok_hr(_this: *mut c_void, _hr: HRESULT) -> HRESULT {
            S_OK
        }
        unsafe extern "system" fn ok_item_str(
            _this: *mut c_void,
            _flags: u32,
            _item: *mut c_void,
            _name: PCWSTR,
        ) -> HRESULT {
            S_OK
        }
        unsafe extern "system" fn ok_post_rename(
            _this: *mut c_void,
            _flags: u32,
            _item: *mut c_void,
            _name: PCWSTR,
            _hr: HRESULT,
            _created: *mut c_void,
        ) -> HRESULT {
            S_OK
        }
        unsafe extern "system" fn ok_pre_move(
            _this: *mut c_void,
            _flags: u32,
            _item: *mut c_void,
            _dest: *mut c_void,
            _name: PCWSTR,
        ) -> HRESULT {
            S_OK
        }
        unsafe extern "system" fn ok_post_move(
            _this: *mut c_void,
            _flags: u32,
            _item: *mut c_void,
            _dest: *mut c_void,
            _name: PCWSTR,
            _hr: HRESULT,
            _created: *mut c_void,
        ) -> HRESULT {
            S_OK
        }
        unsafe extern "system" fn ok_post_delete(
            _this: *mut c_void,
            _flags: u32,
            _item: *mut c_void,
            _hr: HRESULT,
            _created: *mut c_void,
        ) -> HRESULT {
            S_OK
        }
        unsafe extern "system" fn ok_post_new(
            _this: *mut c_void,
            _flags: u32,
            _dest: *mut c_void,
            _name: PCWSTR,
            _template: PCWSTR,
            _attrs: u32,
            _hr: HRESULT,
            _created: *mut c_void,
        ) -> HRESULT {
            S_OK
        }
        unsafe extern "system" fn ok_progress(
            _this: *mut c_void,
            _total: u32,
            _so_far: u32,
        ) -> HRESULT {
            S_OK
        }
    }

    #[cfg(test)]
    pub(super) fn new_recycle_only_sink(
        blocked_permanent: Arc<AtomicBool>,
    ) -> IFileOperationProgressSink {
        RecycleOnlySinkObject::new_interface(blocked_permanent)
    }

    fn path_to_extended_wide_z(path: &Path) -> Result<Vec<u16>, FileOpError> {
        if path.as_os_str().is_empty() {
            return Err(FileOpError::InvalidPath {
                reason: "path is empty",
            });
        }
        let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
        reject_embedded_nul(&raw)?;
        let slashed = replace_slashes_wide(&raw);
        if is_device_namespace_prefix(&slashed) {
            return Err(FileOpError::InvalidPath {
                reason: "device namespace paths are not supported",
            });
        }

        let ext = crate::fs::to_extended_length_path(path);
        let mut wide: Vec<u16> = ext.encode_wide().collect();
        reject_embedded_nul(&wide)?;
        wide.push(0);
        Ok(wide)
    }

    fn ensure_not_directory(path: &Path) -> Result<(), FileOpError> {
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.is_dir()
        {
            return Err(FileOpError::InvalidPath {
                reason: "file replacement does not accept directories",
            });
        }
        Ok(())
    }

    fn hresult_to_io_or_shell(hr: HRESULT) -> FileOpError {
        let raw = hr.0 as u32;
        if (raw & 0xFFFF_0000) == 0x8007_0000 {
            FileOpError::Io(io::Error::from_raw_os_error((raw & 0xFFFF) as i32))
        } else {
            FileOpError::Shell(raw)
        }
    }

    fn map_replace_error(err: windows::core::Error) -> FileOpError {
        let hr = err.code();
        if hr == ERROR_UNABLE_TO_REMOVE_REPLACED.to_hresult() {
            return FileOpError::UnableToRemoveReplaced {
                code: ERROR_UNABLE_TO_REMOVE_REPLACED.0,
            };
        }
        if hr == ERROR_UNABLE_TO_MOVE_REPLACEMENT.to_hresult() {
            return FileOpError::UnableToMoveReplacement {
                code: ERROR_UNABLE_TO_MOVE_REPLACEMENT.0,
            };
        }
        if hr == ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.to_hresult() {
            return FileOpError::UnableToMoveReplacement2 {
                code: ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.0,
            };
        }
        hresult_to_io_or_shell(hr)
    }

    pub(super) fn replace_file_atomic(
        target: &Path,
        staged: &Path,
        backup: Option<&Path>,
    ) -> Result<(), FileOpError> {
        let target_w = path_to_extended_wide_z(target)?;
        let staged_w = path_to_extended_wide_z(staged)?;
        let backup_w = match backup {
            Some(b) => Some(path_to_extended_wide_z(b)?),
            None => None,
        };

        ensure_not_directory(target)?;
        ensure_not_directory(staged)?;
        if let Some(b) = backup {
            ensure_not_directory(b)?;
        }

        let backup_ptr = backup_w
            .as_ref()
            .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));

        // SAFETY: `target_w`, `staged_w`, and `backup_w` (when `Some`) remain
        // alive and null-terminated UTF-16 for the duration of `ReplaceFileW`;
        // `REPLACE_FILE_FLAGS(0)` avoids the unsupported `REPLACEFILE_WRITE_THROUGH`
        // flag, and reserved parameters are `None`.
        unsafe {
            ReplaceFileW(
                PCWSTR(target_w.as_ptr()),
                PCWSTR(staged_w.as_ptr()),
                backup_ptr,
                REPLACE_FILE_FLAGS(0),
                None,
                None,
            )
        }
        .map_err(map_replace_error)
    }

    pub(super) fn move_new_atomic(
        target: &Path,
        staged: &Path,
        directory: bool,
    ) -> Result<(), FileOpError> {
        let target_w = path_to_extended_wide_z(target)?;
        let staged_w = path_to_extended_wide_z(staged)?;

        if !directory {
            ensure_not_directory(target)?;
            ensure_not_directory(staged)?;
        }

        // SAFETY: `staged_w` and `target_w` are null-terminated UTF-16 buffers
        // alive for the duration of `MoveFileExW`. Strictly omits
        // `MOVEFILE_REPLACE_EXISTING` so an existing `target` is never clobbered.
        unsafe {
            MoveFileExW(
                PCWSTR(staged_w.as_ptr()),
                PCWSTR(target_w.as_ptr()),
                MOVEFILE_WRITE_THROUGH,
            )
        }
        .map_err(|err| {
            let hr = err.code();
            if hr == ERROR_ALREADY_EXISTS.to_hresult() || hr == ERROR_FILE_EXISTS.to_hresult() {
                FileOpError::AlreadyExists
            } else {
                hresult_to_io_or_shell(hr)
            }
        })
    }

    fn path_to_shell_wide_z(path: &Path) -> Result<Vec<u16>, FileOpError> {
        if path.as_os_str().is_empty() {
            return Err(FileOpError::InvalidPath {
                reason: "path is empty",
            });
        }
        if !path.is_absolute() {
            return Err(FileOpError::InvalidPath {
                reason: "recycle bin path must be absolute",
            });
        }
        let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
        let mut norm = normalize_shell_parsing_wide(&raw)?;
        norm.push(0);
        Ok(norm)
    }

    pub(super) fn inspect_reparse_tag_for_path(path: &Path) -> Option<u32> {
        let mut wide_z = path_to_extended_wide_z(path).ok()?;
        // Remove trailing backslash(es) so `FindFirstFileW` matches the directory entry itself.
        let mut end = wide_z.len().saturating_sub(1);
        while end > 0 && wide_z[end - 1] == u16::from(b'\\') {
            end -= 1;
        }
        if end == 0 {
            return None;
        }
        wide_z.truncate(end);
        wide_z.push(0);
        inspect_reparse_tag_no_open(&wide_z)
    }

    fn inspect_reparse_tag_no_open(wide_z: &[u16]) -> Option<u32> {
        let mut data = WIN32_FIND_DATAW::default();
        // SAFETY: `wide_z` is null-terminated UTF-16 and `data` is a valid out-param.
        // `FindFirstFileW` inspects directory metadata without opening or hydrating the file.
        let handle = unsafe { FindFirstFileW(PCWSTR(wide_z.as_ptr()), &mut data) }.ok()?;
        let _guard = FindHandle(handle);
        Some(data.dwReserved0)
    }

    fn validate_recyclable_target(path: &Path, wide_z: &[u16]) -> Result<(), FileOpError> {
        // Reject mapped remote drives upfront.
        let root: [u16; 4] = [wide_z[0], wide_z[1], wide_z[2], 0];
        // SAFETY: `root` is a null-terminated `X:\` drive root string.
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_REMOTE {
            return Err(FileOpError::NotRecyclable {
                reason: "mapped network drive does not support the Windows Recycle Bin",
            });
        }

        // `symlink_metadata` inspects attributes without following links or
        // hydrating dehydrated cloud placeholders.
        let meta = fs::symlink_metadata(path)?;
        let attrs = meta.file_attributes();

        if crate::fs::is_cloud_or_offline_attr(attrs) {
            return Err(FileOpError::NotRecyclable {
                reason: "cloud placeholder or offline file cannot be recycled",
            });
        }
        if meta.is_dir() {
            return Err(FileOpError::NotRecyclable {
                reason: "directory cannot be recycled through single-file guard",
            });
        }
        if (attrs & crate::fs::FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            let Some(tag) = inspect_reparse_tag_no_open(wide_z) else {
                return Err(FileOpError::NotRecyclable {
                    reason: "unable to inspect reparse point tag safely",
                });
            };
            if crate::fs::is_symlink_or_junction(attrs, tag) {
                return Err(FileOpError::NotRecyclable {
                    reason: "symlink or junction cannot be recycled through single-file guard",
                });
            }
        }
        Ok(())
    }

    fn hresult_err(hr: HRESULT) -> FileOpError {
        FileOpError::Shell(hr.0 as u32)
    }

    fn execute_recycle_on_sta(
        com: StaComGuard,
        wide_paths: &[Vec<u16>],
    ) -> Result<(), FileOpError> {
        let com_op = ComFileOp::new_on_sta(com)?;
        let blocked_permanent = Arc::new(AtomicBool::new(false));
        let sink = RecycleOnlySinkObject::new_interface(Arc::clone(&blocked_permanent));

        // SAFETY: `com_op.op` and `sink` are live COM interfaces on this STA thread.
        let cookie = unsafe { com_op.op.Advise(&sink) }.map_err(|err| hresult_err(err.code()))?;
        let _advise_guard = AdviseGuard {
            op: &com_op.op,
            cookie,
        };

        // Explicitly require Recycle Bin semantics (`FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE`)
        // without `FOF_WANTNUKEWARNING` (no unowned modal permanent-delete prompts).
        let flags = FILEOPERATION_FLAGS(
            FOF_ALLOWUNDO.0
                | FOF_NOCONFIRMATION.0
                | FOF_NOERRORUI.0
                | FOF_SILENT.0
                | FOFX_RECYCLEONDELETE.0
                | FOFX_EARLYFAILURE.0,
        );
        // SAFETY: `com_op.op` is a live `IFileOperation` owned on this STA thread.
        unsafe { com_op.op.SetOperationFlags(flags) }.map_err(|err| hresult_err(err.code()))?;

        // Build all `IShellItem`s and queue deletions before executing `PerformOperations`.
        for wide in wide_paths {
            // SAFETY: `wide` is null-terminated UTF-16 for the duration of this call;
            // `pbc` is `None` (no bind context); `IShellItem` IID is valid.
            let item: IShellItem =
                unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
                    .map_err(|err| hresult_err(err.code()))?;
            // SAFETY: `com_op.op` and `item` are live COM interfaces on this STA thread;
            // `pfopsitem` is `None` (global sink handles `PreDeleteItem`).
            unsafe { com_op.op.DeleteItem(&item, None) }.map_err(|err| hresult_err(err.code()))?;
        }

        // SAFETY: `com_op.op` has valid queued items, flags, and sink on this STA thread.
        let perf_res = unsafe { com_op.op.PerformOperations() };
        if blocked_permanent.load(Ordering::Relaxed) {
            return Err(FileOpError::NotRecyclable {
                reason: "recycle bin unavailable or item would be permanently deleted",
            });
        }
        perf_res.map_err(|err| hresult_err(err.code()))?;

        // SAFETY: Queries whether any operation in the completed `PerformOperations` call aborted.
        let aborted = unsafe { com_op.op.GetAnyOperationsAborted() }
            .map_err(|err| hresult_err(err.code()))?;
        if aborted.as_bool() {
            return Err(FileOpError::Aborted);
        }

        Ok(())
    }

    #[cfg(test)]
    pub(super) fn create_file_operation_on_sta() -> Result<ComFileOp, FileOpError> {
        match StaComGuard::try_new_sta()? {
            StaInit::Ready(com) => ComFileOp::new_on_sta(com),
            StaInit::WrongApartment => Err(FileOpError::Shell(RPC_E_CHANGED_MODE.0 as u32)),
        }
    }

    pub(super) fn move_to_recycle_bin(paths: &[&Path]) -> Result<(), FileOpError> {
        if paths.is_empty() {
            return Ok(());
        }

        // Validate every path strictly before initializing COM or touching Shell.
        let mut wide_paths = Vec::with_capacity(paths.len());
        for path in paths {
            let wide = path_to_shell_wide_z(path)?;
            validate_recyclable_target(path, &wide)?;
            wide_paths.push(wide);
        }

        match StaComGuard::try_new_sta()? {
            StaInit::Ready(com) => execute_recycle_on_sta(com, &wide_paths),
            StaInit::WrongApartment => {
                // Current thread is already MTA; run `IFileOperation` on a dedicated STA thread.
                let join = thread::Builder::new()
                    .name("albumen-recycle-sta".to_owned())
                    .spawn(move || match StaComGuard::try_new_sta()? {
                        StaInit::Ready(com) => execute_recycle_on_sta(com, &wide_paths),
                        StaInit::WrongApartment => Err(FileOpError::NotRecyclable {
                            reason: "unable to initialize dedicated STA thread for Recycle Bin",
                        }),
                    })
                    .map_err(FileOpError::Io)?;
                join.join().map_err(|_| FileOpError::Aborted)?
            }
        }
    }
}

#[cfg(test)]
mod tests;
