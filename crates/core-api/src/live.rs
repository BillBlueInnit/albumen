//! Live Photos and Motion Photos in folders that do not belong to the library. The file
//! manager shows both halves, and people open either of them.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::LibraryDb;
use crate::metadata_api::compute_local_content_hash;
use albumen_metadata::read_embedded_fields;
use albumen_model::{
    ByteRange, ContentHash, ImageFormat, LONGEST_CLIP_MS, LiveDecisions, LiveId, Pairing, pairing,
};
use albumen_scan::{open_local, read_local_file};

use crate::viewer::{enumerate_siblings, is_video};

const MAX_PHOTO_BYTES: u64 = 256 << 20;
/// A slow disk may need seconds for the movies of a large folder. The photos should not wait
/// for that, so movies that were not looked at by then stay separate.
const PATIENCE: Duration = Duration::from_secs(2);

/// The photos and videos of a folder.
#[derive(Debug, Default)]
pub struct FolderListing {
    /// In the order of the file manager, without the movies of Live Photos.
    pub files: Vec<PathBuf>,
    /// The movie of each Live Photo.
    pub clips: HashMap<PathBuf, PathBuf>,
}

impl FolderListing {
    /// The photo that a movie belongs to.
    pub fn photo_of(&self, movie: &Path) -> Option<&PathBuf> {
        let mut clips = self.clips.iter();
        clips.find_map(|(photo, clip)| (clip == movie).then_some(photo))
    }
}

/// Lists the folder of `path` and puts the halves of Live Photos together.
pub fn list_folder(path: &Path) -> FolderListing {
    list_with_decisions(
        path,
        &LiveDecisions::new(),
        albumen_media::playback_supported(),
    )
}

fn photo_id(path: &Path) -> Option<LiveId> {
    let bytes = read_local_file(path, MAX_PHOTO_BYTES).ok()??;
    let format = albumen_metadata::detect_format_from_bytes(&bytes);
    read_embedded_fields(&bytes, format).live_id
}

fn movie_info(movie: &Path) -> Option<(Option<LiveId>, bool)> {
    let mut file = BufReader::new(open_local(movie).ok()?);
    let id = albumen_media::movie_identifier(&mut file);
    let short = is_movie_file(movie)
        && albumen_media::movie_length_ms(&mut file)
            .is_some_and(|ms| (1..=LONGEST_CLIP_MS).contains(&ms));
    Some((id, short))
}

fn hashes(photo: &Path, movie: &Path) -> Option<(ContentHash, ContentHash)> {
    let hash = |path: &Path| compute_local_content_hash(path, false).ok();
    Some((hash(photo)?, hash(movie)?))
}

/// Only inspect potential sidecars after the user stays on a photo.
pub fn suggestion(photo: &Path) -> Option<PathBuf> {
    if !may_be_live(photo) || !albumen_media::playback_supported() {
        return None;
    }
    let mut possible = ["mov", "MOV", "Mov"]
        .into_iter()
        .map(|ext| photo.with_extension(ext))
        .filter(|p| p.is_file());
    let movie = possible.next()?;
    let (id, short) = movie_info(&movie)?;
    if !short || pairing(photo_id(photo), id, true, true, None) != Pairing::Suggested {
        return None;
    }
    Some(movie)
}

pub fn decide(library: &LibraryDb, photo: &Path, movie: &Path, join: bool) -> bool {
    if photo.parent() != movie.parent() || !may_be_live(photo) || !is_video(movie) {
        return false;
    }
    let Some((p, m)) = hashes(photo, movie) else {
        return false;
    };
    let Some((id, short)) = movie_info(movie) else {
        return false;
    };
    if join
        && pairing(
            photo_id(photo),
            id,
            stem(photo) == stem(movie),
            short,
            Some(true),
        ) != Pairing::Automatic
    {
        return false;
    }
    library.decide_live(p, m, join).is_ok()
}

pub fn list_with_decisions(
    path: &Path,
    decisions: &LiveDecisions,
    supported: bool,
) -> FolderListing {
    let mut files = enumerate_siblings(path);
    if !supported {
        return FolderListing {
            files,
            clips: HashMap::new(),
        };
    }
    let start = Instant::now();
    let mut clips = HashMap::new();
    let mut taken = HashSet::new();
    let mut movies = Vec::new();
    for file in files.iter().filter(|file| is_video(file)) {
        if start.elapsed() > PATIENCE {
            break;
        }
        if let Some((id, short)) = movie_info(file)
            && (id.is_some() || short)
        {
            movies.push((file, id, short, stem(file)));
        }
    }
    let mut photos: Vec<_> = files.iter().filter(|file| may_be_live(file)).collect();
    let names: HashSet<_> = movies.iter().map(|m| &m.3).collect();
    if movies.is_empty() {
        return FolderListing { files, clips };
    }
    photos.sort_by_cached_key(|p| (*p != path, !names.contains(&stem(p))));
    let mut known = Vec::new();
    for photo in photos {
        if start.elapsed() > PATIENCE {
            break;
        }
        let name = stem(photo);
        let id = photo_id(photo);
        if id.is_some() || names.contains(&name) {
            known.push((photo, id, name));
        }
    }
    // Prefer equal stems among edited copies of one identifier. Requiring
    // one available match avoids arbitrarily hiding another movie.
    for same in [true, false] {
        for (photo, id, name) in &known {
            if start.elapsed() > PATIENCE {
                break;
            }
            if clips.contains_key(*photo) {
                continue;
            }
            let mut matches = movies.iter().filter(|(movie, mid, short, mname)| {
                if (name == mname) != same || taken.contains(*movie) {
                    return false;
                }
                let verdict = pairing(*id, *mid, same, *short, None);
                if verdict == Pairing::Separate {
                    return false;
                }
                let choice = if decisions.is_empty() {
                    None
                } else {
                    hashes(photo, movie).and_then(|key| decisions.get(&key).copied())
                };
                pairing(*id, *mid, same, *short, choice) == Pairing::Automatic
            });
            if let Some((movie, ..)) = matches.next()
                && matches.next().is_none()
            {
                taken.insert((*movie).clone());
                clips.insert((*photo).clone(), (*movie).clone());
            }
        }
    }
    files.retain(|p| !taken.contains(p));
    FolderListing { files, clips }
}

/// The movie inside of a Motion Photo. Reads the whole file.
pub fn clip_inside(photo: &Path) -> Option<ByteRange> {
    if !may_be_live(photo) {
        return None;
    }
    let bytes = read_local_file(photo, MAX_PHOTO_BYTES).ok()??;
    let format = albumen_metadata::detect_format_from_bytes(&bytes);
    let fields = read_embedded_fields(&bytes, format);
    albumen_media::embedded_clip(&bytes, format, fields.xmp_packet.as_deref())
}

fn may_be_live(path: &Path) -> bool {
    let extension = path.extension().and_then(|ext| ext.to_str());
    matches!(
        ImageFormat::from_extension(extension.unwrap_or_default()),
        ImageFormat::Heif | ImageFormat::Jpeg
    )
}

fn is_movie_file(path: &Path) -> bool {
    is_video(path)
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mov"))
}

/// Path without the extension, for comparing names.
fn stem(path: &Path) -> PathBuf {
    let path = path.with_extension("");
    PathBuf::from(path.to_string_lossy().to_lowercase())
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;

    use super::*;
    use crate::grid::test_files::live_movie;

    #[test]
    fn halves_are_put_together_and_other_videos_stay() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let write = |name: &str, bytes: &[u8]| {
            File::create(path(name)).unwrap().write_all(bytes).unwrap();
        };
        write("IMG_1.HEIC", b"photo");
        write("img_1.mov", &live_movie());
        // A camera uses the same number for a photo and a separate video.
        write("DSC_2.JPG", b"photo");
        write("DSC_2.MOV", b"video");
        write("alone.MOV", &live_movie());
        for n in 10..40 {
            write(&format!("IMG_{n}.jpg"), b"photo");
            write(&format!("IMG_{n}.MOV"), &live_movie());
        }
        // A movie identifier alone never hides a same-named movie.
        let listing = list_with_decisions(&path("IMG_1.HEIC"), &LiveDecisions::new(), true);
        assert_eq!(listing.files.len(), 65);
        assert!(listing.clips.is_empty());
        let image = crate::grid::service_tests::live_jpeg();
        write("IMG_1.JPG", &image);
        let listing = list_with_decisions(&path("IMG_1.JPG"), &LiveDecisions::new(), true);
        assert_eq!(
            listing.photo_of(&path("img_1.mov")),
            Some(&path("IMG_1.JPG"))
        );
        let unpaired = LiveDecisions::from([(
            hashes(&path("IMG_1.JPG"), &path("img_1.mov")).unwrap(),
            false,
        )]);
        assert!(
            list_with_decisions(&path("IMG_1.JPG"), &unpaired, true)
                .clips
                .is_empty()
        );
        assert_eq!(
            list_with_decisions(&path("IMG_1.JPG"), &LiveDecisions::new(), false)
                .files
                .len(),
            66
        );
        assert_eq!(clip_inside(&path("IMG_12.jpg")), None);
    }
}
