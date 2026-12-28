//! Non-destructive dihedral-group ($D_4$) orientation composition and lossless
//! rotation helpers (ADR 0009).
//!
//! Orientation values follow TIFF 6.0 / EXIF 2.3 and match
//! `albumen-thumb::orient::apply_orientation_rgba` pixel semantics exactly:
//! * `1`: Identity `(x, y) -> (x, y)`
//! * `2`: Flip horizontal `(x, y) -> (w - 1 - x, y)`
//! * `3`: Rotate 180° `(x, y) -> (w - 1 - x, h - 1 - y)`
//! * `4`: Flip vertical `(x, y) -> (x, h - 1 - y)`
//! * `5`: Transpose `(x, y) -> (y, x)`
//! * `6`: Rotate 90° clockwise `(x, y) -> (h - 1 - y, x)`
//! * `7`: Transverse `(x, y) -> (h - 1 - y, w - 1 - x)`
//! * `8`: Rotate 270° clockwise (90° counter-clockwise) `(x, y) -> (y, w - 1 - x)`

use albumen_model::Orientation;

/// Elementary symmetry step in the dihedral group $D_4$ applied to the visual image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RotationStep {
    /// Rotate 90° clockwise.
    Cw90,
    /// Rotate 90° counter-clockwise (270° clockwise).
    Ccw90,
    /// Rotate 180°.
    Rotate180,
    /// Mirror horizontally (left ↔ right).
    FlipH,
    /// Mirror vertically (top ↔ bottom).
    FlipV,
}

impl RotationStep {
    /// Returns the EXIF [`Orientation`] representing this single step from identity.
    pub const fn as_orientation(self) -> Orientation {
        match self {
            Self::Cw90 => Orientation::from_exif(6),
            Self::Ccw90 => Orientation::from_exif(8),
            Self::Rotate180 => Orientation::from_exif(3),
            Self::FlipH => Orientation::from_exif(2),
            Self::FlipV => Orientation::from_exif(4),
        }
    }

    /// Returns the inverse step such that applying `self` then `self.inverse()` is identity.
    pub const fn inverse(self) -> Self {
        match self {
            Self::Cw90 => Self::Ccw90,
            Self::Ccw90 => Self::Cw90,
            Self::Rotate180 => Self::Rotate180,
            Self::FlipH => Self::FlipH,
            Self::FlipV => Self::FlipV,
        }
    }
}

/// Returns the updated EXIF orientation tag after visually applying `step` to an
/// image currently tagged with `current` (`step ∘ current` in $D_4$).
///
/// Out-of-range orientation values are normalized to [`Orientation::IDENTITY`]
/// before applying `step`.
pub const fn rotate_orientation(current: Orientation, step: RotationStep) -> Orientation {
    let cur = Orientation::from_exif(current.as_u8()).as_u8();
    let next = match (cur, step) {
        // Rotate 90° clockwise: (a, b) -> (-b, a)
        (1, RotationStep::Cw90) => 6,
        (2, RotationStep::Cw90) => 7,
        (3, RotationStep::Cw90) => 8,
        (4, RotationStep::Cw90) => 5,
        (5, RotationStep::Cw90) => 2,
        (6, RotationStep::Cw90) => 3,
        (7, RotationStep::Cw90) => 4,
        (8, RotationStep::Cw90) => 1,

        // Rotate 90° counter-clockwise: (a, b) -> (b, -a)
        (1, RotationStep::Ccw90) => 8,
        (2, RotationStep::Ccw90) => 5,
        (3, RotationStep::Ccw90) => 6,
        (4, RotationStep::Ccw90) => 7,
        (5, RotationStep::Ccw90) => 4,
        (6, RotationStep::Ccw90) => 1,
        (7, RotationStep::Ccw90) => 2,
        (8, RotationStep::Ccw90) => 3,

        // Rotate 180°: (a, b) -> (-a, -b)
        (1, RotationStep::Rotate180) => 3,
        (2, RotationStep::Rotate180) => 4,
        (3, RotationStep::Rotate180) => 1,
        (4, RotationStep::Rotate180) => 2,
        (5, RotationStep::Rotate180) => 7,
        (6, RotationStep::Rotate180) => 8,
        (7, RotationStep::Rotate180) => 5,
        (8, RotationStep::Rotate180) => 6,

        // Flip horizontal: (a, b) -> (-a, b)
        (1, RotationStep::FlipH) => 2,
        (2, RotationStep::FlipH) => 1,
        (3, RotationStep::FlipH) => 4,
        (4, RotationStep::FlipH) => 3,
        (5, RotationStep::FlipH) => 6,
        (6, RotationStep::FlipH) => 5,
        (7, RotationStep::FlipH) => 8,
        (8, RotationStep::FlipH) => 7,

        // Flip vertical: (a, b) -> (a, -b)
        (1, RotationStep::FlipV) => 4,
        (2, RotationStep::FlipV) => 3,
        (3, RotationStep::FlipV) => 2,
        (4, RotationStep::FlipV) => 1,
        (5, RotationStep::FlipV) => 8,
        (6, RotationStep::FlipV) => 7,
        (7, RotationStep::FlipV) => 6,
        (8, RotationStep::FlipV) => 5,

        _ => 1,
    };
    Orientation::from_exif(next)
}

/// Composes two EXIF orientations (`after ∘ first`) in $D_4$.
pub const fn compose_orientation(first: Orientation, after: Orientation) -> Orientation {
    let a = Orientation::from_exif(after.as_u8()).as_u8();
    match a {
        1 => Orientation::from_exif(first.as_u8()),
        2 => rotate_orientation(first, RotationStep::FlipH),
        3 => rotate_orientation(first, RotationStep::Rotate180),
        4 => rotate_orientation(first, RotationStep::FlipV),
        5 => rotate_orientation(
            rotate_orientation(first, RotationStep::FlipH),
            RotationStep::Ccw90,
        ),
        6 => rotate_orientation(first, RotationStep::Cw90),
        7 => rotate_orientation(
            rotate_orientation(first, RotationStep::FlipH),
            RotationStep::Cw90,
        ),
        8 => rotate_orientation(first, RotationStep::Ccw90),
        _ => Orientation::IDENTITY,
    }
}

/// Returns the inverse orientation such that `compose_orientation(o, invert_orientation(o))`
/// equals [`Orientation::IDENTITY`].
pub const fn invert_orientation(orientation: Orientation) -> Orientation {
    match Orientation::from_exif(orientation.as_u8()).as_u8() {
        6 => Orientation::from_exif(8),
        8 => Orientation::from_exif(6),
        other => Orientation::from_exif(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_ORIENTATIONS: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    const ALL_STEPS: [RotationStep; 5] = [
        RotationStep::Cw90,
        RotationStep::Ccw90,
        RotationStep::Rotate180,
        RotationStep::FlipH,
        RotationStep::FlipV,
    ];

    /// Mirrors `albumen-thumb::orient::apply_orientation_rgba` pixel mapping exactly.
    fn apply_pixels(
        width: usize,
        height: usize,
        pixels: &[u8],
        orient: u8,
    ) -> (usize, usize, Vec<u8>) {
        let (new_w, new_h) = if Orientation(orient).swaps_axes() {
            (height, width)
        } else {
            (width, height)
        };
        let mut out = vec![0u8; pixels.len()];
        for y in 0..height {
            for x in 0..width {
                let (dx, dy) = match orient {
                    2 => (width - 1 - x, y),
                    3 => (width - 1 - x, height - 1 - y),
                    4 => (x, height - 1 - y),
                    5 => (y, x),
                    6 => (height - 1 - y, x),
                    7 => (height - 1 - y, width - 1 - x),
                    8 => (y, width - 1 - x),
                    _ => (x, y),
                };
                out[dy * new_w + dx] = pixels[y * width + x];
            }
        }
        (new_w, new_h, out)
    }

    #[test]
    fn all_40_orientation_step_pairs_match_pixel_semantics() {
        let base = [1u8, 2, 3, 4, 5, 6];
        for &cur in &ALL_ORIENTATIONS {
            let cur_o = Orientation::from_exif(cur);
            let (cw, ch, cur_px) = apply_pixels(3, 2, &base, cur);

            for &step in &ALL_STEPS {
                let composed = rotate_orientation(cur_o, step);
                let (sw, sh, step_px) =
                    apply_pixels(cw, ch, &cur_px, step.as_orientation().as_u8());
                let (dw, dh, direct_px) = apply_pixels(3, 2, &base, composed.as_u8());
                assert_eq!(
                    (sw, sh, step_px),
                    (dw, dh, direct_px),
                    "mismatch for orientation {cur} + {step:?} -> {}",
                    composed.as_u8()
                );
            }
        }
    }

    #[test]
    fn dihedral_group_laws_hold_across_all_orientations() {
        for &o in &ALL_ORIENTATIONS {
            let cur = Orientation::from_exif(o);

            // Cw90^4 == id
            let mut acc = cur;
            for _ in 0..4 {
                acc = rotate_orientation(acc, RotationStep::Cw90);
            }
            assert_eq!(acc, cur, "Cw90^4 for {o}");

            // Ccw90^4 == id
            let mut acc_ccw = cur;
            for _ in 0..4 {
                acc_ccw = rotate_orientation(acc_ccw, RotationStep::Ccw90);
            }
            assert_eq!(acc_ccw, cur, "Ccw90^4 for {o}");

            // Cw90 * Ccw90 == id and Ccw90 * Cw90 == id
            assert_eq!(
                rotate_orientation(
                    rotate_orientation(cur, RotationStep::Cw90),
                    RotationStep::Ccw90
                ),
                cur
            );
            assert_eq!(
                rotate_orientation(
                    rotate_orientation(cur, RotationStep::Ccw90),
                    RotationStep::Cw90
                ),
                cur
            );

            // Cw90^2 == Rotate180 and Rotate180^2 == id
            assert_eq!(
                rotate_orientation(
                    rotate_orientation(cur, RotationStep::Cw90),
                    RotationStep::Cw90
                ),
                rotate_orientation(cur, RotationStep::Rotate180)
            );
            assert_eq!(
                rotate_orientation(
                    rotate_orientation(cur, RotationStep::Rotate180),
                    RotationStep::Rotate180
                ),
                cur
            );

            // FlipH^2 == id, FlipV^2 == id, FlipH * FlipV == Rotate180
            assert_eq!(
                rotate_orientation(
                    rotate_orientation(cur, RotationStep::FlipH),
                    RotationStep::FlipH
                ),
                cur
            );
            assert_eq!(
                rotate_orientation(
                    rotate_orientation(cur, RotationStep::FlipV),
                    RotationStep::FlipV
                ),
                cur
            );
            assert_eq!(
                rotate_orientation(
                    rotate_orientation(cur, RotationStep::FlipH),
                    RotationStep::FlipV
                ),
                rotate_orientation(cur, RotationStep::Rotate180)
            );

            // invert_orientation satisfies right & left inverse
            let inv = invert_orientation(cur);
            assert_eq!(compose_orientation(cur, inv), Orientation::IDENTITY);
            assert_eq!(compose_orientation(inv, cur), Orientation::IDENTITY);
        }
    }

    #[test]
    fn normalizes_invalid_orientation_before_stepping() {
        assert_eq!(
            rotate_orientation(Orientation(0), RotationStep::Cw90),
            Orientation::from_exif(6)
        );
        assert_eq!(
            rotate_orientation(Orientation(99), RotationStep::FlipH),
            Orientation::from_exif(2)
        );
    }
}
