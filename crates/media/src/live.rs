//! What belongs together in a Live Photo or Motion Photo (ADR 0013). Reads the structure of
//! the files only. No codec is involved, and everything in a file may be wrong.
#![forbid(unsafe_code)]

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::ops::Range;

use albumen_model::{ByteRange, ImageFormat, LiveId};

/// More boxes than any level of a real file has.
const MAX_BOXES: usize = 1024;
/// The names of all metadata in a movie. Phones need a few hundred bytes.
const MAX_KEYS: u64 = 64 * 1024;
const CONTENT_IDENTIFIER: &[u8] = b"com.apple.quicktime.content.identifier";
/// Boxes at the top level of a movie. Anything else means that it has ended.
const MOVIE_BOXES: [&[u8; 4]; 13] = [
    b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"uuid", b"udta", b"meta", b"moof",
    b"mfra", b"sidx", b"styp",
];

struct Atom {
    kind: [u8; 4],
    body: Range<u64>,
}

pub(crate) fn length(file: &mut impl Seek) -> Option<u64> {
    file.seek(SeekFrom::End(0)).ok()
}

/// Reads the first `N` bytes of `range`, if it has that many.
pub(crate) fn read<const N: usize>(
    file: &mut (impl Read + Seek),
    range: &Range<u64>,
) -> Option<[u8; N]> {
    let mut data = [0; N];
    if range.end.checked_sub(range.start)? < N as u64 {
        return None;
    }
    file.seek(SeekFrom::Start(range.start)).ok()?;
    file.read_exact(&mut data).ok()?;
    Some(data)
}

/// The box at the beginning of `within`. Never one that reaches beyond its parent.
fn atom_at(file: &mut (impl Read + Seek), within: &Range<u64>) -> Option<Atom> {
    let header: [u8; 8] = read(file, within)?;
    let mut body = within.start + 8;
    let end = match u32::from_be_bytes(header[..4].try_into().ok()?) {
        0 => within.end,
        1 => {
            let size: [u8; 8] = read(file, &(body..within.end))?;
            body += 8;
            within.start.checked_add(u64::from_be_bytes(size))?
        }
        size => within.start.checked_add(u64::from(size))?,
    };
    (body <= end && end <= within.end).then_some(Atom {
        kind: header[4..].try_into().ok()?,
        body: body..end,
    })
}

/// Contents of the first box of a kind. Skips the others without reading them.
pub(crate) fn find(
    file: &mut (impl Read + Seek),
    mut within: Range<u64>,
    kind: &[u8; 4],
) -> Option<Range<u64>> {
    for _ in 0..MAX_BOXES {
        let found = atom_at(file, &within)?;
        if found.kind == *kind {
            return Some(found.body);
        }
        within.start = found.body.end;
    }
    None
}

/// How long a movie is, as its header says.
pub fn movie_length_ms(file: &mut (impl Read + Seek)) -> Option<i64> {
    let end = length(file)?;
    let movie = find(file, 0..end, b"moov")?;
    let header = find(file, movie, b"mvhd")?;
    // Newer headers store times in eight bytes instead of four.
    let is_long = read::<1>(file, &header)? == [1];
    let at = header.start + if is_long { 20 } else { 12 };
    let units: [u8; 4] = read(file, &(at..header.end))?;
    let rest = at + 4..header.end;
    let length = if is_long {
        u64::from_be_bytes(read(file, &rest)?)
    } else {
        u32::from_be_bytes(read(file, &rest)?).into()
    };
    let units = u64::from(u32::from_be_bytes(units));
    i64::try_from(length.checked_mul(1000)?.checked_div(units)?).ok()
}

/// Four letters for how the pictures of a movie are compressed, such as `avc1`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn codec(file: &mut (impl Read + Seek)) -> Option<String> {
    let end = length(file)?;
    let mut tracks = find(file, 0..end, b"moov")?;
    for _ in 0..MAX_BOXES {
        let track = atom_at(file, &tracks)?;
        tracks.start = track.body.end;
        if track.kind != *b"trak" {
            continue;
        }
        let media = find(file, track.body, b"mdia")?;
        let info = find(file, media, b"minf")?;
        if find(file, info.clone(), b"vmhd").is_none() {
            continue;
        }
        let table = find(file, info, b"stbl")?;
        let entries = find(file, table, b"stsd")?;
        // Version, flags, number of entries, then the size and the name of the first one.
        let head: [u8; 16] = read(file, &entries)?;
        let name = head[12..].iter().all(u8::is_ascii_graphic);
        return name.then(|| String::from_utf8_lossy(&head[12..]).into_owned());
    }
    None
}

/// The identifier that a movie from an iPhone shares with its photo.
pub fn movie_identifier(file: &mut (impl Read + Seek)) -> Option<LiveId> {
    let end = length(file)?;
    let movie = find(file, 0..end, b"moov")?;
    let mut meta = find(file, movie.clone(), b"meta").or_else(|| {
        let user_data = find(file, movie, b"udta")?;
        find(file, user_data, b"meta")
    })?;
    // QuickTime starts with the first box, the ISO variant with a version.
    let start: [u8; 8] = read(file, &meta)?;
    if &start[4..] != b"hdlr" {
        meta.start += 4;
    }
    let keys = find(file, meta.clone(), b"keys")?;
    let position = key_position(file, keys)?;
    // The boxes in this list are numbered instead of named.
    let list = find(file, meta, b"ilst")?;
    let item = find(file, list, &position.to_be_bytes())?;
    let mut value = find(file, item, b"data")?;
    // Type and language come first.
    value.start = value.start.checked_add(8)?;
    let text: [u8; 36] = read(file, &value)?;
    LiveId::parse(&text)
}

/// Which of the keys, counted from 1, is the identifier.
fn key_position(file: &mut (impl Read + Seek), keys: Range<u64>) -> Option<u32> {
    let len = keys.end - keys.start;
    if len > MAX_KEYS {
        return None;
    }
    let mut data = Vec::with_capacity(len as usize);
    file.seek(SeekFrom::Start(keys.start)).ok()?;
    file.take(len).read_to_end(&mut data).ok()?;
    let mut rest = data.get(8..)?;
    for position in 1.. {
        let size = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
        let entry = rest.get(8..usize::try_from(size).ok()?)?;
        if entry == CONTENT_IDENTIFIER {
            return Some(position);
        }
        rest = &rest[8 + entry.len()..];
    }
    None
}

/// Finds the movie inside of a Motion Photo from Google, Samsung and others.
///
/// The position that the metadata states is wrong in many files that were edited or
/// uploaded once. The movie itself is not hard to recognize, so the metadata only decides
/// whether it is worth looking for one.
pub fn embedded_clip(bytes: &[u8], format: ImageFormat, xmp: Option<&[u8]>) -> Option<ByteRange> {
    let end = bytes.len() as u64;
    let clip = match format {
        ImageFormat::Heif => find(&mut Cursor::new(bytes), 0..end, b"mpvd")
            .and_then(|body| clip_at(bytes, usize::try_from(body.start).ok()?))?,
        ImageFormat::Jpeg => {
            let is_announced = xmp
                .is_some_and(|xmp| contains(xmp, b"MotionPhoto") || contains(xmp, b"MicroVideo"));
            // Older phones from Samsung only add a directory of their own at the end.
            if !is_announced && !bytes.ends_with(b"SEFT") {
                return None;
            }
            (4..bytes.len())
                .filter(|&at| bytes[at] == b'f' && bytes[at..].starts_with(b"ftyp"))
                .find_map(|at| clip_at(bytes, at - 4))?
        }
        _ => return None,
    };
    Some(clip)
}

fn contains(text: &[u8], word: &[u8]) -> bool {
    text.windows(word.len()).any(|part| part == word)
}

/// The movie that starts at `start`, without what may follow it.
fn clip_at(bytes: &[u8], start: usize) -> Option<ByteRange> {
    let start = start as u64;
    let mut within = start..bytes.len() as u64;
    let mut file = Cursor::new(bytes);
    let (mut has_index, mut has_data) = (false, false);
    for position in 0..MAX_BOXES {
        let Some(found) = atom_at(&mut file, &within) else {
            break;
        };
        if !MOVIE_BOXES.contains(&&found.kind) || (position == 0) != (&found.kind == b"ftyp") {
            break;
        }
        has_index |= &found.kind == b"moov";
        has_data |= &found.kind == b"mdat";
        within.start = found.body.end;
    }
    (has_index && has_data).then_some(ByteRange {
        offset: start,
        len: within.start - start,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "4A1F0E6C-93B2-4C5D-8E7F-0123456789AB";

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32 + 8).to_be_bytes().to_vec();
        out.extend(kind);
        out.extend(body);
        out
    }

    fn movie(uuid: &str, is_iso: bool, in_user_data: bool) -> Vec<u8> {
        let mut keys = [0u8, 0, 0, 0, 0, 0, 0, 2].to_vec();
        keys.extend(boxed(b"mdta", b"com.apple.quicktime.make"));
        keys.extend(boxed(b"mdta", CONTENT_IDENTIFIER));
        let value = |text: &str| {
            let data = [&[0u8, 0, 0, 1, 0, 0, 0, 0], text.as_bytes()].concat();
            boxed(b"data", &data)
        };
        let list = [
            boxed(&1u32.to_be_bytes(), &value("Apple")),
            boxed(&2u32.to_be_bytes(), &value(uuid)),
        ]
        .concat();
        let mut meta = if is_iso { vec![0; 4] } else { Vec::new() };
        meta.extend(boxed(b"hdlr", &[0; 24]));
        meta.extend(boxed(b"keys", &keys));
        meta.extend(boxed(b"ilst", &list));
        let mut inner = boxed(b"mvhd", &[0; 100]);
        let meta = boxed(b"meta", &meta);
        inner.extend(if in_user_data {
            boxed(b"udta", &meta)
        } else {
            meta
        });
        [
            boxed(b"ftyp", b"qt  \0\0\0\0qt  "),
            boxed(b"mdat", &[7; 300]),
            boxed(b"moov", &inner),
        ]
        .concat()
    }

    #[test]
    fn finds_the_identifier_of_a_movie() {
        let expected = LiveId::parse(UUID.as_bytes());
        assert!(expected.is_some());
        for (is_iso, in_user_data) in [(false, false), (true, false), (true, true)] {
            let movie = movie(UUID, is_iso, in_user_data);
            assert_eq!(movie_identifier(&mut Cursor::new(&movie)), expected);
        }
        let other = movie("no identifier, but of the same size.", false, false);
        assert_eq!(movie_identifier(&mut Cursor::new(&other)), None);
    }

    #[test]
    fn damaged_movies_are_read_within_their_bounds() {
        let good = movie(UUID, false, false);
        for len in 0..good.len() {
            let _ = movie_identifier(&mut Cursor::new(&good[..len]));
        }
        for at in 0..good.len() {
            for value in [0, 1, 0x7F, 0xFF] {
                let mut bad = good.clone();
                bad[at] = value;
                let _ = movie_identifier(&mut Cursor::new(&bad));
                let _ = clip_at(&bad, 0);
            }
        }
        // A size of 64 bits that wraps around must not lead backwards.
        let mut huge = b"\0\0\0\x01moov".to_vec();
        huge.extend(u64::MAX.to_be_bytes());
        assert_eq!(movie_identifier(&mut Cursor::new(&huge)), None);
        assert_eq!(movie_identifier(&mut Cursor::new(b"")), None);
    }

    #[test]
    fn finds_the_movie_inside_of_a_photo() {
        let clip = movie(UUID, false, false);
        // `ftyp` also occurs in the picture, but no movie starts there.
        let photo = b"\xFF\xD8....ftyp....\xFF\xD9".to_vec();
        let xmp: &[u8] = br#"<rdf:Description GCamera:MotionPhoto="1"/>"#;
        let expected = Some(ByteRange {
            offset: photo.len() as u64,
            len: clip.len() as u64,
        });
        let jpeg = [photo.as_slice(), &clip].concat();
        let find = |bytes: &[u8], xmp| embedded_clip(bytes, ImageFormat::Jpeg, xmp);
        assert_eq!(find(&jpeg, Some(xmp)), expected);
        assert_eq!(find(&jpeg, Some(b"GCamera:MicroVideoOffset")), expected);
        assert_eq!(find(&jpeg, None), None, "nothing announces a movie");
        assert_eq!(find(&photo, Some(xmp)), None, "the movie was removed");
        let half = &jpeg[..jpeg.len() - 40];
        assert_eq!(find(half, Some(xmp)), None, "the movie was cut off");

        // Samsung puts a directory behind the movie, which does not belong to it.
        let samsung = [jpeg.as_slice(), b"\0\0\x30\x0ASEFH....SEFT"].concat();
        assert_eq!(find(&samsung, None), expected);

        let heic = [boxed(b"ftyp", b"heic\0\0\0\0"), boxed(b"meta", &[0; 40])].concat();
        let with_clip = [heic.as_slice(), &boxed(b"mpvd", &clip)].concat();
        assert_eq!(
            embedded_clip(&with_clip, ImageFormat::Heif, None),
            Some(ByteRange {
                offset: heic.len() as u64 + 8,
                len: clip.len() as u64,
            })
        );
        assert_eq!(embedded_clip(&heic, ImageFormat::Heif, None), None);
        assert_eq!(embedded_clip(&clip, ImageFormat::Png, Some(xmp)), None);
    }
}
