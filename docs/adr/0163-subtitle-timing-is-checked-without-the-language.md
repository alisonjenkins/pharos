# ADR-0163: Subtitle timing is checked without the language, piece by piece

- **Status:** Proposed
- **Date:** 2026-12-02T18:30:00Z
- **Deciders:** Alison Jenkins (pending her OK on `apply_reference` defaulting on)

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
  cues its own offset:
  - 120 s and 30 s windows of cues each vote for an offset within ±300 s;
  - a Viterbi pass picks one per cue, charging for each change;
  - each piece's offset is refined to 100 ms.
  One ratio holds for the whole track.
- **Verdict.** A track is `retimed` only when every piece has at least 8 cues
  and beats its runner-up by a margin: 0.3 against a reference track, 0.15
  against speech. Otherwise it is `unknown`, and the reason gives the numbers.
- **Storage.** The pieces go in the check row as `pieces_json`, schema 50
  (migration 0083).
- **Serving.** A retimed track is served corrected, cue by cue, and media files
  are never written.
  - Corrections against a reference track serve by default
    (`[subtitle_check].apply_reference = true`), because the reference is the
    video's own timing.
  - Corrections against speech, or from the aligner, stay behind `apply`
    (default `false`) until calibrated, as ADR-0122 set.

## Consequences

- Translated tracks get the same automatic correction as same-language ones.
  So do tracks timed for another cut: a missing opening, a recap, or a different
  cold open.
- The timing-only check costs no aligner or GPU time: one decode of the audio
  at 8 kHz, or none when a reference track exists, plus a correlation over
  ±300 s.
- A reference track that is itself out of sync would move a right track. We
  accept this. Embedded tracks are muxed with the video, and the margin and
  minimum piece size refuse an ambiguous placement. A wrong reference shows up
  in the log line, which names the reference and every piece.
- A short piece is not trusted: fewer than 8 lines, such as a sparse cold open.
  The track is then `unknown` rather than corrected, and stays as it was.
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
