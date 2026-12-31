//! Domain types shared by every Albumen crate.
//!
//! This crate has no dependencies on other Albumen crates and no I/O. Keep it
//! small: it sits at the bottom of the dependency graph, so every change here
//! recompiles the whole workspace.
//!
//! See `ARCHITECTURE.md` and ADR 0010 (identity) / ADR 0011 (time model).
#![forbid(unsafe_code)]

/// Stable identity of a photo's *content* (BLAKE3, possibly of sampled ranges).
///
/// Survives moves and renames, so album membership is not lost. Also the key a
/// future sync feature would use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ContentHash(pub [u8; 32]);

/// Movies of Live Photos last up to three seconds, on some phones a little longer.
pub const LONGEST_CLIP_MS: i64 = 5_000;

/// Apple's `ContentIdentifier`. The photo and the movie of a Live Photo carry the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LiveId(pub [u8; 16]);

pub type LiveDecisions = std::collections::HashMap<(ContentHash, ContentHash), bool>;

/// Evidence shared by the file manager and the index. A same-name short
/// movie is only a suggestion. Conflicting identifiers never form a pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pairing {
    Automatic,
    Suggested,
    Separate,
}

pub fn pairing(
    photo: Option<LiveId>,
    movie: Option<LiveId>,
    names_match: bool,
    short_mov: bool,
    decision: Option<bool>,
) -> Pairing {
    match (photo, movie) {
        (Some(a), Some(b)) if a != b => Pairing::Separate,
        _ if decision == Some(false) => Pairing::Separate,
        (Some(a), Some(_)) if a.0 != [0; 16] => Pairing::Automatic,
        _ if names_match && short_mov => {
            if decision == Some(true) {
                Pairing::Automatic
            } else {
                Pairing::Suggested
            }
        }
        _ => Pairing::Separate,
    }
}

#[cfg(test)]
#[test]
fn identifiers_take_priority_over_names() {
    let id = Some(LiveId([1; 16]));
    assert_eq!(
        pairing(id, Some(LiveId([2; 16])), true, true, Some(true)),
        Pairing::Separate
    );
    assert_eq!(pairing(id, id, false, false, None), Pairing::Automatic);
    assert_eq!(pairing(id, id, true, true, Some(false)), Pairing::Separate);
    assert_eq!(pairing(None, id, true, true, None), Pairing::Suggested);
    assert_eq!(
        pairing(None, id, true, true, Some(true)),
        Pairing::Automatic
    );
    assert_eq!(pairing(None, None, true, false, None), Pairing::Separate);
}

impl LiveId {
    /// Reads a UUID in its usual form, with or without a terminating zero.
    pub fn parse(text: &[u8]) -> Option<Self> {
        let text = text.strip_suffix(&[0]).unwrap_or(text);
        if text.len() != 36 {
            return None;
        }
        let mut id = [0; 16];
        let mut digits = 0;
        for (at, &byte) in text.iter().enumerate() {
            if matches!(at, 8 | 13 | 18 | 23) {
                if byte != b'-' {
                    return None;
                }
                continue;
            }
            let digit = char::from(byte).to_digit(16)?;
            id[digits / 2] = id[digits / 2] << 4 | digit as u8;
            digits += 1;
        }
        // Tools that remove metadata may leave an empty identifier behind.
        (id != [0; 16]).then_some(Self(id))
    }
}

/// Part of a file, for a movie that is stored inside of a photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ByteRange {
    pub offset: u64,
    pub len: u64,
}

/// SQLite rowid of a tracked volume in `index.db`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VolumeId(pub i64);

/// Canonical media item identifier (SQLite rowid in `index.db`, or synthetic
/// `0..N` during the M0 Gate 1 benchmark).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(pub i64);

/// Sequence number of an append-only thumbnail pack file (e.g. `grid-0001.pack`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PackId(pub u32);

/// Where a photo's capture time came from.
///
/// Prefer [`TimeSource::trust_rank`] when comparing confidence — the derived
/// [`Ord`] reflects enum declaration order (legacy), not trust priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TimeSource {
    /// `DateTimeOriginal` together with `OffsetTimeOriginal`.
    ExifWithOffset,
    /// `DateTimeOriginal`, offset derived from the GPS timestamp.
    ExifWithGpsOffset,
    /// `DateTimeOriginal` without any offset: local wall clock, zone unknown.
    ExifLocalOnly,
    /// Creation time from a video container (UTC).
    Container,
    /// A date parsed from the file name, e.g. `IMG_20240501_123456.jpg`.
    FileName,
    /// File system modification time (last resort).
    FileMtime,
    /// Set by the user in Albumen (stored in library.db, undoable).
    UserOverride,
}

impl TimeSource {
    /// Returns a monotonic trust score where higher values are more reliable.
    pub const fn trust_rank(self) -> u8 {
        match self {
            Self::FileMtime => 0,
            Self::FileName => 1,
            Self::Container => 2,
            Self::ExifLocalOnly => 3,
            Self::ExifWithGpsOffset => 4,
            Self::ExifWithOffset => 5,
            Self::UserOverride => 6,
        }
    }
}

/// Dual-time representation (ADR 0011).
///
/// `local_wall_ms` preserves the capture location's calendar day for timeline
/// grouping; `utc_sort_ms` orders mixed-timezone items and Live Photo pairs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DualTime {
    pub local_wall_ms: i64,
    pub utc_sort_ms: i64,
    pub tz_offset_min: Option<i16>,
    pub source: TimeSource,
}

/// Kind of media item in the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Image,
    Video,
    /// Still image with a paired or embedded motion clip
    /// (Apple Live Photo pair, Google/Samsung Motion Photo).
    LivePhoto,
}

impl MediaKind {
    /// Containers shared by discovery and the quick viewer.
    pub fn is_video_extension(ext: &str) -> bool {
        ["mp4", "mov", "m4v"]
            .iter()
            .any(|candidate| ext.eq_ignore_ascii_case(candidate))
    }
}

/// Thumbnail tier stored in append-only pack files (ADR 0010).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThumbTier {
    /// Grid thumbnail. Tiles are square, so its shorter side decides how sharp they are.
    Grid,
    /// Fast viewer preview (~1600 px long edge).
    Preview,
}

impl ThumbTier {
    /// Shorter side of a grid thumbnail: a tile of 192 px on a screen with scale 2.
    pub const GRID_SHORT_EDGE: u32 = 384;
    /// Decoders may return a grid image with a slightly shorter side if that is much
    /// cheaper. An eighth of a 12 MP photo has 375 px.
    pub const GRID_DECODE_EDGE: u32 = 352;
    const GRID_LONG_EDGE: u32 = 1536;
    /// Which way thumbnails of photos are made: decoding, color, size and compression. Count it up
    /// when they come out differently, and every library makes its old ones again. Version 1 is
    /// 0.0.1-beta.5. Before, thumbnails were kept although HDR photos had been given another
    /// brightness, so a photo and its thumbnail did not look alike.
    ///
    /// `thumbnails_look_like_their_recipe` in `albumen-thumb` fails if this was forgotten.
    pub const RECIPE: u32 = 1;
    const PREVIEW_LONG_EDGE: u32 = 1600;

    /// Size of the thumbnail for an image of the given size. Never larger than the image.
    pub fn target_size(self, width: u32, height: u32) -> (u32, u32) {
        let (long, short) = (width.max(height), width.min(height));
        let (from, to) = match self {
            Self::Grid if short > Self::GRID_SHORT_EDGE => {
                let long_after = u64::from(long) * u64::from(Self::GRID_SHORT_EDGE);
                if long_after / u64::from(short) > u64::from(Self::GRID_LONG_EDGE) {
                    (long, Self::GRID_LONG_EDGE)
                } else {
                    (short, Self::GRID_SHORT_EDGE)
                }
            }
            Self::Grid => (long, Self::GRID_LONG_EDGE),
            Self::Preview => (long, Self::PREVIEW_LONG_EDGE),
        };
        if from <= to {
            return (width, height);
        }
        let scaled = |side: u32| {
            let side = (u64::from(side) * u64::from(to) + u64::from(from) / 2) / u64::from(from);
            u32::try_from(side.max(1)).unwrap_or(u32::MAX)
        };
        (scaled(width), scaled(height))
    }

    /// Filename prefix used for pack files of this tier.
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Grid => "grid",
            Self::Preview => "prev",
        }
    }
}

/// Byte span of a thumbnail record inside a pack file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ThumbLocation {
    pub pack_id: PackId,
    pub offset: u64,
    pub len: u32,
}

impl ThumbLocation {
    /// Bytes in the pack before the `len` bytes of the picture.
    pub const HEADER_LEN: usize = 44;
}

/// EXIF Orientation value clamped to the valid TIFF range `1..=8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Orientation(pub u8);

impl Orientation {
    /// Upright identity orientation (`1`).
    pub const IDENTITY: Self = Self(1);

    /// Normalizes a raw EXIF orientation tag, clamping invalid values to `1`.
    pub const fn from_exif(value: u8) -> Self {
        if value >= 1 && value <= 8 {
            Self(value)
        } else {
            Self::IDENTITY
        }
    }

    /// Returns the raw orientation tag (`1..=8`).
    pub const fn as_u8(self) -> u8 {
        self.0
    }

    /// Returns `true` when displaying upright swaps width and height (`5..=8`).
    pub const fn swaps_axes(self) -> bool {
        matches!(self.0, 5..=8)
    }
}

/// Image container format recognized by the indexer and decoder registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Jpeg,
    Png,
    WebP,
    Gif,
    Heif,
    Avif,
    Unknown,
}

impl ImageFormat {
    /// Detects format from a file extension (with or without leading `.`).
    pub fn from_extension(ext: &str) -> Self {
        let ext = ext.strip_prefix('.').unwrap_or(ext);
        if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
            Self::Jpeg
        } else if ext.eq_ignore_ascii_case("png") {
            Self::Png
        } else if ext.eq_ignore_ascii_case("webp") {
            Self::WebP
        } else if ext.eq_ignore_ascii_case("gif") {
            Self::Gif
        } else if ext.eq_ignore_ascii_case("heic")
            || ext.eq_ignore_ascii_case("heif")
            || ext.eq_ignore_ascii_case("hif")
        {
            Self::Heif
        } else if ext.eq_ignore_ascii_case("avif") {
            Self::Avif
        } else {
            Self::Unknown
        }
    }
}

/// Coarse color-space hint reported alongside decoded pixel buffers (ADR 0014).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorSpaceHint {
    Unknown,
    Srgb,
    DisplayP3,
    AdobeRgb,
    IccEmbedded,
}

/// Current accessibility and decode state of an indexed item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileStatus {
    Online,
    Offline,
    Missing,
    CloudPlaceholder,
    Poisoned,
    Unsupported,
}

/// Lightweight summary row shared between paged database queries and the UI.
///
/// `is_cloud_placeholder` is kept separate from `status` so marking an item
/// offline or poisoned never loses its non-hydration flag (ADR 0007).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MediaEntry {
    pub id: FileId,
    pub content_hash: Option<ContentHash>,
    pub volume_id: VolumeId,
    pub kind: MediaKind,
    pub time: DualTime,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub orientation: Orientation,
    pub status: FileStatus,
    pub is_cloud_placeholder: bool,
}

/// Full indexed record exchanged between scanner, database, and `core-api`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemRecord {
    pub entry: MediaEntry,
    pub rel_path: String,
    pub file_size: u64,
    pub mtime_ns: i64,
    pub format: ImageFormat,
    pub grid_thumb: Option<ThumbLocation>,
    pub preview_thumb: Option<ThumbLocation>,
}

/// Tracked storage volume identity and mount status (ADR 0007).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub id: VolumeId,
    pub volume_key: String,
    pub mount_point: String,
    pub fs_type: Option<String>,
    pub is_online: bool,
}

/// Stable error classification shared across decode and thumbnail layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecodeErrorKind {
    UnsupportedFormat,
    CodecMissing,
    CorruptData,
    Io,
    PixelLimitExceeded,
    CloudPlaceholderBlocked,
    Poisoned,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_source_trust_rank_orders_override_highest() {
        let ordered = [
            TimeSource::FileMtime,
            TimeSource::FileName,
            TimeSource::Container,
            TimeSource::ExifLocalOnly,
            TimeSource::ExifWithGpsOffset,
            TimeSource::ExifWithOffset,
            TimeSource::UserOverride,
        ];
        for pair in ordered.windows(2) {
            assert!(pair[0].trust_rank() < pair[1].trust_rank());
        }
    }

    #[test]
    fn orientation_from_exif_and_swaps_axes() {
        assert_eq!(Orientation::from_exif(0), Orientation::IDENTITY);
        assert_eq!(Orientation::from_exif(9), Orientation::IDENTITY);
        assert_eq!(Orientation::from_exif(255), Orientation::IDENTITY);
        for v in 1..=4 {
            let o = Orientation::from_exif(v);
            assert_eq!(o.as_u8(), v);
            assert!(!o.swaps_axes());
        }
        for v in 5..=8 {
            let o = Orientation::from_exif(v);
            assert_eq!(o.as_u8(), v);
            assert!(o.swaps_axes());
        }
    }

    #[test]
    fn image_format_from_extension_handles_case_and_dot() {
        assert_eq!(ImageFormat::from_extension("jpg"), ImageFormat::Jpeg);
        assert_eq!(ImageFormat::from_extension(".JPEG"), ImageFormat::Jpeg);
        assert_eq!(ImageFormat::from_extension("PnG"), ImageFormat::Png);
        assert_eq!(ImageFormat::from_extension(".webp"), ImageFormat::WebP);
        assert_eq!(ImageFormat::from_extension("gif"), ImageFormat::Gif);
        assert_eq!(ImageFormat::from_extension(".HEIC"), ImageFormat::Heif);
        assert_eq!(ImageFormat::from_extension("heif"), ImageFormat::Heif);
        assert_eq!(ImageFormat::from_extension("hif"), ImageFormat::Heif);
        assert_eq!(ImageFormat::from_extension(".AvIf"), ImageFormat::Avif);
        assert_eq!(ImageFormat::from_extension("raw"), ImageFormat::Unknown);
        assert_eq!(ImageFormat::from_extension(""), ImageFormat::Unknown);
    }

    #[test]
    fn thumb_tier_metadata() {
        assert_eq!(ThumbTier::Grid.target_size(4000, 3000), (512, 384));
        assert_eq!(ThumbTier::Grid.target_size(3000, 4000), (384, 512));
        assert_eq!(ThumbTier::Grid.target_size(500, 375), (500, 375));
        assert_eq!(ThumbTier::Grid.target_size(12_000, 1_000), (1536, 128));
        assert_eq!(ThumbTier::Grid.target_size(5_000, 100), (1536, 31));
        assert_eq!(ThumbTier::Grid.prefix(), "grid");
        assert_eq!(ThumbTier::Preview.target_size(4000, 2000), (1600, 800));
        assert_eq!(ThumbTier::Preview.prefix(), "prev");
    }
}
