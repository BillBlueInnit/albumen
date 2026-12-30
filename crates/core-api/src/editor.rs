//! Edits a copy of a photo without touching the original until it is saved.
//!
//! The screen shows a smaller copy (`Canvas`) behind a frame that only exists as numbers
//! (`Frame`). Saving decodes the original again and applies all of it once. Screen profiles
//! never enter exported files.
#![forbid(unsafe_code)]
use crate::{
    SelfWriteSuppressor,
    batch_info::digest,
    metadata_api::{
        MetadataService, PlatformMetadataHooks, TagLocale, keep_time, time_to_keep,
        xmp_sidecar_path,
    },
};
use albumen_db::LibraryDb;
use albumen_decode::{DecodeRequest, DecoderRegistry};
use albumen_metadata::{
    MetadataEditRequest, MetadataHooks, MetadataWriteRequest, RotationStep,
    apply_metadata_edits_to_bytes, writer::rotate_file_orientation,
};
use albumen_model::{ColorSpaceHint, ContentHash, ImageFormat};
use albumen_thumb::{apply_orientation_rgba_owned, resize::region_rgba};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

type Size = (u32, u32);
/// A place on a picture, from 0 to 1 in both directions.
pub type Point = [f32; 2];

/// Longer side of the copy that is shown while editing.
const PROXY: u32 = 2048;
const MOST_STEPS: usize = 256;
const MOST_SIDE: u32 = 65_535;
const MOST_PIXELS: u64 = 80_000_000;

#[derive(Debug, Clone)]
pub struct Pixels {
    pub size: Size,
    pub bytes: Vec<u8>,
}

/// Everything that was changed. It is applied to the original in one go, so changing the frame
/// ten times costs no more quality than once.
#[derive(Clone, Debug, PartialEq)]
struct State {
    frame: Frame,
    /// Size of the result relative to the kept part.
    scale: f64,
    marks: Vec<Mark>,
}

#[derive(Debug, Clone)]
pub struct Editor {
    path: PathBuf,
    format: ImageFormat,
    hash: [u8; 32],
    original: Size,
    /// In the colors of the screen.
    proxy: Arc<Pixels>,
    state: State,
    past: Vec<State>,
    future: Vec<State>,
    /// The state before the pointer went down.
    held: Option<State>,
}

/// The photo with everything that is drawn on it, to be rendered on a worker.
#[derive(Debug, Clone)]
pub struct Canvas {
    proxy: Arc<Pixels>,
    marks: Vec<Mark>,
    scale: f32,
}

impl Canvas {
    pub fn render(self) -> Pixels {
        let mut pixels = Arc::unwrap_or_clone(self.proxy);
        for mut mark in self.marks {
            if let Mark::Line { color, .. } = &mut mark {
                let mut ink = [color[0], color[1], color[2], 255];
                albumen_thumb::color::to_display(&mut ink, None, ColorSpaceHint::Srgb);
                color.copy_from_slice(&ink[..3]);
            }
            mark.draw(&mut pixels, self.scale);
        }
        pixels
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Invalid or excessive image size",
    )
}
fn valid((w, h): Size) -> bool {
    w != 0 && h != 0 && w.max(h) <= MOST_SIDE && u64::from(w) * u64::from(h) <= MOST_PIXELS
}
/// The side to compare two sizes of a photo by. The other one of a narrow photo is rounded.
fn longer((w, h): Size) -> f32 {
    w.max(h) as f32
}
fn small((w, h): Size) -> Size {
    let n = f64::from(w.max(h).max(PROXY)) / f64::from(PROXY);
    (
        (f64::from(w) / n).round().max(1.) as u32,
        (f64::from(h) / n).round().max(1.) as u32,
    )
}

impl Pixels {
    fn resize(&mut self, rect: [u32; 4], size: Size) -> io::Result<()> {
        let [x, y, w, h] = rect;
        if rect == [0, 0, self.size.0, self.size.1] && size == self.size {
            return Ok(());
        }
        let (tw, th) = size;
        self.bytes = if tw <= w && th <= h {
            region_rgba(self.size, &self.bytes, rect, size).map_err(|_| invalid())?
        } else {
            let mut out = vec![0; tw as usize * th as usize * 4];
            let axis = |pos: u32, length: u32, to: u32| {
                let value = ((pos as f64 + 0.5) * length as f64 / to as f64 - 0.5)
                    .clamp(0., (length - 1) as f64);
                (
                    value as u32,
                    (value as u32 + 1).min(length - 1),
                    value.fract(),
                )
            };
            for j in 0..th {
                let (y0, y1, t) = axis(j, h, th);
                for i in 0..tw {
                    let (x0, x1, u) = axis(i, w, tw);
                    for c in 0..4 {
                        let sample = |a: u32, b: u32| {
                            self.bytes[(((y + b) * self.size.0 + x + a) * 4 + c) as usize] as f64
                        };
                        let row = |b| sample(x0, b) * (1. - u) + sample(x1, b) * u;
                        out[((j * tw + i) * 4 + c) as usize] =
                            (row(y0) * (1. - t) + row(y1) * t).round() as u8;
                    }
                }
            }
            out
        };
        self.size = size;
        Ok(())
    }
}
fn content_hash(path: &Path) -> Option<ContentHash> {
    let size = fs::metadata(path).ok()?.len();
    albumen_scan::compute_content_hash(path, size, false).ok()
}
fn fingerprint(path: &Path) -> io::Result<[u8; 32]> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid());
    }
    digest(path).map_err(|_| io::Error::other("Cannot verify original"))
}
fn decode(
    path: &Path,
    format: ImageFormat,
    proxy: bool,
    private: bool,
) -> io::Result<(Size, Pixels, Option<Vec<u8>>)> {
    let mut req = DecodeRequest::from_path(path.to_owned(), format, 80_000_000);
    if proxy && format == ImageFormat::Jpeg {
        req.short_edge = Some(PROXY * 3 / 4);
        req.bytes = albumen_scan::read_local_file(path, 128 << 20)
            .ok()
            .flatten();
    }
    let image = DecoderRegistry::default_registry()
        .decode(&req)
        .map_err(io::Error::other)?;
    drop(req);
    let mut full = image.source_size;
    if image.orientation.swaps_axes() {
        full = (full.1, full.0)
    }
    if !valid(full) {
        return Err(invalid());
    }
    let (w, h, bytes) =
        apply_orientation_rgba_owned(image.width, image.height, image.rgba, image.orientation)
            .map_err(io::Error::other)?;
    let mut pixels = Pixels {
        size: (w, h),
        bytes,
    };
    if proxy {
        pixels.resize([0, 0, w, h], small((w, h)))?
    } else if pixels.size != full {
        return Err(invalid());
    }
    let icc = image.icc_profile.as_deref();
    let preserve = !proxy && !private && icc.is_some_and(albumen_thumb::color::valid_rgb);
    if !preserve {
        albumen_thumb::to_srgb_rgba(&mut pixels.bytes, icc, image.color_hint);
    }
    Ok((full, pixels, icc.filter(|_| preserve).map(<[u8]>::to_vec)))
}
impl Editor {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let hash = fingerprint(&path)?;
        let format = ImageFormat::from_extension(
            path.extension()
                .and_then(|x| x.to_str())
                .unwrap_or_default(),
        );
        let (original, mut proxy, _) = decode(&path, format, true, false)?;
        albumen_thumb::color::to_display(&mut proxy.bytes, None, ColorSpaceHint::Srgb);
        Ok(Self {
            path,
            hash,
            format,
            original,
            proxy: Arc::new(proxy),
            state: State {
                frame: Frame::whole(original),
                scale: 1.,
                marks: vec![],
            },
            past: vec![],
            future: vec![],
            held: None,
        })
    }

    pub const fn original(&self) -> Size {
        self.original
    }
    pub const fn frame(&self) -> &Frame {
        &self.state.frame
    }
    /// Size of the photo that would be saved. The kept part can grow after a size was chosen
    /// for it, and the result stops at the largest that can be saved.
    pub fn size(&self) -> Size {
        let (w, h) = self.scaled(self.state.scale);
        if valid((w, h)) {
            return (w, h);
        }
        let (w, h) = (f64::from(w), f64::from(h));
        let most = (MOST_PIXELS as f64 / (w * h))
            .sqrt()
            .min(f64::from(MOST_SIDE) / w.max(h));
        let side = |v: f64| (v * most).floor().max(1.) as u32;
        (side(w), side(h))
    }
    fn scaled(&self, scale: f64) -> Size {
        let (w, h) = self.state.frame.size();
        let side = |v: u32| (f64::from(v) * scale).round().clamp(0., 1e9) as u32;
        (side(w).max(1), side(h).max(1))
    }
    pub fn can_undo(&self) -> bool {
        !self.past.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }
    /// Whether saving would give another photo. Four quarter turns do not.
    pub fn changed(&self) -> bool {
        !self.state.marks.is_empty()
            || self.state.scale != 1.
            || self.state.frame != Frame::whole(self.original)
    }
    /// Something is covered, so nothing of the original may get into the new file.
    pub fn private(&self) -> bool {
        self.state.marks.iter().any(|m| matches!(m, Mark::Cover(_)))
    }
    pub fn can_replace(&self) -> bool {
        self.lossless_turns().is_some()
            || !self.private() && matches!(self.format, ImageFormat::Jpeg | ImageFormat::Png)
    }
    /// Quarter turns to the right, if there is nothing else and the file can store them
    /// without touching a pixel. A PNG loses nothing when it is written again, and few
    /// programs look for a direction in one.
    pub fn lossless_turns(&self) -> Option<u8> {
        let mut turned = Frame::whole(self.original);
        for _ in 0..self.state.frame.turns() {
            turned.turn(true);
        }
        let only = self.state.marks.is_empty()
            && self.state.scale == 1.
            && self.state.frame.turns() != 0
            && self.state.frame == turned;
        (only && matches!(self.format, ImageFormat::Jpeg | ImageFormat::WebP))
            .then(|| self.state.frame.turns())
    }

    fn change(&mut self, to: State) {
        if to != self.state {
            let before = std::mem::replace(&mut self.state, to);
            self.remember(before);
        }
    }
    fn remember(&mut self, before: State) {
        if self.past.len() == MOST_STEPS {
            self.past.remove(0);
        }
        self.past.push(before);
        self.future.clear();
    }

    /// Changes the frame while the pointer is down. All of it is one step to undo.
    pub fn adjust(&mut self, change: impl FnOnce(&mut Frame)) {
        if self.held.is_none() {
            self.held = Some(self.state.clone());
        }
        change(&mut self.state.frame);
    }
    /// The pointer was let go.
    pub fn settle(&mut self) {
        if let Some(before) = self.held.take()
            && before != self.state
        {
            self.remember(before);
        }
    }
    pub fn turn(&mut self, clockwise: bool) {
        self.settle();
        let mut next = self.state.clone();
        next.frame.turn(clockwise);
        self.change(next);
    }
    pub fn mark(&mut self, mark: Mark) -> io::Result<()> {
        if !mark.valid() || self.state.marks.len() >= 1024 {
            return Err(invalid());
        }
        self.settle();
        let mut next = self.state.clone();
        next.marks.push(mark);
        self.change(next);
        Ok(())
    }
    /// Makes the result `width` or `height` pixels large. The other side follows.
    pub fn resize(&mut self, width: Option<u32>, height: Option<u32>) -> io::Result<()> {
        let (w, h) = self.state.frame.size();
        let scale = match (width, height) {
            (Some(width), _) => f64::from(width) / f64::from(w),
            (_, Some(height)) => f64::from(height) / f64::from(h),
            _ => 1.,
        };
        if scale <= 0. || !valid(self.scaled(scale)) {
            return Err(invalid());
        }
        self.settle();
        let mut next = self.state.clone();
        next.scale = scale;
        self.change(next);
        Ok(())
    }
    /// Returns whether something drawn came or went, so that the canvas has to be rendered.
    pub fn undo(&mut self) -> bool {
        self.settle();
        let Some(state) = self.past.pop() else {
            return false;
        };
        let now = std::mem::replace(&mut self.state, state);
        let redraw = now.marks != self.state.marks;
        self.future.push(now);
        redraw
    }
    /// Like [`Self::undo`], in the other direction.
    pub fn redo(&mut self) -> bool {
        self.settle();
        let Some(state) = self.future.pop() else {
            return false;
        };
        let now = std::mem::replace(&mut self.state, state);
        let redraw = now.marks != self.state.marks;
        self.past.push(now);
        redraw
    }

    pub fn canvas(&self) -> Canvas {
        Canvas {
            proxy: Arc::clone(&self.proxy),
            marks: self.state.marks.clone(),
            scale: longer(self.proxy.size) / longer(self.original),
        }
    }
    /// `picture`, a render of the canvas, as it lies behind the frame, and its size in pixels
    /// of the original. For renderers that cannot turn a picture.
    pub fn turned(&self, picture: &Pixels, most: u32) -> (Pixels, [f32; 2]) {
        let (pixels, size) = picture.turned(&self.state.frame, most);
        let by = longer(self.original) / longer(picture.size);
        (pixels, size.map(|v| v as f32 * by))
    }

    fn render(&self, mut pixels: Pixels) -> io::Result<Pixels> {
        for mark in &self.state.marks {
            mark.draw(&mut pixels, 1.);
        }
        pixels.keep(&self.state.frame, self.size())
    }
    fn check(&self) -> io::Result<()> {
        if fingerprint(&self.path)? != self.hash {
            return Err(io::Error::other("Original changed"));
        }
        Ok(())
    }
    /// Writes a new photo next to the original, or replaces that. With the `library` that the
    /// photo is in, a replaced one stays a favorite.
    pub fn save(&self, replace: bool, library: Option<&mut LibraryDb>) -> io::Result<PathBuf> {
        if !self.changed() || replace && !self.can_replace() || !valid(self.size()) {
            return Err(invalid());
        }
        if !replace {
            let time = time_to_keep(&self.path).filter(|_| !self.private());
            let copy = self.write(false)?;
            // Without a date of its own, it belongs next to the original.
            keep_time(&copy, time);
            return Ok(copy);
        }
        let time = time_to_keep(&self.path);
        let before = content_hash(&self.path);
        if let Some(turns) = self.lossless_turns() {
            self.check()?;
            let step = match turns {
                1 => RotationStep::Cw90,
                2 => RotationStep::Rotate180,
                _ => RotationStep::Ccw90,
            };
            let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));
            rotate_file_orientation(&self.path, self.format, step, false, &hooks)
                .map_err(io::Error::other)?;
        } else {
            self.write(true)?;
        }
        keep_time(&self.path, time);
        if let Some(library) = library
            && let (Some(before), Some(after)) = (before, content_hash(&self.path))
            && before != after
        {
            library
                .rekey_content_hash(before, after)
                .map_err(io::Error::other)?;
        }
        Ok(self.path.clone())
    }

    fn write(&self, replace: bool) -> io::Result<PathBuf> {
        self.check()?;
        let (size, mut pixels, profile) = decode(&self.path, self.format, false, self.private())?;
        if size != self.original {
            return Err(invalid());
        }
        if self.private() {
            // Composite before anything is sampled, so no hidden color can get into the cover.
            for p in pixels.bytes.as_chunks_mut::<4>().0 {
                let alpha = u16::from(p[3]);
                for c in &mut p[..3] {
                    *c = ((u16::from(*c) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
                }
                p[3] = 255;
            }
        }
        let pixels = self.render(pixels)?;
        let format = if replace {
            self.format
        } else {
            ImageFormat::Png
        };
        let bytes = encode(pixels, format, profile)?;
        let bytes = if self.private() {
            bytes
        } else {
            with_tags(&self.path, self.format, format, bytes)
        };
        let dir = self.path.parent().ok_or_else(invalid)?;
        let mut tmp = None;
        for i in 0..100 {
            let file = dir.join(format!(".albumen-{}-{i}.tmp", std::process::id()));
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&file) {
                Ok(handle) => {
                    tmp = Some((Staged(file), handle));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        let (staged, mut handle) = tmp.ok_or_else(invalid)?;
        handle.write_all(&bytes)?;
        handle.sync_all()?;
        drop(handle);
        use sha2::{Digest, Sha256};
        let expected: [u8; 32] = Sha256::digest(&bytes).into();
        drop(bytes);
        if fingerprint(&staged.0)? != expected {
            return Err(io::Error::other("Write verification failed"));
        }
        self.check()?;
        if replace {
            if xmp_sidecar_path(&self.path).try_exists()?
                || fs::metadata(&self.path)?.permissions().readonly()
            {
                return Err(invalid());
            }
            let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));
            hooks
                .replace_atomic(&self.path, &staged.0)
                .map_err(io::Error::other)?;
            return Ok(self.path.clone());
        }
        let stem = self.path.file_stem().ok_or_else(invalid)?;
        for i in 1..=999 {
            let mut name = stem.to_owned();
            name.push(if i == 1 {
                "-edited.png".to_owned()
            } else {
                format!("-edited-{i}.png")
            });
            let target = dir.join(name);
            if xmp_sidecar_path(&target).try_exists()?
                || target.with_extension("xmp").try_exists()?
            {
                continue;
            }
            match fs::hard_link(&staged.0, &target) {
                Ok(()) => return Ok(target),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(invalid())
    }
}
struct Staged(PathBuf);
impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn encode(p: Pixels, format: ImageFormat, profile: Option<Vec<u8>>) -> io::Result<Vec<u8>> {
    let (w, h) = p.size;
    if format == ImageFormat::Jpeg {
        let mut bytes =
            albumen_thumb::encode_srgb_jpeg(w, h, &p.bytes, 96).map_err(io::Error::other)?;
        if let Some(icc) = profile {
            let count = icc.len().div_ceil(65519);
            if count > 255 {
                return Err(invalid());
            }
            let mut markers = Vec::new();
            for (i, chunk) in icc.chunks(65519).enumerate() {
                markers.extend([0xff, 0xe2]);
                markers.extend(((chunk.len() + 16) as u16).to_be_bytes());
                markers.extend(b"ICC_PROFILE\0");
                markers.extend([i as u8 + 1, count as u8]);
                markers.extend(chunk);
            }
            bytes.splice(2..2, markers);
        }
        return Ok(bytes);
    }
    let mut bytes = vec![];
    let mut info = png::Info::with_size(w, h);
    info.icc_profile = profile.map(Into::into);
    let srgb = info.icc_profile.is_none();
    let mut encoder = png::Encoder::with_info(&mut bytes, info).map_err(io::Error::other)?;
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if srgb {
        encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    }
    let mut writer = encoder.write_header().map_err(io::Error::other)?;
    writer
        .write_image_data(&p.bytes)
        .map_err(io::Error::other)?;
    writer.finish().map_err(io::Error::other)?;
    Ok(bytes)
}
fn with_tags(path: &Path, source: ImageFormat, target: ImageFormat, bytes: Vec<u8>) -> Vec<u8> {
    let Ok(meta) = MetadataService::load_snapshot(path, source, None, false, TagLocale::En, None)
    else {
        return bytes;
    };
    let edits: Vec<_> = meta
        .fields
        .into_iter()
        .filter(|f| {
            !f.value.is_empty()
                && matches!(
                    f.tag_id.as_str(),
                    "ifd0.image_description"
                        | "ifd0.artist"
                        | "ifd0.copyright"
                        | "exif.date_time_original"
                )
        })
        .map(|f| MetadataWriteRequest {
            ifd_path: f.ifd_path,
            value: Some(f.value),
        })
        .collect();
    if edits.is_empty() {
        return bytes;
    }
    let request = MetadataEditRequest {
        edits,
        xmp_packet: None,
        is_cloud_placeholder: false,
    };
    apply_metadata_edits_to_bytes(&bytes, target, &request).unwrap_or(bytes)
}

#[cfg(test)]
mod audit_tests;
mod frame;
mod histogram;
mod marks;
mod sample;
pub use frame::{Frame, Grip, Rect};
pub use histogram::{Histogram, histogram};
pub use marks::{Mark, smooth};

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(dir: &Path) -> PathBuf {
        let path = dir.join("image.png");
        let mut pixels = Pixels {
            size: (48, 32),
            bytes: [250, 108, 65, 255].repeat(48 * 32),
        };
        pixels.bytes[3] = 0;
        let bytes = encode(pixels, ImageFormat::Png, None).unwrap();
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(&bytes).unwrap();
        f.write_all(b"private-embedded-thumbnail").unwrap();
        path
    }
    fn cover(from: Point, to: Point) -> Mark {
        Mark::Cover([from, [to[0], from[1]], to, [from[0], to[1]]])
    }
    #[test]
    fn redaction_is_flat_opaque_and_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path());
        let original = fs::read(&path).unwrap();
        let mut edit = Editor::open(path.clone()).unwrap();
        edit.mark(cover([0.25, 0.25], [0.75, 0.75])).unwrap();
        assert!(edit.save(true, None).is_err());
        let copy = edit.save(false, None).unwrap();
        let bytes = fs::read(&copy).unwrap();
        assert!(!bytes.windows(7).any(|s| s == b"private"));
        let mut pos = 8;
        while pos < bytes.len() {
            let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            assert!(matches!(
                &bytes[pos + 4..pos + 8],
                b"IHDR" | b"sRGB" | b"IEND" | b"IDAT" | b"gAMA" | b"cHRM"
            ));
            pos += 12 + len;
        }
        let (_, pixels, _) = decode(&copy, ImageFormat::Png, false, false).unwrap();
        assert!(pixels.bytes.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        for y in 8..24 {
            for x in 12..36 {
                let i = (y * 48 + x) * 4;
                assert_eq!(&pixels.bytes[i..i + 4], &[0, 0, 0, 255]);
            }
        }
        assert_ne!(edit.save(false, None).unwrap(), copy);
        assert_eq!(original, fs::read(path).unwrap());
    }
    #[test]
    fn a_cover_stays_on_its_place_through_every_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path());
        let mut edit = Editor::open(path).unwrap();
        // Drawn on a turned and cut photo, over everything that can be seen of it.
        edit.turn(true);
        edit.adjust(|f| f.straighten(20.));
        edit.settle();
        let corner = |x, y| edit.frame().place([x, y]);
        let mark = Mark::Cover([
            corner(0., 0.),
            corner(1., 0.),
            corner(1., 1.),
            corner(0., 1.),
        ]);
        edit.mark(mark).unwrap();
        edit.resize(Some(90), None).unwrap();
        let copy = edit.save(false, None).unwrap();
        let (size, pixels, _) = decode(&copy, ImageFormat::Png, false, false).unwrap();
        assert_eq!((size, size.0), (edit.size(), 90));
        assert!(
            pixels
                .bytes
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [0, 0, 0, 255]),
            "nothing of the photo is left at the edges"
        );
    }
    #[test]
    fn steps_can_be_taken_back_and_a_changed_original_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path());
        let mut e = Editor::open(path.clone()).unwrap();
        assert!(!e.changed() && e.save(false, None).is_err());
        assert!(e.resize(Some(u32::MAX), None).is_err());
        assert!(e.resize(Some(0), None).is_err());
        let line = |x| Mark::Line {
            points: [[0., 0.], [x, 1.]].into(),
            width: 2.,
            color: [233, 51, 38],
        };
        assert!(e.mark(line(f32::NAN)).is_err() && !e.can_undo());
        e.mark(line(1.)).unwrap();
        // A drag is one step, however often the pointer moved.
        let start = e.frame().rect();
        for x in 1..=24 {
            e.adjust(|f| f.pull(start, Grip { x: 1, y: 0 }, [-f64::from(x), 0.]));
        }
        e.settle();
        assert_eq!(e.size(), (24, 32));
        e.resize(Some(72), None).unwrap();
        assert_eq!(e.size(), (72, 96));
        e.undo();
        assert_eq!(e.size(), (24, 32));
        e.undo();
        assert_eq!(e.size(), (48, 32));
        e.redo();
        e.redo();
        assert_eq!(
            decode(
                &e.save(false, None).unwrap(),
                ImageFormat::Png,
                false,
                false
            )
            .unwrap()
            .0,
            (72, 96)
        );
        for _ in 0..3 {
            e.undo();
        }
        assert!(!e.can_undo() && !e.changed());
        for _ in 0..4 {
            e.turn(true);
        }
        assert!(e.can_undo() && !e.changed(), "four turns change nothing");
        e.turn(true);
        fs::File::create(&path)
            .unwrap()
            .write_all(b"newer photo")
            .unwrap();
        assert!(e.save(true, None).is_err());
        assert_eq!(fs::read(path).unwrap(), b"newer photo");
    }

    #[test]
    fn turning_a_jpeg_keeps_its_pixels_its_time_and_the_favorite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.jpg");
        let pixels: Vec<u8> = (0..48 * 32)
            .flat_map(|i| [(i % 251) as u8, (i / 7) as u8, 90, 255])
            .collect();
        let bytes = albumen_thumb::encode_srgb_jpeg(48, 32, &pixels, 90).unwrap();
        fs::File::create(&path).unwrap().write_all(&bytes).unwrap();
        let taken =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(taken).unwrap();
        drop(file);
        let mut library =
            LibraryDb::open(&dir.path().join("library.db"), &dir.path().join("backups")).unwrap();
        library
            .set_favorite(content_hash(&path).unwrap(), true, 0)
            .unwrap();
        let stored = |path: &Path| {
            let request = DecodeRequest::from_path(path.to_owned(), ImageFormat::Jpeg, 1 << 20);
            DecoderRegistry::default_registry()
                .decode(&request)
                .unwrap()
        };
        let original = stored(&path).rgba;
        for (turns, tag) in [(1, 6), (1, 3), (3, 6), (2, 8)] {
            let mut edit = Editor::open(path.clone()).unwrap();
            for _ in 0..turns {
                edit.turn(true);
            }
            assert_eq!(edit.lossless_turns(), Some(turns));
            edit.save(true, Some(&mut library)).unwrap();
            let now = stored(&path);
            assert_eq!(now.orientation.as_u8(), tag);
            assert_eq!(now.rgba, original, "not a single pixel is written again");
            assert!(library.is_favorite(content_hash(&path).unwrap()).unwrap());
        }
        let away = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(away.duration_since(taken).unwrap().as_secs() < 60);
        // Anything else is a new picture, and still the same favorite at the same time.
        let mut edit = Editor::open(path.clone()).unwrap();
        edit.turn(true);
        edit.resize(Some(16), None).unwrap();
        assert_eq!(edit.lossless_turns(), None);
        edit.save(true, Some(&mut library)).unwrap();
        assert!(library.is_favorite(content_hash(&path).unwrap()).unwrap());
        let away = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(away.duration_since(taken).unwrap().as_secs() < 60);
    }
}
