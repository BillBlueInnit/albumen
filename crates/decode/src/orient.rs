//! The few Exif fields that decoding needs: the orientation and the embedded thumbnail.
//! Everything else is up to `albumen-metadata`.

use std::ops::Range;

use albumen_model::Orientation;

const EXIF_PREFIX: &[u8] = b"Exif\0\0";
const TIFF_MAGIC: u16 = 42;
const TAG_ORIENTATION: u16 = 0x0112;
const TAG_THUMBNAIL_OFFSET: u16 = 0x0201;
const TAG_THUMBNAIL_LENGTH: u16 = 0x0202;
const TYPE_SHORT: u16 = 3;
const TYPE_LONG: u16 = 4;
const ENTRY_LEN: usize = 12;

/// A TIFF block of either byte order. Offsets in it may point anywhere.
struct Tiff<'a> {
    data: &'a [u8],
    is_little_endian: bool,
}

impl<'a> Tiff<'a> {
    fn new(exif: &'a [u8]) -> Option<Self> {
        let data = exif.strip_prefix(EXIF_PREFIX).unwrap_or(exif);
        let tiff = Self {
            data,
            is_little_endian: match data.get(..2)? {
                b"II" => true,
                b"MM" => false,
                _ => return None,
            },
        };
        (tiff.u16_at(2)? == TIFF_MAGIC).then_some(tiff)
    }

    fn u16_at(&self, at: usize) -> Option<u16> {
        let bytes: [u8; 2] = self.data.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.is_little_endian {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    }

    fn u32_at(&self, at: usize) -> Option<u32> {
        let bytes: [u8; 4] = self.data.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.is_little_endian {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    }

    fn offset_at(&self, at: usize) -> Option<usize> {
        usize::try_from(self.u32_at(at)?).ok()
    }

    /// The directory about the photo itself.
    fn first_directory(&self) -> Option<usize> {
        self.offset_at(4)
    }

    /// The directory about the thumbnail, which follows the one at `directory`.
    fn next_directory(&self, directory: usize) -> Option<usize> {
        let entries = usize::from(self.u16_at(directory)?) * ENTRY_LEN;
        self.offset_at(directory.checked_add(2)?.checked_add(entries)?)
            .filter(|&next| next != 0)
    }

    /// Type and value of a field that has a single number.
    fn number(&self, directory: usize, tag: u16) -> Option<(u16, u32)> {
        let count = usize::from(self.u16_at(directory)?);
        let first = directory.checked_add(2)?;
        let entry = (0..count)
            .map(|index| first + index * ENTRY_LEN)
            .take_while(|&at| at + ENTRY_LEN <= self.data.len())
            .find(|&at| self.u16_at(at) == Some(tag))?;
        if self.u32_at(entry + 4)? != 1 {
            return None;
        }
        let kind = self.u16_at(entry + 2)?;
        let value = match kind {
            TYPE_SHORT => u32::from(self.u16_at(entry + 8)?),
            TYPE_LONG => self.u32_at(entry + 8)?,
            _ => return None,
        };
        Some((kind, value))
    }
}

/// Extracts EXIF Orientation (IFD0 tag `0x0112`) from raw EXIF/TIFF bytes.
///
/// Handles both little-endian (`II`) and big-endian (`MM`) byte orders and an
/// optional leading `Exif\0\0` signature. Always returns a valid orientation
/// (`1..=8`), falling back to [`Orientation::IDENTITY`] on missing or malformed
/// input.
pub fn parse_exif_orientation(data: &[u8]) -> Orientation {
    let value = Tiff::new(data)
        .and_then(|tiff| tiff.number(tiff.first_directory()?, TAG_ORIENTATION))
        .filter(|&(kind, _)| kind == TYPE_SHORT)
        .and_then(|(_, value)| u8::try_from(value).ok());
    Orientation::from_exif(value.unwrap_or(0))
}

/// Where the thumbnail of an Exif block is, which is a JPEG file of its own.
pub(crate) fn exif_thumbnail(exif: &[u8]) -> Option<&[u8]> {
    let tiff = Tiff::new(exif)?;
    let directory = tiff.next_directory(tiff.first_directory()?)?;
    let number = |tag| usize::try_from(tiff.number(directory, tag)?.1).ok();
    let start = number(TAG_THUMBNAIL_OFFSET)?;
    let range: Range<usize> = start..start.checked_add(number(TAG_THUMBNAIL_LENGTH)?)?;
    tiff.data
        .get(range)
        .filter(|jpeg| jpeg.starts_with(&[0xFF, 0xD8]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_tiff(
        little_endian: bool,
        with_prefix: bool,
        tag: u16,
        field_type: u16,
        count: u32,
        val: u16,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        if with_prefix {
            buf.extend_from_slice(EXIF_PREFIX);
        }
        let push_u16 = |b: &mut Vec<u8>, v: u16| {
            if little_endian {
                b.extend_from_slice(&v.to_le_bytes());
            } else {
                b.extend_from_slice(&v.to_be_bytes());
            }
        };
        let push_u32 = |b: &mut Vec<u8>, v: u32| {
            if little_endian {
                b.extend_from_slice(&v.to_le_bytes());
            } else {
                b.extend_from_slice(&v.to_be_bytes());
            }
        };

        buf.extend_from_slice(if little_endian { b"II" } else { b"MM" });
        push_u16(&mut buf, TIFF_MAGIC);
        push_u32(&mut buf, 8); // IFD0 immediately after header
        push_u16(&mut buf, 2); // 2 entries

        // Dummy first entry (tag 0x0100) to ensure loop scanning works.
        push_u16(&mut buf, 0x0100);
        push_u16(&mut buf, TYPE_SHORT);
        push_u32(&mut buf, 1);
        push_u16(&mut buf, 64);
        push_u16(&mut buf, 0);

        // Target entry
        push_u16(&mut buf, tag);
        push_u16(&mut buf, field_type);
        push_u32(&mut buf, count);
        push_u16(&mut buf, val);
        push_u16(&mut buf, 0);
        buf
    }

    #[test]
    fn parses_little_and_big_endian_orientations() {
        for value in 1..=8 {
            let le_raw = build_tiff(true, false, TAG_ORIENTATION, TYPE_SHORT, 1, value);
            assert_eq!(parse_exif_orientation(&le_raw).as_u8(), value as u8);

            let le_prefixed = build_tiff(true, true, TAG_ORIENTATION, TYPE_SHORT, 1, value);
            assert_eq!(parse_exif_orientation(&le_prefixed).as_u8(), value as u8);

            let be_raw = build_tiff(false, false, TAG_ORIENTATION, TYPE_SHORT, 1, value);
            assert_eq!(parse_exif_orientation(&be_raw).as_u8(), value as u8);

            let be_prefixed = build_tiff(false, true, TAG_ORIENTATION, TYPE_SHORT, 1, value);
            assert_eq!(parse_exif_orientation(&be_prefixed).as_u8(), value as u8);
        }
    }

    #[test]
    fn rejects_adversarial_ifd_offsets_and_entry_counts() {
        // ifd0_off = 0 points back to TIFF header bytes ("II" = 0x4949 entries, none valid).
        let mut off_zero = build_tiff(true, false, TAG_ORIENTATION, TYPE_SHORT, 1, 6);
        off_zero[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse_exif_orientation(&off_zero), Orientation::IDENTITY);

        // ifd0_off = u32::MAX must not overflow or panic.
        let mut off_max = build_tiff(true, false, TAG_ORIENTATION, TYPE_SHORT, 1, 6);
        off_max[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_exif_orientation(&off_max), Orientation::IDENTITY);

        // entry_count = u16::MAX on a truncated buffer must exit cleanly.
        let mut count_max = build_tiff(true, false, TAG_ORIENTATION, TYPE_SHORT, 1, 6);
        count_max[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
        // Change first dummy entry so loop must scan past end of buffer.
        count_max[10..12].copy_from_slice(&0x0100u16.to_le_bytes());
        count_max[22..24].copy_from_slice(&0x0101u16.to_le_bytes());
        assert_eq!(parse_exif_orientation(&count_max), Orientation::IDENTITY);
    }

    #[test]
    fn rejects_invalid_and_truncated_inputs_without_panicking() {
        let valid = build_tiff(false, true, TAG_ORIENTATION, TYPE_SHORT, 1, 6);
        for prefix_len in 0..valid.len() {
            let _ = parse_exif_orientation(&valid[..prefix_len]);
        }

        // Clamps out-of-range orientation values.
        assert_eq!(
            parse_exif_orientation(&build_tiff(true, false, TAG_ORIENTATION, TYPE_SHORT, 1, 0)),
            Orientation::IDENTITY
        );
        assert_eq!(
            parse_exif_orientation(&build_tiff(true, false, TAG_ORIENTATION, TYPE_SHORT, 1, 9)),
            Orientation::IDENTITY
        );
        assert_eq!(
            parse_exif_orientation(&build_tiff(
                true,
                false,
                TAG_ORIENTATION,
                TYPE_SHORT,
                1,
                300
            )),
            Orientation::IDENTITY
        );

        // Wrong tag / wrong type / wrong count / corrupt magic / garbage.
        assert_eq!(
            parse_exif_orientation(&build_tiff(true, false, 0x0113, TYPE_SHORT, 1, 6)),
            Orientation::IDENTITY
        );
        assert_eq!(
            parse_exif_orientation(&build_tiff(true, false, TAG_ORIENTATION, 4, 1, 6)),
            Orientation::IDENTITY
        );
        assert_eq!(
            parse_exif_orientation(&build_tiff(true, false, TAG_ORIENTATION, TYPE_SHORT, 2, 6)),
            Orientation::IDENTITY
        );
        let mut bad_magic = build_tiff(true, false, TAG_ORIENTATION, TYPE_SHORT, 1, 6);
        bad_magic[2] = 0x99;
        assert_eq!(parse_exif_orientation(&bad_magic), Orientation::IDENTITY);
        assert_eq!(parse_exif_orientation(b"garbage"), Orientation::IDENTITY);
        assert_eq!(parse_exif_orientation(&[]), Orientation::IDENTITY);
    }
}
