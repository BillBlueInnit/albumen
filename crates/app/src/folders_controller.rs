//! Controller backing `crates/app/ui/folders-view.slint` (M1 WP4).
#![forbid(unsafe_code)]

use albumen_core_api::library::{
    BreadcrumbItem, FolderEntry, LibraryQueryHandle, RootSummary, build_breadcrumbs,
};
use albumen_core_api::model::VolumeId;

/// UI-ready state snapshot for the Folders view.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct FoldersViewState {
    pub roots: Vec<RootSummary>,
    pub current_volume: Option<VolumeId>,
    pub current_dir: String,
    pub breadcrumbs: Vec<BreadcrumbItem>,
    pub subdirs: Vec<FolderEntry>,
    pub is_offline: bool,
    pub status_error: Option<String>,
}

/// Manages navigation across configured library roots and folder trees.
#[derive(Debug, Default)]
pub(crate) struct FoldersController {
    state: FoldersViewState,
}

impl FoldersController {
    /// Creates an empty controller.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Returns the current UI snapshot.
    pub(crate) fn state(&self) -> &FoldersViewState {
        &self.state
    }

    /// Resolves a UI root row index back to its full 64-bit [`VolumeId`],
    /// avoiding `i64 -> i32` truncation (`arch M-06`).
    pub(crate) fn volume_id_at(&self, index: usize) -> Option<VolumeId> {
        self.state.roots.get(index).map(|r| r.volume_id)
    }

    /// Stores a visible error without panicking or swallowing failures.
    pub(crate) fn set_error(&mut self, msg: String) {
        self.state.status_error = Some(msg);
    }

    /// Reloads roots and the active folder listing from `library`.
    pub(crate) fn refresh(&mut self, library: &LibraryQueryHandle) -> Result<(), String> {
        let roots = library.list_roots().map_err(|e| {
            let msg = e.to_string();
            self.state.status_error = Some(msg.clone());
            msg
        })?;
        let active_vol = self
            .state
            .current_volume
            .filter(|id| roots.iter().any(|r| r.volume_id == *id))
            .or_else(|| roots.first().map(|r| r.volume_id));
        self.state.roots = roots;
        self.state.current_volume = active_vol;

        if let Some(vol) = active_vol {
            let listing = library
                .list_folder(vol, &self.state.current_dir)
                .map_err(|e| {
                    let msg = e.to_string();
                    self.state.status_error = Some(msg.clone());
                    msg
                })?;
            self.state.current_dir = listing.current_dir;
            self.state.breadcrumbs = listing.breadcrumbs;
            self.state.subdirs = listing.subdirs;
            self.state.is_offline = listing.is_offline;
        } else {
            self.state.current_dir.clear();
            self.state.breadcrumbs = build_breadcrumbs("");
            self.state.subdirs.clear();
            self.state.is_offline = false;
        }
        self.state.status_error = None;
        Ok(())
    }

    /// Switches to a different configured root and navigates to its top directory.
    pub(crate) fn select_root(
        &mut self,
        volume_id: VolumeId,
        library: &LibraryQueryHandle,
    ) -> Result<(), String> {
        self.state.current_volume = Some(volume_id);
        self.state.current_dir.clear();
        self.refresh(library)
    }

    /// Navigates into a child folder or breadcrumb target path.
    pub(crate) fn navigate_to(
        &mut self,
        rel_dir: &str,
        library: &LibraryQueryHandle,
    ) -> Result<(), String> {
        self.state.current_dir = rel_dir.trim_matches('/').to_owned();
        self.refresh(library)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_folders_state_is_empty() {
        let ctrl = FoldersController::new();
        assert!(ctrl.state().roots.is_empty());
        assert!(ctrl.state().subdirs.is_empty());
        assert!(!ctrl.state().is_offline);
        assert!(ctrl.state().status_error.is_none());
        assert!(ctrl.volume_id_at(0).is_none());
    }

    #[test]
    fn volume_id_at_preserves_full_i64_and_error_state_works() {
        let mut ctrl = FoldersController::new();
        let big_id = VolumeId(i64::from(i32::MAX) + 77);
        ctrl.state.roots.push(RootSummary {
            volume_id: big_id,
            label: "D:\\Photos".to_owned(),
            mount_point: "D:\\Photos".to_owned(),
            is_online: false,
        });
        assert_eq!(ctrl.volume_id_at(0), Some(big_id));
        assert!(ctrl.volume_id_at(1).is_none());

        ctrl.set_error("volume offline".to_owned());
        assert_eq!(ctrl.state().status_error.as_deref(), Some("volume offline"));
    }
}
