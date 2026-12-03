# ADR-0162: The Kobo runtime plays a queued song on the open stream

- **Status:** Proposed
- **Date:** 2026-12-02T16:45:00Z
- **Deciders:** Alison (asked for gapless music on the Kobo as a follow-up), Claude

## Context

ADR 0161 made songs follow each other without a gap in the browser, TV and
phone players. On the Kobo, the app (`kobo/app`) plays through Cobalt's
runtime-owned audio player (`kobo-sdk` `AudioPlayer`, `kobo-hal` `audio`).
There a song stopped at its end and nothing started the next one (B1546).
Even with that fixed, each song is a fresh load: the runtime downloads the
whole file into memory, opens it, and reopens the Bluetooth stream with a
500 ms lead-in, while nothing plays.

Constraints: the reader has 512 MB of memory and holds a whole song in it
(no range streaming in the runtime); the app talks to the runtime only
through Cobalt's protocol; Cobalt is carried as `kobo/cobalt.patch` and the
runtime and the app ship together in Pharos's own signed Kobo updates;
installs on a Kobo need Alison's go-ahead.

## Decision

We will let the app queue one source behind the loaded one, and have the
runtime fetch it while the loaded one plays and switch to it on the same
open Bluetooth stream when the loaded one runs out.

- Protocol: `DeviceRequest::QueueAudio { source: Option<AudioSource> }`
  (`None` clears) and `DeviceRequest::ReadAudioQueue`, both answered with
  `DeviceResult::AudioQueue { advanced, queued }`. `advanced` counts the
  hand-overs so far. New tags, gated by `AUDIO_QUEUE_VERSION` (18).
- Runtime (`kobo-hal`): the queued source is fetched and opened on its own
  thread. When the loaded book's decoder has nothing left, a ready queued
  book replaces it in the same `Media` slot at the sink's rate and speed;
  the sink is not stopped, the state stays Playing, and `advanced` goes up.
  A queued book not ready in time is dropped and the loaded one finishes as
  before. A load or a stop clears the queue.
- SDK: `AudioPlayer::queue_next(source, metadata)` sends the queue once the
  player's own load is answered (a load clears the runtime's queue), polls
  `ReadAudioQueue` alongside its usual reads while something is queued, and
  on a moved count takes the queued metadata and reports it once through
  `take_advanced()`.
- App: each track that starts queues the album's next loaded track. A
  hand-over reports the ended track stopped and the new one started, and
  queues the one after (`pharos: track ended … verdict=gapless`). When
  nothing took over, B1546's play-through starts the next track the old way.

## Consequences

- When the queued song has been fetched by the time the playing one ends,
  the gap between songs on the Kobo shrinks from a download and a Bluetooth
  restart to the time between two decoder reads. When it has not (a slow
  network, a song shorter than its successor's download), the runtime drops
  it and the app starts the next track on a fresh player, with the old gap.
- Two songs sit in memory at once while one plays (the playing one and the
  queued one): a few tens of MB for lossless files, within the reader's
  512 MB.
- The app learns of a hand-over on its next poll (about a second), so the
  player screen and the server's progress lag the sound by that much.
- The app needs a runtime that speaks the new tags; an older runtime refuses
  the frame. Both ship together in one Pharos Kobo update.
- Not sample-exact: encoder padding at the ends of MP3/AAC files is left as
  the decoder gives it.
- `kobo/cobalt.patch` grows by the protocol, runtime, simulator and SDK
  changes, which a Cobalt bump has to carry.

## Alternatives considered

- **Play the album as one book of parts** (`Book::open_parts`): already
  seamless across parts, but needs every file of the album on the reader
  before playing, which costs the whole album's size in memory or storage.
- **Preload the next file only, and load it on the end as now**: saves the
  download but keeps the Bluetooth restart and the lead-in, and the end is
  only seen on the next poll, so a gap of up to a second stays.
- **Play-through only** (B1546 alone): simplest, but every hand-over waits
  for a whole download.

## References

- `kobo/cobalt.patch` (`kobo-protocol`, `kobo-hal/src/audio.rs`,
  `kobo-policy/src/services.rs`, `kobod/src/device.rs`, `kobo-sdk/src/audio.rs`).
- `kobo/app/src/main.rs` (`queue_following`, `advanced`, `track_ended`).
- B1546, V1546, B1547, V1547 in `specs/001-pharos-baseline/`.
- ADR 0161 (gapless songs on the other players), ADR 0136 (the Kobo app).
