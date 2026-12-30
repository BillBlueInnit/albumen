//! The thumbnail that cameras store at the beginning of a JPEG file. Reading it takes a
//! hundredth of the time that the photo itself takes.

use albumen_model::Orientation;

use crate::orient::exif_thumbnail;
use crate::{DecodeRequest, DecodedImage, Decoder, JpegDecoder, parse_exif_orientation};
use albumen_model::ImageFormat;

/// How much of a file is enough. Exif, color profile and previews come before the photo.
pub const EMBEDDED_HEAD_BYTES: usize = 256 * 1024;
/// Thumbnails have 160 x 120 pixels, on some cameras a few times that.
const MAX_PIXELS: u64 = 4_000_000;
/// Proportions that differ by less are the same, but for rounding.
const SAME_SHAPE: f64 = 0.02;

/// Decodes the embedded thumbnail from the first [`EMBEDDED_HEAD_BYTES`] of a JPEG file.
///
/// The result has the proportions, the orientation and the `source_size` of the photo. Many
/// cameras fill up a thumbnail of 4:3 with black bars, which are cut off.
pub fn decode_embedded_thumbnail(head: &[u8]) -> Option<DecodedImage> {
    let (exif, source_size) = read_segments(head)?;
    let thumbnail = exif_thumbnail(exif)?;
    let request = DecodeRequest::from_bytes(thumbnail.to_vec(), ImageFormat::Jpeg, MAX_PIXELS);
    let image = without_bars(JpegDecoder.decode(&request).ok()?, source_size)?;
    Some(DecodedImage {
        source_size,
        orientation: parse_exif_orientation(exif),
        ..image
    })
}

/// The Exif block and the size of the photo.
fn read_segments(head: &[u8]) -> Option<(&[u8], (u32, u32))> {
    let mut exif = None;
    let mut rest = head.strip_prefix(&[0xFF, 0xD8])?;
    loop {
        while let [0xFF, 0xFF, ..] = rest {
            rest = &rest[1..];
        }
        let [0xFF, marker, high, low, ..] = *rest else {
            return None;
        };
        let len = usize::from(u16::from_be_bytes([high, low]));
        let segment = rest.get(4..len.checked_add(2)?)?;
        match marker {
            0xE1 if segment.starts_with(b"Exif\0\0") => exif = exif.or(Some(segment)),
            // Every kind of frame except for the three tables in the same range.
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                let side = |at: usize| {
                    let bytes = segment.get(at..at + 2)?.try_into().ok()?;
                    Some(u32::from(u16::from_be_bytes(bytes))).filter(|&side| side > 0)
                };
                return Some((exif?, (side(3)?, side(1)?)));
            }
            0xDA => return None,
            _ => {}
        }
        rest = &rest[len + 2..];
    }
}

fn without_bars(image: DecodedImage, (width, height): (u32, u32)) -> Option<DecodedImage> {
    let wanted = f64::from(width) / f64::from(height);
    let shape = f64::from(image.width) / f64::from(image.height);
    if (shape / wanted - 1.0).abs() < SAME_SHAPE {
        return Some(image);
    }
    // Rounded down, because a bar may reach into the row next to it.
    let (kept_width, kept_height) = if shape > wanted {
        (f64::from(image.height) * wanted, f64::from(image.height))
    } else {
        (f64::from(image.width), f64::from(image.width) / wanted)
    };
    let (kept_width, kept_height) = (kept_width as u32, kept_height as u32);
    if kept_width == 0 || kept_height == 0 {
        return None;
    }
    let left = ((image.width - kept_width) / 2) as usize * 4;
    let top = ((image.height - kept_height) / 2) as usize;
    let stride = image.width as usize * 4;
    let rows = image.rgba.chunks_exact(stride).skip(top);
    let rgba = rows
        .take(kept_height as usize)
        .flat_map(|row| &row[left..left + kept_width as usize * 4])
        .copied()
        .collect();
    Some(DecodedImage {
        width: kept_width,
        height: kept_height,
        orientation: Orientation::IDENTITY,
        rgba,
        ..image
    })
}

/// Declared JPEG gain map format. This identifies metadata, not display
/// capability or a validated auxiliary bitstream. SDR uses the base JPEG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GainMap {
    UltraHdr,
    Iso21496,
}

/// Read only framed APP segments in the primary JPEG header. An XMP string
/// in an Exif preview, comment or appended video must not tag the main photo.
pub fn jpeg_gain_map(head: &[u8]) -> Option<GainMap> {
    let mut rest = head.strip_prefix(&[0xff, 0xd8])?;
    let mut declared = None;
    while let [0xff, marker, hi, lo, ..] = *rest {
        if marker == 0xff {
            rest = &rest[1..];
            continue;
        }
        if marker == 0xda {
            return declared;
        }
        let end = usize::from(u16::from_be_bytes([hi, lo])) + 2;
        let payload = rest.get(4..end)?;
        rest = &rest[end..];
        if marker == 0xe2
            && payload
                .strip_prefix(b"urn:iso:std:iso:ts:21496:-1\0")
                .is_some_and(|version| version.starts_with(&[0, 0, 0, 0]))
        {
            return Some(GainMap::Iso21496);
        }
        if marker == 0xe1
            && let Some(packet) = payload.strip_prefix(b"http://ns.adobe.com/xap/1.0/\0")
            && let Ok(xmp) = std::str::from_utf8(packet)
            && xmp.contains("http://ns.adobe.com/hdr-gain-map/1.0/")
            && (xmp.contains("hdrgm:Version=\"1.0\"") || xmp.contains("hdrgm:Version='1.0'"))
            && (xmp.contains(":Semantic=\"GainMap\"") || xmp.contains(":Semantic='GainMap'"))
        {
            declared = Some(GainMap::UltraHdr);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_map_identification_does_not_change_sdr_pixels() {
        let base = crate::jpeg::tests::TINY_JPEG_1X1;
        let decode = |bytes: &[u8]| {
            JpegDecoder
                .decode(&DecodeRequest::from_bytes(
                    bytes.to_vec(),
                    ImageFormat::Jpeg,
                    1,
                ))
                .unwrap()
                .rgba
        };
        let xmp = b"http://ns.adobe.com/xap/1.0/\0<rdf:Description xmlns:hdrgm='http://ns.adobe.com/hdr-gain-map/1.0/' hdrgm:Version='1.0'><Item Item:Semantic='GainMap'/></rdf:Description>";
        let iso = b"urn:iso:std:iso:ts:21496:-1\0\0\0\0\0";
        for (tag, data, expected) in [
            (0xe1, &xmp[..], Some(GainMap::UltraHdr)),
            (0xe2, &iso[..], Some(GainMap::Iso21496)),
            (0xfe, &xmp[..], None),
        ] {
            let mut jpeg = base[..2].to_vec();
            jpeg.extend(segment(tag, data));
            jpeg.extend(&base[2..]);
            jpeg.extend(base);
            assert_eq!(jpeg_gain_map(&jpeg), expected);
            assert_eq!(decode(&jpeg), decode(base));
            assert_eq!(jpeg_gain_map(&jpeg[..9]), None);
        }
        assert_eq!(jpeg_gain_map(&[base, &segment(0xe1, xmp)].concat()), None);
    }

    const SHORT: u16 = 3;
    const LONG: u16 = 4;

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        let len = (body.len() as u16 + 2).to_be_bytes();
        [&[0xFF, marker], &len[..], body].concat()
    }

    /// A photo of which only the header exists, with a thumbnail and an orientation.
    fn photo(size: (u16, u16), thumbnail: &[u8]) -> Vec<u8> {
        let entry = |tag: u16, kind: u16, value: u32| {
            let value = if kind == SHORT { value << 16 } else { value };
            let head = [tag.to_be_bytes(), kind.to_be_bytes()].concat();
            [
                head,
                1u32.to_be_bytes().to_vec(),
                value.to_be_bytes().to_vec(),
            ]
            .concat()
        };
        let exif = [
            b"Exif\0\0MM\0*\0\0\0\x08".to_vec(),
            vec![0, 1],
            entry(0x0112, SHORT, 6),
            26u32.to_be_bytes().to_vec(),
            vec![0, 2],
            entry(0x0201, LONG, 56),
            entry(0x0202, LONG, thumbnail.len() as u32),
            vec![0; 4],
            thumbnail.to_vec(),
        ]
        .concat();
        let (width, height) = (size.0.to_be_bytes(), size.1.to_be_bytes());
        let frame = [&[8], &height[..], &width, &[1, 1, 0x11, 0]].concat();
        [
            vec![0xFF, 0xD8],
            segment(0xE0, b"JFIF\0"),
            segment(0xE1, &exif),
            segment(0xE2, &[0; 300]),
            segment(0xC2, &frame),
        ]
        .concat()
    }

    fn image(width: u32, height: u32, color: impl Fn(u32, u32) -> u8) -> DecodedImage {
        let pixels = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
        DecodedImage {
            width,
            height,
            source_size: (width, height),
            rgba: pixels.flat_map(|(x, y)| [color(x, y), 0, 0, 255]).collect(),
            orientation: Orientation::IDENTITY,
            icc_profile: None,
            color_hint: albumen_model::ColorSpaceHint::Unknown,
        }
    }

    #[test]
    fn finds_the_thumbnail_without_the_photo() {
        // 1 x 1 pixel, as good as any other JPEG file.
        let thumbnail = crate::jpeg::tests::TINY_JPEG_1X1;
        let head = photo((4000, 4000), thumbnail);
        let found = decode_embedded_thumbnail(&head).expect("thumbnail");
        assert_eq!((found.width, found.height), (1, 1));
        assert_eq!(found.source_size, (4000, 4000));
        assert_eq!(found.orientation.as_u8(), 6);
        for len in 0..head.len() {
            assert!(decode_embedded_thumbnail(&head[..len]).is_none(), "{len}");
        }
        for at in 0..head.len() {
            let mut damaged = head.clone();
            damaged[at] ^= 0xFF;
            let _ = decode_embedded_thumbnail(&damaged);
        }
        assert!(
            decode_embedded_thumbnail(thumbnail).is_none(),
            "has no Exif"
        );
    }

    #[test]
    fn black_bars_are_cut_off() {
        // A photo of 3:2 in a thumbnail of 4:3.
        let bars = image(160, 120, |_, y| if (7..113).contains(&y) { 200 } else { 0 });
        let cut = without_bars(bars, (6000, 4000)).expect("cut");
        assert_eq!((cut.width, cut.height), (160, 106));
        assert_eq!(cut.rgba.len(), 160 * 106 * 4);
        assert!(cut.rgba.chunks(4).all(|pixel| pixel[0] == 200));
        // The same upright.
        let bars = image(
            160,
            120,
            |x, _| if (40..120).contains(&x) { 200 } else { 0 },
        );
        let cut = without_bars(bars, (4000, 6000)).expect("cut");
        assert_eq!((cut.width, cut.height), (80, 120));
        assert!(cut.rgba.chunks(4).all(|pixel| pixel[0] == 200));
        // The right shape stays, even if it was rounded.
        let same = without_bars(image(160, 121, |_, _| 9), (4032, 3024)).expect("same");
        assert_eq!((same.width, same.height), (160, 121));
    }
}
