//! The languages a user's libraries hold, for the audio, subtitle and
//! description language settings (spec 051 FR-405).
//!
//! Track languages are read from the same `media_item_languages` index the
//! `/Items/Filters2` language facets use, plus the tracks of the editions
//! grouped under an item; description languages from the
//! stored provider texts, both scoped to the caller's policy, so a library the
//! user cannot see adds nothing. Each tag is folded to its ISO 639-2/T form, the
//! form the settings store, and named in English; a tag outside the language
//! table (`und`, `mul`, a misspelt tag) is left out and named in the log
//! line, so a missing language can be traced to its tag.
//!
//! Signal: `pharos_library_languages_total{outcome}` (`listed`,
//! `store_error`) and the line `library languages listed` with the counts and
//! the left-out tags.

use pharos_core::language::{language_name, terminology_code};
use pharos_core::{FacetRequest, FacetValue, MediaQuery, MediaStore as _, User};

use crate::state::AppState;

/// One language a library holds: the code the settings store, and its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Language {
    pub code: String,
    pub name: String,
}

/// The audio, subtitle and description languages in scope, each sorted by
/// name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Languages {
    pub audio: Vec<Language>,
    pub subtitle: Vec<Language>,
    /// Languages a title or its show has a stored description in.
    pub description: Vec<Language>,
}

/// Most left-out tags a log line names; the count is always whole.
const DROPPED_SHOWN: usize = 8;

/// Fold facet values into named languages: one per language however it was
/// spelt, sorted by name; tags outside the table go to `dropped`.
pub fn named(values: &[FacetValue], dropped: &mut Vec<String>) -> Vec<Language> {
    let mut out: Vec<Language> = Vec::new();
    for v in values {
        let (Some(code), Some(name)) = (terminology_code(&v.value), language_name(&v.value)) else {
            if !dropped.contains(&v.value) {
                dropped.push(v.value.clone());
            }
            continue;
        };
        if !out.iter().any(|l| l.code == code) {
            out.push(Language {
                code: code.to_owned(),
                name: name.to_owned(),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The languages of the items' own files and of the editions grouped under
/// them, together.
fn with_editions(own: Vec<FacetValue>, editions: Vec<FacetValue>) -> Vec<FacetValue> {
    own.into_iter().chain(editions).collect()
}

/// The languages `user`'s libraries hold.
pub async fn languages(state: &AppState, user: &User) -> Result<Languages, String> {
    let mut base = MediaQuery::default();
    crate::api::jellyfin::items::apply_policy_scope(
        &mut base,
        &user.policy,
        &state.parental_ratings,
    );
    let only_languages = FacetRequest {
        genres: false,
        studios: false,
        tags: false,
        years: false,
        official_ratings: false,
        people: false,
        audio_languages: true,
        subtitle_languages: true,
        description_languages: true,
        edition_languages: true,
    };
    let facets = match state.stores.facets(&base, &only_languages).await {
        Ok(f) => f,
        Err(e) => {
            metrics::counter!("pharos_library_languages_total", "outcome" => "store_error")
                .increment(1);
            tracing::warn!(user = %user.id.0, error = %e, "library languages unavailable");
            return Err(e.to_string());
        }
    };
    let mut dropped = Vec::new();
    let out = Languages {
        audio: named(
            &with_editions(facets.audio_languages, facets.edition_audio_languages),
            &mut dropped,
        ),
        subtitle: named(
            &with_editions(facets.subtitle_languages, facets.edition_subtitle_languages),
            &mut dropped,
        ),
        description: named(&facets.description_languages, &mut dropped),
    };
    metrics::counter!("pharos_library_languages_total", "outcome" => "listed").increment(1);
    let shown: Vec<&str> = dropped
        .iter()
        .take(DROPPED_SHOWN)
        .map(String::as_str)
        .collect();
    tracing::info!(
        user = %user.id.0,
        audio = out.audio.len(),
        subtitle = out.subtitle.len(),
        description = out.description.len(),
        dropped = dropped.len(),
        dropped_tags = %shown.join(","),
        "library languages listed"
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(code: &str) -> FacetValue {
        FacetValue {
            value: code.to_owned(),
            wire_id: code.to_owned(),
            count: 1,
        }
    }

    #[test]
    fn tags_fold_to_one_named_language_and_unknown_ones_are_named_as_dropped() {
        let mut dropped = Vec::new();
        let got = named(
            &[
                value("ger"),
                value("dut"),
                value("und"),
                value("deu"),
                value("fre"),
                value("und"),
            ],
            &mut dropped,
        );
        let codes: Vec<&str> = got.iter().map(|l| l.code.as_str()).collect();
        assert_eq!(codes, ["nld", "fra", "deu"]);
        assert_eq!(got[0].name, "Dutch");
        assert_eq!(dropped, ["und"]);
    }
}
