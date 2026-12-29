//! Run with cargo run --locked --profile release-fast -p albumen-thumb --example resize_bench
//! Add `-- --grain` for a second input with more JPEG detail.
#![forbid(unsafe_code)]
use std::{hint::black_box, time::Instant};

use albumen_decode::{DecodeRequest, DecoderRegistry};
use albumen_model::{ImageFormat, ThumbTier};
use albumen_thumb::{decode_and_build_thumbnail, downscale_rgba, encode_srgb_jpeg};

fn measure<T>(name: &str, mut run: impl FnMut() -> T) {
    black_box(run());
    let mut samples = [0.0; 15];
    for sample in &mut samples {
        let start = Instant::now();
        black_box(run());
        *sample = start.elapsed().as_secs_f64() * 1000.0;
    }
    samples.sort_by(f64::total_cmp);
    eprintln!("{name}: {:.3} ms (median of 15)", samples[7]);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (width, height) = (4000, 3000);
    let mut pixels: Vec<_> = (0..height)
        .flat_map(|y| {
            (0..width).flat_map(move |x| [(x / 8) as u8, (y / 8) as u8, ((x ^ y) / 4) as u8, 255])
        })
        .collect();
    if std::env::args().any(|arg| arg == "--grain") {
        let mut seed = 1u32;
        for px in pixels.as_chunks_mut::<4>().0 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = (seed >> 28) as i8 - 8;
            for c in &mut px[..3] {
                *c = c.saturating_add_signed(noise);
            }
        }
    }
    let bytes = encode_srgb_jpeg(width, height, &pixels, 90)?;
    drop(pixels);
    eprintln!("{width}x{height} JPEG, {} bytes", bytes.len());
    let mut request = DecodeRequest::from_bytes(bytes, ImageFormat::Jpeg, 12_000_000);
    let registry = DecoderRegistry::default_registry();
    measure("full JPEG decode", || {
        registry.decode(&request).expect("decode")
    });
    let full = registry.decode(&request)?;
    let size = (width, height);
    let grid = ThumbTier::Grid.target_size(width, height);
    measure("full to 1920x1440", || {
        downscale_rgba(size, &full.rgba, (1920, 1440)).expect("screen")
    });
    measure("full to grid", || {
        downscale_rgba(size, &full.rgba, grid).expect("grid")
    });
    let tile = downscale_rgba(size, &full.rgba, grid)?;
    for target in [(228, 171), (456, 342)] {
        measure(&format!("512x384 to {target:?}"), || {
            downscale_rgba(grid, &tile, target).expect("tile")
        });
    }
    request.short_edge = Some(ThumbTier::GRID_DECODE_EDGE);
    measure("JPEG to packed grid payload (short edge hint)", || {
        decode_and_build_thumbnail(&registry, &request, ThumbTier::Grid).expect("thumbnail")
    });
    request.short_edge = None;
    measure("JPEG to packed grid payload (full decode)", || {
        decode_and_build_thumbnail(&registry, &request, ThumbTier::Grid).expect("thumbnail")
    });
    Ok(())
}
