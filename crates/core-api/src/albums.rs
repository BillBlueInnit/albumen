//! Facade for Favorites, folder albums, and safe OS
//! Recycle Bin deletion (M2 Wave 3a, ADR 0007, ADR 0010, ADR 0020).

use std::fs;
use std::path::Path;

use albumen_db::{DbError, LibraryDb};
use albumen_model::ContentHash;
use thiserror::Error;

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

    /// Sends regular local files to the OS Recycle Bin via `IFileOperation`
    /// (`FOF_ALLOWUNDO`) on Windows, or to the trash on Linux and macOS.
    ///
    /// Rejects cloud placeholders, symlinks/reparse points, directories,
    /// nonexistent paths, and relative/empty/NUL paths upfront **without**
    /// opening or hydrating files. Never permanently deletes files silently,
    /// and leaves favorite records intact.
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

fn rename_exclusive(old: &Path, new: &Path) -> Result<(), crate::EditError> {
    #[cfg(windows)]
    let moved = albumen_platform_win::file_ops::rename_directory_new(old, new);
    #[cfg(target_os = "linux")]
    let moved = albumen_platform_linux::rename_exclusive(old, new);
    #[cfg(target_os = "macos")]
    let moved = albumen_platform_mac::rename_exclusive(old, new);
    moved.map_err(|_| {
        if new.try_exists().unwrap_or(false) {
            crate::EditError::NameTaken
        } else {
            crate::EditError::Storage
        }
    })
}

fn directory_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !name.is_empty()
        && name == name.trim()
        && !name.ends_with('.')
        && name.encode_utf16().count() <= 255
        && !name
            .chars()
            .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
        && !matches!(
            base.as_str(),
            "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
        )
        && !["COM", "LPT"].iter().any(|p| {
            base.strip_prefix(p)
                .is_some_and(|s| s.chars().count() == 1 && "0123456789¹²³".contains(s))
        })
}

/// Rename only a known, online directory. A root move has to commit its
/// configuration too. Never overwrite a directory during rollback.
pub fn rename_folder(
    album: &crate::AlbumSummary,
    name: &str,
    config: &Path,
) -> Result<std::path::PathBuf, crate::EditError> {
    use crate::EditError::{InvalidName, Storage};
    use crate::settings::{load_settings, save_settings};
    use std::path::Component;
    let old = &album.path;
    if !directory_name(name) || old.file_name().is_none() {
        return Err(InvalidName);
    }
    if album.offline {
        return Err(Storage);
    }
    let real_root = albumen_scan::resolve_user_root(&album.root).map_err(|_| Storage)?;
    let rel = old
        .strip_prefix(&album.root)
        .or_else(|_| old.strip_prefix(&real_root))
        .map_err(|_| Storage)?;
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(Storage);
    }
    let real_old = if rel.as_os_str().is_empty() {
        real_root.clone()
    } else {
        real_root.join(rel)
    };
    if real_old.file_name().is_none() {
        return Err(Storage);
    }
    let config_abs =
        albumen_scan::strip_verbatim_prefix(std::path::absolute(config).map_err(|_| Storage)?);
    let config_resolved = std::fs::canonicalize(&config_abs)
        .ok()
        .map(albumen_scan::strip_verbatim_prefix)
        .or_else(|| albumen_scan::resolve_path_lexical(&config_abs))
        .unwrap_or_else(|| config_abs.clone());
    if config_abs.starts_with(&real_old)
        || config_resolved.starts_with(&real_old)
        || !safe_ancestors(&real_old.join("child"))
        || crate::metadata_api::probe_is_cloud_placeholder(&real_old).unwrap_or(true)
    {
        return Err(Storage);
    }
    let resolve_root = |path: &Path| {
        albumen_scan::resolve_user_root(path)
            .ok()
            .or_else(|| albumen_scan::resolve_path_lexical(path))
    };
    let mut settings = load_settings(config).map_err(|_| Storage)?.settings;
    if !settings
        .library_roots
        .iter()
        .any(|p| p == &real_root || resolve_root(p).as_ref() == Some(&real_root))
    {
        return Err(Storage);
    }
    let new = real_old.with_file_name(name);
    if real_old == new {
        return Ok(new);
    }
    if new.try_exists().map_err(|_| Storage)?
        || settings.library_roots.iter().any(|p| {
            let resolved = resolve_root(p);
            p == &new
                || p.starts_with(&new)
                || resolved
                    .as_ref()
                    .is_some_and(|rp| rp == &new || rp.starts_with(&new))
        })
    {
        return Err(crate::EditError::NameTaken);
    }
    let previous = settings.library_roots.clone();
    for root in &mut settings.library_roots {
        let candidate = resolve_root(root);
        if let Some(suffix) = candidate
            .as_deref()
            .and_then(|rp| rp.strip_prefix(&real_old).ok())
            .or_else(|| root.strip_prefix(&real_old).ok())
        {
            *root = if suffix.as_os_str().is_empty() {
                new.clone()
            } else {
                new.join(suffix)
            };
        }
    }
    rename_exclusive(&real_old, &new)?;
    if previous != settings.library_roots && save_settings(config, &settings).is_err() {
        if rename_exclusive(&new, &real_old).is_err() {
            return Err(crate::EditError::Recovery);
        }
        return Err(Storage);
    }
    Ok(new)
}

#[cfg(test)]
#[test]
fn folder_album_rename_is_exclusive_and_updates_roots() {
    use crate::settings::{AppSettings, load_settings, save_settings};
    let temp = tempfile::tempdir().unwrap();
    let base = albumen_scan::resolve_user_root(temp.path()).unwrap();
    let old = base.join("trip");
    let new = base.join("journey");
    let config = base.join("config.toml");
    fs::create_dir_all(old.join("day")).unwrap();
    fs::File::create(old.join("day").join("picture.jpg")).unwrap();
    let mut settings = AppSettings::default();
    settings.library_roots.push(old.clone());
    save_settings(&config, &settings).unwrap();
    let album = crate::AlbumSummary {
        root: old.clone(),
        path: old.clone(),
        name: "trip".into(),
        offline: false,
        id: 1,
        count: 1,
        cover: None,
    };
    for invalid in [
        "",
        "..",
        ".",
        "file/child",
        "a\\b",
        "NUL",
        "Lpt1.jpg",
        "a.",
        "C:drive",
        "con",
        "foo ",
    ] {
        assert_eq!(
            rename_folder(&album, invalid, &config),
            Err(crate::EditError::InvalidName)
        );
    }
    assert!(
        safe_ancestors(&old.join("child")),
        "plain directory ancestry"
    );
    assert_eq!(
        load_settings(&config)
            .unwrap()
            .settings
            .library_roots
            .as_slice(),
        std::slice::from_ref(&old)
    );
    fs::create_dir(&new).unwrap();
    assert_eq!(
        rename_folder(&album, "journey", &config),
        Err(crate::EditError::NameTaken)
    );
    assert!(old.join("day").join("picture.jpg").is_file());
    fs::remove_dir(&new).unwrap();
    rename_folder(&album, "journey", &config).unwrap();
    assert!(new.join("day").join("picture.jpg").is_file());
    assert_eq!(
        load_settings(&config).unwrap().settings.library_roots,
        [new]
    );
}

pub(crate) fn safe_ancestors(path: &Path) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    // Use each original path verbatim. Reassembling the components of
    // an extended Windows path can lose its drive or UNC prefix.
    for dir in path
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.file_name().is_some())
    {
        let Ok(meta) = fs::symlink_metadata(dir) else {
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
    fn favorites_and_recycle_guards() {
        let tmp = TempDir::new().unwrap();
        let mut lib = LibraryDb::open(
            &tmp.path().join("data/library.db"),
            &tmp.path().join("backups"),
        )
        .unwrap();
        let h = ContentHash([3u8; 32]);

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

    #[cfg(unix)]
    #[test]
    fn rename_and_recycle_handle_symlinked_roots_and_block_interior_symlinks() {
        use crate::settings::{AppSettings, load_settings, save_settings};
        use std::os::unix::fs::symlink;

        let tmp_dir = TempDir::new().unwrap();
        let base = albumen_scan::resolve_user_root(tmp_dir.path()).unwrap();
        let real_parent = base.join("real-parent");
        let real_root = real_parent.join("trip");
        let outside = base.join("outside");
        fs::create_dir_all(real_root.join("day")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::File::create(real_root.join("day/picture.jpg")).unwrap();
        fs::File::create(outside.join("secret.jpg")).unwrap();

        let anc_link = base.join("anc-link");
        symlink(&real_parent, &anc_link).unwrap();
        let root_link = anc_link.join("trip");
        symlink(&outside, real_root.join("evil_dir")).unwrap();
        symlink(outside.join("secret.jpg"), real_root.join("evil.jpg")).unwrap();

        // Config saved with symlinked root path still matches rename via real or symlink root.
        let config = base.join("config.toml");
        let mut settings = AppSettings::default();
        settings.library_roots.push(root_link.clone());
        save_settings(&config, &settings).unwrap();

        // Config residing inside the renamed folder behind a symlink is still rejected.
        let inside_config = root_link.join("day/config.toml");
        save_settings(&inside_config, &settings).unwrap();
        let root_album = crate::AlbumSummary {
            root: root_link.clone(),
            path: root_link.clone(),
            name: "trip".into(),
            offline: false,
            id: 1,
            count: 1,
            cover: None,
        };
        assert_eq!(
            rename_folder(&root_album, "blocked", &inside_config),
            Err(crate::EditError::Storage)
        );
        // A symlinked config.toml located inside the renamed folder pointing outside is also blocked.
        let outside_config = outside.join("ext-config.toml");
        save_settings(&outside_config, &settings).unwrap();
        let link_inside_config = real_root.join("config-link.toml");
        symlink(&outside_config, &link_inside_config).unwrap();
        assert_eq!(
            rename_folder(&root_album, "blocked", &link_inside_config),
            Err(crate::EditError::Storage)
        );
        fs::remove_file(&link_inside_config).unwrap();
        fs::remove_file(real_root.join("day/config.toml")).unwrap();

        // Interior symlink album and child under interior symlink are rejected.
        for bad_path in [root_link.join("evil_dir"), real_root.join("evil_dir/sub")] {
            let bad_album = crate::AlbumSummary {
                root: root_link.clone(),
                path: bad_path,
                name: "evil".into(),
                offline: false,
                id: 2,
                count: 0,
                cover: None,
            };
            assert_eq!(
                rename_folder(&bad_album, "escaped", &config),
                Err(crate::EditError::Storage)
            );
        }

        // Rename root via symlink path moves the real directory and updates config.toml cleanly.
        let expected_new = real_parent.join("journey");
        assert_eq!(
            rename_folder(&root_album, "journey", &config),
            Ok(expected_new.clone())
        );
        assert!(expected_new.join("day/picture.jpg").is_file());
        assert_eq!(
            load_settings(&config).unwrap().settings.library_roots,
            vec![expected_new.clone()]
        );

        // Unrooted recycle rejects symlinked file and symlinked ancestor.
        let new_link = anc_link.join("journey");
        assert!(matches!(
            AlbumsService::move_items_to_recycle_bin(&[&expected_new.join("evil.jpg")]),
            Err(AlbumsError::NotRecyclable)
        ));
        assert!(matches!(
            AlbumsService::move_items_to_recycle_bin(&[&expected_new.join("evil_dir/secret.jpg")]),
            Err(AlbumsError::NotRecyclable)
        ));
        assert!(matches!(
            AlbumsService::move_items_to_recycle_bin(&[&new_link.join("day/picture.jpg")]),
            Err(AlbumsError::NotRecyclable)
        ));
    }
}
