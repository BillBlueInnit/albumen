use std::thread::{self, JoinHandle};

use albumen_model::{FileId, FileStatus, ItemRecord, ThumbLocation, ThumbTier, VolumeId};
use crossbeam_channel::{Sender, bounded};
use rusqlite::Connection;

use crate::DbError;
use crate::index::{
    IndexDb, ItemSearchMeta, mark_deleted_in_dir_conn, mark_poisoned_batch_conn,
    mark_poisoned_conn, mark_subdir_deleted_conn, mark_volume_online_conn, update_item_dhash_conn,
    update_item_search_meta_conn, update_item_status_conn, update_thumb_location_conn,
    upsert_dirs_conn, upsert_items_conn, upsert_volume_conn,
};

const MAX_BATCH_COMMANDS: usize = 256;
const WRITER_CHANNEL_CAPACITY: usize = 1024;

/// Write command sent to the dedicated single-writer thread for `index.db`.
#[derive(Debug)]
pub enum DbWriteCmd {
    /// Retain row IDs so an outstanding selection can never refer to a new file.
    RetireRoot(VolumeId),
    UpsertVolume {
        volume_key: String,
        mount_point: String,
        fs_type: Option<String>,
        last_seen_ms: i64,
        is_online: bool,
        reply: Sender<Result<VolumeId, DbError>>,
    },
    MarkVolumeOnline {
        volume_id: VolumeId,
        is_online: bool,
        last_seen_ms: i64,
    },
    UpsertDirs {
        volume_id: VolumeId,
        dirs: Vec<(String, i64)>,
    },
    UpsertItems {
        items: Vec<ItemRecord>,
    },
    MarkDeletedInDir {
        volume_id: VolumeId,
        rel_dir: String,
        present_rel_paths: Vec<String>,
    },
    MarkSubdirDeleted {
        volume_id: VolumeId,
        rel_dir_prefix: String,
    },
    UpdateThumbLocation {
        file_id: FileId,
        tier: ThumbTier,
        location: ThumbLocation,
    },
    UpdateItemStatus {
        file_id: FileId,
        status: FileStatus,
    },
    UpdateItemDhash {
        id: FileId,
        dhash: u64,
    },
    UpdateVideo {
        id: FileId,
        width: u32,
        height: u32,
        duration_ms: Option<i64>,
        codec: String,
        created_ms: Option<i64>,
    },
    UpdateItemSearchMeta {
        id: FileId,
        meta: ItemSearchMeta,
    },
    MarkPoisoned {
        volume_id: VolumeId,
        rel_path: String,
        file_size: u64,
        mtime_ns: i64,
    },
    MarkPoisonedBatch {
        entries: Vec<(VolumeId, String, u64, i64)>,
    },
    Flush {
        reply: Sender<Result<(), DbError>>,
    },
    Shutdown,
}

/// Handle to the dedicated single SQLite writer thread (ADR 0012).
#[derive(Debug)]
pub struct DbWriterHandle {
    tx: Sender<DbWriteCmd>,
    thread: Option<JoinHandle<Result<(), DbError>>>,
}

impl DbWriterHandle {
    /// Spawns the dedicated `albumen-db-writer` thread taking ownership of `db`
    /// with a bounded channel (`WRITER_CHANNEL_CAPACITY`) for backpressure.
    pub fn spawn(db: IndexDb) -> Result<Self, DbError> {
        let (tx, rx) = bounded::<DbWriteCmd>(WRITER_CHANNEL_CAPACITY);
        let thread = thread::Builder::new()
            .name("albumen-db-writer".to_owned())
            .spawn(move || writer_loop(db, &rx))?;
        Ok(Self {
            tx,
            thread: Some(thread),
        })
    }

    /// Returns a cloneable sender for submitting batched writes from workers.
    pub fn sender(&self) -> Sender<DbWriteCmd> {
        self.tx.clone()
    }

    /// Enqueues a write command, applying backpressure if the queue is full.
    pub fn send(&self, cmd: DbWriteCmd) -> Result<(), DbError> {
        self.tx.send(cmd).map_err(|_| DbError::WriterStopped)
    }

    /// Waits until all previously queued commands have committed to disk.
    pub fn flush(&self) -> Result<(), DbError> {
        let (reply_tx, reply_rx) = bounded(1);
        self.send(DbWriteCmd::Flush { reply: reply_tx })?;
        reply_rx.recv().map_err(|_| DbError::WriterStopped)?
    }

    /// Requests writer shutdown, drains and commits all queued commands, and joins the thread.
    pub fn shutdown(mut self) -> Result<(), DbError> {
        let _ = self.tx.send(DbWriteCmd::Shutdown);
        if let Some(handle) = self.thread.take() {
            match handle.join() {
                Ok(res) => res,
                Err(_) => Err(DbError::WriterPanicked),
            }
        } else {
            Ok(())
        }
    }
}

impl Drop for DbWriterHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(DbWriteCmd::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn writer_loop(
    mut db: IndexDb,
    rx: &crossbeam_channel::Receiver<DbWriteCmd>,
) -> Result<(), DbError> {
    let mut batch = Vec::with_capacity(MAX_BATCH_COMMANDS);
    let mut draining_after_shutdown = false;

    loop {
        if batch.is_empty() {
            if draining_after_shutdown {
                match rx.try_recv() {
                    Ok(cmd) => batch.push(cmd),
                    Err(_) => break,
                }
            } else {
                match rx.recv() {
                    Ok(cmd) => batch.push(cmd),
                    Err(_) => break,
                }
            }
        }

        while batch.len() < MAX_BATCH_COMMANDS {
            match rx.try_recv() {
                Ok(cmd) => batch.push(cmd),
                Err(_) => break,
            }
        }

        if let Err(err) = apply_batch(&mut db, &mut batch, &mut draining_after_shutdown) {
            // Isolate failing commands individually so one bad write never kills
            // the writer thread permanently while preserving SQLite error codes.
            let drained = std::mem::take(&mut batch);
            if drained.len() <= 1 {
                for cmd in drained {
                    reply_error_to_cmd(cmd, &err);
                }
            } else {
                for cmd in drained {
                    apply_single_isolated(&mut db, cmd, &mut draining_after_shutdown);
                }
            }
        } else {
            batch.clear();
        }
    }
    Ok(())
}

fn apply_batch(
    db: &mut IndexDb,
    batch: &mut [DbWriteCmd],
    draining_after_shutdown: &mut bool,
) -> Result<(), DbError> {
    let mut pending_flushes = Vec::new();
    let mut pending_vols = Vec::new();
    let mut saw_shutdown = false;

    {
        let tx = db.begin_immediate()?;
        for cmd in batch.iter() {
            match cmd {
                DbWriteCmd::UpsertVolume {
                    volume_key,
                    mount_point,
                    fs_type,
                    last_seen_ms,
                    is_online,
                    reply,
                } => {
                    let res = upsert_volume_conn(
                        &tx,
                        volume_key,
                        mount_point,
                        fs_type.as_deref(),
                        *last_seen_ms,
                        *is_online,
                    )?;
                    pending_vols.push((reply.clone(), res));
                }
                DbWriteCmd::Flush { reply } => pending_flushes.push(reply.clone()),
                DbWriteCmd::Shutdown => saw_shutdown = true,
                other => execute_non_reply_cmd(&tx, other)?,
            }
        }
        tx.commit().map_err(crate::map_sqlite)?;
    }

    if saw_shutdown {
        *draining_after_shutdown = true;
    }
    for (reply, vol_id) in pending_vols {
        let _ = reply.send(Ok(vol_id));
    }
    for reply in pending_flushes {
        let _ = reply.send(Ok(()));
    }
    Ok(())
}

fn apply_single_isolated(db: &mut IndexDb, cmd: DbWriteCmd, draining_after_shutdown: &mut bool) {
    match cmd {
        DbWriteCmd::Shutdown => {
            *draining_after_shutdown = true;
        }
        DbWriteCmd::Flush { reply } => {
            let _ = reply.send(Ok(()));
        }
        DbWriteCmd::UpsertVolume {
            volume_key,
            mount_point,
            fs_type,
            last_seen_ms,
            is_online,
            reply,
        } => {
            let res = db.begin_immediate().and_then(|tx| {
                let id = upsert_volume_conn(
                    &tx,
                    &volume_key,
                    &mount_point,
                    fs_type.as_deref(),
                    last_seen_ms,
                    is_online,
                )?;
                tx.commit().map_err(crate::map_sqlite)?;
                Ok(id)
            });
            let _ = reply.send(res);
        }
        other => {
            let _ = db.begin_immediate().and_then(|tx| {
                execute_non_reply_cmd(&tx, &other)?;
                tx.commit().map_err(crate::map_sqlite)
            });
        }
    }
}

fn execute_non_reply_cmd(conn: &Connection, cmd: &DbWriteCmd) -> Result<(), DbError> {
    match cmd {
        DbWriteCmd::RetireRoot(volume) => {
            conn.execute(
                "UPDATE files SET status=?1 WHERE volume_id=?2",
                rusqlite::params![
                    crate::schema::file_status_to_i64(FileStatus::Missing),
                    volume.0
                ],
            )
            .map_err(crate::map_sqlite)?;
            conn.execute("DELETE FROM dirs WHERE volume_id=?1", [volume.0])
                .map_err(crate::map_sqlite)?;
            conn.execute(
                "UPDATE volumes SET is_online=0,mount_point='' WHERE id=?1",
                [volume.0],
            )
            .map_err(crate::map_sqlite)?;
            Ok(())
        }
        DbWriteCmd::MarkVolumeOnline {
            volume_id,
            is_online,
            last_seen_ms,
        } => mark_volume_online_conn(conn, *volume_id, *is_online, *last_seen_ms),
        DbWriteCmd::UpsertDirs { volume_id, dirs } => upsert_dirs_conn(conn, *volume_id, dirs),
        DbWriteCmd::UpsertItems { items } => {
            let _ = upsert_items_conn(conn, items)?;
            Ok(())
        }
        DbWriteCmd::MarkDeletedInDir {
            volume_id,
            rel_dir,
            present_rel_paths,
        } => {
            let _ = mark_deleted_in_dir_conn(conn, *volume_id, rel_dir, present_rel_paths)?;
            Ok(())
        }
        DbWriteCmd::MarkSubdirDeleted {
            volume_id,
            rel_dir_prefix,
        } => {
            let _ = mark_subdir_deleted_conn(conn, *volume_id, rel_dir_prefix)?;
            Ok(())
        }
        DbWriteCmd::UpdateThumbLocation {
            file_id,
            tier,
            location,
        } => update_thumb_location_conn(conn, *file_id, *tier, *location),
        DbWriteCmd::UpdateItemStatus { file_id, status } => {
            update_item_status_conn(conn, *file_id, *status)
        }
        DbWriteCmd::UpdateVideo {
            id,
            width,
            height,
            duration_ms,
            codec,
            created_ms,
        } => {
            conn.execute("UPDATE files SET width=?2,height=?3,duration_ms=?4,video_codec=?5,video_created_ms=?6,
                local_wall_ms=COALESCE(?6,local_wall_ms),utc_sort_ms=COALESCE(?6,utc_sort_ms),
                time_source=CASE WHEN ?6 IS NULL THEN time_source ELSE ?7 END WHERE id=?1",
                rusqlite::params![id.0,width,height,duration_ms,codec,created_ms,crate::schema::time_source_to_i64(albumen_model::TimeSource::Container)]).map_err(crate::map_sqlite)?;
            Ok(())
        }
        DbWriteCmd::UpdateItemDhash { id, dhash } => {
            update_item_dhash_conn(conn, *id, Some(*dhash))
        }
        DbWriteCmd::UpdateItemSearchMeta { id, meta } => {
            update_item_search_meta_conn(conn, *id, meta)
        }
        DbWriteCmd::MarkPoisoned {
            volume_id,
            rel_path,
            file_size,
            mtime_ns,
        } => {
            let _ = mark_poisoned_conn(conn, *volume_id, rel_path, *file_size, *mtime_ns)?;
            Ok(())
        }
        DbWriteCmd::MarkPoisonedBatch { entries } => {
            let _ = mark_poisoned_batch_conn(conn, entries)?;
            Ok(())
        }
        DbWriteCmd::UpsertVolume { .. } | DbWriteCmd::Flush { .. } | DbWriteCmd::Shutdown => Ok(()),
    }
}

fn reply_error_to_cmd(cmd: DbWriteCmd, err: &DbError) {
    match cmd {
        DbWriteCmd::UpsertVolume { reply, .. } => {
            let _ = reply.send(Err(clone_error(err)));
        }
        DbWriteCmd::Flush { reply } => {
            let _ = reply.send(Err(clone_error(err)));
        }
        _ => {}
    }
}

fn clone_error(err: &DbError) -> DbError {
    match err {
        DbError::SchemaTooNew {
            db_version,
            binary_version,
        } => DbError::SchemaTooNew {
            db_version: *db_version,
            binary_version: *binary_version,
        },
        DbError::MissingMigration { from, to } => DbError::MissingMigration {
            from: *from,
            to: *to,
        },
        DbError::Sqlite { message, code } => DbError::Sqlite {
            message: message.clone(),
            code: *code,
        },
        DbError::Io(io_err) => DbError::Io(std::io::Error::new(io_err.kind(), io_err.to_string())),
        DbError::InvalidPath => DbError::InvalidPath,
        DbError::WriterStopped => DbError::WriterStopped,
        DbError::WriterPanicked => DbError::WriterPanicked,
    }
}
