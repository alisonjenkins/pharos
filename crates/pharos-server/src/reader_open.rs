//! Whether a book's file reached the reader that asked for it (spec 051
//! FR-501, V1586).
//!
//! Every request that serves a book's file to a reader (the download route
//! and the OPDS acquisition link, with or without `pages=pictures`) lands on
//! `pharos_reader_open_total{format,outcome}` and in one `reader open:` log
//! line with the item, the format, the outcome and the reason. Before this,
//! a comic that would not open was visible only as the absence of reading.

use std::path::Path;

use pharos_core::MediaId;

/// The format a reader was handed, by the served file's extension, with a
/// PDF asked for as pictures told apart from the PDF itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderFormat {
    Epub,
    Pdf,
    /// A PDF's pages drawn as pictures (ADR-0144).
    PdfPages,
    Cbz,
    Cbr,
    Cbt,
    Cb7,
    /// Plain text, or a Kindle file served as it is.
    Text,
    Other,
}

impl ReaderFormat {
    pub const ALL: [ReaderFormat; 9] = [
        ReaderFormat::Epub,
        ReaderFormat::Pdf,
        ReaderFormat::PdfPages,
        ReaderFormat::Cbz,
        ReaderFormat::Cbr,
        ReaderFormat::Cbt,
        ReaderFormat::Cb7,
        ReaderFormat::Text,
        ReaderFormat::Other,
    ];

    /// The `format` label value. A dashboard contract: do not rename.
    pub fn label(self) -> &'static str {
        match self {
            ReaderFormat::Epub => "epub",
            ReaderFormat::Pdf => "pdf",
            ReaderFormat::PdfPages => "pdf_pages",
            ReaderFormat::Cbz => "cbz",
            ReaderFormat::Cbr => "cbr",
            ReaderFormat::Cbt => "cbt",
            ReaderFormat::Cb7 => "cb7",
            ReaderFormat::Text => "text",
            ReaderFormat::Other => "other",
        }
    }

    /// The format of `served`, the file a reader is sent; `as_pages` when it
    /// asked for pictures of the pages.
    pub fn of(served: &Path, as_pages: bool) -> Self {
        let ext = served
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        match ext.as_str() {
            "epub" => ReaderFormat::Epub,
            "pdf" if as_pages => ReaderFormat::PdfPages,
            "pdf" => ReaderFormat::Pdf,
            "cbz" => ReaderFormat::Cbz,
            "cbr" => ReaderFormat::Cbr,
            "cbt" => ReaderFormat::Cbt,
            "cb7" => ReaderFormat::Cb7,
            "txt" | "mobi" | "azw" | "azw3" => ReaderFormat::Text,
            _ => ReaderFormat::Other,
        }
    }
}

/// What a request for a book's file ended in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderOutcome {
    /// The file (or its pages) went out.
    Served,
    /// The server cannot turn this book into what was asked for.
    Unsupported,
    /// The book is past a size or page limit.
    TooLarge,
    /// Anything else: the file could not be read, drawn or sent.
    Failed,
}

impl ReaderOutcome {
    pub const ALL: [ReaderOutcome; 4] = [
        ReaderOutcome::Served,
        ReaderOutcome::Unsupported,
        ReaderOutcome::TooLarge,
        ReaderOutcome::Failed,
    ];

    /// The `outcome` label value. A dashboard contract: do not rename.
    pub fn label(self) -> &'static str {
        match self {
            ReaderOutcome::Served => "served",
            ReaderOutcome::Unsupported => "unsupported",
            ReaderOutcome::TooLarge => "too_large",
            ReaderOutcome::Failed => "failed",
        }
    }
}

/// Count one request and log it with its reason.
pub fn record(id: MediaId, format: ReaderFormat, outcome: ReaderOutcome, reason: &str) {
    metrics::counter!(
        "pharos_reader_open_total",
        "format" => format.label(),
        "outcome" => outcome.label(),
    )
    .increment(1);
    match outcome {
        ReaderOutcome::Served => tracing::info!(
            media.id = id,
            format = format.label(),
            outcome = outcome.label(),
            reason,
            "reader open: decided"
        ),
        _ => tracing::warn!(
            media.id = id,
            format = format.label(),
            outcome = outcome.label(),
            reason,
            "reader open: not served"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_distinct() {
        let mut formats: Vec<_> = ReaderFormat::ALL.iter().map(|f| f.label()).collect();
        formats.sort_unstable();
        formats.dedup();
        assert_eq!(formats.len(), ReaderFormat::ALL.len());
        let mut outcomes: Vec<_> = ReaderOutcome::ALL.iter().map(|o| o.label()).collect();
        outcomes.sort_unstable();
        outcomes.dedup();
        assert_eq!(outcomes.len(), ReaderOutcome::ALL.len());
    }

    #[test]
    fn a_pdf_asked_for_as_pages_is_its_own_format() {
        assert_eq!(
            ReaderFormat::of(Path::new("a.PDF"), true),
            ReaderFormat::PdfPages
        );
        assert_eq!(
            ReaderFormat::of(Path::new("a.pdf"), false),
            ReaderFormat::Pdf
        );
        assert_eq!(
            ReaderFormat::of(Path::new("a.cbz"), true),
            ReaderFormat::Cbz
        );
        assert_eq!(ReaderFormat::of(Path::new("a"), false), ReaderFormat::Other);
    }
}
