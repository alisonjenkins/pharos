# Feature specification: Find damage in the sound of music and audiobooks (050)

**Created**: 2026-12-04T15:10:00Z
**Status**: Draft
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
encoder ever saw the sound: the ripper wrote stuck or zeroed stretches and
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
   ("Sound stuck for 0.6 s at 0:43", "Click at 0:47"), beside the damaged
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
- **FR-002**: The check finds three shapes of damage, each tied to a position
  in the file:
  - **stuck**: a stretch of at least 20 ms in which the sound stops moving (the
    same value held, or a pattern so regular it carries no sound) while the
    sound around it on both sides is audible;
  - **dropout**: a stretch of at least 20 ms and at most 2 s of digital silence
    with audible sound within 150 ms on both sides;
  - **click**: a single sharp spike far above everything else in a short block
    of otherwise smooth sound.
- **FR-003**: Music that merely sounds sharp is not damage. Thresholds are set
  so that a corpus of clean synthetic and real recordings (drums, clipped
  masters, fades, silence between tracks, speech with pauses) has no finding,
  and the reported song has its two damaged places found. A clipped sample is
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
- **FR-007**: A file the decoder cannot open, or a decode that fails part way,
  is recorded as `error` with the decoder's words and is not listed as damaged
  sound (that is the container sweep's job). A file still holding a damaged
  container verdict is not sound-checked until that verdict clears.
- **FR-008**: Signals: `pharos_audio_check_total{verdict}` (clean,
  damaged_sound, error), `pharos_audio_check_findings_total{shape}` (stuck,
  dropout, click), `pharos_audio_check_seconds`. A damaged verdict logs the
  item id, path, first position, shape and the measured values that crossed the
  threshold; a clean verdict is counted, and a pass logs its totals.
- **FR-009**: The sweep's status (files in scope, checked, damaged) covers the
  sound check, so the admin page can say how far it has got.

## Success criteria

- **SC-001**: The reported song is listed as damaged sound, with its first
  finding within 1 s of where the damage is heard.
- **SC-002**: No finding on the clean corpus in the tests (FR-003).
- **SC-003**: A first pass leaves playback unaffected: no rise in
  `http_client_aborted_total` or player stalls while it runs, and the server's
  resident memory does not grow by more than a few MiB.
- **SC-004**: After a check-version bump only songs and audiobooks are read
  again; no video or book is.

## Edge cases

- Mono and multichannel files: examined per channel, downmixed to at most two.
- Very short files (under 1 s) and files that are mostly silence: no finding
  unless a shape's audible-context rule holds.
- Hidden track gaps and long silences inside a track: longer than 2 s, so not
  a dropout.
- Audiobook chapters with pauses: silence between speech is not a dropout
  unless it is digital zero in the middle of loud speech for 20 ms to 2 s.
  [Tuning: thresholds are checked against a spoken sample before release.]
- A remote-origin item has no local file and is not in scope.
- An admin re-check of a damaged-sound file runs both the container check and
  the sound check.

## Out of scope

- Repairing a damaged file, or comparing a rip against online checksum
  databases (those need a lossless rip and the disc's table of contents).
- Sound checks of videos' audio tracks.
- Telling listeners in the player that a song is damaged.

## Assumptions

- Decoding a song costs about a second of one core; a long audiobook a few
  minutes, at the lowest priority. Re-decoding happens only on change.
- The library's songs are mostly lossy rips; the thresholds work on decoded
  sound and do not depend on the codec.
