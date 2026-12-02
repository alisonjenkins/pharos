//! Spec 040 FR-023/FR-024: where a track's cues sit in the video, piece by
//! piece, found from a timing reference alone. The reference is either the
//! speech map of the audio ([`Speech`] from the [`super::coarse::Listener`])
//! or the frames an in-sync track of the same video covers
//! ([`Speech::from_cues`]). Neither needs the track's language: only the
//! pattern of when lines are on screen is compared, so a translation is
//! placed as well as a transcript.
//!
//! A single shift cannot fix a track timed for another cut of the video (one
//! without the opening song, or with a recap): the cues before the cut sit
//! at one offset and the cues after it at another. So the search runs in
//! three steps:
//!
//! 1. **Candidates.** Each window of [`WINDOWS_MS`] of cues finds its own best
//!    offset within ±[`RANGE_MS`]; the distinct winners are the candidates.
//! 2. **Pieces.** A Viterbi pass picks one candidate per cue, scoring how
//!    well each cue lines up with the reference and charging [`SWITCH`] for
//!    every change of offset, so a change needs several cues of evidence.
//! 3. **Refine.** Each piece's offset is searched again frame by frame within
//!    ±[`REFINE_MS`] over its own cues.
//!
//! Every piece carries its lift and the best other candidate's lift over the
//! same cues, so the caller can refuse a placement that is not clearly better
//! than the next one.

use super::coarse::{frame_of, Speech, FRAME_MS, RATIOS};

/// Offsets searched either way: a missing opening or recap is up to a few
/// minutes.
pub const RANGE_MS: i64 = 300_000;
/// Candidate windows, by time: the long one finds an offset in sparse
/// dialogue, the short one a short piece such as a cold open.
pub const WINDOWS_MS: [i64; 2] = [120_000, 30_000];
/// A window needs this many cues to vote.
const MIN_WINDOW_CUES: usize = 6;
/// Candidates closer than this are one.
const CANDIDATE_GAP_MS: i64 = 2_000;
/// Most candidates the pieces choose from.
const MAX_CANDIDATES: usize = 8;
/// A window's winner must line up at least this much better than chance.
const MIN_WINDOW_LIFT: f64 = 0.15;
/// Cost of changing offset between two cues, in summed per-cue lift: about
/// five well-placed cues must agree before a change pays.
pub const SWITCH: f64 = 4.0;
/// Each piece's offset is refined this far either way.
pub const REFINE_MS: i64 = 1_000;
/// A piece with fewer cues is too little evidence to move them: a few lines
/// can line up with chance (FR-024).
pub const MIN_PIECE_CUES: usize = 8;

/// One run of consecutive cues sharing an offset:
/// `video_ms = sub_ms * ratio + offset_ms`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Piece {
    /// Index of the piece's first cue, in the order given.
    pub first: usize,
    /// Index of its last cue, inclusive.
    pub last: usize,
    pub offset_ms: i64,
    /// Mean share of the piece's cue frames on the reference beyond chance.
    pub lift: f64,
    /// The same for the best other candidate over the same cues.
    pub runner_up: f64,
}

/// Where a whole track sits.
#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
    pub ratio: f64,
    pub pieces: Vec<Piece>,
}

impl Placement {
    /// The offset for cue `i`.
    pub fn offset_of(&self, i: usize) -> Option<i64> {
        self.pieces
            .iter()
            .find(|p| (p.first..=p.last).contains(&i))
            .map(|p| p.offset_ms)
    }

    /// Cues in the smallest piece.
    pub fn smallest_piece(&self) -> usize {
        self.pieces
            .iter()
            .map(|p| p.last + 1 - p.first)
            .min()
            .unwrap_or(0)
    }

    /// The weakest margin over the runner-up of any piece.
    pub fn min_margin(&self) -> f64 {
        self.pieces
            .iter()
            .map(|p| p.lift - p.runner_up)
            .fold(f64::INFINITY, f64::min)
    }
}

/// Prefix sums over the reference, for O(1) overlap per cue.
struct Reference {
    prefix: Vec<u32>,
    len: i64,
    /// Share of frames on, the chance a cue frame lands on one.
    p: f64,
}

impl Reference {
    fn new(speech: &Speech) -> Option<Self> {
        let on = speech.on();
        if on.is_empty() {
            return None;
        }
        let mut prefix = Vec::with_capacity(on.len() + 1);
        prefix.push(0u32);
        for (i, &b) in on.iter().enumerate() {
            prefix.push(prefix[i] + u32::from(b));
        }
        let len = i64::try_from(on.len()).ok()?;
        let p = f64::from(prefix[on.len()]) / on.len() as f64;
        Some(Self { prefix, len, p })
    }

    fn at(&self, f: i64) -> i64 {
        i64::from(self.prefix[usize::try_from(f.clamp(0, self.len)).unwrap_or(0)])
    }

    /// One cue's frames `[a, b)` at `offset` frames: frames on the reference
    /// beyond chance, over the cue's length (`-1..=1`). A cue pushed past
    /// either end of the video scores 0 for the frames outside it.
    fn lift(&self, (a, b): (i64, i64), offset: i64) -> f64 {
        let (s, e) = (a + offset, b + offset);
        let hits = self.at(e) - self.at(s);
        let inside = e.clamp(0, self.len) - s.clamp(0, self.len);
        (hits as f64 - inside as f64 * self.p) / (b - a) as f64
    }
}

/// The cues as frames at `ratio`, each at least one frame long.
fn frames(cues: &[(i64, i64)], ratio: f64) -> Vec<(i64, i64)> {
    cues.iter()
        .map(|&(a, b)| {
            let s = frame_of(a as f64 * ratio);
            (s, frame_of(b as f64 * ratio).max(s + 1))
        })
        .collect()
}

/// The best offset (frames) in `range` for cues `idx`, and its mean lift.
fn best_offset(
    reference: &Reference,
    cues: &[(i64, i64)],
    idx: std::ops::Range<usize>,
    range: std::ops::RangeInclusive<i64>,
) -> Option<(i64, f64)> {
    let n = idx.len();
    if n == 0 {
        return None;
    }
    range
        .map(|o| {
            let sum: f64 = cues[idx.clone()]
                .iter()
                .map(|&c| reference.lift(c, o))
                .sum();
            (o, sum / n as f64)
        })
        // Ties go to the smaller shift, so silence never invents one.
        .max_by(|x, y| x.1.total_cmp(&y.1).then(y.0.abs().cmp(&x.0.abs())))
}

/// Step 1: each window's winning offset (frames), distinct, best first.
fn candidates(reference: &Reference, cues: &[(i64, i64)]) -> Vec<i64> {
    let range = RANGE_MS / FRAME_MS;
    let mut won: Vec<(i64, f64)> = Vec::new();
    for window in WINDOWS_MS.map(|w| w / FRAME_MS) {
        windows(reference, cues, window, range, &mut won);
    }
    won.sort_by(|x, y| y.1.total_cmp(&x.1));
    let gap = CANDIDATE_GAP_MS / FRAME_MS;
    let mut out: Vec<i64> = Vec::new();
    for (o, _) in won {
        if out.len() == MAX_CANDIDATES {
            break;
        }
        if out.iter().all(|&k| (k - o).abs() >= gap) {
            out.push(o);
        }
    }
    out
}

/// Each `window`-frame stretch of cues' winning offset, into `won`.
fn windows(
    reference: &Reference,
    cues: &[(i64, i64)],
    window: i64,
    range: i64,
    won: &mut Vec<(i64, f64)>,
) {
    let mut start = 0;
    while start < cues.len() {
        let from = cues[start].0;
        let end = cues[start..]
            .iter()
            .position(|c| c.0 >= from + window)
            .map_or(cues.len(), |k| start + k);
        if end - start >= MIN_WINDOW_CUES {
            if let Some(w) = best_offset(reference, cues, start..end, -range..=range) {
                if w.1 >= MIN_WINDOW_LIFT {
                    won.push(w);
                }
            }
        }
        // Half-overlapping windows, so a cut is never only at an edge.
        let half = cues[start..end]
            .iter()
            .position(|c| c.0 >= from + window / 2)
            .map_or(end, |k| start + k);
        start = half.max(start + 1);
    }
}

/// Step 2: one candidate index per cue, by Viterbi.
fn assign(reference: &Reference, cues: &[(i64, i64)], cands: &[i64]) -> Vec<usize> {
    let k = cands.len();
    let mut score: Vec<f64> = cands.iter().map(|&o| reference.lift(cues[0], o)).collect();
    let mut back: Vec<Vec<usize>> = Vec::with_capacity(cues.len());
    back.push((0..k).collect());
    for &cue in &cues[1..] {
        let (best_prev, best_score) = score
            .iter()
            .copied()
            .enumerate()
            .max_by(|x, y| x.1.total_cmp(&y.1))
            .unwrap_or((0, 0.0));
        let mut next = Vec::with_capacity(k);
        let mut from = Vec::with_capacity(k);
        for (j, &o) in cands.iter().enumerate() {
            let (stay, switch) = (score[j], best_score - SWITCH);
            let (prev, base) = if stay >= switch {
                (j, stay)
            } else {
                (best_prev, switch)
            };
            next.push(base + reference.lift(cue, o));
            from.push(prev);
        }
        score = next;
        back.push(from);
    }
    let mut at = score
        .iter()
        .copied()
        .enumerate()
        .max_by(|x, y| x.1.total_cmp(&y.1))
        .map_or(0, |(j, _)| j);
    let mut path = vec![0; cues.len()];
    for i in (0..cues.len()).rev() {
        path[i] = at;
        at = back[i][at];
    }
    path
}

/// The track's placement at `ratio`, or `None` when nothing lines up better
/// than chance. `cues` are `(start_ms, end_ms)` in start order.
fn place_at(reference: &Reference, cues: &[(i64, i64)], ratio: f64) -> Option<(Placement, f64)> {
    let fr = frames(cues, ratio);
    let cands = candidates(reference, &fr);
    if cands.is_empty() {
        return None;
    }
    let path = assign(reference, &fr, &cands);
    let refine = REFINE_MS / FRAME_MS;
    let mut pieces = Vec::new();
    let mut total = 0.0;
    let mut first = 0;
    for i in 1..=path.len() {
        if i < path.len() && path[i] == path[first] {
            continue;
        }
        let o = cands[path[first]];
        let (offset, lift) = best_offset(reference, &fr, first..i, o - refine..=o + refine)?;
        let runner_up = cands
            .iter()
            .filter(|&&c| (c - o).abs() > refine)
            .map(|&c| {
                fr[first..i]
                    .iter()
                    .map(|&q| reference.lift(q, c))
                    .sum::<f64>()
                    / (i - first) as f64
            })
            .fold(0.0, f64::max);
        total += lift * (i - first) as f64;
        pieces.push(Piece {
            first,
            last: i - 1,
            offset_ms: offset * FRAME_MS,
            lift,
            runner_up,
        });
        first = i;
    }
    Some((Placement { ratio, pieces }, total))
}

/// FR-023: where `cues` sit against `reference`, at ratio 1 or one of
/// [`RATIOS`], piece by piece. `cues` are `(start_ms, end_ms)` in start
/// order. `None` when nothing lines up better than chance.
pub fn place(reference: &Speech, cues: &[(i64, i64)]) -> Option<Placement> {
    let reference = Reference::new(reference)?;
    if cues.is_empty() || cues.windows(2).any(|w| w[1].0 < w[0].0) {
        return None;
    }
    std::iter::once(1.0)
        .chain(RATIOS)
        .filter_map(|r| place_at(&reference, cues, r))
        // A ratio must beat 1 outright, never on a tie.
        .reduce(|best, next| if next.1 > best.1 { next } else { best })
        .map(|(p, _)| p)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// Irregular dialogue-like cues from `from_ms` to `to_ms`.
    fn dialogue(from_ms: i64, to_ms: i64, seed: u64) -> Vec<(i64, i64)> {
        lines(from_ms, to_ms, seed, 3)
    }

    /// As [`dialogue`], gaps up to `spread` × 4 s.
    fn lines(from_ms: i64, to_ms: i64, mut seed: u64, spread: i64) -> Vec<(i64, i64)> {
        let mut out = Vec::new();
        let mut t = from_ms;
        while t < to_ms {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let len = 800 + i64::try_from(seed >> 52).unwrap() % 3_000;
            let gap = 300 + i64::try_from((seed >> 40) & 0xfff).unwrap() * spread;
            out.push((t, t + len));
            t += len + gap;
        }
        out
    }

    type Cues = Vec<(i64, i64)>;

    fn shifted(cues: &[(i64, i64)], by: i64) -> Vec<(i64, i64)> {
        cues.iter().map(|&(a, b)| (a + by, b + by)).collect()
    }

    /// The video's own timing: a busy cold open (about 15 lines in a
    /// minute), a 90 s opening song with no lines, then the episode.
    fn video() -> (Cues, Cues) {
        let cold = lines(2_000, 62_000, 3, 1);
        assert!((12..=20).contains(&cold.len()), "{}", cold.len());
        (cold, dialogue(160_000, 1_400_000, 9))
    }

    #[test]
    fn a_track_timed_without_the_opening_is_placed_in_two_pieces() {
        let (cold, body) = video();
        let reference: Vec<_> = cold.iter().chain(&body).copied().collect();
        let speech = Speech::from_cues(&reference, 1_500_000);
        // Timed for a cut with no opening: the cold open 2 s early, the
        // episode 92.4 s early.
        let mut track = shifted(&cold, -2_000);
        track.extend(shifted(&body, -92_400));
        let got = place(&speech, &track).unwrap();
        assert_eq!(got.ratio, 1.0);
        let offsets: Vec<i64> = got.pieces.iter().map(|p| p.offset_ms).collect();
        assert_eq!(offsets, [2_000, 92_400], "{got:?}");
        assert_eq!(got.pieces[0].last + 1, cold.len(), "{got:?}");
        assert!(got.smallest_piece() >= MIN_PIECE_CUES, "{got:?}");
        assert!(got.min_margin() > 0.3, "{got:?}");
    }

    #[test]
    fn a_short_cold_open_is_too_few_cues_to_trust() {
        // Seven lines spread over a minute: too few for a piece of their own.
        let cold = dialogue(2_000, 60_000, 3);
        let body = dialogue(160_000, 1_400_000, 9);
        let reference: Vec<_> = cold.iter().chain(&body).copied().collect();
        let speech = Speech::from_cues(&reference, 1_500_000);
        let mut track = shifted(&cold, -2_000);
        track.extend(shifted(&body, -92_400));
        let got = place(&speech, &track).unwrap();
        assert!(got.smallest_piece() < MIN_PIECE_CUES, "{got:?}");
        assert_eq!(got.offset_of(track.len() - 1), Some(92_400), "{got:?}");
    }

    #[test]
    fn a_track_off_by_one_shift_is_one_piece() {
        let (cold, body) = video();
        let reference: Vec<_> = cold.iter().chain(&body).copied().collect();
        let speech = Speech::from_cues(&reference, 1_500_000);
        let got = place(&speech, &shifted(&reference, 45_000)).unwrap();
        assert_eq!(got.pieces.len(), 1, "{got:?}");
        assert_eq!(got.pieces[0].offset_ms, -45_000);
        let fits = place(&speech, &reference).unwrap();
        assert_eq!(fits.pieces.len(), 1);
        assert_eq!(fits.pieces[0].offset_ms, 0);
    }

    #[test]
    fn a_track_at_another_speed_finds_its_ratio() {
        let reference = dialogue(5_000, 1_300_000, 11);
        let r = 25.0 / 23.976;
        let speech = Speech::from_cues(&reference, 1_400_000);
        let track: Vec<(i64, i64)> = reference
            .iter()
            .map(|&(a, b)| ((a as f64 / r) as i64, (b as f64 / r) as i64))
            .collect();
        let got = place(&speech, &track).unwrap();
        assert!((got.ratio - r).abs() < 1e-9, "{got:?}");
        assert!(
            got.pieces.iter().all(|p| p.offset_ms.abs() <= FRAME_MS),
            "{got:?}"
        );
    }

    #[test]
    fn an_unrelated_track_has_no_clear_margin() {
        let speech = Speech::from_cues(&dialogue(5_000, 1_300_000, 21), 1_400_000);
        let other = dialogue(5_000, 1_300_000, 22);
        if let Some(got) = place(&speech, &other) {
            assert!(got.min_margin() < 0.2, "{got:?}");
        }
    }

    #[test]
    fn silence_or_no_cues_places_nothing() {
        let quiet = Speech::from_frames(vec![false; 10_000]);
        assert!(place(&quiet, &dialogue(0, 900_000, 1)).is_none());
        let speech = Speech::from_cues(&dialogue(0, 900_000, 1), 1_000_000);
        assert!(place(&speech, &[]).is_none());
        assert!(place(&speech, &[(5_000, 6_000), (1_000, 2_000)]).is_none());
    }
}
