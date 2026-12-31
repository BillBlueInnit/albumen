//! JPEG header probing, CIPA DC-007 MPF parsing, and gain-map container extraction.
//!
//! Standards referenced:
//! - ISO 21496-1:2025 §6.4 (JPEG APP2 `urn:iso:std:iso:ts:21496:-1\0`)
//! - CIPA DC-007 §5.2.3 (Multi-Picture Format APP2 `MPF\0`)
//! - Android Ultra HDR v1 (APP1 XMP + MPF secondary JPEG)

use albumen_decode::parse_exif_orientation;
use albumen_model::Orientation;

use super::gainmap::{
    GainMapParams, XmpHdrGmResult, is_supported_iso21496_version_stub, parse_iso21496_payload,
    parse_ultrahdr_xmp, xmp_declares_gain_map_item, xmp_gain_map_item_length,
};

const ISO21496_PREFIX: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";
const XMP_PREFIX: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const MPF_PREFIX: &[u8] = b"MPF\0";
const EXIF_PREFIX: &[u8] = b"Exif\0\0";
const ICC_PREFIX: &[u8] = b"ICC_PROFILE\0";
const MAX_ICC_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct JpegHeaderMeta {
    pub(crate) has_iso21496_stub: bool,
    pub(crate) iso21496_invalid: bool,
    pub(crate) iso21496_params: Option<GainMapParams>,
    pub(crate) xmp_hdrgm: Option<XmpHdrGmResult>,
    pub(crate) xmp_has_gain_map_item: bool,
    pub(crate) xmp_gain_map_item_len: Option<u32>,
    pub(crate) mpf_secondary: Option<(usize, usize)>,
    pub(crate) orientation: Orientation,
    pub(crate) icc_chunks: Vec<(u8, u8, Vec<u8>)>,
    pub(crate) size: Option<(u32, u32)>,
}

impl Default for JpegHeaderMeta {
    fn default() -> Self {
        Self {
            has_iso21496_stub: false,
            iso21496_invalid: false,
            iso21496_params: None,
            xmp_hdrgm: None,
            xmp_has_gain_map_item: false,
            xmp_gain_map_item_len: None,
            mpf_secondary: None,
            orientation: Orientation::IDENTITY,
            icc_chunks: Vec::new(),
            size: None,
        }
    }
}

impl JpegHeaderMeta {
    pub(crate) fn icc_profile(&self) -> Option<Vec<u8>> {
        if self.icc_chunks.is_empty() {
            return None;
        }
        let total = self.icc_chunks[0].1;
        if total == 0 || self.icc_chunks.iter().any(|&(_, t, _)| t != total) {
            return None;
        }
        let mut out = Vec::new();
        for seq in 1..=total {
            let chunk = self.icc_chunks.iter().find(|&&(s, _, _)| s == seq)?;
            if out.len().checked_add(chunk.2.len())? > MAX_ICC_BYTES {
                return None;
            }
            out.extend_from_slice(&chunk.2);
        }
        Some(out)
    }

    pub(crate) fn looks_like_gain_map_header(&self) -> bool {
        if self.iso21496_invalid {
            return false;
        }
        if self.iso21496_params.is_some() || self.has_iso21496_stub {
            return self.mpf_secondary.is_some();
        }
        match &self.xmp_hdrgm {
            Some(XmpHdrGmResult::Valid(_)) => self.mpf_secondary.is_some(),
            Some(XmpHdrGmResult::Invalid) => false,
            _ => self.xmp_has_gain_map_item && self.mpf_secondary.is_some(),
        }
    }
}

/// Scans only framed JPEG segments prior to SOS (`0xDA`).
pub(crate) fn parse_jpeg_header(bytes: &[u8]) -> Option<JpegHeaderMeta> {
    let mut rest = bytes.strip_prefix(&[0xFF, 0xD8])?;
    let mut meta = JpegHeaderMeta::default();
    let mut xmp_seen = false;
    while let [0xFF, marker, hi, lo, ..] = *rest {
        if marker == 0xFF {
            rest = &rest[1..];
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return Some(meta);
        }
        // Standalone markers without length field (RST0-7, TEM).
        if matches!(marker, 0x01 | 0xD0..=0xD7) {
            rest = &rest[2..];
            continue;
        }
        let seg_len = usize::from(u16::from_be_bytes([hi, lo]));
        if seg_len < 2 {
            return None;
        }
        let end = seg_len + 2;
        let payload = rest.get(4..end)?;
        let payload_offset = bytes.len() - rest.len() + 4;
        rest = &rest[end..];

        match marker {
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) && meta.size.is_none() => {
                if payload.len() >= 5 {
                    let h = u32::from(u16::from_be_bytes([payload[1], payload[2]]));
                    let w = u32::from(u16::from_be_bytes([payload[3], payload[4]]));
                    if w > 0 && h > 0 {
                        meta.size = Some((w, h));
                    }
                }
            }
            0xE1 => {
                if payload.starts_with(EXIF_PREFIX) && meta.orientation == Orientation::IDENTITY {
                    meta.orientation = parse_exif_orientation(payload);
                } else if let Some(xmp_bytes) = payload.strip_prefix(XMP_PREFIX)
                    && let Ok(xmp) = std::str::from_utf8(xmp_bytes)
                {
                    if xmp_declares_gain_map_item(xmp) {
                        meta.xmp_has_gain_map_item = true;
                        meta.xmp_gain_map_item_len = xmp_gain_map_item_length(xmp);
                    }
                    let parsed = parse_ultrahdr_xmp(xmp);
                    if parsed != XmpHdrGmResult::Absent {
                        if xmp_seen {
                            // Multiple hdrgm blocks in the same image are contradictory.
                            meta.xmp_hdrgm = Some(XmpHdrGmResult::Invalid);
                        } else {
                            xmp_seen = true;
                            meta.xmp_hdrgm = Some(parsed);
                        }
                    }
                }
            }
            0xE2 => {
                if let Some(iso_body) = payload.strip_prefix(ISO21496_PREFIX) {
                    if meta.iso21496_params.is_some() || meta.has_iso21496_stub {
                        meta.iso21496_invalid = true;
                    } else if iso_body.len() == 4 {
                        if is_supported_iso21496_version_stub(iso_body) {
                            meta.has_iso21496_stub = true;
                        } else {
                            meta.iso21496_invalid = true;
                        }
                    } else if let Some(params) = parse_iso21496_payload(iso_body) {
                        meta.iso21496_params = Some(params);
                    } else {
                        meta.iso21496_invalid = true;
                    }
                } else if let Some(mpf_body) = payload.strip_prefix(MPF_PREFIX) {
                    if meta.mpf_secondary.is_none() {
                        meta.mpf_secondary =
                            parse_mpf_secondary(mpf_body, payload_offset + MPF_PREFIX.len());
                    }
                } else if let Some(icc_body) = payload.strip_prefix(ICC_PREFIX)
                    && icc_body.len() >= 2
                {
                    let seq = icc_body[0];
                    let total = icc_body[1];
                    if seq >= 1 && seq <= total {
                        meta.icc_chunks.push((seq, total, icc_body[2..].to_vec()));
                    }
                }
            }
            _ => {}
        }
    }
    // Truncated before SOS.
    None
}

/// Parses CIPA DC-007 MPF APP2 body (starting right after `b"MPF\0"`) and returns
/// `(start_offset_in_file, byte_length)` of the first secondary image.
fn parse_mpf_secondary(mpf_tiff: &[u8], mpf_tiff_file_offset: usize) -> Option<(usize, usize)> {
    if mpf_tiff.len() < 8 {
        return None;
    }
    let little = match &mpf_tiff[0..4] {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let u16_at = |at: usize| -> Option<u16> {
        let s = mpf_tiff.get(at..at.checked_add(2)?)?;
        Some(if little {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let u32_at = |at: usize| -> Option<u32> {
        let s = mpf_tiff.get(at..at.checked_add(4)?)?;
        Some(if little {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    let ifd_off = u32_at(4)? as usize;
    let count = usize::from(u16_at(ifd_off)?);
    if count > 64 {
        return None;
    }
    let mut num_images = None;
    let mut entries_slice = None;
    for i in 0..count {
        let at = ifd_off.checked_add(2)?.checked_add(i.checked_mul(12)?)?;
        let tag = u16_at(at)?;
        let ty = u16_at(at + 2)?;
        let n = u32_at(at + 4)? as usize;
        match tag {
            0xB001 if ty == 4 && n == 1 => num_images = Some(u32_at(at + 8)? as usize),
            0xB002 if ty == 7 && n >= 32 => {
                let val_off = u32_at(at + 8)? as usize;
                entries_slice = mpf_tiff.get(val_off..val_off.checked_add(n)?);
            }
            _ => {}
        }
    }
    let num = num_images?;
    let table = entries_slice?;
    if num < 2 || table.len() < num.checked_mul(16)? {
        return None;
    }
    // Entry 1 (first secondary image; entry 0 is the primary JPEG).
    let entry = &table[16..32];
    let size = if little {
        u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]])
    } else {
        u32::from_be_bytes([entry[4], entry[5], entry[6], entry[7]])
    } as usize;
    let rel_off = if little {
        u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]])
    } else {
        u32::from_be_bytes([entry[8], entry[9], entry[10], entry[11]])
    } as usize;
    if size < 4 || rel_off == 0 {
        return None;
    }
    let abs_start = mpf_tiff_file_offset.checked_add(rel_off)?;
    Some((abs_start, size))
}

/// Extracted primary & secondary JPEG slices plus validated gain-map metadata.
pub(crate) struct ResolvedJpegGainMap<'a> {
    pub(crate) primary_bytes: &'a [u8],
    pub(crate) secondary_bytes: &'a [u8],
    pub(crate) params: GainMapParams,
    pub(crate) orientation: Orientation,
    pub(crate) base_icc: Option<Vec<u8>>,
    pub(crate) secondary_icc: Option<Vec<u8>>,
}

/// Validates and resolves an ISO 21496-1 or Ultra HDR v1 gain-map JPEG from the full file.
/// Returns `None` for SDR JPEGs or any missing, out-of-range, or contradictory metadata.
pub(crate) fn resolve_jpeg_gain_map(file: &[u8]) -> Option<ResolvedJpegGainMap<'_>> {
    let primary_meta = parse_jpeg_header(file)?;
    if primary_meta.iso21496_invalid {
        return None;
    }
    let (sec_start, sec_len) = primary_meta.mpf_secondary?;
    let sec_end = sec_start.checked_add(sec_len)?;
    if sec_end > file.len() || sec_start == 0 {
        return None;
    }
    // Check consistency with Ultra HDR XMP Item:Length if present.
    if let Some(xmp_len) = primary_meta.xmp_gain_map_item_len
        && xmp_len as usize != sec_len
    {
        return None;
    }
    let secondary_bytes = &file[sec_start..sec_end];
    if !secondary_bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let sec_meta = parse_jpeg_header(secondary_bytes)?;
    if sec_meta.iso21496_invalid {
        return None;
    }

    // Prefer ISO 21496-1 when present; reject contradictory dual payloads.
    let params = match (primary_meta.iso21496_params, sec_meta.iso21496_params) {
        (Some(p), Some(s)) => {
            if p != s {
                return None;
            }
            p
        }
        (Some(p), None) => p,
        (None, Some(s)) => s,
        (None, None) => {
            if primary_meta.has_iso21496_stub || sec_meta.has_iso21496_stub {
                // Claimed ISO 21496-1 without a full parameter block.
                return None;
            }
            // Fall back to Android Ultra HDR v1 `hdrgm` XMP.
            match (&primary_meta.xmp_hdrgm, &sec_meta.xmp_hdrgm) {
                (Some(XmpHdrGmResult::Valid(p)), Some(XmpHdrGmResult::Valid(s))) => {
                    if p != s {
                        return None;
                    }
                    *p
                }
                (Some(XmpHdrGmResult::Valid(p)), None) => *p,
                (None, Some(XmpHdrGmResult::Valid(s))) => *s,
                _ => return None,
            }
        }
    };

    // An 8-bit JPEG base cannot hold HDR base luminance without guessing its EOTF.
    if params.base_hdr_headroom >= params.alternate_hdr_headroom {
        return None;
    }

    let primary_bytes = &file[..sec_start];
    Some(ResolvedJpegGainMap {
        primary_bytes,
        secondary_bytes,
        params,
        orientation: primary_meta.orientation,
        base_icc: primary_meta.icc_profile(),
        secondary_icc: sec_meta.icc_profile(),
    })
}
