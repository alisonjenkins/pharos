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
//! at one offset and the cues after it at another. References are dense
//! (an in-sync track covers about 70% of a dialogue-heavy episode, an energy
//! speech map as much with music under it), so a few cues line up with
//! chance somewhere in ±5 min about as well as at their true offset; only
//! many cues together stand out. So the search works from the whole track
//! down:
//!
//! 1. **Ratio.** The whole track is scored at every offset within
//!    ±[`RANGE_MS`], at ratio 1 and each of [`RATIOS`]; a speed ratio is kept
//!    only when its best beats ratio 1's clearly.
//! 2. **Candidates.** The whole track's best [`GLOBAL_PEAKS`] offsets, and 0
//!    (the cues' own times, right for whatever part a cut did not move).
//! 3. **Pieces.** A Viterbi pass picks one candidate per cue, charging for
//!    each change [`SWITCH_SIGMAS`] standard deviations of a cue's score, so a
//!    change needs many cues of evidence. Each piece of at least
//!    [`MIN_PIECE_CUES`] is then searched on its own; a best offset that
//!    stands out ([`PROMINENT`]) and is not yet a candidate becomes one, and
//!    the pass runs again, up to [`ROUNDS`] times.
//! 4. **Refine and prune.** Each piece's offset is searched again frame by
//!    frame within ±[`REFINE_MS`] over its own cues. The candidate of the
//!    weakest piece that does not stand out is dropped and the pass runs
//!    again, unless it is the whole track's best, a strong piece's, or 0:
//!    cues that cannot be placed stay at their own times.
//!
//! Scores are in frames: the cue frames on the reference beyond chance, so a
//! long line counts for more than a short one. Every piece carries its lift
//! (score over its frames) at its offset and the best lift anywhere else in
//! ±[`RANGE_MS`] (at least [`PEAK_GAP_MS`] away), so the caller can ask how
//! far the placement stands out.

use super::coarse::{frame_of, Speech, FRAME_MS, RATIOS};

/// Offsets searched either way: a missing opening or recap is up to a few
/// minutes.
pub const RANGE_MS: i64 = 300_000;
/// A runner-up is at least this far from the offset it is compared with.
pub const PEAK_GAP_MS: i64 = 3_000;
/// Whole-track peaks taken as candidates.
pub const GLOBAL_PEAKS: usize = 3;
/// A piece's own best offset joins the candidates when its lift is at least
/// this many times its runner-up's.
pub const PROMINENT: f64 = 2.0;
/// Viterbi passes, each adding the pieces' own prominent offsets.
pub const ROUNDS: usize = 3;
/// Cost of changing offset between two cues, in standard deviations of one
/// cue's score at the best offset.
pub const SWITCH_SIGMAS: f64 = 11.0;
/// Each piece's offset is refined this far either way.
pub const REFINE_MS: i64 = 2_500;
/// A piece with fewer cues is too little evidence to move them: a few lines
/// can line up with chance (FR-025).
pub const MIN_PIECE_CUES: usize = 8;
/// A speed ratio must beat ratio 1's best lift by this factor.
pub const RATIO_BEATS: f64 = 1.2;
/// A cue start lands on a reference line start when they are within this
/// many frames (300 ms): the same line, timed by two people.
pub const ONSET_TOL_FRAMES: i64 = 3;
/// A short piece near the cues' own times is confirmed by its line starts
/// when at least this share of its cues start on a reference line start...
pub const ONSET_SHARE: f64 = 0.4;
/// ...and that is at least this many times as many as at its own times
/// (at least one).
pub const ONSET_BEATS_ZERO: usize = 3;

/// One run of consecutive cues sharing an offset:
/// `video_ms = sub_ms * ratio + offset_ms`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Piece {
    /// Index of the piece's first cue, in the order given.
    pub first: usize,
    /// Index of its last cue, inclusive.
    pub last: usize,
    pub offset_ms: i64,
    /// Share of the piece's cue frames on the reference beyond chance.
    pub lift: f64,
    /// The best lift of the same cues at any offset at least
    /// [`PEAK_GAP_MS`] away within ±[`RANGE_MS`].
    pub runner_up: f64,
    /// Cue starts on a reference line start at the piece's offset and at 0.
    pub onset: Onset,
}

/// How many of a piece's cue starts land on a start of a run of reference
/// lines (within [`ONSET_TOL_FRAMES`]), at its offset and at 0. Coverage
/// cannot tell a shift of a second or two from none in dense dialogue; line
/// starts can (spec 040 FR-035).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Onset {
    pub hits: usize,
    pub at_zero: usize,
}

impl Piece {
    /// Whether line starts alone show the piece at its offset and not at its
    /// own times: enough cues, a large share of them landing on line starts,
    /// and far more than at 0 (FR-035).
    pub fn onset_confirmed(&self) -> bool {
        self.cues() >= MIN_PIECE_CUES
            && self.offset_ms != 0
            && self.onset.hits as f64 >= ONSET_SHARE * self.cues() as f64
            && self.onset.hits >= ONSET_BEATS_ZERO * self.onset.at_zero.max(1)
    }

    /// How many times its runner-up the piece's lift is; large when the
    /// runner-up is at or below chance.
    pub fn prominence(&self) -> f64 {
        if self.lift <= 0.0 {
            0.0
        } else {
            self.lift / self.runner_up.max(self.lift / 100.0)
        }
    }

    pub fn cues(&self) -> usize {
        self.last + 1 - self.first
    }
}

/// Where a whole track sits.
#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
    pub ratio: f64,
    pub pieces: Vec<Piece>,
    /// The whole track at its best single offset: its lift and the best lift
    /// anywhere else in ±[`RANGE_MS`]. A track that is not of this video
    /// lines up about as well everywhere, so this is what tells it apart.
    pub whole: Piece,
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
        self.pieces.iter().map(Piece::cues).min().unwrap_or(0)
    }

    /// How far the whole track's best offset stands out.
    pub fn prominence(&self) -> f64 {
        self.whole.prominence()
    }

    /// The least prominent piece's prominence.
    pub fn min_prominence(&self) -> f64 {
        self.pieces
            .iter()
            .map(Piece::prominence)
            .fold(f64::INFINITY, f64::min)
    }
}

/// Prefix sums over the reference, for O(1) overlap per cue.
struct Reference {
    prefix: Vec<u32>,
    /// Prefix sums of the frames that begin a run of reference frames.
    starts: Vec<u32>,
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
        let mut starts = Vec::with_capacity(on.len() + 1);
        starts.push(0u32);
        for (i, &b) in on.iter().enumerate() {
            let begins = b && (i == 0 || !on[i - 1]);
            starts.push(starts[i] + u32::from(begins));
        }
        let len = i64::try_from(on.len()).ok()?;
        let p = f64::from(prefix[on.len()]) / on.len() as f64;
        Some(Self {
            prefix,
            starts,
            len,
            p,
        })
    }

    fn at(&self, f: i64) -> i64 {
        i64::from(self.prefix[usize::try_from(f.clamp(0, self.len)).unwrap_or(0)])
    }

    /// Whether a reference run starts within [`ONSET_TOL_FRAMES`] of `frame`.
    fn starts_near(&self, frame: i64) -> bool {
        let at = |f: i64| self.starts[usize::try_from(f.clamp(0, self.len)).unwrap_or(0)];
        let (lo, hi) = (frame - ONSET_TOL_FRAMES, frame + ONSET_TOL_FRAMES + 1);
        at(hi) > at(lo)
    }

    /// How many of `cues` start on a reference run start at `offset` frames.
    fn onsets(&self, cues: &[(i64, i64)], offset: i64) -> usize {
        cues.iter()
            .filter(|&&(a, _)| self.starts_near(a + offset))
            .count()
    }

    /// One cue's frames `[a, b)` at `offset` frames: frames on the reference
    /// beyond chance. Frames pushed past either end of the video count 0.
    fn score(&self, (a, b): (i64, i64), offset: i64) -> f64 {
        let (s, e) = (a + offset, b + offset);
        let hits = self.at(e) - self.at(s);
        let inside = e.clamp(0, self.len) - s.clamp(0, self.len);
        hits as f64 - inside as f64 * self.p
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

/// Lift of `cues` at every offset in `-range..=range` frames, index
/// `o + range`.
fn scan(reference: &Reference, cues: &[(i64, i64)], range: i64) -> Vec<f64> {
    let total: i64 = cues.iter().map(|(a, b)| b - a).sum();
    if total == 0 {
        return Vec::new();
    }
    (-range..=range)
        .map(|o| cues.iter().map(|&c| reference.score(c, o)).sum::<f64>() / total as f64)
        .collect()
}

/// The best offset of a scan and its lift, ties to the smaller shift.
fn best(lifts: &[f64], range: i64) -> Option<(i64, f64)> {
    lifts
        .iter()
        .enumerate()
        .map(|(i, &l)| (i64::try_from(i).unwrap_or(0) - range, l))
        .max_by(|x, y| x.1.total_cmp(&y.1).then(y.0.abs().cmp(&x.0.abs())))
}

/// The best lift at least [`PEAK_GAP_MS`] from `at`.
fn runner_up(lifts: &[f64], range: i64, at: i64) -> f64 {
    let gap = PEAK_GAP_MS / FRAME_MS;
    lifts
        .iter()
        .enumerate()
        .filter(|(i, _)| (i64::try_from(*i).unwrap_or(0) - range - at).abs() >= gap)
        .map(|(_, &l)| l)
        .fold(f64::NEG_INFINITY, f64::max)
}

/// The `k` best offsets of a scan, at least [`PEAK_GAP_MS`] apart, above
/// chance.
fn peaks(lifts: &[f64], range: i64, k: usize) -> Vec<i64> {
    let mut order: Vec<(i64, f64)> = lifts
        .iter()
        .enumerate()
        .map(|(i, &l)| (i64::try_from(i).unwrap_or(0) - range, l))
        .filter(|(_, l)| *l > 0.0)
        .collect();
    order.sort_by(|x, y| y.1.total_cmp(&x.1).then(x.0.abs().cmp(&y.0.abs())));
    let gap = PEAK_GAP_MS / FRAME_MS;
    let mut out: Vec<i64> = Vec::new();
    for (o, _) in order {
        if out.len() == k {
            break;
        }
        if out.iter().all(|&q| (q - o).abs() >= gap) {
            out.push(o);
        }
    }
    out
}

/// One candidate index per cue, by Viterbi, `switch` per change.
fn assign(reference: &Reference, cues: &[(i64, i64)], cands: &[i64], switch: f64) -> Vec<usize> {
    let k = cands.len();
    let mut score: Vec<f64> = cands.iter().map(|&o| reference.score(cues[0], o)).collect();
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
            let (stay, moved) = (score[j], best_score - switch);
            let (prev, base) = if stay >= moved {
                (j, stay)
            } else {
                (best_prev, moved)
            };
            next.push(base + reference.score(cue, o));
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

/// Runs of equal values in `path`, as `(first, last, value)`.
fn runs(path: &[usize]) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    let mut first = 0;
    for i in 1..=path.len() {
        if i == path.len() || path[i] != path[first] {
            out.push((first, i - 1, path[first]));
            first = i;
        }
    }
    out
}

/// Standard deviation of each cue's score at `offset`.
fn spread(reference: &Reference, cues: &[(i64, i64)], offset: i64) -> f64 {
    let n = cues.len() as f64;
    let scores: Vec<f64> = cues.iter().map(|&c| reference.score(c, offset)).collect();
    let mean = scores.iter().sum::<f64>() / n;
    (scores.iter().map(|s| (s - mean).powi(2)).sum::<f64>() / n).sqrt()
}

/// The pieces of `path`, each refined within ±[`REFINE_MS`] of its
/// candidate, neighbours at the same offset joined, each with the index of
/// the candidate it came from. A piece's runner-up is its own cues' best
/// lift anywhere else in ±[`RANGE_MS`]: a piece must stand out on its own,
/// not only beat the other candidates (against speech, a run of 64 cues
/// beat the candidates 2.85 times at a chance offset on the calibration
/// episode).
fn refined(
    reference: &Reference,
    fr: &[(i64, i64)],
    cands: &[i64],
    path: &[usize],
    range: i64,
) -> Vec<(Piece, usize)> {
    let refine = REFINE_MS / FRAME_MS;
    let lift_at = |lifts: &[f64], o: i64| {
        lifts
            .get(usize::try_from(o + range).unwrap_or(usize::MAX))
            .copied()
            .unwrap_or(f64::NEG_INFINITY)
    };
    let mut spans: Vec<(usize, usize, i64, usize)> = Vec::new();
    for (first, last, c) in runs(path) {
        let own = scan(reference, &fr[first..=last], range);
        let near = |i: usize| (i64::try_from(i).unwrap_or(0) - range - cands[c]).abs() <= refine;
        let Some((o, _)) = own
            .iter()
            .enumerate()
            .filter(|(i, _)| near(*i))
            .map(|(i, &l)| (i64::try_from(i).unwrap_or(0) - range, l))
            .max_by(|x, y| x.1.total_cmp(&y.1).then(y.0.abs().cmp(&x.0.abs())))
        else {
            continue;
        };
        match spans.last_mut() {
            Some(prev) if prev.2 == o => prev.1 = last,
            _ => spans.push((first, last, o, c)),
        }
    }
    spans
        .into_iter()
        .map(|(first, last, o, c)| {
            let own = scan(reference, &fr[first..=last], range);
            let piece = Piece {
                first,
                last,
                offset_ms: o * FRAME_MS,
                lift: lift_at(&own, o),
                runner_up: runner_up(&own, range, o),
                onset: Onset {
                    hits: reference.onsets(&fr[first..=last], o),
                    at_zero: reference.onsets(&fr[first..=last], 0),
                },
            };
            (piece, c)
        })
        .collect()
}

/// FR-023/FR-024: where `cues` sit against `reference`, piece by piece.
/// `cues` are `(start_ms, end_ms)` in start order. `None` when nothing lines
/// up better than chance.
pub fn place(reference: &Speech, cues: &[(i64, i64)]) -> Option<Placement> {
    let reference = Reference::new(reference)?;
    if cues.is_empty() || cues.windows(2).any(|w| w[1].0 < w[0].0) {
        return None;
    }
    let range = RANGE_MS / FRAME_MS;
    // Step 1: the ratio, from the whole track.
    let at_ratio = |r: f64| {
        let fr = frames(cues, r);
        let lifts = scan(&reference, &fr, range);
        best(&lifts, range).map(|b| (r, fr, lifts, b))
    };
    let mut chosen = at_ratio(1.0)?;
    for r in RATIOS {
        if let Some(other) = at_ratio(r) {
            if other.3 .1 > chosen.3 .1.max(0.0) * RATIO_BEATS && other.3 .1 > 0.0 {
                chosen = other;
            }
        }
    }
    let (ratio, fr, lifts, (top, top_lift)) = chosen;
    if top_lift <= 0.0 {
        return None;
    }
    // Step 2: the whole track's peaks, and the cues' own times.
    let mut cands = peaks(&lifts, range, GLOBAL_PEAKS);
    if !cands.contains(&0) {
        cands.push(0);
    }
    let switch = SWITCH_SIGMAS * spread(&reference, &fr, top).max(1.0);
    let refine = REFINE_MS / FRAME_MS;
    // Step 3: pieces, adding each long piece's own prominent offset.
    let mut path = assign(&reference, &fr, &cands, switch);
    for _ in 0..ROUNDS {
        let mut added = false;
        for (first, last, _) in runs(&path) {
            if last + 1 - first < MIN_PIECE_CUES {
                continue;
            }
            let own = scan(&reference, &fr[first..=last], range);
            let Some((o, lift)) = best(&own, range) else {
                continue;
            };
            let prominent = lift > 0.0 && lift >= PROMINENT * runner_up(&own, range, o).max(0.0);
            if prominent && cands.iter().all(|&c| (c - o).abs() > refine) {
                cands.push(o);
                added = true;
            }
        }
        if !added {
            break;
        }
        path = assign(&reference, &fr, &cands, switch);
    }
    // Step 4: refine each piece, then drop the candidate of the weakest
    // piece that does not stand out and run again: against a weak reference
    // (the speech map) a run of a few dozen cues can beat the true offset by
    // chance, and its piece would sink a placement that is right elsewhere.
    let mut pieces = refined(&reference, &fr, &cands, &path, range);
    for _ in 0..cands.len() {
        let strong = |p: &Piece| p.cues() >= MIN_PIECE_CUES && p.prominence() >= PROMINENT;
        // The whole track's best stays, and so does a candidate another
        // piece stands on, and the cues' own times: cues that cannot be
        // placed are better left where they are than moved with a cut they
        // may be on the other side of.
        let prunable =
            |c: usize| c != 0 && cands[c] != 0 && !pieces.iter().any(|(p, k)| *k == c && strong(p));
        let mut weak: Vec<&(Piece, usize)> = pieces
            .iter()
            .filter(|(p, c)| !strong(p) && prunable(*c))
            .collect();
        weak.sort_by(|a, b| a.0.prominence().total_cmp(&b.0.prominence()));
        let Some(&&(_, drop)) = weak.first() else {
            break;
        };
        cands.remove(drop);
        path = assign(&reference, &fr, &cands, switch);
        pieces = refined(&reference, &fr, &cands, &path, range);
    }
    let pieces = pieces.into_iter().map(|(p, _)| p).collect();
    let whole = Piece {
        first: 0,
        last: cues.len() - 1,
        offset_ms: top * FRAME_MS,
        lift: top_lift,
        runner_up: runner_up(&lifts, range, top),
        onset: Onset {
            hits: reference.onsets(&fr, top),
            at_zero: reference.onsets(&fr, 0),
        },
    };
    Some(Placement {
        ratio,
        pieces,
        whole,
    })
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

    fn shifted(cues: &[(i64, i64)], by: i64) -> Cues {
        cues.iter().map(|&(a, b)| (a + by, b + by)).collect()
    }

    /// The same lines as another translation times them: each start and end
    /// moved up to ±300 ms, and about a third of neighbouring pairs merged.
    fn translated(cues: &[(i64, i64)], mut seed: u64) -> Cues {
        let mut out: Cues = Vec::new();
        let mut merge = false;
        for &(a, b) in cues {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let j = |s: u64| i64::try_from(s % 601).unwrap() - 300;
            let (a, b) = (a + j(seed >> 20), b + j(seed >> 40));
            match out.last_mut() {
                Some(last) if merge => last.1 = b.max(last.1),
                _ => out.push((a, b.max(a + 100))),
            }
            merge = !merge && (seed >> 60).is_multiple_of(3);
        }
        out.sort_unstable();
        out
    }

    /// The video's own timing: a busy cold open (about 15 lines in a
    /// minute), a 90 s opening song with no spoken lines, then the episode
    /// with lines about 70% of the time, as on the calibration episode.
    fn video() -> (Cues, Cues) {
        let cold = lines(2_000, 62_000, 3, 1);
        assert!((12..=20).contains(&cold.len()), "{}", cold.len());
        (cold, lines(160_000, 1_400_000, 9, 1))
    }

    /// The video's timing as an in-sync track of another language shows it.
    fn reference(lines: &[&Cues]) -> Speech {
        let all: Cues = lines.iter().flat_map(|c| c.iter().copied()).collect();
        Speech::from_cues(&translated(&all, 77), 1_500_000)
    }

    #[test]
    fn a_track_timed_without_the_opening_is_placed_in_two_pieces() {
        let (cold, body) = video();
        let speech = reference(&[&cold, &body]);
        // Timed for a cut with no opening: the cold open 2 s early, the
        // episode 92.4 s early.
        let mut track = shifted(&cold, -2_000);
        track.extend(shifted(&body, -92_400));
        let got = place(&speech, &track).unwrap();
        assert_eq!(got.ratio, 1.0);
        assert_eq!(got.pieces.len(), 2, "{got:?}");
        assert!(
            (got.pieces[0].offset_ms - 2_000).abs() <= FRAME_MS,
            "{got:?}"
        );
        assert!(
            (got.pieces[1].offset_ms - 92_400).abs() <= FRAME_MS,
            "{got:?}"
        );
        assert_eq!(got.pieces[0].last + 1, cold.len(), "{got:?}");
        assert!(got.smallest_piece() >= MIN_PIECE_CUES, "{got:?}");
        // The cold open is short and lands within a few seconds of its own
        // times, so it need not stand out against its own scan; the verdict
        // keeps such a piece where it is. The episode must stand out.
        assert!(got.pieces[1].prominence() >= 2.0, "{got:?}");
        assert!(got.prominence() >= 2.0, "{got:?}");
    }

    #[test]
    fn line_starts_confirm_a_cold_open_that_coverage_cannot_place() {
        // Dense dialogue under the cold open: shifting it by 2 s changes how
        // much of it is covered only a little, but line starts land on line
        // starts only at the true offset (FR-035).
        let (cold, body) = video();
        let speech = reference(&[&cold, &body]);
        let mut track = shifted(&cold, -2_000);
        track.extend(shifted(&body, -92_400));
        let got = place(&speech, &track).unwrap();
        let open = &got.pieces[0];
        assert!((open.offset_ms - 2_000).abs() <= FRAME_MS, "{got:?}");
        assert!(open.onset_confirmed(), "{got:?}");
        assert!(
            open.onset.hits >= ONSET_BEATS_ZERO * open.onset.at_zero.max(1),
            "{got:?}"
        );
        // Cues left at their own times are not "confirmed" at 0, and a
        // track that is not of this video confirms nothing.
        let fits = place(&speech, &shifted(&cold, 0)).unwrap();
        assert!(fits.pieces.iter().all(|p| !p.onset_confirmed()), "{fits:?}");
        let other = reference(&[
            &lines(2_000, 62_000, 31, 1),
            &lines(160_000, 1_400_000, 32, 1),
        ]);
        if let Some(got) = place(&other, &track) {
            assert!(got.pieces.iter().all(|p| !p.onset_confirmed()), "{got:?}");
        }
    }

    #[test]
    fn a_short_cold_open_is_not_moved_with_the_episode() {
        // Seven lines spread over a minute: too few to stand out on their own.
        let cold = dialogue(2_000, 60_000, 3);
        let body = lines(160_000, 1_400_000, 9, 1);
        let speech = reference(&[&cold, &body]);
        let mut track = shifted(&cold, -2_000);
        track.extend(shifted(&body, -92_400));
        let got = place(&speech, &track).unwrap();
        let last = got.offset_of(track.len() - 1).unwrap();
        assert!((last - 92_400).abs() <= FRAME_MS, "{got:?}");
        // Either a piece of their own, too short to trust, or near their
        // own times; never 90 s into the opening.
        for i in 0..cold.len() {
            let own = got
                .pieces
                .iter()
                .find(|p| p.first <= i && i <= p.last)
                .unwrap();
            assert!(
                own.offset_ms.abs() <= 5_000 || own.cues() < MIN_PIECE_CUES,
                "cold-open cue {i}: {got:?}"
            );
        }
    }

    #[test]
    fn a_track_off_by_one_shift_is_one_piece() {
        let (cold, body) = video();
        let speech = reference(&[&cold, &body]);
        let all: Cues = cold.iter().chain(&body).copied().collect();
        let got = place(&speech, &shifted(&all, 45_000)).unwrap();
        assert_eq!(got.pieces.len(), 1, "{got:?}");
        assert!(
            (got.pieces[0].offset_ms + 45_000).abs() <= FRAME_MS,
            "{got:?}"
        );
        assert!(got.min_prominence() >= 2.0, "{got:?}");
        let fits = place(&speech, &all).unwrap();
        assert_eq!(fits.pieces.len(), 1, "{fits:?}");
        assert!(fits.pieces[0].offset_ms.abs() <= FRAME_MS, "{fits:?}");
    }

    #[test]
    fn a_track_at_another_speed_finds_its_ratio() {
        let body = lines(5_000, 1_300_000, 11, 1);
        let r = 25.0 / 23.976;
        let speech = reference(&[&body]);
        let track: Cues = body
            .iter()
            .map(|&(a, b)| ((a as f64 / r) as i64, (b as f64 / r) as i64))
            .collect();
        let got = place(&speech, &track).unwrap();
        assert!((got.ratio - r).abs() < 1e-9, "{got:?}");
        assert!(
            got.pieces.iter().all(|p| p.offset_ms.abs() <= 2 * FRAME_MS),
            "{got:?}"
        );
    }

    #[test]
    fn another_episodes_track_does_not_stand_out() {
        let speech = reference(&[&lines(5_000, 1_400_000, 21, 1)]);
        let other = lines(5_000, 1_400_000, 22, 1);
        if let Some(got) = place(&speech, &other) {
            assert!(got.prominence() < 2.0, "{got:?}");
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
