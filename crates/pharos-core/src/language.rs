//! Language-code equivalence: ISO 639-2/B (what Jellyfin reports), 639-2/T and
//! 639-1 spellings of one language compare equal. Probe tags carry whichever
//! form the muxer wrote, so `fre` and `fra` must be one language to a filter.

/// `(639-2/B, 639-2/T, 639-1)` per language. Languages whose B and T codes
/// coincide repeat the code in the second slot.
const LANGUAGES: &[(&str, &str, &str)] = &[
    ("alb", "sqi", "sq"),
    ("arm", "hye", "hy"),
    ("baq", "eus", "eu"),
    ("bur", "mya", "my"),
    ("chi", "zho", "zh"),
    ("cze", "ces", "cs"),
    ("dut", "nld", "nl"),
    ("fre", "fra", "fr"),
    ("geo", "kat", "ka"),
    ("ger", "deu", "de"),
    ("gre", "ell", "el"),
    ("ice", "isl", "is"),
    ("mac", "mkd", "mk"),
    ("mao", "mri", "mi"),
    ("may", "msa", "ms"),
    ("per", "fas", "fa"),
    ("rum", "ron", "ro"),
    ("slo", "slk", "sk"),
    ("tib", "bod", "bo"),
    ("wel", "cym", "cy"),
    ("ara", "ara", "ar"),
    ("cat", "cat", "ca"),
    ("dan", "dan", "da"),
    ("eng", "eng", "en"),
    ("fin", "fin", "fi"),
    ("heb", "heb", "he"),
    ("hin", "hin", "hi"),
    ("hun", "hun", "hu"),
    ("ind", "ind", "id"),
    ("ita", "ita", "it"),
    ("jpn", "jpn", "ja"),
    ("kor", "kor", "ko"),
    ("nor", "nor", "no"),
    ("pol", "pol", "pl"),
    ("por", "por", "pt"),
    ("rus", "rus", "ru"),
    ("spa", "spa", "es"),
    ("swe", "swe", "sv"),
    ("tha", "tha", "th"),
    ("tur", "tur", "tr"),
    ("ukr", "ukr", "uk"),
    ("vie", "vie", "vi"),
];

/// Every spelling the table knows, 639-2/B, 639-2/T and 639-1, so a copy of the
/// table elsewhere (the `language_codes` SQL table) can be checked against it.
pub fn known_codes() -> impl Iterator<Item = &'static str> {
    LANGUAGES.iter().flat_map(|(b, t, a)| [*b, *t, *a])
}

fn entry(code: &str) -> Option<&'static (&'static str, &'static str, &'static str)> {
    LANGUAGES
        .iter()
        .find(|(b, t, a)| code == *b || code == *t || code == *a)
}

/// The ISO 639-2/B form of `code` (trimmed, lower-cased). A code outside the
/// table is returned lower-cased as is.
pub fn canonical_language(code: &str) -> String {
    let c = code.trim().to_ascii_lowercase();
    entry(&c).map_or(c, |(b, _, _)| (*b).to_string())
}

/// The spellings of `code`'s language in the order a track preference ranks
/// them, 639-1, 639-2/T, 639-2/B, each once; empty for a code outside the
/// table.
pub fn ranked_spellings(code: &str) -> Vec<&'static str> {
    let c = code.trim().to_ascii_lowercase();
    let Some((b, t, a)) = entry(&c) else {
        return Vec::new();
    };
    let mut out = vec![*a, *t];
    if b != t {
        out.push(*b);
    }
    out
}

/// Every spelling that names the same language as `code` (itself included),
/// lower-cased and de-duplicated, for matching against tags stored verbatim.
pub fn language_variants(code: &str) -> Vec<String> {
    let c = code.trim().to_ascii_lowercase();
    let mut out = vec![c.clone()];
    if let Some((b, t, a)) = entry(&c) {
        for v in [*b, *t, *a] {
            if !out.iter().any(|o| o == v) {
                out.push(v.to_string());
            }
        }
    }
    out
}

/// The English name of each language in [`LANGUAGES`], by its 639-2/B code,
/// for a select that offers the languages a library holds (spec 051 FR-405).
const NAMES: &[(&str, &str)] = &[
    ("alb", "Albanian"),
    ("arm", "Armenian"),
    ("baq", "Basque"),
    ("bur", "Burmese"),
    ("chi", "Chinese"),
    ("cze", "Czech"),
    ("dut", "Dutch"),
    ("fre", "French"),
    ("geo", "Georgian"),
    ("ger", "German"),
    ("gre", "Greek"),
    ("ice", "Icelandic"),
    ("mac", "Macedonian"),
    ("mao", "Maori"),
    ("may", "Malay"),
    ("per", "Persian"),
    ("rum", "Romanian"),
    ("slo", "Slovak"),
    ("tib", "Tibetan"),
    ("wel", "Welsh"),
    ("ara", "Arabic"),
    ("cat", "Catalan"),
    ("dan", "Danish"),
    ("eng", "English"),
    ("fin", "Finnish"),
    ("heb", "Hebrew"),
    ("hin", "Hindi"),
    ("hun", "Hungarian"),
    ("ind", "Indonesian"),
    ("ita", "Italian"),
    ("jpn", "Japanese"),
    ("kor", "Korean"),
    ("nor", "Norwegian"),
    ("pol", "Polish"),
    ("por", "Portuguese"),
    ("rus", "Russian"),
    ("spa", "Spanish"),
    ("swe", "Swedish"),
    ("tha", "Thai"),
    ("tur", "Turkish"),
    ("ukr", "Ukrainian"),
    ("vie", "Vietnamese"),
];

/// The English name of `code`, in any of its spellings; `None` for a code
/// outside the table (`und`, `mul`, `zxx`, a private-use or misspelt tag).
pub fn language_name(code: &str) -> Option<&'static str> {
    let c = code.trim().to_ascii_lowercase();
    let (b, _, _) = entry(&c)?;
    NAMES.iter().find(|(k, _)| k == b).map(|(_, n)| *n)
}

/// The ISO 639-2/T form of `code` (`fre` → `fra`), the form the language
/// settings store and TVDB names; `None` for a code outside the table.
pub fn terminology_code(code: &str) -> Option<&'static str> {
    let c = code.trim().to_ascii_lowercase();
    entry(&c).map(|(_, t, _)| *t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b_t_and_alpha2_spellings_share_a_canonical_form() {
        for code in ["fre", "fra", "FR", " Fre "] {
            assert_eq!(canonical_language(code), "fre");
        }
        for code in ["ger", "deu", "de"] {
            assert_eq!(canonical_language(code), "ger");
        }
        assert_eq!(canonical_language("en"), "eng");
    }

    #[test]
    fn unknown_codes_pass_through_lower_cased() {
        assert_eq!(canonical_language("ZZZ"), "zzz");
        assert_eq!(language_variants("ZZZ"), ["zzz"]);
    }

    #[test]
    fn variants_cover_every_spelling_once() {
        assert_eq!(language_variants("fra"), ["fra", "fre", "fr"]);
        assert_eq!(language_variants("eng"), ["eng", "en"]);
    }

    #[test]
    fn every_language_has_a_name_and_a_terminology_form() {
        for (b, t, a) in LANGUAGES {
            for code in [*b, *t, *a] {
                assert!(language_name(code).is_some(), "{code}");
                assert_eq!(terminology_code(code), Some(*t), "{code}");
            }
        }
        assert_eq!(language_name("FRE"), Some("French"));
        assert_eq!(terminology_code("dut"), Some("nld"));
        assert_eq!(language_name("und"), None);
        assert_eq!(terminology_code("zzz"), None);
    }
}
