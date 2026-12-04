# Feature specification: Find damage in the sound of music and audiobooks (050)

**Created**: 2026-12-04T15:10:00Z
**Status**: Built (PR pending)
**Scope**: The server's background integrity sweep and the admin Damaged files list. Songs and audiobooks (`MediaKind::Audio`).
**Ids**: B1552, V1556–V1558, ADR-0164.

---

## Problem statement

The library integrity sweep (`integrity_backfill`) already reads every song,
audiobook and book end to end. Books are walked entry by entry or page by page
(`pharos_scanner::book::integrity`), so a corrupt EPUB, CBZ or PDF is already
found. Songs and audiobooks are only **demuxed**, and the on-demand deep check
only **decodes**. Both ask "does this file decode?".

A rip from a scratched CD answers yes. The disc read went wrong before the
encoder ever saw the sound: the ripper wrote dropouts and
clicks into the samples, and the encoder made a perfectly valid file of them.
On the reported song (an MP3 from a scratched disc, ripped without
verification), the demux, a full decode and a decode at warning level all
report nothing, and the sweep recorded it clean. The damage is audible, about
44 s in.

So the library has no way to find its damaged music, and an owner finds out
only by listening.

## User stories

1. As the library's owner, I open Damaged files and see songs and audiobooks
   whose sound is damaged, each with where the damage starts and what it is
   ("sound cuts out for 151 ms at 0:43", "click at 0:47", "heard 2 gaps, 1 click"), beside the damaged
   videos and books already listed.
2. As the owner, I replace a damaged song with a good rip and it leaves the list
   by itself once it has been checked again; or I press Re-check to have it read
   at once.
3. As the owner, I trust the list: a clean recording with sharp drums, hard
   clipping, quiet passages, gaps between tracks or a spoken book with pauses is
   not listed as damaged.
4. As a listener, I never notice the check: it does not compete with playback
   and the server's memory does not grow while it runs.

## Requirements

- **FR-001**: Every local song and audiobook is decoded end to end once by a
  background sound check, and the sound is examined for damage. A video or a
  book is not sound-checked (videos are left to the on-demand deep check; books
  have their own reader).
- **FR-002**: The check finds two shapes of damage, each tied to a position
  in the file:
  - **gap**: the sound drops out (below -60 dB) for 20 ms to 2 s, while the
    100 ms either side is loud (above -20 dB) and the sound right at both edges
    has not died away (above -28 dB over 10 ms);
  - **click**: a single sharp step far above everything else in a short block
    of sound (over 4 000 times the block's median step, over 3 times its 16th
    largest, not at a clipped sample, not in a block that is partly silence).
  A click at a gap's edge is part of that gap.
- **FR-003**: Music that merely sounds sharp is not damage. Thresholds are set
  so that a corpus of clean synthetic and real recordings (drums, clipped
  masters, fades, silence between tracks, speech with pauses) has no finding,
  and the reported song has its damaged places found. A clipped sample is
  not counted as a click.
- **FR-004**: A file with at least one finding is listed as damaged in the admin
  Damaged files list with verdict `damaged_sound`, its first finding's position
  and words for it, and the count of findings by shape. At most 50 findings are
  kept per file, merged into ranges like a video's damage ranges.
- **FR-005**: A verdict is remembered against the file's `(mtime, size)` and the
  check's own version. A file is decoded again only when it changes, when the
  check's version is raised, or when an admin asks (Re-check). The container
  sweep's memo and its version are not touched, so adding the check does not
  re-read the videos.
- **FR-006**: The check is light: one file at a time, behind the background
  I/O gate so it stands down while anyone is playing (V34), decoding on one
  thread at the lowest CPU priority, examining the sound in fixed small windows
  so memory does not grow with the file's length, and a capped number of files
  per pass so a first pass over a large library banks its progress.
- **FR-007**: A file the decoder cannot open, a decode that fails part way, or
  a check that runs over two hours is recorded as `error` with the decoder's
  words and is not listed as damaged sound (that is the container sweep's job);
  it is checked again only when the file changes. A check that cannot start
  (no ffmpeg) is not recorded and is tried again next pass. A file still holding a damaged
  container verdict is not sound-checked until that verdict clears.
- **FR-008**: Signals: `pharos_sound_check_total{outcome}` (clean, damaged,
  error, failed), `pharos_sound_check_findings_total{shape}` (gap, click),
  `pharos_sound_check_seconds`, and `pharos_media_integrity_total` gains the
  verdict `damaged_sound`. A damaged answer logs the item id, path, counts,
  first position, shape and the measured values that crossed the thresholds;
  a clean answer logs how much was decoded; an error logs ffmpeg's words.
- **FR-009**: A viewer who opens a song with damaged sound is told so in
  words that say it plays through ("The sound in this file is damaged at
  0:43: you may hear it cut out or click"), not that playback may stop. It
  gets no "Damaged" badge, which is for files that break playback.

## Success criteria

- **SC-001**: The reported song is listed as damaged sound, with its first
  finding within 1 s of where the damage is heard. (Met on the deployment's
  library: both gaps and the click found; 244 other files clean.)
- **SC-002**: No finding on the clean corpus in the tests (FR-003).
- **SC-003**: A first pass leaves playback unaffected: no rise in
  `http_client_aborted_total` or player stalls while it runs, and the server's
  resident memory does not grow by more than a few MiB.
- **SC-004**: After a check-version bump only songs and audiobooks are read
  again; no video or book is.

## Edge cases

- Mono and multichannel files: decoded to two channels and examined per channel.
- Very short files (under 1 s) and files that are mostly silence: no finding
  unless a shape's audible-context rule holds.
- Hidden track gaps and long silences inside a track: longer than 2 s, so not
  a dropout.
- Audiobook chapters with pauses: silence between speech is not a dropout
  unless loud speech is cut off with no decay for 20 ms to 2 s. Three whole
  audiobooks were checked clean.
- A remote-origin item has no local file and is not in scope.
- An admin re-check of a damaged-sound file runs both the container check and
  the sound check.

## Out of scope

- Repairing a damaged file, or comparing a rip against online checksum
  databases (those need a lossless rip and the disc's table of contents).
- Sound checks of videos' audio tracks.
- Showing the sound check's progress separately on the admin status line
  (a song counts as checked once its container verdict is in).

## Assumptions

- Decoding a song costs about a second of one core; a long audiobook a few
  minutes, at the lowest priority. Re-decoding happens only on change.
- The library's songs are mostly lossy rips; the thresholds work on decoded
  sound and do not depend on the codec.
