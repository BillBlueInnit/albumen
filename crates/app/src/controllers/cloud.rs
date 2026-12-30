//! Thin UI view-model adapter mapping [`HydrationState`] for
//! `ui/hydration-overlay.slint` (M1 WP2, ADR 0007, ADR 0023).
//!
//! Zero Slint or OS types leak into this module so it remains unit-testable
//! without creating a window.

#![forbid(unsafe_code)]

use albumen_core_api::cloud::HydrationState;

/// Mirror of `HydrationOverlayPhase` in `ui/hydration-overlay.slint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HydrationUiPhase {
    Hidden,
    Confirm,
    Downloading,
    Ready,
    Failed,
    Cancelled,
}

/// Concrete plain-data snapshot pushed onto `HydrationOverlay` properties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HydrationOverlayState {
    pub(crate) visible: bool,
    pub(crate) phase: HydrationUiPhase,
    pub(crate) file_id: Option<i64>,
    pub(crate) size_bytes: u64,
    pub(crate) size_label: String,
    pub(crate) has_progress: bool,
    pub(crate) progress_pct: i32,
    pub(crate) error_reason: String,
}

/// Maps a core [`HydrationState`] snapshot into overlay view-model fields.
pub(crate) fn map_hydration_state(state: &HydrationState) -> HydrationOverlayState {
    match state {
        HydrationState::Idle => HydrationOverlayState {
            visible: false,
            phase: HydrationUiPhase::Hidden,
            file_id: None,
            size_bytes: 0,
            size_label: String::new(),
            has_progress: false,
            progress_pct: 0,
            error_reason: String::new(),
        },
        HydrationState::ConfirmRequired {
            file_id,
            size_bytes,
        } => HydrationOverlayState {
            visible: true,
            phase: HydrationUiPhase::Confirm,
            file_id: Some(file_id.0),
            size_bytes: *size_bytes,
            size_label: format_cloud_size(*size_bytes),
            has_progress: false,
            progress_pct: 0,
            error_reason: String::new(),
        },
        HydrationState::Downloading {
            file_id,
            progress_pct,
        } => HydrationOverlayState {
            visible: true,
            phase: HydrationUiPhase::Downloading,
            file_id: Some(file_id.0),
            size_bytes: 0,
            size_label: String::new(),
            has_progress: progress_pct.is_some(),
            progress_pct: i32::from(progress_pct.unwrap_or(0).min(100)),
            error_reason: String::new(),
        },
        HydrationState::Ready { file_id } => HydrationOverlayState {
            visible: true,
            phase: HydrationUiPhase::Ready,
            file_id: Some(file_id.0),
            size_bytes: 0,
            size_label: String::new(),
            has_progress: true,
            progress_pct: 100,
            error_reason: String::new(),
        },
        HydrationState::Failed { file_id, reason } => HydrationOverlayState {
            visible: true,
            phase: HydrationUiPhase::Failed,
            file_id: Some(file_id.0),
            size_bytes: 0,
            size_label: String::new(),
            has_progress: false,
            progress_pct: 0,
            error_reason: reason.clone(),
        },
        HydrationState::Cancelled { file_id } => HydrationOverlayState {
            visible: true,
            phase: HydrationUiPhase::Cancelled,
            file_id: Some(file_id.0),
            size_bytes: 0,
            size_label: String::new(),
            has_progress: false,
            progress_pct: 0,
            error_reason: String::new(),
        },
    }
}

/// Formats a decimal byte size without `icu4x` (ADR 0023), e.g. `"12.4 MB"`.
pub(crate) fn format_cloud_size(bytes: u64) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    const GB: f64 = 1_000_000_000.0;
    let b = bytes as f64;
    if bytes < 1_000 {
        format!("{bytes} B")
    } else if bytes < 1_000_000 {
        format!("{:.1} KB", b / KB)
    } else if bytes < 1_000_000_000 {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

#[cfg(test)]
mod tests {
    use albumen_core_api::model::FileId;

    use super::*;

    #[test]
    fn maps_every_hydration_state() {
        let idle = map_hydration_state(&HydrationState::Idle);
        assert!(!idle.visible);
        assert_eq!(idle.phase, HydrationUiPhase::Hidden);

        let confirm = map_hydration_state(&HydrationState::ConfirmRequired {
            file_id: FileId(11),
            size_bytes: 12_400_000,
        });
        assert!(confirm.visible);
        assert_eq!(confirm.phase, HydrationUiPhase::Confirm);
        assert_eq!(confirm.file_id, Some(11));
        assert_eq!(confirm.size_label, "12.4 MB");

        let dl_indeterminate = map_hydration_state(&HydrationState::Downloading {
            file_id: FileId(11),
            progress_pct: None,
        });
        assert_eq!(dl_indeterminate.phase, HydrationUiPhase::Downloading);
        assert!(!dl_indeterminate.has_progress);

        let dl_pct = map_hydration_state(&HydrationState::Downloading {
            file_id: FileId(11),
            progress_pct: Some(120),
        });
        assert!(dl_pct.has_progress);
        assert_eq!(dl_pct.progress_pct, 100);

        let ready = map_hydration_state(&HydrationState::Ready {
            file_id: FileId(11),
        });
        assert_eq!(ready.phase, HydrationUiPhase::Ready);
        assert_eq!(ready.progress_pct, 100);

        let failed = map_hydration_state(&HydrationState::Failed {
            file_id: FileId(11),
            reason: "network unavailable".to_owned(),
        });
        assert_eq!(failed.phase, HydrationUiPhase::Failed);
        assert_eq!(failed.error_reason, "network unavailable");

        let cancelled = map_hydration_state(&HydrationState::Cancelled {
            file_id: FileId(11),
        });
        assert_eq!(cancelled.phase, HydrationUiPhase::Cancelled);
    }

    #[test]
    fn formats_decimal_byte_sizes() {
        assert_eq!(format_cloud_size(0), "0 B");
        assert_eq!(format_cloud_size(512), "512 B");
        assert_eq!(format_cloud_size(12_500), "12.5 KB");
        assert_eq!(format_cloud_size(3_200_000), "3.2 MB");
        assert_eq!(format_cloud_size(1_500_000_000), "1.50 GB");
    }
}
