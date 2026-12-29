//! Build script compiling Slint UI files and bundling gettext `.po` catalogs.
//!
//! Uses `slint-build`'s pure-Rust bundled translations rather than `slint/gettext`
//! to preserve single-binary portability on Windows (ADR 0023).
#![forbid(unsafe_code)]

fn main() {
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=translations");

    // Select standard widgets for the target, even when cross compiling.
    // Linux keeps Slint's backend default until a desktop integration is available.
    let config = slint_build::CompilerConfiguration::new();
    let config = match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("windows") => config.with_style("fluent".into()),
        Ok("macos") => config.with_style("cupertino".into()),
        _ => config,
    };

    let config = config
        .with_bundled_translations("translations")
        // Our gettext `.po` catalogs omit `msgctxt`; disable Slint's default
        // component-name context so `@tr(...)` entries resolve cleanly.
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);

    if let Err(err) = slint_build::compile_with_config("ui/app-window.slint", config) {
        eprintln!("failed to compile ui/app-window.slint: {err}");
        std::process::exit(1);
    }
}
