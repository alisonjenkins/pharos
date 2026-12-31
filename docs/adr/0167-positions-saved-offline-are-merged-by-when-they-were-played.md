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
- Each record carries its own id (`recordId`, since schema 62): a hash of
  what the device holds for it, so every send of one record has the same
  id with nothing more to store on the device. Each item keeps the ids of
  the offline records it accepted, the newest 32
  (`offline_record_history`, also `user_data.offline_record_id` for the
  last), and the store refuses a record whose id is among them, whatever
  time it carries and whatever wrote the row since: that is its own retry
  after a lost answer, and it is answered and counted `repeat`. The id is
  taken in the same transaction as the write, so two replicas racing on one
  retry store it once; a record that is not newer keeps no id. On postgres
  the write holds a per user and item advisory lock to its commit, so ids
  are kept in the order they were accepted. A record that is not newer is
  told from a retry by a read of the kept ids, and writes nothing. A record without an id (a client
  older than schema 62) falls back to the earlier guard: finished, put at
  now (no time, or one ahead of the server's clock), over a row already
  finished, it counts no second play (`OfflinePlay.at_moved`), in the same
  write, so a retry on another replica that overlaps the first cannot
  count twice either.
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
  (kept, finished, older, repeat, below_minimum, refused, store_error) and
  is logged with its item, the sent and held times, the record id and the
  verdict (V1571); the device's line for the record carries the same
  `record_id`.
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
  now".
- A retry after a lost answer is stored once: the id stays on the row
  through live writes (a live report, a stop or Mark played leaves it as it
  is), so neither an older-stamped live write between the sends, nor a
  fast device clock, nor the server's clock passing the device's time lets
  the retry through as a new play. A device that watches a finished item
  again offline counts it again, as the second watch is a new record. A
  retry of a record more than 32 accepted records ago is judged by time
  alone; a device holds one record per item until it is answered, so that
  would take 32 other plays of the item between a send and its retry. A
  client older than schema 62 keeps the limits this ADR first
  recorded for records with no identity (a retry passes as a newer play
  when a live write, a fast clock or the server's clock passing the
  device's time left the row older than the record between the sends).
- Live writes never undo a newer play either. A live progress report and a
  stop are stamped with the server's now and written in one conditional
  statement each (`record_playback_progress`, `record_playback_stop`): they
  are applied unless the row holds a play more than `LIVE_WRITE_SKEW_SECS`
  (5 s) newer than their stamp, which can only be a play stored after they
  were taken (an offline place sent meanwhile, a later report). The
  allowance is the clock skew between replicas: a replica whose clock runs
  a little behind is not silenced, and inside those 5 s a stalled live
  write can still undo a newer offline place, as before. A dropped report
  counts `pharos_progress_writes_total{outcome="dropped_stale"}` and a
  dropped stop `pharos_play_stop_total{outcome="skipped",
  reason="newer_play"}`. A finished stop adds its play in the write, so a
  play stored meanwhile is never lost to a stale read (the stop no longer
  reads the row first; `store_error/user_data_read` is no longer counted).
  A replica whose clock runs more than 5 s behind another's has its live
  writes for a title dropped for as long as the other's latest write for
  it is ahead of its own now; keeping replicas' clocks in step (NTP) is
  assumed. Mark played still writes the row it read.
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
