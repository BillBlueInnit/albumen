//! A bounded proxy and a replayable edit history. Screen profiles never enter exported files.
#![forbid(unsafe_code)]
use crate::{
    SelfWriteSuppressor,
    batch_info::digest,
    metadata_api::{MetadataService, PlatformMetadataHooks, TagLocale, xmp_sidecar_path},
};
use albumen_decode::{DecodeRequest, DecoderRegistry};
use albumen_metadata::{
    MetadataEditRequest, MetadataHooks, MetadataWriteRequest, apply_metadata_edits_to_bytes,
};
use albumen_model::{ColorSpaceHint, ImageFormat};
use albumen_thumb::{apply_orientation_rgba_owned, resize::region_rgba};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

type Size = (u32, u32);
pub type Point = [f32; 2];
#[derive(Clone, Debug)]
pub enum Change {
    Draw(Vec<Point>),
    Redact(Point, Point),
    Crop(Point, Point),
    Resize(u32, u32),
}

#[derive(Debug, Clone)]
pub struct Pixels {
    pub size: Size,
    pub bytes: Vec<u8>,
}
#[derive(Debug)]
pub struct Editor {
    path: PathBuf,
    format: ImageFormat,
    hash: [u8; 32],
    original: Size,
    proxy: Pixels,
    changes: Vec<Change>,
    redo: Vec<Change>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Invalid or excessive image size",
    )
}
fn valid((w, h): Size) -> bool {
    w != 0 && h != 0 && w.max(h) <= 65535 && u64::from(w) * u64::from(h) <= 80_000_000
}
fn small((w, h): Size) -> Size {
    let n = f64::from(w.max(h).max(1024)) / 1024.;
    (
        (f64::from(w) / n).round().max(1.) as u32,
        (f64::from(h) / n).round().max(1.) as u32,
    )
}
fn bounds((w, h): Size, a: Point, b: Point) -> [u32; 4] {
    let axis = |i: usize, len: u32| {
        let x = (a[i].min(b[i]) * len as f32).floor() as u32;
        let end = (a[i].max(b[i]) * len as f32).ceil() as u32;
        let start = x.min(len - 1);
        (start, end.clamp(start + 1, len) - start)
    };
    let (x, rw) = axis(0, w);
    let (y, rh) = axis(1, h);
    [x, y, rw, rh]
}
impl Change {
    fn size(&self, s: Size) -> Size {
        match self {
            Self::Crop(a, b) => {
                let [_, _, w, h] = bounds(s, *a, *b);
                (w, h)
            }
            Self::Resize(w, h) => (*w, *h),
            _ => s,
        }
    }
    fn valid(&self) -> bool {
        let ok = |a: &Point| a.iter().all(|x| (0.0..=1.0).contains(x));
        match self {
            Self::Draw(points) => {
                !points.is_empty() && points.len() <= 8192 && points.iter().all(ok)
            }
            Self::Redact(a, b) | Self::Crop(a, b) => ok(a) && ok(b) && a[0] != b[0] && a[1] != b[1],
            Self::Resize(w, h) => valid((*w, *h)),
        }
    }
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
    fn draw(&mut self, points: &[Point]) {
        let (w, h) = self.size;
        let point = |p: Point| {
            (
                (p[0] * (w - 1) as f32).round() as i32,
                (p[1] * (h - 1) as f32).round() as i32,
            )
        };
        let r = (w.min(h) as i32 / 180).max(1);
        let (mut x, mut y) = point(points[0]);
        for p in points {
            let (a, b) = point(*p);
            let dx = (a - x).abs();
            let dy = -(b - y).abs();
            let sx = (a - x).signum();
            let sy = (b - y).signum();
            let mut err = dx + dy;
            loop {
                for j in (y - r).max(0)..=(y + r).min(h as i32 - 1) {
                    let d = f64::from(r * r - (j - y) * (j - y)).sqrt() as i32;
                    for i in (x - d).max(0)..=(x + d).min(w as i32 - 1) {
                        let start = (j as usize * w as usize + i as usize) * 4;
                        self.bytes[start..start + 4].copy_from_slice(&[233, 51, 38, 255]);
                    }
                }
                if x == a && y == b {
                    break;
                }
                let e = 2 * err;
                if e >= dy {
                    err += dy;
                    x += sx
                }
                if e <= dx {
                    err += dx;
                    y += sy
                }
            }
        }
    }
    fn apply(&mut self, c: &Change, size: Size) -> io::Result<()> {
        let (w, h) = self.size;
        match c {
            Change::Crop(a, b) => self.resize(bounds(self.size, *a, *b), size)?,
            Change::Resize(..) => self.resize([0, 0, w, h], size)?,
            Change::Draw(points) => self.draw(points),
            Change::Redact(a, b) => {
                let [x, y, rw, rh] = bounds(self.size, *a, *b);
                for row in y..y + rh {
                    let offset = ((row * w + x) * 4) as usize;
                    for pixel in self.bytes[offset..offset + rw as usize * 4]
                        .as_chunks_mut::<4>()
                        .0
                    {
                        pixel.copy_from_slice(&[0, 0, 0, 255]);
                    }
                }
            }
        }
        Ok(())
    }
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
        req.short_edge = Some(1024);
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
        let (original, proxy, _) = decode(&path, format, true, false)?;
        Ok(Self {
            path,
            hash,
            format,
            original,
            proxy,
            changes: vec![],
            redo: vec![],
        })
    }
    pub fn size(&self) -> Size {
        self.changes.iter().fold(self.original, |s, c| c.size(s))
    }
    pub fn can_undo(&self) -> bool {
        !self.changes.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn private(&self) -> bool {
        self.changes.iter().any(|c| matches!(c, Change::Redact(..)))
    }
    pub fn can_replace(&self) -> bool {
        !self.private() && matches!(self.format, ImageFormat::Jpeg | ImageFormat::Png)
    }
    pub fn push(&mut self, c: Change) -> io::Result<()> {
        if !c.valid() || self.changes.len() >= 128 {
            return Err(invalid());
        }
        self.changes.push(c);
        self.redo.clear();
        Ok(())
    }
    pub fn undo(&mut self) {
        if let Some(c) = self.changes.pop() {
            self.redo.push(c)
        }
    }
    pub fn redo(&mut self) {
        if let Some(c) = self.redo.pop() {
            self.changes.push(c)
        }
    }
    fn render(&self, mut p: Pixels, proxy: bool) -> io::Result<Pixels> {
        let mut size = self.original;
        for c in &self.changes {
            size = c.size(size);
            p.apply(c, if proxy { small(size) } else { size })?;
        }
        Ok(p)
    }
    pub fn preview(&self) -> io::Result<Pixels> {
        let mut p = self.render(self.proxy.clone(), true)?;
        albumen_thumb::color::to_display(&mut p.bytes, None, ColorSpaceHint::Srgb);
        Ok(p)
    }
    fn check(&self) -> io::Result<()> {
        if fingerprint(&self.path)? != self.hash {
            return Err(io::Error::other("Original changed"));
        }
        Ok(())
    }
    pub fn save(&self, replace: bool) -> io::Result<PathBuf> {
        if !self.can_undo() || replace && !self.can_replace() {
            return Err(invalid());
        }
        self.check()?;
        let (size, mut pixels, profile) = decode(&self.path, self.format, false, self.private())?;
        if size != self.original {
            return Err(invalid());
        }
        if self.private() {
            // Composite before any resize so hidden RGB cannot bleed into the mask.
            for p in pixels.bytes.as_chunks_mut::<4>().0 {
                let alpha = u16::from(p[3]);
                for c in &mut p[..3] {
                    *c = ((u16::from(*c) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
                }
                p[3] = 255;
            }
        }
        let pixels = self.render(pixels, false)?;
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

/// RGB bars and a white luminance trace. Ignore transparent pixels.
pub fn histogram(bytes: &[u8]) -> Vec<u8> {
    let mut bins = [[0u32; 4]; 256];
    let step = (bytes.len() / 4).div_ceil(250_000).max(1);
    for p in bytes
        .as_chunks::<4>()
        .0
        .iter()
        .step_by(step)
        .filter(|p| p[3] > 0)
    {
        let [r, g, b] = [p[0] as usize, p[1] as usize, p[2] as usize];
        for (i, v) in [r, g, b, (54 * r + 183 * g + 19 * b + 128) / 256]
            .into_iter()
            .enumerate()
        {
            bins[v][i] += 1;
        }
    }
    let peak = f64::from(*bins.iter().flatten().max().unwrap_or(&0))
        .ln_1p()
        .max(0.01);
    let mut out = [22, 24, 28, 255].repeat(256 * 80);
    for (x, bin) in bins.iter().enumerate() {
        for (i, n) in bin.iter().enumerate() {
            if *n == 0 {
                continue;
            }
            let h = (f64::from(*n).ln_1p() * 79. / peak).ceil() as usize;
            if i == 3 {
                let off = ((79 - h) * 256 + x) * 4;
                out[off..off + 3].fill(255)
            } else {
                for y in 80 - h..80 {
                    out[(y * 256 + x) * 4 + i] = 210
                }
            }
        }
    }
    out
}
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
    #[test]
    fn redaction_is_flat_opaque_and_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path());
        let original = fs::read(&path).unwrap();
        let mut edit = Editor::open(path.clone()).unwrap();
        edit.push(Change::Redact([0.25, 0.25], [0.75, 0.75]))
            .unwrap();
        assert!(edit.save(true).is_err());
        let copy = edit.save(false).unwrap();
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
        assert_ne!(edit.save(false).unwrap(), copy);
        assert_eq!(original, fs::read(path).unwrap());
    }
    #[test]
    fn replay_and_guard_changed_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path());
        let mut e = Editor::open(path.clone()).unwrap();
        assert!(e.push(Change::Resize(u32::MAX, 500)).is_err());
        e.push(Change::Draw(vec![[0., 0.], [1., 1.]])).unwrap();
        e.push(Change::Crop([0., 0.], [0.5, 1.])).unwrap();
        e.push(Change::Resize(72, 16)).unwrap();
        e.undo();
        assert_eq!(e.size(), (24, 32));
        e.redo();
        assert_eq!(
            decode(&e.save(false).unwrap(), ImageFormat::Png, false, false)
                .unwrap()
                .0,
            (72, 16)
        );
        fs::File::create(&path)
            .unwrap()
            .write_all(b"newer photo")
            .unwrap();
        assert!(e.save(true).is_err());
        assert_eq!(fs::read(path).unwrap(), b"newer photo");
    }
}
