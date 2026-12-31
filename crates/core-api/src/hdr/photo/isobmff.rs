//! Minimal pure-Rust ISOBMFF container scanner for HEIF/AVIF HDR detection and
//! ISO 21496-1 `tmap` derived-item extraction.
//!
//! Standards referenced:
//! - ISO/IEC 14496-12 (ISOBMFF box structure, `meta`, `iinf`, `iref`, `iloc`, `iprp`)
//! - ISO/IEC 23008-12 (HEIF `colr` `nclx`, `auxC`, `tmap` derived image items)
//! - ISO 21496-1:2025 Annex B (`tmap` payload containing gain-map metadata)

use super::HdrKind;
use super::apple::APPLE_GAIN_MAP_URN;
use super::gainmap::{GainMapParams, parse_tmap_payload};

const MAX_META_BOX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ITEMS: usize = 4096;

#[derive(Clone, Copy, Debug)]
pub(crate) struct NclxInfo {
    pub(crate) primaries: u8,
    pub(crate) transfer: u8,
    #[cfg(any(windows, test))]
    pub(crate) matrix: u8,
    #[cfg(any(windows, test))]
    pub(crate) full_range: bool,
}

#[derive(Clone, Debug)]
struct ItemLocation {
    item_id: u32,
    construction_method: u8,
    base_offset: u64,
    extents: Vec<(u64, u64)>,
}

#[derive(Default, Debug)]
pub(crate) struct IsobmffHdrInfo {
    /// Primary item ID from `pitm`, used to verify `tmap` references.
    #[cfg(test)]
    pub(crate) primary_id: Option<u32>,
    pub(crate) primary_nclx: Option<NclxInfo>,
    pub(crate) has_apple_gain_map: bool,
    pub(crate) tmap_params: Option<GainMapParams>,
    pub(crate) tmap_gain_map_id: Option<u32>,
    pub(crate) tmap_nclx: Option<NclxInfo>,
    pub(crate) tmap_deferred_extents: Option<(u64, Vec<(u64, u64)>)>,
    pub(crate) tmap_invalid: bool,
}

impl IsobmffHdrInfo {
    pub(crate) fn kind(&self) -> Option<HdrKind> {
        if self.tmap_invalid {
            return None;
        }
        if self.tmap_params.is_some() || self.has_apple_gain_map {
            return Some(HdrKind::GainMap);
        }
        match self.primary_nclx {
            Some(n) if super::color::Primaries::from_h273(n.primaries).is_some() => {
                match n.transfer {
                    16 => Some(HdrKind::Pq),
                    18 => Some(HdrKind::Hlg),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

/// Checks if a file begins with an ISOBMFF `ftyp` box and parses its top-level `meta` box.
/// Safe for arbitrary truncated prefixes (returns `None` if `meta` is incomplete).
pub(crate) fn parse_isobmff_hdr(bytes: &[u8]) -> Option<IsobmffHdrInfo> {
    let ftyp = iter_boxes(bytes).next()?;
    if &ftyp.kind != b"ftyp" {
        return None;
    }
    let meta_box = iter_boxes(bytes).find(|b| &b.kind == b"meta")?;
    if meta_box.payload.len() < 4 || meta_box.payload.len() > MAX_META_BOX_BYTES {
        return None;
    }
    // `meta` is a FullBox (1 byte version + 3 bytes flags).
    let meta_children = &meta_box.payload[4..];

    let mut primary_id = None;
    let mut item_types: Vec<(u32, [u8; 4])> = Vec::new();
    let mut locations: Vec<ItemLocation> = Vec::new();
    let mut dimg_refs: Vec<(u32, Vec<u32>)> = Vec::new();
    let mut idat_payload: &[u8] = &[];
    let mut props: Vec<BoxProp> = Vec::new();
    let mut ipma: Vec<(u32, Vec<usize>)> = Vec::new();

    for b in iter_boxes(meta_children) {
        match &b.kind {
            b"pitm" => primary_id = parse_pitm(b.payload),
            b"iinf" => item_types = parse_iinf(b.payload),
            b"iloc" => locations = parse_iloc(b.payload),
            b"iref" => dimg_refs = parse_iref_dimg(b.payload),
            b"idat" => idat_payload = b.payload,
            b"iprp" => {
                for sub in iter_boxes(b.payload) {
                    match &sub.kind {
                        b"ipco" => props = parse_ipco(sub.payload),
                        b"ipma" => ipma = parse_ipma(sub.payload),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let mut info = IsobmffHdrInfo {
        #[cfg(test)]
        primary_id,
        ..Default::default()
    };

    // Inspect primary item `colr` (`nclx`).
    if let Some(pid) = primary_id {
        info.primary_nclx = find_item_nclx(pid, &ipma, &props);
    }

    // Check for an item associated via `ipma` with the Apple HDR gain-map `auxC` property.
    if ipma.iter().any(|(_, indices)| {
        indices.iter().any(|&idx| {
            matches!(
                idx.checked_sub(1).and_then(|i| props.get(i)),
                Some(BoxProp::AuxGainMap)
            )
        })
    }) {
        info.has_apple_gain_map = true;
    }

    // Check for ISO 21496-1 `tmap` derived image item.
    let tmap_ids: Vec<u32> = item_types
        .iter()
        .filter(|(_, ty)| ty == b"tmap")
        .map(|(id, _)| *id)
        .collect();
    if tmap_ids.len() > 1 {
        info.tmap_invalid = true;
        return Some(info);
    }
    if let Some(&tmap_id) = tmap_ids.first() {
        let Some(refs) = dimg_refs
            .iter()
            .find(|(from, _)| *from == tmap_id)
            .map(|(_, to)| to)
        else {
            info.tmap_invalid = true;
            return Some(info);
        };
        if refs.len() != 2 {
            info.tmap_invalid = true;
            return Some(info);
        }
        // Per ISO/IEC 23008-12 / ISO 21496-1: dimg[0] = base, dimg[1] = gain map.
        if let Some(pid) = primary_id
            && refs[0] != pid
        {
            info.tmap_invalid = true;
            return Some(info);
        }
        match read_item_bytes(tmap_id, &locations, bytes, idat_payload) {
            ItemRead::Bytes(payload) => {
                let Some(params) = parse_tmap_payload(&payload) else {
                    info.tmap_invalid = true;
                    return Some(info);
                };
                info.tmap_params = Some(params);
                info.tmap_gain_map_id = Some(refs[1]);
                info.tmap_nclx = find_item_nclx(tmap_id, &ipma, &props);
            }
            ItemRead::BeyondPrefix(base_offset, extents) => {
                info.tmap_deferred_extents = Some((base_offset, extents));
                info.tmap_gain_map_id = Some(refs[1]);
                info.tmap_nclx = find_item_nclx(tmap_id, &ipma, &props);
            }
            ItemRead::Invalid => {
                info.tmap_invalid = true;
                return Some(info);
            }
        }
    }

    Some(info)
}

#[derive(Clone, Copy, Debug)]
enum BoxProp {
    Nclx(NclxInfo),
    AuxGainMap,
    Other,
}

fn find_item_nclx(item_id: u32, ipma: &[(u32, Vec<usize>)], props: &[BoxProp]) -> Option<NclxInfo> {
    let (_, indices) = ipma.iter().find(|(id, _)| *id == item_id)?;
    for &idx in indices {
        if let Some(BoxProp::Nclx(nclx)) = idx.checked_sub(1).and_then(|i| props.get(i)) {
            return Some(*nclx);
        }
    }
    None
}

struct IsoBox<'a> {
    kind: [u8; 4],
    payload: &'a [u8],
}

fn iter_boxes(bytes: &[u8]) -> impl Iterator<Item = IsoBox<'_>> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let header = bytes.get(pos..pos.checked_add(8)?)?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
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
            n => {
                let size = n as usize;
                if size < 8 {
                    return None;
                }
                (size, 8)
            }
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

fn parse_iinf(payload: &[u8]) -> Vec<(u32, [u8; 4])> {
    let Some(&version) = payload.first() else {
        return Vec::new();
    };
    let start = if version == 0 { 6 } else { 8 };
    let Some(entries) = payload.get(start..) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for b in iter_boxes(entries).take(MAX_ITEMS) {
        if &b.kind != b"infe" {
            continue;
        }
        let Some(&iv) = b.payload.first() else {
            continue;
        };
        if iv == 2 && b.payload.len() >= 12 {
            let id = u32::from(u16::from_be_bytes([b.payload[4], b.payload[5]]));
            let ty = [b.payload[8], b.payload[9], b.payload[10], b.payload[11]];
            out.push((id, ty));
        } else if iv >= 3 && b.payload.len() >= 14 {
            let id = u32::from_be_bytes([b.payload[4], b.payload[5], b.payload[6], b.payload[7]]);
            let ty = [b.payload[10], b.payload[11], b.payload[12], b.payload[13]];
            out.push((id, ty));
        }
    }
    out
}

fn parse_iref_dimg(payload: &[u8]) -> Vec<(u32, Vec<u32>)> {
    let Some(&version) = payload.first() else {
        return Vec::new();
    };
    let Some(entries) = payload.get(4..) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for b in iter_boxes(entries).take(MAX_ITEMS) {
        if &b.kind != b"dimg" {
            continue;
        }
        let mut pos = 0usize;
        let read_id = |p: &mut usize| -> Option<u32> {
            if version == 0 {
                let s = b.payload.get(*p..(*p).checked_add(2)?)?;
                *p += 2;
                Some(u32::from(u16::from_be_bytes([s[0], s[1]])))
            } else {
                let s = b.payload.get(*p..(*p).checked_add(4)?)?;
                *p += 4;
                Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
            }
        };
        let Some(from_id) = read_id(&mut pos) else {
            continue;
        };
        let Some(count_bytes) = b.payload.get(pos..pos.saturating_add(2)) else {
            continue;
        };
        pos += 2;
        let count = usize::from(u16::from_be_bytes([count_bytes[0], count_bytes[1]]));
        let mut to_ids = Vec::with_capacity(count.min(16));
        for _ in 0..count.min(16) {
            if let Some(id) = read_id(&mut pos) {
                to_ids.push(id);
            } else {
                break;
            }
        }
        out.push((from_id, to_ids));
    }
    out
}

fn parse_ipco(payload: &[u8]) -> Vec<BoxProp> {
    let mut out = Vec::new();
    for b in iter_boxes(payload).take(MAX_ITEMS) {
        let prop = match &b.kind {
            b"colr" if b.payload.len() >= 11 && &b.payload[0..4] == b"nclx" => {
                let primaries = u16::from_be_bytes([b.payload[4], b.payload[5]]);
                let transfer = u16::from_be_bytes([b.payload[6], b.payload[7]]);
                let matrix = u16::from_be_bytes([b.payload[8], b.payload[9]]);
                let full_range = (b.payload[10] & 0x80) != 0;
                #[cfg(not(any(windows, test)))]
                let _ = full_range;
                match (
                    u8::try_from(primaries),
                    u8::try_from(transfer),
                    u8::try_from(matrix),
                ) {
                    (Ok(primaries), Ok(transfer), Ok(_matrix)) => BoxProp::Nclx(NclxInfo {
                        primaries,
                        transfer,
                        #[cfg(any(windows, test))]
                        matrix: _matrix,
                        #[cfg(any(windows, test))]
                        full_range,
                    }),
                    _ => BoxProp::Other,
                }
            }
            b"auxC" if b.payload.len() > 4 => {
                let urn_bytes = &b.payload[4..];
                let urn = urn_bytes
                    .split(|&c| c == 0)
                    .next()
                    .and_then(|s| std::str::from_utf8(s).ok())
                    .unwrap_or("");
                if urn == APPLE_GAIN_MAP_URN {
                    BoxProp::AuxGainMap
                } else {
                    BoxProp::Other
                }
            }
            _ => BoxProp::Other,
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
    for _ in 0..entry_count.min(MAX_ITEMS) {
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
                let v = u16::from_be_bytes([s[0], s[1]]) & 0x7FFF;
                indices.push(usize::from(v));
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

fn read_sized_uint(bytes: &[u8], pos: &mut usize, size: usize) -> Option<u64> {
    if size == 0 {
        return Some(0);
    }
    if !matches!(size, 4 | 8) {
        return None;
    }
    let s = bytes.get(*pos..(*pos).checked_add(size)?)?;
    *pos += size;
    if size == 4 {
        Some(u64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]])))
    } else {
        Some(u64::from_be_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
}

fn parse_iloc(payload: &[u8]) -> Vec<ItemLocation> {
    if payload.len() < 8 {
        return Vec::new();
    }
    let version = payload[0];
    let offset_size = usize::from(payload[4] >> 4);
    let length_size = usize::from(payload[4] & 0x0F);
    let base_offset_size = usize::from(payload[5] >> 4);
    let index_size = if matches!(version, 1 | 2) {
        usize::from(payload[5] & 0x0F)
    } else {
        0
    };
    let mut pos = 6usize;
    let item_count = if version < 2 {
        let Some(s) = payload.get(pos..pos + 2) else {
            return Vec::new();
        };
        pos += 2;
        usize::from(u16::from_be_bytes([s[0], s[1]]))
    } else {
        let Some(s) = payload.get(pos..pos + 4) else {
            return Vec::new();
        };
        pos += 4;
        u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as usize
    };
    let mut out = Vec::new();
    for _ in 0..item_count.min(MAX_ITEMS) {
        let item_id = if version < 2 {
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
        let construction_method = if matches!(version, 1 | 2) {
            let Some(s) = payload.get(pos..pos.saturating_add(2)) else {
                break;
            };
            pos += 2;
            s[1] & 0x0F
        } else {
            0
        };
        // Skip data_reference_index (2 bytes).
        if pos.checked_add(2).is_none_or(|n| n > payload.len()) {
            break;
        }
        pos += 2;
        let Some(base_offset) = read_sized_uint(payload, &mut pos, base_offset_size) else {
            break;
        };
        let Some(ec_bytes) = payload.get(pos..pos.saturating_add(2)) else {
            break;
        };
        pos += 2;
        let extent_count = usize::from(u16::from_be_bytes([ec_bytes[0], ec_bytes[1]]));
        let mut extents = Vec::with_capacity(extent_count.min(16));
        for _ in 0..extent_count.min(16) {
            if matches!(version, 1 | 2)
                && index_size > 0
                && read_sized_uint(payload, &mut pos, index_size).is_none()
            {
                return out;
            }
            let (Some(off), Some(len)) = (
                read_sized_uint(payload, &mut pos, offset_size),
                read_sized_uint(payload, &mut pos, length_size),
            ) else {
                return out;
            };
            extents.push((off, len));
        }
        out.push(ItemLocation {
            item_id,
            construction_method,
            base_offset,
            extents,
        });
    }
    out
}

enum ItemRead {
    Bytes(Vec<u8>),
    BeyondPrefix(u64, Vec<(u64, u64)>),
    Invalid,
}

fn read_item_bytes(item_id: u32, locations: &[ItemLocation], file: &[u8], idat: &[u8]) -> ItemRead {
    let Some(loc) = locations.iter().find(|l| l.item_id == item_id) else {
        return ItemRead::Invalid;
    };
    let source = match loc.construction_method {
        0 => file,
        1 => idat,
        _ => return ItemRead::Invalid,
    };
    let mut out = Vec::new();
    for &(off, len) in &loc.extents {
        let Some(start) = loc
            .base_offset
            .checked_add(off)
            .and_then(|v| usize::try_from(v).ok())
        else {
            return ItemRead::Invalid;
        };
        let Ok(count) = usize::try_from(len) else {
            return ItemRead::Invalid;
        };
        if out
            .len()
            .checked_add(count)
            .is_none_or(|n| n > MAX_META_BOX_BYTES)
        {
            return ItemRead::Invalid;
        }
        let Some(end) = start.checked_add(count) else {
            return ItemRead::Invalid;
        };
        if end > source.len() {
            return if loc.construction_method == 0 {
                ItemRead::BeyondPrefix(loc.base_offset, loc.extents.clone())
            } else {
                ItemRead::Invalid
            };
        }
        out.extend_from_slice(&source[start..end]);
    }
    ItemRead::Bytes(out)
}
