//! Thin UI state controller for `ui/diagnostics-panel.slint` (ADR 0020).
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

#[cfg(test)]
use albumen_core_api::diag_bundle::export_diagnostic_zip;
use albumen_core_api::diag_bundle::{DiagBundleOptions, DiagBundleReport};

/// Default archive filename suggested when exporting diagnostics.
pub(crate) const DEFAULT_EXPORT_ZIP_NAME: &str = "albumen-diagnostics.zip";

/// Plain UI snapshot backing `DiagnosticsPanel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticsPanelState {
    pub include_minidump: bool,
    pub exporting: bool,
    pub status_message: String,
    pub status_is_error: bool,
    pub last_export_name: Option<String>,
}

impl Default for DiagnosticsPanelState {
    fn default() -> Self {
        Self {
            include_minidump: true,
            exporting: false,
            status_message: String::new(),
            status_is_error: false,
            last_export_name: None,
        }
    }
}

/// Coordinates redacted diagnostic zip export without exposing raw user paths in status text.
#[derive(Debug, Clone)]
pub(crate) struct DiagnosticsController {
    logs_dir: PathBuf,
    crashes_dir: PathBuf,
    config_path: Option<PathBuf>,
    renderer: String,
    state: DiagnosticsPanelState,
}

impl DiagnosticsController {
    /// Creates a controller bound to the app's logs, crashes, and optional config paths.
    pub(crate) fn new(
        logs_dir: impl Into<PathBuf>,
        crashes_dir: impl Into<PathBuf>,
        config_path: Option<PathBuf>,
        renderer: impl Into<String>,
    ) -> Self {
        Self {
            logs_dir: logs_dir.into(),
            crashes_dir: crashes_dir.into(),
            config_path,
            renderer: renderer.into(),
            state: DiagnosticsPanelState::default(),
        }
    }

    /// Returns the current panel state.
    pub(crate) fn state(&self) -> &DiagnosticsPanelState {
        &self.state
    }

    /// Returns the directory backing local rolling logs.
    pub(crate) fn logs_dir(&self) -> &Path {
        &self.logs_dir
    }

    /// Updates whether the latest crash minidump is included in exported zips.
    pub(crate) fn set_include_minidump(&mut self, include: bool) {
        self.state.include_minidump = include;
    }

    /// Marks an export in progress (rejecting re-entrant double-clicks) and
    /// returns the options and destination archive path for the background worker.
    pub(crate) fn begin_export(
        &mut self,
        include_minidump: bool,
    ) -> Option<(DiagBundleOptions, PathBuf)> {
        if self.state.exporting {
            return None;
        }
        self.state.include_minidump = include_minidump;
        self.state.exporting = true;
        self.state.status_is_error = false;
        self.state.status_message = "Exporting diagnostics…".to_owned();
        let dest_zip = self.logs_dir.parent().map_or_else(
            || self.logs_dir.join(DEFAULT_EXPORT_ZIP_NAME),
            |p| p.join(DEFAULT_EXPORT_ZIP_NAME),
        );
        Some((self.export_options(), dest_zip))
    }

    /// Records completion of an export and clears `exporting`.
    pub(crate) fn finish_export(&mut self, result: Result<DiagBundleReport, String>) {
        self.state.exporting = false;
        match result {
            Ok(report) => {
                let archive_name = report
                    .dest_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(DEFAULT_EXPORT_ZIP_NAME)
                    .to_owned();
                self.state.status_is_error = false;
                self.state.status_message = format!(
                    "Exported {archive_name} ({} entries, {} bytes)",
                    report.entries_written.len(),
                    report.total_bytes
                );
                self.state.last_export_name = Some(archive_name);
            }
            Err(err) => {
                self.state.status_is_error = true;
                self.state.status_message = format!("Export failed: {err}");
            }
        }
    }

    /// Records an error message (e.g. failed to open logs directory).
    pub(crate) fn set_status_error(&mut self, msg: String) {
        self.state.status_is_error = true;
        self.state.status_message = msg;
    }

    /// Builds export options for background-thread zip generation.
    pub(crate) fn export_options(&self) -> DiagBundleOptions {
        DiagBundleOptions {
            logs_dir: self.logs_dir.clone(),
            crashes_dir: self.crashes_dir.clone(),
            config_path: self.config_path.clone(),
            include_minidump: self.state.include_minidump,
            renderer: self.renderer.clone(),
        }
    }

    /// Synchronous export helper retained for unit tests.
    #[cfg(test)]
    pub(crate) fn export_to(&mut self, dest_zip: &Path) -> Result<DiagBundleReport, String> {
        let Some((opts, _)) = self.begin_export(self.state.include_minidump) else {
            return Err("export already in progress".to_owned());
        };
        let result = export_diagnostic_zip(&opts, dest_zip).map_err(|e| e.to_string());
        self.finish_export(result.clone());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("albumen-{label}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn toggle_and_export_update_state_without_leaking_directory_paths() {
        let dir = TempDirGuard::new("diag-ui");
        let logs = dir.0.join("logs");
        let crashes = dir.0.join("crashes");
        let dest = dir.0.join("out").join(DEFAULT_EXPORT_ZIP_NAME);

        let mut controller = DiagnosticsController::new(&logs, &crashes, None, "femtovg");
        assert!(controller.state().include_minidump);
        controller.set_include_minidump(false);
        assert!(!controller.state().include_minidump);

        let report = controller.export_to(&dest).expect("export");
        assert!(report.included_minidump.is_none());
        assert!(!controller.state().exporting);
        assert!(!controller.state().status_is_error);
        assert_eq!(
            controller.state().last_export_name.as_deref(),
            Some(DEFAULT_EXPORT_ZIP_NAME)
        );
        assert!(
            !controller
                .state()
                .status_message
                .contains(&dir.0.display().to_string())
        );
    }

    #[test]
    fn begin_export_guards_reentrancy_and_finish_handles_errors() {
        let dir = TempDirGuard::new("diag-guard");
        let mut ctrl =
            DiagnosticsController::new(dir.0.join("logs"), dir.0.join("crashes"), None, "software");
        assert!(ctrl.begin_export(true).is_some());
        assert!(ctrl.state().exporting);
        assert!(ctrl.begin_export(false).is_none());

        ctrl.finish_export(Err("disk full".to_owned()));
        assert!(!ctrl.state().exporting);
        assert!(ctrl.state().status_is_error);
        assert!(ctrl.state().status_message.contains("disk full"));
        assert!(ctrl.begin_export(false).is_some());
    }
}
