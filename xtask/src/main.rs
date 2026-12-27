//! Repository checks that clippy and cargo-deny cannot express.
//!
//! `cargo xtask lint` runs all of them; CI runs it on every push.
#![forbid(unsafe_code)]
#![allow(clippy::print_stdout, reason = "command-line tool")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Crates allowed to contain `unsafe` (ADR 0022).
const UNSAFE_ALLOWED: &[&str] = &["platform-win"];

/// The only internal crate `crates/app` may depend on (ADR 0005).
const APP_ALLOWED_INTERNAL: &str = "albumen-core-api";

/// Crates that must never appear in Cargo.lock, with the reason.
const BANNED_PACKAGES: &[(&str, &str)] = &[
    (
        "cmake",
        "builds C/C++ from source; hurts clean builds (ADR 0004)",
    ),
    (
        "aws-lc-sys",
        "needs cmake/nasm; use native-tls for HTTPS (ADR 0017)",
    ),
    ("aws-lc-fips-sys", "needs cmake/nasm (ADR 0017)"),
    ("openssl-src", "vendored OpenSSL build (ADR 0004)"),
    ("libheif-sys", "use the system HEIF codec (ADR 0008)"),
    ("libavif-sys", "use the system AVIF codec (ADR 0008)"),
    ("dav1d-sys", "use the system AV1 codec (ADR 0008)"),
    ("ffmpeg-sys-next", "use the OS media framework (ADR 0013)"),
    ("libmpv-sys", "use the OS media framework (ADR 0013)"),
    ("skia-bindings", "the Slint renderer is FemtoVG (ADR 0002)"),
    ("tokio", "no async runtime in Albumen (ADR 0012)"),
    ("rexiv2", "exiv2 is GPL (ADR 0003)"),
    ("gexiv2-sys", "exiv2 is GPL (ADR 0003)"),
];

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("lint") => lint(),
        _ => {
            eprintln!("usage: cargo xtask lint");
            ExitCode::FAILURE
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace root")
        .to_path_buf()
}

fn lint() -> ExitCode {
    let root = root();
    let mut errors = Vec::new();
    check_crates(&root, &mut errors);
    check_app_layering(&root, &mut errors);
    check_colors(&root, &mut errors);
    check_lockfile(&root, &mut errors);

    if errors.is_empty() {
        println!("xtask lint: ok");
        ExitCode::SUCCESS
    } else {
        for e in &errors {
            eprintln!("error: {e}");
        }
        eprintln!("xtask lint: {} problem(s)", errors.len());
        ExitCode::FAILURE
    }
}

fn read(path: &Path, errors: &mut Vec<String>) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(s) => Some(s),
        Err(e) => {
            errors.push(format!("{}: {e}", path.display()));
            None
        }
    }
}

/// Every crate inherits workspace lints and forbids unsafe (except allowed ones).
fn check_crates(root: &Path, errors: &mut Vec<String>) {
    let mut dirs: Vec<PathBuf> = match fs::read_dir(root.join("crates")) {
        Ok(rd) => rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect(),
        Err(e) => {
            errors.push(format!("crates/: {e}"));
            return;
        }
    };
    dirs.push(root.join("xtask"));

    for dir in dirs {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        if let Some(manifest) = read(&dir.join("Cargo.toml"), errors) {
            let inherits = manifest
                .split("[lints]")
                .nth(1)
                .is_some_and(|rest| rest.trim_start().starts_with("workspace = true"));
            if !inherits {
                errors.push(format!(
                    "{name}/Cargo.toml: must contain `[lints]` + `workspace = true`"
                ));
            }
        }

        if UNSAFE_ALLOWED.contains(&name.as_str()) {
            continue;
        }
        for file in ["src/lib.rs", "src/main.rs"] {
            let path = dir.join(file);
            if !path.exists() {
                continue;
            }
            if let Some(src) = read(&path, errors)
                && !src.contains("#![forbid(unsafe_code)]")
            {
                errors.push(format!(
                    "{name}/{file}: missing `#![forbid(unsafe_code)]` (only {UNSAFE_ALLOWED:?} may use unsafe)"
                ));
            }
        }
    }
}

/// The app may depend on `albumen-core-api` only, never on lower crates.
fn check_app_layering(root: &Path, errors: &mut Vec<String>) {
    let path = root.join("crates/app/Cargo.toml");
    let Some(manifest) = read(&path, errors) else {
        return;
    };
    for line in manifest.lines() {
        let line = line.trim_start();
        if !line.starts_with("albumen-") {
            continue;
        }
        let key: String = line
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if key != APP_ALLOWED_INTERNAL {
            errors.push(format!(
                "crates/app/Cargo.toml: depends on `{key}`; the app may only use `{APP_ALLOWED_INTERNAL}` (ADR 0005)"
            ));
        }
    }
}

/// Color literals are only allowed in crates/app/ui/theme.slint (ADR 0015).
fn check_colors(root: &Path, errors: &mut Vec<String>) {
    let ui = root.join("crates/app/ui");
    let mut files = Vec::new();
    collect_slint(&ui, &mut files);
    for file in files {
        if file.file_name().is_some_and(|n| n == "theme.slint") {
            continue;
        }
        let Some(src) = read(&file, errors) else {
            continue;
        };
        let rel = file
            .strip_prefix(root)
            .unwrap_or(&file)
            .display()
            .to_string();
        for (i, line) in src.lines().enumerate() {
            let code = strip_strings_and_comments(line);
            if let Some(what) = find_color_literal(&code) {
                errors.push(format!(
                    "{rel}:{}: color literal `{what}`; use a Theme property (ADR 0015)",
                    i + 1
                ));
            }
        }
    }
}

fn collect_slint(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            collect_slint(&path, out);
        } else if path.extension().is_some_and(|e| e == "slint") {
            out.push(path);
        }
    }
}

/// Blanks out string contents and drops `//` comments (single-line view).
fn strip_strings_and_comments(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_string = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_string {
            if c == '\\' {
                chars.next();
            } else if c == '"' {
                in_string = false;
                out.push('"');
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push('"');
            }
            '/' if chars.peek() == Some(&'/') => break,
            _ => out.push(c),
        }
    }
    out
}

fn find_color_literal(code: &str) -> Option<String> {
    for func in ["rgb(", "rgba(", "hsv(", "hsva(", "Colors."] {
        if let Some(pos) = code.find(func) {
            let before = code[..pos].chars().next_back();
            if !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                return Some(func.trim_end_matches('(').to_string());
            }
        }
    }
    let bytes = code.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'#' {
            continue;
        }
        let digits = bytes[i + 1..]
            .iter()
            .take_while(|c| c.is_ascii_hexdigit())
            .count();
        let next = bytes.get(i + 1 + digits).copied();
        let terminated = !next.is_some_and(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_');
        if terminated && matches!(digits, 3 | 4 | 6 | 8) {
            return Some(String::from_utf8_lossy(&bytes[i..=i + digits]).into_owned());
        }
    }
    None
}

/// Rejects dependencies that build C/C++ from source, pull in GPL code, or
/// contradict an architecture decision.
fn check_lockfile(root: &Path, errors: &mut Vec<String>) {
    let path = root.join("Cargo.lock");
    if !path.exists() {
        return;
    }
    let Some(lock) = read(&path, errors) else {
        return;
    };
    for line in lock.lines() {
        let Some(name) = line
            .strip_prefix("name = \"")
            .and_then(|rest| rest.strip_suffix('"'))
        else {
            continue;
        };
        if let Some((_, why)) = BANNED_PACKAGES.iter().find(|(n, _)| *n == name) {
            errors.push(format!("Cargo.lock: banned package `{name}`: {why}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_hex_colors() {
        assert_eq!(find_color_literal("background: #fff;"), Some("#fff".into()));
        assert_eq!(
            find_color_literal("c: #11223344;"),
            Some("#11223344".into())
        );
        assert_eq!(find_color_literal("c: rgb(1, 2, 3);"), Some("rgb".into()));
        assert_eq!(find_color_literal("c: Colors.red;"), Some("Colors.".into()));
        assert_eq!(find_color_literal("background: Theme.surface;"), None);
        assert_eq!(find_color_literal("c: #12345;"), None);
    }

    #[test]
    fn ignores_strings_and_comments() {
        let code = strip_strings_and_comments(r##"text: "#fff"; // #000"##);
        assert_eq!(find_color_literal(&code), None);
    }
}
