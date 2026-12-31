//! Stands in until the decoder is merged.
#![forbid(unsafe_code)]

use std::path::Path;

use crate::viewer::ViewerError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrKind {
    Pq,
    Hlg,
    GainMap,
}

pub fn kind(_path: &Path) -> Option<HdrKind> {
    None
}

#[derive(Debug)]
pub struct HdrPhoto {
    pub width: u32,
    pub height: u32,
    pub full_size: (u32, u32),
    pub pixels: Vec<u16>,
    pub peak: f32,
}

pub fn load(
    _path: &Path,
    _short_edge: Option<u32>,
    _headroom: f32,
    _cancelled: &dyn Fn() -> bool,
) -> Result<Option<HdrPhoto>, ViewerError> {
    Ok(None)
}
