//! Pure-Rust XMP RDF/XML packet and `.xmp` sidecar parser/writer (ADR 0009).
//!
//! Uses `quick-xml` to parse `rdf:Description` attributes and child elements
//! (`dc:title`, `dc:description`, `dc:subject` `rdf:Bag`, `dc:creator` `rdf:Seq`,
//! `dc:rights`, `xmp:*`, `photoshop:*`, `aux:*`, `crs:*`, `exif:*`, `tiff:*`, etc.)
//! while keeping unknown XML namespaces, attributes, and nested resource trees
//! intact for lossless round-trip serialization.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use quick_xml::Writer;
use quick_xml::events::{BytesCData, BytesEnd, BytesPI, BytesStart, BytesText, Event};
use quick_xml::reader::Reader;

use crate::validate::{temp_file_name_for, validate_same_directory};
use crate::{MetadataError, MetadataErrorCode, MetadataHooks};

/// Maximum XMP packet or sidecar size accepted into memory (16 MiB).
pub const MAX_XMP_BYTES: usize = 16 * 1024 * 1024;

/// JPEG APP1 namespace signature for standard Adobe XMP packets.
pub const XMP_JPEG_APP1_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";

/// PNG `iTXt` keyword for embedded Adobe XMP packets.
pub const XMP_PNG_ITXT_KEYWORD: &[u8] = b"XML:com.adobe.xmp";

const DEFAULT_XPACKET_BEGIN: &str = "begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"";
const DEFAULT_XPACKET_END: &str = "end=\"w\"";
const DEFAULT_XMP_TOOLKIT: &str = "Albumen XMP";
const XMP_META_NS: &str = "adobe:ns:meta/";
const RDF_NS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

const KNOWN_NAMESPACES: &[(&str, &str)] = &[
    ("rdf", RDF_NS),
    ("x", XMP_META_NS),
    ("dc", "http://purl.org/dc/elements/1.1/"),
    ("xmp", "http://ns.adobe.com/xap/1.0/"),
    ("xmpRights", "http://ns.adobe.com/xap/1.0/rights/"),
    ("photoshop", "http://ns.adobe.com/photoshop/1.0/"),
    ("aux", "http://ns.adobe.com/exif/1.0/aux/"),
    ("crs", "http://ns.adobe.com/camera-raw-settings/1.0/"),
    ("exif", "http://ns.adobe.com/exif/1.0/"),
    ("exifEX", "http://cipa.jp/exif/1.0/"),
    ("tiff", "http://ns.adobe.com/tiff/1.0/"),
    (
        "Iptc4xmpCore",
        "http://iptc.org/std/Iptc4xmpCore/1.0/xmlns/",
    ),
];

const LANG_ALT_KEYS: &[&str] = &["dc:title", "dc:description", "dc:rights"];
const BAG_KEYS: &[&str] = &["dc:subject"];
const SEQ_KEYS: &[&str] = &["dc:creator"];

const MAX_XML_DEPTH: usize = 64;
const MAX_XML_NODES: usize = 65_536;
const MAX_XML_ATTRS_PER_ELEMENT: usize = 256;
const MAX_TEMP_CREATE_ATTEMPTS: u64 = 64;

static SIDECAR_TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

struct SidecarTempGuard {
    path: PathBuf,
    armed: bool,
}

impl SidecarTempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SidecarTempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct XmlElement {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlNode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum XmlNode {
    Element(XmlElement),
    Text(String),
    CData(String),
    Comment(String),
    PI(String),
}

/// Parsed XMP RDF/XML document preserving unknown namespaces and nested trees.
#[derive(Clone, PartialEq, Eq)]
pub struct XmpDocument {
    /// Flattened scalar/list properties keyed by namespace-prefixed name
    /// (for example `"dc:title"`, `"dc:subject"`, `"xmp:Rating"`).
    pub properties: BTreeMap<String, String>,
    /// Value of `x:xmptk` from `<x:xmpmeta>`, if present.
    pub toolkit: Option<String>,
    /// Preserved XML root forest (typically `x:xmpmeta` or `rdf:RDF`).
    roots: Vec<XmlNode>,
    xpacket_begin: Option<String>,
    xpacket_end: Option<String>,
    has_xmpmeta: bool,
    removed_keys: BTreeSet<String>,
}

impl Default for XmpDocument {
    fn default() -> Self {
        Self {
            properties: BTreeMap::new(),
            toolkit: None,
            roots: Vec::new(),
            xpacket_begin: Some(DEFAULT_XPACKET_BEGIN.to_owned()),
            xpacket_end: Some(DEFAULT_XPACKET_END.to_owned()),
            has_xmpmeta: true,
            removed_keys: BTreeSet::new(),
        }
    }
}

impl fmt::Debug for XmpDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_props: BTreeMap<&str, &str> = self
            .properties
            .iter()
            .map(|(k, v)| {
                if is_sensitive_gps_key(k) {
                    (k.as_str(), "<redacted>")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("XmpDocument")
            .field("toolkit", &self.toolkit)
            .field("property_count", &self.properties.len())
            .field("properties", &redacted_props)
            .field("has_xmpmeta", &self.has_xmpmeta)
            .finish()
    }
}

impl XmpDocument {
    /// Returns the value of `key` (for example `"dc:title"` or `"xmp:Rating"`).
    pub fn property(&self, key: &str) -> Option<&str> {
        self.properties.get(key).map(String::as_str)
    }

    /// Sets or updates a property key/value pair while preserving untouched XML.
    ///
    /// Invalid XML QNames or undeclared unknown namespace prefixes are ignored;
    /// use [`Self::try_set_property`] to receive a typed error instead.
    pub fn set_property(&mut self, key: &str, value: impl Into<String>) {
        let _ = self.try_set_property(key, value);
    }

    /// Validating variant of [`Self::set_property`], rejecting invalid XML
    /// QNames and undeclared unknown namespace prefixes.
    pub fn try_set_property(
        &mut self,
        key: &str,
        value: impl Into<String>,
    ) -> Result<(), MetadataError> {
        let key = key.trim();
        if !is_valid_qname(key) {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "XMP property key is not a valid XML QName",
            ));
        }
        if !is_prefix_known_or_declared(&self.roots, key) {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "XMP property uses an undeclared namespace prefix",
            ));
        }
        let val = value.into();
        self.removed_keys.remove(key);
        self.properties.insert(key.to_owned(), val.clone());
        self.ensure_dom_scaffold();
        self.apply_property_to_dom(key, Some(&val));
        Ok(())
    }

    /// Removes a property from both [`Self::properties`] and the underlying DOM.
    pub fn remove_property(&mut self, key: &str) {
        let key = key.trim();
        if key.is_empty() {
            return;
        }
        self.properties.remove(key);
        self.removed_keys.insert(key.to_owned());
        self.apply_property_to_dom(key, None);
    }

    /// Applies a batch of `(key, Option<value>)` updates (`None` removes the key).
    pub fn apply_updates(&mut self, updates: &[(String, Option<String>)]) {
        for (key, value) in updates {
            match value {
                Some(v) => self.set_property(key, v.clone()),
                None => self.remove_property(key),
            }
        }
    }

    /// Serializes this document as a valid UTF-8 XMP packet wrapped in `<?xpacket ...?>`.
    pub fn serialize_packet(&self) -> Result<Vec<u8>, MetadataError> {
        let mut working = self.clone();
        working.sync_direct_property_map_mutations();
        working.ensure_dom_scaffold();

        let mut buf = Vec::with_capacity(512);
        let mut writer = Writer::new(Cursor::new(&mut buf));

        let begin = working
            .xpacket_begin
            .as_deref()
            .unwrap_or(DEFAULT_XPACKET_BEGIN);
        writer
            .write_event(Event::PI(BytesPI::new(format!("xpacket {begin}"))))
            .map_err(xml_io_err)?;
        writer.get_mut().write_all(b"\n").map_err(xml_io_err)?;

        for node in &working.roots {
            write_node(&mut writer, node)?;
        }

        writer.get_mut().write_all(b"\n").map_err(xml_io_err)?;
        let end = working
            .xpacket_end
            .as_deref()
            .unwrap_or(DEFAULT_XPACKET_END);
        writer
            .write_event(Event::PI(BytesPI::new(format!("xpacket {end}"))))
            .map_err(xml_io_err)?;

        Ok(buf)
    }

    fn sync_direct_property_map_mutations(&mut self) {
        let keys_to_remove: Vec<String> = self.removed_keys.iter().cloned().collect();
        for key in keys_to_remove {
            if !self.properties.contains_key(&key) {
                self.apply_property_to_dom(&key, None);
            }
        }
        // Index all current DOM properties in a single pass to avoid O(P * A) scans.
        let dom_index = index_dom_properties(&self.roots);
        let entries: Vec<(String, String)> = self
            .properties
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, value) in entries {
            if !is_valid_qname(&key) || !is_prefix_known_or_declared(&self.roots, &key) {
                continue;
            }
            if dom_index.get(&key).map(String::as_str) != Some(value.as_str()) {
                self.ensure_dom_scaffold();
                self.apply_property_to_dom(&key, Some(&value));
            }
        }
    }

    fn ensure_dom_scaffold(&mut self) {
        if find_first_description_mut(&mut self.roots).is_some() {
            return;
        }
        let mut desc = XmlElement {
            name: "rdf:Description".to_owned(),
            attrs: vec![("rdf:about".to_owned(), String::new())],
            children: Vec::new(),
        };
        if self.roots.is_empty() {
            let rdf = XmlElement {
                name: "rdf:RDF".to_owned(),
                attrs: vec![("xmlns:rdf".to_owned(), RDF_NS.to_owned())],
                children: vec![XmlNode::Element(desc)],
            };
            if self.has_xmpmeta {
                let tk = self
                    .toolkit
                    .clone()
                    .unwrap_or_else(|| DEFAULT_XMP_TOOLKIT.to_owned());
                let xmpmeta = XmlElement {
                    name: "x:xmpmeta".to_owned(),
                    attrs: vec![
                        ("xmlns:x".to_owned(), XMP_META_NS.to_owned()),
                        ("x:xmptk".to_owned(), tk),
                    ],
                    children: vec![XmlNode::Element(rdf)],
                };
                self.roots.push(XmlNode::Element(xmpmeta));
            } else {
                self.roots.push(XmlNode::Element(rdf));
            }
        } else if let Some(rdf) = find_element_mut(&mut self.roots, "rdf:RDF") {
            rdf.children.push(XmlNode::Element(desc));
        } else if let Some(meta) = find_element_mut(&mut self.roots, "x:xmpmeta") {
            desc.attrs.push(("xmlns:rdf".to_owned(), RDF_NS.to_owned()));
            let rdf = XmlElement {
                name: "rdf:RDF".to_owned(),
                attrs: vec![("xmlns:rdf".to_owned(), RDF_NS.to_owned())],
                children: vec![XmlNode::Element(desc)],
            };
            meta.children.push(XmlNode::Element(rdf));
        } else {
            let rdf = XmlElement {
                name: "rdf:RDF".to_owned(),
                attrs: vec![("xmlns:rdf".to_owned(), RDF_NS.to_owned())],
                children: vec![XmlNode::Element(desc)],
            };
            self.roots.push(XmlNode::Element(rdf));
        }
    }

    fn apply_property_to_dom(&mut self, key: &str, value: Option<&str>) {
        // Track whether any existing `rdf:Description` already owned this key so we
        // update it in place rather than duplicating it in another description node.
        let mut updated_existing = false;
        let mut had_attr_in_existing = false;
        let root_ns = BTreeMap::new();

        visit_descriptions_mut_with_ns(&mut self.roots, &root_ns, &mut |desc, ns| {
            let mut idx = 0;
            while idx < desc.attrs.len() {
                let is_match = !is_ignored_description_attr(&desc.attrs[idx].0)
                    && canonicalize_qname(&desc.attrs[idx].0, ns) == key;
                if !is_match {
                    idx += 1;
                    continue;
                }
                had_attr_in_existing = true;
                match value {
                    Some(v) if !updated_existing => {
                        desc.attrs[idx].1 = v.to_owned();
                        updated_existing = true;
                        idx += 1;
                    }
                    _ => {
                        desc.attrs.remove(idx);
                    }
                }
            }

            let mut idx = 0;
            while idx < desc.children.len() {
                let is_match = matches!(&desc.children[idx], XmlNode::Element(el)
                    if canonicalize_qname(&el.name, ns) == key);
                if !is_match {
                    idx += 1;
                    continue;
                }
                match value {
                    Some(v) if !updated_existing && !had_attr_in_existing => {
                        if let XmlNode::Element(el) = &mut desc.children[idx] {
                            let el_name = el.name.clone();
                            update_element_value(el, &el_name, v);
                        }
                        updated_existing = true;
                        idx += 1;
                    }
                    _ => {
                        desc.children.remove(idx);
                    }
                }
            }
        });

        if updated_existing {
            return;
        }
        let Some(val) = value else {
            return;
        };

        let missing_ns = missing_namespace_for_key(&self.roots, key);
        if let Some(desc) = find_first_description_mut(&mut self.roots) {
            if let Some((xmlns_attr, uri)) = missing_ns {
                desc.attrs.push((xmlns_attr, uri.to_owned()));
            }
            if LANG_ALT_KEYS.contains(&key) {
                desc.children
                    .push(XmlNode::Element(make_lang_alt_element(key, val)));
            } else if BAG_KEYS.contains(&key) {
                desc.children
                    .push(XmlNode::Element(make_list_element(key, "rdf:Bag", val)));
            } else if SEQ_KEYS.contains(&key) {
                desc.children
                    .push(XmlNode::Element(make_list_element(key, "rdf:Seq", val)));
            } else {
                desc.attrs.push((key.to_owned(), val.to_owned()));
            }
        }
    }
}

/// Parses an XMP XML packet into an [`XmpDocument`] using `quick-xml`.
pub fn parse_xmp_packet(xml: &[u8]) -> Result<XmpDocument, MetadataError> {
    if xml.len() > MAX_XMP_BYTES {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "XMP packet exceeds maximum allowed size",
        ));
    }

    let text = std::str::from_utf8(xml).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "XMP packet is not valid UTF-8",
        )
    })?;
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    if trimmed.trim().is_empty() {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "XMP packet is empty",
        ));
    }

    let mut reader = Reader::from_str(trimmed);
    let mut stack: Vec<XmlElement> = Vec::new();
    let mut roots: Vec<XmlNode> = Vec::new();
    let mut xpacket_begin: Option<String> = None;
    let mut xpacket_end: Option<String> = None;
    let mut node_count: usize = 0;

    loop {
        match reader.read_event() {
            Ok(Event::Start(ev)) => {
                if stack.len() >= MAX_XML_DEPTH {
                    return Err(MetadataError::new(
                        MetadataErrorCode::UnsafePayload,
                        "XMP XML nesting depth exceeds limit",
                    ));
                }
                bump_node_count(&mut node_count)?;
                stack.push(parse_start_element(&ev, &mut node_count)?);
            }
            Ok(Event::Empty(ev)) => {
                bump_node_count(&mut node_count)?;
                let el = parse_start_element(&ev, &mut node_count)?;
                push_node(&mut stack, &mut roots, XmlNode::Element(el));
            }
            Ok(Event::End(ev)) => {
                let end_name = decode_name(ev.name().as_ref())?;
                let Some(el) = stack.pop() else {
                    return Err(MetadataError::new(
                        MetadataErrorCode::InvalidValue,
                        "unexpected closing XML tag in XMP packet",
                    ));
                };
                if el.name != end_name {
                    return Err(MetadataError::new(
                        MetadataErrorCode::InvalidValue,
                        "mismatched closing XML tag in XMP packet",
                    ));
                }
                push_node(&mut stack, &mut roots, XmlNode::Element(el));
            }
            Ok(Event::Text(ev)) => {
                let s = ev.decode().map_err(|err| {
                    MetadataError::new(MetadataErrorCode::InvalidValue, err.to_string())
                })?;
                if !s.is_empty() {
                    bump_node_count(&mut node_count)?;
                    push_text(&mut stack, &mut roots, &s);
                }
            }
            Ok(Event::GeneralRef(ev)) => {
                let resolved = resolve_general_ref(&ev)?;
                if !resolved.is_empty() {
                    bump_node_count(&mut node_count)?;
                    push_text(&mut stack, &mut roots, &resolved);
                }
            }
            Ok(Event::CData(ev)) => {
                let s = ev.decode().map_err(|err| {
                    MetadataError::new(MetadataErrorCode::InvalidValue, err.to_string())
                })?;
                bump_node_count(&mut node_count)?;
                push_node(&mut stack, &mut roots, XmlNode::CData(s.into_owned()));
            }
            Ok(Event::Comment(ev)) => {
                let s = ev.decode().map_err(|err| {
                    MetadataError::new(MetadataErrorCode::InvalidValue, err.to_string())
                })?;
                bump_node_count(&mut node_count)?;
                push_node(&mut stack, &mut roots, XmlNode::Comment(s.into_owned()));
            }
            Ok(Event::PI(ev)) => {
                let content = std::str::from_utf8(ev.as_ref()).map_err(|err| {
                    MetadataError::new(MetadataErrorCode::InvalidValue, err.to_string())
                })?;
                let pi = content.trim();
                if let Some(rest) = pi.strip_prefix("xpacket") {
                    let rest = rest.trim();
                    if rest.contains("begin=") {
                        xpacket_begin = Some(rest.to_owned());
                    } else if rest.contains("end=") {
                        xpacket_end = Some(rest.to_owned());
                    }
                } else {
                    bump_node_count(&mut node_count)?;
                    push_node(&mut stack, &mut roots, XmlNode::PI(pi.to_owned()));
                }
            }
            Ok(Event::Decl(_)) | Ok(Event::DocType(_)) => {
                // Ignore XML declaration / DOCTYPE safely (no external entity expansion).
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    format!("malformed XMP XML: {err}"),
                ));
            }
        }
    }

    if !stack.is_empty() {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "unclosed XML element in XMP packet",
        ));
    }

    let properties = index_dom_properties(&roots);
    let mut toolkit = None;
    let has_xmpmeta = find_element_ref(&roots, "x:xmpmeta").is_some();
    if let Some(meta) = find_element_ref(&roots, "x:xmpmeta")
        && let Some((_, tk)) = meta.attrs.iter().find(|(k, _)| k == "x:xmptk")
    {
        toolkit = Some(tk.clone());
    }

    Ok(XmpDocument {
        properties,
        toolkit,
        roots,
        xpacket_begin,
        xpacket_end,
        has_xmpmeta,
        removed_keys: BTreeSet::new(),
    })
}

/// Returns the `<file>.xmp` sidecar path for `media_path` (ADR 0009).
///
/// Preserves the original extension so `photo.jpg` and `photo.heic` in the
/// same folder map to distinct sidecars (`photo.jpg.xmp` and `photo.heic.xmp`).
pub fn sidecar_path_for(media_path: &Path) -> PathBuf {
    let mut os = OsString::from(media_path.as_os_str());
    os.push(".xmp");
    PathBuf::from(os)
}

/// Reads and parses the `<file>.xmp` sidecar associated with `media_path`.
///
/// Returns `Ok(None)` when the sidecar does not exist. Refuses cloud
/// placeholders before touching disk (ADR 0007).
pub fn read_sidecar(
    media_path: &Path,
    is_cloud_placeholder: bool,
) -> Result<Option<XmpDocument>, MetadataError> {
    if is_cloud_placeholder {
        return Err(MetadataError::new(
            MetadataErrorCode::CloudPlaceholderBlocked,
            "refusing to read XMP sidecar for cloud placeholder",
        ));
    }
    let sidecar = sidecar_path_for(media_path);
    let file = match File::open(&sidecar) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(xml_io_err(err));
        }
    };
    let mut bytes = Vec::new();
    let max_read = (MAX_XMP_BYTES as u64).saturating_add(1);
    file.take(max_read)
        .read_to_end(&mut bytes)
        .map_err(xml_io_err)?;
    if bytes.len() > MAX_XMP_BYTES {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "XMP sidecar exceeds maximum allowed size",
        ));
    }
    parse_xmp_packet(&bytes).map(Some)
}

/// Atomically writes `xmp_bytes` to the `<file>.xmp` sidecar for `media_path`.
///
/// Uses a unique sibling temp file, `sync_all()`, watcher suppression via
/// [`MetadataHooks::before_replace`], and atomic replacement via
/// [`MetadataHooks::replace_atomic`]. Refuses cloud placeholders before
/// creating any temp file (ADR 0007 / ADR 0009).
pub fn write_sidecar_atomic(
    media_path: &Path,
    xmp_bytes: &[u8],
    is_cloud_placeholder: bool,
    hooks: &dyn MetadataHooks,
) -> Result<PathBuf, MetadataError> {
    if is_cloud_placeholder {
        return Err(MetadataError::new(
            MetadataErrorCode::CloudPlaceholderBlocked,
            "refusing to write XMP sidecar for cloud placeholder",
        ));
    }
    if xmp_bytes.len() > MAX_XMP_BYTES {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "XMP sidecar payload exceeds maximum allowed size",
        ));
    }

    let sidecar_path = sidecar_path_for(media_path);
    let sidecar_name = sidecar_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            MetadataError::new(
                MetadataErrorCode::InvalidFileName,
                "XMP sidecar filename is missing or not valid UTF-8",
            )
        })?;
    let parent = sidecar_path.parent().unwrap_or_else(|| Path::new(""));
    let (tmp_path, mut tmp_file) = create_unique_sidecar_temp(parent, &sidecar_path, sidecar_name)?;
    // Arm cleanup guard ONLY after `create_new(true)` succeeded, and close
    // `tmp_file` inside the closure so the handle drops before `remove_file`.
    let mut guard = SidecarTempGuard::new(tmp_path.clone());
    let write_res = (|| -> Result<(), MetadataError> {
        tmp_file.write_all(xmp_bytes).map_err(xml_io_err)?;
        tmp_file.sync_all().map_err(xml_io_err)?;
        drop(tmp_file);
        Ok(())
    })();
    write_res?;

    hooks.before_replace(&sidecar_path)?;
    hooks.replace_atomic(&sidecar_path, &tmp_path)?;
    guard.disarm();
    Ok(sidecar_path)
}

fn create_unique_sidecar_temp(
    parent: &Path,
    sidecar_path: &Path,
    sidecar_name: &str,
) -> Result<(PathBuf, File), MetadataError> {
    let pid_bits = u64::from(std::process::id()).wrapping_shl(32);
    for _ in 0..MAX_TEMP_CREATE_ATTEMPTS {
        let seq = SIDECAR_TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let nonce = pid_bits ^ seq;
        let tmp_name = temp_file_name_for(sidecar_name, nonce)?;
        let tmp_path = if parent.as_os_str().is_empty() {
            PathBuf::from(tmp_name)
        } else {
            parent.join(tmp_name)
        };
        validate_same_directory(sidecar_path, &tmp_path)?;
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((tmp_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(xml_io_err(err)),
        }
    }
    Err(MetadataError::new(
        MetadataErrorCode::Io,
        "failed to allocate unique XMP sidecar staging file",
    ))
}

fn is_sensitive_gps_key(key: &str) -> bool {
    key.split_once(':')
        .is_some_and(|(_, local)| local.starts_with("GPS"))
}

fn is_valid_qname(key: &str) -> bool {
    let Some((prefix, local)) = key.split_once(':') else {
        return false;
    };
    if local.contains(':') {
        return false;
    }
    is_valid_ncname(prefix) && is_valid_ncname(local)
}

fn is_valid_ncname(part: &str) -> bool {
    let mut chars = part.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn is_prefix_known_or_declared(roots: &[XmlNode], key: &str) -> bool {
    let Some((prefix, _)) = key.split_once(':') else {
        return false;
    };
    if KNOWN_NAMESPACES.iter().any(|(p, _)| *p == prefix) {
        return true;
    }
    let xmlns_attr = format!("xmlns:{prefix}");
    namespace_declared_in_tree(roots, &xmlns_attr)
}

fn is_ignored_description_attr(key: &str) -> bool {
    key == "rdf:about" || key == "xmlns" || key.starts_with("xmlns:")
}

fn bump_node_count(count: &mut usize) -> Result<(), MetadataError> {
    *count = count.checked_add(1).ok_or_else(|| {
        MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "XMP XML node count overflow",
        )
    })?;
    if *count > MAX_XML_NODES {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "XMP XML node count exceeds limit",
        ));
    }
    Ok(())
}

fn decode_name(raw: &[u8]) -> Result<String, MetadataError> {
    std::str::from_utf8(raw)
        .map(str::to_owned)
        .map_err(|_| MetadataError::new(MetadataErrorCode::InvalidValue, "non-UTF-8 XML name"))
}

fn parse_start_element(
    ev: &BytesStart<'_>,
    node_count: &mut usize,
) -> Result<XmlElement, MetadataError> {
    let name = decode_name(ev.name().as_ref())?;
    let mut attrs = Vec::new();
    for attr_res in ev.attributes() {
        if attrs.len() >= MAX_XML_ATTRS_PER_ELEMENT {
            return Err(MetadataError::new(
                MetadataErrorCode::UnsafePayload,
                "XMP XML element attribute count exceeds limit",
            ));
        }
        bump_node_count(node_count)?;
        let attr = attr_res.map_err(|err| {
            MetadataError::new(
                MetadataErrorCode::InvalidValue,
                format!("malformed XMP attribute: {err}"),
            )
        })?;
        let key = decode_name(attr.key.as_ref())?;
        let val = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|err| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    format!("invalid XMP attribute escape: {err}"),
                )
            })?;
        attrs.push((key, val.into_owned()));
    }
    Ok(XmlElement {
        name,
        attrs,
        children: Vec::new(),
    })
}

fn resolve_general_ref(ev: &quick_xml::events::BytesRef<'_>) -> Result<String, MetadataError> {
    if let Some(ch) = ev.resolve_char_ref().map_err(|err| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            format!("invalid XML char ref: {err}"),
        )
    })? {
        return Ok(ch.to_string());
    }
    let name = ev
        .decode()
        .map_err(|err| MetadataError::new(MetadataErrorCode::InvalidValue, err.to_string()))?;
    let resolved = match name.as_ref() {
        "lt" => "<",
        "gt" => ">",
        "amp" => "&",
        "quot" => "\"",
        "apos" => "'",
        other => {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                format!("unsupported XML entity reference: {other}"),
            ));
        }
    };
    Ok(resolved.to_owned())
}

fn push_node(stack: &mut [XmlElement], roots: &mut Vec<XmlNode>, node: XmlNode) {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    } else {
        roots.push(node);
    }
}

fn push_text(stack: &mut [XmlElement], roots: &mut Vec<XmlNode>, s: &str) {
    let target = if let Some(parent) = stack.last_mut() {
        &mut parent.children
    } else {
        roots
    };
    if let Some(XmlNode::Text(existing)) = target.last_mut() {
        existing.push_str(s);
    } else {
        target.push(XmlNode::Text(s.to_owned()));
    }
}

fn write_node<W: Write>(writer: &mut Writer<W>, node: &XmlNode) -> Result<(), MetadataError> {
    match node {
        XmlNode::Element(el) => {
            let mut start = BytesStart::new(el.name.as_str());
            for (k, v) in &el.attrs {
                start.push_attribute((k.as_str(), v.as_str()));
            }
            if el.children.is_empty() {
                writer
                    .write_event(Event::Empty(start))
                    .map_err(xml_io_err)?;
            } else {
                writer
                    .write_event(Event::Start(start))
                    .map_err(xml_io_err)?;
                for child in &el.children {
                    write_node(writer, child)?;
                }
                writer
                    .write_event(Event::End(BytesEnd::new(el.name.as_str())))
                    .map_err(xml_io_err)?;
            }
        }
        XmlNode::Text(text) => {
            writer
                .write_event(Event::Text(BytesText::new(text)))
                .map_err(xml_io_err)?;
        }
        XmlNode::CData(text) => {
            writer
                .write_event(Event::CData(BytesCData::new(text)))
                .map_err(xml_io_err)?;
        }
        XmlNode::Comment(text) => {
            if text.contains("--") || text.ends_with('-') {
                return Err(MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "invalid XML comment content in XMP packet",
                ));
            }
            writer
                .write_event(Event::Comment(BytesText::from_escaped(text.as_str())))
                .map_err(xml_io_err)?;
        }
        XmlNode::PI(text) => {
            writer
                .write_event(Event::PI(BytesPI::new(text.as_str())))
                .map_err(xml_io_err)?;
        }
    }
    Ok(())
}

fn xml_io_err(err: std::io::Error) -> MetadataError {
    MetadataError::new(
        MetadataErrorCode::Io,
        format!("I/O error: {:?}", err.kind()),
    )
}

fn find_element_ref<'a>(nodes: &'a [XmlNode], name: &str) -> Option<&'a XmlElement> {
    for node in nodes {
        if let XmlNode::Element(el) = node {
            if el.name == name {
                return Some(el);
            }
            if let Some(found) = find_element_ref(&el.children, name) {
                return Some(found);
            }
        }
    }
    None
}

fn find_element_mut<'a>(nodes: &'a mut [XmlNode], name: &str) -> Option<&'a mut XmlElement> {
    for node in nodes {
        if let XmlNode::Element(el) = node {
            if el.name == name {
                return Some(el);
            }
            if let Some(found) = find_element_mut(&mut el.children, name) {
                return Some(found);
            }
        }
    }
    None
}

fn extend_ns_bindings(
    parent: &BTreeMap<String, String>,
    el: &XmlElement,
) -> BTreeMap<String, String> {
    let mut next = parent.clone();
    for (k, v) in &el.attrs {
        if let Some(prefix) = k.strip_prefix("xmlns:") {
            next.insert(prefix.to_owned(), v.clone());
        }
    }
    next
}

fn canonicalize_qname(raw: &str, ns: &BTreeMap<String, String>) -> String {
    let Some((prefix, local)) = raw.split_once(':') else {
        return raw.to_owned();
    };
    if let Some(uri) = ns.get(prefix)
        && let Some(&(canon_prefix, _)) = KNOWN_NAMESPACES
            .iter()
            .find(|(_, known_uri)| *known_uri == uri)
    {
        return format!("{canon_prefix}:{local}");
    }
    raw.to_owned()
}

fn index_dom_properties(roots: &[XmlNode]) -> BTreeMap<String, String> {
    let mut properties = BTreeMap::new();
    let root_ns = BTreeMap::new();
    visit_descriptions_with_ns(roots, &root_ns, &mut |desc, ns| {
        for (k, v) in &desc.attrs {
            if !is_ignored_description_attr(k) {
                properties.insert(canonicalize_qname(k, ns), v.clone());
            }
        }
        for child in &desc.children {
            if let XmlNode::Element(el) = child
                && let Some(val) = extract_element_property_value(el)
            {
                properties.insert(canonicalize_qname(&el.name, ns), val);
            }
        }
    });
    properties
}

fn visit_descriptions_with_ns(
    nodes: &[XmlNode],
    parent_ns: &BTreeMap<String, String>,
    f: &mut impl FnMut(&XmlElement, &BTreeMap<String, String>),
) {
    for node in nodes {
        if let XmlNode::Element(el) = node {
            let ns = extend_ns_bindings(parent_ns, el);
            if el.name == "rdf:Description" {
                f(el, &ns);
            } else {
                visit_descriptions_with_ns(&el.children, &ns, f);
            }
        }
    }
}

fn visit_descriptions_mut_with_ns(
    nodes: &mut [XmlNode],
    parent_ns: &BTreeMap<String, String>,
    f: &mut impl FnMut(&mut XmlElement, &BTreeMap<String, String>),
) {
    for node in nodes {
        if let XmlNode::Element(el) = node {
            let ns = extend_ns_bindings(parent_ns, el);
            if el.name == "rdf:Description" {
                f(el, &ns);
            } else {
                visit_descriptions_mut_with_ns(&mut el.children, &ns, f);
            }
        }
    }
}

fn find_first_description_mut(nodes: &mut [XmlNode]) -> Option<&mut XmlElement> {
    for node in nodes {
        if let XmlNode::Element(el) = node {
            if el.name == "rdf:Description" {
                return Some(el);
            }
            if let Some(found) = find_first_description_mut(&mut el.children) {
                return Some(found);
            }
        }
    }
    None
}

fn namespace_declared_in_tree(nodes: &[XmlNode], xmlns_attr: &str) -> bool {
    for node in nodes {
        if let XmlNode::Element(el) = node {
            if el.attrs.iter().any(|(k, _)| k == xmlns_attr) {
                return true;
            }
            if (el.name == "x:xmpmeta" || el.name == "rdf:RDF")
                && namespace_declared_in_tree(&el.children, xmlns_attr)
            {
                return true;
            }
        }
    }
    false
}

fn missing_namespace_for_key(roots: &[XmlNode], key: &str) -> Option<(String, &'static str)> {
    let (prefix, _) = key.split_once(':')?;
    let xmlns_attr = format!("xmlns:{prefix}");
    if namespace_declared_in_tree(roots, &xmlns_attr) {
        return None;
    }
    KNOWN_NAMESPACES
        .iter()
        .find(|(p, _)| *p == prefix)
        .map(|(_, uri)| (xmlns_attr, *uri))
}

fn direct_text_only(el: &XmlElement) -> Option<String> {
    let mut has_child_element = false;
    let mut out = String::new();
    for child in &el.children {
        match child {
            XmlNode::Element(_) => {
                has_child_element = true;
                break;
            }
            XmlNode::Text(t) | XmlNode::CData(t) => out.push_str(t),
            XmlNode::Comment(_) | XmlNode::PI(_) => {}
        }
    }
    if has_child_element { None } else { Some(out) }
}

fn extract_element_property_value(el: &XmlElement) -> Option<String> {
    if el
        .attrs
        .iter()
        .any(|(k, _)| k == "rdf:parseType" || k == "rdf:resource")
    {
        return None;
    }
    for child in &el.children {
        if let XmlNode::Element(container) = child {
            match container.name.as_str() {
                "rdf:Alt" => {
                    let mut first: Option<String> = None;
                    let mut x_default: Option<String> = None;
                    for li_node in &container.children {
                        if let XmlNode::Element(li) = li_node
                            && li.name == "rdf:li"
                            && let Some(text) = direct_text_only(li)
                        {
                            let is_default = li
                                .attrs
                                .iter()
                                .any(|(k, v)| k == "xml:lang" && v == "x-default");
                            if is_default {
                                x_default = Some(text);
                                break;
                            }
                            if first.is_none() {
                                first = Some(text);
                            }
                        }
                    }
                    return x_default.or(first);
                }
                "rdf:Bag" | "rdf:Seq" => {
                    let mut items = Vec::new();
                    for li_node in &container.children {
                        if let XmlNode::Element(li) = li_node
                            && li.name == "rdf:li"
                            && let Some(text) = direct_text_only(li)
                        {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                items.push(trimmed.to_owned());
                            }
                        }
                    }
                    return Some(items.join(", "));
                }
                _ => return None,
            }
        }
    }
    direct_text_only(el)
}

fn make_lang_alt_element(name: &str, value: &str) -> XmlElement {
    XmlElement {
        name: name.to_owned(),
        attrs: Vec::new(),
        children: vec![XmlNode::Element(XmlElement {
            name: "rdf:Alt".to_owned(),
            attrs: Vec::new(),
            children: vec![XmlNode::Element(XmlElement {
                name: "rdf:li".to_owned(),
                attrs: vec![("xml:lang".to_owned(), "x-default".to_owned())],
                children: vec![XmlNode::Text(value.to_owned())],
            })],
        })],
    }
}

fn make_list_element(name: &str, container_name: &str, csv: &str) -> XmlElement {
    let items: Vec<XmlNode> = csv
        .split([',', '，'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            XmlNode::Element(XmlElement {
                name: "rdf:li".to_owned(),
                attrs: Vec::new(),
                children: vec![XmlNode::Text(s.to_owned())],
            })
        })
        .collect();
    XmlElement {
        name: name.to_owned(),
        attrs: Vec::new(),
        children: vec![XmlNode::Element(XmlElement {
            name: container_name.to_owned(),
            attrs: Vec::new(),
            children: items,
        })],
    }
}

fn update_element_value(el: &mut XmlElement, key: &str, value: &str) {
    for child in &mut el.children {
        if let XmlNode::Element(container) = child {
            match container.name.as_str() {
                "rdf:Alt" => {
                    if let Some(pos) = container.children.iter().position(|n| {
                        matches!(n, XmlNode::Element(li) if li.name == "rdf:li"
                            && li.attrs.iter().any(|(k, v)| k == "xml:lang" && v == "x-default"))
                    }) {
                        if let XmlNode::Element(li) = &mut container.children[pos] {
                            li.children = vec![XmlNode::Text(value.to_owned())];
                        }
                    } else {
                        container.children.push(XmlNode::Element(XmlElement {
                            name: "rdf:li".to_owned(),
                            attrs: vec![("xml:lang".to_owned(), "x-default".to_owned())],
                            children: vec![XmlNode::Text(value.to_owned())],
                        }));
                    }
                    return;
                }
                "rdf:Bag" | "rdf:Seq" => {
                    let container_name = container.name.clone();
                    *el = make_list_element(key, &container_name, value);
                    return;
                }
                _ => {}
            }
        }
    }
    el.children = vec![XmlNode::Text(value.to_owned())];
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct RecordingHooks {
        before: RefCell<Vec<PathBuf>>,
        replaced: RefCell<Vec<(PathBuf, PathBuf)>>,
    }

    impl RecordingHooks {
        fn new() -> Self {
            Self {
                before: RefCell::new(Vec::new()),
                replaced: RefCell::new(Vec::new()),
            }
        }
    }

    impl MetadataHooks for RecordingHooks {
        fn before_replace(&self, target: &Path) -> Result<(), MetadataError> {
            self.before.borrow_mut().push(target.to_path_buf());
            Ok(())
        }

        fn replace_atomic(&self, target: &Path, staged: &Path) -> Result<(), MetadataError> {
            self.replaced
                .borrow_mut()
                .push((target.to_path_buf(), staged.to_path_buf()));
            fs::rename(staged, target)
                .map_err(|err| MetadataError::new(MetadataErrorCode::Io, err.to_string()))
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "albumen_xmp_test_{label}_{}_{}",
            std::process::id(),
            SIDECAR_TEMP_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parses_mutates_and_preserves_unknown_namespaces_and_nested_elements() {
        let sample = r#"<?xpacket begin="﻿" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="TestKit 1.0">
  <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
    <rdf:Description rdf:about=""
        xmlns:dc="http://purl.org/dc/elements/1.1/"
        xmlns:xmp="http://ns.adobe.com/xap/1.0/"
        xmlns:custom="http://example.com/custom/1.0/"
        xmp:Rating="3"
        xmp:Label="Yellow"
        custom:SecretFlag="keep-me">
      <dc:title>
        <rdf:Alt>
          <rdf:li xml:lang="en">English Title</rdf:li>
          <rdf:li xml:lang="x-default">Sunset &amp; Sea</rdf:li>
        </rdf:Alt>
      </dc:title>
      <dc:subject>
        <rdf:Bag>
          <rdf:li>travel</rdf:li>
          <rdf:li>ocean</rdf:li>
        </rdf:Bag>
      </dc:subject>
      <dc:creator>
        <rdf:Seq>
          <rdf:li>Alice</rdf:li>
          <rdf:li>Bob</rdf:li>
        </rdf:Seq>
      </dc:creator>
      <custom:Nested rdf:parseType="Resource">
        <custom:Item>alpha &lt;beta&gt;</custom:Item>
      </custom:Nested>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;

        let mut doc = parse_xmp_packet(sample.as_bytes()).expect("parse xmp");
        assert_eq!(doc.toolkit.as_deref(), Some("TestKit 1.0"));
        assert_eq!(doc.property("xmp:Rating"), Some("3"));
        assert_eq!(doc.property("xmp:Label"), Some("Yellow"));
        assert_eq!(doc.property("dc:title"), Some("Sunset & Sea"));
        assert_eq!(doc.property("dc:subject"), Some("travel, ocean"));
        assert_eq!(doc.property("dc:creator"), Some("Alice, Bob"));
        assert_eq!(doc.property("custom:SecretFlag"), Some("keep-me"));

        doc.set_property("xmp:Rating", "5");
        doc.set_property("dc:title", "Sunrise <Coast> \"2026\"");
        doc.set_property("dc:subject", "sunrise, coast, 2026");
        doc.set_property("aux:Lens", "FE 35mm F1.4 GM");
        doc.remove_property("xmp:Label");

        let serialized = doc.serialize_packet().expect("serialize xmp");
        let xml_str = std::str::from_utf8(&serialized).expect("utf8");
        assert!(xml_str.contains("<?xpacket begin="));
        assert!(xml_str.contains("<?xpacket end=\"w\"?>"));
        assert!(xml_str.contains("custom:SecretFlag=\"keep-me\""));
        assert!(xml_str.contains("<custom:Nested rdf:parseType=\"Resource\">"));
        assert!(xml_str.contains("alpha &lt;beta&gt;"));
        assert!(xml_str.contains("<rdf:li xml:lang=\"en\">English Title</rdf:li>"));

        let reparsed = parse_xmp_packet(&serialized).expect("reparse");
        assert_eq!(reparsed.property("xmp:Rating"), Some("5"));
        assert_eq!(reparsed.property("xmp:Label"), None);
        assert_eq!(
            reparsed.property("dc:title"),
            Some("Sunrise <Coast> \"2026\"")
        );
        assert_eq!(
            reparsed.property("dc:subject"),
            Some("sunrise, coast, 2026")
        );
        assert_eq!(reparsed.property("aux:Lens"), Some("FE 35mm F1.4 GM"));
        assert_eq!(reparsed.property("custom:SecretFlag"), Some("keep-me"));
    }

    #[test]
    fn sidecar_atomic_write_and_read_round_trip_and_blocks_cloud() {
        let dir = temp_dir("sidecar");
        let media = dir.join("clip.heic");
        assert_eq!(sidecar_path_for(&media), dir.join("clip.heic.xmp"));

        // Missing sidecar returns Ok(None).
        assert_eq!(read_sidecar(&media, false).expect("missing"), None);

        // Cloud placeholders fail before disk access.
        let hooks = RecordingHooks::new();
        assert_eq!(
            read_sidecar(&media, true).unwrap_err().code(),
            MetadataErrorCode::CloudPlaceholderBlocked
        );
        assert_eq!(
            write_sidecar_atomic(&media, b"<x/>", true, &hooks)
                .unwrap_err()
                .code(),
            MetadataErrorCode::CloudPlaceholderBlocked
        );
        assert!(hooks.before.borrow().is_empty());

        let mut doc = XmpDocument::default();
        doc.set_property("dc:title", "Kyoto Autumn");
        doc.set_property("xmp:Rating", "4");
        let bytes = doc.serialize_packet().expect("serialize");

        let written = write_sidecar_atomic(&media, &bytes, false, &hooks).expect("write sidecar");
        assert_eq!(written, dir.join("clip.heic.xmp"));
        assert_eq!(hooks.before.borrow().len(), 1);
        assert_eq!(hooks.replaced.borrow().len(), 1);

        let loaded = read_sidecar(&media, false)
            .expect("read sidecar")
            .expect("present");
        assert_eq!(loaded.property("dc:title"), Some("Kyoto Autumn"));
        assert_eq!(loaded.property("xmp:Rating"), Some("4"));

        // Confirm no temp file left behind.
        let entries: Vec<_> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(entries.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_output_redacts_gps_coordinates_and_rejects_malformed_xml() {
        let mut doc = XmpDocument::default();
        doc.set_property("exif:GPSLatitude", "35,40.5N");
        doc.set_property("exif:GPSLongitude", "139,45.1E");
        doc.set_property("dc:title", "Tokyo");
        let dbg = format!("{doc:?}");
        assert!(!dbg.contains("35,40.5N"));
        assert!(!dbg.contains("139,45.1E"));
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("Tokyo"));

        assert!(parse_xmp_packet(b"").is_err());
        assert!(parse_xmp_packet(b"<x:xmpmeta><rdf:RDF></x:xmpmeta>").is_err());
        assert!(parse_xmp_packet(&[0xFF, 0xFE]).is_err());
    }

    #[test]
    fn enforces_attr_limit_comment_round_trip_alias_ns_and_qname_validation() {
        // Attribute amplification limit (> MAX_XML_ATTRS_PER_ELEMENT).
        let mut many_attrs = String::from(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="""#,
        );
        for i in 0..=MAX_XML_ATTRS_PER_ELEMENT {
            many_attrs.push_str(&format!(r#" a{i}="v""#));
        }
        many_attrs.push_str("/></rdf:RDF></x:xmpmeta>");
        assert_eq!(
            parse_xmp_packet(many_attrs.as_bytes()).unwrap_err().code(),
            MetadataErrorCode::UnsafePayload
        );

        // Comments containing `&` must not double-escape across round trips, and
        // legacy namespace aliases (`xap:` -> `xmp:`) resolve and update in place.
        let sample = r#"<?xpacket begin="﻿" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
  <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
    <!-- A & B <C> -->
    <rdf:Description rdf:about=""
        xmlns:xap="http://ns.adobe.com/xap/1.0/"
        xmlns:custom="http://example.com/custom/1.0/"
        xap:Rating="2">
      <custom:EmptyRes rdf:parseType="Resource"/>
      <custom:Link rdf:resource="https://example.com/item"/>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
        let mut doc = parse_xmp_packet(sample.as_bytes()).expect("parse alias xmp");
        assert_eq!(doc.property("xmp:Rating"), Some("2"));
        assert_eq!(doc.property("custom:EmptyRes"), None);
        assert_eq!(doc.property("custom:Link"), None);

        doc.set_property("xmp:Rating", "4");
        assert!(doc.try_set_property("undeclared:Tag", "val").is_err());
        assert!(doc.try_set_property("bad key", "val").is_err());
        assert!(doc.try_set_property("dc:a:b", "val").is_err());
        doc.set_property("undeclared:Tag", "ignored");
        assert_eq!(doc.property("undeclared:Tag"), None);

        let once = doc.serialize_packet().expect("serialize once");
        let once_str = std::str::from_utf8(&once).expect("utf8 once");
        assert!(once_str.contains("<!-- A & B <C> -->"));
        assert!(!once_str.contains("&amp;"));
        assert!(once_str.contains("xap:Rating=\"4\""));
        assert!(!once_str.contains("xmp:Rating=\"4\""));

        let twice = parse_xmp_packet(&once)
            .expect("reparse once")
            .serialize_packet()
            .expect("serialize twice");
        let twice_str = std::str::from_utf8(&twice).expect("utf8 twice");
        assert!(twice_str.contains("<!-- A & B <C> -->"));

        // GPS redaction covers all `exif:GPS*` fields, not just lat/lon/alt.
        doc.set_property("exif:GPSDestLatitude", "35,41.0N");
        doc.set_property("exif:GPSAreaInformation", "Shinjuku");
        let dbg = format!("{doc:?}");
        assert!(!dbg.contains("35,41.0N"));
        assert!(!dbg.contains("Shinjuku"));
    }

    #[test]
    fn write_sidecar_atomic_does_not_delete_foreign_staging_file_on_collision() {
        let dir = temp_dir("collision");
        let media = dir.join("photo.heic");
        let sidecar_name = "photo.heic.xmp";
        // Pre-create the exact next nonce path simulating another live writer.
        let pid_bits = u64::from(std::process::id()).wrapping_shl(32);
        let peek = SIDECAR_TEMP_NONCE.load(Ordering::Relaxed);
        let foreign_name = temp_file_name_for(sidecar_name, pid_bits ^ peek).expect("tmp name");
        let foreign_path = dir.join(&foreign_name);
        let mut foreign = File::create(&foreign_path).expect("create foreign");
        foreign
            .write_all(b"keep-other-writer")
            .expect("write foreign");
        drop(foreign);

        let hooks = RecordingHooks::new();
        let written =
            write_sidecar_atomic(&media, b"<x/>", false, &hooks).expect("retry succeeded");
        assert_eq!(written, dir.join(sidecar_name));
        assert!(
            foreign_path.exists(),
            "must not delete foreign staging file"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
