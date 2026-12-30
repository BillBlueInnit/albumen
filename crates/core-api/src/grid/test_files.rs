//! Files that several tests need.
#![forbid(unsafe_code)]

pub(crate) const LIVE_ID: &str = "4A1F0E6C-93B2-4C5D-8E7F-0123456789AB";

fn atom(kind: &[u8], body: &[u8]) -> Vec<u8> {
    let size = (body.len() as u32 + 8).to_be_bytes();
    [&size, kind, body].concat()
}

/// The skeleton of a movie, with the identifier of a Live Photo.
pub(crate) fn live_movie() -> Vec<u8> {
    let key = atom(b"mdta", b"com.apple.quicktime.content.identifier");
    let keys = atom(
        b"keys",
        &[&[0, 0, 0, 0, 0, 0, 0, 1], key.as_slice()].concat(),
    );
    let value = atom(
        b"data",
        &[&[0, 0, 0, 1, 0, 0, 0, 0], LIVE_ID.as_bytes()].concat(),
    );
    let list = atom(b"ilst", &atom(&[0, 0, 0, 1], &value));
    let meta = atom(b"meta", &[atom(b"hdlr", &[0; 24]), keys, list].concat());
    [
        atom(b"ftyp", b"qt  \0\0\0\0"),
        atom(b"mdat", &[7; 64]),
        atom(b"moov", &meta),
    ]
    .concat()
}
