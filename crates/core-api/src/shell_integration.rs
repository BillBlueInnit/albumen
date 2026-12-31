//! Reversible per-user desktop integration: `HKCU` keys on Windows, a desktop entry
//! and `mimeapps.list` on Linux (ADR 0016, ADR 0024).
#![forbid(unsafe_code)]

use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Wayland `app_id`. It has to match the installed desktop entry.
#[cfg(target_os = "linux")]
pub use albumen_platform_linux::APP_ID;

/// Enables terminal output for a Windows GUI launch with command-line options.
/// Call before parsing arguments so errors and help can also reach the terminal.
/// Preserves redirected streams. Other platforms already inherit the terminal.
pub fn attach_parent_console() {
    #[cfg(windows)]
    albumen_platform_win::attach_parent_console();
}

/// Default image extensions registered for *Open With* / Default Apps.
pub const DEFAULT_IMAGE_EXTENSIONS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".webp", ".gif", ".heic", ".heif", ".hif", ".avif", ".bmp",
];

/// Errors produced by shell-integration management.
#[derive(Debug, Error)]
pub enum ShellIntegrationError {
    /// Refused to write `HKCU` keys while running in portable mode without override.
    #[error("shell integration is disabled by default in portable mode")]
    PortableModeBlocked,
    /// No desktop integration exists for this platform.
    #[error("desktop integration is not available on this platform")]
    UnsupportedPlatform,
    /// Underlying OS error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Whether [`pick_library_folder`] must run on the UI thread. The Linux dialog blocks
/// without a message loop, so there it belongs on a background thread.
pub const FOLDER_DIALOG_NEEDS_UI_THREAD: bool = !cfg!(target_os = "linux");

#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
fn normalize_picked_folder_with(
    picked: PathBuf,
    resolve: impl FnOnce(&Path) -> io::Result<PathBuf>,
) -> io::Result<PathBuf> {
    let input = albumen_scan::strip_verbatim_prefix(picked);
    let canonical = resolve(&input)?;
    Ok(albumen_scan::strip_verbatim_prefix(canonical))
}

#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
fn normalize_picked_folder(picked: PathBuf) -> io::Result<PathBuf> {
    normalize_picked_folder_with(picked, albumen_scan::resolve_user_root)
}

/// Return a selected directory, or None if the dialog was dismissed.
pub fn pick_library_folder(owner: isize) -> Result<Option<PathBuf>, ShellIntegrationError> {
    #[cfg(windows)]
    let picked = albumen_platform_win::file_ops::pick_library_folder(owner)
        .map_err(|_| io::Error::other("folder dialog unavailable"))?;
    #[cfg(target_os = "linux")]
    let picked = {
        let _ = owner;
        albumen_platform_linux::portal::pick_folder("Albumen")
            .map_err(|_| io::Error::other("folder dialog unavailable"))?
    };
    #[cfg(target_os = "macos")]
    let picked = {
        let _ = owner;
        albumen_platform_mac::dialog::pick_folder()?
    };

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        Ok(picked.map(normalize_picked_folder).transpose()?)
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = owner;
        Err(ShellIntegrationError::UnsupportedPlatform)
    }
}

/// Current shell integration status reported to Settings UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellIntegrationStatus {
    pub supported: bool,
    /// The app was installed by a package that takes care of this.
    pub from_package: bool,
    pub portable_warning: bool,
    pub stale_registered_exe: Option<PathBuf>,
}

/// Queries whether shell integration is supported and whether an existing
/// registration points to a moved executable.
pub fn query_status(exe_path: &Path, is_portable: bool) -> ShellIntegrationStatus {
    ShellIntegrationStatus {
        supported: cfg!(any(windows, target_os = "linux")),
        #[cfg(target_os = "linux")]
        from_package: albumen_platform_linux::desktop::is_from_package(exe_path),
        #[cfg(not(target_os = "linux"))]
        from_package: false,
        portable_warning: is_portable,
        stale_registered_exe: check_stale_registration(exe_path),
    }
}

/// Registers per-user file associations (`HKCU`-only).
///
/// In portable mode (`is_portable == true`), returns
/// [`ShellIntegrationError::PortableModeBlocked`] unless `allow_in_portable` is `true`.
pub fn register_shell_integration(
    exe_path: &Path,
    is_portable: bool,
    allow_in_portable: bool,
    extensions: &[&str],
) -> Result<(), ShellIntegrationError> {
    if is_portable && !allow_in_portable {
        return Err(ShellIntegrationError::PortableModeBlocked);
    }

    #[cfg(windows)]
    {
        albumen_platform_win::shell_reg::register_hkcu(exe_path, extensions)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        let _ = extensions;
        Ok(albumen_platform_linux::desktop::register(exe_path)?)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (exe_path, extensions);
        Err(ShellIntegrationError::UnsupportedPlatform)
    }
}

/// Removes all Albumen `HKCU` shell-integration keys cleanly.
pub fn unregister_shell_integration(extensions: &[&str]) -> Result<(), ShellIntegrationError> {
    #[cfg(windows)]
    {
        albumen_platform_win::shell_reg::unregister_hkcu(extensions)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        let _ = extensions;
        Ok(albumen_platform_linux::desktop::unregister()?)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = extensions;
        Err(ShellIntegrationError::UnsupportedPlatform)
    }
}

/// Returns `Some(old_exe)` if `HKCU` points to a different executable than `exe_path`.
pub fn check_stale_registration(exe_path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        albumen_platform_win::shell_reg::check_stale_registration(exe_path)
    }

    #[cfg(target_os = "linux")]
    {
        albumen_platform_linux::desktop::stale_registration(exe_path)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = exe_path;
        None
    }
}

/// Lets the user make Albumen the default viewer. Windows only allows that in its own
/// settings page, which this opens. Linux changes the user's defaults directly.
pub fn open_default_apps_settings() -> Result<(), ShellIntegrationError> {
    #[cfg(windows)]
    {
        albumen_platform_win::shell_reg::open_default_apps_settings()?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        Ok(albumen_platform_linux::desktop::make_default()?)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err(ShellIntegrationError::UnsupportedPlatform)
    }
}

/// Calls `handler` with files that are opened from the Finder, now and later. Call this once
/// on the main thread, when the window exists but events are not handled yet.
#[cfg(target_os = "macos")]
pub fn on_open_files(handler: impl Fn(Vec<PathBuf>) + Send + Sync + 'static) -> bool {
    albumen_platform_mac::open_files::on_open(handler)
}

/// Shows a folder in the system's file manager.
pub fn open_folder(dir: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        std::process::Command::new(explorer()?)
            .arg(dir)
            .spawn()
            .map(|_| ())
    }

    #[cfg(target_os = "linux")]
    {
        albumen_platform_linux::desktop::open_folder(dir)
    }

    #[cfg(target_os = "macos")]
    {
        albumen_platform_mac::finder::open_folder(dir)
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = dir;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Shows a file in the file manager. Blocks until the file manager has answered.
pub fn show_in_folder(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer reads this argument in its own way, which the usual quoting breaks.
        // A Windows path cannot contain a quotation mark.
        std::process::Command::new(explorer()?)
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map(|_| ())
    }

    #[cfg(target_os = "linux")]
    {
        // Not every desktop has a file manager that can select a file.
        albumen_platform_linux::portal::show_in_folder(path)
            .or_else(|_| open_folder(path.parent().ok_or(io::ErrorKind::InvalidInput)?))
    }

    #[cfg(target_os = "macos")]
    {
        albumen_platform_mac::finder::show_in_folder(path)
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Opens a page in the browser. Only takes `https` addresses, because anything else would
/// let a text start a program.
pub fn open_url(url: &str) -> io::Result<()> {
    if !is_web_address(url) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(windows)]
    {
        albumen_platform_win::shell_reg::open_url(url)
    }

    #[cfg(target_os = "linux")]
    {
        albumen_platform_linux::portal::open_url(url).map_err(io::Error::other)
    }

    #[cfg(target_os = "macos")]
    {
        albumen_platform_mac::finder::open_url(url)
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn is_web_address(url: &str) -> bool {
    let host = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next());
    host.is_some_and(|host| {
        !host.is_empty()
            && host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    }) && url
        .bytes()
        .all(|byte| byte.is_ascii_graphic() && byte != b'"')
}

/// Opens a file with another app, which the user chooses where the system lets them.
pub fn open_with_another_app(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        std::process::Command::new(explorer()?)
            .arg(path)
            .spawn()
            .map(|_| ())
    }

    #[cfg(target_os = "linux")]
    {
        albumen_platform_linux::portal::open_with_chooser(path).map_err(io::Error::other)
    }

    #[cfg(target_os = "macos")]
    {
        let is_video = crate::viewer::is_video(path);
        albumen_platform_mac::finder::open_with_system_app(path, is_video)
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(windows)]
fn explorer() -> io::Result<PathBuf> {
    std::env::var_os("SystemRoot")
        .map(|root| Path::new(&root).join("explorer.exe"))
        .filter(|exe| exe.is_absolute() && exe.is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "explorer.exe"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_addresses_are_opened() {
        assert!(is_web_address(crate::REPOSITORY));
        for other in [
            "http://example.org",
            "https://",
            "https:///x",
            "https://user@example.org",
            "https://example.org/a b",
            "https://example.org/\"&calc",
            "file:///etc/passwd",
            "ms-settings:defaultapps",
            "C:\\Windows\\System32\\calc.exe",
            "",
        ] {
            assert!(!is_web_address(other), "{other}");
            assert!(open_url(other).is_err());
        }
    }

    #[test]
    fn portable_mode_blocks_registration_without_override() {
        let err = register_shell_integration(
            Path::new(r"C:\USB\Albumen\albumen.exe"),
            true,
            false,
            DEFAULT_IMAGE_EXTENSIONS,
        )
        .expect_err("must block portable registration");
        assert!(matches!(err, ShellIntegrationError::PortableModeBlocked));
    }

    #[test]
    fn normalize_picked_folder_strips_verbatim_prefixes_and_preserves_device_paths() {
        let mut seen = None;
        let drive = normalize_picked_folder_with(PathBuf::from(r"\\?\C:\Link\Photos"), |p| {
            seen = Some(p.to_path_buf());
            Ok(PathBuf::from(r"\\?\C:\Real\Photos"))
        })
        .expect("drive path");
        assert_eq!(seen, Some(PathBuf::from(r"C:\Link\Photos")));
        assert_eq!(drive, PathBuf::from(r"C:\Real\Photos"));

        let mut seen_unc = None;
        let unc =
            normalize_picked_folder_with(PathBuf::from(r"\\?\UNC\nas\share\link\Photos"), |p| {
                seen_unc = Some(p.to_path_buf());
                Ok(PathBuf::from(r"\\?\unc\nas\share\real\Photos"))
            })
            .expect("unc path");
        assert_eq!(seen_unc, Some(PathBuf::from(r"\\nas\share\link\Photos")));
        assert_eq!(unc, PathBuf::from(r"\\nas\share\real\Photos"));

        let volume = PathBuf::from(r"\\?\Volume{12345678-1234-1234-1234-1234567890ab}\Photos");
        let volume_out =
            normalize_picked_folder_with(volume.clone(), |p| Ok(p.to_path_buf())).expect("volume");
        assert_eq!(volume_out, volume);

        let device = PathBuf::from(r"\\.\pipe\albumen");
        let device_out =
            normalize_picked_folder_with(device.clone(), |p| Ok(p.to_path_buf())).expect("device");
        assert_eq!(device_out, device);
    }

    #[cfg(unix)]
    #[test]
    fn normalize_picked_folder_resolves_symlinks_and_rejects_files() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
        std::fs::create_dir(&real).expect("create real dir");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");
        let file = real.join("photo.jpg");
        std::fs::File::create(&file).expect("create file");

        let resolved = normalize_picked_folder(link).expect("resolve symlinked folder");
        assert_eq!(resolved, std::fs::canonicalize(&real).expect("canonical"));
        assert!(normalize_picked_folder(file).is_err());
    }
}
