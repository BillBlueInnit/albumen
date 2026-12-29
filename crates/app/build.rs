//! Build script compiling Slint UI files and bundling gettext `.po` catalogs.
//!
//! Uses `slint-build`'s pure-Rust bundled translations rather than `slint/gettext`
//! to preserve single-binary portability on Windows (ADR 0023).
#![forbid(unsafe_code)]

fn main() {
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=translations");

    // Fluent on every platform: Slint is retiring its other styles, and `theme.slint`
    // supplies the platform's colors, radii and fonts (ADR 0024).
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());

    let config = config
        .with_bundled_translations("translations")
        // Our gettext `.po` catalogs omit `msgctxt`; disable Slint's default
        // component-name context so `@tr(...)` entries resolve cleanly.
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);

    if let Err(err) = slint_build::compile_with_config("ui/app-window.slint", config) {
        eprintln!("failed to compile ui/app-window.slint: {err}");
        std::process::exit(1);
    }

    embed_windows_icon();
}

/// Explorer, the taskbar and *Open With* read the icon from the executable.
fn embed_windows_icon() {
    println!("cargo:rerun-if-changed=assets/albumen.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon("assets/albumen.ico")
        .set("ProductName", "Albumen")
        .set("FileDescription", "Albumen");
    if let Err(err) = resource.compile() {
        println!("cargo:warning=the executable has no icon: {err}");
    }
}
