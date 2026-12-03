# ADR-0163: Subtitle timing is checked without the language, piece by piece

- **Status:** Accepted
- **Date:** 2026-12-02T18:30:00Z
- **Deciders:** Alison Jenkins (chose 2026-12-02T18:42:10Z to serve corrections automatically when an in-sync track agrees)

## Context

ADR-0122 checks a subtitle track with the lyric aligner, which hears words.
So it checks only a track whose language matches the audio, and corrects only
by one offset and speed ratio. Most subtitles watched on anime are
translations, so the gate stops them before any check.

A live episode showed the cost (2026-12-02). An English track on Japanese
audio had been timed for a cut of the video without the 90 s opening song. It
was 2 s off before the opening and 92.4 s off after it. The check stopped
at the language gate. One offset could not have fixed the track anyway.

The check's coarse search (FR-009) already compares only *when* lines are on
screen with when speech is heard, so it does not depend on language. Many
releases also carry an embedded text track muxed with the video. Its cue
pattern is the video's own timing and a far sharper reference than an energy
speech detector, which also marks music as speech.

## Decision

We will check the timing of a track the language gate stops, or one with too
few probes, without the aligner (spec 040 FR-023 to FR-028):

- **Reference.** The track's cues are placed against an embedded text track of
  the same file (the one with the most cues, at least 50), or else the speech
  map of the audio.
- **Pieces.** `pharos_subs::check::piecewise` gives each run of consecutive
  cues its own offset, working from the whole track down. References are
  dense, so a handful of cues lines up with chance somewhere as well as at
  their true offset; only many cues together stand out.
  - The candidates are the whole track's best offsets within ±300 s, and 0.
  - A Viterbi pass picks one per cue, with a cost for each change.
  - A long piece's own prominent best offset joins the candidates, and the
    pass runs again.
  - Each piece's offset is refined to 100 ms.
  One ratio holds for the whole track.
- **Verdict.** A piece's prominence is its lift over the best offset at
  least 3 s away in its own ±300 s scan. A track is `retimed` only when:
  - its whole-track best stands out at least twice the best elsewhere, or
    it splits into two or more pieces that each stand out at least twice;
  - every judged piece has at least 8 cues and stands out at least twice;
  - the pieces stay in order.
  A weak piece within 2.5 s of the cues' own times is kept there (offset 0)
  and not judged, at ratio 1 only, since at another ratio offset 0 still
  moves it. A track is `fits` instead of `retimed` when, beyond the
  whole-track test above, it is placed as a single piece in total (kept
  pieces count) at ratio 1, less than 500 ms from its own times, and that
  piece has at least 8 cues and stands out at least twice in its own scan. A
  weak single piece there is kept, nothing is judged, and the track is
  `unknown` (`weak_pieces`). Otherwise it is `unknown`, and the reason gives the numbers. A first
  version scored per window and per cue. On the real episode it placed every
  track, the in-sync ones included, in many wrong pieces, and another
  episode's track looked as confident as the right one. The whole-track
  prominence is what separates them: 3.5 to 7 times for the right track,
  1.07 for the wrong one.
- **Storage.** The pieces go in the check row as `pieces_json`
  (migration 0083; no API schema change).
- **Serving.** A retimed track is served corrected, cue by cue, and media files
  are never written. Only the served text's timing lines are rewritten, and
  only while the row is current for the files on disk.
  - Corrections against a reference track serve by default
    (`[subtitle_check].apply_reference = true`), because the reference is the
    video's own timing.
  - Corrections against speech, or from the aligner, stay behind `apply`
    (default `false`) until calibrated, as ADR-0122 set.

## Consequences

- The check and its storage land first; serving (FR-027) lands in a
  following change. Until then, timing-only results are logged and stored
  only.

- Translated tracks get the same automatic correction as same-language ones.
  So do tracks timed for another cut: a missing opening, a recap, or a different
  cold open.
- The timing-only check costs no aligner or GPU time: one decode of the audio
  at 8 kHz, or none when a reference track exists, plus a correlation over
  ±300 s.
- A reference track that is itself out of sync would move a right track. We
  accept this, and the owner chose automatic serving on that basis: an
  embedded track is taken as the video's timing because it was muxed with it,
  and the margin and minimum piece size refuse an ambiguous placement. The
  reference is not itself checked against the audio, which would cost the
  audio decode the reference saves; that check can be added if a release with
  a mistimed embedded track turns up. A wrong reference shows up in the log
  line, which names the reference and every piece, and in the stored reason.
- A short piece is not trusted: fewer than 8 lines, such as a sparse cold open.
  Within 2.5 s of its own times (at ratio 1) it is left there and the rest of
  the track is judged; anywhere else the track is `unknown` rather than
  corrected, and stays as it was.
- Serving now depends on a stored correction that can go stale. The row's
  signature fields (FR-015) re-check a track when either file changes.

## Alternatives considered

- **Raise ffsubsync's limit, or run ffsubsync.** It is a Python tool that fits
  one offset only. It could not fix a track with a missing opening.
- **Align translations through a translation model.** That needs a model and
  GPU time per track to answer a question the timing pattern already answers.
- **Write corrected sidecars into the library.** This was rejected in ADR-0122:
  media stays as the user put it. A hand fix beside one episode was the
  exception Alison asked for on 2026-12-02.
- **Keep translated tracks behind `apply`.** That waits for a calibration set
  that does not exist for translations, while the reference-track case has the
  video's own timing to stand on.

## References

- spec 040 FR-023 to FR-028; ADR-0122
- `crates/pharos-subs/src/check/piecewise.rs`
