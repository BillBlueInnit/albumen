//! Landscapes for trying things out in the settings. They are painted here, so they are always
//! the same and always there: without photos, without a file and without the network.
#![forbid(unsafe_code)]

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

type Rgb = [f32; 3];

struct Scene {
    /// At the top and at the horizon.
    sky: [Rgb; 2],
    /// The farthest and the nearest hills.
    hills: [Rgb; 2],
    light: Rgb,
    /// Place and size of the sun or moon, as shares of the height.
    sun: [f32; 3],
}

const fn rgb(value: u32) -> Rgb {
    [
        (value >> 16 & 0xff) as f32,
        (value >> 8 & 0xff) as f32,
        (value & 0xff) as f32,
    ]
}

const fn scene(sky: [u32; 2], hills: [u32; 2], light: u32, sun: [f32; 3]) -> Scene {
    Scene {
        sky: [rgb(sky[0]), rgb(sky[1])],
        hills: [rgb(hills[0]), rgb(hills[1])],
        light: rgb(light),
        sun,
    }
}

const SCENES: [Scene; 8] = [
    scene(
        [0x4f8fd0, 0xdcebf5],
        [0x9db9d0, 0x234f3a],
        0xfff6d8,
        [1.10, 0.20, 0.050],
    ),
    scene(
        [0x3a3f7a, 0xf6a06a],
        [0xb8708a, 0x2a1f3d],
        0xffe2a8,
        [0.55, 0.44, 0.075],
    ),
    scene(
        [0x0c1433, 0x33477e],
        [0x2c3c6b, 0x070b1c],
        0xf2f4ff,
        [1.15, 0.18, 0.040],
    ),
    scene(
        [0x7fc4d8, 0xf5f0dc],
        [0xa9cdbd, 0x3f7d4f],
        0xffffff,
        [0.35, 0.24, 0.045],
    ),
    scene(
        [0xe08a5a, 0xfbdca4],
        [0xd99a6c, 0x7a3b2a],
        0xfff3cf,
        [0.95, 0.36, 0.090],
    ),
    scene(
        [0x6f86a8, 0xe9eef5],
        [0xc3d0e0, 0x5b6f8c],
        0xffffff,
        [0.60, 0.26, 0.035],
    ),
    scene(
        [0x5a4a8c, 0xf2b7c6],
        [0xa98bb8, 0x3b3160],
        0xffe9ee,
        [1.05, 0.40, 0.060],
    ),
    scene(
        [0x2f7f8f, 0xcfeee0],
        [0x7fb7a8, 0x14463f],
        0xfdfbe0,
        [0.75, 0.22, 0.050],
    ),
];

/// How many different ones there are.
pub(super) const SCENERIES: usize = SCENES.len();
const RIDGES: usize = 5;

fn mix(a: Rgb, b: Rgb, share: f32) -> Rgb {
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * share)
}

/// Height of a ridge at `x`, both as shares of the height of the picture.
fn ridge(number: usize, ridge: usize, x: f32) -> f32 {
    let depth = ridge as f32 / (RIDGES - 1) as f32;
    let phase = |k: f32| (number as f32 * 2.399 + ridge as f32 * 1.713 + k * 0.917).sin() * 6.3;
    // Far mountains have peaks, near hills are round.
    let peaks = (x * 5.1 + phase(1.)).sin().abs() * 0.11 * (1. - depth);
    let hills = (x * 2.3 + phase(2.)).sin() * 0.055 + (x * 6.7 + phase(3.)).sin() * 0.016;
    let rough = (x * 31. + phase(4.)).sin() * 0.004 + (x * 57. + phase(5.)).sin() * 0.002;
    0.52 + depth * 0.36 - peaks + hills + rough * (1.5 - depth)
}

/// One of the landscapes, the same in every size.
pub(super) fn paint(number: usize, width: u32, height: u32) -> SharedPixelBuffer<Rgba8Pixel> {
    let scene = &SCENES[number % SCENES.len()];
    let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let (columns, unit) = (width as usize, 1. / height.max(1) as f32);
    let ridges: Vec<[f32; RIDGES]> = (0..columns)
        .map(|x| std::array::from_fn(|i| ridge(number, i, (x as f32 + 0.5) * unit)))
        .collect();
    for (i, pixel) in pixels.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = ((i % columns) as f32 + 0.5, (i / columns) as f32 + 0.5);
        let (x, y) = (x * unit, y * unit);
        let mut color = mix(scene.sky[0], scene.sky[1], (y / 0.62).min(1.).powf(1.3));
        let [sun_x, sun_y, radius] = scene.sun;
        let away = (x - sun_x).hypot(y - sun_y);
        color = mix(color, scene.light, 0.45 * (-away * away * 14.).exp());
        color = mix(
            color,
            scene.light,
            ((radius - away) / unit + 0.5).clamp(0., 1.),
        );
        for (at, &top) in ridges[i % columns].iter().enumerate() {
            let covers = ((y - top) / unit + 0.5).clamp(0., 1.);
            if covers > 0. {
                let depth = at as f32 / (RIDGES - 1) as f32;
                let hill = mix(scene.hills[0], scene.hills[1], depth);
                // Haze lies in the valleys.
                let haze = ((y - top) * 2.2).clamp(0., 0.35) * (1. - depth);
                color = mix(color, mix(hill, scene.sky[1], haze), covers);
            }
        }
        let [r, g, b] = color.map(|v| v.round().clamp(0., 255.) as u8);
        *pixel = Rgba8Pixel { r, g, b, a: 255 };
    }
    pixels
}

pub(super) fn picture(number: usize, width: u32, height: u32) -> Image {
    Image::from_rgba8(paint(number, width, height))
}
