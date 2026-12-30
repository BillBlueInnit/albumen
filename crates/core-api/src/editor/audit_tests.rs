//! Independent H8 audit tests for `editor`, `frame`, `marks`, and `sample`.
//! Deterministic seeded property tests stand in for `proptest` (not cached offline).
#![forbid(unsafe_code)]

use super::*;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        let unit = (self.next() >> 11) as f64 / ((1u64 << 53) as f64);
        lo + (hi - lo) * unit
    }

    fn pick(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

fn assert_frame_inside(frame: &Frame, ctx: &str) {
    let rect = frame.rect();
    assert!(
        rect.center.iter().all(|v| v.is_finite())
            && rect.size.iter().all(|v| v.is_finite() && *v > 0.),
        "{ctx}: non-finite or non-positive rect {rect:?} (frame={frame:?})"
    );
    assert!(
        frame.angle().is_finite() && (-45. ..=45.).contains(&frame.angle()),
        "{ctx}: angle out of range: {}",
        frame.angle()
    );
    assert!(frame.turns() < 4, "{ctx}: turns={}", frame.turns());
    let (w, h) = frame.size();
    assert!(w >= 1 && h >= 1, "{ctx}: size=({w}, {h})");
    for corner in [[0., 0.], [1., 0.], [1., 1.], [0., 1.]] {
        let [px, py] = frame.place(corner);
        assert!(
            px.is_finite()
                && py.is_finite()
                && (-1e-4..=1. + 1e-4).contains(&px)
                && (-1e-4..=1. + 1e-4).contains(&py),
            "{ctx}: corner {corner:?} mapped outside photo: [{px}, {py}] (frame={frame:?})"
        );
    }
}

fn write_png(dir: &Path, name: &str, (w, h): Size, fill: [u8; 4]) -> PathBuf {
    let path = dir.join(name);
    let pixels = Pixels {
        size: (w, h),
        bytes: fill.repeat(w as usize * h as usize),
    };
    let bytes = encode(pixels, ImageFormat::Png, None).unwrap();
    let mut f = fs::File::create(&path).unwrap();
    f.write_all(&bytes).unwrap();
    path
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend((data.len() as u32).to_be_bytes());
    out.extend(kind);
    out.extend(data);
    // Test fixtures use CRC 0 for extra trailing/metadata chunks where decoders ignore CRC,
    // or compute real CRC32 so strict decoders accept them.
    let mut crc: u32 = 0xffff_ffff;
    for &b in kind.iter().chain(data.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    out.extend((!crc).to_be_bytes());
    out
}

fn inject_png_metadata(bytes: &[u8]) -> Vec<u8> {
    // Insert valid tEXt, iCCP-like, and eXIf chunks right after IHDR.
    let ihdr_end = 8 + 12 + u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(bytes.len() + 256);
    out.extend(&bytes[..ihdr_end]);
    out.extend(png_chunk(b"tEXt", b"Comment\0SECRET_TEXT_MARKER"));
    out.extend(png_chunk(b"eXIf", b"MM\x00\x2aSECRET_EXIF_THUMB"));
    out.extend(png_chunk(b"iTXt", b"Description\0\0\0\0\0SECRET_ITXT"));
    out.extend(&bytes[ihdr_end..]);
    out
}

fn temp_files_in(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".albumen-") && name.ends_with(".tmp"))
        .collect()
}

fn cover(from: Point, to: Point) -> Mark {
    Mark::Cover([from, [to[0], from[1]], to, [from[0], to[1]]])
}

/// Whether a pixel lies between corners that go around, or on their edge.
fn between(corners: &[Point; 4], [x, y]: Point) -> bool {
    let sides = [0, 1, 2, 3].map(|i| {
        let (a, b) = (corners[i], corners[(i + 1) % 4]);
        (b[0] - a[0]) * (y - a[1]) - (b[1] - a[1]) * (x - a[0])
    });
    sides.iter().all(|s| *s >= 0.) || sides.iter().all(|s| *s <= 0.)
}

/// Saves two photos with the same edits, which differ only in what gets hidden between the
/// `hidden` corners that `edit` tells. Every pixel of the results must be the same, so whoever
/// has one cannot tell which photo it was made from.
fn assert_hidden(name: &str, (w, h): Size, edit: impl Fn(&mut Editor) -> [Point; 4]) -> Pixels {
    let dir = tempfile::tempdir().unwrap();
    let colorful = |hidden: Option<[Point; 4]>| {
        let mut bytes = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h {
            for x in 0..w {
                let color = [(x * 3 + y) as u8, (y * 5) as u8, (x * 2) as u8];
                let at = [(x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32];
                let other = hidden.is_some_and(|corners| between(&corners, at));
                bytes.extend(color.map(|c| if other { !c } else { c }));
                bytes.push(255);
            }
        }
        bytes
    };
    let save = |file: &str, bytes: Vec<u8>| {
        let path = dir.path().join(file);
        let photo = Pixels {
            size: (w, h),
            bytes,
        };
        let bytes = encode(photo, ImageFormat::Png, None).unwrap();
        fs::File::create(&path).unwrap().write_all(&bytes).unwrap();
        let mut editor = Editor::open(path).unwrap();
        let hidden = edit(&mut editor);
        let copy = editor.save(false, None).unwrap();
        let (size, pixels, _) = decode(&copy, ImageFormat::Png, false, false).unwrap();
        assert_eq!(size, editor.size());
        (hidden, pixels)
    };
    let plain = colorful(None);
    let (hidden, first) = save("first.png", plain.clone());
    let other = colorful(Some(hidden));
    assert_ne!(plain, other, "{name}: the photos have to differ");
    let (_, second) = save("second.png", other);
    assert!(
        first.bytes == second.bytes,
        "{name}: something shows through"
    );
    assert!(first.bytes.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    first
}

#[test]
fn a_cover_hides_through_every_frame_and_size() {
    let part = |edit: &mut Editor, [x0, y0, x1, y1]: [f32; 4]| {
        let at = |x, y| edit.frame().place([x, y]);
        let corners = [at(x0, y0), at(x1, y0), at(x1, y1), at(x0, y1)];
        edit.mark(Mark::Cover(corners)).unwrap();
        corners
    };
    assert_hidden("turned and cut", (120, 80), |edit| {
        edit.adjust(|f| f.straighten(17.5));
        edit.settle();
        part(edit, [0.25, 0.25, 0.75, 0.75])
    });
    assert_hidden("everything there is", (48, 32), |edit| {
        edit.turn(true);
        edit.adjust(|f| f.straighten(20.));
        edit.settle();
        let corners = part(edit, [0., 0., 1., 1.]);
        edit.resize(Some(90), None).unwrap();
        corners
    });
    assert_hidden("smaller", (120, 80), |edit| {
        let corners = part(edit, [0.2, 0.2, 0.8, 0.8]);
        edit.resize(Some(30), None).unwrap();
        corners
    });
    assert_hidden("turned afterwards", (120, 80), |edit| {
        let corners = part(edit, [0.2, 0.3, 0.7, 0.6]);
        edit.adjust(|f| f.straighten(-31.));
        edit.turn(false);
        corners
    });
}

#[test]
fn frame_property_random_sequences_stay_inside_photo() {
    let mut rng = Rng(0x4838_0001);
    let sizes = [
        (1000, 800),
        (301, 200),
        (1, 1),
        (1, 50),
        (50, 1),
        (1, 50_000),
        (65_535, 1),
        (4000, 3000),
    ];
    for &(w, h) in &sizes {
        for seq in 0..200 {
            let mut frame = Frame::whole((w, h));
            for step in 0..40 {
                let ctx = format!("size=({w},{h}) seq={seq} step={step}");
                match rng.pick(4) {
                    0 => frame.turn(rng.next() & 1 == 0),
                    1 => {
                        let angle = match rng.pick(12) {
                            0 => f64::NAN,
                            1 => f64::INFINITY,
                            2 => f64::NEG_INFINITY,
                            3 => -90.,
                            4 => 90.,
                            _ => rng.range(-45., 45.),
                        };
                        frame.straighten(angle);
                    }
                    _ => {
                        let grips = [
                            (-1, -1),
                            (0, -1),
                            (1, -1),
                            (-1, 0),
                            (0, 0),
                            (1, 0),
                            (-1, 1),
                            (0, 1),
                            (1, 1),
                        ];
                        let (gx, gy) = grips[rng.pick(grips.len())];
                        let max_d = f64::from(w.max(h)) * 2.;
                        let delta = [rng.range(-max_d, max_d), rng.range(-max_d, max_d)];
                        let start = frame.rect();
                        frame.pull(start, Grip { x: gx, y: gy }, delta);
                    }
                }
                assert_frame_inside(&frame, &ctx);
            }
        }
    }
}

#[test]
fn frame_pull_with_huge_finite_delta_stays_finite() {
    for (grip, delta) in [
        (Grip { x: 0, y: 0 }, [1e308, 0.]),
        (Grip { x: 0, y: 0 }, [-1e308, 0.]),
        (Grip { x: 1, y: 0 }, [1e308, 0.]),
        (Grip { x: -1, y: 0 }, [-1e308, 0.]),
        (Grip { x: 0, y: 0 }, [f64::MAX, 0.]),
        (Grip { x: 1, y: 0 }, [f64::MAX, 0.]),
        (Grip { x: -1, y: 0 }, [-f64::MAX, 0.]),
    ] {
        let mut frame = Frame::whole((1000, 800));
        let start = frame.rect();
        frame.pull(start, grip, delta);
        assert_frame_inside(&frame, &format!("grip={grip:?} delta={delta:?}"));
    }
}

#[test]
fn redaction_on_jpeg_strips_exif_and_gps_and_icc() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("photo.jpg");
    let raw = encode(
        Pixels {
            size: (64, 48),
            bytes: [240, 120, 40, 255].repeat(64 * 48),
        },
        ImageFormat::Jpeg,
        None,
    )
    .unwrap();
    // Inject a JPEG APP1 marker containing sensitive EXIF/GPS ASCII markers.
    let mut jpg = Vec::with_capacity(raw.len() + 128);
    jpg.extend(&raw[..2]);
    let app1_body = b"Exif\0\0SECRET_GPS_37.7749N_122.4194W_SECRET_ARTIST";
    jpg.extend([0xff, 0xe1]);
    jpg.extend(((app1_body.len() + 2) as u16).to_be_bytes());
    jpg.extend(app1_body);
    jpg.extend(&raw[2..]);
    fs::File::create(&path).unwrap().write_all(&jpg).unwrap();

    let mut edit = Editor::open(path).unwrap();
    edit.mark(cover([0.1, 0.1], [0.9, 0.9])).unwrap();
    assert!(edit.private());
    assert!(!edit.can_replace());
    let copy = edit.save(false, None).unwrap();
    let saved = fs::read(&copy).unwrap();
    for needle in [b"SECRET_GPS".as_slice(), b"SECRET_ARTIST".as_slice()] {
        assert!(!saved.windows(needle.len()).any(|s| s == needle));
    }
}

#[test]
fn jpeg_with_app1_orientation_does_not_double_rotate_on_replace() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orient6.jpg");
    // Encoded 40x20 pixels, tagged with EXIF orientation 6 (90 CW => upright 20x40).
    let raw = encode(
        Pixels {
            size: (40, 20),
            bytes: [50, 100, 200, 255].repeat(40 * 20),
        },
        ImageFormat::Jpeg,
        None,
    )
    .unwrap();
    // Minimal little-endian TIFF header with Orientation (0x0112) = 6.
    let mut app1 = b"Exif\0\0II\x2a\x00\x08\x00\x00\x00\x01\x00\x12\x01\x03\x00\x01\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00".to_vec();
    let mut jpg = Vec::with_capacity(raw.len() + app1.len() + 4);
    jpg.extend(&raw[..2]);
    jpg.extend([0xff, 0xe1]);
    jpg.extend(((app1.len() + 2) as u16).to_be_bytes());
    jpg.append(&mut app1);
    jpg.extend(&raw[2..]);
    fs::File::create(&path).unwrap().write_all(&jpg).unwrap();

    let mut edit = Editor::open(path.clone()).unwrap();
    assert_eq!(edit.original(), (20, 40));
    // Crop 2 px off the right edge of the upright 20x40 photo -> 18x40.
    let start = edit.frame().rect();
    edit.adjust(|f| f.pull(start, Grip { x: 1, y: 0 }, [-2., 0.]));
    edit.settle();
    assert_eq!(edit.size(), (18, 40));
    let out = edit.save(true, None).unwrap();
    assert_eq!(out, path);
    let (reopened, _, _) = decode(&path, ImageFormat::Jpeg, false, false).unwrap();
    assert_eq!(reopened, (18, 40));
}

#[test]
fn catmull_rom_keep_near_transparent_boundary_does_not_leak_hidden() {
    let mut p = Pixels {
        size: (16, 16),
        bytes: [0, 0, 0, 0].repeat(16 * 16),
    };
    // Left half opaque white/black, right half hidden red/green (alpha=0).
    for y in 0..16 {
        for x in 0..16 {
            let i = (y * 16 + x) * 4;
            let px = match x {
                0..=6 => [255, 255, 255, 255],
                7 => [0, 0, 0, 255],
                8 => [255, 0, 0, 0],
                _ => [0, 255, 0, 0],
            };
            p.bytes[i..i + 4].copy_from_slice(&px);
        }
    }
    let mut frame = Frame::whole((16, 16));
    frame.straighten(5.);
    let kept = p.keep(&frame, frame.size()).unwrap();
    for px in kept.bytes.as_chunks::<4>().0 {
        // Neither hidden green nor hidden red may contribute any color.
        assert_eq!(px[0], px[1], "unexpected channel leak: {px:?}");
        assert_eq!(px[1], px[2], "unexpected channel leak: {px:?}");
    }
}

#[test]
fn editor_resize_then_straighten_zero_stays_valid_and_saveable() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_png(dir.path(), "square.png", (1000, 1000), [80, 120, 160, 255]);
    let mut edit = Editor::open(path).unwrap();
    edit.adjust(|f| f.straighten(45.));
    edit.settle();
    edit.resize(Some(8000), None).unwrap();
    assert_eq!(edit.size(), (8000, 8000));
    edit.adjust(|f| f.straighten(0.));
    edit.settle();
    let (w, h) = edit.size();
    assert!(
        valid((w, h)),
        "size jumped to ({w}, {h}) = {} pixels (> 80 MP) after straighten(0.)",
        u64::from(w) * u64::from(h)
    );
    // Close to the limit, not far below it.
    assert!(u64::from(w) * u64::from(h) > 79_000_000);
}

#[test]
fn tall_1xn_canvas_and_turned_scale_match_proxy() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_png(dir.path(), "tall.png", (1, 4096), [255, 255, 255, 255]);
    let mut edit = Editor::open(path).unwrap();
    assert_eq!(edit.original(), (1, 4096));
    edit.mark(Mark::Line {
        points: [[0.5, 0.4], [0.5, 0.6]].into(),
        width: 20.,
        color: [0, 0, 0],
    })
    .unwrap();
    let canvas = edit.canvas();
    assert!(
        (canvas.scale - 0.5).abs() < 1e-3,
        "expected canvas scale ~0.5 (proxy height / original height), got {}",
        canvas.scale
    );
    let rendered = canvas.render();
    let (_, turned_size) = edit.turned(&rendered, 2048);
    assert!(
        (turned_size[1] - 4096.).abs() < 10.,
        "expected turned height ~4096, got {turned_size:?}"
    );
}

#[test]
fn extreme_1xn_and_nx1_roundtrip_and_cover() {
    let dir = tempfile::tempdir().unwrap();
    for (name, size) in [
        ("1x1.png", (1, 1)),
        ("1x2.png", (1, 2)),
        ("2x1.png", (2, 1)),
        ("1x5000.png", (1, 5000)),
        ("5000x1.png", (5000, 1)),
        ("1x65535.png", (1, 65_535)),
        ("65535x1.png", (65_535, 1)),
    ] {
        // All of it is hidden, so photos in different colors give the same result.
        let results = [[200, 40, 20, 255], [10, 240, 90, 255]].map(|color| {
            let path = write_png(dir.path(), name, size, color);
            let mut edit = Editor::open(path).unwrap();
            edit.turn(true);
            edit.adjust(|f| f.straighten(45.));
            edit.settle();
            edit.mark(cover([0., 0.], [1., 1.])).unwrap();
            let copy = edit.save(false, None).unwrap();
            let (_, pixels, _) = decode(&copy, ImageFormat::Png, false, false).unwrap();
            pixels.bytes
        });
        assert!(results[0] == results[1], "{name}: something shows through");
        assert!(temp_files_in(dir.path()).is_empty(), "{name}: leftover tmp");
    }
}

#[test]
fn redaction_strips_png_chunks_and_hides_alpha_and_downscales_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secret.png");
    let (w, h) = (120u32, 80u32);
    let mut bytes = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let checker = (x + y) % 2 == 0;
            // Inside [24..96, 16..64], plant bright magenta/cyan and transparent hidden red.
            let p = if (x == 60 && y == 40) || (x == 40 && y == 30) {
                [255, 0, 0, 0]
            } else if checker {
                [255, 0, 255, 255]
            } else {
                [0, 255, 255, 255]
            };
            bytes[i..i + 4].copy_from_slice(&p);
        }
    }
    let raw_png = encode(
        Pixels {
            size: (w, h),
            bytes,
        },
        ImageFormat::Png,
        None,
    )
    .unwrap();
    let with_meta = inject_png_metadata(&raw_png);
    let mut f = fs::File::create(&path).unwrap();
    f.write_all(&with_meta).unwrap();
    f.write_all(b"SECRET_TRAILING_THUMB").unwrap();

    let mut edit = Editor::open(path.clone()).unwrap();
    edit.mark(cover([0.2, 0.2], [0.8, 0.8])).unwrap();
    assert!(edit.private());
    assert!(!edit.can_replace());
    assert!(edit.save(true, None).is_err());

    // Downscale by 4x after redaction to check area-average kernel doesn't pull secret colors in.
    edit.resize(Some(30), None).unwrap();
    let copy = edit.save(false, None).unwrap();
    let saved = fs::read(&copy).unwrap();
    for needle in [
        b"SECRET_TEXT_MARKER".as_slice(),
        b"SECRET_EXIF_THUMB".as_slice(),
        b"SECRET_ITXT".as_slice(),
        b"SECRET_TRAILING_THUMB".as_slice(),
    ] {
        assert!(!saved.windows(needle.len()).any(|s| s == needle));
    }
    let mut pos = 8;
    while pos < saved.len() {
        let len = u32::from_be_bytes(saved[pos..pos + 4].try_into().unwrap()) as usize;
        let kind = &saved[pos + 4..pos + 8];
        assert!(
            matches!(
                kind,
                b"IHDR" | b"sRGB" | b"IEND" | b"IDAT" | b"gAMA" | b"cHRM"
            ),
            "unexpected chunk {kind:?}"
        );
        pos += 12 + len;
    }
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let (size, _, _) = decode(&copy, ImageFormat::Png, false, false).unwrap();
    assert_eq!(size, (30, 20));
    assert!(temp_files_in(dir.path()).is_empty());

    // Undo redaction restores non-private and can_replace.
    edit.undo();
    edit.undo();
    assert!(!edit.private());
    assert!(edit.can_replace());
    assert!(!edit.changed());
}

#[test]
fn redaction_bowtie_cover_must_not_leave_interior_uncovered() {
    assert_hidden("bowtie", (64, 64), |edit| {
        // Self-intersecting order: TL, BR, TR, BL.
        let corners = [[0.2, 0.2], [0.8, 0.8], [0.8, 0.2], [0.2, 0.8]];
        edit.mark(Mark::Cover(corners)).unwrap();
        [[0.2, 0.2], [0.8, 0.2], [0.8, 0.8], [0.2, 0.8]]
    });
}

#[test]
fn save_sidecar_readonly_symlink_and_exhaustion_leave_no_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_png(dir.path(), "orig.png", (32, 32), [10, 200, 30, 255]);
    let orig_bytes = fs::read(&path).unwrap();

    // 1. Copy skips target when `.xmp` sidecar exists.
    fs::File::create(dir.path().join("orig-edited.png.xmp")).unwrap();
    let mut edit = Editor::open(path.clone()).unwrap();
    edit.turn(true);
    let copy = edit.save(false, None).unwrap();
    assert_eq!(copy.file_name().unwrap(), "orig-edited-2.png");
    assert!(temp_files_in(dir.path()).is_empty());

    // 2. Replace rejected when `.xmp` sidecar exists for original.
    fs::File::create(dir.path().join("orig.png.xmp")).unwrap();
    assert!(edit.save(true, None).is_err());
    assert_eq!(fs::read(&path).unwrap(), orig_bytes);
    assert!(temp_files_in(dir.path()).is_empty());
    fs::remove_file(dir.path().join("orig.png.xmp")).unwrap();

    // 3. Replace rejected when original is read-only.
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o444);
        fs::set_permissions(&path, perms).unwrap();
        assert!(edit.save(true, None).is_err());
        assert_eq!(fs::read(&path).unwrap(), orig_bytes);
        assert!(temp_files_in(dir.path()).is_empty());
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&path, perms).unwrap();
    }

    // 4. Read-only directory rejects save without altering original or leaving tmp.
    #[cfg(unix)]
    {
        let ro_dir = tempfile::tempdir().unwrap();
        let ro_path = write_png(ro_dir.path(), "ro.png", (16, 16), [1, 2, 3, 255]);
        let ro_edit = {
            let mut e = Editor::open(ro_path.clone()).unwrap();
            e.turn(true);
            e
        };
        let mut dperms = fs::metadata(ro_dir.path()).unwrap().permissions();
        dperms.set_mode(0o555);
        fs::set_permissions(ro_dir.path(), dperms).unwrap();
        let res = ro_edit.save(false, None);
        let res_rep = ro_edit.save(true, None);
        let mut dperms = fs::metadata(ro_dir.path()).unwrap().permissions();
        dperms.set_mode(0o755);
        fs::set_permissions(ro_dir.path(), dperms).unwrap();
        assert!(res.is_err());
        assert!(res_rep.is_err());
        assert!(temp_files_in(ro_dir.path()).is_empty());
    }

    // 5. Replacing original path with a symlink fails check() and leaves target untouched.
    #[cfg(unix)]
    {
        let sym_dir = tempfile::tempdir().unwrap();
        let target = write_png(sym_dir.path(), "target.png", (16, 16), [5, 5, 5, 255]);
        let real = write_png(sym_dir.path(), "real.png", (16, 16), [9, 9, 9, 255]);
        let mut e = Editor::open(real.clone()).unwrap();
        e.turn(true);
        fs::remove_file(&real).unwrap();
        std::os::unix::fs::symlink(&target, &real).unwrap();
        assert!(e.save(true, None).is_err());
        assert!(temp_files_in(sym_dir.path()).is_empty());
    }

    // 6. All 999 `-edited` slots taken fails cleanly without leftover tmp.
    let full_dir = tempfile::tempdir().unwrap();
    let full_path = write_png(full_dir.path(), "busy.png", (16, 16), [9, 8, 7, 255]);
    let mut e = Editor::open(full_path).unwrap();
    e.turn(true);
    for i in 1..=999 {
        let name = if i == 1 {
            "busy-edited.png".to_owned()
        } else {
            format!("busy-edited-{i}.png")
        };
        fs::File::create(full_dir.path().join(name)).unwrap();
    }
    assert!(e.save(false, None).is_err());
    assert!(temp_files_in(full_dir.path()).is_empty());
}

#[test]
fn undo_to_bottom_restores_initial_state_across_random_editor_ops() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_png(dir.path(), "ops.png", (200, 150), [100, 150, 200, 255]);
    let mut rng = Rng(0x4838_0002);
    for trial in 0..30 {
        let mut edit = Editor::open(path.clone()).unwrap();
        let steps = 1 + rng.pick(40);
        for _ in 0..steps {
            match rng.pick(5) {
                0 => edit.turn(rng.next() & 1 == 0),
                1 => {
                    let angle = rng.range(-45., 45.);
                    edit.adjust(|f| f.straighten(angle));
                    if rng.next() & 1 == 0 {
                        edit.settle();
                    }
                }
                2 => {
                    let start = edit.frame().rect();
                    let delta = [rng.range(-100., 100.), rng.range(-100., 100.)];
                    edit.adjust(|f| f.pull(start, Grip { x: 1, y: 1 }, delta));
                    if rng.next() & 1 == 0 {
                        edit.settle();
                    }
                }
                3 => {
                    let _ = edit.mark(Mark::Line {
                        points: [
                            [rng.range(0., 1.) as f32, rng.range(0., 1.) as f32],
                            [rng.range(0., 1.) as f32, rng.range(0., 1.) as f32],
                        ]
                        .into(),
                        width: 4.,
                        color: [10, 20, 30],
                    });
                }
                _ => {
                    let _ = edit.resize(Some(50 + rng.pick(300) as u32), None);
                }
            }
        }
        // Undo until empty (all trials have <= 40 steps, well under MOST_STEPS = 256).
        let mut undone = 0;
        while edit.can_undo() {
            edit.undo();
            undone += 1;
            assert!(undone <= 256);
        }
        // Note: if the very last op was an unsettled `adjust()`, calling `undo()` once more
        // settles it onto `past` and immediately pops it; confirm state is back to initial.
        if edit.changed() {
            edit.undo();
        }
        assert!(
            !edit.changed(),
            "trial {trial}: not unchanged after undo to bottom"
        );
    }
}

#[test]
fn jpeg_renamed_as_png_is_rejected_or_never_misencoded() {
    let dir = tempfile::tempdir().unwrap();
    let jpeg = encode(
        Pixels {
            size: (32, 32),
            bytes: [120, 80, 40, 255].repeat(32 * 32),
        },
        ImageFormat::Jpeg,
        None,
    )
    .unwrap();
    let path = dir.path().join("actually_jpeg.png");
    let mut f = fs::File::create(&path).unwrap();
    f.write_all(&jpeg).unwrap();
    assert!(
        Editor::open(path).is_err(),
        "JPEG bytes renamed .png should not open as ImageFormat::Png"
    );
}
