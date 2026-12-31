//! Duplicate and similar photo review (`dedupe-view.slint`).
#![forbid(unsafe_code)]

use std::rc::Rc;

use albumen_core_api::model::FileId;
use slint::{ComponentHandle, Image, Model, ModelRc, VecModel};

use super::{AppShell, with_shell};
use crate::controllers::dedupe::{
    DedupeController, DedupeGroupDto, DedupeMemberDto, DedupeTabMode, DedupeWorkerOutcome,
};
use crate::format::UiLocale;
use crate::{AppWindow, DedupeGroupItem, DedupeMemberItem, DedupeMode, DedupeState};

/// Pictures are loaded for this many photos on a screen with scale 1, about 100 MB. Hardly
/// anyone reviews more in one go, and every picture stays in memory while its row exists.
const MAX_PICTURES: f32 = 600.0;

/// The members on screen, group by group, to add their pictures later.
#[derive(Default)]
pub(super) struct Rows(Vec<(Vec<FileId>, Rc<VecModel<DedupeMemberItem>>)>);

impl AppShell {
    pub(super) fn update_dedupe(&self, change: impl FnOnce(&mut DedupeController)) {
        self.update(&self.dedupe, change, Self::sync_dedupe);
    }

    /// The picture on its card.
    pub(super) fn duplicate_picture(&self, id: FileId) -> Option<Image> {
        let rows = self.dedupe_rows.try_borrow().ok()?;
        rows.0.iter().find_map(|(ids, members)| {
            let at = ids.iter().position(|known| *known == id)?;
            let member = members.row_data(at)?;
            member.has_thumb.then_some(member.thumb)
        })
    }

    pub(super) fn dedupe_done(&self, outcome: DedupeWorkerOutcome) {
        let (preview, recycled) = {
            let Ok(mut dedupe) = self.dedupe.try_borrow_mut() else {
                return;
            };
            dedupe.apply_worker_outcome(outcome)
        };
        self.evict_recycled(&recycled);
        self.with_ui(Self::sync_dedupe);
        if let Some(path) = preview {
            self.open_path(path);
        }
    }

    pub(super) fn sync_dedupe(&self, ui: &AppWindow) {
        let Ok(snap) = self.dedupe.try_borrow().map(|d| d.build_ui_snapshot()) else {
            return;
        };
        let locale = self.locale.get();
        let selected = snap.selected_recycle_count;
        let summary = match (locale, snap.total_reclaimable_label.as_str()) {
            (UiLocale::ZhCn, "") => format!("{} 组", snap.total_groups),
            (UiLocale::En, "") => format!("{} groups", snap.total_groups),
            (UiLocale::ZhCn, size) => format!("{} 组，可释放 {size}", snap.total_groups),
            (UiLocale::En, size) => format!("{} groups, {size} can be freed", snap.total_groups),
        };
        let state = ui.global::<DedupeState>();
        state.set_mode(match snap.mode {
            DedupeTabMode::Exact => DedupeMode::Exact,
            DedupeTabMode::Similar => DedupeMode::Similar,
        });
        state.set_threshold(snap.threshold);
        state.set_include_offline(snap.include_offline);
        if snap.scanning {
            state.set_scanned(true);
        }
        state.set_scanning(snap.scanning);
        state.set_summary(summary.into());
        state.set_selected_count(selected);
        state.set_confirm_detail(snap.confirm_target_label.into());
        state.set_error(if snap.status_is_error {
            snap.status_message.into()
        } else {
            slint::SharedString::default()
        });

        // Pictures for a sharper screen are larger.
        let limit = (MAX_PICTURES / ui.window().scale_factor().max(1.0).powi(2)) as usize;
        let previous_rows = self.dedupe_rows.borrow();
        let mut rows = Rows::default();
        let mut wanted = Vec::new();
        let mut groups = Vec::with_capacity(snap.groups.len());
        for (index, group) in snap.groups.into_iter().enumerate() {
            let ids: Vec<FileId> = group.members.iter().map(|m| m.file_id).collect();
            if wanted.len() < limit {
                wanted.extend_from_slice(&ids);
            }
            let reuse = previous_rows
                .0
                .get(index)
                .filter(|(old_ids, _)| old_ids == &ids)
                .map(|(_, model)| Rc::clone(model));
            let (item, members) = self.group_item(group, reuse);
            rows.0.push((ids, members));
            groups.push(item);
        }
        drop(previous_rows);
        self.dedupe_rows.replace(rows);
        let current = state.get_groups();
        if let Some(model) = current.as_any().downcast_ref::<VecModel<DedupeGroupItem>>() {
            update_model_rows(model, groups);
        } else {
            state.set_groups(ModelRc::new(VecModel::from(groups)));
        }
        self.load_covers(wanted);
    }

    /// Lets go of the pictures while another page is shown.
    pub(super) fn release_duplicates(&self, ui: &AppWindow) {
        if !self.dedupe_rows.take().0.is_empty() {
            ui.global::<DedupeState>().set_groups(ModelRc::default());
        }
    }

    pub(super) fn duplicates_released(&self) -> bool {
        self.dedupe_rows.borrow().0.is_empty()
    }

    fn group_item(
        &self,
        group: DedupeGroupDto,
        reuse: Option<Rc<VecModel<DedupeMemberItem>>>,
    ) -> (DedupeGroupItem, Rc<VecModel<DedupeMemberItem>>) {
        let title = group
            .members
            .iter()
            .find(|member| member.is_kept)
            .or(group.members.first())
            .map_or(group.title, |member| member.file_name.clone());
        let summary = match (self.locale.get(), group.reclaimable_label.as_str()) {
            (_, "") => group.summary,
            (UiLocale::ZhCn, size) => format!("{} · 可释放 {size}", group.summary),
            (UiLocale::En, size) => format!("{} · {size} can be freed", group.summary),
        };
        let member_rows: Vec<DedupeMemberItem> = group
            .members
            .into_iter()
            .map(|m| self.member_item(m))
            .collect();
        let members = match reuse {
            Some(existing) => {
                update_model_rows(&existing, member_rows);
                existing
            }
            None => Rc::new(VecModel::from(member_rows)),
        };
        let item = DedupeGroupItem {
            title: title.into(),
            summary: summary.into(),
            members: ModelRc::from(members.clone()),
        };
        (item, members)
    }

    fn member_item(&self, member: DedupeMemberDto) -> DedupeMemberItem {
        let details = [
            member.dims_label,
            member.size_label,
            if member.distance > 0 {
                match self.locale.get() {
                    UiLocale::ZhCn => format!("差异 {}", member.distance),
                    UiLocale::En => format!("differs by {}", member.distance),
                }
            } else {
                String::new()
            },
        ];
        let details: Vec<String> = details.into_iter().filter(|d| !d.is_empty()).collect();
        let picture = self.cover(member.file_id);
        DedupeMemberItem {
            file_name: member.file_name.into(),
            folder_label: member.folder_label.into(),
            details: details.join(" · ").into(),
            distance: member.distance,
            is_kept: member.is_kept,
            is_selected: member.is_selected,
            is_cloud: member.is_cloud,
            is_offline: member.is_offline,
            can_recycle: member.can_recycle,
            has_thumb: picture.is_some(),
            thumb: picture.unwrap_or_default(),
        }
    }

    pub(super) fn duplicate_picture_loaded(&self, id: FileId, image: &Image) {
        for (ids, members) in &self.dedupe_rows.borrow().0 {
            for (row, _) in ids.iter().enumerate().filter(|(_, member)| **member == id) {
                if let Some(mut member) = members.row_data(row) {
                    member.thumb = image.clone();
                    member.has_thumb = true;
                    members.set_row_data(row, member);
                }
            }
        }
    }
}

fn update_model_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (index, row) in rows.into_iter().enumerate() {
        if index == model.row_count() {
            model.push(row);
        } else if model.row_data(index).as_ref() != Some(&row) {
            model.set_row_data(index, row);
        }
    }
}

fn with_dedupe(change: impl FnOnce(&mut DedupeController)) {
    with_shell(|shell| shell.update_dedupe(change));
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<DedupeState>();
    state.on_set_mode(|mode| {
        with_dedupe(|d| {
            d.set_mode(match mode {
                DedupeMode::Exact => DedupeTabMode::Exact,
                DedupeMode::Similar => DedupeTabMode::Similar,
            });
        });
    });
    state.on_set_threshold(|threshold| with_dedupe(|d| d.set_threshold(threshold)));
    state.on_set_include_offline(|on| with_dedupe(|d| d.set_include_offline(on)));
    state.on_scan(|| with_dedupe(DedupeController::request_scan));
    state.on_keep(|g, m| with_dedupe(|d| d.keep_member_clicked(g, m)));
    state.on_toggle_recycle(|g, m| with_dedupe(|d| d.toggle_recycle_clicked(g, m)));
    state.on_select_extras(|| with_dedupe(DedupeController::auto_select_duplicates));
    state.on_clear_selection(|| with_dedupe(DedupeController::clear_selection));
    state.on_recycle_selected(|| with_dedupe(DedupeController::request_recycle_selected));
    state.on_preview(|g, m| with_dedupe(|d| d.request_preview(g, m)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use albumen_core_api::dedupe::{DuplicateGroupView, DuplicateMemberView};
    use albumen_core_api::model::{ContentHash, FileStatus, VolumeId};
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};

    fn exact_view() -> DuplicateGroupView {
        let member = |id: i64, name: &str, keep: bool| DuplicateMemberView {
            file_id: FileId(id),
            volume_id: VolumeId(1),
            file_name: name.to_owned(),
            folder_label: "album".to_owned(),
            rel_path: format!("album/{name}"),
            file_size: 2_000_000,
            width: Some(4000),
            height: Some(3000),
            status: FileStatus::Online,
            is_online: true,
            is_cloud_placeholder: false,
            has_exif_time: true,
            has_copy_suffix: !keep,
            suggested_keep: keep,
            can_recycle: !keep,
        };
        DuplicateGroupView {
            content_hash: ContentHash([9; 32]),
            file_size: 2_000_000,
            reclaimable_bytes: 2_000_000,
            recommended_keep_file_id: Some(FileId(201)),
            members: vec![
                member(201, "original.jpg", true),
                member(202, "duplicate.jpg", false),
            ],
        }
    }

    #[test]
    fn language_change_rewrites_listed_groups_in_place_and_keeps_selection() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let (ui, _grid) = crate::shell_tests::library::setup(window, UiLocale::En);

        with_shell(|s| {
            s.update_dedupe(|d| {
                d.apply_worker_outcome(DedupeWorkerOutcome::ExactScanned {
                    generation: 0,
                    result: Ok(vec![exact_view()]),
                });
            });
        });
        let state = ui.global::<DedupeState>();
        state.invoke_toggle_recycle(0, 1);
        assert_eq!(state.get_selected_count(), 1);

        let outer = state.get_groups();
        let outer_ptr = outer
            .as_any()
            .downcast_ref::<VecModel<DedupeGroupItem>>()
            .expect("VecModel groups") as *const VecModel<DedupeGroupItem>
            as usize;
        let mut inner_ptr = 0usize;
        with_shell(|s| {
            inner_ptr = Rc::as_ptr(&s.dedupe_rows.borrow().0[0].1) as usize;
        });
        let initial = outer.row_data(0).expect("group row");
        assert!(initial.summary.contains("copies"), "{}", initial.summary);

        with_shell(|s| s.change_language(UiLocale::ZhCn));

        let after = state.get_groups();
        let after_ptr = after
            .as_any()
            .downcast_ref::<VecModel<DedupeGroupItem>>()
            .expect("VecModel groups after locale change")
            as *const VecModel<DedupeGroupItem> as usize;
        assert_eq!(
            after_ptr, outer_ptr,
            "outer model replaced; ListView scroll position would reset"
        );
        let row = after.row_data(0).expect("group row after locale change");
        assert!(row.summary.contains("个副本"), "{}", row.summary);
        assert!(row.summary.contains("可释放"), "{}", row.summary);
        assert!(
            state.get_summary().contains("组"),
            "{}",
            state.get_summary()
        );
        assert!(
            state.get_confirm_detail().contains("个文件"),
            "{}",
            state.get_confirm_detail()
        );
        assert_eq!(state.get_selected_count(), 1);
        assert!(row.members.row_data(1).expect("member row").is_selected);
        assert!(!state.get_scanning());

        let mut after_inner_ptr = 0usize;
        with_shell(|s| {
            after_inner_ptr = Rc::as_ptr(&s.dedupe_rows.borrow().0[0].1) as usize;
        });
        assert_eq!(after_inner_ptr, inner_ptr, "member model replaced");

        with_shell(|s| s.change_language(UiLocale::En));
        let back = state.get_groups().row_data(0).expect("row back in en");
        assert!(back.summary.contains("copies"), "{}", back.summary);
        assert_eq!(state.get_selected_count(), 1);

        ui.hide().expect("hide test window");
        AppShell::close();
    }
}
