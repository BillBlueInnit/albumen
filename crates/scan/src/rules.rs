//! What a scan leaves out although it is below a folder of the library: what the user has
//! excluded, folders of other apps, hidden files and folders, and those with a `.nomedia` file.
//!
//! Only what is below a folder is looked at. Someone who adds a folder by itself wants to see it,
//! whatever its name is or wherever it lies.

use std::io;
use std::path::{Path, PathBuf};

use crate::walk::{DirReader, RawDirEntry};

/// A file with this name says that the folder has nothing for a photo library. Android and many
/// cameras' tools use it, and it counts for everything inside of the folder as well.
pub const NO_MEDIA: &str = ".nomedia";

/// Folders in which apps keep pictures that nobody has taken or chosen. Users can move most of them
/// to another drive, where they keep their names.
const APP_FOLDERS: [&str; 8] = [
    "Tencent Files",
    "QQNT",
    "nt_qq",
    "WeChat Files",
    "xwechat_files",
    "WXWork",
    "DingTalk",
    "LarkShell",
];

/// Count this up if the rules themselves change, so that every folder is looked at again.
const VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRules {
    /// Left out with everything inside of them.
    pub folders: Vec<PathBuf>,
    /// Leaves out the folders of chat apps, by their names.
    pub skip_app_folders: bool,
    /// Leaves out what is hidden, and folders with a `.nomedia` file.
    pub skip_hidden: bool,
}

impl Default for ScanRules {
    fn default() -> Self {
        Self {
            folders: Vec::new(),
            skip_app_folders: false,
            skip_hidden: true,
        }
    }
}

impl ScanRules {
    /// Changes whenever a scan could find something else in folders that have not changed.
    pub fn fingerprint(&self) -> String {
        let mut folders: Vec<String> = self.folders.iter().map(|path| spelled(path)).collect();
        folders.sort_unstable();
        let mut hash = blake3::Hasher::new();
        for folder in folders {
            hash.update(folder.as_bytes());
            hash.update(&[0]);
        }
        format!(
            "{VERSION}-{}{}-{}",
            u8::from(self.skip_app_folders),
            u8::from(self.skip_hidden),
            &hash.finalize().to_hex()[..16]
        )
    }

    fn skips_folder(&self, path: &Path) -> bool {
        let named_like_app = || {
            let Some(name) = path.file_name().map(|name| name.to_string_lossy()) else {
                return false;
            };
            APP_FOLDERS.iter().any(|app| name.eq_ignore_ascii_case(app))
        };
        (self.skip_app_folders && named_like_app())
            || self.folders.iter().any(|folder| same_path(folder, path))
    }

    /// Whether a file or folder below `root` lies in something that is left out by its place or
    /// name. A watcher asks this for every change, and chat apps change their folders all the time.
    pub fn leaves_out(&self, root: &Path, path: &Path) -> bool {
        path.ancestors()
            .take_while(|above| *above != root)
            .any(|above| self.skips_folder(above))
    }
}

/// Lists folders like `inner`, without what the rules leave out.
#[derive(Clone, Copy)]
pub struct RuledReader<'a> {
    pub inner: &'a dyn DirReader,
    pub rules: &'a ScanRules,
}

impl std::fmt::Debug for RuledReader<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuledReader").finish_non_exhaustive()
    }
}

impl RuledReader<'_> {
    fn keep(&self, dir: &Path, entries: Vec<RawDirEntry>) -> Vec<RawDirEntry> {
        let is_marked = |entry: &RawDirEntry| !entry.is_dir && entry.name == NO_MEDIA;
        if self.rules.skip_hidden && entries.iter().any(is_marked) {
            return Vec::new();
        }
        let is_kept = |entry: &RawDirEntry| {
            !(self.rules.skip_hidden
                && (entry.is_hidden || entry.name.as_encoded_bytes().starts_with(b".")))
                && !(entry.is_dir && self.rules.skips_folder(&dir.join(&entry.name)))
        };
        entries.into_iter().filter(is_kept).collect()
    }
}

impl DirReader for RuledReader<'_> {
    fn read_dir(&self, path: &Path) -> io::Result<Vec<RawDirEntry>> {
        Ok(self.keep(path, self.inner.read_dir(path)?))
    }

    fn read_subdirs(&self, path: &Path) -> io::Result<Vec<RawDirEntry>> {
        let entries = self.inner.read_subdirs(path)?;
        // This listing may have no files, and with them no mark.
        if self.rules.skip_hidden
            && entries.iter().all(|entry| entry.is_dir)
            && self.inner.has_file(path, NO_MEDIA)
        {
            return Ok(Vec::new());
        }
        Ok(self.keep(path, entries))
    }

    fn dir_mtime_ns(&self, path: &Path) -> Option<i64> {
        self.inner.dir_mtime_ns(path)
    }
}

fn spelled(path: &Path) -> String {
    let path = path.to_string_lossy();
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.into_owned()
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b || (cfg!(windows) && spelled(a) == spelled(b))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};
    use std::fs;

    use albumen_model::VolumeId;
    use tempfile::TempDir;

    use super::*;
    use crate::{PlatformDirReader, ScanBatch, ScanOptions, scan_root};

    struct Drive(TempDir);

    impl Drive {
        fn with(files: &[&str]) -> Self {
            let drive = Self(TempDir::new().unwrap());
            for file in files {
                drive.add(file);
            }
            drive
        }

        fn add(&self, file: &str) {
            let path = self.0.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::File::create(path).unwrap();
        }

        fn scan(&self, root: &str, rules: &ScanRules, known: &HashMap<String, i64>) -> ScanBatch {
            let options = ScanOptions {
                compute_hashes: false,
                ..ScanOptions::default()
            };
            let reader = RuledReader {
                inner: &PlatformDirReader,
                rules,
            };
            let root = self.0.path().join(root);
            scan_root(&root, VolumeId(1), known, &options, &reader)
        }

        fn found(&self, root: &str, rules: &ScanRules) -> BTreeSet<String> {
            let batch = self.scan(root, rules, &HashMap::new());
            batch
                .upserts
                .into_iter()
                .map(|item| item.rel_path)
                .collect()
        }
    }

    fn set(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    #[test]
    fn folders_of_chat_apps_are_left_out_wherever_they_are() {
        let drive = Drive::with(&[
            "Photos/a.jpg",
            "Stuff/WeChat Files/wxid_1/FileStorage/Image/b.jpg",
            "Stuff/xwechat_files/c.jpg",
            "tencent files/123/Image/Group2/d.jpg",
            "Archive/qqnt/Images/e.jpg",
            "Moved/NT_QQ/Images/f.jpg",
            // Not the same name.
            "WeChat Files from Mum/g.jpg",
            "QQNT photos/h.jpg",
        ]);
        let rules = ScanRules {
            skip_app_folders: true,
            ..ScanRules::default()
        };
        assert_eq!(
            drive.found("", &rules),
            set(&[
                "Photos/a.jpg",
                "QQNT photos/h.jpg",
                "WeChat Files from Mum/g.jpg"
            ])
        );
        assert_eq!(drive.found("", &ScanRules::default()).len(), 8);
        // Added by itself, such a folder is wanted.
        let chosen = drive.found("Stuff/WeChat Files", &rules);
        assert_eq!(chosen, set(&["wxid_1/FileStorage/Image/b.jpg"]));
        assert_eq!(drive.found("Archive/qqnt", &rules), set(&["Images/e.jpg"]));
    }

    #[test]
    fn excluded_folders_are_left_out_with_all_that_is_in_them() {
        let drive = Drive::with(&["a/1.jpg", "a/deep/2.jpg", "a-b/3.jpg", "4.jpg"]);
        let rules = ScanRules {
            folders: vec![drive.0.path().join("a")],
            ..ScanRules::default()
        };
        assert_eq!(drive.found("", &rules), set(&["a-b/3.jpg", "4.jpg"]));
        let root = drive.0.path();
        assert!(rules.leaves_out(root, &root.join("a/deep/2.jpg")));
        assert!(rules.leaves_out(root, &root.join("a")));
        assert!(!rules.leaves_out(root, &root.join("a-b/3.jpg")));
        assert!(!rules.leaves_out(&root.join("a"), &root.join("a/deep/2.jpg")));
    }

    #[test]
    fn nomedia_counts_for_a_folder_and_everything_below() {
        let drive = Drive::with(&["a/.nomedia", "a/1.jpg", "a/deep/2.jpg", "b/3.jpg"]);
        assert_eq!(drive.found("", &ScanRules::default()), set(&["b/3.jpg"]));
        assert!(drive.found("a", &ScanRules::default()).is_empty());
        // A folder with that name is nothing special, except that it is hidden.
        let drive = Drive::with(&["a/.nomedia/x.jpg", "a/1.jpg"]);
        assert_eq!(drive.found("", &ScanRules::default()), set(&["a/1.jpg"]));
        let include = ScanRules {
            skip_hidden: false,
            ..ScanRules::default()
        };
        assert_eq!(
            drive.found("", &include),
            set(&["a/1.jpg", "a/.nomedia/x.jpg"])
        );
        assert_eq!(
            drive.found("a/.nomedia", &ScanRules::default()),
            set(&["x.jpg"])
        );
    }

    /// Folders that have not changed are listed without their files.
    #[test]
    fn nomedia_is_seen_in_a_folder_that_has_not_changed() {
        let drive = Drive::with(&["a/.nomedia", "a/deep/2.jpg", "b/3.jpg"]);
        let times = ["", "a", "a/deep", "b"].map(|dir| {
            let mtime = PlatformDirReader.dir_mtime_ns(&drive.0.path().join(dir));
            (dir.to_owned(), mtime.unwrap())
        });
        let batch = drive.scan("", &ScanRules::default(), &times.into());
        let listed: Vec<_> = batch
            .present_subdirs
            .iter()
            .map(|(dir, _)| &**dir)
            .collect();
        assert!(
            listed.contains(&"b") && !listed.contains(&"a/deep"),
            "{listed:?}"
        );
    }

    #[test]
    fn hidden_files_and_folders_are_left_out_but_not_a_hidden_root() {
        let drive = Drive::with(&[".thumbs/1.jpg", ".2.jpg", "a/3.jpg", ".own/b/4.jpg"]);
        assert_eq!(drive.found("", &ScanRules::default()), set(&["a/3.jpg"]));
        assert_eq!(
            drive.found(".own", &ScanRules::default()),
            set(&["b/4.jpg"])
        );
        let all = ScanRules {
            skip_hidden: false,
            ..ScanRules::default()
        };
        drive.add("a/.nomedia");
        assert_eq!(drive.found("", &all).len(), 4);
    }

    #[test]
    fn a_fingerprint_changes_with_the_rules_and_not_with_their_order() {
        let rules = |folders: &[&str], skip_app_folders| {
            let folders = folders.iter().map(PathBuf::from).collect();
            ScanRules {
                folders,
                skip_app_folders,
                ..ScanRules::default()
            }
            .fingerprint()
        };
        assert_eq!(rules(&["/a", "/b"], true), rules(&["/b", "/a"], true));
        let all = [
            rules(&["/a", "/b"], true),
            rules(&["/a"], true),
            rules(&["/a"], false),
            rules(&["/a/b"], true),
            rules(&[], true),
        ];
        assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), all.len());
    }
}
