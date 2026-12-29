//! Pure-Rust read-only EXIF / XMP / ICC / container metadata reader (ADR 0009).
//!
//! Uses `kamadak-exif`, `img-parts`, and [`crate::xmp`] to extract metadata
//! without altering user files. Preserves raw EXIF bytes and `MakerNote` presence
//! for the lossless writer, and computes BLAKE3 digests over compressed pixel
//! bitstreams to prove zero re-encoding.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

use albumen_model::{ImageFormat, Orientation};
use exif::{Context, Field, In, Reader as ExifReader, Tag, Value};
use img_parts::jpeg::{Jpeg, markers};
use img_parts::png::Png;
use img_parts::webp::WebP;
use img_parts::{Bytes, ImageEXIF, ImageICC};

use crate::tags::{TAG_CATALOG, TagValue};
use crate::validate::{
    is_heif_or_avif_container, is_jpeg_container, is_png_container, is_webp_container,
};
use crate::xmp::{XMP_JPEG_APP1_HEADER, XMP_PNG_ITXT_KEYWORD, XmpDocument, parse_xmp_packet};
use crate::{MetadataError, MetadataErrorCode};

/// Maximum file size read into memory for metadata extraction (256 MiB).
pub const MAX_METADATA_FILE_BYTES: u64 = 256 * 1024 * 1024;

const EXIF_HEADER_PREFIX: &[u8] = b"Exif\0\0";

/// Structured read-only metadata snapshot extracted from an image file or buffer.
#[derive(Clone, PartialEq, Eq)]
pub struct MetadataSnapshot {
    /// Detected or supplied container format.
    pub format: ImageFormat,
    /// Raw TIFF/EXIF payload preserved verbatim for lossless write-back.
    pub raw_exif: Option<Vec<u8>>,
    /// Raw embedded XMP packet bytes, if present.
    pub xmp_packet: Option<Vec<u8>>,
    /// `true` when an embedded XMP packet was detected (for example compressed
    /// PNG `iTXt`) but could not be decoded losslessly.
    pub has_unreadable_xmp: bool,
    /// Parsed XMP document, if an XMP packet was present and valid UTF-8 XML.
    pub xmp: Option<XmpDocument>,
    /// Length of the embedded ICC color profile, if present.
    pub icc_profile_len: Option<usize>,
    /// `true` when an `ExifIFD:MakerNote` (`0x927C`) tag was found.
    pub has_maker_note: bool,
    /// Byte length of the camera `MakerNote` payload, when present.
    pub maker_note_len: Option<usize>,
    /// `Some(true)` for little-endian (`II`), `Some(false)` for big-endian (`MM`).
    pub exif_little_endian: Option<bool>,
    /// Container pixel width, when detected.
    pub width: Option<u32>,
    /// Container pixel height, when detected.
    pub height: Option<u32>,
    /// Bits per sample reported by the image header.
    pub bits_per_sample: Option<u8>,
    /// Color component count reported by the image header.
    pub color_components: Option<u8>,
    /// Container encoding process label (for example `"Baseline DCT"`).
    pub encoding_process: Option<String>,
    /// BLAKE3 digest of compressed pixel bitstream (JPEG/PNG/WebP).
    pub image_data_hash: Option<[u8; 32]>,
    /// Parsed metadata values keyed by canonical [`TAG_CATALOG`] IDs.
    pub entries: BTreeMap<String, String>,
}

impl Default for MetadataSnapshot {
    fn default() -> Self {
        Self {
            format: ImageFormat::Unknown,
            raw_exif: None,
            xmp_packet: None,
            has_unreadable_xmp: false,
            xmp: None,
            icc_profile_len: None,
            has_maker_note: false,
            maker_note_len: None,
            exif_little_endian: None,
            width: None,
            height: None,
            bits_per_sample: None,
            color_components: None,
            encoding_process: None,
            image_data_hash: None,
            entries: BTreeMap::new(),
        }
    }
}

impl MetadataSnapshot {
    /// Returns the extracted display value for a canonical [`TAG_CATALOG`] ID.
    pub fn get(&self, tag_id: &str) -> Option<&str> {
        self.entries.get(tag_id).map(String::as_str)
    }

    /// Returns borrowed [`TagValue`] pairs suitable for catalog search/partitioning.
    pub fn tag_values(&self) -> Vec<TagValue<'_>> {
        self.entries
            .iter()
            .map(|(k, v)| TagValue {
                tag_id: k.as_str(),
                value: v.as_str(),
            })
            .collect()
    }

    /// Returns the parsed EXIF orientation (`1..=8`), defaulting to [`Orientation::IDENTITY`].
    pub fn orientation(&self) -> Orientation {
        self.entries
            .get("ifd0.orientation")
            .and_then(|s| s.trim().parse::<u8>().ok())
            .map_or(Orientation::IDENTITY, Orientation::from_exif)
    }
}

impl fmt::Debug for MetadataSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_entries: BTreeMap<&str, &str> = self
            .entries
            .iter()
            .map(|(k, v)| {
                if is_sensitive_gps_tag(k) {
                    (k.as_str(), "<redacted>")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("MetadataSnapshot")
            .field("format", &self.format)
            .field("raw_exif_len", &self.raw_exif.as_ref().map(Vec::len))
            .field("xmp_packet_len", &self.xmp_packet.as_ref().map(Vec::len))
            .field("has_unreadable_xmp", &self.has_unreadable_xmp)
            .field("icc_profile_len", &self.icc_profile_len)
            .field("has_maker_note", &self.has_maker_note)
            .field("maker_note_len", &self.maker_note_len)
            .field("exif_little_endian", &self.exif_little_endian)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bits_per_sample", &self.bits_per_sample)
            .field("color_components", &self.color_components)
            .field("encoding_process", &self.encoding_process)
            .field("entry_count", &self.entries.len())
            .field("entries", &redacted_entries)
            .finish()
    }
}

/// Reads metadata from `path` assuming the file is local and already hydrated.
///
/// Prefer [`read_file_metadata`] whenever cloud-placeholder status is known.
pub fn read_metadata(path: &Path) -> Result<MetadataSnapshot, MetadataError> {
    read_file_metadata(path, false)
}

/// Reads metadata from `path` without modifying the file.
///
/// Refuses cloud placeholders (`is_cloud_placeholder == true`) **before**
/// opening disk (ADR 0007).
pub fn read_file_metadata(
    path: &Path,
    is_cloud_placeholder: bool,
) -> Result<MetadataSnapshot, MetadataError> {
    if is_cloud_placeholder {
        return Err(MetadataError::new(
            MetadataErrorCode::CloudPlaceholderBlocked,
            "refusing to open or hydrate cloud placeholder",
        ));
    }

    let file = File::open(path).map_err(reader_io_err)?;
    let mut bytes = Vec::new();
    file.take(MAX_METADATA_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(reader_io_err)?;
    if (bytes.len() as u64) > MAX_METADATA_FILE_BYTES {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "file exceeds metadata read limit",
        ));
    }

    let detected = detect_format_from_bytes(&bytes);
    read_bytes_metadata(&bytes, detected)
}

/// Reads metadata directly from an in-memory image buffer.
pub fn read_bytes_metadata(
    bytes: &[u8],
    format: ImageFormat,
) -> Result<MetadataSnapshot, MetadataError> {
    let mut snap = read_embedded_fields(bytes, format);
    if matches!(
        snap.format,
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
    ) && let Ok(digest) = extract_bitstream_digest(bytes, snap.format)
    {
        snap.image_data_hash = Some(digest);
        snap.entries
            .insert("composite.image_data_hash".to_owned(), encode_hex(&digest));
    }
    populate_composite_entries(&mut snap);
    Ok(snap)
}

/// Reads only what the file states about itself. Leaves out the digest of the pixel data
/// and the fields derived from others, which indexing thousands of files does not need.
pub fn read_embedded_fields(bytes: &[u8], format: ImageFormat) -> MetadataSnapshot {
    let resolved_format = if format == ImageFormat::Unknown {
        detect_format_from_bytes(bytes)
    } else {
        format
    };

    let mut snap = MetadataSnapshot {
        format: resolved_format,
        ..MetadataSnapshot::default()
    };

    populate_file_type_entries(&mut snap, resolved_format);

    match resolved_format {
        ImageFormat::Jpeg => parse_jpeg_container(bytes, &mut snap),
        ImageFormat::Png => parse_png_container(bytes, &mut snap),
        ImageFormat::WebP => parse_webp_container(bytes, &mut snap),
        ImageFormat::Heif | ImageFormat::Avif => parse_isobmff_readonly(bytes, &mut snap),
        ImageFormat::Gif | ImageFormat::Unknown => {}
    }

    if let Some(raw_exif) = snap.raw_exif.clone() {
        populate_from_exif_bytes(&mut snap, raw_exif);
    }

    if let Some(xmp_bytes) = snap.xmp_packet.as_deref()
        && let Ok(doc) = parse_xmp_packet(xmp_bytes)
    {
        populate_from_xmp(&mut snap, &doc);
        snap.xmp = Some(doc);
    }

    snap
}

/// Computes the canonical BLAKE3 digest over the compressed pixel-bearing
/// segments of JPEG, PNG, or WebP files by delegating to
/// [`crate::writer::bitstream_blake3`].
pub fn extract_bitstream_digest(
    bytes: &[u8],
    format: ImageFormat,
) -> Result<[u8; 32], MetadataError> {
    if !matches!(
        format,
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
    ) {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsupportedWriteFormat,
            "bitstream digest is supported only for JPEG, PNG, and WebP",
        ));
    }
    crate::writer::bitstream_blake3(bytes, format)
}

/// The format of a file according to its first bytes. Many files carry the wrong extension.
pub fn detect_format_from_bytes(bytes: &[u8]) -> ImageFormat {
    if is_jpeg_container(bytes) {
        ImageFormat::Jpeg
    } else if is_png_container(bytes) {
        ImageFormat::Png
    } else if is_webp_container(bytes) {
        ImageFormat::WebP
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ImageFormat::Gif
    } else if is_heif_or_avif_container(bytes) {
        if bytes.len() >= 12 && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis") {
            ImageFormat::Avif
        } else {
            ImageFormat::Heif
        }
    } else {
        ImageFormat::Unknown
    }
}

fn reader_io_err(err: std::io::Error) -> MetadataError {
    MetadataError::new(
        MetadataErrorCode::Io,
        format!("I/O error: {:?}", err.kind()),
    )
}

fn is_sensitive_gps_tag(tag_id: &str) -> bool {
    tag_id.starts_with("gps.")
}

fn populate_file_type_entries(snap: &mut MetadataSnapshot, format: ImageFormat) {
    let (file_type, ext, mime) = match format {
        ImageFormat::Jpeg => ("JPEG", "jpg", "image/jpeg"),
        ImageFormat::Png => ("PNG", "png", "image/png"),
        ImageFormat::WebP => ("WebP", "webp", "image/webp"),
        ImageFormat::Gif => ("GIF", "gif", "image/gif"),
        ImageFormat::Heif => ("HEIF", "heic", "image/heif"),
        ImageFormat::Avif => ("AVIF", "avif", "image/avif"),
        ImageFormat::Unknown => return,
    };
    snap.entries
        .insert("file.file_type".to_owned(), file_type.to_owned());
    snap.entries
        .insert("file.file_type_extension".to_owned(), ext.to_owned());
    snap.entries
        .insert("file.mime_type".to_owned(), mime.to_owned());
}

fn parse_jpeg_container(bytes: &[u8], snap: &mut MetadataSnapshot) {
    let owned = Bytes::copy_from_slice(bytes);
    let Ok(jpeg) = Jpeg::from_bytes(owned) else {
        return;
    };

    if let Some(exif) = jpeg.exif() {
        snap.raw_exif = Some(strip_exif_prefix(exif.as_ref()).to_vec());
    }
    if let Some(icc) = jpeg.icc_profile() {
        snap.icc_profile_len = Some(icc.len());
    }
    if let Some((w, h)) = jpeg.dimensions() {
        snap.width = Some(u32::from(w));
        snap.height = Some(u32::from(h));
    }

    for seg in jpeg.segments() {
        let marker = seg.marker();
        if marker == markers::APP1
            && snap.xmp_packet.is_none()
            && let Some(payload) = seg.contents().strip_prefix(XMP_JPEG_APP1_HEADER)
        {
            snap.xmp_packet = Some(payload.to_vec());
        } else if is_jpeg_sof_marker(marker) {
            parse_jpeg_sof_segment(marker, seg.contents(), snap);
        }
    }
}

fn is_jpeg_sof_marker(marker: u8) -> bool {
    matches!(
        marker,
        markers::SOF0..=markers::SOF3
            | markers::SOF5..=markers::SOF7
            | markers::SOF9..=markers::SOF11
            | markers::SOF13..=markers::SOF15
    )
}

fn parse_jpeg_sof_segment(marker: u8, contents: &[u8], snap: &mut MetadataSnapshot) {
    // SOF layout: precision(1), height(2), width(2), components(1), [id(1), hv(1), qt(1)]*
    if contents.len() < 6 {
        return;
    }
    let precision = contents[0];
    let height = u32::from(u16::from_be_bytes([contents[1], contents[2]]));
    let width = u32::from(u16::from_be_bytes([contents[3], contents[4]]));
    let components = contents[5];

    snap.bits_per_sample = Some(precision);
    snap.color_components = Some(components);
    snap.width = Some(width);
    snap.height = Some(height);

    let process = match marker {
        markers::SOF0 => "Baseline DCT, Huffman coding",
        markers::SOF1 => "Extended sequential DCT, Huffman coding",
        markers::SOF2 => "Progressive DCT, Huffman coding",
        markers::SOF3 => "Lossless (sequential), Huffman coding",
        markers::SOF9 => "Extended sequential DCT, arithmetic coding",
        markers::SOF10 => "Progressive DCT, arithmetic coding",
        markers::SOF11 => "Lossless (sequential), arithmetic coding",
        _ => "JPEG DCT",
    };
    snap.encoding_process = Some(process.to_owned());
    snap.entries
        .insert("file.encoding_process".to_owned(), process.to_owned());
    snap.entries
        .insert("file.bits_per_sample".to_owned(), precision.to_string());
    snap.entries
        .insert("file.color_components".to_owned(), components.to_string());

    if components == 3 && contents.len() >= 15 {
        let hv0 = contents[7];
        let h0 = hv0 >> 4;
        let v0 = hv0 & 0x0F;
        let h1 = contents[10] >> 4;
        let v1 = contents[10] & 0x0F;
        let h2 = contents[13] >> 4;
        let v2 = contents[13] & 0x0F;
        if h1 == 1 && v1 == 1 && h2 == 1 && v2 == 1 {
            let sub = match (h0, v0) {
                (1, 1) => "YCbCr4:4:4 (1 1)",
                (2, 1) => "YCbCr4:2:2 (2 1)",
                (1, 2) => "YCbCr4:4:0 (1 2)",
                (2, 2) => "YCbCr4:2:0 (2 2)",
                (4, 1) => "YCbCr4:1:1 (4 1)",
                (4, 2) => "YCbCr4:1:0 (4 2)",
                _ => "",
            };
            if !sub.is_empty() {
                snap.entries
                    .insert("file.ycbcr_sub_sampling".to_owned(), sub.to_owned());
            }
        }
    }
}

fn parse_png_container(bytes: &[u8], snap: &mut MetadataSnapshot) {
    let owned = Bytes::copy_from_slice(bytes);
    let Ok(png) = Png::from_bytes(owned) else {
        return;
    };

    if let Some(exif) = png.exif() {
        snap.raw_exif = Some(strip_exif_prefix(exif.as_ref()).to_vec());
    }
    if let Some(icc) = png.icc_profile() {
        snap.icc_profile_len = Some(icc.len());
    }
    if let Some((w, h)) = png.dimensions() {
        snap.width = Some(w);
        snap.height = Some(h);
    }

    if let Some(ihdr) = png.chunk_by_type(*b"IHDR") {
        let data = ihdr.contents();
        if data.len() >= 10 {
            let bit_depth = data[8];
            let color_type = data[9];
            let components = match color_type {
                0 | 3 => 1,
                2 => 3,
                4 => 2,
                6 => 4,
                _ => 0,
            };
            snap.bits_per_sample = Some(bit_depth);
            snap.entries
                .insert("file.bits_per_sample".to_owned(), bit_depth.to_string());
            if components > 0 {
                snap.color_components = Some(components);
                snap.entries
                    .insert("file.color_components".to_owned(), components.to_string());
            }
            let proc_name = "PNG Deflate";
            snap.encoding_process = Some(proc_name.to_owned());
            snap.entries
                .insert("file.encoding_process".to_owned(), proc_name.to_owned());
        }
    }

    for chunk in png.chunks_by_type(*b"iTXt") {
        match extract_png_itxt_xmp(chunk.contents()) {
            PngXmpChunk::Uncompressed(payload) => {
                snap.xmp_packet = Some(payload.to_vec());
                snap.has_unreadable_xmp = false;
                break;
            }
            PngXmpChunk::Compressed => {
                snap.has_unreadable_xmp = true;
            }
            PngXmpChunk::NotXmp => {}
        }
    }
}

enum PngXmpChunk<'a> {
    NotXmp,
    Compressed,
    Uncompressed(&'a [u8]),
}

fn extract_png_itxt_xmp(contents: &[u8]) -> PngXmpChunk<'_> {
    let prefix_len = XMP_PNG_ITXT_KEYWORD.len();
    if contents.len() < prefix_len + 5 || !contents.starts_with(XMP_PNG_ITXT_KEYWORD) {
        return PngXmpChunk::NotXmp;
    }
    if contents[prefix_len] != 0 {
        return PngXmpChunk::NotXmp;
    }
    let compression_flag = contents[prefix_len + 1];
    // Flag compressed XMP iTXt chunks so callers refuse destructive overwrite.
    if compression_flag != 0 {
        return PngXmpChunk::Compressed;
    }
    // Skip compression_method (1 byte), language_tag\0, translated_keyword\0.
    let mut pos = prefix_len + 3;
    let Some(lang_end) = contents
        .get(pos..)
        .and_then(|rest| rest.iter().position(|&b| b == 0))
    else {
        return PngXmpChunk::NotXmp;
    };
    pos = match pos.checked_add(lang_end + 1) {
        Some(p) => p,
        None => return PngXmpChunk::NotXmp,
    };
    let Some(trans_end) = contents
        .get(pos..)
        .and_then(|rest| rest.iter().position(|&b| b == 0))
    else {
        return PngXmpChunk::NotXmp;
    };
    pos = match pos.checked_add(trans_end + 1) {
        Some(p) => p,
        None => return PngXmpChunk::NotXmp,
    };
    contents
        .get(pos..)
        .map_or(PngXmpChunk::NotXmp, PngXmpChunk::Uncompressed)
}

fn parse_webp_container(bytes: &[u8], snap: &mut MetadataSnapshot) {
    let owned = Bytes::copy_from_slice(bytes);
    let Ok(webp) = WebP::from_bytes(owned) else {
        return;
    };

    if let Some(exif) = webp.exif() {
        snap.raw_exif = Some(strip_exif_prefix(exif.as_ref()).to_vec());
    }
    if let Some(icc) = webp.icc_profile() {
        snap.icc_profile_len = Some(icc.len());
    }
    if let Some((w, h)) = webp.dimensions() {
        snap.width = Some(w);
        snap.height = Some(h);
    }

    if let Some(xmp_chunk) = webp.chunk_by_id(*b"XMP ")
        && let Some(data) = xmp_chunk.content().data()
    {
        snap.xmp_packet = Some(data.to_vec());
    }

    let process = if webp.has_chunk(*b"VP8L") {
        Some("WebP Lossless (VP8L)")
    } else if webp.has_chunk(*b"VP8 ") {
        Some("WebP Lossy (VP8)")
    } else if webp.has_chunk(*b"ANIM") {
        Some("WebP Animated")
    } else {
        None
    };
    if let Some(proc_name) = process {
        snap.encoding_process = Some(proc_name.to_owned());
        snap.entries
            .insert("file.encoding_process".to_owned(), proc_name.to_owned());
    }
}

fn parse_isobmff_readonly(bytes: &[u8], snap: &mut MetadataSnapshot) {
    let mut cursor = Cursor::new(bytes);
    let parsed = match ExifReader::new().read_from_container(&mut cursor) {
        Ok(exif) => exif,
        Err(exif::Error::PartialResult(partial)) => partial.into_inner().0,
        Err(_) => return,
    };
    snap.raw_exif = Some(parsed.buf().to_vec());
}

fn strip_exif_prefix(raw: &[u8]) -> &[u8] {
    raw.strip_prefix(EXIF_HEADER_PREFIX).unwrap_or(raw)
}

fn populate_from_exif_bytes(snap: &mut MetadataSnapshot, raw_exif: Vec<u8>) {
    let parsed = match ExifReader::new().read_raw(raw_exif) {
        Ok(exif) => exif,
        Err(exif::Error::PartialResult(partial)) => partial.into_inner().0,
        Err(_) => return,
    };

    snap.exif_little_endian = Some(parsed.little_endian());
    let byte_order = if parsed.little_endian() {
        "Little-endian (Intel, II)"
    } else {
        "Big-endian (Motorola, MM)"
    };
    snap.entries
        .insert("file.exif_byte_order".to_owned(), byte_order.to_owned());

    // Capture MakerNote presence/size verbatim without dumping raw binary bytes.
    if let Some(mn) = parsed.get_field(Tag(Context::Exif, 0x927C), In::PRIMARY) {
        snap.has_maker_note = true;
        let len = match &mn.value {
            Value::Undefined(bytes, _) => bytes.len(),
            Value::Byte(bytes) => bytes.len(),
            Value::Ascii(parts) => parts.iter().map(Vec::len).sum(),
            Value::Unknown(_, count, _) => *count as usize,
            _ => 0,
        };
        snap.maker_note_len = Some(len);
        snap.entries
            .insert("exif.maker_note".to_owned(), format!("{len} bytes"));
    }

    let lat_ref = get_ascii_char(&parsed, Tag(Context::Gps, 0x0001));
    let lon_ref = get_ascii_char(&parsed, Tag(Context::Gps, 0x0003));
    let alt_ref = parsed
        .get_field(Tag(Context::Gps, 0x0005), In::PRIMARY)
        .and_then(|f| f.value.get_uint(0));

    for tag_def in TAG_CATALOG {
        if tag_def.id == "exif.maker_note" {
            continue;
        }
        let Some(tag_num) = tag_def.exif_tag_id else {
            continue;
        };
        let Some(context) = ifd_context_for_path(tag_def.ifd_path) else {
            continue;
        };
        let Some(field) = parsed.get_field(Tag(context, tag_num), In::PRIMARY) else {
            continue;
        };

        let formatted = match tag_def.id {
            "gps.latitude" => format_gps_dms_signed(&field.value, lat_ref, 'S'),
            "gps.longitude" => format_gps_dms_signed(&field.value, lon_ref, 'W'),
            "gps.altitude" => format_gps_altitude(&field.value, alt_ref),
            "gps.time_stamp" => format_gps_timestamp(&field.value),
            "gps.version_id" => format_byte_dotted(&field.value),
            "exif.exposure_time" => format_exposure_time(&field.value),
            "exif.f_number"
            | "exif.focal_length"
            | "exif.max_aperture_value"
            | "exif.digital_zoom_ratio"
            | "exif.subject_distance"
            | "exif.gamma"
            | "gps.img_direction"
            | "gps.speed"
            | "ifd0.x_resolution"
            | "ifd0.y_resolution" => format_first_rational(&field.value),
            "exif.exposure_compensation"
            | "exif.shutter_speed_value"
            | "exif.aperture_value"
            | "exif.brightness_value" => format_first_srational(&field.value),
            "exif.lens_info" => format_lens_info(&field.value),
            "exif.exif_version" => format_ascii_or_undefined_bytes(&field.value),
            "exif.components_configuration" => format_components_configuration(&field.value),
            "exif.user_comment" | "gps.processing_method" => {
                format_user_comment(&field.value, parsed.little_endian())
            }
            _ => format_generic_field(field),
        };

        if let Some(val) = formatted
            && !val.trim().is_empty()
        {
            snap.entries.insert(tag_def.id.to_owned(), val);
        }
    }
}

fn ifd_context_for_path(ifd_path: &str) -> Option<Context> {
    if ifd_path.starts_with("IFD0:") {
        Some(Context::Tiff)
    } else if ifd_path.starts_with("ExifIFD:") {
        Some(Context::Exif)
    } else if ifd_path.starts_with("GPS:") {
        Some(Context::Gps)
    } else {
        None
    }
}

fn get_ascii_char(exif: &exif::Exif, tag: Tag) -> Option<char> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    if let Value::Ascii(parts) = &field.value
        && let Some(first) = parts.first()
        && let Some(&b) = first.first()
    {
        return Some((b as char).to_ascii_uppercase());
    }
    None
}

fn format_ascii_parts(parts: &[Vec<u8>]) -> Option<String> {
    let joined: Vec<String> = parts
        .iter()
        .filter_map(|p| {
            let trimmed = p
                .iter()
                .copied()
                .take_while(|&b| b != 0)
                .collect::<Vec<_>>();
            String::from_utf8(trimmed).ok()
        })
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if joined.is_empty() {
        None
    } else {
        Some(joined.join(" "))
    }
}

fn format_generic_field(field: &Field) -> Option<String> {
    match &field.value {
        Value::Ascii(parts) => format_ascii_parts(parts),
        Value::Byte(v) => v.first().map(u8::to_string),
        Value::Short(v) => v.first().map(u16::to_string),
        Value::Long(v) => v.first().map(u32::to_string),
        Value::SByte(v) => v.first().map(i8::to_string),
        Value::SShort(v) => v.first().map(i16::to_string),
        Value::SLong(v) => v.first().map(i32::to_string),
        Value::Rational(_) => format_first_rational(&field.value),
        Value::SRational(_) => format_first_srational(&field.value),
        Value::Float(v) => v.first().map(|x| format_trimmed(f64::from(*x), 4)),
        Value::Double(v) => v.first().map(|x| format_trimmed(*x, 6)),
        Value::Undefined(bytes, _) => {
            let clean: Vec<u8> = bytes.iter().copied().take_while(|&b| b != 0).collect();
            std::str::from_utf8(&clean)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        }
        Value::Unknown(..) => None,
    }
}

fn format_exposure_time(val: &Value) -> Option<String> {
    let Value::Rational(rs) = val else {
        return None;
    };
    let r = rs.first()?;
    if r.denom == 0 {
        return None;
    }
    let g = gcd_u32(r.num, r.denom);
    let num = r.num / g;
    let den = r.denom / g;
    if den == 1 {
        Some(num.to_string())
    } else if num < den {
        Some(format!("{num}/{den}"))
    } else {
        Some(format_trimmed(f64::from(num) / f64::from(den), 4))
    }
}

fn format_first_rational(val: &Value) -> Option<String> {
    let Value::Rational(rs) = val else {
        return None;
    };
    let r = rs.first()?;
    if r.denom == 0 {
        return None;
    }
    Some(format_trimmed(r.to_f64(), 4))
}

fn format_first_srational(val: &Value) -> Option<String> {
    let Value::SRational(rs) = val else {
        return None;
    };
    let r = rs.first()?;
    if r.denom == 0 {
        return None;
    }
    let f = r.to_f64();
    if f > 0.0 {
        Some(format!("+{}", format_trimmed(f, 3)))
    } else {
        Some(format_trimmed(f, 3))
    }
}

fn format_lens_info(val: &Value) -> Option<String> {
    let Value::Rational(rs) = val else {
        return None;
    };
    if rs.len() < 4 || rs[0].denom == 0 || rs[1].denom == 0 || rs[2].denom == 0 || rs[3].denom == 0
    {
        return None;
    }
    let min_fl = format_trimmed(rs[0].to_f64(), 2);
    let max_fl = format_trimmed(rs[1].to_f64(), 2);
    let min_ap = format_trimmed(rs[2].to_f64(), 2);
    let max_ap = format_trimmed(rs[3].to_f64(), 2);
    Some(format!("{min_fl}-{max_fl}mm f/{min_ap}-{max_ap}"))
}

fn format_gps_dms_signed(val: &Value, ref_char: Option<char>, neg_char: char) -> Option<String> {
    let Value::Rational(rs) = val else {
        return None;
    };
    if rs.len() < 3 || rs[0].denom == 0 || rs[1].denom == 0 || rs[2].denom == 0 {
        return None;
    }
    let mut deg = rs[0].to_f64() + rs[1].to_f64() / 60.0 + rs[2].to_f64() / 3600.0;
    if !deg.is_finite() {
        return None;
    }
    if ref_char == Some(neg_char) {
        deg = -deg;
    }
    Some(format!("{deg:.6}"))
}

fn format_gps_altitude(val: &Value, alt_ref: Option<u32>) -> Option<String> {
    let Value::Rational(rs) = val else {
        return None;
    };
    let r = rs.first()?;
    if r.denom == 0 {
        return None;
    }
    let mut alt = r.to_f64();
    if alt_ref == Some(1) {
        alt = -alt;
    }
    Some(format_trimmed(alt, 2))
}

fn format_gps_timestamp(val: &Value) -> Option<String> {
    let Value::Rational(rs) = val else {
        return None;
    };
    if rs.len() < 3 || rs[0].denom == 0 || rs[1].denom == 0 || rs[2].denom == 0 {
        return None;
    }
    let hf = rs[0].to_f64();
    let mf = rs[1].to_f64();
    let sf = rs[2].to_f64();
    if !hf.is_finite() || !mf.is_finite() || !sf.is_finite() || hf < 0.0 || mf < 0.0 || sf < 0.0 {
        return None;
    }
    let mut h = hf.round() as u32;
    let mut m = mf.round() as u32;
    let mut s = sf.round() as u32;
    if s >= 60 {
        m = m.saturating_add(s / 60);
        s %= 60;
    }
    if m >= 60 {
        h = h.saturating_add(m / 60);
        m %= 60;
    }
    h %= 24;
    Some(format!("{h:02}:{m:02}:{s:02}"))
}

fn format_byte_dotted(val: &Value) -> Option<String> {
    let Value::Byte(bytes) = val else {
        return None;
    };
    if bytes.is_empty() {
        return None;
    }
    Some(
        bytes
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join("."),
    )
}

fn format_ascii_or_undefined_bytes(val: &Value) -> Option<String> {
    match val {
        Value::Undefined(bytes, _) => std::str::from_utf8(bytes)
            .ok()
            .map(|s| s.trim_end_matches('\0').to_owned()),
        Value::Ascii(parts) => format_ascii_parts(parts),
        _ => None,
    }
}

fn format_components_configuration(val: &Value) -> Option<String> {
    let Value::Undefined(bytes, _) = val else {
        return None;
    };
    let names: Vec<&str> = bytes
        .iter()
        .map(|&b| match b {
            0 => "-",
            1 => "Y",
            2 => "Cb",
            3 => "Cr",
            4 => "R",
            5 => "G",
            6 => "B",
            _ => "?",
        })
        .collect();
    Some(names.join(" "))
}

fn format_user_comment(val: &Value, little_endian: bool) -> Option<String> {
    let bytes = match val {
        Value::Undefined(b, _) => b.as_slice(),
        Value::Ascii(parts) => return format_ascii_parts(parts),
        _ => return None,
    };
    if bytes.len() < 8 {
        let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        let stripped = &bytes[..end];
        if stripped.contains(&0) {
            return None;
        }
        return std::str::from_utf8(stripped)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }
    let (prefix, body) = bytes.split_at(8);
    if prefix == b"ASCII\0\0\0" || prefix == [0u8; 8].as_slice() {
        let end = body.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        let stripped = &body[..end];
        // Reject interior NULs so trailing structured payloads cannot hide past truncation.
        if stripped.contains(&0) {
            return None;
        }
        std::str::from_utf8(stripped)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    } else if prefix == b"UNICODE\0" {
        if !body.len().is_multiple_of(2) {
            return None;
        }
        let units: Vec<u16> = body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| {
                if little_endian {
                    u16::from_le_bytes(c)
                } else {
                    u16::from_be_bytes(c)
                }
            })
            .take_while(|&u| u != 0)
            .collect();
        String::from_utf16(&units)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    } else {
        None
    }
}

fn populate_from_xmp(snap: &mut MetadataSnapshot, doc: &XmpDocument) {
    if let Some(tk) = &doc.toolkit {
        snap.entries
            .insert("xmp.xmp_toolkit".to_owned(), tk.clone());
    }

    const MAPPINGS: &[(&str, &str)] = &[
        ("dc:title", "xmp.dc.title"),
        ("dc:description", "xmp.dc.description"),
        ("dc:creator", "xmp.dc.creator"),
        ("dc:rights", "xmp.dc.rights"),
        ("dc:subject", "xmp.dc.subject"),
        ("xmp:Rating", "xmp.xmp.rating"),
        ("xmp:Label", "xmp.xmp.label"),
        ("xmp:CreateDate", "xmp.xmp.create_date"),
        ("xmp:ModifyDate", "xmp.xmp.modify_date"),
        ("aux:Firmware", "xmp.aux.firmware"),
        ("photoshop:Headline", "iptc.headline"),
        ("photoshop:City", "iptc.city"),
        ("photoshop:Country", "iptc.country"),
    ];

    for &(xmp_key, tag_id) in MAPPINGS {
        if let Some(val) = doc.property(xmp_key)
            && !val.trim().is_empty()
        {
            snap.entries.insert(tag_id.to_owned(), val.to_owned());
        }
    }

    // Populate fallback EXIF fields from XMP only when absent from EXIF IFDs.
    const FALLBACKS: &[(&str, &str)] = &[
        ("aux:Lens", "exif.lens_model"),
        ("aux:LensInfo", "exif.lens_info"),
        ("xmp:CreatorTool", "ifd0.software"),
        ("photoshop:DateCreated", "exif.date_time_original"),
        ("tiff:Make", "ifd0.make"),
        ("tiff:Model", "ifd0.model"),
        ("tiff:Orientation", "ifd0.orientation"),
        ("exif:DateTimeOriginal", "exif.date_time_original"),
    ];

    for &(xmp_key, tag_id) in FALLBACKS {
        if !snap.entries.contains_key(tag_id)
            && let Some(val) = doc.property(xmp_key)
            && !val.trim().is_empty()
        {
            snap.entries.insert(tag_id.to_owned(), val.to_owned());
        }
    }
}

fn populate_composite_entries(snap: &mut MetadataSnapshot) {
    if snap.width.is_none() {
        snap.width = snap
            .entries
            .get("exif.exif_image_width")
            .and_then(|s| s.parse::<u32>().ok());
    }
    if snap.height.is_none() {
        snap.height = snap
            .entries
            .get("exif.exif_image_height")
            .and_then(|s| s.parse::<u32>().ok());
    }
    if let (Some(w), Some(h)) = (snap.width, snap.height) {
        snap.entries
            .insert("file.image_width".to_owned(), w.to_string());
        snap.entries
            .insert("file.image_height".to_owned(), h.to_string());
        snap.entries
            .insert("composite.image_size".to_owned(), format!("{w}x{h}"));
        let mp = (f64::from(w) * f64::from(h)) / 1_000_000.0;
        let mp_str = if mp < 1.0 {
            format!("{mp:.3}")
        } else {
            format!("{mp:.1}")
        };
        snap.entries
            .insert("composite.megapixels".to_owned(), mp_str);
    }

    if let Some(fnum) = snap.entries.get("exif.f_number").cloned() {
        snap.entries.insert("composite.aperture".to_owned(), fnum);
    }
    if let Some(shutter) = snap.entries.get("exif.exposure_time").cloned() {
        snap.entries
            .insert("composite.shutter_speed".to_owned(), shutter);
    }
    if let (Some(fl35), Some(fl)) = (
        snap.entries
            .get("exif.focal_length_35mm")
            .and_then(|s| s.parse::<f64>().ok()),
        snap.entries
            .get("exif.focal_length")
            .and_then(|s| s.parse::<f64>().ok()),
    ) && fl > 0.0
    {
        let ratio = fl35 / fl;
        if ratio.is_finite() {
            snap.entries.insert(
                "composite.scale_factor_35efl".to_owned(),
                format_trimmed(ratio, 2),
            );
        }
    }
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

fn format_trimmed(val: f64, decimals: usize) -> String {
    let s = format!("{val:.decimals$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use img_parts::jpeg::JpegSegment;
    use img_parts::png::PngChunk;
    use img_parts::riff::{RiffChunk, RiffContent};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn build_sample_tiff() -> Vec<u8> {
        let mut buf = Vec::new();
        let write_u16 = |b: &mut Vec<u8>, v: u16| b.extend_from_slice(&v.to_le_bytes());
        let write_u32 = |b: &mut Vec<u8>, v: u32| b.extend_from_slice(&v.to_le_bytes());

        // TIFF Header (LE): 8 bytes
        buf.extend_from_slice(b"II");
        write_u16(&mut buf, 42);
        write_u32(&mut buf, 8);

        // IFD0 at offset 8: 4 entries (Make, Orientation, ExifIFD, GPSIFD)
        let ifd0_count = 4u16;
        let ifd0_end = 8 + 2 + usize::from(ifd0_count) * 12 + 4; // 62
        let make_bytes = b"SONY\0";
        let make_off = ifd0_end as u32; // 62
        let exif_ifd_off = (ifd0_end + 8) as u32; // 70 (aligned)

        // ExifIFD: 4 entries (ExposureTime, DateTimeOriginal, MakerNote, ISO)
        let exif_count = 4u16;
        let exif_end = exif_ifd_off as usize + 2 + usize::from(exif_count) * 12 + 4; // 124
        let exp_off = exif_end as u32; // 124 (8 bytes)
        let dt_bytes = b"2026:05:01 14:30:00\0"; // 20 bytes
        let dt_off = exp_off + 8; // 132
        let mn_bytes = b"SONY_MN_DATA_1234"; // 17 bytes
        let mn_off = dt_off + 20; // 152
        let gps_ifd_off = mn_off + 18; // 170

        // GPS IFD: 2 entries (GPSLatitudeRef, GPSLatitude)
        let gps_count = 2u16;
        let gps_end = gps_ifd_off as usize + 2 + usize::from(gps_count) * 12 + 4; // 200
        let lat_off = gps_end as u32; // 200 (24 bytes)

        write_u16(&mut buf, ifd0_count);
        // Make (0x010F), ASCII(2), count 5
        write_u16(&mut buf, 0x010F);
        write_u16(&mut buf, 2);
        write_u32(&mut buf, make_bytes.len() as u32);
        write_u32(&mut buf, make_off);
        // Orientation (0x0112), SHORT(3), count 1, value 6
        write_u16(&mut buf, 0x0112);
        write_u16(&mut buf, 3);
        write_u32(&mut buf, 1);
        write_u16(&mut buf, 6);
        write_u16(&mut buf, 0);
        // ExifIFD pointer (0x8769), LONG(4)
        write_u16(&mut buf, 0x8769);
        write_u16(&mut buf, 4);
        write_u32(&mut buf, 1);
        write_u32(&mut buf, exif_ifd_off);
        // GPSIFD pointer (0x8825), LONG(4)
        write_u16(&mut buf, 0x8825);
        write_u16(&mut buf, 4);
        write_u32(&mut buf, 1);
        write_u32(&mut buf, gps_ifd_off);
        // Next IFD = 0
        write_u32(&mut buf, 0);
        assert_eq!(buf.len(), ifd0_end);

        // Make payload padded to 8 bytes
        buf.extend_from_slice(make_bytes);
        buf.extend_from_slice(&[0, 0, 0]);
        assert_eq!(buf.len(), exif_ifd_off as usize);

        // ExifIFD entries (sorted by tag ID)
        write_u16(&mut buf, exif_count);
        // ExposureTime (0x829A), RATIONAL(5), count 1
        write_u16(&mut buf, 0x829A);
        write_u16(&mut buf, 5);
        write_u32(&mut buf, 1);
        write_u32(&mut buf, exp_off);
        // ISO (0x8827), SHORT(3), count 1, value 400
        write_u16(&mut buf, 0x8827);
        write_u16(&mut buf, 3);
        write_u32(&mut buf, 1);
        write_u16(&mut buf, 400);
        write_u16(&mut buf, 0);
        // DateTimeOriginal (0x9003), ASCII(2), count 20
        write_u16(&mut buf, 0x9003);
        write_u16(&mut buf, 2);
        write_u32(&mut buf, dt_bytes.len() as u32);
        write_u32(&mut buf, dt_off);
        // MakerNote (0x927C), UNDEFINED(7), count 17
        write_u16(&mut buf, 0x927C);
        write_u16(&mut buf, 7);
        write_u32(&mut buf, mn_bytes.len() as u32);
        write_u32(&mut buf, mn_off);
        write_u32(&mut buf, 0);
        assert_eq!(buf.len(), exp_off as usize);

        write_u32(&mut buf, 1);
        write_u32(&mut buf, 125);
        buf.extend_from_slice(dt_bytes);
        buf.extend_from_slice(mn_bytes);
        buf.push(0); // pad to 18 bytes
        assert_eq!(buf.len(), gps_ifd_off as usize);

        // GPS IFD
        write_u16(&mut buf, gps_count);
        // GPSLatitudeRef (0x0001), ASCII(2), count 2, inline "N\0"
        write_u16(&mut buf, 0x0001);
        write_u16(&mut buf, 2);
        write_u32(&mut buf, 2);
        buf.extend_from_slice(b"N\0\0\0");
        // GPSLatitude (0x0002), RATIONAL(5), count 3
        write_u16(&mut buf, 0x0002);
        write_u16(&mut buf, 5);
        write_u32(&mut buf, 3);
        write_u32(&mut buf, lat_off);
        write_u32(&mut buf, 0);
        assert_eq!(buf.len(), lat_off as usize);

        // 35 deg 30 min 0 sec
        write_u32(&mut buf, 35);
        write_u32(&mut buf, 1);
        write_u32(&mut buf, 30);
        write_u32(&mut buf, 1);
        write_u32(&mut buf, 0);
        write_u32(&mut buf, 1);
        buf
    }

    fn minimal_jpeg_with_exif_and_xmp(tiff: &[u8], xmp: &[u8]) -> Vec<u8> {
        let base: &[u8] = &[
            0xFF, 0xD8, // SOI
            0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x02, 0x00, 0x04, 0x03, // SOF0 4x2 3-comp
            0x01, 0x22, 0x00, 0x02, 0x11, 0x00, 0x03, 0x11, 0x00, // 4:2:0
            0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, // SOS
            0x3F, 0xFF, 0xD9, // Entropy + EOI
        ];
        let mut jpeg = Jpeg::from_bytes(Bytes::copy_from_slice(base)).expect("parse base jpeg");
        jpeg.set_exif(Some(Bytes::copy_from_slice(tiff)));
        let mut xmp_seg = Vec::from(XMP_JPEG_APP1_HEADER);
        xmp_seg.extend_from_slice(xmp);
        jpeg.segments_mut().insert(
            0,
            JpegSegment::new_with_contents(markers::APP1, Bytes::from(xmp_seg)),
        );
        jpeg.encoder().bytes().to_vec()
    }

    fn minimal_png_with_exif_and_xmp(tiff: &[u8], xmp: &[u8]) -> Vec<u8> {
        let mut raw = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        let ihdr_data: [u8; 13] = [
            0, 0, 0, 2, // width = 2
            0, 0, 0, 2, // height = 2
            8, 6, 0, 0, 0, // 8-bit RGBA
        ];
        let crc32_ieee = |kind: &[u8; 4], data: &[u8]| -> u32 {
            let mut crc = !0u32;
            for &b in kind.iter().chain(data.iter()) {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        };
        let push_chunk = |out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(&kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&crc32_ieee(&kind, data).to_be_bytes());
        };
        push_chunk(&mut raw, *b"IHDR", &ihdr_data);
        push_chunk(
            &mut raw,
            *b"IDAT",
            &[0x78, 0x9C, 0x63, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01],
        );
        push_chunk(&mut raw, *b"IEND", &[]);

        let mut png = Png::from_bytes(Bytes::from(raw)).expect("parse png");
        png.set_exif(Some(Bytes::copy_from_slice(tiff)));
        let mut itxt = Vec::from(XMP_PNG_ITXT_KEYWORD);
        itxt.extend_from_slice(&[0, 0, 0, 0, 0]);
        itxt.extend_from_slice(xmp);
        png.chunks_mut()
            .insert(1, PngChunk::new(*b"iTXt", Bytes::from(itxt)));
        png.encoder().bytes().to_vec()
    }

    fn minimal_webp_with_exif_and_xmp(tiff: &[u8], xmp: &[u8]) -> Vec<u8> {
        // Minimal lossless VP8L header (width-1=1, height-1=1 -> 2x2) inside RIFF/WEBP.
        let vp8l_payload: [u8; 8] = [0x2F, 0x01, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00];
        let riff_size = 4u32 + 8 + vp8l_payload.len() as u32;
        let mut raw = Vec::new();
        raw.extend_from_slice(b"RIFF");
        raw.extend_from_slice(&riff_size.to_le_bytes());
        raw.extend_from_slice(b"WEBP");
        raw.extend_from_slice(b"VP8L");
        raw.extend_from_slice(&(vp8l_payload.len() as u32).to_le_bytes());
        raw.extend_from_slice(&vp8l_payload);

        let mut webp = WebP::from_bytes(Bytes::from(raw)).expect("build webp");
        webp.set_exif(Some(Bytes::copy_from_slice(tiff)));
        webp.chunks_mut().push(RiffChunk::new(
            *b"XMP ",
            RiffContent::Data(Bytes::copy_from_slice(xmp)),
        ));
        webp.encoder().bytes().to_vec()
    }

    #[test]
    fn reads_jpeg_exif_xmp_derived_tags_and_redacts_gps_in_debug() {
        let tiff = build_sample_tiff();
        let mut xmp = XmpDocument::default();
        xmp.set_property("dc:title", "Kyoto Dusk");
        xmp.set_property("xmp:Rating", "5");
        let xmp_bytes = xmp.serialize_packet().expect("serialize xmp");

        let jpeg_a = minimal_jpeg_with_exif_and_xmp(&tiff, &xmp_bytes);
        let snap = read_bytes_metadata(&jpeg_a, ImageFormat::Unknown).expect("read jpeg");

        assert_eq!(snap.format, ImageFormat::Jpeg);
        assert_eq!(snap.raw_exif.as_deref(), Some(tiff.as_slice()));
        assert!(snap.has_maker_note);
        assert_eq!(snap.maker_note_len, Some(17));
        assert_eq!(snap.exif_little_endian, Some(true));
        assert_eq!(snap.orientation(), Orientation::from_exif(6));
        assert_eq!(snap.get("ifd0.make"), Some("SONY"));
        assert_eq!(
            snap.get("exif.date_time_original"),
            Some("2026:05:01 14:30:00")
        );
        assert_eq!(snap.get("exif.exposure_time"), Some("1/125"));
        assert_eq!(snap.get("exif.iso"), Some("400"));
        assert_eq!(snap.get("xmp.dc.title"), Some("Kyoto Dusk"));
        assert_eq!(snap.get("xmp.xmp.rating"), Some("5"));
        assert_eq!(
            snap.get("file.exif_byte_order"),
            Some("Little-endian (Intel, II)")
        );
        assert_eq!(snap.get("file.bits_per_sample"), Some("8"));
        assert_eq!(snap.get("file.color_components"), Some("3"));
        assert_eq!(
            snap.get("file.ycbcr_sub_sampling"),
            Some("YCbCr4:2:0 (2 2)")
        );
        assert_eq!(snap.get("composite.image_size"), Some("4x2"));
        assert!(snap.get("composite.megapixels").is_some());
        assert_eq!(
            snap.get("composite.image_data_hash").map(str::len),
            Some(64)
        );

        // GPS coordinates are parsed but redacted from Debug.
        assert_eq!(snap.get("gps.latitude"), Some("35.500000"));
        let dbg = format!("{snap:?}");
        assert!(!dbg.contains("35.500000"));
        assert!(dbg.contains("<redacted>"));

        // Modifying metadata must NOT change the compressed bitstream digest.
        let mut xmp2 = XmpDocument::default();
        xmp2.set_property("dc:title", "Different Title");
        let jpeg_b = minimal_jpeg_with_exif_and_xmp(&tiff, &xmp2.serialize_packet().expect("xmp2"));
        let d_a = extract_bitstream_digest(&jpeg_a, ImageFormat::Jpeg).expect("digest a");
        let d_b = extract_bitstream_digest(&jpeg_b, ImageFormat::Jpeg).expect("digest b");
        assert_eq!(d_a, d_b);
        assert_eq!(
            snap.image_data_hash,
            Some(crate::writer::bitstream_blake3(&jpeg_a, ImageFormat::Jpeg).expect("writer jpeg"))
        );
    }

    #[test]
    fn reads_png_and_webp_metadata_and_digests() {
        let tiff = build_sample_tiff();
        let mut xmp = XmpDocument::default();
        xmp.set_property("dc:description", "Test Desc");
        let xmp_bytes = xmp.serialize_packet().expect("xmp");

        let png_bytes = minimal_png_with_exif_and_xmp(&tiff, &xmp_bytes);
        let png_snap = read_bytes_metadata(&png_bytes, ImageFormat::Unknown).expect("read png");
        assert_eq!(png_snap.format, ImageFormat::Png);
        assert_eq!(png_snap.get("ifd0.make"), Some("SONY"));
        assert_eq!(png_snap.get("xmp.dc.description"), Some("Test Desc"));
        assert_eq!(png_snap.get("composite.image_size"), Some("2x2"));
        assert_eq!(
            png_snap.image_data_hash,
            Some(
                crate::writer::bitstream_blake3(&png_bytes, ImageFormat::Png).expect("writer png")
            )
        );

        let webp_bytes = minimal_webp_with_exif_and_xmp(&tiff, &xmp_bytes);
        let webp_snap = read_bytes_metadata(&webp_bytes, ImageFormat::Unknown).expect("read webp");
        assert_eq!(webp_snap.format, ImageFormat::WebP);
        assert_eq!(webp_snap.get("ifd0.make"), Some("SONY"));
        assert_eq!(webp_snap.get("xmp.dc.description"), Some("Test Desc"));
        assert_eq!(
            webp_snap.image_data_hash,
            Some(
                crate::writer::bitstream_blake3(&webp_bytes, ImageFormat::WebP)
                    .expect("writer webp")
            )
        );
    }

    #[test]
    fn image_data_hash_matches_writer_digest_and_skips_readonly_formats() {
        let tiff = build_sample_tiff();
        let xmp_bytes = XmpDocument::default().serialize_packet().expect("xmp");

        for (format, bytes) in [
            (
                ImageFormat::Jpeg,
                minimal_jpeg_with_exif_and_xmp(&tiff, &xmp_bytes),
            ),
            (
                ImageFormat::Png,
                minimal_png_with_exif_and_xmp(&tiff, &xmp_bytes),
            ),
            (
                ImageFormat::WebP,
                minimal_webp_with_exif_and_xmp(&tiff, &xmp_bytes),
            ),
        ] {
            let expected = crate::writer::bitstream_blake3(&bytes, format).expect("writer digest");
            let snap = read_bytes_metadata(&bytes, format).expect("read bytes");
            assert_eq!(snap.image_data_hash, Some(expected), "format {format:?}");
            assert_eq!(
                snap.get("composite.image_data_hash"),
                Some(encode_hex(&expected).as_str()),
                "hex hash for {format:?}"
            );
        }

        for readonly in [
            ImageFormat::Heif,
            ImageFormat::Avif,
            ImageFormat::Gif,
            ImageFormat::Unknown,
        ] {
            let err = extract_bitstream_digest(b"placeholder", readonly)
                .expect_err("readonly format must reject bitstream digest");
            assert_eq!(err.code(), MetadataErrorCode::UnsupportedWriteFormat);
            let snap = read_bytes_metadata(b"placeholder", readonly).expect("graceful read");
            assert_eq!(snap.image_data_hash, None);
            assert_eq!(snap.get("composite.image_data_hash"), None);
        }
    }

    #[test]
    fn refuses_cloud_placeholder_and_handles_corrupt_input_gracefully() {
        let bogus_path = Path::new("Z:\\never-open-cloud\\photo.jpg");
        let err = read_file_metadata(bogus_path, true).expect_err("cloud blocked");
        assert_eq!(err.code(), MetadataErrorCode::CloudPlaceholderBlocked);

        let corrupt = read_bytes_metadata(b"not an image", ImageFormat::Jpeg).expect("graceful");
        assert_eq!(corrupt.format, ImageFormat::Jpeg);
        assert!(corrupt.raw_exif.is_none());
        assert!(corrupt.image_data_hash.is_none());

        let dir = std::env::temp_dir().join(format!(
            "albumen_reader_test_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("sample.jpg");
        let tiff = build_sample_tiff();
        let bytes = minimal_jpeg_with_exif_and_xmp(&tiff, b"");
        let mut fixture = File::create(&path).expect("create test fixture");
        std::io::Write::write_all(&mut fixture, &bytes).expect("write test fixture");
        drop(fixture);

        let from_disk = read_file_metadata(&path, false).expect("read disk");
        assert_eq!(from_disk.get("ifd0.make"), Some("SONY"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_comment_respects_endianness_and_rejects_interior_nul() {
        let mut be_unicode = b"UNICODE\0".to_vec();
        for ch in "京都".encode_utf16() {
            be_unicode.extend_from_slice(&ch.to_be_bytes());
        }
        assert_eq!(
            format_user_comment(&Value::Undefined(be_unicode, 0), false),
            Some("京都".to_owned())
        );

        let mut le_unicode = b"UNICODE\0".to_vec();
        for ch in "Tokyo".encode_utf16() {
            le_unicode.extend_from_slice(&ch.to_le_bytes());
        }
        assert_eq!(
            format_user_comment(&Value::Undefined(le_unicode, 0), true),
            Some("Tokyo".to_owned())
        );

        let spoofed = b"ASCII\0\0\0ok\0{\"ai\":true}".to_vec();
        assert_eq!(
            format_user_comment(&Value::Undefined(spoofed, 0), true),
            None
        );

        let padded = b"ASCII\0\0\0hello\0\0".to_vec();
        assert_eq!(
            format_user_comment(&Value::Undefined(padded, 0), true),
            Some("hello".to_owned())
        );
    }

    #[test]
    fn gps_timestamp_carries_rounded_seconds_and_png_flags_compressed_xmp() {
        let ts = Value::Rational(vec![
            exif::Rational::from((23, 1)),
            exif::Rational::from((59, 1)),
            exif::Rational::from((119, 2)), // 59.5 -> rounds to 60 -> carries to 00:00:00
        ]);
        assert_eq!(format_gps_timestamp(&ts), Some("00:00:00".to_owned()));

        let mut compressed_itxt = Vec::from(XMP_PNG_ITXT_KEYWORD);
        compressed_itxt.extend_from_slice(&[0, 1, 0, 0, 0, 0x78, 0x9C]);
        assert!(matches!(
            extract_png_itxt_xmp(&compressed_itxt),
            PngXmpChunk::Compressed
        ));

        let mut raw_png = minimal_png_with_exif_and_xmp(&build_sample_tiff(), b"");
        let mut png = Png::from_bytes(Bytes::from(std::mem::take(&mut raw_png))).expect("png");
        png.chunks_mut().retain(|c| c.kind() != *b"iTXt");
        png.chunks_mut()
            .insert(1, PngChunk::new(*b"iTXt", Bytes::from(compressed_itxt)));
        let snap = read_bytes_metadata(&png.encoder().bytes(), ImageFormat::Png)
            .expect("read compressed xmp png");
        assert!(snap.has_unreadable_xmp);
        assert!(snap.xmp_packet.is_none());

        // Fallback to EXIF image dimensions when container geometry is absent.
        let mut empty_dim = MetadataSnapshot::default();
        empty_dim
            .entries
            .insert("exif.exif_image_width".to_owned(), "4000".to_owned());
        empty_dim
            .entries
            .insert("exif.exif_image_height".to_owned(), "3000".to_owned());
        populate_composite_entries(&mut empty_dim);
        assert_eq!(empty_dim.width, Some(4000));
        assert_eq!(empty_dim.height, Some(3000));
        assert_eq!(empty_dim.get("composite.image_size"), Some("4000x3000"));
        assert_eq!(empty_dim.get("composite.megapixels"), Some("12.0"));
    }
}
