# ADR-0164: Songs and audiobooks are listened to once for damaged sound

- **Status:** Proposed
- **Date:** 2026-12-04T16:30:00Z
- **Deciders:** Alison Jenkins (asked for corrupt music, ebooks and audiobooks to be found, 2026-12-04)

## Context

The library integrity sweep reads every file once and remembers the verdict
against the file's `(mtime, size)`. Books are walked entry by entry or page by
page, so a corrupt EPUB, CBZ or PDF is found. Songs and audiobooks are only
demuxed, and the admin's deep check only decodes; both ask whether the file
is intact.

A rip from a scratched CD is intact. The disc read went wrong before the
encoder saw the sound, so the encoder wrote a valid file of damaged samples.
On the reported song (an MP3 ripped without verification) the demux, a full
decode and a decode at warning level reported nothing, while the sound cuts
out twice near 44 s and clicks at 47 s. Comparing against online rip
checksum databases needs a lossless rip and the disc's table of contents,
which a library of MP3s does not have.

Video deep checks are on demand only (Alison, 2026-11-09) because decoding a
film costs minutes of CPU. Decoding a song costs a fraction of a second: on
the deployment's desktop the check ran at about 1 500 times real time (a
65-minute audiobook in 2.4 s), so a library of songs is decoded in the time
one film takes.

## Decision

We will decode every local song and audiobook once, in the background, and
listen for damage in the sound (spec 050):

- **Where.** In the existing integrity sweep, after a clean container verdict,
  behind the same background-I/O permit and pass cap. The answer rides on the
  file's `IntegrityReport` as `sound: Option<SoundReport>`, so the one memo,
  damaged list, metric and admin page cover it; a damaged one is labelled
  `damaged_sound`, is listed with its first position, words and counts, and
  does not count as breaking playback (no "Damaged" badge: it plays through).
- **Versioning.** `SOUND_CHECK_VERSION` lives inside the sound report, not in
  the memo's `INTEGRITY_SCAN_VERSION`. An audio verdict without a sound check
  at the current version is listened to again without demuxing again; videos
  and books are never re-read for it.
- **How.** `ffmpeg` decodes the first audio stream on one thread at nice 19
  to two-channel float WAV on a pipe; a dedicated thread at nice 19 streams
  it through a fixed-memory analyser (`pharos_transcode::sound_check`).
- **What counts.** A *gap*: under -60 dB for 20 ms to 2 s, with the 100 ms
  either side above -20 dB and the 10 ms at both edges above -28 dB (sound
  cut out of loud sound, not sound that died away). A *click*: a second
  difference over 4 000 times its 23 ms block's median, over 3 times the
  block's 16th largest, over 0.05, not at a clipped sample, in a block that
  is not a quarter digital silence. A click at a gap's edge is that gap.
- **Failure.** A file ffmpeg will not decode, or one taking over two hours,
  is recorded as a sound check `error` (not damaged, not retried until the
  file changes); a spawn failure is not recorded and is retried.

## Consequences

- Damaged rips become visible without listening. On the deployment's library
  the reported song was found (both gaps and the click) and 244 other files
  (the rest of its disc, 230 random songs, three whole audiobooks) were clean.
- The first pass after deploy decodes the whole music and audiobook library,
  200 files per pass, standing down during playback. RAM does not grow with a
  file's length.
- The thresholds are a judgement tuned on one damaged file and a few hundred
  clean ones. A click buried in loud, busy music is not found; a production
  with hard digital stops in loud passages could be listed. Raising
  `SOUND_CHECK_VERSION` after a change re-checks only audio.
- `IntegrityReport` gains a field; it is sent by bincode between the server
  and its libav workers, which are always the same build.

## Alternatives considered

- **On-demand only, like the video deep check.** Nobody knows which of
  thousands of songs to ask about; the point is finding damage no one has
  heard yet, and the cost per song is small.
- **A separate memo for sound.** Duplicates the memo, the damaged list and
  the admin plumbing for one more field.
- **Bumping `INTEGRITY_SCAN_VERSION`.** Re-reads every video in the library.
- **AccurateRip / CUETools database lookups.** Need a lossless rip and the
  disc's table of contents, and send disc ids to a third party.
- **In-process libav decode through the worker pool.** Needs a new worker op
  and protocol messages; spawning ffmpeg is already crash-isolated, works
  with either backend, and its cost is the decode.

## References

- Spec 050 (`specs/050-audio-damage-check/`), B1552, V1556–V1558.
- `crates/pharos-transcode/src/sound_check.rs`, `crates/pharos-server/src/integrity_backfill.rs`.
- `crates/pharos-server/src/integrity_deep.rs` (the on-demand video deep check).
