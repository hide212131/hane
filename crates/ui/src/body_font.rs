//! The body font the user asked for (Issue #804, B2).
//!
//! The settings value is a plain family name. It is resolved here, once, against
//! the installed family names, and the result is the single `Font` used for both
//! measuring ([`crate::shape::WindowShaper`]) and painting (the `editor-body`
//! element), so the caret and the painted glyphs cannot drift apart.
//!
//! A name that is not installed does not reach GPUI: its text system would fall
//! back to a fixed stack (Helvetica and friends) instead of the system UI font.

use gpui::{Font, FontFallbacks, SharedString, font};

/// The family GPUI treats as the platform's UI font (today's body font).
pub(crate) const SYSTEM_FONT_FAMILY: &str = ".SystemUIFont";

/// Kaisho (regular-script) candidates, in preference order. Used as per-glyph
/// fallbacks only when the chosen font is one of them.
const KAISHO_CANDIDATES: [&str; 3] = ["Klee One", "Klee", "UD Digi Kyokasho N-R"];

/// Localized or alternative names mapped to the family name the font files
/// report. Both entries were checked against the fonts' own name tables /
/// Microsoft's font list; do not add names that are not confirmed.
const BODY_FONT_ALIASES: [(&str, &str); 2] = [
    ("クレー One", "Klee One"),
    ("UD デジタル 教科書体", "UD Digi Kyokasho N-R"),
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BodyFontStatus {
    SystemDefault,
    /// Installed; holds the canonical family name in use.
    Found(SharedString),
    /// Not installed; holds the name as requested. The system font is used.
    Missing(String),
}

#[derive(Clone, Debug)]
pub(crate) struct BodyFont {
    pub(crate) font: Font,
    pub(crate) status: BodyFontStatus,
    /// Bumped when the glyphs behind a family name can change without the name
    /// changing (fonts added at run time). Part of the layout font revision.
    pub(crate) epoch: u64,
}

impl BodyFont {
    pub(crate) fn system(epoch: u64) -> Self {
        Self {
            font: font(SYSTEM_FONT_FAMILY),
            status: BodyFontStatus::SystemDefault,
            epoch,
        }
    }
}

impl Default for BodyFont {
    fn default() -> Self {
        Self::system(0)
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn is_kaisho(family: &str) -> bool {
    KAISHO_CANDIDATES
        .iter()
        .any(|candidate| same_name(candidate, family))
}

/// The canonical name for `requested` if it is an alias, else `requested`.
fn canonical_name(requested: &str) -> &str {
    BODY_FONT_ALIASES
        .iter()
        .find(|(alias, _)| same_name(alias, requested))
        .map_or(requested, |(_, family)| family)
}

pub(crate) fn resolve_body_font(requested: &str, installed: &[String], epoch: u64) -> BodyFont {
    let requested = requested.trim();
    if requested.is_empty() {
        return BodyFont::system(epoch);
    }
    let wanted = canonical_name(requested);
    let Some(family) = installed.iter().find(|name| same_name(name, wanted)) else {
        return BodyFont {
            font: font(SYSTEM_FONT_FAMILY),
            status: BodyFontStatus::Missing(requested.to_owned()),
            epoch,
        };
    };
    let mut resolved = font(family.clone());
    if is_kaisho(family) {
        let fallbacks: Vec<String> = KAISHO_CANDIDATES
            .iter()
            .filter(|candidate| !same_name(candidate, family))
            .filter_map(|candidate| {
                installed
                    .iter()
                    .find(|name| same_name(name, candidate))
                    .cloned()
            })
            .collect();
        if !fallbacks.is_empty() {
            resolved.fallbacks = Some(FontFallbacks::from_fonts(fallbacks));
        }
    }
    BodyFont {
        font: resolved,
        status: BodyFontStatus::Found(family.clone().into()),
        epoch,
    }
}

/// Whether `candidate` (a catalog name) is the family the user typed, after
/// aliasing and ignoring case. Applying a name requires this.
pub(crate) fn names_match(requested: &str, candidate: &str) -> bool {
    same_name(canonical_name(requested.trim()), candidate)
}

/// Kaisho suggestions for an empty field: display name, family to apply, and a
/// short hint on how to get it when it is not installed.
pub(crate) const KAISHO_SUGGESTIONS: [(&str, &str, &str); 3] = [
    ("Klee One", "Klee One", "無償（OFL）で入手できます"),
    ("クレー", "Klee", "Font Book からクレーを入手できます"),
    (
        "UD デジタル 教科書体",
        "UD Digi Kyokasho N-R",
        "Windows に標準搭載です",
    ),
];

/// Installed families containing `query` (case-insensitive), at most `limit`.
pub(crate) fn filter_catalog(catalog: &[String], query: &str, limit: usize) -> Vec<String> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let alias_target = BODY_FONT_ALIASES
        .iter()
        .find(|(alias, _)| alias.to_lowercase().contains(&query))
        .map(|(_, family)| family.to_lowercase());
    let mut found: Vec<String> = Vec::new();
    for name in catalog {
        if name.starts_with('.') {
            continue;
        }
        let lower = name.to_lowercase();
        let hit = lower.contains(&query) || alias_target.as_deref() == Some(lower.as_str());
        if hit && !found.contains(name) {
            found.push(name.clone());
            if found.len() == limit {
                break;
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn installed(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn an_empty_request_is_the_system_font() {
        for requested in ["", "   "] {
            let body = resolve_body_font(requested, &installed(&["Klee One"]), 0);
            assert_eq!(body.status, BodyFontStatus::SystemDefault);
            assert_eq!(body.font, font(".SystemUIFont"));
            assert!(body.font.fallbacks.is_none());
        }
    }

    #[test]
    fn matching_ignores_case_and_returns_the_installed_spelling() {
        let body = resolve_body_font("helvetica neue", &installed(&["Helvetica Neue"]), 0);
        assert_eq!(body.status, BodyFontStatus::Found("Helvetica Neue".into()));
        assert_eq!(body.font.family.as_ref(), "Helvetica Neue");
        assert!(body.font.fallbacks.is_none(), "not a kaisho font");
    }

    #[test]
    fn aliases_resolve_to_the_family_names_the_font_files_report() {
        let names = installed(&["Klee One", "UD Digi Kyokasho N-R"]);
        let klee = resolve_body_font("クレー One", &names, 0);
        assert_eq!(klee.status, BodyFontStatus::Found("Klee One".into()));
        let ud = resolve_body_font("ud デジタル 教科書体", &names, 0);
        assert_eq!(
            ud.status,
            BodyFontStatus::Found("UD Digi Kyokasho N-R".into())
        );
        // An alias only counts when its font is installed.
        let missing = resolve_body_font("クレー One", &installed(&["Arial"]), 0);
        assert_eq!(missing.status, BodyFontStatus::Missing("クレー One".into()));
    }

    #[test]
    fn a_missing_family_uses_the_system_font_not_gpuis_fixed_stack() {
        let body = resolve_body_font("NoSuchFont", &installed(&["Arial"]), 3);
        assert_eq!(body.status, BodyFontStatus::Missing("NoSuchFont".into()));
        assert_eq!(body.font.family.as_ref(), ".SystemUIFont");
        assert!(body.font.fallbacks.is_none());
        assert_eq!(body.epoch, 3);
    }

    #[test]
    fn kaisho_fonts_get_only_the_installed_kaisho_fallbacks() {
        let names = installed(&["Klee One", "UD Digi Kyokasho N-R", "Arial"]);
        let body = resolve_body_font("Klee One", &names, 0);
        let fallbacks = body.font.fallbacks.expect("kaisho fallbacks");
        assert_eq!(fallbacks.fallback_list().to_vec(), ["UD Digi Kyokasho N-R"]);

        let alone = resolve_body_font("Klee One", &installed(&["Klee One"]), 0);
        assert!(alone.font.fallbacks.is_none());

        let other = resolve_body_font("Arial", &names, 0);
        assert!(other.font.fallbacks.is_none());
    }

    #[test]
    fn the_epoch_is_carried_and_separates_equal_fonts() {
        let a = resolve_body_font("", &[], 1);
        let b = resolve_body_font("", &[], 2);
        assert_eq!(a.font, b.font);
        assert_ne!(a.epoch, b.epoch);
    }

    #[test]
    fn names_match_requires_the_whole_family_after_aliasing() {
        assert!(names_match("klee one", "Klee One"));
        assert!(names_match("クレー One", "Klee One"));
        assert!(!names_match("Klee", "Klee One"));
    }

    #[test]
    fn the_catalog_filter_is_a_bounded_case_insensitive_substring_match() {
        let names = installed(&[".SystemUIFont", "Klee One", "Klee", "Arial", "Noto Sans"]);
        assert_eq!(filter_catalog(&names, "KLEE", 6), ["Klee One", "Klee"]);
        assert_eq!(filter_catalog(&names, "klee", 1), ["Klee One"]);
        assert!(filter_catalog(&names, "", 6).is_empty());
        assert!(filter_catalog(&names, "system", 6).is_empty());
        assert_eq!(filter_catalog(&names, "クレー", 6), ["Klee One"]);
    }
}
