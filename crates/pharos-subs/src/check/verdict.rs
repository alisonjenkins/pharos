//! FR-007 / FR-010: from aligner scores to a verdict per track, never per cue.

/// FR-007 thresholds. Defaults are the starting values from the 2026-11-12 spike;
/// FR-014 calibrates them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Thresholds {
    /// `T_median`: the median probe score that fits on its own.
    pub median: f32,
    /// `T_line`: a probe at or above this is a hit; half the probes hitting fits.
    pub line: f32,
    /// `T_margin`: how far the probe median must beat the decoy median.
    pub margin: f32,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            median: 0.45,
            line: 0.5,
            margin: 0.2,
        }
    }
}

/// FR-010: an offset under this is the aligner's own noise (its `NEGLIGIBLE_MS`).
pub const NEGLIGIBLE_MS: i64 = 400;
/// FR-010: `segmented` needs probe groups at offsets further apart than this.
pub const SEGMENT_GAP_MS: i64 = 2_000;
/// FR-010: each `segmented` group has at least this many probes.
pub const SEGMENT_MIN_PROBES: usize = 2;

/// Median of `scores`, with a non-finite score counted as 0. 0 when empty.
pub fn median(scores: &[f32]) -> f32 {
    let mut v: Vec<f32> = scores
        .iter()
        .map(|s| if s.is_finite() { *s } else { 0.0 })
        .collect();
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f32::total_cmp);
    let mid = v.len() / 2;
    let at = |i: usize| v.get(i).copied().unwrap_or(0.0);
    if v.len().is_multiple_of(2) {
        (at(mid - 1) + at(mid)) / 2.0
    } else {
        at(mid)
    }
}

/// The scores of one candidate timing: the probes at that timing and their decoys
/// in the same windows.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    /// Total shift tried, aligner estimate included.
    pub offset_ms: i64,
    /// Speed ratio tried (1.0 in stage 1).
    pub ratio: f64,
    /// One score per probe, in probe order.
    pub probes: Vec<f32>,
    /// One score per decoy, in probe order.
    pub decoys: Vec<f32>,
}

/// FR-007's numbers for one candidate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fit {
    pub median: f32,
    pub decoy: f32,
    pub hits: usize,
    pub n: usize,
}

impl Candidate {
    pub fn fit(&self, t: &Thresholds) -> Fit {
        Fit {
            median: median(&self.probes),
            decoy: median(&self.decoys),
            hits: self.hits(t).count(),
            n: self.probes.len(),
        }
    }

    fn hits<'a>(&'a self, t: &'a Thresholds) -> impl Iterator<Item = usize> + 'a {
        self.probes
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_finite() && **s >= t.line)
            .map(|(i, _)| i)
    }
}

impl Fit {
    /// FR-007: (median or half the probes) and a margin over the decoys.
    pub fn fits(&self, t: &Thresholds) -> bool {
        let strong = self.median >= t.median || (self.n > 0 && 2 * self.hits >= self.n);
        strong && self.median - self.decoy >= t.margin
    }

    /// Decoy-level: the probes do no better than text from elsewhere.
    pub fn decoy_level(&self, t: &Thresholds) -> bool {
        self.median - self.decoy < t.margin
    }
}

impl std::fmt::Display for Fit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "median={:.2} decoy={:.2} hits={}/{}",
            self.median, self.decoy, self.hits, self.n
        )
    }
}

/// A track's verdict (FR-010). [`Verdict::label`] is the metric label;
/// `Display` is the stored reason.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Fits {
        fit: Fit,
    },
    Retimed {
        fit: Fit,
        offset_ms: i64,
        ratio: f64,
    },
    WrongVideo {
        fit: Fit,
    },
    Segmented {
        offsets_ms: Vec<i64>,
    },
    Unknown {
        class: UnknownClass,
        reason: String,
    },
    /// FR-025: a timing-only check's placement, `fits` when it is one piece
    /// at no shift, else `retimed`.
    Timed {
        reference: TimingRef,
        ratio: f64,
        pieces: Vec<TimedPiece>,
    },
}

/// FR-023: what a timing-only check placed the cues against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingRef {
    /// An embedded text track of the same file, by its index.
    Track(u32),
    /// The audio's speech map.
    Speech,
}

impl std::fmt::Display for TimingRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Track(i) => write!(f, "track:{i}"),
            Self::Speech => f.write_str("speech"),
        }
    }
}

/// FR-026: one piece of a placement, keyed by subtitle time so serving can
/// apply it to every cue, signs included: cue time `t` takes the offset of
/// the last piece with `from_ms <= t` (the first piece for earlier cues).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimedPiece {
    /// Subtitle time of the piece's first placed cue.
    pub from_ms: i64,
    pub offset_ms: i64,
    pub cues: usize,
    pub lift: f64,
    pub runner_up: f64,
    /// Too short or not standing out, but found near the cues' own times:
    /// served at offset 0 (left where they are) rather than trusted.
    pub kept: bool,
    /// Cue starts on a reference line start at the offset, of `cues`, when
    /// they alone confirmed a piece that did not stand out by coverage
    /// (FR-035).
    pub onset: Option<usize>,
}

/// FR-025 thresholds: how many times its runner-up's lift each piece's
/// lift must be ([`super::piecewise::Piece::prominence`]). On the
/// 2026-12-02 calibration episode the right placement stood out 3.5 times
/// against an in-sync track and 7 times against speech; a wrong episode's
/// track, 1.07 times.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimingThresholds {
    /// Against an in-sync track of the same file.
    pub reference_prominence: f64,
    /// Against the audio's speech map.
    pub speech_prominence: f64,
}

impl Default for TimingThresholds {
    fn default() -> Self {
        Self {
            reference_prominence: 2.0,
            speech_prominence: 2.0,
        }
    }
}

/// FR-025: a placement under this offset, in one piece at ratio 1, fits.
pub const TIMING_FITS_MS: i64 = 500;

/// Bounded reason classes of `unknown`, for the metric's `reason_class` label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownClass {
    /// FR-002: track and audio languages differ.
    LanguageMismatch,
    /// FR-002: not in the Latin alphabet.
    Script,
    /// FR-003.
    LanguageUntagged,
    /// FR-004.
    TooFewLines,
    /// FR-015a: retries used up.
    AlignerError,
    /// Stage 2 has not run: no `wrong_video` without the wide search (FR-008).
    NotSearched,
    /// FR-010: the best candidate is neither fitting nor decoy-level.
    Inconclusive,
    /// FR-025: nothing lines up with the timing reference.
    NoTimingMatch,
    /// FR-025: a piece too short or too close to its runner-up.
    WeakPieces,
}

impl UnknownClass {
    pub const ALL: [Self; 9] = [
        Self::LanguageMismatch,
        Self::Script,
        Self::LanguageUntagged,
        Self::TooFewLines,
        Self::AlignerError,
        Self::NotSearched,
        Self::Inconclusive,
        Self::NoTimingMatch,
        Self::WeakPieces,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::LanguageMismatch => "language_mismatch",
            Self::Script => "script",
            Self::LanguageUntagged => "language_untagged",
            Self::TooFewLines => "too_few_lines",
            Self::AlignerError => "aligner_error",
            Self::NotSearched => "not_searched",
            Self::Inconclusive => "inconclusive",
            Self::NoTimingMatch => "no_timing_match",
            Self::WeakPieces => "weak_pieces",
        }
    }
}

impl Verdict {
    pub const LABELS: [&'static str; 5] =
        ["fits", "retimed", "wrong_video", "segmented", "unknown"];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Fits { .. } => "fits",
            Self::Retimed { .. } => "retimed",
            Self::WrongVideo { .. } => "wrong_video",
            Self::Segmented { .. } => "segmented",
            Self::Unknown { .. } => "unknown",
            Self::Timed { .. } if self.timed_fits() => "fits",
            Self::Timed { .. } => "retimed",
        }
    }

    /// A one-piece placement at ratio 1 within [`TIMING_FITS_MS`].
    fn timed_fits(&self) -> bool {
        match self {
            Self::Timed { ratio, pieces, .. } => {
                (ratio - 1.0).abs() < 1e-9
                    && pieces.len() == 1
                    && pieces[0].offset_ms.abs() < TIMING_FITS_MS
            }
            _ => false,
        }
    }

    /// FR-019 classes for verdicts other than `unknown`.
    pub const REASON_CLASSES: [&'static str; 6] = [
        "fits",
        "offset",
        "ratio",
        "decoy_level",
        "segmented",
        "pieces",
    ];

    /// Metric `reason_class` (FR-019): why the verdict, in a bounded word.
    pub fn reason_class(&self) -> &'static str {
        match self {
            Self::Fits { .. } => "fits",
            Self::Retimed { ratio, .. } if (ratio - 1.0).abs() >= 1e-9 => "ratio",
            Self::Retimed { .. } => "offset",
            Self::WrongVideo { .. } => "decoy_level",
            Self::Segmented { .. } => "segmented",
            Self::Unknown { class, .. } => class.label(),
            Self::Timed { .. } if self.timed_fits() => "fits",
            Self::Timed { pieces, .. } if pieces.len() > 1 => "pieces",
            Self::Timed { ratio, .. } if (ratio - 1.0).abs() >= 1e-9 => "ratio",
            Self::Timed { .. } => "offset",
        }
    }

    pub fn unknown(class: UnknownClass, reason: impl std::fmt::Display) -> Self {
        Self::Unknown {
            class,
            reason: reason.to_string(),
        }
    }
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fits { fit } | Self::WrongVideo { fit } => write!(f, "{fit}"),
            Self::Retimed {
                fit,
                offset_ms,
                ratio,
            } => write!(f, "{fit} offset_ms={offset_ms} ratio={ratio:.6}"),
            Self::Segmented { offsets_ms } => {
                let list: Vec<String> = offsets_ms.iter().map(i64::to_string).collect();
                write!(f, "offsets_ms={}", list.join(","))
            }
            Self::Unknown { reason, .. } => f.write_str(reason),
            Self::Timed {
                reference,
                ratio,
                pieces,
            } => {
                write!(
                    f,
                    "pieces={} ref={reference} ratio={ratio:.6} [",
                    pieces.len()
                )?;
                for (i, p) in pieces.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(
                        f,
                        "{:.1}s:{:+.1}s n={} {:.3}/{:.3}{}",
                        p.from_ms as f64 / 1000.0,
                        p.offset_ms as f64 / 1000.0,
                        p.cues,
                        p.lift,
                        p.runner_up,
                        if p.kept { " kept" } else { "" }
                    )?;
                    if let Some(hits) = p.onset {
                        write!(f, " onset={hits}/{}", p.cues)?;
                    }
                }
                f.write_str("]")
            }
        }
    }
}

/// FR-025: the verdict of a timing-only check. `cues` are the placed cues
/// in start order, as given to [`super::piecewise::place`]; `placement` is
/// its answer.
pub fn decide_timing(
    reference: TimingRef,
    cues: &[(i64, i64)],
    placement: Option<&super::piecewise::Placement>,
    t: &TimingThresholds,
) -> Verdict {
    let Some(placement) = placement.filter(|p| !p.pieces.is_empty()) else {
        return Verdict::unknown(
            UnknownClass::NoTimingMatch,
            format_args!("no_timing_match ref={reference} cues={}", cues.len()),
        );
    };
    let margin = match reference {
        TimingRef::Track(_) => t.reference_prominence,
        TimingRef::Speech => t.speech_prominence,
    };
    let strong = |p: &super::piecewise::Piece| {
        p.cues() >= super::piecewise::MIN_PIECE_CUES && p.prominence() >= margin
    };
    // A track of another video lines up about as well everywhere. A track
    // cut in two near-equal halves does too as a whole, but each half stands
    // out on its own: that is judged piece by piece.
    let whole = &placement.whole;
    let split_clearly = placement.pieces.len() >= 2 && placement.pieces.iter().all(strong);
    if whole.prominence() < margin && !split_clearly {
        return Verdict::unknown(
            UnknownClass::NoTimingMatch,
            format_args!(
                "no_timing_match ref={reference} cues={} best={:+.1}s {:.3}/{:.3}",
                cues.len(),
                whole.offset_ms as f64 / 1000.0,
                whole.lift,
                whole.runner_up
            ),
        );
    }
    // A weak piece near the cues' own times is left where it is: the search
    // keeps 0 as a candidate for exactly the cues a cut did not move. At
    // another ratio "where it is" would still move it, so it is judged.
    let unit_ratio = (placement.ratio - 1.0).abs() < 1e-9;
    let keepable = |p: &super::piecewise::Piece| {
        unit_ratio
            && !strong(p)
            && !p.onset_confirmed()
            && p.offset_ms.abs() <= super::piecewise::REFINE_MS
    };
    let pieces: Vec<TimedPiece> = placement
        .pieces
        .iter()
        .map(|p| TimedPiece {
            from_ms: cues.get(p.first).map_or(0, |c| c.0),
            offset_ms: if keepable(p) { 0 } else { p.offset_ms },
            cues: p.cues(),
            lift: p.lift,
            runner_up: p.runner_up,
            kept: keepable(p),
            onset: (!strong(p) && p.onset_confirmed()).then_some(p.onset.hits),
        })
        .collect();
    let timed = Verdict::Timed {
        reference,
        ratio: placement.ratio,
        pieces,
    };
    let judged: Vec<_> = placement.pieces.iter().filter(|p| !keepable(p)).collect();
    let smallest = judged.iter().map(|p| p.cues()).min().unwrap_or(0);
    // A piece the line starts confirm is as good as one that stands out.
    let weakest = judged
        .iter()
        .map(|p| {
            if p.onset_confirmed() {
                f64::INFINITY
            } else {
                p.prominence()
            }
        })
        .fold(f64::INFINITY, f64::min);
    if judged.is_empty() {
        return Verdict::unknown(
            UnknownClass::WeakPieces,
            format_args!("weak_pieces:none_strong {timed}"),
        );
    }
    if timed.timed_fits() && weakest >= margin {
        return timed;
    }
    // A correction must not swap cues: each piece starts no earlier than
    // the last cue of the piece before it.
    let at = |i: usize, o: i64| {
        cues.get(i)
            .map_or(0, |c| (c.0 as f64 * placement.ratio) as i64 + o)
    };
    let Verdict::Timed { pieces, .. } = &timed else {
        return timed;
    };
    let in_order = placement
        .pieces
        .iter()
        .zip(pieces)
        .collect::<Vec<_>>()
        .windows(2)
        .all(|w| at(w[1].0.first, w[1].1.offset_ms) >= at(w[0].0.last, w[0].1.offset_ms));
    if smallest < super::piecewise::MIN_PIECE_CUES || weakest < margin || !in_order {
        let order = if in_order { "" } else { " out_of_order" };
        return Verdict::unknown(
            UnknownClass::WeakPieces,
            format_args!("weak_pieces:{smallest}/x{weakest:.1}{order} {timed}"),
        );
    }
    timed
}

fn is_identity(c: &Candidate) -> bool {
    c.offset_ms.abs() < NEGLIGIBLE_MS && (c.ratio - 1.0).abs() < 1e-9
}

/// FR-010 `segmented`: two candidates more than [`SEGMENT_GAP_MS`] apart, each
/// with a group of at least [`SEGMENT_MIN_PROBES`] probes that hit there and
/// not at the other.
fn segmented(cands: &[&Candidate], t: &Thresholds) -> Option<Vec<i64>> {
    for (i, a) in cands.iter().enumerate() {
        for b in cands.iter().skip(i + 1) {
            if (a.offset_ms - b.offset_ms).abs() <= SEGMENT_GAP_MS {
                continue;
            }
            let ha: Vec<usize> = a.hits(t).collect();
            let hb: Vec<usize> = b.hits(t).collect();
            let only_a = ha.iter().filter(|p| !hb.contains(p)).count();
            let only_b = hb.iter().filter(|p| !ha.contains(p)).count();
            if only_a >= SEGMENT_MIN_PROBES && only_b >= SEGMENT_MIN_PROBES {
                let mut offs = vec![a.offset_ms, b.offset_ms];
                offs.sort_unstable();
                return Some(offs);
            }
        }
    }
    None
}

/// FR-007 / FR-008 / FR-010 over the candidates tried for one track.
///
/// `stage2` is `None` when the wide search has not run (slice 2 of the plan):
/// then a track that does not fit is `unknown` (`not_searched`), never
/// `wrong_video`. Candidates in `stage2` are in the order tried; the first that
/// fits wins.
pub fn decide(stage1: &Candidate, stage2: Option<&[Candidate]>, t: &Thresholds) -> Verdict {
    let fit1 = stage1.fit(t);
    if fit1.fits(t) {
        return if is_identity(stage1) {
            Verdict::Fits { fit: fit1 }
        } else {
            Verdict::Retimed {
                fit: fit1,
                offset_ms: stage1.offset_ms,
                ratio: stage1.ratio,
            }
        };
    }
    let wide = stage2.unwrap_or(&[]);
    if let Some(c) = wide.iter().find(|c| c.fit(t).fits(t)) {
        return Verdict::Retimed {
            fit: c.fit(t),
            offset_ms: c.offset_ms,
            ratio: c.ratio,
        };
    }
    let all: Vec<&Candidate> = std::iter::once(stage1).chain(wide).collect();
    if let Some(offsets_ms) = segmented(&all, t) {
        return Verdict::Segmented { offsets_ms };
    }
    let Some(wide) = stage2 else {
        return Verdict::unknown(
            UnknownClass::NotSearched,
            format_args!("not_searched {fit1}"),
        );
    };
    // Only the wide search can call a track wrong: with no stage-2
    // candidate there is nothing to call it on.
    let Some(best) = wide
        .iter()
        .map(|c| c.fit(t))
        .max_by(|a, b| a.median.total_cmp(&b.median))
    else {
        return Verdict::unknown(
            UnknownClass::Inconclusive,
            format_args!("inconclusive no_candidates {fit1}"),
        );
    };
    if best.decoy_level(t) {
        Verdict::WrongVideo { fit: best }
    } else {
        Verdict::unknown(
            UnknownClass::Inconclusive,
            format_args!("inconclusive {best}"),
        )
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    // Score vectors shaped like the 2026-11-12 spike's: right text around a
    // median of 0.90, decoy and wrong-video text around 0.25.
    const RIGHT: [f32; 12] = [
        0.93, 0.88, 0.91, 0.95, 0.62, 0.90, 0.87, 0.97, 0.41, 0.92, 0.89, 0.90,
    ];
    const DECOY: [f32; 12] = [
        0.22, 0.31, 0.18, 0.27, 0.25, 0.40, 0.12, 0.26, 0.24, 0.30, 0.19, 0.28,
    ];
    const WRONG: [f32; 12] = [
        0.30, 0.21, 0.27, 0.35, 0.19, 0.28, 0.24, 0.52, 0.26, 0.29, 0.22, 0.33,
    ];

    fn cand(offset_ms: i64, ratio: f64, probes: &[f32], decoys: &[f32]) -> Candidate {
        Candidate {
            offset_ms,
            ratio,
            probes: probes.to_vec(),
            decoys: decoys.to_vec(),
        }
    }

    fn t() -> Thresholds {
        Thresholds::default()
    }

    #[test]
    fn median_handles_even_odd_empty_and_nan() {
        assert_eq!(median(&[]), 0.0);
        assert!((median(&[0.1, 0.9, 0.5]) - 0.5).abs() < 1e-6);
        assert!((median(&[0.2, 0.4, 0.6, 0.8]) - 0.5).abs() < 1e-6);
        assert!((median(&[f32::NAN, 0.2, 0.4]) - 0.2).abs() < 1e-6);
    }

    #[test]
    fn right_text_at_its_own_time_fits() {
        let v = decide(&cand(120, 1.0, &RIGHT, &DECOY), None, &t());
        assert_eq!(v.label(), "fits");
        assert_eq!(v.to_string(), "median=0.90 decoy=0.25 hits=11/12");
    }

    #[test]
    fn aligner_offset_past_noise_is_retimed() {
        let v = decide(&cand(3_000, 1.0, &RIGHT, &DECOY), None, &t());
        assert_eq!(v.label(), "retimed");
        assert!(
            v.to_string().ends_with("offset_ms=3000 ratio=1.000000"),
            "{v}"
        );
    }

    #[test]
    fn half_the_probes_hitting_fits_even_with_a_low_median() {
        let probes = [
            0.55, 0.55, 0.55, 0.55, 0.55, 0.55, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1,
        ];
        let decoys = [0.05; 12];
        let fit = cand(0, 1.0, &probes, &decoys).fit(&t());
        assert!(fit.median < t().median);
        assert!(fit.fits(&t()));
    }

    #[test]
    fn high_scores_without_a_margin_over_decoys_do_not_fit() {
        // Text the aligner scores well whatever the audio: no evidence either way.
        let fit = cand(0, 1.0, &RIGHT, &RIGHT).fit(&t());
        assert!(!fit.fits(&t()));
    }

    #[test]
    fn without_the_wide_search_a_misfit_is_never_wrong_video() {
        let v = decide(&cand(0, 1.0, &WRONG, &DECOY), None, &t());
        assert_eq!(v.reason_class(), "not_searched");
        assert!(v.to_string().starts_with("not_searched median=0.28"), "{v}");
    }

    #[test]
    fn wide_search_fit_is_retimed_with_its_ratio() {
        let wide = [
            cand(20_000, 1.0, &WRONG, &DECOY),
            cand(-1_500, 25.0 / 23.976, &RIGHT, &DECOY),
        ];
        let v = decide(&cand(0, 1.0, &WRONG, &DECOY), Some(&wide), &t());
        assert_eq!(v.label(), "retimed");
        assert!(
            v.to_string().ends_with("offset_ms=-1500 ratio=1.042709"),
            "{v}"
        );
    }

    #[test]
    fn decoy_level_everywhere_is_wrong_video() {
        let wide = [
            cand(20_000, 1.0, &WRONG, &DECOY),
            cand(-40_000, 1.0, &DECOY, &DECOY),
        ];
        let v = decide(&cand(0, 1.0, &WRONG, &DECOY), Some(&wide), &t());
        assert_eq!(v.label(), "wrong_video");
        assert_eq!(v.to_string(), "median=0.28 decoy=0.25 hits=1/12");
    }

    #[test]
    fn a_wide_search_with_no_candidates_is_inconclusive_not_wrong() {
        let v = decide(&cand(0, 1.0, &WRONG, &DECOY), Some(&[]), &t());
        assert_eq!(v.reason_class(), "inconclusive");
        assert!(
            v.to_string().starts_with("inconclusive no_candidates"),
            "{v}"
        );
    }

    #[test]
    fn non_finite_scores_are_not_hits() {
        let probes = [f32::INFINITY, f32::INFINITY, 0.1, 0.1];
        assert_eq!(cand(0, 1.0, &probes, &[0.0; 4]).fit(&t()).hits, 0);
    }

    #[test]
    fn neither_fitting_nor_decoy_level_is_inconclusive() {
        let mid = [
            0.50, 0.40, 0.48, 0.45, 0.42, 0.47, 0.44, 0.41, 0.46, 0.43, 0.49, 0.30,
        ];
        let v = decide(&cand(0, 1.0, &mid, &[0.1; 12]), Some(&[]), &t());
        assert_eq!(v.reason_class(), "inconclusive");
    }

    #[test]
    fn two_groups_fitting_at_offsets_far_apart_are_segmented() {
        let first_half = [0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.2, 0.2, 0.2, 0.2, 0.2, 0.2];
        let mut second_half = first_half;
        second_half.reverse();
        // Each alone has half hits, but a low median and a short margin.
        let decoys = [0.45; 12];
        let wide = [cand(30_000, 1.0, &second_half, &decoys)];
        let v = decide(&cand(0, 1.0, &first_half, &decoys), Some(&wide), &t());
        assert_eq!(v.label(), "segmented");
        assert_eq!(v.to_string(), "offsets_ms=0,30000");
    }

    #[test]
    fn labels_are_distinct_and_stable() {
        let mut labels: Vec<&str> = Verdict::LABELS.to_vec();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), Verdict::LABELS.len());
        let mut classes: Vec<&str> = Verdict::REASON_CLASSES.to_vec();
        classes.extend(UnknownClass::ALL.iter().map(|c| c.label()));
        let n = classes.len();
        classes.sort_unstable();
        classes.dedup();
        assert_eq!(classes.len(), n);
    }

    #[test]
    fn reason_class_says_offset_or_ratio_for_a_retimed_track() {
        let off = decide(&cand(3_000, 1.0, &RIGHT, &DECOY), None, &t());
        assert_eq!(off.reason_class(), "offset");
        let wide = [cand(0, 25.0 / 23.976, &RIGHT, &DECOY)];
        let ratio = decide(&cand(0, 1.0, &WRONG, &DECOY), Some(&wide), &t());
        assert_eq!(ratio.reason_class(), "ratio");
        assert_eq!(
            decide(&cand(0, 1.0, &RIGHT, &DECOY), None, &t()).reason_class(),
            "fits"
        );
    }

    use super::super::piecewise::{Onset, Piece, Placement};

    /// Cues every 4 s from 0, one second long.
    fn every_4s(n: i64) -> Vec<(i64, i64)> {
        (0..n).map(|i| (i * 4_000, i * 4_000 + 1_000)).collect()
    }

    fn piece(first: usize, last: usize, offset_ms: i64, lift: f64, runner_up: f64) -> Piece {
        Piece {
            first,
            last,
            offset_ms,
            lift,
            runner_up,
            onset: Default::default(),
        }
    }

    /// A placement whose whole track stands out 10 times.
    fn placed(ratio: f64, pieces: Vec<Piece>) -> Placement {
        let last = pieces.last().map_or(0, |p| p.last);
        Placement {
            ratio,
            pieces,
            whole: piece(0, last, 0, 0.5, 0.05),
        }
    }

    #[test]
    fn a_track_placed_in_two_clear_pieces_is_retimed_by_piece() {
        let cues = every_4s(100);
        let p = placed(
            1.0,
            vec![
                piece(0, 14, 2_000, 0.6, 0.05),
                piece(15, 99, 92_400, 0.7, 0.01),
            ],
        );
        let v = decide_timing(
            TimingRef::Track(2),
            &cues,
            Some(&p),
            &TimingThresholds::default(),
        );
        assert_eq!(v.label(), "retimed");
        assert_eq!(v.reason_class(), "pieces");
        assert_eq!(
            v.to_string(),
            "pieces=2 ref=track:2 ratio=1.000000 [0.0s:+2.0s n=15 0.600/0.050, 60.0s:+92.4s n=85 0.700/0.010]"
        );
        let Verdict::Timed { pieces, .. } = &v else {
            panic!("{v:?}")
        };
        assert_eq!(pieces[1].from_ms, 60_000);
    }

    #[test]
    fn a_weak_piece_the_line_starts_confirm_is_moved() {
        // The same cold open, 23 cues found 2.0 s late and not standing out
        // by coverage (1.1 times), but 13 of its cue starts land on line
        // starts there and 3 at its own times: moved, and it does not sink
        // the placement.
        let cues = every_4s(100);
        let mut open = piece(0, 22, 2_000, 0.229, 0.209);
        open.onset = Onset {
            hits: 13,
            at_zero: 3,
        };
        let p = placed(1.0, vec![open, piece(23, 99, 92_400, 0.7, 0.05)]);
        let v = decide_timing(
            TimingRef::Track(2),
            &cues,
            Some(&p),
            &TimingThresholds::default(),
        );
        assert_eq!(v.label(), "retimed", "{v}");
        let Verdict::Timed { pieces, .. } = &v else {
            panic!("{v:?}")
        };
        assert_eq!((pieces[0].offset_ms, pieces[0].kept), (2_000, false));
        assert_eq!(pieces[0].onset, Some(13));
        assert!(
            v.to_string().contains("n=23 0.229/0.209 onset=13/23"),
            "{v}"
        );
        // Too few line starts, or as many at its own times: left there.
        for (hits, at_zero) in [(8, 1), (13, 5)] {
            let mut weak = piece(0, 22, 2_000, 0.229, 0.209);
            weak.onset = Onset { hits, at_zero };
            let p = placed(1.0, vec![weak, piece(23, 99, 92_400, 0.7, 0.05)]);
            let v = decide_timing(
                TimingRef::Track(2),
                &cues,
                Some(&p),
                &TimingThresholds::default(),
            );
            let Verdict::Timed { pieces, .. } = &v else {
                panic!("{v:?}")
            };
            assert_eq!(
                (pieces[0].offset_ms, pieces[0].kept),
                (0, true),
                "{hits}/{at_zero}"
            );
        }
    }

    #[test]
    fn a_weak_piece_near_its_own_times_is_left_there() {
        // A sparse cold open: seven lines found 1.9 s late, not standing out;
        // the episode after the cut placed clearly.
        let cues = every_4s(100);
        let p = placed(
            1.0,
            vec![
                piece(0, 6, 1_900, 0.3, 0.25),
                piece(7, 99, 92_400, 0.7, 0.05),
            ],
        );
        let v = decide_timing(
            TimingRef::Track(2),
            &cues,
            Some(&p),
            &TimingThresholds::default(),
        );
        assert_eq!(v.label(), "retimed", "{v}");
        let Verdict::Timed { pieces, .. } = &v else {
            panic!("{v:?}")
        };
        assert_eq!((pieces[0].offset_ms, pieces[0].kept), (0, true));
        assert_eq!((pieces[1].offset_ms, pieces[1].kept), (92_400, false));
        assert!(v.to_string().contains("n=7 0.300/0.250 kept"), "{v}");
        // Nothing strong at all is not a correction.
        let p = placed(1.0, vec![piece(0, 99, 1_900, 0.3, 0.25)]);
        let v = decide_timing(
            TimingRef::Track(2),
            &cues,
            Some(&p),
            &TimingThresholds::default(),
        );
        assert_eq!(v.reason_class(), "weak_pieces", "{v}");
        // At another speed, offset 0 still moves the cue, so the weak piece
        // is judged instead of kept.
        let p = placed(
            25.0 / 23.976,
            vec![
                piece(0, 6, 1_900, 0.3, 0.25),
                piece(7, 99, 92_400, 0.7, 0.05),
            ],
        );
        let v = decide_timing(
            TimingRef::Track(2),
            &cues,
            Some(&p),
            &TimingThresholds::default(),
        );
        assert_eq!(v.reason_class(), "weak_pieces", "{v}");
    }

    #[test]
    fn two_clear_halves_are_retimed_though_neither_stands_out_for_the_whole() {
        // Cut in the middle: each half's offset is the other's runner-up for
        // the whole track, yet each stands out in its own scan.
        let cues = every_4s(100);
        let halves = vec![
            piece(0, 49, 2_000, 0.6, 0.1),
            piece(50, 99, 92_400, 0.6, 0.1),
        ];
        let mut p = placed(1.0, halves);
        p.whole = piece(0, 99, 92_400, 0.31, 0.30);
        let t = TimingThresholds::default();
        let v = decide_timing(TimingRef::Track(2), &cues, Some(&p), &t);
        assert_eq!(v.label(), "retimed", "{v}");
        // One weak half and another episode's track stays no match.
        p.pieces[0].runner_up = 0.5;
        let v = decide_timing(TimingRef::Track(2), &cues, Some(&p), &t);
        assert_eq!(v.reason_class(), "no_timing_match", "{v}");
    }

    #[test]
    fn one_piece_at_no_shift_fits_and_one_shifted_piece_is_an_offset() {
        let cues = every_4s(60);
        let t = TimingThresholds::default();
        let fits = placed(1.0, vec![piece(0, 59, 100, 0.6, 0.1)]);
        let v = decide_timing(TimingRef::Speech, &cues, Some(&fits), &t);
        assert_eq!((v.label(), v.reason_class()), ("fits", "fits"));
        let off = placed(1.0, vec![piece(0, 59, 45_000, 0.6, 0.1)]);
        let v = decide_timing(TimingRef::Speech, &cues, Some(&off), &t);
        assert_eq!((v.label(), v.reason_class()), ("retimed", "offset"));
        let ratio = placed(25.0 / 23.976, vec![piece(0, 59, 0, 0.6, 0.1)]);
        let v = decide_timing(TimingRef::Speech, &cues, Some(&ratio), &t);
        assert_eq!((v.label(), v.reason_class()), ("retimed", "ratio"));
    }

    #[test]
    fn a_short_close_or_crossing_piece_is_not_trusted() {
        let cues = every_4s(100);
        let t = TimingThresholds::default();
        let weak = |p: Vec<Piece>| {
            let v = decide_timing(TimingRef::Track(2), &cues, Some(&placed(1.0, p)), &t);
            assert_eq!(v.reason_class(), "weak_pieces", "{v}");
            v.to_string()
        };
        // Seven cues are too few to move 30 s.
        let r = weak(vec![
            piece(0, 6, 30_000, 0.6, 0.0),
            piece(7, 99, 92_400, 0.7, 0.0),
        ]);
        assert!(r.starts_with("weak_pieces:7/"), "{r}");
        // Under twice its runner-up.
        let r = weak(vec![piece(0, 99, 30_000, 0.5, 0.3)]);
        assert!(r.starts_with("weak_pieces:100/x1.7"), "{r}");
        // A later piece moved back over the one before it.
        let r = weak(vec![
            piece(0, 49, 60_000, 0.6, 0.0),
            piece(50, 99, 0, 0.7, 0.0),
        ]);
        assert!(r.contains("out_of_order"), "{r}");
        // A weak lift with a runner-up at chance still stands out.
        let p = placed(1.0, vec![piece(0, 99, 30_000, 0.05, 0.007)]);
        let v = decide_timing(TimingRef::Speech, &cues, Some(&p), &t);
        assert_eq!(v.label(), "retimed", "{v}");
    }

    #[test]
    fn nothing_placed_or_nothing_standing_out_is_no_timing_match() {
        let t = TimingThresholds::default();
        let v = decide_timing(TimingRef::Speech, &every_4s(10), None, &t);
        assert_eq!(v.reason_class(), "no_timing_match");
        assert_eq!(v.to_string(), "no_timing_match ref=speech cues=10");
        // Another episode's track: its best is barely above the next best.
        let cues = every_4s(100);
        let mut p = placed(1.0, vec![piece(0, 99, -60_200, 0.048, 0.0)]);
        p.whole = piece(0, 99, -60_200, 0.048, 0.045);
        let v = decide_timing(TimingRef::Track(2), &cues, Some(&p), &t);
        assert_eq!(v.reason_class(), "no_timing_match");
        assert_eq!(
            v.to_string(),
            "no_timing_match ref=track:2 cues=100 best=-60.2s 0.048/0.045"
        );
    }
}
