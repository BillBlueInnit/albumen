//! Controller backing `crates/app/ui/albums-view.slint` (M2 Wave 3b).
//!
//! Runs ALL `library.db`, `index.db` resolution, and Recycle Bin operations off
//! the Slint UI thread on a lazy-spawned persistent worker (`arch H-06`).
//! Resolves Recycle Bin targets strictly from the album's selected `ContentHash`
//! entries (NEVER `metadata.active_target()`, `C-01`), displays real filenames
//! (`ux H-10`), maps 64-bit album IDs through stable tokens (`ux L-05`), and
//! localizes all status/error messages (`ux H-08`).
#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use albumen_core_api::LibraryDb;
use albumen_core_api::albums::{AlbumInfo, AlbumResolvedItem, AlbumsService, FavoriteUpdate};
use albumen_core_api::model::ContentHash;

use crate::format::UiLocale;

const MAX_ALBUM_NAME_CHARS: usize = 200;

/// Plain-data row passed to `AlbumsView.albums`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AlbumRowDto {
    pub id: i32,
    pub name: String,
    pub item_count: i32,
    pub is_favorites: bool,
}

/// Plain-data tile passed to `AlbumsView.preview-tiles`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AlbumPreviewDto {
    pub index: i32,
    pub label: String,
    pub selected: bool,
}

/// Plain-data UI snapshot dropped from `RefCell` before Slint `set_*` calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AlbumsUiSnapshot {
    pub albums: Vec<AlbumRowDto>,
    pub selected_album_id: i32,
    pub selected_album_name: String,
    pub selected_album_count: i32,
    pub selected_is_favorites: bool,
    pub favorites_count: i32,
    pub selected_item_count: i32,
    pub preview_tiles: Vec<AlbumPreviewDto>,
    pub confirm_target_label: String,
    pub status_message: String,
    pub status_is_error: bool,
}

#[derive(Debug)]
enum AlbumJob {
    Refresh {
        selected_album_db_id: Option<i64>,
        selected_is_favorites: bool,
    },
    Create {
        name: String,
    },
    Rename {
        album_id: i64,
        new_name: String,
    },
    Delete {
        album_id: i64,
    },
    RemoveItems {
        selected_is_favorites: bool,
        album_id: Option<i64>,
        hashes: Vec<ContentHash>,
    },
    Recycle {
        selected_is_favorites: bool,
        album_id: Option<i64>,
        hashes: Vec<ContentHash>,
    },
}

/// Result returned from the background albums worker to the UI thread.
pub(crate) struct AlbumsWorkerOutcome {
    albums: Option<Vec<AlbumInfo>>,
    favorites: Option<Vec<ContentHash>>,
    active_hashes: Option<Vec<ContentHash>>,
    resolved_items: HashMap<ContentHash, AlbumResolvedItem>,
    selected_album_db_id: Option<i64>,
    selected_is_favorites: Option<bool>,
    status_message: Option<String>,
    status_is_error: bool,
    pub recycled_paths: Vec<PathBuf>,
}

impl std::fmt::Debug for AlbumsWorkerOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlbumsWorkerOutcome")
            .field("status_is_error", &self.status_is_error)
            .field("recycled_count", &self.recycled_paths.len())
            .finish_non_exhaustive()
    }
}

pub(crate) type AlbumsDoneCallback = Arc<dyn Fn(AlbumsWorkerOutcome) + Send + Sync + 'static>;

#[derive(Default)]
struct AlbumsQueue {
    stop: bool,
    jobs: VecDeque<AlbumJob>,
}

struct AlbumsWorkerHandle {
    state: Arc<(Mutex<AlbumsQueue>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for AlbumsWorkerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlbumsWorkerHandle")
            .field("running", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl AlbumsWorkerHandle {
    fn spawn(
        locale: UiLocale,
        library_db_path: Option<PathBuf>,
        backups_dir: Option<PathBuf>,
        index_db_path: Option<PathBuf>,
        on_done: AlbumsDoneCallback,
    ) -> Self {
        let state = Arc::new((Mutex::new(AlbumsQueue::default()), Condvar::new()));
        let state_bg = Arc::clone(&state);

        let thread = thread::Builder::new()
            .name("albumen-albums-worker".to_string())
            .spawn(move || {
                loop {
                    let job = {
                        let (lock, cvar) = &*state_bg;
                        let Ok(mut q) = lock.lock() else {
                            break;
                        };
                        while !q.stop && q.jobs.is_empty() {
                            match cvar.wait(q) {
                                Ok(guard) => q = guard,
                                Err(_) => return,
                            }
                        }
                        if q.stop {
                            break;
                        }
                        let Some(next) = q.jobs.pop_front() else {
                            continue;
                        };
                        next
                    };

                    let outcome = execute_album_job(
                        locale,
                        library_db_path.as_deref(),
                        backups_dir.as_deref(),
                        index_db_path.as_deref(),
                        job,
                    );
                    on_done(outcome);
                }
            })
            .ok();

        Self { state, thread }
    }

    fn submit(&self, job: AlbumJob) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut q) = lock.lock() {
            q.jobs.push_back(job);
            cvar.notify_one();
        }
    }

    fn shutdown(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut q) = lock.lock() {
            q.stop = true;
            cvar.notify_all();
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AlbumsWorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn execute_album_job(
    locale: UiLocale,
    library_db_path: Option<&std::path::Path>,
    backups_dir: Option<&std::path::Path>,
    index_db_path: Option<&std::path::Path>,
    job: AlbumJob,
) -> AlbumsWorkerOutcome {
    let open_lib = || -> Result<LibraryDb, String> {
        let (Some(db), Some(bk)) = (library_db_path, backups_dir) else {
            return Err(match locale {
                UiLocale::ZhCn => "图库数据库不可用。".to_owned(),
                UiLocale::En => "Library database is unavailable.".to_owned(),
            });
        };
        LibraryDb::open(db, bk).map_err(|_| match locale {
            UiLocale::ZhCn => "无法打开图库数据库。".to_owned(),
            UiLocale::En => "Could not open library database.".to_owned(),
        })
    };

    let err_outcome = |msg: String| AlbumsWorkerOutcome {
        albums: None,
        favorites: None,
        active_hashes: None,
        resolved_items: HashMap::new(),
        selected_album_db_id: None,
        selected_is_favorites: None,
        status_message: Some(msg),
        status_is_error: true,
        recycled_paths: Vec::new(),
    };

    let load_snapshot = |lib: &LibraryDb,
                         sel_id: Option<i64>,
                         sel_fav: bool,
                         msg: Option<String>,
                         is_err: bool,
                         recycled_paths: Vec<PathBuf>|
     -> AlbumsWorkerOutcome {
        let favorites = AlbumsService::list_favorites(lib).unwrap_or_default();
        let albums = AlbumsService::list_albums(lib).unwrap_or_default();
        let (eff_sel_id, eff_sel_fav) = if !sel_fav
            && let Some(id) = sel_id
            && albums.iter().any(|a| a.id == id)
        {
            (Some(id), false)
        } else {
            (None, true)
        };
        let active_hashes = if eff_sel_fav {
            favorites.clone()
        } else if let Some(id) = eff_sel_id {
            AlbumsService::list_album_items(lib, id).unwrap_or_default()
        } else {
            Vec::new()
        };
        let resolved_items = index_db_path
            .filter(|p| p.is_file())
            .and_then(|p| AlbumsService::resolve_items_from_index(p, &active_hashes).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.content_hash, r))
            .collect();
        AlbumsWorkerOutcome {
            albums: Some(albums),
            favorites: Some(favorites),
            active_hashes: Some(active_hashes),
            resolved_items,
            selected_album_db_id: eff_sel_id,
            selected_is_favorites: Some(eff_sel_fav),
            status_message: msg,
            status_is_error: is_err,
            recycled_paths,
        }
    };

    match job {
        AlbumJob::Refresh {
            selected_album_db_id,
            selected_is_favorites,
        } => match open_lib() {
            Ok(lib) => load_snapshot(
                &lib,
                selected_album_db_id,
                selected_is_favorites,
                None,
                false,
                Vec::new(),
            ),
            Err(e) => err_outcome(e),
        },
        AlbumJob::Create { name } => {
            let mut lib = match open_lib() {
                Ok(l) => l,
                Err(e) => return err_outcome(e),
            };
            match AlbumsService::create_album(&mut lib, &name, unix_now_ms()) {
                Ok(id) => {
                    let msg = match locale {
                        UiLocale::ZhCn => format!("已创建相册“{name}”。"),
                        UiLocale::En => format!("Created album \"{name}\"."),
                    };
                    load_snapshot(&lib, Some(id), false, Some(msg), false, Vec::new())
                }
                Err(_) => err_outcome(match locale {
                    UiLocale::ZhCn => "创建相册失败。".to_owned(),
                    UiLocale::En => "Could not create album.".to_owned(),
                }),
            }
        }
        AlbumJob::Rename { album_id, new_name } => {
            let mut lib = match open_lib() {
                Ok(l) => l,
                Err(e) => return err_outcome(e),
            };
            match AlbumsService::rename_album(&mut lib, album_id, &new_name, unix_now_ms()) {
                Ok(true) => {
                    let msg = match locale {
                        UiLocale::ZhCn => format!("已将相册重命名为“{new_name}”。"),
                        UiLocale::En => format!("Renamed album to \"{new_name}\"."),
                    };
                    load_snapshot(&lib, Some(album_id), false, Some(msg), false, Vec::new())
                }
                Ok(false) => err_outcome(match locale {
                    UiLocale::ZhCn => "该相册已不存在。".to_owned(),
                    UiLocale::En => "Album no longer exists.".to_owned(),
                }),
                Err(_) => err_outcome(match locale {
                    UiLocale::ZhCn => "重命名相册失败。".to_owned(),
                    UiLocale::En => "Could not rename album.".to_owned(),
                }),
            }
        }
        AlbumJob::Delete { album_id } => {
            let mut lib = match open_lib() {
                Ok(l) => l,
                Err(e) => return err_outcome(e),
            };
            match AlbumsService::delete_album(&mut lib, album_id) {
                Ok(true) => {
                    let msg = match locale {
                        UiLocale::ZhCn => "已删除相册记录（磁盘照片文件未受影响）。".to_owned(),
                        UiLocale::En => "Album deleted (media files untouched).".to_owned(),
                    };
                    load_snapshot(&lib, None, true, Some(msg), false, Vec::new())
                }
                Ok(false) => err_outcome(match locale {
                    UiLocale::ZhCn => "该相册已不存在。".to_owned(),
                    UiLocale::En => "Album no longer exists.".to_owned(),
                }),
                Err(_) => err_outcome(match locale {
                    UiLocale::ZhCn => "删除相册失败。".to_owned(),
                    UiLocale::En => "Could not delete album.".to_owned(),
                }),
            }
        }
        AlbumJob::RemoveItems {
            selected_is_favorites,
            album_id,
            hashes,
        } => {
            let mut lib = match open_lib() {
                Ok(l) => l,
                Err(e) => return err_outcome(e),
            };
            let now = unix_now_ms();
            let mut failed = false;
            if selected_is_favorites {
                for hash in hashes {
                    if AlbumsService::set_favorite(
                        &mut lib,
                        FavoriteUpdate {
                            content_hash: hash,
                            is_favorite: false,
                        },
                        now,
                    )
                    .is_err()
                    {
                        failed = true;
                        break;
                    }
                }
            } else if let Some(id) = album_id
                && AlbumsService::remove_album_items(&mut lib, id, &hashes, now).is_err()
            {
                failed = true;
            }
            if failed {
                err_outcome(match locale {
                    UiLocale::ZhCn => "从当前视图移除所选项目失败。".to_owned(),
                    UiLocale::En => "Could not remove selected items.".to_owned(),
                })
            } else {
                let msg = match locale {
                    UiLocale::ZhCn => "已从当前相册移除所选项目。".to_owned(),
                    UiLocale::En => "Removed selected items from view.".to_owned(),
                };
                load_snapshot(
                    &lib,
                    album_id,
                    selected_is_favorites,
                    Some(msg),
                    false,
                    Vec::new(),
                )
            }
        }
        AlbumJob::Recycle {
            selected_is_favorites,
            album_id,
            hashes,
        } => {
            let Some(idx_path) = index_db_path.filter(|p| p.is_file()) else {
                return err_outcome(match locale {
                    UiLocale::ZhCn => "索引数据库不可用，无法定位所选本地文件。".to_owned(),
                    UiLocale::En => {
                        "Index database unavailable; cannot resolve selected files.".to_owned()
                    }
                });
            };
            let resolved = match AlbumsService::resolve_items_from_index(idx_path, &hashes) {
                Ok(items) => items,
                Err(_) => {
                    return err_outcome(match locale {
                        UiLocale::ZhCn => "无法从索引解析所选文件。".to_owned(),
                        UiLocale::En => "Could not resolve selected files from index.".to_owned(),
                    });
                }
            };
            if resolved.is_empty() {
                return err_outcome(match locale {
                    UiLocale::ZhCn => "所选项目没有对应的本地索引文件。".to_owned(),
                    UiLocale::En => "Selected items have no indexed local file paths.".to_owned(),
                });
            }
            if resolved
                .iter()
                .any(|r| r.is_cloud_placeholder || !r.is_online)
            {
                return err_outcome(match locale {
                    UiLocale::ZhCn => "仅云端或离线文件不能移至回收站。".to_owned(),
                    UiLocale::En => {
                        "Cloud-only or offline files cannot be moved to the Recycle Bin.".to_owned()
                    }
                });
            }
            let recycled_paths: Vec<PathBuf> =
                resolved.iter().map(|r| r.abs_path.clone()).collect();
            let refs: Vec<&std::path::Path> = recycled_paths.iter().map(PathBuf::as_path).collect();
            if let Err(err) = AlbumsService::move_items_to_recycle_bin(&refs) {
                let msg = match (locale, err) {
                    (UiLocale::ZhCn, albumen_core_api::albums::AlbumsError::NotRecyclable) => {
                        "拒绝移动符号链接、目录、云端或离线文件。".to_owned()
                    }
                    (UiLocale::En, albumen_core_api::albums::AlbumsError::NotRecyclable) => {
                        "Refused to recycle symlink, directory, cloud, or offline file.".to_owned()
                    }
                    (
                        UiLocale::ZhCn,
                        albumen_core_api::albums::AlbumsError::UnsupportedPlatform,
                    ) => "当前平台不支持移至回收站。".to_owned(),
                    (UiLocale::En, albumen_core_api::albums::AlbumsError::UnsupportedPlatform) => {
                        "Recycle Bin is unsupported on this platform.".to_owned()
                    }
                    (UiLocale::ZhCn, _) => "移至回收站失败，未执行永久删除。".to_owned(),
                    (UiLocale::En, _) => {
                        "Recycle Bin operation failed; no files were permanently deleted."
                            .to_owned()
                    }
                };
                return err_outcome(msg);
            }

            let summary = summarize_paths_for_status(locale, &recycled_paths);
            match open_lib() {
                Ok(lib) => load_snapshot(
                    &lib,
                    album_id,
                    selected_is_favorites,
                    Some(summary),
                    false,
                    recycled_paths,
                ),
                Err(_) => AlbumsWorkerOutcome {
                    albums: None,
                    favorites: None,
                    active_hashes: None,
                    resolved_items: HashMap::new(),
                    selected_album_db_id: None,
                    selected_is_favorites: None,
                    status_message: Some(summary),
                    status_is_error: false,
                    recycled_paths,
                },
            }
        }
    }
}

/// UI-thread state controller backing `AlbumsView`.
pub(crate) struct AlbumsController {
    locale: UiLocale,
    library_db_path: Option<PathBuf>,
    backups_dir: Option<PathBuf>,
    index_db_path: Option<PathBuf>,
    albums: Vec<AlbumInfo>,
    id_to_token: HashMap<i64, i32>,
    token_to_id: HashMap<i32, i64>,
    next_token: i32,
    favorites_hashes: Vec<ContentHash>,
    selected_album_db_id: Option<i64>,
    selected_is_favorites: bool,
    active_hashes: Vec<ContentHash>,
    resolved_items: HashMap<ContentHash, AlbumResolvedItem>,
    selected_hashes: Vec<ContentHash>,
    status_message: String,
    status_is_error: bool,
    worker: Option<AlbumsWorkerHandle>,
    on_done: Option<AlbumsDoneCallback>,
}

impl std::fmt::Debug for AlbumsController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlbumsController")
            .field("locale", &self.locale)
            .field("album_count", &self.albums.len())
            .field("favorites_count", &self.favorites_hashes.len())
            .field("selected_is_favorites", &self.selected_is_favorites)
            .field("selected_count", &self.selected_hashes.len())
            .field("has_worker", &self.worker.is_some())
            .field("has_callback", &self.on_done.is_some())
            .finish_non_exhaustive()
    }
}

impl AlbumsController {
    pub(crate) fn new(
        locale: UiLocale,
        library_db_path: Option<PathBuf>,
        backups_dir: Option<PathBuf>,
        index_db_path: Option<PathBuf>,
    ) -> Self {
        Self {
            locale,
            library_db_path,
            backups_dir,
            index_db_path,
            albums: Vec::new(),
            id_to_token: HashMap::new(),
            token_to_id: HashMap::new(),
            next_token: 1,
            favorites_hashes: Vec::new(),
            selected_album_db_id: None,
            selected_is_favorites: true,
            active_hashes: Vec::new(),
            resolved_items: HashMap::new(),
            selected_hashes: Vec::new(),
            status_message: String::new(),
            status_is_error: false,
            worker: None,
            on_done: None,
        }
    }

    /// Configures lazy worker spawning (zero thread spawn during `--smoke-test` / `--bench-grid`).
    pub(crate) fn configure_worker(&mut self, on_done: AlbumsDoneCallback) {
        self.on_done = Some(on_done);
    }

    fn ensure_worker(&mut self) -> Option<&AlbumsWorkerHandle> {
        if self.worker.is_none()
            && let Some(cb) = self.on_done.clone()
        {
            self.worker = Some(AlbumsWorkerHandle::spawn(
                self.locale,
                self.library_db_path.clone(),
                self.backups_dir.clone(),
                self.index_db_path.clone(),
                cb,
            ));
        }
        self.worker.as_ref()
    }

    pub(crate) fn shutdown(&mut self) {
        if let Some(mut w) = self.worker.take() {
            w.shutdown();
        }
    }

    fn token_for_album(&mut self, db_id: i64) -> i32 {
        if let Some(&tok) = self.id_to_token.get(&db_id) {
            return tok;
        }
        let tok = self.next_token;
        self.next_token = self.next_token.saturating_add(1).max(1);
        self.id_to_token.insert(db_id, tok);
        self.token_to_id.insert(tok, db_id);
        tok
    }

    pub(crate) fn request_refresh(&mut self) {
        let job = AlbumJob::Refresh {
            selected_album_db_id: self.selected_album_db_id,
            selected_is_favorites: self.selected_is_favorites,
        };
        if let Some(w) = self.ensure_worker() {
            w.submit(job);
        }
    }

    pub(crate) fn select_favorites(&mut self) {
        self.selected_is_favorites = true;
        self.selected_album_db_id = None;
        self.selected_hashes.clear();
        self.status_is_error = false;
        self.status_message.clear();
        self.request_refresh();
    }

    pub(crate) fn select_album_by_token(&mut self, token: i32) {
        if token < 0 {
            self.select_favorites();
            return;
        }
        let Some(&db_id) = self.token_to_id.get(&token) else {
            return;
        };
        self.selected_is_favorites = false;
        self.selected_album_db_id = Some(db_id);
        self.selected_hashes.clear();
        self.status_is_error = false;
        self.status_message.clear();
        self.request_refresh();
    }

    pub(crate) fn create_album(&mut self, raw_name: &str) {
        let name = match validate_album_name(self.locale, raw_name) {
            Ok(n) => n,
            Err(msg) => {
                self.status_is_error = true;
                self.status_message = msg;
                return;
            }
        };
        if let Some(w) = self.ensure_worker() {
            w.submit(AlbumJob::Create { name });
        }
    }

    pub(crate) fn rename_album_by_token(&mut self, token: i32, raw_name: &str) {
        let name = match validate_album_name(self.locale, raw_name) {
            Ok(n) => n,
            Err(msg) => {
                self.status_is_error = true;
                self.status_message = msg;
                return;
            }
        };
        let db_id = if token >= 0 {
            self.token_to_id.get(&token).copied()
        } else {
            self.selected_album_db_id
        };
        let Some(id) = db_id else {
            self.status_is_error = true;
            self.status_message = match self.locale {
                UiLocale::ZhCn => "请先选择要重命名的手动相册。".to_owned(),
                UiLocale::En => "Select a manual album to rename.".to_owned(),
            };
            return;
        };
        if let Some(w) = self.ensure_worker() {
            w.submit(AlbumJob::Rename {
                album_id: id,
                new_name: name,
            });
        }
    }

    pub(crate) fn delete_album_by_token(&mut self, token: i32) {
        let db_id = if token >= 0 {
            self.token_to_id.get(&token).copied()
        } else {
            self.selected_album_db_id
        };
        let Some(id) = db_id else {
            self.status_is_error = true;
            self.status_message = match self.locale {
                UiLocale::ZhCn => "请先选择要删除的手动相册。".to_owned(),
                UiLocale::En => "Select a manual album to delete.".to_owned(),
            };
            return;
        };
        if let Some(w) = self.ensure_worker() {
            w.submit(AlbumJob::Delete { album_id: id });
        }
    }

    pub(crate) fn toggle_preview_tile(&mut self, idx: i32) {
        if idx < 0 {
            return;
        }
        let Some(&hash) = self.active_hashes.get(idx as usize) else {
            return;
        };
        if let Some(pos) = self.selected_hashes.iter().position(|h| *h == hash) {
            self.selected_hashes.remove(pos);
        } else {
            self.selected_hashes.push(hash);
        }
    }

    pub(crate) fn remove_selected_from_album(&mut self) {
        if self.selected_hashes.is_empty() {
            return;
        }
        let job = AlbumJob::RemoveItems {
            selected_is_favorites: self.selected_is_favorites,
            album_id: self.selected_album_db_id,
            hashes: self.selected_hashes.clone(),
        };
        if let Some(w) = self.ensure_worker() {
            w.submit(job);
        }
    }

    /// Sends strictly `AlbumsController`'s selected `ContentHash` entries to the
    /// OS Recycle Bin on the background worker (`C-01`).
    pub(crate) fn move_selected_to_recycle_bin(&mut self) {
        if self.selected_hashes.is_empty() {
            self.status_is_error = true;
            self.status_message = match self.locale {
                UiLocale::ZhCn => "请先选择要移至回收站的照片。".to_owned(),
                UiLocale::En => "Select one or more photos to move to Recycle Bin.".to_owned(),
            };
            return;
        }
        let job = AlbumJob::Recycle {
            selected_is_favorites: self.selected_is_favorites,
            album_id: self.selected_album_db_id,
            hashes: self.selected_hashes.clone(),
        };
        if let Some(w) = self.ensure_worker() {
            w.submit(job);
        }
    }

    /// Updates local hash bookkeeping after an in-place metadata edit re-keyed a file.
    pub(crate) fn notify_rekeyed(&mut self, old: ContentHash, new: ContentHash) {
        for h in &mut self.favorites_hashes {
            if *h == old {
                *h = new;
            }
        }
        for h in &mut self.active_hashes {
            if *h == old {
                *h = new;
            }
        }
        for h in &mut self.selected_hashes {
            if *h == old {
                *h = new;
            }
        }
        if let Some(mut item) = self.resolved_items.remove(&old) {
            item.content_hash = new;
            self.resolved_items.insert(new, item);
        }
    }

    /// Applies a completed worker result, returning any recycled file paths so the
    /// shell can evict them from the viewer and clear any active metadata target.
    pub(crate) fn apply_worker_outcome(&mut self, outcome: AlbumsWorkerOutcome) -> Vec<PathBuf> {
        if let Some(albums) = outcome.albums {
            let live_ids: std::collections::HashSet<i64> = albums.iter().map(|a| a.id).collect();
            self.id_to_token.retain(|id, _| live_ids.contains(id));
            self.token_to_id.retain(|_, id| live_ids.contains(id));
            for a in &albums {
                let _ = self.token_for_album(a.id);
            }
            self.albums = albums;
        }
        if let Some(favs) = outcome.favorites {
            self.favorites_hashes = favs;
        }
        if let Some(active) = outcome.active_hashes {
            self.selected_hashes.retain(|h| active.contains(h));
            self.active_hashes = active;
            self.resolved_items = outcome.resolved_items;
        }
        if outcome.selected_is_favorites.is_some() {
            self.selected_album_db_id = outcome.selected_album_db_id;
            self.selected_is_favorites = outcome.selected_is_favorites.unwrap_or(true);
        }
        if let Some(msg) = outcome.status_message {
            self.status_message = msg;
            self.status_is_error = outcome.status_is_error;
        }
        outcome.recycled_paths
    }

    pub(crate) fn display_name_for_hash(&self, hash: &ContentHash) -> String {
        if let Some(item) = self.resolved_items.get(hash)
            && let Some(name) = item.abs_path.file_name()
        {
            return name.to_string_lossy().into_owned();
        }
        let b = &hash.0;
        format!("{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])
    }

    fn build_confirm_target_label(&self) -> String {
        if self.selected_hashes.is_empty() {
            return String::new();
        }
        let names: Vec<String> = self
            .selected_hashes
            .iter()
            .take(3)
            .map(|h| self.display_name_for_hash(h))
            .collect();
        let count = self.selected_hashes.len();
        let suffix = if count > 3 { "…" } else { "" };
        match self.locale {
            UiLocale::ZhCn => format!("{count} 项：{}{suffix}", names.join("、")),
            UiLocale::En => format!("{count} item(s): {}{suffix}", names.join(", ")),
        }
    }

    pub(crate) fn build_ui_snapshot(&self) -> AlbumsUiSnapshot {
        let albums: Vec<AlbumRowDto> = self
            .albums
            .iter()
            .filter_map(|a| {
                let tok = *self.id_to_token.get(&a.id)?;
                Some(AlbumRowDto {
                    id: tok,
                    name: a.name.clone(),
                    item_count: a.item_count.min(i32::MAX as u64) as i32,
                    is_favorites: false,
                })
            })
            .collect();

        let (selected_album_id, selected_album_name, selected_album_count) =
            if self.selected_is_favorites {
                (
                    -1,
                    match self.locale {
                        UiLocale::ZhCn => "收藏".to_owned(),
                        UiLocale::En => "Favorites".to_owned(),
                    },
                    self.favorites_hashes.len().min(i32::MAX as usize) as i32,
                )
            } else if let Some(sel_db_id) = self.selected_album_db_id
                && let Some(a) = self.albums.iter().find(|a| a.id == sel_db_id)
                && let Some(&tok) = self.id_to_token.get(&a.id)
            {
                (
                    tok,
                    a.name.clone(),
                    a.item_count.min(i32::MAX as u64) as i32,
                )
            } else {
                (-1, String::new(), 0)
            };

        let preview_tiles: Vec<AlbumPreviewDto> = self
            .active_hashes
            .iter()
            .enumerate()
            .map(|(idx, hash)| AlbumPreviewDto {
                index: idx.min(i32::MAX as usize) as i32,
                label: self.display_name_for_hash(hash),
                selected: self.selected_hashes.contains(hash),
            })
            .collect();

        AlbumsUiSnapshot {
            albums,
            selected_album_id,
            selected_album_name,
            selected_album_count,
            selected_is_favorites: self.selected_is_favorites,
            favorites_count: self.favorites_hashes.len().min(i32::MAX as usize) as i32,
            selected_item_count: self.selected_hashes.len().min(i32::MAX as usize) as i32,
            preview_tiles,
            confirm_target_label: self.build_confirm_target_label(),
            status_message: self.status_message.clone(),
            status_is_error: self.status_is_error,
        }
    }
}

impl Drop for AlbumsController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn validate_album_name(locale: UiLocale, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(match locale {
            UiLocale::ZhCn => "相册名称不能为空。".to_owned(),
            UiLocale::En => "Album name cannot be empty.".to_owned(),
        });
    }
    if trimmed.chars().count() > MAX_ALBUM_NAME_CHARS {
        return Err(match locale {
            UiLocale::ZhCn => format!("相册名称不能超过 {MAX_ALBUM_NAME_CHARS} 个字符。"),
            UiLocale::En => {
                format!("Album name must be {MAX_ALBUM_NAME_CHARS} characters or fewer.")
            }
        });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(match locale {
            UiLocale::ZhCn => "相册名称不能包含控制字符。".to_owned(),
            UiLocale::En => "Album name cannot contain control characters.".to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

fn summarize_paths_for_status(locale: UiLocale, paths: &[PathBuf]) -> String {
    let count = paths.len();
    let sample = paths
        .first()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match locale {
        UiLocale::ZhCn if count == 1 => format!("已将“{sample}”移至回收站。"),
        UiLocale::ZhCn => format!("已将 {count} 个文件（含“{sample}”）移至回收站。"),
        UiLocale::En if count == 1 => format!("Moved \"{sample}\" to Recycle Bin."),
        UiLocale::En => format!("Moved {count} file(s) (incl. \"{sample}\") to Recycle Bin."),
    }
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("albumen-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("mkdir");
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn name_validation_uses_char_count_and_rejects_control_chars() {
        let cjk_200 = "光".repeat(200);
        let cjk_201 = "光".repeat(201);
        assert!(validate_album_name(UiLocale::ZhCn, &cjk_200).is_ok());
        assert!(validate_album_name(UiLocale::ZhCn, &cjk_201).is_err());
        assert!(validate_album_name(UiLocale::En, "Bad\nName").is_err());
        assert!(validate_album_name(UiLocale::En, "   ").is_err());
    }

    #[test]
    fn album_job_round_trip_and_stable_tokens_and_recycle_isolation() {
        let dir = TempDir::new("albums-w3b");
        let db = dir.0.join("data/library.db");
        let bk = dir.0.join("backups");

        let created = execute_album_job(
            UiLocale::En,
            Some(&db),
            Some(&bk),
            None,
            AlbumJob::Create {
                name: "Kyoto 2026".to_owned(),
            },
        );
        let mut ctrl =
            AlbumsController::new(UiLocale::En, Some(db.clone()), Some(bk.clone()), None);
        assert!(ctrl.apply_worker_outcome(created).is_empty());
        let snap1 = ctrl.build_ui_snapshot();
        assert_eq!(snap1.albums.len(), 1);
        let tok1 = snap1.albums[0].id;
        assert!(tok1 >= 1);

        let renamed = execute_album_job(
            UiLocale::En,
            Some(&db),
            Some(&bk),
            None,
            AlbumJob::Rename {
                album_id: ctrl.selected_album_db_id.unwrap(),
                new_name: "Japan Spring".to_owned(),
            },
        );
        let _ = ctrl.apply_worker_outcome(renamed);
        let snap2 = ctrl.build_ui_snapshot();
        assert_eq!(snap2.albums[0].id, tok1);
        assert_eq!(snap2.selected_album_name, "Japan Spring");

        // Recycle with empty selection must error without touching disk.
        ctrl.move_selected_to_recycle_bin();
        assert!(ctrl.build_ui_snapshot().status_is_error);

        let deleted = execute_album_job(
            UiLocale::En,
            Some(&db),
            Some(&bk),
            None,
            AlbumJob::Delete {
                album_id: ctrl.selected_album_db_id.unwrap(),
            },
        );
        let _ = ctrl.apply_worker_outcome(deleted);
        let snap3 = ctrl.build_ui_snapshot();
        assert!(snap3.albums.is_empty());
        assert!(snap3.selected_is_favorites);
    }
}
