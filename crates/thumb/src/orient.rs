//! Lossless pixel-level EXIF orientation transforms (`1..=8`) for RGBA8 buffers.

use albumen_model::Orientation;

use crate::{ThumbError, checked_rgba_len};

/// Applies EXIF `orientation` (`1..=8`) to an owned RGBA8 buffer, returning the
/// original `Vec<u8>` without allocation when `orientation` is [`Orientation::IDENTITY`].
pub fn apply_orientation_rgba_owned(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    orientation: Orientation,
) -> Result<(u32, u32, Vec<u8>), ThumbError> {
    let expected = checked_rgba_len(width, height)?;
    if rgba.len() != expected {
        return Err(ThumbError::BufferSizeMismatch {
            width,
            height,
            expected,
            actual: rgba.len(),
        });
    }

    let orient = Orientation::from_exif(orientation.as_u8()).as_u8();
    if orient == 1 {
        return Ok((width, height, rgba));
    }

    Ok(rotate_rgba_inner(width, height, &rgba, expected, orient))
}

/// Applies EXIF `orientation` (`1..=8`) to a tightly packed RGBA8 image,
/// returning `(new_width, new_height, pixels)`.
///
/// Mapping follows TIFF 6.0 / EXIF 2.3:
/// - `1`: Identity
/// - `2`: Flip horizontal
/// - `3`: Rotate 180°
/// - `4`: Flip vertical
/// - `5`: Transpose (flip across main diagonal `\`)
/// - `6`: Rotate 90° clockwise
/// - `7`: Transverse (flip across anti-diagonal `/`)
/// - `8`: Rotate 270° clockwise (90° counter-clockwise)
pub fn apply_orientation_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    orientation: Orientation,
) -> Result<(u32, u32, Vec<u8>), ThumbError> {
    let expected = checked_rgba_len(width, height)?;
    if rgba.len() != expected {
        return Err(ThumbError::BufferSizeMismatch {
            width,
            height,
            expected,
            actual: rgba.len(),
        });
    }

    let orient = Orientation::from_exif(orientation.as_u8()).as_u8();
    if orient == 1 {
        return Ok((width, height, rgba.to_vec()));
    }

    Ok(rotate_rgba_inner(width, height, rgba, expected, orient))
}

fn rotate_rgba_inner(
    width: u32,
    height: u32,
    rgba: &[u8],
    expected: usize,
    orient: u8,
) -> (u32, u32, Vec<u8>) {
    let w = width as usize;
    let h = height as usize;
    let (new_w, new_h) = if Orientation(orient).swaps_axes() {
        (height, width)
    } else {
        (width, height)
    };
    let dst_w = new_w as usize;
    let mut out = vec![0u8; expected];

    for y in 0..h {
        let src_row_off = y * w;
        for x in 0..w {
            let (dx, dy) = match orient {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (h - 1 - y, x),
                7 => (h - 1 - y, w - 1 - x),
                8 => (y, w - 1 - x),
                _ => (x, y),
            };
            let src_idx = (src_row_off + x) * 4;
            let dst_idx = (dy * dst_w + dx) * 4;
            out[dst_idx..dst_idx + 4].copy_from_slice(&rgba[src_idx..src_idx + 4]);
        }
    }

    (new_w, new_h, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(r: u8) -> [u8; 4] {
        [r, r.wrapping_add(10), r.wrapping_add(20), 255]
    }

    fn make_3x2() -> Vec<u8> {
        // Row 0: [1, 2, 3]
        // Row 1: [4, 5, 6]
        [1u8, 2, 3, 4, 5, 6].into_iter().flat_map(px).collect()
    }

    fn red_channel(rgba: &[u8]) -> Vec<u8> {
        rgba.as_chunks::<4>().0.iter().map(|p| p[0]).collect()
    }

    #[test]
    fn all_eight_exif_orientations_match_spec() {
        let src = make_3x2();

        let cases: &[(u8, u32, u32, &[u8])] = &[
            (1, 3, 2, &[1, 2, 3, 4, 5, 6]),
            (2, 3, 2, &[3, 2, 1, 6, 5, 4]),
            (3, 3, 2, &[6, 5, 4, 3, 2, 1]),
            (4, 3, 2, &[4, 5, 6, 1, 2, 3]),
            (5, 2, 3, &[1, 4, 2, 5, 3, 6]),
            (6, 2, 3, &[4, 1, 5, 2, 6, 3]),
            (7, 2, 3, &[6, 3, 5, 2, 4, 1]),
            (8, 2, 3, &[3, 6, 2, 5, 1, 4]),
        ];

        for &(tag, exp_w, exp_h, exp_r) in cases {
            let (w, h, out) =
                apply_orientation_rgba(3, 2, &src, Orientation::from_exif(tag)).expect("orient");
            assert_eq!((w, h), (exp_w, exp_h), "dimensions for orientation {tag}");
            assert_eq!(red_channel(&out), exp_r, "pixels for orientation {tag}");
        }
    }

    #[test]
    fn rotation_inverses_round_trip() {
        let src = make_3x2();
        let (w1, h1, r90) = apply_orientation_rgba(3, 2, &src, Orientation(6)).expect("rot90");
        let (w2, h2, back) = apply_orientation_rgba(w1, h1, &r90, Orientation(8)).expect("rot270");
        assert_eq!((w2, h2), (3, 2));
        assert_eq!(back, src);

        for tag in [2u8, 3, 4, 5, 7] {
            let (wi, hi, once) =
                apply_orientation_rgba(3, 2, &src, Orientation(tag)).expect("once");
            let (wf, hf, twice) =
                apply_orientation_rgba(wi, hi, &once, Orientation(tag)).expect("twice");
            assert_eq!((wf, hf), (3, 2), "involution dims for {tag}");
            assert_eq!(twice, src, "involution pixels for {tag}");
        }
    }

    #[test]
    fn owned_identity_reuses_allocation_without_copy() {
        let src = make_3x2();
        let orig_ptr = src.as_ptr();
        let (w, h, out) =
            apply_orientation_rgba_owned(3, 2, src, Orientation::IDENTITY).expect("identity");
        assert_eq!((w, h), (3, 2));
        assert_eq!(out.as_ptr(), orig_ptr);

        let (rw, rh, rot) =
            apply_orientation_rgba_owned(3, 2, out, Orientation::from_exif(6)).expect("rot90");
        assert_eq!((rw, rh), (2, 3));
        assert_eq!(red_channel(&rot), &[4, 1, 5, 2, 6, 3]);
    }
}
