//! The identifier that ties a photo from an iPhone to the movie of its Live Photo.
#![forbid(unsafe_code)]

use albumen_model::LiveId;

/// Name, a zero and the version of the format, before the byte order.
const SIGNATURE: &[u8] = b"Apple iOS\0";
const BYTE_ORDER_AT: usize = 12;
const ENTRIES_AT: usize = 14;
const ENTRY_LEN: usize = 12;
const CONTENT_IDENTIFIER: u16 = 0x0011;
const ASCII: u16 = 2;

/// Reads the identifier from a `MakerNote`, which is a small TIFF directory of its own.
/// Offsets in it count from the beginning of the note.
pub(crate) fn live_id(note: &[u8]) -> Option<LiveId> {
    if !note.starts_with(SIGNATURE) {
        return None;
    }
    let little = match note.get(BYTE_ORDER_AT..ENTRIES_AT)? {
        b"MM" => false,
        b"II" => true,
        _ => return None,
    };
    let u16_at = |at: usize| {
        let bytes = note.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    };
    let u32_at = |at: usize| {
        let bytes = note.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    };
    let count = usize::from(u16_at(ENTRIES_AT)?);
    let entry = (0..count)
        .map(|index| ENTRIES_AT + 2 + index * ENTRY_LEN)
        .take_while(|&at| at < note.len())
        .find(|&at| u16_at(at) == Some(CONTENT_IDENTIFIER))?;
    let len = usize::try_from(u32_at(entry + 4)?).ok()?;
    if u16_at(entry + 2)? != ASCII || len > 64 {
        return None;
    }
    let start = usize::try_from(u32_at(entry + 8)?).ok()?;
    LiveId::parse(note.get(start..start.checked_add(len)?)?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const UUID: &str = "4A1F0E6C-93B2-4C5D-8E7F-0123456789AB";

    /// A note with one unrelated entry before the identifier.
    pub(crate) fn note(uuid: &str, little: bool) -> Vec<u8> {
        let u16 = |value: u16| {
            if little {
                value.to_le_bytes()
            } else {
                value.to_be_bytes()
            }
        };
        let u32 = |value: u32| {
            if little {
                value.to_le_bytes()
            } else {
                value.to_be_bytes()
            }
        };
        let mut note = SIGNATURE.to_vec();
        note.extend([0, 1]);
        note.extend(if little { b"II" } else { b"MM" });
        note.extend(u16(2));
        for (tag, kind, count, value) in [
            (1u16, 9u16, 1u32, 14u32),
            (CONTENT_IDENTIFIER, ASCII, uuid.len() as u32 + 1, 44),
        ] {
            note.extend(u16(tag));
            note.extend(u16(kind));
            note.extend(u32(count));
            note.extend(u32(value));
        }
        note.extend(u32(0));
        assert_eq!(note.len(), 44);
        note.extend(uuid.as_bytes());
        note.push(0);
        note
    }

    #[test]
    fn reads_the_identifier_in_both_byte_orders() {
        let expected = LiveId::parse(UUID.as_bytes());
        assert!(expected.is_some());
        for little in [false, true] {
            assert_eq!(live_id(&note(UUID, little)), expected);
        }
    }

    #[test]
    fn damaged_notes_have_no_identifier() {
        let good = note(UUID, false);
        for len in 0..good.len() - 1 {
            assert_eq!(live_id(&good[..len]), None, "cut to {len}");
        }
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 0xFF;
            // Whatever is damaged, reading it neither panics nor leaves the note.
            let _ = live_id(&bad);
        }
        assert_eq!(live_id(&note(&"0".repeat(36), false)), None);
        assert_eq!(live_id(&note("not-a-uuid", false)), None);
        assert_eq!(live_id(b"Nikon\0\x02\x10\0\0MM\0*"), None);
    }
}
