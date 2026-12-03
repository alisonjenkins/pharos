# ADR-0161: The next song is mounted ahead and started on the end

- **Status:** Accepted
- **Date:** 2026-12-02T15:30:00Z
- **Deciders:** Alison (asked for gapless music), Claude

## Context

Alison asked for gapless music playback (2026-12-02). In the browser and TV
players a queued song handed over only once it had ended: the stage moved to
the next item, whose `WatchScreen` mounted, negotiated its playback grant and
then loaded its file into a fresh `<audio>`. All of that ran while nothing
played. B1543 made the gap measurable (`pharos: song gap`, a
`playbackDecision` event with `type=song_gap`).

The stage (spec 020, ADR-0052, ADR-0053) already keeps two players for a
crossfade: the song handing over in an outgoing slot and the next song in the
playing slot, each keyed `{id}:{play}`. A player whose key survives a render
keeps its DOM element and the buffer in it.

Constraints: RAM is scarce, above all on a TV; the music player's look must
not change without asking; the phone's own player (spec 044) and SyncPlay
groups decide song changes themselves; a crossfade, when chosen, must keep
working as it does.

## Decision

We will mount the next song ahead of the playing one's end, in a hidden
third stage slot, and start it from the playing song's `ended` handler.

- `Stage.next` (`stage::Next { id, play, negotiated }`) is the song mounted
  ahead. Its `play` is one past the playing song's, so its player's key is
  the key it keeps when it becomes the playing one: `set_item` of that id
  promotes it in place instead of mounting a new player.
- The slot is `Slot::Next`: out of sight and inert like a waiting slot, with
  its own element id (`NEXT_ID`), `autoplay` off, and the playback negotiated
  as the playing slot's is. It does not join the queue (`Queue::started`)
  until it is the playing one, so the playing song's end still asks the queue
  what follows.
- The playing song mounts the next one `gapless::PREPARE_AHEAD_MS` (8 s)
  before its end, and lets it go on a seek back to
  `gapless::DROP_BEFORE_MS` (20 s) or more from the end, when the queue no
  longer names it, or when nothing moves on.
- On `ended`, if the mounted song is the one the queue plays next and its
  playback is negotiated, the handler copies the ended song's volume onto it
  and calls `play()` on it before the stage moves on, so no render stands
  between the two. The stage then promotes it; being negotiated, the ended
  song's slot goes at once. One that is still negotiating is promoted and
  starts when it can.
- No gapless hand-over (`gapless::Refusal`) for: anything outside the music
  queue, a SyncPlay group, the phone's own player, a chosen crossfade, or a
  sleep timer that stops at this song's end. Each refusal is logged once per
  song (`pharos: gapless skipped reason=…`).

On the phone's own player (and Android Auto), the next song is prepared on
a second `MediaPlayer` as soon as the current one is prepared, and chained
with `setNextMediaPlayer`, so Android starts it as the first completes;
`onCompletion` then promotes it instead of building a new player (B1545).
It is the song `skip(1)` would play. Book parts, test tones, songs with a
saved position and songs neither cached nor reachable are not chained, each
with a logged reason (`gapless skipped reason=…`).

## Consequences

- The gap shrinks to the time between `ended` and the next element's
  `playing`, which `song_gap` reports with `path=gapless`.
- For the last 8 s of each song a second song is loaded beside it: one more
  decoder and its buffer, briefly. Alison was told of this trade-off.
- The hidden player does the work any mounted player does: it looks up its
  album neighbours and lyrics 8 s early.
- Sample-exact joins are not promised: the start is one `play()` after one
  `ended` event, and encoder padding in MP3/AAC files is left to the
  browser's decoder.
- A third slot is one more state the stage carries; `start_over`, `close` and
  any other item drop it.
- On the phone the next song is prepared for the whole of the current one,
  not its last 8 s: `MediaPlayer` has no cheaper way to know the end is
  near, the next song is usually a cached file already (the player
  prefetches the queue), and a prepared audio player is small.

## Alternatives considered

- **One continuous MSE timeline** (append each song to one `SourceBuffer`
  with `timestampOffset` and trim padding with append windows): sample-exact,
  but songs are served whole from `/Audio/{id}/universal`, not as fMP4, so
  the server would remux every song and the player would gain a second audio
  engine. Kept as a later step if the measured gap is still audible.
- **Decoding songs into Web Audio buffers**: sample-exact scheduling, but a
  decoded song is about 100 MB of float samples, which the TV cannot spare.
- **Starting the next song a measured latency early, from the clock**: the
  clock ticks about every 250 ms, so the join would wander by that much.
- **Prefetching the next file only**: its URL carries the grant's session, so
  the player's own request could not reuse the prefetched bytes.

## References

- `crates/pharos-ui/src/native/gapless.rs`, `stage.rs` (`Next`, `prepare`),
  `app.rs` (`Slot::Next`, `gapless_ahead`, `gapless_start`).
- `crates/pharos-ui/src/native/song_gap.rs` (B1543, V1543).
- `crates/pharos-android/src/gapless.rs` (B1545, V1545).
- B1544, V1544, B1545, V1545 in `specs/001-pharos-baseline/`.
- ADR-0052, ADR-0053 (the stage and its handover).
