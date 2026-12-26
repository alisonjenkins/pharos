# ADR-0167: Positions saved offline are merged by when they were played

- **Status:** Proposed
- **Date:** 2026-12-21T09:00:00Z
- **Deciders:** Alison Jenkins (approved building every gap of the 2026-12-13 UX audit, spec 051 G1, on 2026-12-13; started the build 2026-12-21)

## Context

A download plays without the server: the offline library's playback grant
refuses every report (`NoGrant`), and the web and phone players keep the
place on the device only (`KeptVideo.position_ms`, the phone's
`resume.json`). Specs 048 and 049 left "send offline progress to the server"
for later. A film watched on a flight stays unwatched everywhere else and
Next Up does not move.

The place cannot be sent through the playback grant later: a grant belongs
to a play session the server opened, and the record arrives hours after,
possibly after the same item was watched online on another device. The live
paths (`PlaybackGrant.report`/`stop`, Jellyfin's `/Sessions/Playing/*`)
stamp the play with the server's clock (`user_data.last_played_at`), so a
late record sent through them would overwrite the newer evening.

Book places already solve the same problem for the reader (`setReadPosition`
carries `readAt` and the store keeps the newest, V1131).

## Decision

We will add `UserData.recordProgress(id, positionMs, finished, at)` (schema
54) and merge each record by **when it was played**:

- `at` is the device's unix ms at the moment of the place. The server reads
  it to the second; 0 means now, a time ahead of the server's clock counts
  as now, so a fast clock cannot outrank every later play.
- The record is kept only when `at` is strictly newer than the item's
  `last_played_at`. The comparison is made in the store's write itself
  (`UserDataStore::record_offline_play`, one conditional upsert), not read
  and then written, so a play another replica stores meanwhile is never
  overwritten. Otherwise nothing is stored and the answer is `older` with
  the state held (V1569).
- The comparison is with the stored row, not with a live report the server
  holds back and has not written yet (`progress_writes`). That report is
  written later only when it is newer than the row it finds
  (`only_if_newer`), so whichever play is newer wins in the end: a newer
  held report replaces an offline record stored before it, and an offline
  record newer than the held report keeps it out.
- A finished record put at now (no time, or one ahead of the server's
  clock) over a row already finished counts no second play: it cannot be
  told from its own retry after a lost answer, whose time moves to a later
  now. The store checks this in the same conditional write
  (`OfflinePlay.at_moved`), so a retry on another replica that overlaps
  the first cannot count twice either.
- A kept record is stored as a stop would be: past the played threshold, or
  `finished` from the device, marks it played (count + 1, place cleared);
  otherwise the place is the resume point. A place under the minimum resume
  point that is not finished stores nothing (ADR-0114). `last_played_at` is
  set to the record's `at`, not the server's now, so a still-older record
  arriving after it loses too.
- An item that is gone or hidden, a book (whose place is
  `setReadPosition`'s, V354) or a folder is refused (`notFound`/`invalid`);
  the device drops that record and never retries it (V1570). A store fault
  is `unavailable`; the device keeps the record for the next reconnect.
- Every record counts once in `pharos_offline_progress_total{outcome}`
  (kept, finished, older, below_minimum, refused, store_error) and is logged
  with its item, the sent and held times and the verdict (V1571).
- The device keeps at most one record per (user, item), the newest, in a
  plain-text queue shared by every client (`pharos_client::offline_progress`),
  at most 200, sent oldest first, and only while the user it was played as
  is signed in. A sign-in on another account's credentials makes the owner
  unknown until it is learned on the new link, and the replay runs beside
  the app's own calls, never inside their time limit.

## Consequences

- A late record never undoes a later play, on any device, without the
  client having to know what the server holds.
- A device with a wrong clock can still misorder its own records against
  other devices' plays; the clamp to now bounds the damage to "counts as
  now". A device whose clock runs ahead and that watches a finished item
  again offline does not add to its play count.
- A record has no identity of its own across retries, so a retry after a
  lost answer is judged afresh against the row as it is then. It passes as
  a newer play whenever the row was left older than the record between the
  sends:
  - by a live write stamped before the record but written after it, from
    any clock: a live report is applied whatever the stored time
    (`only_if_newer` unset), and a stop writes back the row it read, so
    either can move `last_played_at` back under a record stored meanwhile;
  - by any live write, while a fast device's clock is still ahead: the
    retry is put at its own now, and the finished-row guard no longer
    applies once a live report or stop moved the row;
  - or by nothing at all, once the server's clock has passed a fast
    device's time: that time goes through unmoved and is newer than the
    now the first send was put at.
  Then a finish counts a second time, and a place written in between, on
  any device, is replaced by the record's. Without a lost answer none of
  these happen, and a clock that is not ahead with no older-stamped write
  between keeps the retry refused. Keeping the device's time when a little
  ahead, with live writes keeping the later time, was tried and opened
  worse cases for every client (held reports dropped, Undo of a removal
  passing stale); closing the retry cases for good means a per-record id
  sent with the record and stored on the row (a wire field, a column and a
  migration). An older-stamped live write that lands after a newer offline
  record also undoes that record's place on its own, as it does a newer
  live stop from another device today: live writes are last-writer-wins.
- The minimum resume point and the played threshold stay the server's, so
  an offline play and a live one of the same length end the same way.
- `last_played_at` now sometimes holds a device's time rather than the
  server's; it is only ever compared and sorted, never shown as "now".
- Taking a title off Continue watching (051 FR-401, `setResumePosition` 0)
  clears its place but keeps `last_played_at`, so an offline record played
  after the last stored play but sent after the removal puts the title
  back. Telling the two apart needs the removal's time stored (a column and
  a migration); until then the later-sent play wins, and the title can be
  removed again.
- A server older than schema 54 answers unimplemented: the record waits on
  the device (bounded by the queue's cap) until the server is upgraded.

## Alternatives considered

- **Replay the records through a negotiated grant on reconnect.** Opens a
  play session per record, transcodes nothing but still costs a negotiate,
  and stamps the server's now: an old record wins over a newer evening.
- **Always keep the furthest place.** Wrong after a rewatch: the second
  viewing's early place is the one the viewer wants.
- **Let the device decide (read the server's state, compare, then write).**
  Races with other devices between the read and the write; the server holds
  the lock and the stored time, so it decides.

## References

- specs/051-ux-round-3/spec.md G1 (FR-101–FR-104), tasks T051-102–T051-105.
- `crates/pharos-server/src/services/offline_progress.rs`,
  `crates/pharos-client/src/offline_progress.rs`.
- ADR-0114 (minimum resume point), ADR-0143 (offline video).
