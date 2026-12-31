//! Repository checks that clippy and cargo-deny cannot express.
//!
//! `cargo xtask lint` runs all of them; CI runs it on every push.
#![forbid(unsafe_code)]
#![allow(clippy::print_stdout, reason = "command-line tool")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Crates allowed to contain `unsafe` (`platform-win` and `platform-linux` OS FFI, `metadata-ffi` C ABI; ADR 0022).
const UNSAFE_ALLOWED: &[&str] = &[
    "platform-win",
    "platform-linux",
    "platform-mac",
    "metadata-ffi",
];

/// Internal crates each crate may depend on (ADR 0005, ARCHITECTURE.md section 2).
/// A new crate must be listed here before `cargo xtask lint` accepts it.
const CRATE_LAYERS: &[(&str, &[&str])] = &[
    ("app", &["albumen-core-api"]),
    (
        "core-api",
        &[
            "albumen-db",
            "albumen-decode",
            "albumen-jobs",
            "albumen-media",
            "albumen-metadata",
            "albumen-model",
            "albumen-platform-linux",
            "albumen-platform-mac",
            "albumen-platform-win",
            "albumen-scan",
            "albumen-thumb",
        ],
    ),
    ("thumb", &["albumen-decode", "albumen-model"]),
    (
        "decode",
        &[
            "albumen-model",
            "albumen-platform-linux",
            "albumen-platform-mac",
            "albumen-platform-win",
        ],
    ),
    (
        "media",
        &[
            "albumen-model",
            "albumen-platform-linux",
            "albumen-platform-mac",
            "albumen-platform-win",
        ],
    ),
    (
        "scan",
        &[
            "albumen-model",
            "albumen-platform-linux",
            "albumen-platform-mac",
            "albumen-platform-win",
        ],
    ),
    ("db", &["albumen-model"]),
    ("jobs", &["albumen-model"]),
    ("metadata-ffi", &["albumen-metadata"]),
    ("metadata", &["albumen-model"]),
    ("model", &[]),
    ("platform-linux", &[]),
    ("platform-mac", &[]),
    ("platform-win", &[]),
];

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
    (
        "lcms2-sys",
        "use pure-Rust moxcms for color management (ADR 0014)",
    ),
];

/// Exact lint tokens permitted inside the single scoped `#[allow(...)]` on
/// `mod slint_ui` in `crates/app/src/main.rs` (Slint 1.19 macro expansion).
const ALLOWED_SLINT_UI_LINTS: &[&str] = &[
    "unsafe_code",
    "unreachable_pub",
    "missing_debug_implementations",
    "clippy::unwrap_used",
    "clippy::todo",
];

/// Sorted CSS/Slint named colors (excluding `transparent`, which is allowed).
const NAMED_CSS_COLORS: &[&str] = &[
    "aliceblue",
    "antiquewhite",
    "aqua",
    "aquamarine",
    "azure",
    "beige",
    "bisque",
    "black",
    "blanchedalmond",
    "blue",
    "blueviolet",
    "brown",
    "burlywood",
    "cadetblue",
    "chartreuse",
    "chocolate",
    "coral",
    "cornflowerblue",
    "cornsilk",
    "crimson",
    "cyan",
    "darkblue",
    "darkcyan",
    "darkgoldenrod",
    "darkgray",
    "darkgreen",
    "darkgrey",
    "darkkhaki",
    "darkmagenta",
    "darkolivegreen",
    "darkorange",
    "darkorchid",
    "darkred",
    "darksalmon",
    "darkseagreen",
    "darkslateblue",
    "darkslategray",
    "darkslategrey",
    "darkturquoise",
    "darkviolet",
    "deeppink",
    "deepskyblue",
    "dimgray",
    "dimgrey",
    "dodgerblue",
    "firebrick",
    "floralwhite",
    "forestgreen",
    "fuchsia",
    "gainsboro",
    "ghostwhite",
    "gold",
    "goldenrod",
    "gray",
    "green",
    "greenyellow",
    "grey",
    "honeydew",
    "hotpink",
    "indianred",
    "indigo",
    "ivory",
    "khaki",
    "lavender",
    "lavenderblush",
    "lawngreen",
    "lemonchiffon",
    "lightblue",
    "lightcoral",
    "lightcyan",
    "lightgoldenrodyellow",
    "lightgray",
    "lightgreen",
    "lightgrey",
    "lightpink",
    "lightsalmon",
    "lightseagreen",
    "lightskyblue",
    "lightslategray",
    "lightslategrey",
    "lightsteelblue",
    "lightyellow",
    "lime",
    "limegreen",
    "linen",
    "magenta",
    "maroon",
    "mediumaquamarine",
    "mediumblue",
    "mediumorchid",
    "mediumpurple",
    "mediumseagreen",
    "mediumslateblue",
    "mediumspringgreen",
    "mediumturquoise",
    "mediumvioletred",
    "midnightblue",
    "mintcream",
    "mistyrose",
    "moccasin",
    "navajowhite",
    "navy",
    "oldlace",
    "olive",
    "olivedrab",
    "orange",
    "orangered",
    "orchid",
    "palegoldenrod",
    "palegreen",
    "paleturquoise",
    "palevioletred",
    "papayawhip",
    "peachpuff",
    "peru",
    "pink",
    "plum",
    "powderblue",
    "purple",
    "rebeccapurple",
    "red",
    "rosybrown",
    "royalblue",
    "saddlebrown",
    "salmon",
    "sandybrown",
    "seagreen",
    "seashell",
    "sienna",
    "silver",
    "skyblue",
    "slateblue",
    "slategray",
    "slategrey",
    "snow",
    "springgreen",
    "steelblue",
    "tan",
    "teal",
    "thistle",
    "tomato",
    "turquoise",
    "violet",
    "wheat",
    "white",
    "whitesmoke",
    "yellow",
    "yellowgreen",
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
    check_layering(&root, &mut errors);
    check_colors(&root, &mut errors);
    check_translations(&root, &mut errors);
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
    dirs.sort();
    dirs.push(root.join("xtask"));

    for dir in dirs {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        if let Some(manifest) = read(&dir.join("Cargo.toml"), errors)
            && !manifest_inherits_workspace_lints(&manifest)
        {
            errors.push(format!(
                "{name}/Cargo.toml: must contain `[lints]` + `workspace = true`"
            ));
        }

        if UNSAFE_ALLOWED.contains(&name.as_str()) {
            for file in ["src/lib.rs", "src/main.rs"] {
                let path = dir.join(file);
                if !path.exists() {
                    continue;
                }
                if let Some(src) = read(&path, errors) {
                    let no_comments = strip_rust_comments(&src);
                    if !inner_attr_has_lint(&no_comments, "deny", "unsafe_op_in_unsafe_fn") {
                        errors.push(format!(
                            "{name}/{file}: missing `#![deny(unsafe_op_in_unsafe_fn)]` (ADR 0022)"
                        ));
                    }
                }
            }
            continue;
        }

        for file in ["src/lib.rs", "src/main.rs", "build.rs"] {
            let path = dir.join(file);
            if !path.exists() {
                continue;
            }
            if let Some(src) = read(&path, errors) {
                if name == "app" && file == "src/main.rs" {
                    check_app_main_unsafe(&src, errors);
                } else if !has_forbid_unsafe_attr(&src) {
                    errors.push(format!(
                        "{name}/{file}: missing `#![forbid(unsafe_code)]` (only {UNSAFE_ALLOWED:?} may use unsafe)"
                    ));
                }
            }
        }

        for subdir in ["examples", "src/bin"] {
            let sub_path = dir.join(subdir);
            if !sub_path.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            collect_ext(&sub_path, "rs", &mut files);
            files.sort();
            for path in files {
                if let Some(src) = read(&path, errors)
                    && !has_forbid_unsafe_attr(&src)
                {
                    let rel = path.strip_prefix(&dir).unwrap_or(&path).display();
                    errors.push(format!(
                        "{name}/{rel}: missing `#![forbid(unsafe_code)]` (only {UNSAFE_ALLOWED:?} may use unsafe)"
                    ));
                }
            }
        }

        if name == "app" {
            check_app_submodules(&dir.join("src"), errors);
        }
    }
}

/// Checks `[lints]` + `workspace = true` while ignoring TOML comments and blank lines.
fn manifest_inherits_workspace_lints(manifest: &str) -> bool {
    let mut saw_lints = false;
    for raw_line in manifest.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if saw_lints {
            if line.starts_with('[') {
                return false;
            }
            if let Some((k, v)) = split_toml_kv(line) {
                let key = unquote_toml(k.trim());
                let val = v.trim();
                if key == "workspace" && val == "true" {
                    return true;
                }
                continue;
            }
            return false;
        }
        if line == "[lints]" {
            saw_lints = true;
        }
    }
    false
}

/// Every non-entry `.rs` module in `crates/app/src/` must forbid `unsafe`.
fn check_app_submodules(src_dir: &Path, errors: &mut Vec<String>) {
    let bin_dir = src_dir.join("bin");
    let mut files = Vec::new();
    collect_ext(src_dir, "rs", &mut files);
    files.sort();
    for path in files {
        if path == src_dir.join("main.rs") || path.starts_with(&bin_dir) {
            continue;
        }
        if let Some(src) = read(&path, errors)
            && !has_forbid_unsafe_attr(&src)
        {
            let rel = path
                .strip_prefix(src_dir.parent().unwrap_or(src_dir))
                .unwrap_or(&path)
                .display();
            errors.push(format!(
                "app/{rel}: missing `#![forbid(unsafe_code)]` (only `app/src/main.rs` `mod slint_ui` may opt in for Slint macro expansion)"
            ));
        }
    }
}

fn has_forbid_unsafe_attr(src: &str) -> bool {
    let no_comments = strip_rust_comments(src);
    inner_attr_has_lint(&no_comments, "forbid", "unsafe_code")
}

/// `app/src/main.rs` may use `#![deny(unsafe_code)]` strictly to allow
/// Slint 1.19's `ItemTreeVTable_static!` macro expansion inside `mod slint_ui`.
fn check_app_main_unsafe(src: &str, errors: &mut Vec<String>) {
    let no_comments = strip_rust_comments(src);
    let no_strings = strip_rust_strings(&no_comments);

    if has_forbidden_unsafe_item(&no_strings) {
        errors.push(
            "app/src/main.rs: contains `unsafe {`, `unsafe fn`, `unsafe impl`, `unsafe trait`, `unsafe extern`, or `unsafe mod`"
                .to_string(),
        );
    }

    let attrs = parse_rust_attrs(&no_comments);
    let mut allows = Vec::new();
    for attr in &attrs {
        for item in parse_meta_items(attr.body) {
            if attr.is_inner {
                if meta_item_allows_or_expects(&item, "unsafe_code") {
                    errors.push(
                        "app/src/main.rs: crate-level `#![allow/expect(unsafe_code)]` (including `cfg_attr`) is forbidden"
                            .into(),
                    );
                }
            } else {
                match item {
                    MetaItem::List {
                        name: "allow",
                        args,
                    } => {
                        if meta_args_contain_lint(args, "unsafe_code") {
                            allows.push(attr);
                        }
                    }
                    MetaItem::List {
                        name: "expect",
                        args,
                    } => {
                        if meta_args_contain_lint(args, "unsafe_code") {
                            errors.push(
                                "app/src/main.rs: `#[expect(unsafe_code)]` is forbidden".into(),
                            );
                        }
                    }
                    MetaItem::List {
                        name: "cfg_attr",
                        args,
                    } if cfg_attr_allows_or_expects(args, "unsafe_code") => {
                        errors.push(
                            "app/src/main.rs: `#[cfg_attr(..., allow/expect(unsafe_code))]` is forbidden"
                                .into(),
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    if allows.len() > 1 {
        errors.push(format!(
            "app/src/main.rs: found {} `#[allow(unsafe_code...)]` attributes; at most one is permitted on `mod slint_ui`",
            allows.len()
        ));
    }

    let has_forbid = inner_attr_has_lint(&no_comments, "forbid", "unsafe_code");
    if has_forbid {
        if !allows.is_empty() {
            errors.push(
                "app/src/main.rs: unexpected `#[allow(unsafe_code)]` alongside `#![forbid(unsafe_code)]`"
                    .into(),
            );
        }
        return;
    }

    if !inner_attr_has_lint(&no_comments, "deny", "unsafe_code") {
        errors.push(
            "app/src/main.rs: missing `#![forbid(unsafe_code)]` or scoped `#![deny(unsafe_code)]`"
                .into(),
        );
        return;
    }

    let Some(allow_attr) = allows.first() else {
        errors.push(
            "app/src/main.rs: `#![deny(unsafe_code)]` requires the single scoped `#[allow(unsafe_code, ..., reason = \"...\")]` on `mod slint_ui`"
                .into(),
        );
        return;
    };

    validate_slint_ui_allow_attr(allow_attr.body, errors);

    let after = no_comments[allow_attr.end + 1..].trim_start();
    if !is_scoped_slint_ui_mod(after) {
        errors.push(
            "app/src/main.rs: `#[allow(unsafe_code)]` must apply strictly to `mod slint_ui { slint::include_modules!(); }`"
                .into(),
        );
    }
}

fn validate_slint_ui_allow_attr(body: &str, errors: &mut Vec<String>) {
    let top_items = parse_meta_items(body);
    if top_items.len() != 1 {
        errors.push(
            "app/src/main.rs: `#[allow(unsafe_code, ...)]` must contain only a single `allow(...)` meta list"
                .into(),
        );
        return;
    }
    let Some(MetaItem::List { name, args }) = top_items.first() else {
        errors.push("app/src/main.rs: malformed `#[allow(...)]` attribute".into());
        return;
    };
    if *name != "allow" {
        errors.push("app/src/main.rs: expected `allow(...)` attribute".into());
        return;
    }

    let mut has_reason = false;
    for item in parse_meta_items(args) {
        match item {
            MetaItem::NameValue { key: "reason", val } => {
                if is_non_empty_rust_string_literal(val) {
                    has_reason = true;
                } else {
                    errors.push(
                        "app/src/main.rs: `reason = ...` must be a non-empty string literal".into(),
                    );
                }
            }
            MetaItem::Word(w) => {
                let normalized = normalize_ws(w);
                if !ALLOWED_SLINT_UI_LINTS.contains(&normalized.as_str()) {
                    errors.push(format!(
                        "app/src/main.rs: disallowed lint `{normalized}` in `mod slint_ui` `#[allow(...)]` (allowed: {ALLOWED_SLINT_UI_LINTS:?})"
                    ));
                }
            }
            MetaItem::NameValue { key, .. } => {
                errors.push(format!(
                    "app/src/main.rs: unexpected argument `{key} = ...` inside `mod slint_ui` `#[allow(...)]`"
                ));
            }
            MetaItem::List { name, .. } => {
                errors.push(format!(
                    "app/src/main.rs: unexpected nested meta list `{name}(...)` inside `mod slint_ui` `#[allow(...)]`"
                ));
            }
        }
    }
    if !has_reason {
        errors.push(
            "app/src/main.rs: `#[allow(unsafe_code)]` must include a real `reason = \"...\"` argument"
                .into(),
        );
    }
}

struct RustAttr<'a> {
    is_inner: bool,
    end: usize,
    body: &'a str,
}

enum MetaItem<'a> {
    Word(&'a str),
    NameValue { key: &'a str, val: &'a str },
    List { name: &'a str, args: &'a str },
}

fn parse_rust_attrs(no_comments: &str) -> Vec<RustAttr<'_>> {
    let mut attrs = Vec::new();
    let bytes = no_comments.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = skip_rust_literal(no_comments, i) {
            i = end;
            continue;
        }
        if bytes[i] == b'#' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let is_inner = if j < bytes.len() && bytes[j] == b'!' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                true
            } else {
                false
            };
            if j < bytes.len() && bytes[j] == b'[' {
                let body_start = j + 1;
                let mut k = body_start;
                let mut bracket_depth = 1usize;
                let mut end = None;
                while k < bytes.len() {
                    if let Some(lit_end) = skip_rust_literal(no_comments, k) {
                        k = lit_end;
                        continue;
                    }
                    if bytes[k] == b'[' {
                        bracket_depth += 1;
                    } else if bytes[k] == b']' {
                        bracket_depth -= 1;
                        if bracket_depth == 0 {
                            end = Some(k);
                            break;
                        }
                    }
                    k += 1;
                }
                if let Some(close_idx) = end {
                    attrs.push(RustAttr {
                        is_inner,
                        end: close_idx,
                        body: &no_comments[body_start..close_idx],
                    });
                    i = close_idx + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    attrs
}

fn parse_meta_items(s: &str) -> Vec<MetaItem<'_>> {
    let mut items = Vec::new();
    let bytes = s.as_bytes();
    let mut seg_start = 0usize;
    let mut paren_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(lit_end) = skip_rust_literal(s, i) {
            i = lit_end;
            continue;
        }
        match bytes[i] {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b',' if paren_depth == 0 => {
                push_meta_item(&s[seg_start..i], &mut items);
                seg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    push_meta_item(&s[seg_start..], &mut items);
    items
}

fn push_meta_item<'a>(raw: &'a str, out: &mut Vec<MetaItem<'a>>) {
    let seg = raw.trim();
    if seg.is_empty() {
        return;
    }
    let bytes = seg.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(lit_end) = skip_rust_literal(seg, i) {
            i = lit_end;
            continue;
        }
        if bytes[i] == b'(' {
            let name = seg[..i].trim();
            if let Some(close_pos) = find_matching_paren(seg, i)
                && seg[close_pos + 1..].trim().is_empty()
            {
                out.push(MetaItem::List {
                    name,
                    args: &seg[i + 1..close_pos],
                });
                return;
            }
            break;
        }
        if bytes[i] == b'=' {
            let key = seg[..i].trim();
            let val = seg[i + 1..].trim();
            out.push(MetaItem::NameValue { key, val });
            return;
        }
        i += 1;
    }
    out.push(MetaItem::Word(seg));
}

fn find_matching_paren(s: &str, open_idx: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = open_idx;
    while i < bytes.len() {
        if let Some(lit_end) = skip_rust_literal(s, i) {
            i = lit_end;
            continue;
        }
        if bytes[i] == b'(' {
            depth += 1;
        } else if bytes[i] == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn inner_attr_has_lint(no_comments: &str, kind: &str, lint: &str) -> bool {
    parse_rust_attrs(no_comments)
        .into_iter()
        .filter(|a| a.is_inner)
        .any(|attr| {
            parse_meta_items(attr.body)
                .into_iter()
                .any(|item| matches!(item, MetaItem::List { name, args } if name == kind && meta_args_contain_lint(args, lint)))
        })
}

fn meta_item_allows_or_expects(item: &MetaItem<'_>, lint: &str) -> bool {
    match item {
        MetaItem::List { name, args } if matches!(*name, "allow" | "expect") => {
            meta_args_contain_lint(args, lint)
        }
        MetaItem::List { name, args } if *name == "cfg_attr" => {
            cfg_attr_allows_or_expects(args, lint)
        }
        _ => false,
    }
}

fn cfg_attr_allows_or_expects(args: &str, lint: &str) -> bool {
    parse_meta_items(args)
        .into_iter()
        .skip(1)
        .any(|item| meta_item_allows_or_expects(&item, lint))
}

fn meta_args_contain_lint(args: &str, target_lint: &str) -> bool {
    parse_meta_items(args)
        .into_iter()
        .any(|item| matches!(item, MetaItem::Word(w) if normalize_ws(w) == target_lint))
}

fn normalize_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_ascii_whitespace()).collect()
}

fn is_non_empty_rust_string_literal(val: &str) -> bool {
    let bytes = val.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes[0] == b'"' {
        return skip_normal_string(bytes, 0) == Some(bytes.len())
            && !val[1..val.len().saturating_sub(1)].trim().is_empty();
    }
    if bytes[0] == b'r' {
        let mut h = 0usize;
        while 1 + h < bytes.len() && bytes[1 + h] == b'#' {
            h += 1;
        }
        if 1 + h < bytes.len() && bytes[1 + h] == b'"' {
            let content_start = 2 + h;
            let end = skip_raw_string(bytes, 0);
            if end == Some(bytes.len()) && bytes.len() >= content_start + 1 + h {
                let content_end = bytes.len() - 1 - h;
                return !val[content_start..content_end].trim().is_empty();
            }
        }
    }
    false
}

fn is_scoped_slint_ui_mod(after_attr: &str) -> bool {
    let Some(rest) = after_attr.strip_prefix("mod") else {
        return false;
    };
    if !rest.starts_with(|c: char| c.is_ascii_whitespace()) {
        return false;
    }
    let Some(rest) = rest.trim_start().strip_prefix("slint_ui") else {
        return false;
    };
    let rest = rest.trim_start();
    let Some(rest) = rest.strip_prefix('{') else {
        return false;
    };
    let mut depth = 1usize;
    let mut body_end = None;
    let mut i = 0usize;
    let bytes = rest.as_bytes();
    while i < bytes.len() {
        if let Some(lit_end) = skip_rust_literal(rest, i) {
            i = lit_end;
            continue;
        }
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    body_end = Some(i);
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let Some(end) = body_end else {
        return false;
    };
    normalize_ws(&rest[..end]) == "slint::include_modules!();"
}

fn has_forbidden_unsafe_item(no_strings: &str) -> bool {
    let bytes = no_strings.as_bytes();
    let kw = b"unsafe";
    let mut i = 0;
    while i + kw.len() <= bytes.len() {
        if &bytes[i..i + kw.len()] == kw {
            let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let after_idx = i + kw.len();
            let next_ok = after_idx == bytes.len()
                || !(bytes[after_idx].is_ascii_alphanumeric() || bytes[after_idx] == b'_');
            if prev_ok && next_ok {
                let tail = no_strings[after_idx..].trim_start();
                if tail.starts_with('{')
                    || starts_with_keyword(tail, "fn")
                    || starts_with_keyword(tail, "impl")
                    || starts_with_keyword(tail, "trait")
                    || starts_with_keyword(tail, "extern")
                    || starts_with_keyword(tail, "mod")
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn starts_with_keyword(s: &str, kw: &str) -> bool {
    let Some(rest) = s.strip_prefix(kw) else {
        return false;
    };
    !rest
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_normal_string(bytes: &[u8], quote_idx: usize) -> Option<usize> {
    if bytes.get(quote_idx) != Some(&b'"') {
        return None;
    }
    let mut i = quote_idx + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = (i + 2).min(bytes.len()),
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    Some(bytes.len())
}

fn skip_raw_string(bytes: &[u8], r_idx: usize) -> Option<usize> {
    if bytes.get(r_idx) != Some(&b'r') {
        return None;
    }
    let mut j = r_idx + 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    let mut i = j + 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(bytes.len())
}

fn skip_char_literal(s: &str, quote_idx: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(quote_idx) != Some(&b'\'') {
        return None;
    }
    let rest = &s[quote_idx + 1..];
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if first == '\\' {
        let (_, esc) = chars.next()?;
        if esc == 'u' {
            let (_, open) = chars.next()?;
            if open != '{' {
                return None;
            }
            let mut saw_digit = false;
            loop {
                let (_, ch) = chars.next()?;
                if ch == '}' {
                    break;
                }
                if ch.is_ascii_hexdigit() || ch == '_' {
                    saw_digit = true;
                } else {
                    return None;
                }
            }
            if !saw_digit {
                return None;
            }
        } else if esc == 'x' {
            let (_, d1) = chars.next()?;
            let (_, d2) = chars.next()?;
            if !d1.is_ascii_hexdigit() || !d2.is_ascii_hexdigit() {
                return None;
            }
        }
        let (close_off, close_ch) = chars.next()?;
        if close_ch == '\'' {
            return Some(quote_idx + 1 + close_off + 1);
        }
        None
    } else if first != '\'' && first != '\n' && first != '\r' {
        let (close_off, close_ch) = chars.next()?;
        if close_ch == '\'' {
            return Some(quote_idx + 1 + close_off + 1);
        }
        None
    } else {
        None
    }
}

/// If a Rust string, raw string, byte string, C string, char, or byte-char
/// literal starts at byte index `i`, returns the exclusive byte end offset.
fn skip_rust_literal(s: &str, i: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
    match bytes.get(i)? {
        b'"' => skip_normal_string(bytes, i),
        b'\'' => skip_char_literal(s, i),
        b'r' if prev_ok => skip_raw_string(bytes, i),
        b'b' | b'c' if prev_ok => match bytes.get(i + 1) {
            Some(b'"') => skip_normal_string(bytes, i + 1),
            Some(b'r') => skip_raw_string(bytes, i + 1),
            Some(b'\'') if bytes[i] == b'b' => skip_char_literal(s, i + 1),
            _ => None,
        },
        _ => None,
    }
}

fn strip_rust_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut block_depth = 0usize;
    while i < bytes.len() {
        if block_depth > 0 {
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_depth += 1;
                i += 2;
            } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_depth -= 1;
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if let Some(end) = skip_rust_literal(src, i) {
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_depth = 1;
            i += 2;
            continue;
        }
        let Some(ch) = src[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_rust_strings(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let bytes = code.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(end) = skip_rust_literal(code, i) {
            let lit = &code[i..end];
            if lit.starts_with('\'') || lit.starts_with("b'") {
                if lit.starts_with("b'") {
                    out.push_str("b' '");
                } else {
                    out.push_str("' '");
                }
            } else {
                out.push('"');
                for ch in lit.chars() {
                    if ch == '\n' {
                        out.push('\n');
                    }
                }
                out.push('"');
            }
            i = end;
            continue;
        }
        let Some(ch) = code[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The app may depend on `albumen-core-api` only, never on lower crates.
/// Checks every crate against [`CRATE_LAYERS`], so a shortcut between layers fails
/// the lint instead of waiting for a reviewer to notice it.
fn check_layering(root: &Path, errors: &mut Vec<String>) {
    let mut dirs = Vec::new();
    match fs::read_dir(root.join("crates")) {
        Ok(entries) => dirs.extend(entries.filter_map(Result::ok).map(|e| e.path())),
        Err(e) => errors.push(format!("crates/: {e}")),
    }
    dirs.retain(|dir| dir.is_dir());
    dirs.sort();
    for dir in dirs {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some((layer, allowed)) = CRATE_LAYERS.iter().find(|(layer, _)| *layer == name) else {
            errors.push(format!(
                "crates/{name}: not listed in `CRATE_LAYERS` (xtask/src/main.rs)"
            ));
            continue;
        };
        if let Some(manifest) = read(&dir.join("Cargo.toml"), errors) {
            check_layering_manifest(
                &Layer {
                    name: layer,
                    allowed,
                },
                &manifest,
                errors,
            );
        }
    }
}

struct Layer<'a> {
    name: &'a str,
    allowed: &'a [&'a str],
}

impl Layer<'_> {
    fn check(&self, dependency: &str, errors: &mut Vec<String>) {
        if dependency.starts_with("albumen-") && !self.allowed.contains(&dependency) {
            errors.push(format!(
                "crates/{}/Cargo.toml: depends on `{dependency}`; allowed internal crates: {:?} (ADR 0005)",
                self.name, self.allowed
            ));
        }
    }
}

fn check_layering_manifest(layer: &Layer<'_>, manifest: &str, errors: &mut Vec<String>) {
    let mut section_is_dep = false;
    for raw_line in manifest.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let inner = line
                .strip_prefix("[[")
                .and_then(|s| s.strip_suffix("]]"))
                .or_else(|| line.strip_prefix('[').and_then(|s| s.strip_suffix(']')))
                .unwrap_or("")
                .trim();
            let segs = split_toml_key_segments(inner);
            section_is_dep = is_dep_segments(&segs);
            if section_is_dep {
                for seg in &segs {
                    layer.check(&unquote_toml(seg), errors);
                }
            }
            continue;
        }

        let Some((lhs, rhs)) = split_toml_kv(line) else {
            continue;
        };
        let key_segs = split_toml_key_segments(lhs);
        let in_dep_ctx = section_is_dep || is_dep_segments(&key_segs);
        if !in_dep_ctx {
            continue;
        }
        for seg in &key_segs {
            layer.check(&unquote_toml(seg), errors);
        }
        let last_key = key_segs.last().map(|s| unquote_toml(s)).unwrap_or_default();
        check_dep_value(layer, &last_key, rhs.trim(), errors);
    }
}

fn check_dep_value(layer: &Layer<'_>, key: &str, val: &str, errors: &mut Vec<String>) {
    if key == "package" {
        layer.check(&unquote_toml(val), errors);
        return;
    }
    if key == "path" {
        let rel = unquote_toml(val).replace('\\', "/");
        if rel == ".." || rel.starts_with("../") || rel.contains("/../") {
            errors.push(format!(
                "crates/{}/Cargo.toml: relative path dependency `{rel}` is forbidden; use a workspace dependency (ADR 0005)",
                layer.name
            ));
        }
        return;
    }
    if let Some(inner) = val.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        for entry in split_toml_inline_entries(inner) {
            let Some((ek, ev)) = split_toml_kv(entry) else {
                continue;
            };
            let esegs = split_toml_key_segments(ek);
            for seg in &esegs {
                layer.check(&unquote_toml(seg), errors);
            }
            let elast = esegs.last().map(|s| unquote_toml(s)).unwrap_or_default();
            check_dep_value(layer, &elast, ev.trim(), errors);
        }
    }
}

fn is_dep_segments(segs: &[String]) -> bool {
    let is_dep_key = |s: &str| {
        matches!(
            s,
            "dependencies" | "dev-dependencies" | "build-dependencies"
        )
    };
    match segs {
        [first, ..] if is_dep_key(&unquote_toml(first)) => true,
        [first, _target, third, ..]
            if unquote_toml(first) == "target" && is_dep_key(&unquote_toml(third)) =>
        {
            true
        }
        _ => false,
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => return &line[..i],
                _ => {}
            }
        }
        i += 1;
    }
    line
}

fn split_toml_kv(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'=' => return Some((line[..i].trim(), line[i + 1..].trim())),
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn split_toml_key_segments(key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = key.as_bytes();
    let mut seg_start = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'.' => {
                    let s = key[seg_start..i].trim();
                    if !s.is_empty() {
                        out.push(s.to_string());
                    }
                    seg_start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    let tail = key[seg_start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

fn split_toml_inline_entries(inner: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = inner.as_bytes();
    let mut start = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'{' => brace_depth += 1,
                b'}' => brace_depth = brace_depth.saturating_sub(1),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = bracket_depth.saturating_sub(1),
                b',' if brace_depth == 0 && bracket_depth == 0 => {
                    let s = inner[start..i].trim();
                    if !s.is_empty() {
                        out.push(s);
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn unquote_toml(s: &str) -> String {
    let trimmed = s.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        return inner.to_string();
    }
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|x| x.strip_suffix('\''))
    {
        return inner.to_string();
    }
    trimmed.to_string()
}

/// Color literals are only allowed in crates/app/ui/theme.slint (ADR 0015).
fn check_colors(root: &Path, errors: &mut Vec<String>) {
    let ui = root.join("crates/app/ui");
    let mut files = Vec::new();
    collect_slint(&ui, &mut files);
    files.sort();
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
        check_slint_source_colors(&rel, &src, errors);
    }
}

fn check_slint_source_colors(rel: &str, src: &str, errors: &mut Vec<String>) {
    let mut in_block_comment = false;
    let mut in_color_prop = false;
    for (i, line) in src.lines().enumerate() {
        let code = strip_slint_strings_and_comments(line, &mut in_block_comment);
        if let Some(what) = find_color_literal_with_context(&code, &mut in_color_prop) {
            errors.push(format!(
                "{rel}:{}: color literal `{what}`; use a Theme property (ADR 0015)",
                i + 1
            ));
        }
    }
}

fn collect_slint(dir: &Path, out: &mut Vec<PathBuf>) {
    collect_ext(dir, "slint", out);
}

fn collect_ext(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            collect_ext(&path, ext, out);
        } else if path.extension().is_some_and(|e| e == ext) {
            out.push(path);
        }
    }
}

fn check_translations(root: &Path, errors: &mut Vec<String>) {
    let ui = root.join("crates/app/ui");
    let mut files = Vec::new();
    collect_slint(&ui, &mut files);
    files.sort();

    let mut used = std::collections::BTreeMap::new();
    for file in files {
        let rel = file
            .strip_prefix(root)
            .unwrap_or(&file)
            .display()
            .to_string();
        let Some(src) = read(&file, errors) else {
            continue;
        };
        match extract_slint_translations(&src) {
            Ok(entries) => {
                for (line, msgid) in entries {
                    used.entry(msgid).or_insert_with(|| format!("{rel}:{line}"));
                }
            }
            Err(err) => errors.push(format!("{rel}: {err}")),
        }
    }

    for lang in ["en", "zh_CN"] {
        let rel = format!("crates/app/translations/{lang}/LC_MESSAGES/albumen.po");
        let path = root.join(&rel);
        let Some(src) = read(&path, errors) else {
            continue;
        };
        match parse_po_catalog(&src) {
            Ok(catalog) => {
                for problem in check_catalog_entries(&rel, &used, &catalog) {
                    errors.push(problem);
                }
            }
            Err(err) => errors.push(format!("{rel}: {err}")),
        }
    }
}

fn check_catalog_entries(
    catalog_label: &str,
    used: &std::collections::BTreeMap<String, String>,
    catalog: &std::collections::BTreeMap<String, String>,
) -> Vec<String> {
    let mut problems = Vec::new();
    for (msgid, location) in used {
        if !catalog.contains_key(msgid) {
            problems.push(format!(
                "{catalog_label}: missing msgid {msgid:?} (used at {location})"
            ));
        }
    }
    for msgid in catalog.keys() {
        if !used.contains_key(msgid) {
            problems.push(format!(
                "{catalog_label}: unused msgid {msgid:?} (no @tr reference in crates/app/ui)"
            ));
        }
    }
    problems
}

fn hex_digit(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some(u32::from(b - b'0')),
        b'a'..=b'f' => Some(u32::from(b - b'a' + 10)),
        b'A'..=b'F' => Some(u32::from(b - b'A' + 10)),
        _ => None,
    }
}

fn push_char_utf8(out: &mut Vec<u8>, value: u32) -> Result<(), String> {
    let Some(c) = char::from_u32(value) else {
        return Err(format!("invalid unicode escape U+{value:04X}"));
    };
    let mut buf = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    Ok(())
}

fn parse_quoted_string(bytes: &[u8], pos: &mut usize) -> Result<String, String> {
    if bytes.get(*pos) != Some(&b'"') {
        return Err(format!("expected string literal at byte {pos}"));
    }
    *pos += 1;
    let mut out = Vec::new();
    while let Some(&b) = bytes.get(*pos) {
        *pos += 1;
        match b {
            b'"' => {
                return String::from_utf8(out)
                    .map_err(|err| format!("invalid UTF-8 string: {err}"));
            }
            b'\\' => {
                let Some(&esc) = bytes.get(*pos) else {
                    return Err("unterminated escape sequence".to_string());
                };
                *pos += 1;
                match esc {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'0' => out.push(0),
                    b'\\' => out.push(b'\\'),
                    b'"' => out.push(b'"'),
                    b'\'' => out.push(b'\''),
                    b'x' => {
                        let hi = bytes
                            .get(*pos)
                            .and_then(|b| hex_digit(*b))
                            .ok_or_else(|| "bad \\x escape".to_string())?;
                        let lo = bytes
                            .get(*pos + 1)
                            .and_then(|b| hex_digit(*b))
                            .ok_or_else(|| "bad \\x escape".to_string())?;
                        *pos += 2;
                        out.push(((hi << 4) | lo) as u8);
                    }
                    b'u' if bytes.get(*pos) == Some(&b'{') => {
                        *pos += 1;
                        let start = *pos;
                        let mut value = 0u32;
                        while bytes.get(*pos) != Some(&b'}') {
                            let Some(&digit) = bytes.get(*pos) else {
                                return Err("unterminated \\u{...} escape".to_string());
                            };
                            let Some(d) = hex_digit(digit) else {
                                return Err("bad hex digit in \\u{...}".to_string());
                            };
                            value = value
                                .checked_mul(16)
                                .and_then(|v| v.checked_add(d))
                                .ok_or_else(|| "unicode escape overflow".to_string())?;
                            *pos += 1;
                        }
                        if *pos == start {
                            return Err("empty \\u{} escape".to_string());
                        }
                        *pos += 1;
                        push_char_utf8(&mut out, value)?;
                    }
                    b'u' => {
                        let mut value = 0u32;
                        for _ in 0..4 {
                            let Some(&digit) = bytes.get(*pos) else {
                                return Err("short \\uXXXX escape".to_string());
                            };
                            let Some(d) = hex_digit(digit) else {
                                return Err("bad hex digit in \\uXXXX".to_string());
                            };
                            value = (value << 4) | d;
                            *pos += 1;
                        }
                        push_char_utf8(&mut out, value)?;
                    }
                    other => return Err(format!("unknown string escape \\{}", char::from(other))),
                }
            }
            other => out.push(other),
        }
    }
    Err("unterminated string literal".to_string())
}

fn skip_slint_space_and_comments(bytes: &[u8], mut i: usize) -> Result<usize, String> {
    loop {
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i..].starts_with(b"/*") {
            let start = i;
            i += 2;
            while i < bytes.len() && !bytes[i..].starts_with(b"*/") {
                i += 1;
            }
            if i >= bytes.len() {
                return Err(format!("unterminated block comment at byte {start}"));
            }
            i += 2;
        } else {
            return Ok(i);
        }
    }
}

/// Returns `(line, msgid)` for every `@tr(...)` outside comments and strings.
fn extract_slint_translations(src: &str) -> Result<Vec<(usize, String)>, String> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            i = parse_quoted_end(bytes, i)?;
            continue;
        }
        if bytes[i..].starts_with(b"//") || bytes[i..].starts_with(b"/*") {
            i = skip_slint_space_and_comments(bytes, i)?;
            continue;
        }
        if bytes[i..].starts_with(b"@tr") {
            let line = 1 + bytes[..i].iter().filter(|&&b| b == b'\n').count();
            let mut p = skip_slint_space_and_comments(bytes, i + 3)?;
            if bytes.get(p) != Some(&b'(') {
                i += 3;
                continue;
            }
            p = skip_slint_space_and_comments(bytes, p + 1)?;
            if bytes.get(p) != Some(&b'"') {
                return Err(format!(
                    "line {line}: @tr requires a literal string first argument"
                ));
            }
            let mut msgid = parse_quoted_string(bytes, &mut p)?;
            p = skip_slint_space_and_comments(bytes, p)?;
            if bytes[p..].starts_with(b"=>") {
                p = skip_slint_space_and_comments(bytes, p + 2)?;
                msgid = parse_quoted_string(bytes, &mut p)
                    .map_err(|err| format!("line {line}: {err}"))?;
            }
            out.push((line, msgid));
            i = p;
            continue;
        }
        i += 1;
    }
    Ok(out)
}

fn parse_quoted_end(bytes: &[u8], mut i: usize) -> Result<usize, String> {
    let _ = parse_quoted_string(bytes, &mut i)?;
    Ok(i)
}

fn flush_po_entry(
    cur_id: &mut Option<String>,
    cur_str: &mut Option<String>,
    out: &mut std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    if let Some(id) = cur_id.take() {
        let value = cur_str.take().unwrap_or_default();
        if !id.is_empty() && out.insert(id.clone(), value).is_some() {
            return Err(format!("duplicate msgid {id:?}"));
        }
    } else {
        *cur_str = None;
    }
    Ok(())
}

fn parse_po_catalog(src: &str) -> Result<std::collections::BTreeMap<String, String>, String> {
    let mut out = std::collections::BTreeMap::new();
    let mut cur_id: Option<String> = None;
    let mut cur_str: Option<String> = None;
    // 0 = other, 1 = msgid, 2 = msgstr
    let mut field = 0u8;

    for (index, raw_line) in src.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bytes = line.as_bytes();
        let mut p = 0;
        let value = if let Some(rest) = line.strip_prefix("msgid ") {
            flush_po_entry(&mut cur_id, &mut cur_str, &mut out)?;
            let rest_bytes = rest.as_bytes();
            let mut q = 0;
            let text = parse_quoted_string(rest_bytes, &mut q)
                .map_err(|err| format!("line {}: {err}", index + 1))?;
            if !rest_bytes[q..].iter().all(u8::is_ascii_whitespace) {
                return Err(format!(
                    "line {}: trailing characters after msgid",
                    index + 1
                ));
            }
            cur_id = Some(text);
            field = 1;
            continue;
        } else if let Some(rest) = line.strip_prefix("msgstr ") {
            if cur_id.is_none() {
                return Err(format!("line {}: msgstr without msgid", index + 1));
            }
            let rest_bytes = rest.as_bytes();
            let mut q = 0;
            let text = parse_quoted_string(rest_bytes, &mut q)
                .map_err(|err| format!("line {}: {err}", index + 1))?;
            if !rest_bytes[q..].iter().all(u8::is_ascii_whitespace) {
                return Err(format!(
                    "line {}: trailing characters after msgstr",
                    index + 1
                ));
            }
            cur_str = Some(text);
            field = 2;
            continue;
        } else if bytes.first() == Some(&b'"') {
            parse_quoted_string(bytes, &mut p)
                .map_err(|err| format!("line {}: {err}", index + 1))?
        } else if line.starts_with("msgctxt ") {
            flush_po_entry(&mut cur_id, &mut cur_str, &mut out)?;
            field = 0;
            continue;
        } else {
            return Err(format!(
                "line {}: unsupported PO syntax `{line}`",
                index + 1
            ));
        };

        if !bytes[p..].iter().all(u8::is_ascii_whitespace) {
            return Err(format!(
                "line {}: trailing characters after string",
                index + 1
            ));
        }
        match field {
            1 => cur_id.get_or_insert_with(String::new).push_str(&value),
            2 => cur_str.get_or_insert_with(String::new).push_str(&value),
            _ => {}
        }
    }
    flush_po_entry(&mut cur_id, &mut cur_str, &mut out)?;
    Ok(out)
}

/// Blanks out string contents, drops `//` comments, and tracks `/* ... */`
/// block comments across lines.
fn strip_slint_strings_and_comments(line: &str, in_block_comment: &mut bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_string = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if *in_block_comment {
            if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                *in_block_comment = false;
            }
            continue;
        }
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
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                *in_block_comment = true;
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
fn find_color_literal(code: &str) -> Option<String> {
    let mut in_color_prop = false;
    find_color_literal_with_context(code, &mut in_color_prop)
}

fn find_color_literal_with_context(code: &str, in_color_prop: &mut bool) -> Option<String> {
    for func in ["rgb", "rgba", "hsv", "hsva"] {
        for (pos, _) in code.match_indices(func) {
            let before = code[..pos].chars().next_back();
            let after = code[pos + func.len()..].trim_start();
            if !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                && after.starts_with('(')
            {
                return Some(func.to_string());
            }
        }
    }
    for (pos, _) in code.match_indices("Colors.") {
        let before = code[..pos].chars().next_back();
        if !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Some("Colors.".to_string());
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

    find_bare_named_color(code, in_color_prop)
}

fn find_bare_named_color(code: &str, in_color_prop: &mut bool) -> Option<String> {
    let mut start = 0usize;
    let bytes = code.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b';' || b == b'{' || b == b'}' {
            let seg = &code[start..i];
            if let Some(hit) = check_named_color_segment(seg, in_color_prop) {
                return Some(hit);
            }
            *in_color_prop = false;
            start = i + 1;
        }
    }
    check_named_color_segment(&code[start..], in_color_prop)
}

fn check_named_color_segment(seg: &str, in_color_prop: &mut bool) -> Option<String> {
    let rhs = if let Some(colon_pos) = find_property_colon(seg) {
        let lhs = seg[..colon_pos].trim();
        if !lhs.is_empty() {
            *in_color_prop = is_color_property_decl(lhs);
            &seg[colon_pos + 1..]
        } else if *in_color_prop {
            &seg[colon_pos + 1..]
        } else {
            return None;
        }
    } else if *in_color_prop {
        seg
    } else {
        return None;
    };

    if !*in_color_prop {
        return None;
    }

    let bytes = rhs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let tok_start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let prev = tok_start.checked_sub(1).map(|p| bytes[p]);
            let prev2 = tok_start.checked_sub(2).map(|p| bytes[p]);
            let next = bytes.get(i).copied();
            let is_double_colon = prev == Some(b':') && prev2 == Some(b':');
            let prev_ok = !matches!(prev, Some(b'.' | b'-' | b'_')) && !is_double_colon;
            let next_ok = !matches!(next, Some(b'-' | b'_' | b'(' | b'.'));
            if prev_ok && next_ok {
                let tok = &rhs[tok_start..i];
                if tok != "transparent" && NAMED_CSS_COLORS.binary_search(&tok).is_ok() {
                    return Some(tok.to_string());
                }
            }
            continue;
        }
        i += 1;
    }
    None
}

fn find_property_colon(seg: &str) -> Option<usize> {
    let bytes = seg.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b':' {
            if bytes.get(i + 1) == Some(&b':') {
                i += 2;
                continue;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_color_property_decl(lhs: &str) -> bool {
    if lhs.contains("<color>") {
        return true;
    }
    let prop = lhs.split_ascii_whitespace().next_back().unwrap_or(lhs);
    matches!(
        prop,
        "color" | "background" | "fill" | "stroke" | "colorize"
    ) || prop.ends_with("-color")
        || prop.ends_with("-background")
        || prop.ends_with("-fill")
        || prop.ends_with("-stroke")
        || prop.ends_with("-tint")
        || prop.ends_with("-backdrop")
}

/// Desktop targets whose resolved Cargo dependency graphs must stay free of
/// `BANNED_PACKAGES`. Checking per target avoids false positives from
/// unreachable lockfile entries (e.g. Slint's iOS-only `skia-bindings` edge
/// or `wasm32`-only `tokio` edge) without weakening `BANNED_PACKAGES`.
const DESKTOP_TARGETS: &[&str] = &[
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu",
    "aarch64-apple-darwin",
];

/// Rejects dependencies that build C/C++ from source, pull in GPL code, or
/// contradict an architecture decision on any resolved desktop target graph.
fn check_lockfile(root: &Path, errors: &mut Vec<String>) {
    if !root.join("Cargo.lock").exists() {
        errors.push(
            "Cargo.lock is missing; run `cargo check` to generate a lockfile before linting".into(),
        );
        return;
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    for target in DESKTOP_TARGETS {
        let mut output = match run_cargo_tree(&cargo, root, target, true) {
            Ok(out) => out,
            Err(e) => {
                errors.push(format!(
                    "failed to run `cargo tree` for target `{target}`: {e}"
                ));
                continue;
            }
        };
        if !output.status.success() {
            let offline_stderr = String::from_utf8_lossy(&output.stderr);
            let is_cache_miss = offline_stderr.contains("--offline was specified")
                || offline_stderr.contains("failed to download")
                || offline_stderr.contains("attempting to make an HTTP request");
            if is_cache_miss {
                output = match run_cargo_tree(&cargo, root, target, false) {
                    Ok(out) => out,
                    Err(e) => {
                        errors.push(format!(
                            "failed to run `cargo tree` for target `{target}`: {e}"
                        ));
                        continue;
                    }
                };
            }
        }
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            errors.push(format!(
                "`cargo tree --target {target}` failed ({}): {}",
                output.status,
                stderr.trim()
            ));
            continue;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        check_target_graph(target, &stdout, errors);
    }
}

fn run_cargo_tree(
    cargo: &std::ffi::OsStr,
    root: &Path,
    target: &str,
    offline: bool,
) -> std::io::Result<std::process::Output> {
    let mut cmd = std::process::Command::new(cargo);
    cmd.current_dir(root).arg("tree");
    if offline {
        cmd.arg("--offline");
    }
    cmd.args([
        "--workspace",
        "--locked",
        "--target",
        target,
        "--edges",
        "normal,build,dev",
        "--prefix",
        "none",
        "--format",
        "{p}",
    ]);
    cmd.output()
}

fn check_target_graph(target: &str, tree_stdout: &str, errors: &mut Vec<String>) {
    let mut reported = std::collections::BTreeSet::new();
    for line in tree_stdout.lines() {
        let Some(name) = line.split_ascii_whitespace().next() else {
            continue;
        };
        if let Some((_, why)) = BANNED_PACKAGES.iter().find(|(n, _)| *n == name)
            && reported.insert(name)
        {
            errors.push(format!("target `{target}`: banned package `{name}`: {why}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slint_translations_skip_comments_and_decode_literals() {
        let src = r#"
// @tr("comment fake")
/* @tr("block fake") */
let a = "@tr(\"string fake\")";
title: @tr("Simple"),
other: @tr ( "{}% downloaded" , percent ),
escaped: @tr("Quote \" and \\ and \n and \u{4F60}\u597D"),
ctx: @tr("dialog context" => "Message"),
"#;
        let found = extract_slint_translations(src).expect("extract translations");
        let keys: Vec<&str> = found.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "Simple",
                "{}% downloaded",
                "Quote \" and \\ and \n and 你好",
                "Message",
            ]
        );
        assert!(extract_slint_translations("x: @tr(dynamic_key);").is_err());
    }

    #[test]
    fn po_catalog_parses_multiline_entries_and_ignores_header() {
        let src = "# Header\nmsgid \"\"\nmsgstr \"\"\n\"Language: zh_CN\\n\"\n\n\
                   #, fuzzy\nmsgid \"Album\"\nmsgstr \"\"\n\"相册\"\n\n\
                   msgid \"Quote \\\"x\\\"\"\nmsgstr \"引号 \\\"x\\\"\"\n";
        let catalog = parse_po_catalog(src).expect("parse PO");
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog.get("Album").map(String::as_str), Some("相册"));
        assert_eq!(
            catalog.get("Quote \"x\"").map(String::as_str),
            Some("引号 \"x\"")
        );
    }

    #[test]
    fn catalog_check_reports_missing_and_unused_both_ways() {
        let mut used = std::collections::BTreeMap::new();
        used.insert("Used".to_string(), "a.slint:1".to_string());
        used.insert("Missing".to_string(), "a.slint:2".to_string());
        let mut catalog = std::collections::BTreeMap::new();
        catalog.insert("Used".to_string(), "Used".to_string());
        catalog.insert("Unused".to_string(), "Unused".to_string());
        let problems = check_catalog_entries("en/albumen.po", &used, &catalog);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(
            problems
                .iter()
                .any(|p| p.contains("missing msgid \"Missing\""))
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("unused msgid \"Unused\""))
        );
    }

    #[test]
    fn named_css_colors_table_is_sorted() {
        for pair in NAMED_CSS_COLORS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "NAMED_CSS_COLORS out of order: {} >= {}",
                pair[0],
                pair[1]
            );
        }
        assert!(NAMED_CSS_COLORS.binary_search(&"transparent").is_err());
    }

    #[test]
    fn detects_hex_func_and_bare_colors() {
        assert_eq!(find_color_literal("background: #fff;"), Some("#fff".into()));
        assert_eq!(
            find_color_literal("c: #11223344;"),
            Some("#11223344".into())
        );
        assert_eq!(find_color_literal("c: rgb(1, 2, 3);"), Some("rgb".into()));
        assert_eq!(find_color_literal("c: rgb (1, 2, 3);"), Some("rgb".into()));
        assert_eq!(
            find_color_literal("x: my_rgb(1) + rgb(2, 3, 4);"),
            Some("rgb".into())
        );
        assert_eq!(find_color_literal("c: Colors.red;"), Some("Colors.".into()));
        assert_eq!(
            find_color_literal("background: white;"),
            Some("white".into())
        );
        assert_eq!(
            find_color_literal("border-color: cond ? Theme.accent : red;"),
            Some("red".into())
        );
        assert_eq!(
            find_color_literal("in property <color> badge: black;"),
            Some("black".into())
        );
        assert_eq!(find_color_literal("background: transparent;"), None);
        assert_eq!(find_color_literal("background: Theme.surface;"), None);
        assert_eq!(find_color_literal("background: Theme.white;"), None);
        assert_eq!(find_color_literal("text: red;"), None);
        assert_eq!(find_color_literal("background: white-box;"), None);
        assert_eq!(find_color_literal("c: #12345;"), None);
    }

    #[test]
    fn ignores_strings_and_multiline_block_comments() {
        let mut errors = Vec::new();
        let src = "\
text: \"#fff\"; // #000
/*
background: white;
c: rgb(1, 2, 3);
*/
background: Theme.surface;
border-color: cond
    ? Theme.divider
    : blue;
";
        check_slint_source_colors("test.slint", src, &mut errors);
        assert_eq!(errors.len(), 1, "errors: {errors:?}");
        assert!(errors[0].contains("test.slint:9"));
        assert!(errors[0].contains("`blue`"));
    }

    #[test]
    fn checks_banned_packages_per_target_graph() {
        let mut errors = Vec::new();
        let sample = "\
albumen v0.0.1 (D:\\repo\\crates\\app)\n\
slint v1.19.1\n\
skia-bindings v0.157.0 (*)\n\
skia-bindings v0.157.0\n\
tokio v1.55.0\n\
lcms2-sys v4.0.0\n\
tokio-helper v0.1.0\n";
        check_target_graph("x86_64-pc-windows-msvc", sample, &mut errors);
        assert_eq!(errors.len(), 3);
        assert!(errors[0].contains("x86_64-pc-windows-msvc"));
        assert!(errors[0].contains("`skia-bindings`"));
        assert!(errors[1].contains("`tokio`"));
        assert!(errors[2].contains("`lcms2-sys`"));
    }

    #[test]
    fn desktop_targets_cover_supported_platforms_and_keep_bans() {
        assert!(DESKTOP_TARGETS.contains(&"x86_64-pc-windows-msvc"));
        assert!(DESKTOP_TARGETS.contains(&"aarch64-pc-windows-msvc"));
        assert!(DESKTOP_TARGETS.contains(&"x86_64-unknown-linux-gnu"));
        assert!(DESKTOP_TARGETS.contains(&"aarch64-apple-darwin"));
        assert!(BANNED_PACKAGES.iter().any(|(n, _)| *n == "skia-bindings"));
        assert!(BANNED_PACKAGES.iter().any(|(n, _)| *n == "tokio"));
        assert!(BANNED_PACKAGES.iter().any(|(n, _)| *n == "lcms2-sys"));
    }

    #[test]
    fn check_lockfile_fails_when_lockfile_is_missing() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("albumen-xtask-nolock-{unique}"));
        let _ = fs::create_dir_all(&dir);
        let mut errors = Vec::new();
        check_lockfile(&dir, &mut errors);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("Cargo.lock is missing"));
    }

    #[test]
    fn rust_lexer_handles_raw_byte_and_char_literals() {
        let src = r###"
fn f<'a>(s: &'a str) {
    let _c1 = '"';
    let _c2 = '/';
    let _b1 = b'\'';
    let _b2 = b"unsafe { fake }";
    let _r1 = r#"/* not a comment */ unsafe fn fake() {}"#;
    let _r2 = br##"foo "# bar unsafe trait T {}"##;
    /* outer /* nested */ still comment unsafe { } */
    let _ok = s; // line comment unsafe impl Send for X {}
}
"###;
        let no_comments = strip_rust_comments(src);
        let no_strings = strip_rust_strings(&no_comments);
        assert!(
            !has_forbidden_unsafe_item(&no_strings),
            "false positive in:\n{no_strings}"
        );
        assert!(!no_comments.contains("still comment"));
        assert!(!no_comments.contains("line comment"));
        assert!(no_comments.contains("/* not a comment */"));

        // Ensure a char literal '"' followed by real unsafe code is NOT blinded.
        let bypass = "fn f() { let _ = '\"'; unsafe { } }\n";
        let nc = strip_rust_comments(bypass);
        let ns = strip_rust_strings(&nc);
        assert!(
            has_forbidden_unsafe_item(&ns),
            "char quote blinded scanner!"
        );

        let raw_bypass = "fn f() { let _ = r#\"hello\"#; unsafe extern \"C\" {} }\n";
        let nc = strip_rust_comments(raw_bypass);
        let ns = strip_rust_strings(&nc);
        assert!(
            has_forbidden_unsafe_item(&ns),
            "raw string bypassed scanner!"
        );
    }

    #[test]
    fn manifest_lints_inheritance_ignores_comments() {
        assert!(manifest_inherits_workspace_lints(
            "[package]\nname = \"x\"\n\n[lints] # comment\n# comment\nworkspace = true # ok\n"
        ));
        assert!(!manifest_inherits_workspace_lints(
            "# [lints]\n# workspace = true\n[dependencies]\n"
        ));
        assert!(!manifest_inherits_workspace_lints(
            "[lints]\n[dependencies]\nworkspace = true\n"
        ));
    }

    #[test]
    fn app_layering_catches_all_bypass_syntaxes() {
        let app = Layer {
            name: "app",
            allowed: &["albumen-core-api"],
        };
        let mut ok_errors = Vec::new();
        check_layering_manifest(
            &app,
            "[dependencies]\nalbumen-core-api.workspace = true\nslint.workspace = true\n",
            &mut ok_errors,
        );
        assert!(ok_errors.is_empty(), "unexpected errors: {ok_errors:?}");

        for bad in [
            "[dependencies.albumen-db]\nworkspace = true\n",
            "[dependencies]\ndependencies.albumen-db.workspace = true\n",
            "dependencies.albumen-db.workspace = true\n",
            "[dependencies]\nfoo = { package = \"albumen-db\", workspace = true }\n",
            "[dependencies.foo]\npackage = 'albumen-scan'\n",
            "[dependencies]\ndb = { path = \"../db\" }\n",
            "[dev-dependencies]\nalbumen-model = { workspace = true }\n",
            "[target.'cfg(windows)'.dependencies.albumen-platform-win]\nworkspace = true\n",
        ] {
            let mut errs = Vec::new();
            check_layering_manifest(&app, bad, &mut errs);
            assert!(!errs.is_empty(), "expected layering error for:\n{bad}");
        }
    }

    #[test]
    fn crate_layers_have_no_cycles() {
        // Every allowed dependency must itself be a layer listed further down.
        for (index, (name, allowed)) in CRATE_LAYERS.iter().enumerate() {
            for dependency in *allowed {
                let below = CRATE_LAYERS[index + 1..]
                    .iter()
                    .any(|(layer, _)| dependency.strip_prefix("albumen-") == Some(*layer));
                assert!(below, "{name} -> {dependency}");
            }
        }
    }

    #[test]
    fn forbid_unsafe_ignores_comments_and_strings() {
        assert!(has_forbid_unsafe_attr(
            "#![forbid(unsafe_code)]\nfn main() {}\n"
        ));
        assert!(!has_forbid_unsafe_attr(
            "// #![forbid(unsafe_code)]\nfn main() {}\n"
        ));
        assert!(!has_forbid_unsafe_attr(
            "fn main() { let _ = \"#![forbid(unsafe_code)]\"; }\n"
        ));
    }

    #[test]
    fn app_main_allows_only_scoped_slint_include_modules() {
        let mut errors = Vec::new();
        let valid_deny = r#"
#![deny(unsafe_code)]
#[allow(
    unsafe_code,
    unreachable_pub,
    missing_debug_implementations,
    clippy::unwrap_used,
    clippy::todo,
    reason = "Slint 1.19 ItemTreeVTable_static! macro expansion emits #[allow(unsafe_code)]"
)]
mod slint_ui {
    slint::include_modules!();
}
fn main() {
    let _q = '"';
    let _msg = "unsafe { fake }";
}
"#;
        check_app_main_unsafe(valid_deny, &mut errors);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");

        let valid_forbid = "#![forbid(unsafe_code)]\nfn main() {}\n";
        check_app_main_unsafe(valid_forbid, &mut errors);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");

        // Reject missing allow under deny, missing/fake reason, extra lints,
        // whitespace bypasses, cfg_attr/expect, raw/char blinding, and unsafe extern.
        for bad in [
            "#![deny(unsafe_code)]\nfn main() {}\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code)]\nmod slint_ui { slint::include_modules!(); }\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, reason = \"\")]\nmod slint_ui { slint::include_modules!(); }\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, foo = \"reason = x\")]\nmod slint_ui { slint::include_modules!(); }\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, dead_code, reason = \"x\")]\nmod slint_ui { slint::include_modules!(); }\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, clippy::all, reason = \"x\")]\nmod slint_ui { slint::include_modules!(); }\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, reason = \"x\")]\nmod other { slint::include_modules!(); }\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, reason = \"x\")]\nmod slint_ui { slint::include_modules!(); fn extra() {} }\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, reason = \"x\")]\nmod slint_ui { slint::include_modules!(); }\n#[allow (unsafe_code, reason = \"y\")]\nmod b {}\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, reason = \"x\")]\nmod slint_ui { slint::include_modules!(); }\n#[expect(unsafe_code)]\nfn c() {}\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, reason = \"x\")]\nmod slint_ui { slint::include_modules!(); }\n#[cfg_attr(all(), allow(unsafe_code))]\nfn c() {}\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, reason = \"x\")]\nmod slint_ui { slint::include_modules!(); }\nfn f() { let _ = '\"'; unsafe { } }\n",
            "#![deny(unsafe_code)]\n#[allow(unsafe_code, reason = \"x\")]\nmod slint_ui { slint::include_modules!(); }\nunsafe extern \"C\" {}\n",
            "#![deny(unsafe_code)]\nfn f() { unsafe { } }\n",
            "#![deny(unsafe_code)]\nunsafe fn f() {}\n",
            "#![deny(unsafe_code)]\nunsafe impl Send for Foo {}\n",
            "#![deny(unsafe_code)]\nunsafe trait Bar {}\n",
            "#![allow(unsafe_code)]\nfn main() {}\n",
            "#![allow(clippy::all, unsafe_code)]\nfn main() {}\n",
            "#![allow (unsafe_code)]\nfn main() {}\n",
            "#![cfg_attr(all(), allow(unsafe_code))]\nfn main() {}\n",
        ] {
            let mut errs = Vec::new();
            check_app_main_unsafe(bad, &mut errs);
            assert!(!errs.is_empty(), "expected error for:\n{bad}");
        }
    }
}
