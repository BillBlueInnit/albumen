//! Source precision is independent of the presentation surface. The shared
//! viewer and portable thumbnails request SDR only at the decoder boundary.

use crate::{DecodeError, DecodedImage, validate_rgba_len};
use albumen_model::{ColorSpaceHint, Orientation};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    Pq,
    Hlg,
}

/// Recognized RGB coding, after any YCbCr to RGB conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdrEncoding {
    pub transfer: Transfer,
    /// H.273 primaries: 1 = BT.709, 9 = BT.2020, 12 = P3-D65.
    pub primaries: u8,
    pub full_range: bool,
}

impl HdrEncoding {
    pub(crate) fn from_codes(primaries: u8, transfer: u8, full_range: bool) -> Option<Self> {
        let transfer = match transfer {
            16 => Transfer::Pq,
            18 => Transfer::Hlg,
            _ => return None,
        };
        Some(Self {
            transfer,
            primaries,
            full_range,
        })
    }

    // Decode ST 2084 to absolute luminance or invert the HLG OETF to scene light.
    fn linear(self, v: f32) -> f32 {
        match self.transfer {
            Transfer::Pq => {
                let p = v.powf(32. / 2523.);
                10_000.
                    * ((p - 3424. / 4096.).max(0.) / (2413. / 128. - 2392. / 128. * p))
                        .powf(16384. / 2610.)
            }
            Transfer::Hlg if v <= 0.5 => v * v / 3.,
            Transfer::Hlg => (((v - 0.559_910_7) / 0.178_832_77).exp() + 0.284_668_92) / 12.,
        }
    }

    fn map(self, rgb: [f32; 3]) -> [u8; 3] {
        // Work in linear Display P3 for wide sources, so the viewer can still
        // send P3 colors to a capable SDR monitor. Keep neutral colors neutral.
        let [r, g, b] = rgb;
        let (y, rgb) = match self.primaries {
            9 => (
                0.2627 * r + 0.678 * g + 0.0593 * b,
                [
                    1.343_578_2 * r - 0.282_179_68 * g - 0.061_398_6 * b,
                    -0.065_297_45 * r + 1.075_787_9 * g - 0.010_490_45 * b,
                    0.002_821_79 * r - 0.019_598_49 * g + 1.016_776_7 * b,
                ],
            ),
            12 => (0.228_974_6 * r + 0.691_738_55 * g + 0.079_286_9 * b, rgb),
            _ => (0.2126 * r + 0.7152 * g + 0.0722 * b, rgb),
        };
        if y <= 0. {
            return [0; 3];
        }
        // BT.2100 reference HLG display, 1000 cd/m², system gamma 1.2.
        // Both transfer functions put diffuse white near 203 cd/m² (BT.2408).
        let nits = match self.transfer {
            Transfer::Pq => y,
            Transfer::Hlg => 1000. * y.powf(1.2),
        };
        // A continuous shoulder with unit slope at the knee. Apply one gain
        // to luminance, then desaturate toward that gray only if out of gamut.
        let relative = nits / 203.;
        let knee = 0.6;
        let luma = if relative <= knee {
            relative
        } else {
            1. - (1. - knee).powi(2) / (relative + 1. - 2. * knee)
        };
        let chroma = rgb.map(|v| (v / y - 1.) * luma);
        let mut saturation = 1_f32;
        for c in chroma {
            if c > 0. {
                saturation = saturation.min((1. - luma) / c);
            }
            if c < 0. {
                saturation = saturation.min(-luma / c);
            }
        }
        chroma.map(|c| {
            let v = (luma + saturation * c).clamp(0., 1.);
            let code = if v <= 0.003_130_8 {
                12.92 * v
            } else {
                1.055 * v.powf(1. / 2.4) - 0.055
            };
            (255. * code).round() as u8
        })
    }
}

/// Straight, source-encoded, big-endian samples. Grayscale is expanded only on
/// iteration. No RGBA8 copy is needed by a future high-precision presenter.
#[derive(Debug)]
pub struct SourceSamples {
    pub width: u32,
    pub height: u32,
    pub orientation: Orientation,
    pub(crate) bits: u8,
    pub hdr: Option<HdrEncoding>,
    pub icc_profile: Option<Vec<u8>>,
    pub color_hint: ColorSpaceHint,
    pub(crate) channels: usize,
    pub(crate) data: Vec<u8>,
}

impl SourceSamples {
    pub fn bit_depth(&self) -> u8 {
        self.bits
    }

    /// Original integer codes, including full-range alpha regardless of RGB range.
    pub fn pixels(&self) -> impl Iterator<Item = [u16; 4]> + '_ {
        let bytes = if self.bits > 8 { 2 } else { 1 };
        let opaque = u16::MAX >> (16 - self.bits);
        self.data
            .chunks_exact(self.channels * bytes)
            .map(move |pixel| {
                let sample = |i: usize| {
                    if bytes == 1 {
                        u16::from(pixel[i])
                    } else {
                        u16::from_be_bytes([pixel[2 * i], pixel[2 * i + 1]])
                    }
                };
                let gray = sample(0);
                match self.channels {
                    1 => [gray, gray, gray, opaque],
                    2 => [gray, gray, gray, sample(1)],
                    3 => [gray, sample(1), sample(2), opaque],
                    _ => [gray, sample(1), sample(2), sample(3)],
                }
            })
    }

    pub fn into_sdr(self) -> Result<DecodedImage, DecodeError> {
        let count = crate::check_pixel_limit(self.width, self.height, u64::MAX)?;
        let mut hint = self.color_hint;
        let rgba = if let Some(hdr) = self.hdr {
            let levels = 1usize << self.bits;
            let unit = (levels / 256) as f32;
            let (black, span) = if hdr.full_range {
                (0., (levels - 1) as f32)
            } else {
                (16. * unit, 219. * unit)
            };
            let light: Vec<_> = (0..levels)
                .map(|v| hdr.linear(((v as f32 - black) / span).clamp(0., 1.)))
                .collect();
            let mut out = Vec::with_capacity(count * 4);
            for [r, g, b, a] in self.pixels() {
                let rgb = [r, g, b].map(|c| light[usize::from(c).min(levels - 1)]);
                out.extend_from_slice(&hdr.map(rgb));
                out.push((f32::from(a) * 255. / (levels - 1) as f32).round() as u8);
            }
            hint = if matches!(hdr.primaries, 9 | 12) {
                ColorSpaceHint::DisplayP3
            } else {
                ColorSpaceHint::Srgb
            };
            out
        } else if self.bits == 8 && self.channels == 4 {
            self.data
        } else {
            let mut out = Vec::with_capacity(count * 4);
            for pixel in self.pixels() {
                out.extend_from_slice(&pixel.map(|v| (v >> (self.bits - 8)) as u8));
            }
            out
        };
        Ok(DecodedImage {
            width: self.width,
            height: self.height,
            source_size: (self.width, self.height),
            rgba: validate_rgba_len(rgba, count, self.width, self.height)?,
            orientation: self.orientation,
            color_hint: hint,
            icc_profile: if self.hdr.is_some() {
                None
            } else {
                self.icc_profile
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DecodeRequest, Decoder, PngDecoder};
    use albumen_model::ImageFormat;

    fn fixture(codes: [u8; 4], samples: &[u16]) -> DecodeRequest {
        let mut bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut bytes, samples.len() as u32, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Sixteen);
            let mut writer = enc.write_header().unwrap();
            writer
                .write_chunk(png::chunk::ChunkType(*b"cICP"), &codes)
                .unwrap();
            let data: Vec<u8> = samples
                .iter()
                .flat_map(|&v| [v, v, v, 0x8123])
                .flat_map(u16::to_be_bytes)
                .collect();
            writer.write_image_data(&data).unwrap();
        }
        DecodeRequest::from_bytes(bytes, ImageFormat::Png, 32)
    }

    #[test]
    fn pq_and_hlg_reference_white_keep_highlights_and_alpha() {
        // 203 nits is PQ 0.58069 or HLG 0.75. Mid-gray is 100 nits in PQ.
        for (code, transfer, white) in [(16, Transfer::Pq, 38055), (18, Transfer::Hlg, 49151)] {
            let request = fixture([9, code, 0, 1], &[0, 33297, white, white + 1, 65535]);
            let raw = PngDecoder.decode_samples(&request).unwrap();
            assert_eq!(raw.bit_depth(), 16);
            assert_eq!(raw.hdr.unwrap().transfer, transfer);
            assert_eq!(
                raw.pixels().nth(3),
                Some([white + 1, white + 1, white + 1, 0x8123])
            );
            let image = PngDecoder.decode(&request).unwrap();
            assert_eq!(image.color_hint, ColorSpaceHint::DisplayP3);
            let px = image.rgba.as_chunks::<4>().0;
            assert_eq!(px[0], [0, 0, 0, 129]);
            if code == 16 {
                assert!(px[1][0].abs_diff(186) <= 1);
            }
            assert!(px[2][0].abs_diff(231) <= 1);
            assert!(px[4][0] > px[2][0] && px[4][0] >= 251);
            assert!(
                px.iter()
                    .all(|p| p[0] == p[1] && p[1] == p[2] && p[3] == 129)
            );
        }
    }

    #[test]
    fn limited_range_and_p3_sdr() {
        let limited = PngDecoder
            .decode(&fixture([9, 16, 0, 0], &[4096, 60160]))
            .unwrap();
        assert_eq!(limited.rgba, [0, 0, 0, 129, 255, 255, 255, 129]);
        let p3 = PngDecoder
            .decode(&fixture([12, 13, 0, 1], &[0x80ff]))
            .unwrap();
        assert_eq!(p3.color_hint, ColorSpaceHint::DisplayP3);
        assert_eq!(p3.rgba, [128, 128, 128, 129]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "ALBUMEN_HDR points to 64x48 10-bit BT.2020 AVIF ramps 16.avif (PQ), 18.avif (HLG)"]
    fn system_avif_maps_ten_bit_gray_bands() {
        use crate::HeifDecoder;
        let root = std::path::PathBuf::from(std::env::var_os("ALBUMEN_HDR").unwrap());
        for (code, mid) in [(16, 180u8), (18, 137)] {
            let req = DecodeRequest::from_path(
                root.join(format!("{code}.avif")),
                ImageFormat::Avif,
                64 * 48,
            );
            let image = HeifDecoder.decode(&req).unwrap();
            assert_eq!(image.color_hint, ColorSpaceHint::DisplayP3);
            let row = &image.rgba.as_chunks::<4>().0[..64];
            assert!(row[8][0] <= 2);
            assert!(row[24][0].abs_diff(mid) < 6, "{:?}", row[24]);
            assert!(row[40][0] > row[24][0]);
            assert!(row[56][0] >= 250);
            assert!(row.iter().all(|p| p[3] == 255));
        }
    }
}
