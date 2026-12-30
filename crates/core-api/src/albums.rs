//! Facade for Favorites, manual albums, and safe OS
//! Recycle Bin deletion (M2 Wave 3a, ADR 0007, ADR 0010, ADR 0020).

use std::fs;
use std::path::Path;

use albumen_db::albums::MAX_ALBUM_NAME_CHARS;
use albumen_db::{DbError, LibraryDb};
use albumen_model::ContentHash;
use thiserror::Error;

/// Plain-data album summary forwarded to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumInfo {
    pub id: i64,
    pub name: String,
    pub item_count: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Request for toggling a favorite item bound by stable [`ContentHash`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FavoriteUpdate {
    pub content_hash: ContentHash,
    pub is_favorite: bool,
}

/// Errors returned by [`AlbumsService`] operations (never leaks raw paths or `rusqlite` types).
#[derive(Debug, Error)]
pub enum AlbumsError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("refusing to move cloud placeholder, offline, symlink, or directory to Recycle Bin")]
    NotRecyclable,
    #[error("recycle bin operation failed: {0}")]
    RecycleBin(String),
    #[error("recycle bin deletion is unsupported on this platform")]
    UnsupportedPlatform,
}

/// Concrete facade over `library.db` favorites/albums and safe Recycle Bin deletion.
#[derive(Debug, Default, Clone, Copy)]
pub struct AlbumsService;

impl AlbumsService {
    /// Marks or unmarks an item as a favorite (survives file moves/renames via `ContentHash`).
    pub fn set_favorite(
        library: &mut LibraryDb,
        update: FavoriteUpdate,
        added_at_ms: i64,
    ) -> Result<(), AlbumsError> {
        library.set_favorite(update.content_hash, update.is_favorite, added_at_ms)?;
        Ok(())
    }

    /// Creates a manual album and returns its row ID.
    pub fn create_album(
        library: &mut LibraryDb,
        name: &str,
        now_ms: i64,
    ) -> Result<i64, AlbumsError> {
        let trimmed = validate_album_name(name)?;
        Ok(library.create_album(trimmed, now_ms)?)
    }

    /// Renames a manual album; returns `false` if it does not exist.
    pub fn rename_album(
        library: &mut LibraryDb,
        album_id: i64,
        new_name: &str,
        now_ms: i64,
    ) -> Result<bool, AlbumsError> {
        let trimmed = validate_album_name(new_name)?;
        Ok(library.rename_album(album_id, trimmed, now_ms)?)
    }

    /// Deletes a manual album without deleting user media files.
    pub fn delete_album(library: &mut LibraryDb, album_id: i64) -> Result<bool, AlbumsError> {
        Ok(library.delete_album(album_id)?)
    }

    /// Adds content-hash items to `album_id`, ignoring duplicates.
    pub fn add_album_items(
        library: &mut LibraryDb,
        album_id: i64,
        items: &[ContentHash],
        added_at_ms: i64,
    ) -> Result<usize, AlbumsError> {
        Ok(library.add_album_items(album_id, items, added_at_ms)?)
    }

    /// Removes content-hash items from `album_id`.
    pub fn remove_album_items(
        library: &mut LibraryDb,
        album_id: i64,
        items: &[ContentHash],
        now_ms: i64,
    ) -> Result<usize, AlbumsError> {
        Ok(library.remove_album_items(album_id, items, now_ms)?)
    }

    /// Lists all manual albums with item counts.
    pub fn list_albums(library: &LibraryDb) -> Result<Vec<AlbumInfo>, AlbumsError> {
        Ok(library
            .list_albums()?
            .into_iter()
            .map(|a| AlbumInfo {
                id: a.id,
                name: a.name,
                item_count: a.item_count,
                created_at_ms: a.created_at_ms,
                updated_at_ms: a.updated_at_ms,
            })
            .collect())
    }

    /// Sends regular local files to the OS Recycle Bin via `IFileOperation`
    /// (`FOF_ALLOWUNDO`) on Windows, or to the trash on Linux and macOS.
    ///
    /// Rejects cloud placeholders, symlinks/reparse points, directories,
    /// nonexistent paths, and relative/empty/NUL paths upfront **without**
    /// opening or hydrating files. Never permanently deletes files silently,
    /// and preserves album membership links in `library.db` until removed.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub fn move_items_to_recycle_bin(paths: &[&Path]) -> Result<(), AlbumsError> {
        if paths.is_empty() {
            return Ok(());
        }
        for path in paths {
            validate_recyclable_local_file(path)?;
        }
        #[cfg(windows)]
        let moved = albumen_platform_win::file_ops::move_to_recycle_bin(paths);
        #[cfg(target_os = "linux")]
        let moved = albumen_platform_linux::trash::move_to_trash(paths);
        #[cfg(target_os = "macos")]
        let moved = albumen_platform_mac::trash::move_to_trash(paths);
        moved.map_err(|err| AlbumsError::RecycleBin(err.to_string()))
    }

    /// Stub for platforms without a trash backend.
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    pub fn move_items_to_recycle_bin(paths: &[&Path]) -> Result<(), AlbumsError> {
        if paths.is_empty() {
            return Ok(());
        }
        for path in paths {
            validate_recyclable_local_file(path)?;
        }
        Err(AlbumsError::UnsupportedPlatform)
    }
}

fn validate_album_name(name: &str) -> Result<&str, AlbumsError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(AlbumsError::InvalidInput(
            "album name cannot be empty".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_ALBUM_NAME_CHARS {
        return Err(AlbumsError::InvalidInput(format!(
            "album name exceeds maximum length of {MAX_ALBUM_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(AlbumsError::InvalidInput(
            "album name cannot contain control characters".to_owned(),
        ));
    }
    Ok(trimmed)
}

pub(crate) fn safe_ancestors(path: &Path) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let mut dir = std::path::PathBuf::new();
    for part in path.parent().into_iter().flat_map(Path::components) {
        dir.push(part);
        if !dir.is_absolute() {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            return false;
        };
        if !meta.is_dir() || meta.is_symlink() {
            return false;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x0400 != 0 {
                return false;
            }
        }
    }
    true
}

pub(crate) fn validate_recyclable_local_file(path: &Path) -> Result<(), AlbumsError> {
    if !safe_ancestors(path) {
        return Err(AlbumsError::NotRecyclable);
    }
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.is_empty() || raw.contains(&0) || !path.is_absolute() {
        return Err(AlbumsError::NotRecyclable);
    }
    let meta = fs::symlink_metadata(path).map_err(|_| AlbumsError::NotRecyclable)?;
    if !meta.is_file() {
        return Err(AlbumsError::NotRecyclable);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        let attrs = meta.file_attributes();
        if albumen_scan::is_cloud_placeholder_attrs(attrs)
            || (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return Err(AlbumsError::NotRecyclable);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn facade_round_trips_albums_validates_names_and_guards_recycle_bin() {
        let tmp = TempDir::new().unwrap();
        let mut lib = LibraryDb::open(
            &tmp.path().join("data/library.db"),
            &tmp.path().join("backups"),
        )
        .unwrap();
        let h = ContentHash([3u8; 32]);

        assert!(matches!(
            AlbumsService::create_album(&mut lib, "   ", 10),
            Err(AlbumsError::InvalidInput(_))
        ));
        assert!(matches!(
            AlbumsService::create_album(&mut lib, &"a".repeat(201), 10),
            Err(AlbumsError::InvalidInput(_))
        ));
        assert!(matches!(
            AlbumsService::create_album(&mut lib, "line\nbreak", 10),
            Err(AlbumsError::InvalidInput(_))
        ));

        AlbumsService::set_favorite(
            &mut lib,
            FavoriteUpdate {
                content_hash: h,
                is_favorite: true,
            },
            10,
        )
        .unwrap();
        assert!(lib.is_favorite(h).unwrap());

        let id = AlbumsService::create_album(&mut lib, "Favorites Backup", 20).unwrap();
        assert_eq!(
            AlbumsService::add_album_items(&mut lib, id, &[h], 25).unwrap(),
            1
        );
        assert_eq!(AlbumsService::list_albums(&lib).unwrap()[0].item_count, 1);
        assert_eq!(lib.list_album_items(id).unwrap(), vec![h]);
        assert!(AlbumsService::move_items_to_recycle_bin(&[]).is_ok());

        // Reject directory, relative path, and nonexistent path upfront.
        assert!(matches!(
            AlbumsService::move_items_to_recycle_bin(&[tmp.path()]),
            Err(AlbumsError::NotRecyclable)
        ));
        assert!(matches!(
            AlbumsService::move_items_to_recycle_bin(&[Path::new("rel.jpg")]),
            Err(AlbumsError::NotRecyclable)
        ));
        assert!(matches!(
            AlbumsService::move_items_to_recycle_bin(&[&tmp.path().join("missing.jpg")]),
            Err(AlbumsError::NotRecyclable)
        ));
    }
}
