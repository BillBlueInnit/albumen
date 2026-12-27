//! Minimal panic-free TIFF/EXIF IFD0 Orientation (`0x0112`) parser.
//!
//! Used until full metadata parsing lands in `albumen-metadata` (M2).

use albumen_model::Orientation;

const EXIF_PREFIX: &[u8] = b"Exif\0\0";
const TIFF_MAGIC: u16 = 42;
const TAG_ORIENTATION: u16 = 0x0112;
const TYPE_SHORT: u16 = 3;

/// Extracts EXIF Orientation (IFD0 tag `0x0112`) from raw EXIF/TIFF bytes.
///
/// Handles both little-endian (`II`) and big-endian (`MM`) byte orders and an
/// optional leading `Exif\0\0` signature. Always returns a valid orientation
/// (`1..=8`), falling back to [`Orientation::IDENTITY`] on missing or malformed
/// input.
pub fn parse_exif_orientation(data: &[u8]) -> Orientation {
    let tiff = data.strip_prefix(EXIF_PREFIX).unwrap_or(data);
    let Some(header) = tiff.get(..8) else {
        return Orientation::IDENTITY;
    };

    let little_endian = match (header[0], header[1]) {
        (b'I', b'I') => true,
        (b'M', b'M') => false,
        _ => return Orientation::IDENTITY,
    };

    if read_u16(tiff, 2, little_endian) != Some(TIFF_MAGIC) {
        return Orientation::IDENTITY;
    }
    let Some(ifd0_off_u32) = read_u32(tiff, 4, little_endian) else {
        return Orientation::IDENTITY;
    };
    let Ok(ifd0_off) = usize::try_from(ifd0_off_u32) else {
        return Orientation::IDENTITY;
    };
    let Some(entry_count) = read_u16(tiff, ifd0_off, little_endian) else {
        return Orientation::IDENTITY;
    };
    let Some(entries_start) = ifd0_off.checked_add(2) else {
        return Orientation::IDENTITY;
    };

    for idx in 0..usize::from(entry_count) {
        let Some(entry_off) = idx
            .checked_mul(12)
            .and_then(|delta| entries_start.checked_add(delta))
        else {
            return Orientation::IDENTITY;
        };
        if entry_off.checked_add(12).is_none_or(|end| end > tiff.len()) {
            return Orientation::IDENTITY;
        }
        let Some(tag) = read_u16(tiff, entry_off, little_endian) else {
            return Orientation::IDENTITY;
        };
        if tag != TAG_ORIENTATION {
            continue;
        }
        let Some(field_type) = read_u16(tiff, entry_off + 2, little_endian) else {
            return Orientation::IDENTITY;
        };
        let Some(count) = read_u32(tiff, entry_off + 4, little_endian) else {
            return Orientation::IDENTITY;
        };
        if field_type != TYPE_SHORT || count != 1 {
            return Orientation::IDENTITY;
        }
        let Some(value) = read_u16(tiff, entry_off + 8, little_endian) else {
            return Orientation::IDENTITY;
        };
        return Orientation::from_exif(u8::try_from(value).unwrap_or(0));
    }

    Orientation::IDENTITY
}

fn read_u16(data: &[u8], offset: usize, little_endian: bool) -> Option<u16> {
    let bytes: [u8; 2] = data.get(offset..offset.checked_add(2)?)?.try_into().ok()?;
    Some(if little_endian {
        u16::from_le_bytes(bytes)
    } else {
        u16::from_be_bytes(bytes)
    })
}

fn read_u32(data: &[u8], offset: usize, little_endian: bool) -> Option<u32> {
    let bytes: [u8; 4] = data.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(if little_endian {
        u32::from_le_bytes(bytes)
    } else {
        u32::from_be_bytes(bytes)
    })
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
