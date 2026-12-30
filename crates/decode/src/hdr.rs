//! Source precision is independent of the presentation surface. The shared
//! viewer and portable thumbnails request SDR only at the decoder boundary.

use crate::{DecodeError, DecodedImage, validate_rgba_len};
use albumen_model::{ColorSpaceHint, Orientation};
use std::sync::{Mutex, OnceLock};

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

    fn working_rgb(self, rgb: [f32; 3]) -> (f32, [f32; 3]) {
        // Work in linear Display P3 for wide sources, so the viewer can still
        // send P3 colors to a capable SDR monitor. Keep neutral colors neutral.
        let [r, g, b] = rgb;
        match self.primaries {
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
        }
    }
}

// Nearest sample in linear light contributes at most 12.92 * 255 / (2*steps)
// = 0.101 code values before rounding. Interpolate HLG before the shoulder
// to retain the low end of its power curve.
const CURVE_STEPS: usize = 1 << 14;
struct Curves {
    srgb: Vec<u8>,
    hlg: Vec<f32>,
}

impl Curves {
    fn get() -> &'static Self {
        static CURVES: OnceLock<Curves> = OnceLock::new();
        CURVES.get_or_init(|| {
            let samples = (0..=CURVE_STEPS).map(|i| i as f32 / CURVE_STEPS as f32);
            let srgb = samples
                .clone()
                .map(|v| {
                    let code = if v <= 0.003_130_8 {
                        12.92 * v
                    } else {
                        1.055 * v.powf(1. / 2.4) - 0.055
                    };
                    (255. * code).round() as u8
                })
                .collect();
            // BT.2100 reference display, 1000 cd/m², system gamma 1.2.
            let hlg = samples.map(|v| 1000. * v.powf(1.2)).collect();
            Self { srgb, hlg }
        })
    }

    fn map(&self, hdr: HdrEncoding, rgb: [f32; 3]) -> [u8; 3] {
        let (y, rgb) = hdr.working_rgb(rgb);
        if y <= 0. {
            return [0; 3];
        }
        let nits = match hdr.transfer {
            Transfer::Pq => y,
            Transfer::Hlg => {
                let pos = y.min(1.) * CURVE_STEPS as f32;
                let i = (pos as usize).min(CURVE_STEPS - 1);
                self.hlg[i] + (self.hlg[i + 1] - self.hlg[i]) * (pos - i as f32)
            }
        };
        // BT.2408 diffuse white and a unit-slope shoulder at 60%.
        let relative = nits / 203.;
        let knee = 0.6;
        let luma = if relative <= knee {
            relative
        } else {
            1. - (1. - knee).powi(2) / (relative + 1. - 2. * knee)
        };
        // One gain around neutral gray. Only the two extreme channels
        // constrain saturation. This also handles negative P3 components.
        let [r, g, b] = rgb;
        let min = r.min(g).min(b);
        let max = r.max(g).max(b);
        let mut gain = luma / (y - min.min(0.));
        if (max - y) * gain > 1. - luma {
            gain = (1. - luma) / (max - y);
        }
        rgb.map(|v| {
            let linear = luma + (v - y) * gain;
            self.srgb[((linear * CURVE_STEPS as f32 + 0.5) as usize).min(CURVE_STEPS)]
        })
    }
}

#[cfg(test)]
impl HdrEncoding {
    // Original scalar calculation, retained as the pixel oracle.
    fn reference(self, rgb: [f32; 3]) -> [u8; 3] {
        let (y, rgb) = self.working_rgb(rgb);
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
        self.unpack(&self.data)
    }

    fn unpack<'a>(&'a self, data: &'a [u8]) -> impl Iterator<Item = [u16; 4]> + 'a {
        let bytes = if self.bits > 8 { 2 } else { 1 };
        let opaque = u16::MAX >> (16 - self.bits);
        data.chunks_exact(self.channels * bytes).map(move |pixel| {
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

    fn tone_map(&self, hdr: HdrEncoding, count: usize) -> Result<Vec<u8>, DecodeError> {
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
        let curves = Curves::get();
        let stride = self.channels * if self.bits > 8 { 2 } else { 1 };
        if count.checked_mul(stride) != Some(self.data.len()) {
            return Err(DecodeError::new(
                albumen_model::DecodeErrorKind::CorruptData,
                "incorrect HDR sample count",
            ));
        }
        let convert = |src: &[u8], dst: &mut [u8]| {
            for ([r, g, b, a], pixel) in self.unpack(src).zip(dst.as_chunks_mut::<4>().0) {
                let rgb = [r, g, b].map(|c| light[usize::from(c).min(levels - 1)]);
                let [r, g, b] = curves.map(hdr, rgb);
                let alpha = (f32::from(a) * 255. / (levels - 1) as f32).round() as u8;
                *pixel = [r, g, b, alpha];
            }
        };
        let mut out = vec![0; count * 4];
        // Allow one large image to borrow helpers. Parallel library
        // decodes never wait or multiply their own worker counts.
        static HELPERS: Mutex<()> = Mutex::new(());
        let workers = (count / 1_000_000).min(8);
        if workers > 1
            && let Ok(_permit) = HELPERS.try_lock()
        {
            let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(workers));
            let chunk = count.div_ceil(workers);
            let pieces = Mutex::new(
                self.data
                    .chunks(chunk * stride)
                    .zip(out.chunks_mut(chunk * 4)),
            );
            std::thread::scope(|scope| {
                let consume = || loop {
                    let piece = pieces.lock().expect("HDR chunks").next();
                    let Some((src, dst)) = piece else {
                        break;
                    };
                    convert(src, dst);
                };
                for _ in 1..workers {
                    // The caller drains any remaining work if the OS
                    // cannot start another thread.
                    if std::thread::Builder::new()
                        .spawn_scoped(scope, consume)
                        .is_err()
                    {
                        break;
                    }
                }
                consume();
            });
        } else {
            convert(&self.data, &mut out);
        }
        Ok(out)
    }

    pub fn into_sdr(self) -> Result<DecodedImage, DecodeError> {
        let count = crate::check_pixel_limit(self.width, self.height, u64::MAX)?;
        let mut hint = self.color_hint;
        let rgba = if let Some(hdr) = self.hdr {
            hint = if matches!(hdr.primaries, 9 | 12) {
                ColorSpaceHint::DisplayP3
            } else {
                ColorSpaceHint::Srgb
            };
            self.tone_map(hdr, count)?
        } else if self.bits == 8 {
            match self.channels {
                1 => crate::rgba_from_gray(&self.data, count)?,
                2 => crate::rgba_from_gray_alpha(&self.data, count)?,
                3 => crate::rgba_from_rgb(&self.data, count)?,
                _ => self.data,
            }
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

    #[test]
    fn tone_map_stays_within_one_code_of_scalar() {
        for transfer in [Transfer::Pq, Transfer::Hlg] {
            for primaries in [1, 9, 12] {
                for full_range in [true, false] {
                    let mut image = ten_bit_image(transfer, 257, 129);
                    let hdr = HdrEncoding {
                        transfer,
                        primaries,
                        full_range,
                    };
                    image.hdr = Some(hdr);
                    // Include every 10-bit neutral, primaries, clipping
                    // boundaries and a full alpha ramp as well as mixed RGB.
                    for (i, pixel) in image
                        .data
                        .as_chunks_mut::<8>()
                        .0
                        .iter_mut()
                        .take(4096)
                        .enumerate()
                    {
                        let v = (i % 1024) as u16;
                        let rgb = match i / 1024 {
                            0 => [v, v, v],
                            1 => [v, 0, 0],
                            2 => [0, v, 0],
                            _ => [0, 0, v],
                        };
                        for (part, value) in pixel
                            .as_chunks_mut::<2>()
                            .0
                            .iter_mut()
                            .zip(rgb.into_iter().chain([v]))
                        {
                            *part = value.to_be_bytes();
                        }
                    }
                    let expected: Vec<_> = image
                        .pixels()
                        .map(|[r, g, b, a]| {
                            let linear = [r, g, b].map(|v| {
                                let level = if full_range {
                                    f32::from(v) / 1023.
                                } else {
                                    (f32::from(v) - 64.) / 876.
                                };
                                hdr.linear(level.clamp(0., 1.))
                            });
                            (
                                hdr.reference(linear),
                                (f32::from(a) * 255. / 1023.).round() as u8,
                            )
                        })
                        .collect();
                    let decoded = image.into_sdr().unwrap();
                    for (pixel, (rgb, alpha)) in
                        decoded.rgba.as_chunks::<4>().0.iter().zip(expected)
                    {
                        assert_eq!(pixel[3], alpha);
                        assert!(
                            pixel.iter().zip(rgb).all(|(a, b)| a.abs_diff(b) <= 1),
                            "{hdr:?}: {pixel:?} vs {rgb:?}"
                        );
                    }
                }
            }
        }
    }

    fn ten_bit_image(transfer: Transfer, width: u32, height: u32) -> SourceSamples {
        let mut state = 17u32;
        let mut data = Vec::with_capacity(width as usize * height as usize * 8);
        for _ in 0..width * height {
            for _ in 0..3 {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                data.extend_from_slice(&((state >> 22) as u16).to_be_bytes());
            }
            data.extend_from_slice(&1023u16.to_be_bytes());
        }
        SourceSamples {
            width,
            height,
            data,
            channels: 4,
            bits: 10,
            orientation: Orientation::IDENTITY,
            icc_profile: None,
            color_hint: ColorSpaceHint::Unknown,
            hdr: Some(HdrEncoding {
                transfer,
                primaries: 9,
                full_range: true,
            }),
        }
    }

    /// Run with cargo test --release -p albumen-decode bench_hdr -- --ignored --nocapture.
    #[test]
    #[ignore = "24 MP performance measurement, run in release on an idle machine"]
    fn bench_hdr() {
        for transfer in [Transfer::Pq, Transfer::Hlg] {
            let mut times = [0.; 5];
            for sample in &mut times {
                let image = ten_bit_image(transfer, 6000, 4000);
                let start = std::time::Instant::now();
                let result = std::hint::black_box(image.into_sdr().unwrap());
                *sample = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(result.rgba.len(), 96_000_000);
            }
            times.sort_by(f64::total_cmp);
            eprintln!(
                "{transfer:?} 24 MP median {:.2} ms, range {:.2}..{:.2}",
                times[2], times[0], times[4]
            );
        }
    }
}
