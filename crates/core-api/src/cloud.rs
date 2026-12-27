//! Cloud placeholder cached thumbnail and explicit hydration API (M1 WP2, ADR 0007).
//!
//! Enforces two invariants:
//! * Background scanning and thumbnailing call ONLY [`fetch_cached_cloud_thumbnail`]
//!   (backed on Windows by `IShellItemImageFactory::GetImage` with
//!   `SIIGBF_THUMBNAILONLY | SIIGBF_INCACHEONLY`). `NotCached` never falls back
//!   to `File::open`.
//! * Full file hydration occurs only after explicit user confirmation through
//!   [`CloudHydrationController`], carrying a [`CancelToken`] and redacted
//!   failure reasons (zero raw user paths, ADR 0020).

#![forbid(unsafe_code)]

use std::fmt;
use std::path::Path;

use albumen_jobs::CancelToken;
use albumen_model::FileId;
pub use albumen_thumb::cloud::CloudThumbOutcome;
use thiserror::Error;

/// Queries the OS thumbnail cache for a cloud placeholder without hydrating it.
///
/// On Windows, delegates to `albumen_platform_win::shell_thumb::fetch_cached_shell_thumbnail`
/// (`SIIGBF_THUMBNAILONLY | SIIGBF_INCACHEONLY`) via `albumen_thumb::cloud`.
/// On non-Windows platforms, returns [`CloudThumbOutcome::Unsupported`].
pub fn fetch_cached_cloud_thumbnail(path: &Path, max_edge: u32) -> CloudThumbOutcome {
    #[cfg(windows)]
    {
        albumen_thumb::cloud::fetch_cached_cloud_thumbnail_with(path, max_edge, |p, edge| {
            match albumen_platform_win::shell_thumb::fetch_cached_shell_thumbnail(p, edge) {
                albumen_platform_win::shell_thumb::ShellThumbOutcome::Cached {
                    width,
                    height,
                    rgba8,
                } => CloudThumbOutcome::Cached {
                    width,
                    height,
                    rgba8,
                },
                albumen_platform_win::shell_thumb::ShellThumbOutcome::NotCached => {
                    CloudThumbOutcome::NotCached
                }
                albumen_platform_win::shell_thumb::ShellThumbOutcome::Unsupported => {
                    CloudThumbOutcome::Unsupported
                }
            }
        })
    }
    #[cfg(not(windows))]
    {
        albumen_thumb::cloud::fetch_cached_cloud_thumbnail(path, max_edge)
    }
}

/// Redacted failure category emitted when explicit cloud hydration fails (ADR 0020).
///
/// Stores no raw directory names, filenames, or drive letters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HydrationErrorReason {
    NetworkUnavailable,
    CloudProviderError,
    QuotaOrDiskFull,
    FileMissing,
    PermissionDenied,
    UnsupportedPlatform,
    Cancelled,
    Other,
}

impl HydrationErrorReason {
    /// Stable concise diagnostic message containing zero user path data.
    pub const fn message(self) -> &'static str {
        match self {
            Self::NetworkUnavailable => "network unavailable",
            Self::CloudProviderError => "cloud provider failed to download file",
            Self::QuotaOrDiskFull => "insufficient disk space",
            Self::FileMissing => "remote file no longer available",
            Self::PermissionDenied => "access denied by cloud provider",
            Self::UnsupportedPlatform => "cloud hydration is unsupported on this platform",
            Self::Cancelled => "download cancelled",
            Self::Other => "download failed",
        }
    }
}

impl fmt::Display for HydrationErrorReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

/// Invalid state transition returned by [`CloudHydrationController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum HydrationTransitionError {
    /// Download confirmation arrived without a matching pending confirmation.
    #[error("hydration confirmation does not match an active ConfirmRequired item")]
    NotAwaitingConfirmation,
    /// Progress/completion update did not match an active downloading item.
    #[error("hydration update does not match an active Downloading item")]
    NotDownloading,
    /// Attempted to complete a download whose cancellation token was triggered.
    #[error("hydration was cancelled before completion")]
    AlreadyCancelled,
}

/// Explicit-open hydration overlay state machine (ADR 0007).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HydrationState {
    Idle,
    ConfirmRequired {
        file_id: FileId,
        size_bytes: u64,
    },
    Downloading {
        file_id: FileId,
        progress_pct: Option<u8>,
    },
    Ready {
        file_id: FileId,
    },
    Failed {
        file_id: FileId,
        reason: String,
    },
    Cancelled {
        file_id: FileId,
    },
}

/// Concrete state machine enforcing explicit user confirmation before hydrating
/// any cloud placeholder.
#[derive(Debug)]
pub struct CloudHydrationController {
    state: HydrationState,
    active_cancel: Option<CancelToken>,
}

impl Default for CloudHydrationController {
    fn default() -> Self {
        Self::new()
    }
}

impl CloudHydrationController {
    /// Creates an idle hydration controller.
    pub const fn new() -> Self {
        Self {
            state: HydrationState::Idle,
            active_cancel: None,
        }
    }

    /// Background scans and thumbnail passes are never allowed to hydrate files.
    pub const fn is_background_hydration_allowed() -> bool {
        false
    }

    /// Current hydration UI state.
    pub fn state(&self) -> &HydrationState {
        &self.state
    }

    /// Returns a clone of the active download's [`CancelToken`], if downloading.
    pub fn active_cancel_token(&self) -> Option<CancelToken> {
        self.active_cancel.clone()
    }

    /// Safe background thumbnail lookup for cloud placeholders (`INCACHEONLY`).
    ///
    /// Never mutates hydration state and never opens/hydrates the target file.
    pub fn background_thumbnail(&self, path: &Path, max_edge: u32) -> CloudThumbOutcome {
        fetch_cached_cloud_thumbnail(path, max_edge)
    }

    /// Starts an explicit user-initiated open flow for a dehydrated cloud item.
    ///
    /// Cancels any previously active download before entering `ConfirmRequired`.
    pub fn request_explicit_open(&mut self, file_id: FileId, size_bytes: u64) -> HydrationState {
        if let Some(prev) = self.active_cancel.take() {
            prev.cancel();
        }
        self.state = HydrationState::ConfirmRequired {
            file_id,
            size_bytes,
        };
        self.state.clone()
    }

    /// Confirms downloading the item currently in `ConfirmRequired`.
    ///
    /// Returns a fresh [`CancelToken`] for the explicit download worker.
    pub fn confirm_download(
        &mut self,
        file_id: FileId,
    ) -> Result<CancelToken, HydrationTransitionError> {
        match self.state {
            HydrationState::ConfirmRequired {
                file_id: current, ..
            } if current == file_id => {
                let token = CancelToken::standalone();
                self.active_cancel = Some(token.clone());
                self.state = HydrationState::Downloading {
                    file_id,
                    progress_pct: None,
                };
                Ok(token)
            }
            _ => Err(HydrationTransitionError::NotAwaitingConfirmation),
        }
    }

    /// Updates optional determinate download progress (`0..=100`, clamped).
    pub fn update_progress(
        &mut self,
        file_id: FileId,
        progress_pct: Option<u8>,
    ) -> Result<(), HydrationTransitionError> {
        match &mut self.state {
            HydrationState::Downloading {
                file_id: current,
                progress_pct: slot,
            } if *current == file_id => {
                if self
                    .active_cancel
                    .as_ref()
                    .is_some_and(CancelToken::is_cancelled)
                {
                    self.active_cancel = None;
                    self.state = HydrationState::Cancelled { file_id };
                    return Err(HydrationTransitionError::AlreadyCancelled);
                }
                *slot = progress_pct.map(|p| p.min(100));
                Ok(())
            }
            _ => Err(HydrationTransitionError::NotDownloading),
        }
    }

    /// Marks the active download complete unless it was already cancelled.
    pub fn mark_ready(&mut self, file_id: FileId) -> Result<(), HydrationTransitionError> {
        match self.state {
            HydrationState::Downloading {
                file_id: current, ..
            } if current == file_id => {
                let was_cancelled = self
                    .active_cancel
                    .take()
                    .is_some_and(|tok| tok.is_cancelled());
                if was_cancelled {
                    self.state = HydrationState::Cancelled { file_id };
                    return Err(HydrationTransitionError::AlreadyCancelled);
                }
                self.state = HydrationState::Ready { file_id };
                Ok(())
            }
            _ => Err(HydrationTransitionError::NotDownloading),
        }
    }

    /// Records a redacted failure reason (zero raw paths, ADR 0020).
    pub fn mark_failed(
        &mut self,
        file_id: FileId,
        reason: HydrationErrorReason,
    ) -> Result<(), HydrationTransitionError> {
        match self.state {
            HydrationState::Downloading {
                file_id: current, ..
            } if current == file_id => {
                self.active_cancel = None;
                self.state = if reason == HydrationErrorReason::Cancelled {
                    HydrationState::Cancelled { file_id }
                } else {
                    HydrationState::Failed {
                        file_id,
                        reason: reason.message().to_owned(),
                    }
                };
                Ok(())
            }
            _ => Err(HydrationTransitionError::NotDownloading),
        }
    }

    /// Cancels a pending confirmation or active download.
    ///
    /// Returns `true` when the state transitioned to [`HydrationState::Cancelled`].
    pub fn cancel(&mut self) -> bool {
        let file_id = match self.state {
            HydrationState::ConfirmRequired { file_id, .. }
            | HydrationState::Downloading { file_id, .. } => file_id,
            _ => return false,
        };
        if let Some(tok) = self.active_cancel.take() {
            tok.cancel();
        }
        self.state = HydrationState::Cancelled { file_id };
        true
    }

    /// Cancels any active operation and resets the overlay back to [`HydrationState::Idle`].
    pub fn dismiss(&mut self) {
        if let Some(tok) = self.active_cancel.take() {
            tok.cancel();
        }
        self.state = HydrationState::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn happy_path_requires_explicit_confirm_and_clamps_progress() {
        let mut ctrl = CloudHydrationController::new();
        assert_eq!(*ctrl.state(), HydrationState::Idle);
        assert!(!CloudHydrationController::is_background_hydration_allowed());

        let fid = FileId(42);
        // Direct confirm without explicit open request is rejected.
        assert!(matches!(
            ctrl.confirm_download(fid),
            Err(HydrationTransitionError::NotAwaitingConfirmation)
        ));

        let st = ctrl.request_explicit_open(fid, 12_500_000);
        assert_eq!(
            st,
            HydrationState::ConfirmRequired {
                file_id: fid,
                size_bytes: 12_500_000,
            }
        );

        // Wrong file_id cannot confirm or update progress.
        assert!(matches!(
            ctrl.confirm_download(FileId(99)),
            Err(HydrationTransitionError::NotAwaitingConfirmation)
        ));
        assert_eq!(
            ctrl.update_progress(fid, Some(10)),
            Err(HydrationTransitionError::NotDownloading)
        );

        let token = ctrl.confirm_download(fid).expect("confirm active item");
        assert!(!token.is_cancelled());
        assert_eq!(
            *ctrl.state(),
            HydrationState::Downloading {
                file_id: fid,
                progress_pct: None,
            }
        );

        ctrl.update_progress(fid, Some(150)).expect("clamp pct");
        assert_eq!(
            *ctrl.state(),
            HydrationState::Downloading {
                file_id: fid,
                progress_pct: Some(100),
            }
        );

        ctrl.mark_ready(fid).expect("mark ready");
        assert_eq!(*ctrl.state(), HydrationState::Ready { file_id: fid });
        assert!(ctrl.active_cancel_token().is_none());

        ctrl.dismiss();
        assert_eq!(*ctrl.state(), HydrationState::Idle);
    }

    #[test]
    fn cancel_from_confirm_and_downloading_and_supersede() {
        let mut ctrl = CloudHydrationController::new();
        let f1 = FileId(1);
        let f2 = FileId(2);

        // Cancel from ConfirmRequired.
        ctrl.request_explicit_open(f1, 1024);
        assert!(ctrl.cancel());
        assert_eq!(*ctrl.state(), HydrationState::Cancelled { file_id: f1 });
        assert!(!ctrl.cancel());

        // Cancel from Downloading signals CancelToken and blocks mark_ready.
        ctrl.request_explicit_open(f1, 2048);
        let tok1 = ctrl.confirm_download(f1).expect("start f1");
        tok1.cancel();
        assert_eq!(
            ctrl.mark_ready(f1),
            Err(HydrationTransitionError::AlreadyCancelled)
        );
        assert_eq!(*ctrl.state(), HydrationState::Cancelled { file_id: f1 });

        // Requesting open for f2 supersedes and cancels active f1 download.
        ctrl.request_explicit_open(f1, 4096);
        let active_f1 = ctrl.confirm_download(f1).expect("restart f1");
        ctrl.request_explicit_open(f2, 8192);
        assert!(active_f1.is_cancelled());
        assert_eq!(
            *ctrl.state(),
            HydrationState::ConfirmRequired {
                file_id: f2,
                size_bytes: 8192,
            }
        );
    }

    #[test]
    fn failed_state_stores_only_redacted_reason() {
        let mut ctrl = CloudHydrationController::new();
        let fid = FileId(7);
        ctrl.request_explicit_open(fid, 5_000_000);
        let _tok = ctrl.confirm_download(fid).expect("confirm");
        ctrl.mark_failed(fid, HydrationErrorReason::NetworkUnavailable)
            .expect("mark failed");
        match ctrl.state() {
            HydrationState::Failed { file_id, reason } => {
                assert_eq!(*file_id, fid);
                assert_eq!(reason, "network unavailable");
                assert!(!reason.contains('\\'));
                assert!(!reason.contains('/'));
                assert!(!reason.contains(':'));
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        // Cancelled error reason normalizes to Cancelled state.
        ctrl.request_explicit_open(fid, 5_000_000);
        let _tok2 = ctrl.confirm_download(fid).expect("confirm 2");
        ctrl.mark_failed(fid, HydrationErrorReason::Cancelled)
            .expect("mark cancelled");
        assert_eq!(*ctrl.state(), HydrationState::Cancelled { file_id: fid });
    }

    #[test]
    fn background_thumbnail_never_hydrates_or_changes_state() {
        let ctrl = CloudHydrationController::new();
        assert!(!CloudHydrationController::is_background_hydration_allowed());
        let outcome = ctrl.background_thumbnail(Path::new(r"Z:\missing\secret.heic"), 256);
        assert!(matches!(
            outcome,
            CloudThumbOutcome::NotCached | CloudThumbOutcome::Unsupported
        ));
        assert_eq!(*ctrl.state(), HydrationState::Idle);
        assert!(ctrl.active_cancel_token().is_none());
    }
}
