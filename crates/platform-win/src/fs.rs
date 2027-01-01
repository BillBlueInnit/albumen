//! Safe Windows filesystem enumeration, cloud-attribute detection, non-recall
//! safe file opening, and volume identity resolution (ADR 0006, ADR 0007).

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// `FILE_ATTRIBUTE_OFFLINE` (`0x0000_1000`).
pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
/// `FILE_ATTRIBUTE_RECALL_ON_OPEN` (`0x0004_0000`).
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
/// `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` (`0x0040_0000`).
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
/// `FILE_ATTRIBUTE_REPARSE_POINT` (`0x0000_0400`).
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
/// `FILE_ATTRIBUTE_DIRECTORY` (`0x0000_0010`).
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;

/// NT reparse tag for NTFS mount points / directory junctions (`0xA000_0003`).
/// Defined locally to avoid pulling in the `Win32_System_SystemServices` feature.
pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// NT reparse tag for NTFS symbolic links (`0xA000_000C`).
/// Defined locally to avoid pulling in the `Win32_System_SystemServices` feature.
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// NT `IsReparseTagNameSurrogate` bit (bit 29, `0x2000_0000`).
///
/// Name-surrogate reparse points include NTFS symlinks (`0xA000_000C`),
/// directory junctions (`0xA000_0003`), WSL symlinks (`0xA000_001D`), and
/// global reparse links (`0xA000_0019`). Cloud Files tags (`0x9000_xxxx`)
/// have bit 29 cleared, so synced OneDrive folders are NOT skipped.
pub const IO_REPARSE_TAG_NAME_SURROGATE_BIT: u32 = 0x2000_0000;

/// 100-nanosecond intervals between `1601-01-01T00:00:00Z` and `1970-01-01T00:00:00Z`.
const WINDOWS_TO_UNIX_EPOCH_100NS: i128 = 116_444_736_000_000_000;

/// Metadata for a single directory entry returned by [`read_dir_fast`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    /// Entry filename (never `.` or `..`).
    pub name: OsString,
    /// Raw Win32 `dwFileAttributes` bitmask.
    pub attributes: u32,
    /// File size in bytes (`0` for directories).
    pub file_size: u64,
    /// Last-write time in nanoseconds since the Unix epoch, if representable in `i64`.
    pub mtime_ns: Option<i64>,
    /// Creation time in nanoseconds since the Unix epoch, if representable in `i64`.
    pub ctime_ns: Option<i64>,
    /// Reparse tag (`dwReserved0`) when `FILE_ATTRIBUTE_REPARSE_POINT` is set.
    pub reparse_tag: Option<u32>,
    /// `true` when `FILE_ATTRIBUTE_DIRECTORY` is set.
    pub is_dir: bool,
    /// Whether the Windows hidden attribute is set on this file or directory.
    pub is_hidden: bool,
    /// `true` when the entry represents a dehydrated cloud placeholder or offline
    /// file that must not be opened during background scanning (ADR 0007).
    pub is_cloud_placeholder: bool,
    /// `true` for name-surrogate reparse points (`IsReparseTagNameSurrogate`,
    /// covering symlinks, junctions, WSL symlinks, and global reparse links),
    /// and `false` for Cloud Files reparse points (`0x9000_xxxx`).
    pub is_symlink_or_junction: bool,
}

/// Stable volume identity across drive-letter changes and remounts (ADR 0007).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedVolume {
    /// Canonical key: `\\?\Volume{...}\` GUID for local/removable volumes when
    /// available, `serial:XXXXXXXX` fallback (for non-zero serials), or
    /// normalized lowercase UNC share root `\\server\share\` for network paths.
    pub volume_key: String,
    /// Current mount point root (e.g. `C:\` or `\\server\share\`).
    pub mount_point: String,
    /// Filesystem name reported by Windows (e.g. `NTFS`, `exFAT`), if available.
    pub fs_type: Option<String>,
    /// Volume serial number reported by `GetVolumeInformationW`, if available.
    pub serial: Option<u32>,
    /// `true` when resolved from a UNC network share path or `DRIVE_REMOTE`.
    pub is_network: bool,
}

/// Checks only the hidden bit. A visible folder with a custom icon can have the system bit alone.
pub const fn is_hidden_attr(attributes: u32) -> bool {
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
    attributes & FILE_ATTRIBUTE_HIDDEN != 0
}

/// Returns `true` when `attributes` indicates a dehydrated cloud placeholder or
/// offline file (`RECALL_ON_DATA_ACCESS`, `RECALL_ON_OPEN`, or `OFFLINE`).
///
/// `FILE_ATTRIBUTE_PINNED` and `FILE_ATTRIBUTE_UNPINNED` alone are intentionally
/// excluded because hydrated local OneDrive files carry those policy bits.
pub const fn is_cloud_or_offline_attr(attributes: u32) -> bool {
    (attributes
        & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_OFFLINE))
        != 0
}

/// Returns `true` when `attributes` has `FILE_ATTRIBUTE_REPARSE_POINT` set and
/// `reparse_tag` is a name-surrogate reparse point (`IsReparseTagNameSurrogate`,
/// bit 29 `0x2000_0000`).
///
/// Cloud Files reparse points (such as OneDrive `IO_REPARSE_TAG_CLOUD*`,
/// `0x9000_xxxx`) have bit 29 cleared and return `false`, so directory
/// traversal still visits synced cloud folders safely.
pub const fn is_symlink_or_junction(attributes: u32, reparse_tag: u32) -> bool {
    (attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        && (reparse_tag & IO_REPARSE_TAG_NAME_SURROGATE_BIT) != 0
}

/// Converts a Windows `FILETIME` (`dwHighDateTime`, `dwLowDateTime`) into signed
/// nanoseconds since the Unix epoch using checked arithmetic.
///
/// Returns `None` when the converted value overflows `i64` (before ~1677-09-21 or
/// after ~2262-04-11), including `FILETIME(0)` (year 1601).
pub fn filetime_to_unix_ns(high: u32, low: u32) -> Option<i64> {
    let ticks = (u64::from(high) << 32) | u64::from(low);
    let unix_100ns = i128::from(ticks).checked_sub(WINDOWS_TO_UNIX_EPOCH_100NS)?;
    let unix_ns = unix_100ns.checked_mul(100)?;
    i64::try_from(unix_ns).ok()
}

/// Converts a Windows path into an extended-length (`\\?\` or `\\?\UNC\`) path
/// string suitable for Win32 APIs beyond `MAX_PATH` (260 UTF-16 code units).
///
/// Operates directly on UTF-16 code units on Windows so unpaired surrogates are
/// preserved verbatim. Existing `\\?\` and `\\.\` device paths are returned
/// unchanged. Forward slashes and `.` / `..` components are normalized
/// lexically without opening the target path (preventing accidental cloud
/// placeholder hydration), and UNC `..` components are pinned at the
/// `\\server\share\` root so they cannot escape to another share or server.
#[cfg(windows)]
pub fn to_extended_length_path(path: &Path) -> OsString {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if let Some(ext) = try_extend_wide_path(&units) {
        return OsString::from_wide(&ext);
    }

    if let Ok(abs) = std::path::absolute(path) {
        let abs_units: Vec<u16> = abs.as_os_str().encode_wide().collect();
        if let Some(ext) = try_extend_wide_path(&abs_units) {
            return OsString::from_wide(&ext);
        }
        return abs.into_os_string();
    }

    let replaced = replace_slashes_u16(&units);
    OsString::from_wide(&replaced)
}

/// Non-Windows extended-length path normalization helper (pure lexical, UTF-8).
#[cfg(not(windows))]
pub fn to_extended_length_path(path: &Path) -> OsString {
    let units: Vec<u16> = path.to_string_lossy().encode_utf16().collect();
    if let Some(ext) = try_extend_wide_path(&units) {
        return OsString::from(String::from_utf16_lossy(&ext));
    }

    if let Ok(abs) = std::path::absolute(path) {
        let abs_units: Vec<u16> = abs.to_string_lossy().encode_utf16().collect();
        if let Some(ext) = try_extend_wide_path(&abs_units) {
            return OsString::from(String::from_utf16_lossy(&ext));
        }
        return abs.into_os_string();
    }

    let replaced = replace_slashes_u16(&units);
    OsString::from(String::from_utf16_lossy(&replaced))
}

/// Extracts `(normalized_volume_key, mount_point)` from a UNC path such as
/// `\\Server\Share\dir\file.jpg` or `\\?\UNC\Server\Share\dir`.
///
/// Rejects empty, `.`, or `..` server/share segments and returns `None` if `raw`
/// does not contain a valid server and share.
pub fn parse_unc_share(raw: &str) -> Option<(String, String)> {
    let units: Vec<u16> = raw.encode_utf16().collect();
    let (server, share, _rest) = split_unc_wide(&units)?;
    let server_s = String::from_utf16_lossy(server);
    let share_s = String::from_utf16_lossy(share);
    let mount_point = format!(r"\\{server_s}\{share_s}\");
    let volume_key = mount_point.to_ascii_lowercase();
    Some((volume_key, mount_point))
}

const BS: u16 = b'\\' as u16;
const SL: u16 = b'/' as u16;
const DOT: u16 = b'.' as u16;
const QMARK: u16 = b'?' as u16;
const COLON: u16 = b':' as u16;

fn replace_slashes_u16(units: &[u16]) -> Vec<u16> {
    units
        .iter()
        .map(|&u| if u == SL { BS } else { u })
        .collect()
}

fn is_device_prefix(units: &[u16]) -> bool {
    units.len() >= 4
        && units[0] == BS
        && units[1] == BS
        && (units[2] == QMARK || units[2] == DOT)
        && units[3] == BS
}

fn is_drive_absolute_u16(units: &[u16]) -> bool {
    units.len() >= 3
        && units[0] < 128
        && (units[0] as u8).is_ascii_alphabetic()
        && units[1] == COLON
        && units[2] == BS
}

fn is_ascii_eq_ignore_case_u16(slice: &[u16], ascii_upper: &[u8]) -> bool {
    if slice.len() != ascii_upper.len() {
        return false;
    }
    slice
        .iter()
        .zip(ascii_upper.iter())
        .all(|(&u, &b)| u < 128 && (u as u8).to_ascii_uppercase() == b)
}

fn try_extend_wide_path(units: &[u16]) -> Option<Vec<u16>> {
    if is_device_prefix(units) {
        return Some(units.to_vec());
    }

    let replaced = replace_slashes_u16(units);
    if replaced.starts_with(&[BS, BS]) {
        // Pin (server, share) before normalizing `..` so traversal cannot escape
        // to a sibling share or different SMB server.
        let (server, share, rest) = split_unc_wide(&replaced)?;
        let normalized_rest = normalize_rest_segments_u16(rest);
        let mut out =
            Vec::with_capacity(8 + server.len() + 1 + share.len() + 1 + normalized_rest.len());
        out.extend_from_slice(&[BS, BS, QMARK, BS, b'U' as u16, b'N' as u16, b'C' as u16, BS]);
        out.extend_from_slice(server);
        out.push(BS);
        out.extend_from_slice(share);
        if !normalized_rest.is_empty() {
            out.push(BS);
            out.extend_from_slice(&normalized_rest);
        } else {
            out.push(BS);
        }
        return Some(out);
    }

    if is_drive_absolute_u16(&replaced) {
        let normalized_rest = normalize_rest_segments_u16(&replaced[3..]);
        let mut out = Vec::with_capacity(4 + 3 + normalized_rest.len());
        out.extend_from_slice(&[BS, BS, QMARK, BS]);
        out.extend_from_slice(&replaced[..3]);
        out.extend_from_slice(&normalized_rest);
        return Some(out);
    }

    None
}

/// Splits a UNC path (`\\server\share\rest` or `\\?\UNC\server\share\rest`)
/// into `(server, share, rest)` slices. Rejects empty, `.`, or `..` server/share.
fn split_unc_wide(units: &[u16]) -> Option<(&[u16], &[u16], &[u16])> {
    let is_sep = |u: u16| u == BS || u == SL;
    if units.len() < 2 || !is_sep(units[0]) || !is_sep(units[1]) {
        return None;
    }

    let after_prefix = if units.len() >= 8
        && is_sep(units[0])
        && is_sep(units[1])
        && units[2] == QMARK
        && is_sep(units[3])
        && is_ascii_eq_ignore_case_u16(&units[4..7], b"UNC")
        && is_sep(units[7])
    {
        &units[8..]
    } else if units.len() >= 4 && (units[2] == QMARK || units[2] == DOT) && is_sep(units[3]) {
        return None;
    } else {
        &units[2..]
    };

    let mut idx = 0;
    while idx < after_prefix.len() && is_sep(after_prefix[idx]) {
        idx += 1;
    }
    let srv_start = idx;
    while idx < after_prefix.len() && !is_sep(after_prefix[idx]) {
        idx += 1;
    }
    let server = &after_prefix[srv_start..idx];
    if !is_valid_unc_component(server) {
        return None;
    }

    while idx < after_prefix.len() && is_sep(after_prefix[idx]) {
        idx += 1;
    }
    let share_start = idx;
    while idx < after_prefix.len() && !is_sep(after_prefix[idx]) {
        idx += 1;
    }
    let share = &after_prefix[share_start..idx];
    if !is_valid_unc_component(share) {
        return None;
    }

    let rest = if idx < after_prefix.len() {
        &after_prefix[idx + 1..]
    } else {
        &[]
    };
    Some((server, share, rest))
}

fn is_valid_unc_component(comp: &[u16]) -> bool {
    !comp.is_empty() && comp != [DOT] && comp != [DOT, DOT]
}

fn normalize_rest_segments_u16(rest: &[u16]) -> Vec<u16> {
    let mut stack: Vec<&[u16]> = Vec::new();
    for seg in rest.split(|&u| u == BS || u == SL) {
        if seg.is_empty() || seg == [DOT] {
            continue;
        }
        if seg == [DOT, DOT] {
            stack.pop();
        } else {
            stack.push(seg);
        }
    }
    let mut out = Vec::new();
    for (i, seg) in stack.iter().enumerate() {
        if i > 0 {
            out.push(BS);
        }
        out.extend_from_slice(seg);
    }
    out
}

/// Enumerates direct children of `dir` using `FindFirstFileExW` with
/// `FindExInfoBasic` and `FIND_FIRST_EX_LARGE_FETCH` without opening any files.
#[cfg(windows)]
pub fn read_dir_fast(dir: &Path) -> io::Result<Vec<DirEntryInfo>> {
    use std::ffi::c_void;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    use windows::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows::Win32::Storage::FileSystem::{
        FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch,
        FindFirstFileExW, FindNextFileW, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
        WIN32_FIND_DATAW,
    };
    use windows::core::PCWSTR;

    struct FindHandle(HANDLE);

    impl Drop for FindHandle {
        fn drop(&mut self) {
            if self.0 != INVALID_HANDLE_VALUE && !self.0.is_invalid() {
                // SAFETY: `self.0` is a valid search handle returned by
                // `FindFirstFileExW` and is closed exactly once on drop.
                let _ = unsafe { FindClose(self.0) };
            }
        }
    }

    let extended = to_extended_length_path(dir);
    let mut dir_wide: Vec<u16> = extended.encode_wide().collect();
    let mut pattern = dir_wide.clone();
    if pattern.last().copied() != Some(BS) {
        pattern.push(BS);
    }
    pattern.push(b'*' as u16);
    pattern.push(0);

    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is null-terminated UTF-16 for the duration of the call,
    // `data` is a valid initialized `WIN32_FIND_DATAW` matching `FindExInfoBasic`,
    // and `lpsearchfilter` is `None`.
    let first = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };

    let handle = match first {
        Ok(h) => FindHandle(h),
        Err(err) => {
            let code = err.code();
            if code == ERROR_NO_MORE_FILES.to_hresult() {
                return Ok(Vec::new());
            }
            if code == ERROR_FILE_NOT_FOUND.to_hresult() {
                // Confirm `dir` still exists, is a directory, and is not offline/unmounted
                // before reporting an empty listing (prevents false mass-deletion, SAFE-11).
                dir_wide.push(0);
                // SAFETY: `dir_wide` is null-terminated UTF-16 for the duration of the call.
                let attrs = unsafe { GetFileAttributesW(PCWSTR(dir_wide.as_ptr())) };
                if attrs != INVALID_FILE_ATTRIBUTES
                    && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
                    && !is_cloud_or_offline_attr(attrs)
                {
                    return Ok(Vec::new());
                }
            }
            return Err(win32_error_to_io(err));
        }
    };

    let mut entries = Vec::new();
    loop {
        let name_len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let name_slice = &data.cFileName[..name_len];
        let is_dot = name_slice == [DOT] || name_slice == [DOT, DOT];

        if !is_dot {
            let attrs = data.dwFileAttributes;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
            let file_size = if is_dir {
                0
            } else {
                (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow)
            };
            let reparse_tag = if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                Some(data.dwReserved0)
            } else {
                None
            };
            entries.push(DirEntryInfo {
                name: OsString::from_wide(name_slice),
                attributes: attrs,
                file_size,
                mtime_ns: filetime_to_unix_ns(
                    data.ftLastWriteTime.dwHighDateTime,
                    data.ftLastWriteTime.dwLowDateTime,
                ),
                ctime_ns: filetime_to_unix_ns(
                    data.ftCreationTime.dwHighDateTime,
                    data.ftCreationTime.dwLowDateTime,
                ),
                reparse_tag,
                is_dir,
                is_hidden: is_hidden_attr(attrs),
                is_cloud_placeholder: is_cloud_or_offline_attr(attrs),
                is_symlink_or_junction: is_symlink_or_junction(attrs, data.dwReserved0),
            });
        }

        // SAFETY: `handle.0` is an open search handle from `FindFirstFileExW`
        // and `data` is a valid mutable `WIN32_FIND_DATAW`.
        match unsafe { FindNextFileW(handle.0, &mut data) } {
            Ok(()) => {}
            Err(err) if err.code() == ERROR_NO_MORE_FILES.to_hresult() => break,
            Err(err) => return Err(win32_error_to_io(err)),
        }
    }

    Ok(entries)
}

/// Opens a local file read-only without hydrating cloud placeholders or
/// following name-surrogate reparse points (closes scan-to-open TOCTOU, SAFE-02).
///
/// Opens with `FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT`, then
/// inspects `FILE_ATTRIBUTE_TAG_INFO` on the **opened handle** via
/// `GetFileInformationByHandleEx` before returning `File`.
///
/// Returns:
/// - `io::ErrorKind::Unsupported` if the file is a dehydrated cloud placeholder
///   (`RECALL_ON_DATA_ACCESS | RECALL_ON_OPEN | OFFLINE`) or a directory.
/// - `io::ErrorKind::InvalidInput` if the file is a name-surrogate reparse point
///   (symlink / junction).
#[cfg(windows)]
pub fn open_local_readonly_no_recall(path: &Path) -> io::Result<File> {
    use std::ffi::c_void;
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo,
        GetFileInformationByHandleEx,
    };

    // Use `std::fs::OpenOptionsExt` (calls `CreateFileW` without pulling in the
    // `Win32_Security` feature in `windows 0.101.0`).
    let extended = to_extended_length_path(path);
    let file = OpenOptions::new()
        .read(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(extended)?;

    let handle = HANDLE(file.as_raw_handle());
    let mut tag_info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: `handle` is owned and kept alive by `file`; `tag_info` is a valid
    // mutable `FILE_ATTRIBUTE_TAG_INFO` matching `size_of`.
    unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileAttributeTagInfo,
            (&mut tag_info as *mut FILE_ATTRIBUTE_TAG_INFO).cast::<c_void>(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .map_err(win32_error_to_io)?;

    let attrs = tag_info.FileAttributes;
    if is_cloud_or_offline_attr(attrs) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "refusing to open dehydrated cloud placeholder or offline file",
        ));
    }
    if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "path is a directory",
        ));
    }
    if is_symlink_or_junction(attrs, tag_info.ReparseTag) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to follow symlink or junction reparse point",
        ));
    }

    Ok(file)
}

/// Resolves the stable volume identity (GUID, non-zero serial fallback, or
/// normalized UNC share) backing `path` without opening files inside the
/// directory (ADR 0007).
///
/// Routes local paths through [`to_extended_length_path`] so paths exceeding
/// `MAX_PATH` work cleanly.
///
/// Note on mapped network drives (`DRIVE_REMOTE`): `WNetGetConnectionW` lives
/// in `Win32_NetworkManagement_WNet`, which is not enabled in the workspace
/// `windows` feature set. For `DRIVE_REMOTE` paths where no GUID is available,
/// this function sets `is_network = true` and refuses to emit an ambiguous
/// `serial:00000000` fallback key.
#[cfg(windows)]
pub fn resolve_volume(path: &Path) -> io::Result<ResolvedVolume> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Foundation::{
        ERROR_BUFFER_OVERFLOW, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA,
    };
    use windows::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };
    use windows::core::PCWSTR;

    // `DRIVE_REMOTE` from `winbase.h` (`Win32_Storage_FileSystem` returns `u32`).
    const DRIVE_REMOTE: u32 = 4;

    let extended = to_extended_length_path(path);
    let ext_lossy = extended.to_string_lossy();
    if let Some((volume_key, mount_point)) = parse_unc_share(&ext_lossy) {
        let (serial, fs_type) = query_volume_info(&mount_point);
        return Ok(ResolvedVolume {
            volume_key,
            mount_point,
            fs_type,
            serial,
            is_network: true,
        });
    }

    let wide_input: Vec<u16> = extended.encode_wide().chain(Some(0)).collect();

    let mut buf_len = wide_input.len().saturating_add(16).max(260);
    let mut mount_point = loop {
        let mut buf = vec![0u16; buf_len];
        // SAFETY: `wide_input` is null-terminated UTF-16 and `buf` is a valid
        // writable UTF-16 buffer of length `buf.len()`.
        match unsafe { GetVolumePathNameW(PCWSTR(wide_input.as_ptr()), &mut buf) } {
            Ok(()) => {
                break wide_cstr_to_string(&buf);
            }
            Err(err)
                if (err.code() == ERROR_BUFFER_OVERFLOW.to_hresult()
                    || err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult()
                    || err.code() == ERROR_MORE_DATA.to_hresult())
                    && buf_len < 65_536 =>
            {
                buf_len *= 2;
            }
            Err(err) => return Err(win32_error_to_io(err)),
        }
    };

    if !mount_point.ends_with('\\') {
        mount_point.push('\\');
    }

    if let Some((volume_key, unc_mount)) = parse_unc_share(&mount_point) {
        let (serial, fs_type) = query_volume_info(&unc_mount);
        return Ok(ResolvedVolume {
            volume_key,
            mount_point: unc_mount,
            fs_type,
            serial,
            is_network: true,
        });
    }

    let wide_mount: Vec<u16> = OsStr::new(&mount_point)
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: `wide_mount` is null-terminated UTF-16 ending with `\`.
    let is_network = unsafe { GetDriveTypeW(PCWSTR(wide_mount.as_ptr())) } == DRIVE_REMOTE;

    let (serial, fs_type) = query_volume_info(&mount_point);

    let mut guid_buf = [0u16; 64];
    // SAFETY: `wide_mount` is null-terminated UTF-16 ending with `\` and
    // `guid_buf` is a valid writable buffer of 64 UTF-16 code units.
    let volume_key = match unsafe {
        GetVolumeNameForVolumeMountPointW(PCWSTR(wide_mount.as_ptr()), &mut guid_buf)
    } {
        Ok(()) => wide_cstr_to_string(&guid_buf),
        Err(err) => match serial {
            Some(s) if s != 0 && !is_network => format!("serial:{s:08X}"),
            Some(s) if s != 0 && is_network => {
                // Without `Win32_NetworkManagement_WNet::WNetGetConnectionW`, key
                // remote mapped drives distinctly from local serial keys.
                format!("remote-serial:{s:08X}")
            }
            _ => return Err(win32_error_to_io(err)),
        },
    };

    Ok(ResolvedVolume {
        volume_key,
        mount_point,
        fs_type,
        serial,
        is_network,
    })
}

#[cfg(windows)]
fn query_volume_info(mount_point: &str) -> (Option<u32>, Option<String>) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Storage::FileSystem::GetVolumeInformationW;
    use windows::core::PCWSTR;

    let wide_mount: Vec<u16> = OsStr::new(mount_point)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut serial: u32 = 0;
    let mut fs_name_buf = [0u16; 64];

    // SAFETY: `wide_mount` is null-terminated UTF-16; `serial` is a valid
    // writable `u32`; `fs_name_buf` is a valid writable UTF-16 slice.
    let res = unsafe {
        GetVolumeInformationW(
            PCWSTR(wide_mount.as_ptr()),
            None,
            Some(&mut serial),
            None,
            None,
            Some(&mut fs_name_buf),
        )
    };
    if res.is_ok() {
        let fs_name = wide_cstr_to_string(&fs_name_buf);
        let fs_type = if fs_name.is_empty() {
            None
        } else {
            Some(fs_name)
        };
        (Some(serial), fs_type)
    } else {
        (None, None)
    }
}

#[cfg(windows)]
fn wide_cstr_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(windows)]
fn win32_error_to_io(err: windows::core::Error) -> io::Error {
    let raw = err.code().0;
    // HRESULT_FROM_WIN32 embeds the Win32 error in the low 16 bits with facility 7.
    if (raw as u32 & 0xFFFF_0000) == 0x8007_0000 {
        io::Error::from_raw_os_error(raw & 0xFFFF)
    } else {
        io::Error::other(format!("Win32 error HRESULT 0x{:08X}", raw as u32))
    }
}

/// Non-Windows stub returning `ErrorKind::Unsupported`.
#[cfg(not(windows))]
pub fn read_dir_fast(_dir: &Path) -> io::Result<Vec<DirEntryInfo>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "read_dir_fast is only available on Windows",
    ))
}

/// Non-Windows stub returning `ErrorKind::Unsupported`.
#[cfg(not(windows))]
pub fn open_local_readonly_no_recall(_path: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "open_local_readonly_no_recall is only available on Windows",
    ))
}

/// Non-Windows stub returning `ErrorKind::Unsupported`.
#[cfg(not(windows))]
pub fn resolve_volume(_path: &Path) -> io::Result<ResolvedVolume> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "resolve_volume is only available on Windows",
    ))
}

/// Free space for this user on the drive that holds `dir`.
#[cfg(windows)]
pub fn available_bytes(dir: &Path) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::HSTRING;
    let mut available = 0u64;
    let dir = HSTRING::from(to_extended_length_path(dir).as_os_str());
    // SAFETY: The string ends with a zero and outlives the call, and the only output points
    // to a live `u64`.
    unsafe { GetDiskFreeSpaceExW(&dir, Some(&mut available), None, None) }.ok()?;
    Some(available)
}

#[cfg(windows)]
fn known_folder(
    id: &windows_core::GUID,
    flags: windows::Win32::UI::Shell::KNOWN_FOLDER_FLAG,
) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::SHGetKnownFolderPath;

    // SAFETY: the folder ID outlives the call and no access token means the current user.
    let raw = unsafe { SHGetKnownFolderPath(id, flags, None) }.ok()?;
    // SAFETY: on success the function returns a NUL-terminated string.
    let path = PathBuf::from(OsString::from_wide(unsafe { raw.as_wide() }));
    // SAFETY: the caller has to free the string with `CoTaskMemFree`, exactly once.
    unsafe { CoTaskMemFree(Some(raw.as_ptr().cast())) };
    Some(path)
}

/// The user's Pictures folder, wherever it was moved to.
#[cfg(windows)]
pub fn pictures_dir() -> Option<PathBuf> {
    use windows::Win32::UI::Shell::{FOLDERID_Pictures, KF_FLAG_DONT_VERIFY};

    known_folder(&FOLDERID_Pictures, KF_FLAG_DONT_VERIFY)
}

/// Check only the selected drive, without opening a UNC share or enumerating This PC.
#[cfg(windows)]
pub fn on_local_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::core::PCWSTR;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return false;
    };
    let wide = [u16::from(letter), 58, 92, 0];
    // SAFETY: the drive root is NUL-terminated and lives through GetDriveTypeW.
    matches!(unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) }, 2 | 3)
}

/// The current Documents location, including redirection to OneDrive or another drive.
/// Exclusion rules need only its path, even when the folder is offline.
#[cfg(windows)]
pub fn documents_folder() -> Option<PathBuf> {
    use windows::Win32::UI::Shell::{FOLDERID_Documents, KF_FLAG_DONT_VERIFY};

    known_folder(&FOLDERID_Documents, KF_FLAG_DONT_VERIFY)
}

/// Only Windows supplies this known folder.
#[cfg(not(windows))]
pub fn documents_folder() -> Option<PathBuf> {
    None
}

/// Always `None`: only Windows answers here.
#[cfg(not(windows))]
pub fn pictures_dir() -> Option<PathBuf> {
    None
}

/// Include mounted fixed and removable drives, deduplicating drive letters
/// by volume identity. Reject UNC, optical, RAM and disconnected roots.
#[cfg(windows)]
pub fn local_drives() -> Vec<PathBuf> {
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    use windows::core::PCWSTR;
    // SAFETY: GetLogicalDrives takes no arguments.
    let mask = unsafe { GetLogicalDrives() };
    let mut seen = std::collections::HashSet::new();
    let mut drives = Vec::new();
    for n in 0..26u8 {
        if mask & (1u32 << n) == 0 {
            continue;
        }
        let letter = b'A' + n;
        let wide = [u16::from(letter), 58, 92, 0];
        // SAFETY: a NUL-terminated drive root with a trailing separator.
        if !matches!(unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) }, 2 | 3) {
            continue;
        }
        let path = PathBuf::from(format!("{}:\\", char::from(letter)));
        if let Ok(v) = resolve_volume(&path)
            && !v.is_network
            && seen.insert(v.volume_key)
        {
            drives.push(path);
        }
    }
    drives
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_attribute_is_independent_of_system_and_directory_bits() {
        const HIDDEN: u32 = 0x2;
        const SYSTEM: u32 = 0x4;
        assert!(!is_hidden_attr(0));
        assert!(!is_hidden_attr(SYSTEM | FILE_ATTRIBUTE_DIRECTORY));
        assert!(is_hidden_attr(HIDDEN));
        assert!(is_hidden_attr(HIDDEN | SYSTEM | FILE_ATTRIBUTE_DIRECTORY));
    }

    #[cfg(not(windows))]
    #[test]
    fn documents_folder_is_unavailable_outside_windows() {
        assert!(documents_folder().is_none());
    }

    #[test]
    fn filetime_conversion_checked_math() {
        assert_eq!(filetime_to_unix_ns(0, 0), None);
        // 1970-01-01T00:00:00Z
        let epoch_ticks = WINDOWS_TO_UNIX_EPOCH_100NS as u64;
        assert_eq!(
            filetime_to_unix_ns((epoch_ticks >> 32) as u32, epoch_ticks as u32),
            Some(0)
        );
        // One second after Unix epoch = 10_000_000 ticks -> 1_000_000_000 ns
        let plus_one_sec = epoch_ticks + 10_000_000;
        assert_eq!(
            filetime_to_unix_ns((plus_one_sec >> 32) as u32, plus_one_sec as u32),
            Some(1_000_000_000)
        );
        // One second before Unix epoch -> negative ns
        let minus_one_sec = epoch_ticks - 10_000_000;
        assert_eq!(
            filetime_to_unix_ns((minus_one_sec >> 32) as u32, minus_one_sec as u32),
            Some(-1_000_000_000)
        );
        // Maximum FILETIME overflows i64 ns
        assert_eq!(filetime_to_unix_ns(u32::MAX, u32::MAX), None);
    }

    #[test]
    fn cloud_and_reparse_classification() {
        assert!(!is_cloud_or_offline_attr(0));
        assert!(is_cloud_or_offline_attr(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        ));
        assert!(is_cloud_or_offline_attr(FILE_ATTRIBUTE_RECALL_ON_OPEN));
        assert!(is_cloud_or_offline_attr(FILE_ATTRIBUTE_OFFLINE));
        // PINNED (0x0008_0000) / UNPINNED (0x0010_0000) alone are not dehydrated.
        assert!(!is_cloud_or_offline_attr(0x0008_0000 | 0x0010_0000));

        assert!(is_symlink_or_junction(
            FILE_ATTRIBUTE_REPARSE_POINT,
            IO_REPARSE_TAG_SYMLINK
        ));
        assert!(is_symlink_or_junction(
            FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY,
            IO_REPARSE_TAG_MOUNT_POINT
        ));
        // Other name-surrogate tags (WSL symlink 0xA000_001D, global reparse 0xA000_0019).
        assert!(is_symlink_or_junction(
            FILE_ATTRIBUTE_REPARSE_POINT,
            0xA000_001D
        ));
        assert!(is_symlink_or_junction(
            FILE_ATTRIBUTE_REPARSE_POINT,
            0xA000_0019
        ));
        // Cloud Files reparse tag (0x9000_xxxx) has bit 29 = 0 -> NOT treated as symlink.
        let io_reparse_tag_cloud: u32 = 0x9000_001A;
        assert_eq!(io_reparse_tag_cloud & IO_REPARSE_TAG_NAME_SURROGATE_BIT, 0);
        assert!(!is_symlink_or_junction(
            FILE_ATTRIBUTE_REPARSE_POINT,
            io_reparse_tag_cloud
        ));
        // Without REPARSE_POINT attribute, dwReserved0 is ignored.
        assert!(!is_symlink_or_junction(0, IO_REPARSE_TAG_SYMLINK));
    }

    #[test]
    fn extended_length_path_and_unc_traversal_pinning() {
        assert_eq!(
            to_extended_length_path(Path::new(r"C:\Photos\2026\..\img.jpg")),
            OsString::from(r"\\?\C:\Photos\img.jpg")
        );
        assert_eq!(
            to_extended_length_path(Path::new("C:/Photos/a/./b")),
            OsString::from(r"\\?\C:\Photos\a\b")
        );
        assert_eq!(
            to_extended_length_path(Path::new(r"\\NAS\Share\Album\..\pic.heic")),
            OsString::from(r"\\?\UNC\NAS\Share\pic.heic")
        );
        // SAFE-03: `..` must NEVER escape server or share!
        assert_eq!(
            to_extended_length_path(Path::new(r"\\NAS\Share\..\..\Evil\Share2\x.jpg")),
            OsString::from(r"\\?\UNC\NAS\Share\Evil\Share2\x.jpg")
        );
        assert_eq!(
            to_extended_length_path(Path::new(r"\\NAS\Share\..\Other\a.jpg")),
            OsString::from(r"\\?\UNC\NAS\Share\Other\a.jpg")
        );
        assert_eq!(
            to_extended_length_path(Path::new(r"\\NAS\Share\..\..")),
            OsString::from(r"\\?\UNC\NAS\Share\")
        );
        assert_eq!(
            to_extended_length_path(Path::new(r"\\?\C:\already\extended")),
            OsString::from(r"\\?\C:\already\extended")
        );

        assert_eq!(
            parse_unc_share(r"\\NAS\Photos\2026\a.jpg"),
            Some((r"\\nas\photos\".to_string(), r"\\NAS\Photos\".to_string()))
        );
        assert_eq!(
            parse_unc_share(r"\\?\UNC\Server\Share\sub"),
            Some((
                r"\\server\share\".to_string(),
                r"\\Server\Share\".to_string()
            ))
        );
        assert_eq!(parse_unc_share(r"\\?\C:\local"), None);
        assert_eq!(parse_unc_share(r"C:\local"), None);
        assert_eq!(parse_unc_share(r"\\onlyserver"), None);
        assert_eq!(parse_unc_share(r"\\.\pipe\x"), None);
        assert_eq!(parse_unc_share(r"\\..\share\x"), None);
        assert_eq!(parse_unc_share(r"\\server\..\x"), None);
    }

    #[cfg(windows)]
    mod win_tests {
        use std::fs::{self, File};
        use std::io::{Read, Write};
        use std::os::windows::ffi::OsStringExt;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        use super::*;

        static COUNTER: AtomicU64 = AtomicU64::new(0);

        struct TempDir(PathBuf);

        impl TempDir {
            fn new(prefix: &str) -> Self {
                let id = COUNTER.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "albumen-platform-win-{prefix}-{}-{id}",
                    std::process::id()
                ));
                let _ = fs::remove_dir_all(&path);
                fs::create_dir_all(&path).expect("create temp dir");
                Self(path)
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn extended_path_preserves_unpaired_utf16_surrogate() {
            use std::os::windows::ffi::OsStrExt;
            let units: Vec<u16> = r"C:\Photos\"
                .encode_utf16()
                .chain([0xD800u16])
                .chain(".jpg".encode_utf16())
                .collect();
            let raw = OsString::from_wide(&units);
            let ext = to_extended_length_path(Path::new(&raw));
            let ext_units: Vec<u16> = ext.encode_wide().collect();
            assert!(ext_units.contains(&0xD800u16));
        }

        #[test]
        fn read_dir_fast_marks_hidden_files_and_directories_only() {
            use windows::Win32::Storage::FileSystem::{
                FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, SetFileAttributesW,
            };
            use windows::core::HSTRING;

            let tmp = TempDir::new("hidden");
            for name in ["hidden-dir", "visible-dir", "custom-icon"] {
                fs::create_dir(tmp.0.join(name)).unwrap();
            }
            for name in ["hidden.jpg", "visible.jpg"] {
                File::create(tmp.0.join(name)).unwrap();
            }
            for (name, flags) in [
                ("hidden-dir", FILE_ATTRIBUTE_HIDDEN),
                ("hidden.jpg", FILE_ATTRIBUTE_HIDDEN),
                ("custom-icon", FILE_ATTRIBUTE_SYSTEM),
            ] {
                let path = HSTRING::from(tmp.0.join(name).as_os_str());
                // SAFETY: the NUL-terminated path names an entry in our temporary directory.
                unsafe { SetFileAttributesW(&path, flags) }.unwrap();
            }

            let entries = read_dir_fast(&tmp.0).unwrap();
            for (name, hidden) in [
                ("hidden-dir", true),
                ("hidden.jpg", true),
                ("visible-dir", false),
                ("visible.jpg", false),
                ("custom-icon", false),
            ] {
                let entry = entries.iter().find(|entry| entry.name == name).unwrap();
                assert_eq!(entry.is_hidden, hidden, "{name}");
            }
        }

        #[test]
        fn documents_folder_matches_the_current_personal_folder() {
            use std::os::windows::ffi::OsStrExt;
            use windows::Win32::UI::Shell::{
                CSIDL_FLAG_DONT_VERIFY, CSIDL_PERSONAL, SHGFP_TYPE_CURRENT, SHGetFolderPathW,
            };

            let path = documents_folder().expect("current Documents known folder");
            assert!(path.is_absolute());
            // Cross-check the legacy ID when the path fits its MAX_PATH buffer.
            let mut expected = [0u16; 260];
            let units = path.as_os_str().encode_wide();
            if units.clone().count() >= expected.len() {
                return;
            }
            // SAFETY: the buffer has MAX_PATH entries and no token means the current user.
            unsafe {
                SHGetFolderPathW(
                    None,
                    (CSIDL_PERSONAL | CSIDL_FLAG_DONT_VERIFY) as i32,
                    None,
                    SHGFP_TYPE_CURRENT.0 as u32,
                    &mut expected,
                )
            }
            .expect("read current personal folder");
            assert!(units.eq(expected.into_iter().take_while(|&c| c != 0)));
        }

        #[test]
        fn read_dir_fast_lists_files_and_dirs_and_rejects_missing() {
            let tmp = TempDir::new("readdir");
            let mut file = File::create(tmp.0.join("sample.jpg")).expect("create file");
            file.write_all(b"hello world").expect("write bytes");
            drop(file);
            fs::create_dir(tmp.0.join("nested")).expect("create subdir");

            let entries = read_dir_fast(&tmp.0).expect("read_dir_fast");
            assert_eq!(entries.len(), 2);

            let f = entries
                .iter()
                .find(|e| e.name == "sample.jpg")
                .expect("sample.jpg entry");
            assert!(!f.is_dir);
            assert_eq!(f.file_size, 11);
            assert!(f.mtime_ns.is_some());
            assert!(f.ctime_ns.is_some());
            assert!(!f.is_cloud_placeholder);
            assert!(!f.is_symlink_or_junction);

            let d = entries
                .iter()
                .find(|e| e.name == "nested")
                .expect("nested entry");
            assert!(d.is_dir);
            assert_eq!(d.file_size, 0);
            assert!(!d.is_symlink_or_junction);

            let empty = tmp.0.join("nested");
            assert!(read_dir_fast(&empty).expect("empty dir").is_empty());

            let missing = tmp.0.join("does-not-exist");
            assert!(read_dir_fast(&missing).is_err());
        }

        #[test]
        fn open_local_readonly_no_recall_reads_regular_file_and_rejects_dir() {
            let tmp = TempDir::new("norecall");
            let path = tmp.0.join("hello.bin");
            let mut out = File::create(&path).expect("create file");
            out.write_all(b"abc123").expect("write bytes");
            drop(out);

            let mut f = open_local_readonly_no_recall(&path).expect("open regular file");
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).expect("read");
            assert_eq!(buf, b"abc123");

            // Without `FILE_FLAG_BACKUP_SEMANTICS`, Win32 rejects opening a directory
            // with `ERROR_ACCESS_DENIED` (`PermissionDenied`) before handle inspection.
            let err = open_local_readonly_no_recall(&tmp.0).expect_err("reject dir");
            assert!(matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::IsADirectory
            ));
        }

        #[test]
        fn resolve_volume_on_temp_dir_and_long_path_returns_key() {
            let tmp = TempDir::new("volume");
            let vol = resolve_volume(&tmp.0).expect("resolve_volume");
            assert!(!vol.volume_key.is_empty());
            assert!(vol.mount_point.ends_with('\\'));
            assert!(!vol.is_network);

            let mut deep = tmp.0.clone();
            for i in 0..8 {
                deep.push(format!("segment_{i:02}_abcdefghijklmnopqrstuvwxyz"));
            }
            let long_vol = resolve_volume(&deep).expect("resolve_volume > MAX_PATH");
            assert_eq!(long_vol.volume_key, vol.volume_key);
        }
    }
}
