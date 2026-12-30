//! Search page (`search-view.slint`). The photo grid shows the results.
#![forbid(unsafe_code)]

use slint::ComponentHandle;

use super::{AppShell, with_shell};
use crate::controllers::search::{SearchInputs, SearchOutcome};
use crate::{AppWindow, SearchState};

impl AppShell {
    fn search(&self, inputs: SearchInputs) {
        let nothing = self.search.borrow_mut().search(inputs);
        self.search_started(nothing);
    }

    pub(super) fn end_search(&self) {
        self.search(SearchInputs::default());
    }

    /// Searches again if there is something to search for.
    pub(super) fn repeat_search(&self) {
        let nothing = self.search.borrow_mut().repeat();
        self.search_started(nothing);
    }

    fn search_started(&self, nothing: bool) {
        self.with_ui(Self::sync_search);
        if nothing {
            self.show_found(Vec::new());
        }
    }

    pub(super) fn search_done(&self, outcome: SearchOutcome) {
        let found = self.search.borrow_mut().finish(outcome);
        if let Some(found) = found {
            self.with_ui(Self::sync_search);
            self.show_found(found);
        }
    }

    /// Leaves the input fields alone, because the user may be typing.
    pub(super) fn sync_search(&self, ui: &AppWindow) {
        let search = self.search.borrow();
        let state = ui.global::<SearchState>();
        state.set_filter_count(search.inputs().filter_count());
        state.set_active(!search.inputs().is_empty());
        state.set_searching(search.is_searching());
        state.set_error(search.error().unwrap_or_default().into());
    }
}

fn read_inputs(ui: &AppWindow) -> SearchInputs {
    let state = ui.global::<SearchState>();
    SearchInputs {
        query: state.get_query().into(),
        date_from: state.get_date_from().into(),
        date_to: state.get_date_to().into(),
        camera: state.get_camera().into(),
        lens: state.get_lens().into(),
        folder: state.get_folder().into(),
        min_rating: state.get_min_rating(),
        media_kind: state.get_media_kind(),
        time_trust: state.get_time_trust(),
        include_offline: state.get_include_offline(),
    }
}

/// Empties every field.
pub(super) fn reset(ui: &AppWindow) {
    ui.global::<SearchState>().set_query("".into());
    ui.global::<SearchState>().set_filters_open(false);
    reset_filters(ui);
}

fn reset_filters(ui: &AppWindow) {
    let state = ui.global::<SearchState>();
    state.set_date_from("".into());
    state.set_date_to("".into());
    state.set_camera("".into());
    state.set_lens("".into());
    state.set_folder("".into());
    state.set_min_rating(0);
    state.set_media_kind(0);
    state.set_time_trust(0);
    state.set_include_offline(true);
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<SearchState>();
    let search = || with_shell(|shell| shell.with_ui(|shell, ui| shell.search(read_inputs(ui))));
    state.on_query_changed(move |_| search());
    state.on_filters_changed(search);
    state.on_clear_filters(move || {
        with_shell(|shell| shell.with_ui(|_, ui| reset_filters(ui)));
        search();
    });
}
