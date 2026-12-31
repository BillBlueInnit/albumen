//! Takes back the space of thumbnails that nobody needs any more (ADR 0010).
//!
//! Pack files only grow, so the picture of a photo that was deleted or changed stays in them.
//! What is still in use is copied to a new pack, and the old one goes away. At no point does the
//! index on disk refer to something that is not there: copies are synced before it learns about
//! them, and it is synced itself before a pack is deleted.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};

use albumen_db::{DbWriteCmd, ThumbMove};
use albumen_model::{PackId, ThumbLocation, ThumbTier};
use albumen_thumb::{PACK_HEADER_LEN, ThumbError, list_packs, pack_filename};

use super::{EngineError, HeadlessEngine};

/// Less than this is not worth the work.
pub(crate) const LEAST_WASTE: u64 = 4 * 1024 * 1024;
/// Packs that are copied before the old ones are deleted. For that long, both take up space.
const PACKS_AT_ONCE: usize = 4;
/// Thumbnails between two commits, about 8 MB. A scan or the end of the program waits for them.
const MOVES_AT_ONCE: usize = 256;

impl HeadlessEngine {
    /// Copies what is in use out of packs of which 30 % and `least_waste` bytes are not. Returns
    /// whether thumbnails have moved, and then there may be more to do. The old packs stay until
    /// [`Self::remove_unused_packs`], as the interface may still look there.
    pub(crate) fn compact_packs(
        &self,
        least_waste: u64,
        stop: &AtomicBool,
    ) -> Result<bool, EngineError> {
        let writer = self.writer()?;
        writer.send(DbWriteCmd::ForgetMissingThumbs)?;
        writer.flush()?;
        let packs = list_packs(&self.config.paths.thumbs_dir(), ThumbTier::Grid)?;
        let sizes: HashMap<PackId, u64> = packs.iter().copied().collect();
        let mut in_use = self.read_index(|index| index.grid_packs())?;
        // Somebody may have emptied the folder. The next scan makes these again.
        let is_lost = |pack: &albumen_db::PackUse| {
            let size = sizes.get(&pack.id).copied().unwrap_or(0);
            (pack.end > size).then_some((pack.id, size))
        };
        let lost: Vec<_> = in_use.iter().filter_map(is_lost).collect();
        if !lost.is_empty() {
            for (pack, size) in lost {
                writer.send(DbWriteCmd::ForgetThumbsBeyond { pack, size })?;
            }
            writer.flush()?;
            in_use = self.read_index(|index| index.grid_packs())?;
        }

        let current = self.with_packs(|packs| Ok(packs.current_pack_id()))?;
        let used: HashMap<PackId, u64> = in_use.iter().map(|pack| (pack.id, pack.bytes)).collect();
        let is_wasteful = |&(id, size): &(PackId, u64)| {
            let used = used.get(&id).copied().unwrap_or(0);
            let waste = size.saturating_sub(used + PACK_HEADER_LEN as u64);
            // Those without anything in use can be deleted as they are, but not the current one.
            waste >= least_waste.max(1) && waste * 10 >= size * 3 && (used > 0 || id == current)
        };
        let wasteful: Vec<_> = packs.into_iter().filter(is_wasteful).collect();
        let wasteful = &wasteful[..wasteful.len().min(PACKS_AT_ONCE)];
        if wasteful.is_empty() {
            return Ok(false);
        }
        if wasteful.iter().any(|&(id, _)| id == current) {
            self.with_packs(|packs| packs.rotate())?;
        }
        for &(pack, _) in wasteful {
            let thumbs = self.read_index(|index| index.grid_thumbs_in(pack))?;
            let mut last = None;
            for thumbs in thumbs.chunks(MOVES_AT_ONCE) {
                if stop.load(Ordering::Acquire) {
                    return Ok(true);
                }
                let mut moves = Vec::with_capacity(thumbs.len());
                for &(id, from) in thumbs {
                    // Files with the same content may share a thumbnail.
                    let to = match last {
                        Some((known, to)) if known == from => to,
                        _ => self.copy_frame(from)?,
                    };
                    last = Some((from, to));
                    moves.push(ThumbMove { id, from, to });
                }
                self.with_packs(|packs| packs.sync_data())?;
                writer.send(DbWriteCmd::MoveThumbs(moves))?;
                writer.flush()?;
            }
        }
        Ok(true)
    }

    /// Deletes the packs that nothing refers to. The one that is written to always stays, so that
    /// a number is never used twice.
    pub(crate) fn remove_unused_packs(&self) -> Result<(), EngineError> {
        let dir = self.config.paths.thumbs_dir();
        let current = self.with_packs(|packs| Ok(packs.current_pack_id()))?;
        let in_use = self.read_index(|index| index.grid_packs())?;
        let mut unused = list_packs(&dir, ThumbTier::Grid)?;
        unused.retain(|(id, _)| *id != current && in_use.iter().all(|pack| pack.id != *id));
        // After a power cut, the index may be as it was a moment ago, but not older than this.
        if unused.is_empty() || !self.writer()?.checkpoint()? {
            return Ok(());
        }
        for (id, _) in unused {
            let _ = fs::remove_file(dir.join(pack_filename(ThumbTier::Grid, id)));
        }
        Ok(())
    }

    /// Returns `None` if the thumbnail is damaged and has to be made again.
    fn copy_frame(&self, from: ThumbLocation) -> Result<Option<ThumbLocation>, EngineError> {
        let mut frame = Vec::new();
        match self.grid_reader.read_into(from, &mut frame) {
            Ok(_) => self
                .with_packs(|packs| packs.append_encoded(&frame))
                .map(Some),
            Err(ThumbError::CorruptRecord { .. }) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn with_packs<T>(
        &self,
        work: impl FnOnce(&mut albumen_thumb::PackWriter) -> Result<T, ThumbError>,
    ) -> Result<T, EngineError> {
        let mut packs = self
            .grid_writer
            .lock()
            .map_err(|_| EngineError::LockPoisoned)?;
        Ok(work(&mut packs)?)
    }
}
