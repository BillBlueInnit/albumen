//! EXIF / XMP metadata (ADR 0009).
//!
//! Reading: pure-Rust parsers (`nom-exif` or `kamadak-exif`), plus XMP for
//! Motion Photo container info and ratings.
//!
//! Writing (JPEG / PNG / WebP only in v1; HEIF is read-only, edits are kept in
//! library.db or an XMP sidecar until HEIF write-back lands):
//! * Editable fields: capture time + offset, GPS, orientation, description,
//!   rating, keywords. Everything else — unknown segments, MakerNote — is
//!   copied byte-for-byte.
//! * Safe write pipeline, the only way Albumen modifies a user file:
//!   1. write a temp file in the *same directory*;
//!   2. flush + fsync;
//!   3. re-parse it and verify the image-data segments are byte-identical;
//!   4. `ReplaceFileW` (keeps ACLs and creation time) / `rename` elsewhere;
//!   5. optional `.bak` or move the original to the Recycle Bin;
//!   6. tell `albumen-scan` to suppress the resulting change event.
//! * Batch edits show a diff preview before applying.
//!
//! Never link exiv2/gexiv2 (GPL).
#![forbid(unsafe_code)]

use albumen_model as _;
