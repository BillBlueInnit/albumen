//! Build script compiling Slint UI files and bundling gettext `.po` catalogs.
//!
//! Uses `slint-build`'s pure-Rust bundled translations rather than `slint/gettext`
//! to preserve single-binary portability on Windows (ADR 0023).
#![forbid(unsafe_code)]

fn main() {
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=translations");

    // Windows primary uses Fluent 2 style (ADR 0002).
    // Future macOS/Linux builds can branch to "cupertino" or platform style
    // alongside matching Metrics presets.
    let style = "fluent";

    let config = slint_build::CompilerConfiguration::new()
        .with_style(style.into())
        .with_bundled_translations("translations");

    if let Err(err) = slint_build::compile_with_config("ui/app-window.slint", config) {
        eprintln!("failed to compile ui/app-window.slint: {err}");
        std::process::exit(1);
    }
}
