//! Lightweight, pure-Rust image header probe used to estimate decode memory
//! from declared pixel dimensions and format without decoding or reading the
//! entire file into memory.
//!
//! All reads are strictly bounded and seek over large payloads (`IDAT`, `APP1`,
//! `EXIF`, `ICCP`, `mdat`), so probing is safe before `poison.journal` guards
//! and never invokes system codecs.

use std::io::{self, Cursor, Read, Seek, SeekFrom};

use albumen_model::ImageFormat;

const MAX_PNG_CHUNKS: usize = 32;
const MAX_WEBP_CHUNKS: usize = 16;
const MAX_JPEG_MARKERS: usize = 256;
const MAX_ISO_BOXES: usize = 64;
const MAX_ISO_ITEMS: usize = 4096;
const MAX_IPRP_BYTES: usize = 2 * 1024 * 1024;
const JPEG_BUF_LEN: usize = 4096;

/// Header metadata needed to estimate peak decode memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageHeader {
    /// Format detected from container magic bytes.
    pub format: ImageFormat,
    /// Stored image width in pixels (before EXIF orientation).
    pub width: u32,
    /// Stored image height in pixels (before EXIF orientation).
    pub height: u32,
    /// PNG uses Adam7 interlacing (forces full-frame buffering).
    pub interlaced: bool,
    /// PNG declares HDR `cICP` PQ or HLG transfer (forces `into_sdr`).
    pub hdr_cicp: bool,
    /// PNG bit depth is greater than 8 (e.g. 16-bit samples).
    pub bit_depth_gt8: bool,
    /// WebP uses lossless `VP8L` (higher peak inside `image-webp`).
    pub webp_lossless: bool,
    /// Image advertises an alpha channel (PNG/WebP).
    pub has_alpha: bool,
    /// JPEG uses a non-baseline/non-sequential SOF (e.g. progressive `SOF2`).
    pub progressive: bool,
    /// ISOBMFF primary item declares HDR transfer (PQ/HLG).
    pub hdr_transfer: bool,
}

impl ImageHeader {
    /// Total pixel count using `u64` math so 32-bit targets never overflow.
    pub const fn pixels(&self) -> u64 {
        (self.width as u64).saturating_mul(self.height as u64)
    }

    fn simple(format: ImageFormat, width: u32, height: u32) -> Self {
        Self {
            format,
            width,
            height,
            interlaced: false,
            hdr_cicp: false,
            bit_depth_gt8: false,
            webp_lossless: false,
            has_alpha: false,
            progressive: false,
            hdr_transfer: false,
        }
    }
}

/// Probes image format, dimensions, and memory-relevant coding flags from an
/// in-memory slice (or header prefix).
pub fn probe_image_header_bytes(bytes: &[u8]) -> Option<ImageHeader> {
    probe_image_header(&mut Cursor::new(bytes))
}

/// Probes image format, dimensions, and memory-relevant coding flags from a
/// seekable stream starting at byte 0. Never decodes pixels or reads large
/// payload chunks (`mdat`, `IDAT`, `EXIF`, `ICCP`).
pub fn probe_image_header<R: Read + Seek>(reader: &mut R) -> Option<ImageHeader> {
    let mut buf = [0u8; JPEG_BUF_LEN];
    let n = read_up_to(reader, &mut buf).ok()?;
    let prefix = &buf[..n];

    if prefix.len() >= 8 && prefix[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        let mut stream = BufStream::from_buf(reader, buf, 8, n);
        return parse_png(&mut stream);
    }
    if prefix.len() >= 2 && prefix[..2] == [0xFF, 0xD8] {
        let mut stream = BufStream::from_buf(reader, buf, 2, n);
        return parse_jpeg(&mut stream);
    }
    if prefix.len() >= 12 && &prefix[..4] == b"RIFF" && &prefix[8..12] == b"WEBP" {
        let mut stream = BufStream::from_buf(reader, buf, 12, n);
        return parse_webp(&mut stream);
    }
    if prefix.len() >= 6 && (&prefix[..6] == b"GIF87a" || &prefix[..6] == b"GIF89a") {
        let mut stream = BufStream::from_buf(reader, buf, 6, n);
        return parse_gif(&mut stream);
    }
    if prefix.len() >= 12 && &prefix[4..8] == b"ftyp" {
        return parse_isobmff(reader, prefix);
    }
    None
}

fn read_exact_opt<R: Read>(reader: &mut R, buf: &mut [u8]) -> Option<()> {
    reader.read_exact(buf).ok()
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn seek_skip<R: Seek>(reader: &mut R, bytes: u64) -> Option<()> {
    let delta = i64::try_from(bytes).ok()?;
    reader.seek(SeekFrom::Current(delta)).ok()?;
    Some(())
}

fn parse_png<R: Read + Seek>(stream: &mut BufStream<'_, R>) -> Option<ImageHeader> {
    let mut ihdr_hdr = [0u8; 8];
    stream.read_exact_small(&mut ihdr_hdr)?;
    let len = u32::from_be_bytes([ihdr_hdr[0], ihdr_hdr[1], ihdr_hdr[2], ihdr_hdr[3]]);
    if len != 13 || &ihdr_hdr[4..8] != b"IHDR" {
        return None;
    }
    let mut ihdr = [0u8; 13];
    stream.read_exact_small(&mut ihdr)?;
    let width = u32::from_be_bytes([ihdr[0], ihdr[1], ihdr[2], ihdr[3]]);
    let height = u32::from_be_bytes([ihdr[4], ihdr[5], ihdr[6], ihdr[7]]);
    if width == 0 || height == 0 {
        return None;
    }
    let mut header = ImageHeader::simple(ImageFormat::Png, width, height);
    header.bit_depth_gt8 = ihdr[8] > 8;
    header.has_alpha = matches!(ihdr[9], 4 | 6);
    header.interlaced = ihdr[12] != 0;
    // Skip IHDR CRC.
    stream.skip(4)?;

    // Scan a bounded number of pre-IDAT chunks strictly for `cICP` (HDR transfer).
    for _ in 0..MAX_PNG_CHUNKS {
        let mut ch = [0u8; 8];
        if stream.read_exact_small(&mut ch).is_none() {
            break;
        }
        let chunk_len = u32::from_be_bytes([ch[0], ch[1], ch[2], ch[3]]);
        let chunk_type = [ch[4], ch[5], ch[6], ch[7]];
        if &chunk_type == b"IDAT" || &chunk_type == b"IEND" {
            break;
        }
        if &chunk_type == b"cICP" && chunk_len == 4 {
            let mut cicp = [0u8; 4];
            if stream.read_exact_small(&mut cicp).is_some()
                && cicp[2] == 0
                && matches!(cicp[1], 16 | 18)
            {
                header.hdr_cicp = true;
            }
            break;
        }
        let Ok(skip) = u64::from(chunk_len)
            .checked_add(4)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or(())
        else {
            break;
        };
        if stream.skip(skip).is_none() {
            break;
        }
    }
    Some(header)
}

fn parse_gif<R: Read + Seek>(stream: &mut BufStream<'_, R>) -> Option<ImageHeader> {
    let mut dims = [0u8; 4];
    stream.read_exact_small(&mut dims)?;
    let width = u32::from(u16::from_le_bytes([dims[0], dims[1]]));
    let height = u32::from(u16::from_le_bytes([dims[2], dims[3]]));
    if width == 0 || height == 0 {
        return None;
    }
    Some(ImageHeader::simple(ImageFormat::Gif, width, height))
}

fn parse_webp<R: Read + Seek>(stream: &mut BufStream<'_, R>) -> Option<ImageHeader> {
    let mut width = 0u32;
    let mut height = 0u32;
    let mut has_alpha = false;
    let mut saw_coding = false;
    let mut webp_lossless = true; // conservative default until VP8 keyframe seen

    for _ in 0..MAX_WEBP_CHUNKS {
        let mut ch = [0u8; 8];
        if stream.read_exact_small(&mut ch).is_none() {
            break;
        }
        let fourcc = [ch[0], ch[1], ch[2], ch[3]];
        let chunk_len = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]);
        let padded = u64::from(chunk_len).checked_add(u64::from(chunk_len & 1))?;

        match &fourcc {
            b"VP8X" if chunk_len >= 10 && width == 0 => {
                let mut body = [0u8; 10];
                stream.read_exact_small(&mut body)?;
                has_alpha |= (body[0] & 0x10) != 0;
                let is_anim = (body[0] & 0x02) != 0;
                width = 1 + u32::from_le_bytes([body[4], body[5], body[6], 0]);
                height = 1 + u32::from_le_bytes([body[7], body[8], body[9], 0]);
                if is_anim {
                    saw_coding = true;
                    break;
                }
                let rem = usize::try_from(padded.checked_sub(10)?).ok()?;
                stream.skip(rem)?;
            }
            b"VP8L" if chunk_len >= 5 => {
                if width == 0 {
                    let mut body = [0u8; 5];
                    stream.read_exact_small(&mut body)?;
                    if body[0] != 0x2F {
                        return None;
                    }
                    let bits = u32::from_le_bytes([body[1], body[2], body[3], body[4]]);
                    width = 1 + (bits & 0x3FFF);
                    height = 1 + ((bits >> 14) & 0x3FFF);
                    has_alpha |= (bits >> 28) & 1 != 0;
                }
                webp_lossless = true;
                saw_coding = true;
                break;
            }
            b"VP8 " if chunk_len >= 10 => {
                if width == 0 {
                    let mut body = [0u8; 10];
                    stream.read_exact_small(&mut body)?;
                    if (body[0] & 1) != 0 || body[3..6] != [0x9D, 0x01, 0x2A] {
                        return None;
                    }
                    width = u32::from(u16::from_le_bytes([body[6], body[7]]) & 0x3FFF);
                    height = u32::from(u16::from_le_bytes([body[8], body[9]]) & 0x3FFF);
                    if width == 0 || height == 0 {
                        return None;
                    }
                }
                webp_lossless = false;
                saw_coding = true;
                break;
            }
            b"ALPH" => {
                has_alpha = true;
                let skip = usize::try_from(padded).ok()?;
                stream.skip(skip)?;
            }
            _ => {
                let Ok(skip) = usize::try_from(padded) else {
                    break;
                };
                if stream.skip(skip).is_none() {
                    break;
                }
            }
        }
    }

    if width == 0 || height == 0 {
        return None;
    }
    let mut header = ImageHeader::simple(ImageFormat::WebP, width, height);
    header.webp_lossless = if saw_coding { webp_lossless } else { true };
    header.has_alpha = has_alpha;
    Some(header)
}

struct BufStream<'a, R> {
    reader: &'a mut R,
    buf: [u8; JPEG_BUF_LEN],
    pos: usize,
    len: usize,
}

impl<'a, R: Read + Seek> BufStream<'a, R> {
    fn from_buf(reader: &'a mut R, buf: [u8; JPEG_BUF_LEN], pos: usize, len: usize) -> Self {
        Self {
            reader,
            buf,
            pos,
            len,
        }
    }

    fn next_byte(&mut self) -> Option<u8> {
        if self.pos >= self.len {
            self.pos = 0;
            self.len = read_up_to(self.reader, &mut self.buf).ok()?;
            if self.len == 0 {
                return None;
            }
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Some(b)
    }

    fn read_exact_small(&mut self, out: &mut [u8]) -> Option<()> {
        for slot in out {
            *slot = self.next_byte()?;
        }
        Some(())
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        let avail = self.len.saturating_sub(self.pos);
        if count <= avail {
            self.pos += count;
            return Some(());
        }
        let extra = count - avail;
        self.pos = 0;
        self.len = 0;
        seek_skip(self.reader, u64::try_from(extra).ok()?)
    }
}

fn parse_jpeg<R: Read + Seek>(stream: &mut BufStream<'_, R>) -> Option<ImageHeader> {
    for _ in 0..MAX_JPEG_MARKERS {
        let mut b = stream.next_byte()?;
        if b != 0xFF {
            return None;
        }
        while b == 0xFF {
            b = stream.next_byte()?;
        }
        match b {
            0x00 => return None,
            0x01 | 0xD0..=0xD8 => continue,
            0xD9 | 0xDA => return None,
            _ => {}
        }
        let mut len_bytes = [0u8; 2];
        stream.read_exact_small(&mut len_bytes)?;
        let seg_len = usize::from(u16::from_be_bytes(len_bytes));
        let payload_len = seg_len.checked_sub(2)?;
        if matches!(b, 0xC0..=0xCF) && !matches!(b, 0xC4 | 0xC8 | 0xCC) {
            if payload_len < 5 {
                return None;
            }
            let mut sof = [0u8; 5];
            stream.read_exact_small(&mut sof)?;
            let height = u32::from(u16::from_be_bytes([sof[1], sof[2]]));
            let width = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
            if width == 0 || height == 0 {
                return None;
            }
            let mut header = ImageHeader::simple(ImageFormat::Jpeg, width, height);
            header.progressive = !matches!(b, 0xC0 | 0xC1);
            return Some(header);
        }
        stream.skip(payload_len)?;
    }
    None
}

fn is_avif_brand(brand: &[u8; 4]) -> bool {
    matches!(brand, b"avif" | b"avis" | b"MA1B" | b"MA1A")
}

fn is_heif_brand(brand: &[u8; 4]) -> bool {
    matches!(
        brand,
        b"heic"
            | b"heix"
            | b"hevc"
            | b"hevx"
            | b"heim"
            | b"heis"
            | b"hevm"
            | b"hevs"
            | b"mif1"
            | b"msf1"
    )
}

fn read_box_header<R: Read + Seek>(
    reader: &mut R,
    pos: u64,
    limit: u64,
) -> Option<([u8; 4], u64, u64)> {
    if pos.checked_add(8)? > limit {
        return None;
    }
    reader.seek(SeekFrom::Start(pos)).ok()?;
    let mut hdr = [0u8; 8];
    read_exact_opt(reader, &mut hdr)?;
    let size32 = u64::from(u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]));
    let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (data_start, box_end) = match size32 {
        0 => (pos.checked_add(8)?, limit),
        1 => {
            if pos.checked_add(16)? > limit {
                return None;
            }
            let mut ext = [0u8; 8];
            read_exact_opt(reader, &mut ext)?;
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return None;
            }
            (pos.checked_add(16)?, pos.checked_add(size64)?)
        }
        n if n >= 8 => (pos.checked_add(8)?, pos.checked_add(n)?),
        _ => return None,
    };
    if box_end > limit || data_start > box_end {
        return None;
    }
    Some((kind, data_start, box_end))
}

fn parse_isobmff<R: Read + Seek>(reader: &mut R, prefix: &[u8]) -> Option<ImageHeader> {
    let file_len = reader.seek(SeekFrom::End(0)).ok()?;
    let (kind, ftyp_data, ftyp_end) = read_box_header(reader, 0, file_len)?;
    if &kind != b"ftyp" || ftyp_end - ftyp_data < 8 {
        return None;
    }
    let major = [prefix[8], prefix[9], prefix[10], prefix[11]];
    let mut saw_avif = is_avif_brand(&major);
    let mut saw_heif = is_heif_brand(&major);
    // Check up to 16 compatible brands when `major` isn't already AVIF.
    if !saw_avif && ftyp_end > ftyp_data + 8 {
        let compat_start = ftyp_data + 8;
        let compat_len = (ftyp_end - compat_start).min(64) as usize;
        let mut compat = [0u8; 64];
        reader.seek(SeekFrom::Start(compat_start)).ok()?;
        read_exact_opt(reader, &mut compat[..compat_len])?;
        for &brand in compat[..compat_len].as_chunks::<4>().0 {
            saw_avif |= is_avif_brand(&brand);
            saw_heif |= is_heif_brand(&brand);
        }
    }
    let format = if saw_avif {
        ImageFormat::Avif
    } else if saw_heif {
        ImageFormat::Heif
    } else {
        return None;
    };

    // Walk top-level boxes skipping `mdat`/`free`/etc. until `meta`.
    let mut pos = ftyp_end;
    let mut meta_bounds = None;
    for _ in 0..MAX_ISO_BOXES {
        if pos >= file_len {
            break;
        }
        let Some((box_kind, data_start, box_end)) = read_box_header(reader, pos, file_len) else {
            break;
        };
        if &box_kind == b"meta" {
            // `meta` is a FullBox (4-byte version + flags).
            if box_end - data_start >= 4 {
                meta_bounds = Some((data_start + 4, box_end));
            }
            break;
        }
        pos = box_end;
    }
    let (mut child_pos, meta_end) = meta_bounds?;

    let mut primary_id: Option<u32> = None;
    let mut props: Vec<IsoProp> = Vec::new();
    let mut ipma: Vec<(u32, Vec<usize>)> = Vec::new();

    for _ in 0..MAX_ISO_BOXES {
        if child_pos >= meta_end {
            break;
        }
        let Some((ckind, cdata, cend)) = read_box_header(reader, child_pos, meta_end) else {
            break;
        };
        match &ckind {
            b"pitm" => {
                let len = (cend - cdata).min(8) as usize;
                let mut pitm = [0u8; 8];
                reader.seek(SeekFrom::Start(cdata)).ok()?;
                if read_exact_opt(reader, &mut pitm[..len]).is_some() {
                    primary_id = parse_pitm(&pitm[..len]);
                }
            }
            b"iprp" => {
                let iprp_len = cend - cdata;
                if iprp_len <= MAX_IPRP_BYTES as u64 {
                    let mut buf = vec![0u8; iprp_len as usize];
                    reader.seek(SeekFrom::Start(cdata)).ok()?;
                    read_exact_opt(reader, &mut buf)?;
                    for sub in iter_boxes(&buf) {
                        match &sub.kind {
                            b"ipco" => props = parse_ipco(sub.payload),
                            b"ipma" => ipma = parse_ipma(sub.payload),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
        child_pos = cend;
    }

    let mut best_dims: Option<(u32, u32)> = None;
    let mut hdr_transfer = false;

    if let Some(pid) = primary_id
        && let Some((_, indices)) = ipma.iter().find(|(id, _)| *id == pid)
    {
        for &idx in indices {
            let Some(prop) = idx.checked_sub(1).and_then(|i| props.get(i)) else {
                continue;
            };
            match *prop {
                IsoProp::Ispe(w, h) => {
                    let area = u64::from(w).saturating_mul(u64::from(h));
                    let best_area =
                        best_dims.map_or(0, |(bw, bh)| u64::from(bw).saturating_mul(u64::from(bh)));
                    if area > best_area {
                        best_dims = Some((w, h));
                    }
                }
                IsoProp::NclxTransfer(16 | 18) => hdr_transfer = true,
                _ => {}
            }
        }
    }

    if best_dims.is_none() {
        for prop in &props {
            if let IsoProp::Ispe(w, h) = *prop {
                let area = u64::from(w).saturating_mul(u64::from(h));
                let best_area =
                    best_dims.map_or(0, |(bw, bh)| u64::from(bw).saturating_mul(u64::from(bh)));
                if area > best_area {
                    best_dims = Some((w, h));
                }
            }
        }
    }

    let (width, height) = best_dims?;
    if width == 0 || height == 0 {
        return None;
    }
    let mut header = ImageHeader::simple(format, width, height);
    header.hdr_transfer = hdr_transfer;
    Some(header)
}

#[derive(Clone, Copy)]
enum IsoProp {
    Ispe(u32, u32),
    NclxTransfer(u16),
    Other,
}

struct IsoBox<'a> {
    kind: [u8; 4],
    payload: &'a [u8],
}

fn iter_boxes(bytes: &[u8]) -> impl Iterator<Item = IsoBox<'_>> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let header = bytes.get(pos..pos.checked_add(8)?)?;
        let size32 = u64::from(u32::from_be_bytes([
            header[0], header[1], header[2], header[3],
        ]));
        let kind = [header[4], header[5], header[6], header[7]];
        let (box_size, hdr_len) = match size32 {
            0 => (bytes.len() - pos, 8),
            1 => {
                let ext = bytes.get(pos + 8..pos.checked_add(16)?)?;
                let size64 = u64::from_be_bytes([
                    ext[0], ext[1], ext[2], ext[3], ext[4], ext[5], ext[6], ext[7],
                ]);
                let size = usize::try_from(size64).ok()?;
                if size < 16 {
                    return None;
                }
                (size, 16)
            }
            n if n >= 8 => (usize::try_from(n).ok()?, 8),
            _ => return None,
        };
        let end = pos.checked_add(box_size)?;
        let payload = bytes.get(pos + hdr_len..end)?;
        pos = end;
        Some(IsoBox { kind, payload })
    })
}

fn parse_pitm(payload: &[u8]) -> Option<u32> {
    let version = *payload.first()?;
    if version == 0 {
        let s = payload.get(4..6)?;
        Some(u32::from(u16::from_be_bytes([s[0], s[1]])))
    } else {
        let s = payload.get(4..8)?;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
}

fn parse_ipco(payload: &[u8]) -> Vec<IsoProp> {
    let mut out = Vec::new();
    for b in iter_boxes(payload).take(MAX_ISO_ITEMS) {
        let prop = match &b.kind {
            b"ispe" if b.payload.len() >= 12 => {
                let w =
                    u32::from_be_bytes([b.payload[4], b.payload[5], b.payload[6], b.payload[7]]);
                let h =
                    u32::from_be_bytes([b.payload[8], b.payload[9], b.payload[10], b.payload[11]]);
                IsoProp::Ispe(w, h)
            }
            b"colr" if b.payload.len() >= 11 && &b.payload[..4] == b"nclx" => {
                let transfer = u16::from_be_bytes([b.payload[6], b.payload[7]]);
                IsoProp::NclxTransfer(transfer)
            }
            _ => IsoProp::Other,
        };
        out.push(prop);
    }
    out
}

fn parse_ipma(payload: &[u8]) -> Vec<(u32, Vec<usize>)> {
    if payload.len() < 8 {
        return Vec::new();
    }
    let version = payload[0];
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let entry_count = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    let mut pos = 8usize;
    let mut out = Vec::new();
    for _ in 0..entry_count.min(MAX_ISO_ITEMS) {
        let item_id = if version < 1 {
            let Some(s) = payload.get(pos..pos.saturating_add(2)) else {
                break;
            };
            pos += 2;
            u32::from(u16::from_be_bytes([s[0], s[1]]))
        } else {
            let Some(s) = payload.get(pos..pos.saturating_add(4)) else {
                break;
            };
            pos += 4;
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        };
        let Some(&assoc_count) = payload.get(pos) else {
            break;
        };
        pos += 1;
        let mut indices = Vec::with_capacity(usize::from(assoc_count));
        for _ in 0..assoc_count {
            if (flags & 1) != 0 {
                let Some(s) = payload.get(pos..pos.saturating_add(2)) else {
                    break;
                };
                pos += 2;
                indices.push(usize::from(u16::from_be_bytes([s[0], s[1]]) & 0x7FFF));
            } else {
                let Some(&b) = payload.get(pos) else {
                    break;
                };
                pos += 1;
                indices.push(usize::from(b & 0x7F));
            }
        }
        out.push((item_id, indices));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0; 4]); // CRC unused by header probe
        out
    }

    fn iso_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn iso_full_box(kind: &[u8; 4], version: u8, flags: [u8; 3], body: &[u8]) -> Vec<u8> {
        let mut payload = Vec::with_capacity(4 + body.len());
        payload.push(version);
        payload.extend_from_slice(&flags);
        payload.extend_from_slice(body);
        iso_box(kind, &payload)
    }

    #[test]
    fn probes_png_variants_including_interlaced_16bit_and_cicp() {
        let make = |w: u32, h: u32, depth: u8, ctype: u8, interlace: u8, extra: &[u8]| {
            let mut buf = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
            let mut ihdr = Vec::new();
            ihdr.extend_from_slice(&w.to_be_bytes());
            ihdr.extend_from_slice(&h.to_be_bytes());
            ihdr.extend_from_slice(&[depth, ctype, 0, 0, interlace]);
            buf.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
            buf.extend_from_slice(extra);
            buf.extend_from_slice(&png_chunk(b"IDAT", &[1, 2, 3]));
            buf
        };

        let normal = make(12256, 8160, 8, 6, 0, &[]);
        let h = probe_image_header_bytes(&normal).unwrap();
        assert_eq!(h.format, ImageFormat::Png);
        assert_eq!((h.width, h.height), (12256, 8160));
        assert!(!h.interlaced && !h.bit_depth_gt8 && !h.hdr_cicp && h.has_alpha);

        let mut extra = png_chunk(b"iCCP", &vec![0u8; 1024]);
        extra.extend_from_slice(&png_chunk(b"cICP", &[9, 16, 0, 1]));
        let hdr16_inter = make(8000, 6000, 16, 2, 1, &extra);
        let h2 = probe_image_header_bytes(&hdr16_inter).unwrap();
        assert_eq!((h2.width, h2.height), (8000, 6000));
        assert!(h2.interlaced && h2.bit_depth_gt8 && h2.hdr_cicp && !h2.has_alpha);
    }

    #[test]
    fn probes_webp_simple_and_extended_containers() {
        let riff = |chunks: &[u8]| {
            let mut out = Vec::new();
            out.extend_from_slice(b"RIFF");
            out.extend_from_slice(&((4 + chunks.len()) as u32).to_le_bytes());
            out.extend_from_slice(b"WEBP");
            out.extend_from_slice(chunks);
            out
        };

        // Simple lossy VP8 keyframe (12256x8160).
        let mut vp8 = [0u8; 10];
        vp8[3..6].copy_from_slice(&[0x9D, 0x01, 0x2A]);
        vp8[6..8].copy_from_slice(&12256u16.to_le_bytes());
        vp8[8..10].copy_from_slice(&8160u16.to_le_bytes());
        let mut c = b"VP8 ".to_vec();
        c.extend_from_slice(&10u32.to_le_bytes());
        c.extend_from_slice(&vp8);
        let h = probe_image_header_bytes(&riff(&c)).unwrap();
        assert_eq!(h.format, ImageFormat::WebP);
        assert_eq!((h.width, h.height), (12256, 8160));
        assert!(!h.webp_lossless && !h.has_alpha);

        // Simple lossless VP8L (4000x3000 with alpha bit).
        let bits = 3999u32 | (2999u32 << 14) | (1u32 << 28);
        let mut vp8l = vec![0x2F];
        vp8l.extend_from_slice(&bits.to_le_bytes());
        vp8l.push(0); // pad to even length check
        let mut cl = b"VP8L".to_vec();
        cl.extend_from_slice(&6u32.to_le_bytes());
        cl.extend_from_slice(&vp8l);
        let hl = probe_image_header_bytes(&riff(&cl)).unwrap();
        assert_eq!((hl.width, hl.height), (4000, 3000));
        assert!(hl.webp_lossless && hl.has_alpha);

        // Extended VP8X + odd-length ICCP + VP8L.
        let mut vp8x = [0u8; 10];
        vp8x[0] = 0x10; // alpha flag
        vp8x[4..7].copy_from_slice(&(12255u32.to_le_bytes()[..3]));
        vp8x[7..10].copy_from_slice(&(8159u32.to_le_bytes()[..3]));
        let mut ext = b"VP8X".to_vec();
        ext.extend_from_slice(&10u32.to_le_bytes());
        ext.extend_from_slice(&vp8x);
        ext.extend_from_slice(b"ICCP");
        ext.extend_from_slice(&3u32.to_le_bytes());
        ext.extend_from_slice(&[1, 2, 3, 0]); // padded byte
        ext.extend_from_slice(&cl);
        let hx = probe_image_header_bytes(&riff(&ext)).unwrap();
        assert_eq!((hx.width, hx.height), (12256, 8160));
        assert!(hx.webp_lossless && hx.has_alpha);
    }

    #[test]
    fn probes_jpeg_sequential_progressive_and_large_skipped_exif() {
        let make = |sof_marker: u8, w: u16, h: u16, app1_len: usize| {
            let mut buf = vec![0xFF, 0xD8];
            if app1_len > 0 {
                buf.extend_from_slice(&[0xFF, 0xE1]);
                buf.extend_from_slice(&((app1_len + 2) as u16).to_be_bytes());
                buf.resize(buf.len() + app1_len, 0x42);
            }
            // Extra fill bytes before SOF marker.
            buf.extend_from_slice(&[0xFF, 0xFF, sof_marker]);
            buf.extend_from_slice(&11u16.to_be_bytes());
            buf.push(8);
            buf.extend_from_slice(&h.to_be_bytes());
            buf.extend_from_slice(&w.to_be_bytes());
            buf.extend_from_slice(&[1, 1, 0x11, 0]);
            buf
        };

        let seq = make(0xC0, 4000, 3000, 12_000);
        let hs = probe_image_header_bytes(&seq).unwrap();
        assert_eq!(hs.format, ImageFormat::Jpeg);
        assert_eq!((hs.width, hs.height), (4000, 3000));
        assert!(!hs.progressive);

        let prog = make(0xC2, 6000, 4000, 0);
        let hp = probe_image_header_bytes(&prog).unwrap();
        assert_eq!((hp.width, hp.height), (6000, 4000));
        assert!(hp.progressive);
    }

    #[test]
    fn probes_gif_dimensions() {
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&320u16.to_le_bytes());
        gif.extend_from_slice(&240u16.to_le_bytes());
        let h = probe_image_header_bytes(&gif).unwrap();
        assert_eq!(h.format, ImageFormat::Gif);
        assert_eq!((h.width, h.height), (320, 240));
    }

    #[test]
    fn probes_isobmff_primary_ispe_nclx_and_meta_after_mdat() {
        let ispe = |w: u32, h: u32| {
            let mut b = Vec::new();
            b.extend_from_slice(&w.to_be_bytes());
            b.extend_from_slice(&h.to_be_bytes());
            iso_full_box(b"ispe", 0, [0; 3], &b)
        };
        let nclx = |primaries: u16, transfer: u16| {
            let mut b = b"nclx".to_vec();
            b.extend_from_slice(&primaries.to_be_bytes());
            b.extend_from_slice(&transfer.to_be_bytes());
            b.extend_from_slice(&1u16.to_be_bytes());
            b.push(0x80);
            iso_box(b"colr", &b)
        };

        // prop 1: primary 12256x8160, prop 2: PQ nclx, prop 3: thumbnail 320x240
        let mut ipco_body = Vec::new();
        ipco_body.extend_from_slice(&ispe(12256, 8160));
        ipco_body.extend_from_slice(&nclx(9, 16));
        ipco_body.extend_from_slice(&ispe(320, 240));
        let ipco = iso_box(b"ipco", &ipco_body);

        // ipma: item 1 (primary) -> props [1, 2], item 2 (thumb) -> props [3]
        let mut ipma_body = Vec::new();
        ipma_body.extend_from_slice(&2u32.to_be_bytes());
        ipma_body.extend_from_slice(&1u16.to_be_bytes());
        ipma_body.extend_from_slice(&[2, 1, 2]);
        ipma_body.extend_from_slice(&2u16.to_be_bytes());
        ipma_body.extend_from_slice(&[1, 3]);
        let ipma = iso_full_box(b"ipma", 0, [0; 3], &ipma_body);

        let iprp = iso_box(b"iprp", &[ipco, ipma].concat());
        let pitm = iso_full_box(b"pitm", 0, [0; 3], &1u16.to_be_bytes());
        let meta = iso_full_box(b"meta", 0, [0; 3], &[iprp, pitm].concat());
        let ftyp = iso_box(b"ftyp", b"mif1\0\0\0\0avif");
        let mdat = iso_box(b"mdat", &vec![0xAAu8; 2048]);
        let file = [ftyp, mdat, meta].concat();

        let h = probe_image_header_bytes(&file).unwrap();
        assert_eq!(h.format, ImageFormat::Avif);
        assert_eq!((h.width, h.height), (12256, 8160));
        assert!(h.hdr_transfer);

        // Corrupt box size (< 8) and truncated inputs return None without looping.
        assert!(probe_image_header_bytes(b"\x00\x00\x00\x04ftypavif\0\0\0\0").is_none());
        assert!(probe_image_header_bytes(&[]).is_none());
        assert!(probe_image_header_bytes(b"not an image").is_none());
    }
}
