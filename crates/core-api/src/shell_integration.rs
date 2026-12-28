//! Safe cross-platform facade over reversible `HKCU` shell integration (ADR 0016).
#![forbid(unsafe_code)]

use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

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
    /// Platform does not support Windows `HKCU` shell integration.
    #[error("system shell integration is only available on Windows")]
    UnsupportedPlatform,
    /// Underlying OS error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Return a selected directory, or None if the dialog was dismissed.
pub fn pick_library_folder(owner: isize) -> Result<Option<PathBuf>, ShellIntegrationError> {
    #[cfg(windows)]
    {
        albumen_platform_win::file_ops::pick_library_folder(owner)
            .map_err(|_| io::Error::other("folder dialog unavailable").into())
    }
    #[cfg(not(windows))]
    {
        let _ = owner;
        Err(ShellIntegrationError::UnsupportedPlatform)
    }
}

/// Current shell integration status reported to Settings UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellIntegrationStatus {
    pub supported: bool,
    pub portable_warning: bool,
    pub stale_registered_exe: Option<PathBuf>,
}

/// Queries whether shell integration is supported and whether an existing
/// registration points to a moved executable.
pub fn query_status(exe_path: &Path, is_portable: bool) -> ShellIntegrationStatus {
    ShellIntegrationStatus {
        supported: cfg!(windows),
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

    #[cfg(not(windows))]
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

    #[cfg(not(windows))]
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

    #[cfg(not(windows))]
    {
        let _ = exe_path;
        None
    }
}

/// Launches Windows Default Apps settings (`ms-settings:defaultapps`).
pub fn open_default_apps_settings() -> Result<(), ShellIntegrationError> {
    #[cfg(windows)]
    {
        albumen_platform_win::shell_reg::open_default_apps_settings()?;
        Ok(())
    }

    #[cfg(not(windows))]
    {
        Err(ShellIntegrationError::UnsupportedPlatform)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
