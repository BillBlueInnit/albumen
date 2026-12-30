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
    let written = write_sidecar_atomic(&media, b"<x/>", false, &hooks).expect("retry succeeded");
    assert_eq!(written, dir.join(sidecar_name));
    assert!(
        foreign_path.exists(),
        "must not delete foreign staging file"
    );

    let _ = fs::remove_dir_all(&dir);
}
