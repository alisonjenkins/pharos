//! Search on the Books, Music and Audiobooks grids (spec 051 FR-502, V1588).
//!
//! What is typed on the reader's keyboard goes to pharos as `searchTerm` on
//! the same `/Users/{id}/Items` listing the grid already loads, which matches
//! every word against a title and its author or artist; the answer is shown
//! as the same grid, a page drawn once. Offline, only what is on the reader
//! is searched, here, the same way: every word in the title or the author.
//!
//! Signal: one `pharos: search` line per search, with the kind, the length of
//! what was typed (never the text), how many it found, the outcome and the
//! reason.

/// The most characters of a search kept. More than any title needs, and it
/// keeps the address short.
pub const MAX_QUERY_CHARS: usize = 100;

/// The most words a search is matched by one at a time, as pharos does
/// (`pharos_core::fuzzy::MAX_WORDS`): a longer search is matched whole.
pub const MAX_WORDS: usize = 12;

/// What was typed, trimmed, with runs of spaces made one and cut to
/// [`MAX_QUERY_CHARS`]; `None` when nothing is left.
#[must_use]
pub fn clean(typed: &str) -> Option<String> {
    let joined = typed.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = joined.chars().take(MAX_QUERY_CHARS).collect();
    let cut = cut.trim_end().to_owned();
    (!cut.is_empty()).then_some(cut)
}

/// The words of a search, lowercased, split where pharos splits them: at
/// anything that is not a letter or a digit.
#[must_use]
pub fn words(term: &str) -> Vec<String> {
    term.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Whether every word of `term` is in one of `fields`, case ignored: how
/// pharos matches a title, so an offline search finds what an online one
/// would among the same things. A term with no words, or more than
/// [`MAX_WORDS`], matches whole.
#[must_use]
pub fn matches(term: &str, fields: &[&str]) -> bool {
    let fields: Vec<String> = fields.iter().map(|field| field.to_lowercase()).collect();
    let mut words = words(term);
    if words.is_empty() || words.len() > MAX_WORDS {
        words = vec![term.trim().to_lowercase()];
    }
    words
        .iter()
        .all(|word| fields.iter().any(|field| field.contains(word.as_str())))
}

/// How a search ended, for its log line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Pharos answered with what it found.
    Found,
    /// Pharos answered: nothing matches.
    Empty,
    /// The reader is offline; what is on it was searched instead.
    Offline,
    /// Pharos could not be asked or answered with something unreadable.
    Failed,
}

impl Outcome {
    #[cfg(test)]
    pub const ALL: [Self; 4] = [Self::Found, Self::Empty, Self::Offline, Self::Failed];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Found => "found",
            Self::Empty => "empty",
            Self::Offline => "offline",
            Self::Failed => "failed",
        }
    }
}

/// The log line of one search: the grid's kind, the length of the search in
/// characters (the text itself is the owner's and is never logged), the
/// results, the outcome and the reason with its value.
#[must_use]
pub fn log_line(kind: &str, term: &str, results: usize, outcome: Outcome, reason: &str) -> String {
    format!(
        "pharos: search kind={kind} query_len={} results={results} outcome={} reason={reason}",
        term.chars().count(),
        outcome.label()
    )
}

/// The top bar over a grid of search results.
#[must_use]
pub fn title(term: &str, count: usize, noun: &str) -> String {
    let shown: String = term.chars().take(24).collect();
    let more = if term.chars().count() > 24 { "…" } else { "" };
    format!("\u{201c}{shown}{more}\u{201d} · {count} {noun}")
}

/// What the offline banner says over the results of a search made offline.
pub const OFFLINE: &str =
    "The reader is offline, so only what is on this device was searched. Turn on Wi-Fi to search Pharos.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_is_trimmed_joined_and_capped() {
        assert_eq!(clean("  dune   messiah "), Some("dune messiah".to_owned()));
        assert_eq!(clean("   "), None);
        assert_eq!(clean(""), None);
        let long = "a".repeat(150);
        assert_eq!(
            clean(&long).map(|s| s.chars().count()),
            Some(MAX_QUERY_CHARS)
        );
        let wide = "é".repeat(150);
        assert_eq!(
            clean(&wide).map(|s| s.chars().count()),
            Some(MAX_QUERY_CHARS)
        );
    }

    #[test]
    fn every_word_must_be_in_the_title_or_the_author() {
        let book = ["Synthetic Voyage", "Author Alpha"];
        assert!(matches("voyage", &book));
        assert!(matches("ALPHA", &book));
        assert!(
            matches("alpha synthetic", &book),
            "any order, across fields"
        );
        assert!(!matches("alpha beta", &book), "every word");
        assert!(matches("voy", &book), "a part of a word");
        assert!(matches("synthetic: voyage!", &book), "punctuation splits");
        assert!(!matches("zzz", &book));
        assert!(matches("--", &["a -- b"]), "no words: matched whole");
    }

    /// As pharos: past twelve words a search is matched whole, so an
    /// offline search finds what an online one would.
    #[test]
    fn past_twelve_words_a_search_is_matched_whole() {
        let twelve = "a b c d e f g h i j k l";
        let thirteen = "a b c d e f g h i j k l m";
        let scattered = ["m l k j i h g f e d c b a", ""];
        assert!(matches(twelve, &scattered), "word by word");
        assert!(!matches(thirteen, &scattered), "whole, and not in it whole");
        assert!(matches(thirteen, &[&format!("x {thirteen} y"), ""]));
    }

    #[test]
    fn the_log_line_has_the_length_never_the_text() {
        let line = log_line("books", "secret words", 3, Outcome::Found, "listed");
        assert_eq!(
            line,
            "pharos: search kind=books query_len=12 results=3 outcome=found reason=listed"
        );
        assert!(!line.contains("secret"));
    }

    #[test]
    fn the_outcome_labels_are_distinct_and_stable() {
        let labels: Vec<_> = Outcome::ALL.iter().map(|o| o.label()).collect();
        assert_eq!(labels, ["found", "empty", "offline", "failed"]);
    }

    #[test]
    fn the_title_quotes_the_search_and_cuts_a_long_one() {
        assert_eq!(title("dune", 2, "books"), "\u{201c}dune\u{201d} · 2 books");
        let long = title(&"x".repeat(40), 0, "albums");
        assert!(long.contains('…') && long.ends_with("0 albums"), "{long}");
    }
}
