//! Live Photos and Motion Photos in folders that do not belong to the library. The file
//! manager shows both halves, and people open either of them.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use albumen_metadata::read_embedded_fields;
use albumen_model::{ByteRange, ImageFormat, LONGEST_CLIP_MS};
use albumen_scan::{open_local, read_local_file};

use crate::viewer::{enumerate_siblings, is_video};

const MAX_PHOTO_BYTES: u64 = 256 << 20;
const MAX_THREADS: usize = 8;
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
    let mut files = enumerate_siblings(path);
    let photos: HashMap<PathBuf, &PathBuf> = files
        .iter()
        .filter(|file| may_be_live(file))
        .map(|photo| (stem(photo), photo))
        .collect();
    let mut candidates: Vec<(&PathBuf, &PathBuf)> = files
        .iter()
        .filter(|file| is_movie_file(file))
        .filter_map(|movie| Some((*photos.get(&stem(movie))?, movie)))
        .collect();
    // The open file is certainly looked at.
    candidates.sort_by_key(|&(photo, movie)| photo != path && movie != path);
    let clips: HashMap<PathBuf, PathBuf> = belonging(&candidates)
        .into_iter()
        .map(|(photo, movie)| (photo.clone(), movie.clone()))
        .collect();
    let hidden: HashSet<&PathBuf> = clips.values().collect();
    files.retain(|file| !hidden.contains(file));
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

/// Whether a movie belongs to the photo of the same name, by the rules of the library. Phones
/// write an identifier into it. Where that was lost, which happens when photos are converted,
/// it is at least short. Cameras give a video a number of its own.
fn is_clip(movie: &Path) -> bool {
    let Ok(file) = open_local(movie) else {
        return false;
    };
    let mut file = BufReader::new(file);
    albumen_media::movie_identifier(&mut file).is_some()
        || albumen_media::movie_length_ms(&mut file)
            .is_some_and(|ms| (1..=LONGEST_CLIP_MS).contains(&ms))
}

/// The candidates that are Live Photos. A folder may have thousands of them.
fn belonging<'a>(candidates: &[(&'a PathBuf, &'a PathBuf)]) -> Vec<(&'a PathBuf, &'a PathBuf)> {
    let next = AtomicUsize::new(0);
    let threads = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let threads = threads.min(MAX_THREADS).min(candidates.len());
    let start = Instant::now();
    let check = || {
        let mut found = Vec::new();
        while let Some(&(photo, movie)) = candidates.get(next.fetch_add(1, Ordering::Relaxed)) {
            if is_clip(movie) {
                found.push((photo, movie));
            }
            if start.elapsed() > PATIENCE {
                break;
            }
        }
        found
    };
    thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(check)).collect();
        let found = workers.into_iter().filter_map(|worker| worker.join().ok());
        found.flatten().collect()
    })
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
        let listing = list_folder(&path("IMG_1.HEIC"));
        assert_eq!(listing.clips.len(), 31);
        assert_eq!(
            listing.clips.get(&path("IMG_1.HEIC")),
            Some(&path("img_1.mov"))
        );
        let names: Vec<_> = listing
            .files
            .iter()
            .map(|file| file.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            names[..4],
            ["alone.MOV", "DSC_2.JPG", "DSC_2.MOV", "IMG_1.HEIC"]
        );
        assert_eq!(names.len(), 34);
        assert_eq!(
            listing.photo_of(&path("img_1.mov")),
            Some(&path("IMG_1.HEIC"))
        );
        assert_eq!(listing.photo_of(&path("DSC_2.MOV")), None);
        assert_eq!(clip_inside(&path("IMG_12.jpg")), None);
    }
}
