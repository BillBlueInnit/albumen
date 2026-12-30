#![forbid(unsafe_code)]
use albumen_decode::{DecodeRequest, Decoder, PngDecoder};
use albumen_model::ImageFormat;
use std::time::Instant;

fn main() {
    for color in [png::ColorType::Rgb, png::ColorType::Rgba] {
        let (width, height) = (6000, 4000);
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fastest);
            let mut writer = encoder.write_header().expect("header");
            let samples = color.samples();
            let mut raw = vec![0u8; width as usize * height as usize * samples];
            for (i, p) in raw.chunks_exact_mut(samples).enumerate() {
                let (x, y) = (i % width as usize, i / width as usize);
                p.copy_from_slice(&[x as u8, y as u8, (x + y) as u8, (x ^ y) as u8][..samples]);
            }
            writer.write_image_data(&raw).expect("data");
        }
        let req = DecodeRequest::from_bytes(bytes, ImageFormat::Png, 24_000_000);
        let mut times = Vec::new();
        for i in 0..10 {
            let start = Instant::now();
            let img = std::hint::black_box(PngDecoder.decode(&req).expect("PNG"));
            let ms = start.elapsed().as_secs_f64() * 1000.;
            assert_eq!(img.rgba.len(), 96_000_000);
            if i != 0 {
                times.push(ms);
            }
        }
        times.sort_by(f64::total_cmp);
        eprintln!(
            "{color:?} median {:.2} ms [{:.2},{:.2}]",
            times[4], times[0], times[8]
        );
    }
}
