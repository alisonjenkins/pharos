# ADR-0168: "Still watching?" asks after three episodes that played by themselves

- **Status:** Accepted
- **Date:** 2026-12-21T09:00:00Z
- **Deciders:** Alison Jenkins (approved every gap of the 2026-12-13 audit, spec 051, on 2026-12-13; started the build threads 2026-12-21)

## Context

Up next counts down at the end of an episode and plays the next one. Before
spec 051 it did so for ever: a viewer who fell asleep had the season played
through, every resume point moved forward and a transcode held all night
(B1563). Spec 051 FR-202 and FR-203 ask for a question after a run of
episodes nobody touched, and a stop when nobody answers, but leave the
counting rule, the wait and what "stop" does to this decision.

## Decision

- **What counts.** The player counts the times Up next played the next
  episode by itself (its countdown ran out, or the episode ended), in a row.
  The count lives at the app root (`unattended::Unattended`), so it carries
  from one episode's player to the next.
- **What resets it.** Any input in the player: a key on the player, a
  pointer or touch press on it, or any control the viewer uses (menus, the
  seek bar, Up next's own buttons, the stage bar's). A pointer that only
  moves does not count, so a mouse nudged by a cat or a desk does not keep
  the season going. Input elsewhere in the app does not count either.
- **When it asks.** When the count has reached three
  (`STILL_WATCHING_AFTER`), the next Up next asks "Still watching?" in the
  card's place (in the pill over a guessed ending), with Keep watching and
  Stop, and no countdown. A group is never asked (FR-202).
- **How long it waits.** The episode plays to where Up next would have
  played on; from there the question waits 60 s (`STILL_WATCHING_WAIT_MS`).
  Counting from that point, not from when the card shows, means a question
  that shows over a guessed ending never cuts the last scene short.
- **Stop.** Stop, or no answer, stops as the Stop key does (FR-203): the
  player pauses, reports where it stopped (the server stores the position
  and ends the playback, so its transcode is released), leaves the full
  player and closes the stage.
- **An answer by other means.** Any other input while it asks counts as
  the answer: the count starts over, and the card stays as an Up next that
  waits for a press (as with the switch off), since someone is there but
  did not say to play on.
- **The switch.** With "Play the next episode by itself" off (FR-201) Up next
  never plays on by itself, so nothing is counted and nothing is asked. The
  switch is the account's `EnableNextEpisodeAutoPlay`, the field the old
  preferences pane already writes, so one setting exists.
- **Signal.** Every outcome is logged as `pharos: up next: outcome=…` and
  sent as an `upNext` client event, counted by the server in
  `pharos_up_next_total{outcome}` (`played`, `waited`, `asked`, `answered`,
  `timed_out`) for viewers who opted in to diagnostics.

## Consequences

- A viewer awake through three episodes without touching anything is asked
  once; one press answers it and starts the count over.
- The compact player (mini bar, floating window) shows no question; it
  stops after the wait as the full player does. Presses elsewhere in the
  app, around a compact player, do not reset the count: only the player's
  own controls do.
- A sleep timer set for the end of the episode wins over Up next: the
  episode stops there and nothing is counted.
- The 60 s and the three are constants, not settings; changing them is a
  code change with this ADR's numbers.

## Alternatives considered

- **Count by time (say 90 minutes with no input).** Episodes vary from
  10 to 60 minutes; a time rule asks mid-episode or very late. Counting
  episodes matches what the viewer sees and the requirement's words.
- **Count pointer moves as input.** A moved pointer is weak evidence of a
  viewer and the most common accidental input; presses are the signal.
- **Ask from the moment the card shows and stop 60 s later.** Over a
  guessed ending the card can show 90 s before the end, so the player would
  stop on the last scene.
- **Leave the stage open, paused, after a stop.** The playback, and with it
  a transcode, would stay held all night, which FR-203 exists to prevent.

## References

- spec 051 FR-201, FR-202, FR-203; B1562, B1563; V1574, V1575, V1576.
- ADR-0120 (button family), spec 038 FR-405 (the Up next pill).
