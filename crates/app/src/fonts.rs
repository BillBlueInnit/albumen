//! Keeps the whole interface in sans-serif fonts (黑体 for Chinese) on Linux.
//!
//! Slint asks fontconfig for the desktop's default. Without complete rules that can
//! be a serif face, and Chinese text can end up in a Song or Ming typeface.
#![forbid(unsafe_code)]

use slint::fontique_012::fontique::{Collection, FallbackKey, FamilyId, GenericFamily, Script};

const CHINESE: &[&str] = &[
    "Noto Sans CJK SC",
    "Noto Sans SC",
    "Source Han Sans SC",
    "Source Han Sans CN",
    "WenQuanYi Micro Hei",
    "WenQuanYi Zen Hei",
];
const LATIN: &[&str] = &[
    "Noto Sans",
    "Adwaita Sans",
    "Inter",
    "Cantarell",
    "DejaVu Sans",
    "Liberation Sans",
];
/// Parts of serif and monospaced family names, in lower case.
const OTHER_STYLES: &[&str] = &[
    "serif", "roman", "times", "georgia", "garamond", "c059", "p052", "song", "ming", "mincho",
    "kai", "宋", "明", "楷", "mono", "courier", "code", "cousine", "console", "nimbus", "tinos",
];

/// Applies to every window. Call it once the window backend is selected.
pub(crate) fn use_sans_serif() {
    let mut fonts = slint::fontique_012::shared_collection();
    let chinese = first_installed(&mut fonts, CHINESE);
    for generic in [GenericFamily::SystemUi, GenericFamily::SansSerif] {
        let mut families: Vec<FamilyId> = fonts.generic_families(generic).collect();
        // A wrong first choice means that the rules are incomplete. The rest of such a
        // list is just as arbitrary.
        let usable = families
            .first()
            .and_then(|id| fonts.family_name(*id))
            .is_some_and(is_sans_serif);
        if !usable {
            families = first_installed(&mut fonts, LATIN).into_iter().collect();
        }
        families.extend(chinese);
        if !families.is_empty() {
            fonts.set_generic_families(generic, families.into_iter());
        }
    }
    if let Some(chinese) = chinese {
        let han = FallbackKey::new(Script::from_bytes(*b"Hani"), None);
        fonts.set_fallbacks(han, std::iter::once(chinese));
    }
}

fn first_installed(fonts: &mut Collection, names: &[&str]) -> Option<FamilyId> {
    names.iter().find_map(|name| fonts.family_id(name))
}

fn is_sans_serif(family: &str) -> bool {
    let name = family.to_lowercase();
    if name.contains("mono") {
        return false;
    }
    name.contains("sans") || !OTHER_STYLES.iter().any(|part| name.contains(part))
}

#[cfg(test)]
mod tests {
    use super::is_sans_serif;

    #[test]
    fn tells_sans_serif_families_by_name() {
        for name in [
            "Noto Serif CJK SC",
            "C059",
            "Times New Roman",
            "SimSun-宋体",
            "AR PL UMing CN",
            "FandolSong",
            "DejaVu Sans Mono",
            "Courier New",
        ] {
            assert!(!is_sans_serif(name), "{name}");
        }
        for name in super::CHINESE.iter().chain(super::LATIN) {
            assert!(is_sans_serif(name), "{name}");
        }
        for name in ["Microsoft Sans Serif", "Sarasa UI SC", "MiSans", "Ubuntu"] {
            assert!(is_sans_serif(name), "{name}");
        }
    }
}
