//! Reversible per-user (`HKCU`-only) Windows shell integration (ADR 0016, ADR 0022).
//!
//! Zero elevation and zero `HKLM` writes. All keys created under `HKCU` are
//! tracked so [`unregister_hkcu`] removes every entry cleanly.

use std::io;
use std::path::{Path, PathBuf};

/// Default image extensions registered when the user enables shell integration.
pub const DEFAULT_IMAGE_EXTENSIONS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".webp", ".gif", ".heic", ".heif", ".hif", ".avif", ".bmp",
];

/// Registry root for Albumen's `Capabilities` subkey under `HKCU`.
pub const CAPABILITIES_SUBKEY: &str = r"Software\Albumen\Capabilities";
/// Registry subkey for `RegisteredApplications` under `HKCU`.
pub const REGISTERED_APPS_SUBKEY: &str = r"Software\RegisteredApplications";
/// Registry value name under `RegisteredApplications`.
pub const REGISTERED_APP_NAME: &str = "Albumen";
/// Registry subkey for the application registration under `HKCU\Software\Classes`.
pub const APPLICATIONS_SUBKEY: &str = r"Software\Classes\Applications\albumen.exe";
/// ProgID prefix under `HKCU\Software\Classes`.
pub const PROGID_PREFIX: &str = "albumen.AssocFile.";

/// A single `REG_SZ` entry `(subkey, value_name, value_data)` under `HKCU`.
/// `value_name == ""` targets the key's `(Default)` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegStringEntry {
    pub subkey: String,
    pub value_name: String,
    pub data: String,
}

/// Pure representation of every `HKCU` write required for shell integration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRegPlan {
    pub entries: Vec<RegStringEntry>,
    pub registered_app_subkey: String,
    pub registered_app_name: String,
    pub registered_app_target: String,
}

/// Validates and normalizes a file extension to lowercase with a leading dot
/// (for example `"JPG"` -> `Some(".jpg")`). Rejects empty strings and non-ASCII
/// alphanumeric characters so extension names cannot inject registry paths.
pub fn normalize_extension(ext: &str) -> Option<String> {
    let trimmed = ext.trim().strip_prefix('.').unwrap_or(ext.trim());
    if trimmed.is_empty() || trimmed.len() > 16 {
        return None;
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(format!(".{}", trimmed.to_ascii_lowercase()))
}

/// Builds the exact `HKCU` registration entries for `exe_path` and `extensions`
/// without mutating the Windows registry.
pub fn build_registration_plan(exe_path: &Path, extensions: &[&str]) -> ShellRegPlan {
    let exe_str = exe_path.to_string_lossy();
    let open_cmd = format!("\"{exe_str}\" \"%1\"");
    let default_icon = format!("\"{exe_str}\",0");

    let mut entries = vec![
        RegStringEntry {
            subkey: CAPABILITIES_SUBKEY.to_string(),
            value_name: "ApplicationName".to_string(),
            data: "Albumen".to_string(),
        },
        RegStringEntry {
            subkey: CAPABILITIES_SUBKEY.to_string(),
            value_name: "ApplicationDescription".to_string(),
            data: "Fast, privacy-first photo viewer and library.".to_string(),
        },
        RegStringEntry {
            subkey: format!(r"{APPLICATIONS_SUBKEY}\shell\open\command"),
            value_name: String::new(),
            data: open_cmd.clone(),
        },
    ];

    let supported_types_key = format!(r"{APPLICATIONS_SUBKEY}\SupportedTypes");
    let file_assocs_key = format!(r"{CAPABILITIES_SUBKEY}\FileAssociations");

    for raw_ext in extensions {
        let Some(ext) = normalize_extension(raw_ext) else {
            continue;
        };
        let suffix = &ext[1..];
        let prog_id = format!("{PROGID_PREFIX}{suffix}");
        let prog_key = format!(r"Software\Classes\{prog_id}");

        entries.push(RegStringEntry {
            subkey: prog_key.clone(),
            value_name: String::new(),
            data: format!("{} Image (Albumen)", suffix.to_ascii_uppercase()),
        });
        entries.push(RegStringEntry {
            subkey: format!(r"{prog_key}\DefaultIcon"),
            value_name: String::new(),
            data: default_icon.clone(),
        });
        entries.push(RegStringEntry {
            subkey: format!(r"{prog_key}\shell\open\command"),
            value_name: String::new(),
            data: open_cmd.clone(),
        });
        entries.push(RegStringEntry {
            subkey: supported_types_key.clone(),
            value_name: ext.clone(),
            data: String::new(),
        });
        entries.push(RegStringEntry {
            subkey: file_assocs_key.clone(),
            value_name: ext,
            data: prog_id,
        });
    }

    ShellRegPlan {
        entries,
        registered_app_subkey: REGISTERED_APPS_SUBKEY.to_string(),
        registered_app_name: REGISTERED_APP_NAME.to_string(),
        registered_app_target: CAPABILITIES_SUBKEY.to_string(),
    }
}

/// Extracts the executable path from a registered open-command string such as
/// `"C:\Tools\Albumen\albumen.exe" "%1"`.
pub fn parse_open_command_exe(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let exe = rest[..end].trim();
        if exe.is_empty() {
            return None;
        }
        return Some(PathBuf::from(exe));
    }
    let first = trimmed.split_whitespace().next()?;
    if first.is_empty() {
        None
    } else {
        Some(PathBuf::from(first))
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use windows::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR,
    };
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegEnumKeyExW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW,
    };
    use windows::Win32::UI::Shell::{
        SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, ShellExecuteW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, PWSTR};

    use super::{
        APPLICATIONS_SUBKEY, CAPABILITIES_SUBKEY, PROGID_PREFIX, REGISTERED_APP_NAME,
        REGISTERED_APPS_SUBKEY, build_registration_plan, normalize_extension,
        parse_open_command_exe,
    };

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is a valid key handle returned by
                // `RegCreateKeyExW` or `RegOpenKeyExW` and closed exactly once.
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn to_wide_z(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    fn win32_err(err: WIN32_ERROR) -> io::Error {
        io::Error::from_raw_os_error(err.0 as i32)
    }

    fn reject_nul(s: &str, label: &str) -> io::Result<()> {
        if s.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{label} contains embedded NUL character"),
            ));
        }
        Ok(())
    }

    pub(super) fn set_hkcu_sz(subkey: &str, value_name: &str, data: &str) -> io::Result<()> {
        reject_nul(subkey, "registry subkey")?;
        reject_nul(value_name, "registry value name")?;
        reject_nul(data, "registry value data")?;

        let subkey_w = to_wide_z(subkey);
        let mut hkey = HKEY::default();
        // SAFETY: `subkey_w` is null-terminated UTF-16; `hkey` is a valid out-param.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(win32_err(status));
        }
        let guard = RegKeyGuard(hkey);

        let name_w = to_wide_z(value_name);
        let name_ptr = if value_name.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(name_w.as_ptr())
        };
        let data_w = to_wide_z(data);
        let bytes = to_le_bytes(&data_w);

        // SAFETY: `guard.0` is an open writable HKCU key, `name_ptr` is null or
        // null-terminated UTF-16, and `bytes` holds null-terminated UTF-16LE data.
        let set_status = unsafe { RegSetValueExW(guard.0, name_ptr, None, REG_SZ, Some(&bytes)) };
        if set_status != ERROR_SUCCESS {
            return Err(win32_err(set_status));
        }
        Ok(())
    }

    pub(super) fn query_hkcu_sz(subkey: &str, value_name: &str) -> Option<String> {
        let subkey_w = to_wide_z(subkey);
        let mut hkey = HKEY::default();
        // SAFETY: `subkey_w` is null-terminated UTF-16; `hkey` is a valid out-param.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                None,
                KEY_READ,
                &mut hkey,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let guard = RegKeyGuard(hkey);

        let name_w = to_wide_z(value_name);
        let name_ptr = if value_name.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(name_w.as_ptr())
        };

        let mut byte_len: u32 = 0;
        let mut value_type = windows::Win32::System::Registry::REG_VALUE_TYPE::default();
        // SAFETY: First call queries required buffer byte length only.
        let q1 = unsafe {
            RegQueryValueExW(
                guard.0,
                name_ptr,
                None,
                Some(&mut value_type),
                None,
                Some(&mut byte_len),
            )
        };
        if q1 != ERROR_SUCCESS || value_type != REG_SZ || byte_len == 0 || byte_len > 65_536 {
            return None;
        }

        let mut buf = vec![0u8; byte_len as usize];
        // SAFETY: `buf` is a valid writable byte buffer of length `byte_len`.
        let q2 = unsafe {
            RegQueryValueExW(
                guard.0,
                name_ptr,
                None,
                Some(&mut value_type),
                Some(buf.as_mut_ptr()),
                Some(&mut byte_len),
            )
        };
        if q2 != ERROR_SUCCESS || value_type != REG_SZ {
            return None;
        }

        let words: Vec<u16> = buf[..buf.len().min(byte_len as usize)]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|&w| w != 0)
            .collect();
        Some(String::from_utf16_lossy(&words))
    }

    pub(super) fn delete_hkcu_tree(subkey: &str) -> io::Result<()> {
        let subkey_w = to_wide_z(subkey);
        // SAFETY: `subkey_w` is null-terminated UTF-16 under `HKEY_CURRENT_USER`.
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr())) };
        if status == ERROR_SUCCESS
            || status == ERROR_FILE_NOT_FOUND
            || status == ERROR_PATH_NOT_FOUND
        {
            Ok(())
        } else {
            Err(win32_err(status))
        }
    }

    fn delete_hkcu_value(subkey: &str, value_name: &str) -> io::Result<()> {
        let subkey_w = to_wide_z(subkey);
        let mut hkey = HKEY::default();
        // SAFETY: `subkey_w` is null-terminated UTF-16.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                None,
                KEY_WRITE,
                &mut hkey,
            )
        };
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            return Ok(());
        }
        if status != ERROR_SUCCESS {
            return Err(win32_err(status));
        }
        let guard = RegKeyGuard(hkey);

        let name_w = to_wide_z(value_name);
        // SAFETY: `guard.0` is an open writable HKCU key and `name_w` is null-terminated UTF-16.
        let del = unsafe { RegDeleteValueW(guard.0, PCWSTR(name_w.as_ptr())) };
        if del == ERROR_SUCCESS || del == ERROR_FILE_NOT_FOUND || del == ERROR_PATH_NOT_FOUND {
            Ok(())
        } else {
            Err(win32_err(del))
        }
    }

    fn notify_assoc_changed() {
        // SAFETY: `SHCNE_ASSOCCHANGED` with `SHCNF_IDLIST` and null item pointers
        // is the documented notification after updating file association keys.
        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
        }
    }

    fn to_le_bytes(words: &[u16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(words.len() * 2);
        for &w in words {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub(super) fn register_hkcu(exe_path: &Path, extensions: &[&str]) -> io::Result<()> {
        let plan = build_registration_plan(exe_path, extensions);
        for entry in &plan.entries {
            set_hkcu_sz(&entry.subkey, &entry.value_name, &entry.data)?;
        }
        set_hkcu_sz(
            &plan.registered_app_subkey,
            &plan.registered_app_name,
            &plan.registered_app_target,
        )?;
        notify_assoc_changed();
        Ok(())
    }

    pub(super) fn list_hkcu_subkeys_with_prefix(
        parent_subkey: &str,
        prefix: &str,
    ) -> io::Result<Vec<String>> {
        reject_nul(parent_subkey, "registry parent subkey")?;
        let parent_w = to_wide_z(parent_subkey);
        let mut hkey = HKEY::default();
        // SAFETY: `parent_w` is null-terminated UTF-16; `hkey` is a valid out-param.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(parent_w.as_ptr()),
                None,
                KEY_READ,
                &mut hkey,
            )
        };
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            return Ok(Vec::new());
        }
        if status != ERROR_SUCCESS {
            return Err(win32_err(status));
        }
        let guard = RegKeyGuard(hkey);

        let prefix_lower = prefix.to_lowercase();
        let mut matched = Vec::new();
        let mut name_buf = vec![0u16; 256];
        let mut index = 0u32;
        loop {
            let mut name_len = name_buf.len() as u32;
            // SAFETY: `guard.0` is an open readable HKCU key; `name_buf` has capacity
            // `name_len` UTF-16 code units (including the trailing NUL).
            let res = unsafe {
                RegEnumKeyExW(
                    guard.0,
                    index,
                    Some(PWSTR(name_buf.as_mut_ptr())),
                    &mut name_len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if res == ERROR_NO_MORE_ITEMS {
                break;
            }
            if res != ERROR_SUCCESS {
                return Err(win32_err(res));
            }
            let len = (name_len as usize).min(name_buf.len());
            let name = String::from_utf16_lossy(&name_buf[..len]);
            if name.to_lowercase().starts_with(&prefix_lower) {
                matched.push(name);
            }
            index += 1;
        }
        Ok(matched)
    }

    pub(super) fn unregister_hkcu(extensions: &[&str]) -> io::Result<()> {
        delete_hkcu_value(REGISTERED_APPS_SUBKEY, REGISTERED_APP_NAME)?;
        delete_hkcu_tree(r"Software\Albumen")?;
        delete_hkcu_tree(APPLICATIONS_SUBKEY)?;
        for name in list_hkcu_subkeys_with_prefix(r"Software\Classes", PROGID_PREFIX)? {
            let prog_key = format!(r"Software\Classes\{name}");
            delete_hkcu_tree(&prog_key)?;
        }
        for raw_ext in extensions {
            if let Some(ext) = normalize_extension(raw_ext) {
                let suffix = &ext[1..];
                let prog_key = format!(r"Software\Classes\{PROGID_PREFIX}{suffix}");
                delete_hkcu_tree(&prog_key)?;
            }
        }
        let _ = CAPABILITIES_SUBKEY;
        notify_assoc_changed();
        Ok(())
    }

    pub(super) fn check_stale_registration(exe_path: &Path) -> Option<PathBuf> {
        let cmd = query_hkcu_sz(&format!(r"{APPLICATIONS_SUBKEY}\shell\open\command"), "")?;
        let registered = parse_open_command_exe(&cmd)?;
        let reg_norm = registered.to_string_lossy().to_lowercase();
        let cur_norm = exe_path.to_string_lossy().to_lowercase();
        if reg_norm != cur_norm {
            Some(registered)
        } else {
            None
        }
    }

    /// Hands `target` to the app that is registered for it.
    pub(super) fn open(target: &str) -> io::Result<()> {
        let op = to_wide_z("open");
        let target = to_wide_z(target);
        // SAFETY: `op` and `target` are null-terminated UTF-16 strings; `ShellExecuteW`
        // returns an `HINSTANCE` > 32 on success.
        let res = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(op.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if (res.0 as isize) > 32 {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "ShellExecuteW failed (code {})",
                res.0 as isize
            )))
        }
    }
}

/// Registers Albumen file associations strictly under `HKCU` (no elevation) and
/// notifies Explorer via `SHChangeNotify(SHCNE_ASSOCCHANGED)`.
#[cfg(windows)]
pub fn register_hkcu(exe_path: &Path, extensions: &[&str]) -> io::Result<()> {
    win::register_hkcu(exe_path, extensions)
}

/// Removes all Albumen `HKCU` shell-integration keys created by [`register_hkcu`].
#[cfg(windows)]
pub fn unregister_hkcu(extensions: &[&str]) -> io::Result<()> {
    win::unregister_hkcu(extensions)
}

/// Returns `Some(registered_exe)` if `HKCU` currently points to a different
/// executable path than `exe_path`, or `None` if unregistered or matching.
#[cfg(windows)]
pub fn check_stale_registration(exe_path: &Path) -> Option<PathBuf> {
    win::check_stale_registration(exe_path)
}

/// Opens Windows Default Apps settings (`ms-settings:defaultapps`).
#[cfg(windows)]
pub fn open_default_apps_settings() -> io::Result<()> {
    win::open("ms-settings:defaultapps")
}

/// Opens a page in the browser. The caller makes sure that `url` is one.
#[cfg(windows)]
pub fn open_url(url: &str) -> io::Result<()> {
    win::open(url)
}

/// Non-Windows stub returning `ErrorKind::Unsupported`.
#[cfg(not(windows))]
pub fn register_hkcu(_exe_path: &Path, _extensions: &[&str]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "HKCU registration is only available on Windows",
    ))
}

/// Non-Windows stub returning `ErrorKind::Unsupported`.
#[cfg(not(windows))]
pub fn unregister_hkcu(_extensions: &[&str]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "HKCU unregistration is only available on Windows",
    ))
}

/// Non-Windows stub returning `None`.
#[cfg(not(windows))]
pub fn check_stale_registration(_exe_path: &Path) -> Option<PathBuf> {
    None
}

/// Non-Windows stub returning `ErrorKind::Unsupported`.
#[cfg(not(windows))]
pub fn open_default_apps_settings() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Default Apps settings launch is only available on Windows",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_extension_filters_invalid_inputs() {
        assert_eq!(normalize_extension("JPG"), Some(".jpg".into()));
        assert_eq!(normalize_extension(".HeIc "), Some(".heic".into()));
        assert_eq!(normalize_extension(""), None);
        assert_eq!(normalize_extension("."), None);
        assert_eq!(normalize_extension(r"..\jpg"), None);
        assert_eq!(normalize_extension("a/b"), None);
    }

    #[test]
    fn build_registration_plan_targets_hkcu_only() {
        let exe = Path::new(r"C:\Tools\Albumen\albumen.exe");
        let plan = build_registration_plan(exe, &[".JPG", "png", "../bad"]);
        assert_eq!(plan.registered_app_subkey, REGISTERED_APPS_SUBKEY);
        assert_eq!(plan.registered_app_name, REGISTERED_APP_NAME);
        assert_eq!(plan.registered_app_target, CAPABILITIES_SUBKEY);

        assert!(
            plan.entries
                .iter()
                .all(|e| !e.subkey.contains("HKEY_LOCAL_MACHINE") && !e.subkey.contains("HKLM"))
        );
        assert!(plan.entries.iter().any(|e| {
            e.subkey == r"Software\Classes\albumen.AssocFile.jpg\shell\open\command"
                && e.data == r#""C:\Tools\Albumen\albumen.exe" "%1""#
        }));
        assert!(plan.entries.iter().any(|e| {
            e.subkey == r"Software\Albumen\Capabilities\FileAssociations"
                && e.value_name == ".png"
                && e.data == "albumen.AssocFile.png"
        }));
        assert!(!plan.entries.iter().any(|e| e.value_name.contains("bad")));
    }

    #[test]
    fn parse_open_command_exe_handles_quoted_and_unquoted() {
        assert_eq!(
            parse_open_command_exe(r#""C:\Program Files\Albumen\albumen.exe" "%1""#),
            Some(PathBuf::from(r"C:\Program Files\Albumen\albumen.exe"))
        );
        assert_eq!(
            parse_open_command_exe(r"C:\Albumen\albumen.exe %1"),
            Some(PathBuf::from(r"C:\Albumen\albumen.exe"))
        );
        assert_eq!(parse_open_command_exe(""), None);
    }

    #[cfg(windows)]
    #[test]
    fn hkcu_round_trip_in_isolated_temp_subkey() {
        let subkey = format!(r"Software\AlbumenTest-{}", std::process::id());
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = win::delete_hkcu_tree(&self.0);
            }
        }
        let _cleanup = Cleanup(subkey.clone());

        let expected = r#""C:\Albumen\albumen.exe" "%1""#;
        win::set_hkcu_sz(&subkey, "Command", expected).expect("write test reg value");
        assert!(win::set_hkcu_sz(&subkey, "Bad", "a\0b").is_err());
        assert!(win::set_hkcu_sz(&format!("{subkey}\\a\0b"), "Bad", "ok").is_err());
        assert!(win::set_hkcu_sz(&subkey, "a\0b", "ok").is_err());

        let actual = win::query_hkcu_sz(&subkey, "Command");
        assert_eq!(actual.as_deref(), Some(expected));

        win::set_hkcu_sz(&format!(r"{subkey}\{PROGID_PREFIX}jpg"), "", "jpg")
            .expect("write progid child");
        win::set_hkcu_sz(&format!(r"{subkey}\Other.Key"), "", "other").expect("write other child");
        let matched =
            win::list_hkcu_subkeys_with_prefix(&subkey, PROGID_PREFIX).expect("enumerate subkeys");
        assert_eq!(matched, vec![format!("{PROGID_PREFIX}jpg")]);

        win::delete_hkcu_tree(&subkey).expect("delete test reg tree");
        assert_eq!(win::query_hkcu_sz(&subkey, "Command"), None);
    }
}
