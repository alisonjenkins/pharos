# Tasks — spec 051 UX round 3

One group per thread. Each group's first task reproduces the problem and names
or adds its signal (ODD step 1), as its own commit. `[ALISON]` tasks wait for
her answer. Sizes are T-shirt sizes.

Id blocks (bugs and invariants are written with the fix):

| Group | Size | B ids | V ids | ADR |
|---|---|---|---|---|
| G1 Your place follows you | L | B1558–B1561 | V1569–V1573 | 0167 |
| G2 Playback with nobody watching | M | B1562–B1565 | V1574–V1578 | 0168 |
| G3 Player extras | M | B1566–B1568 | V1579–V1581 | |
| G4 Home and browse | L | B1569–B1572 | V1582–V1585 | |
| G5 Books, audiobooks and the Kobo | L | B1573–B1577 | V1586–V1589 | |
| G6 Phone and TV | M | B1578–B1581 | V1590–V1593 | |
| G7 One wording, errors that are heard | S | B1582–B1584 | V1594–V1596 | |
| G8 Account | M | B1585–B1587 | V1597–V1598 | 0169 |

Schema and migration numbers come from the merge queue when a task needs one.

## G1 — Your place follows you

- [x] T051-100 Reproduce: play a download with the server unreachable, reconnect, and show that the server's position did not move. Record that no signal shows it.
- [x] T051-101 Add `pharos_offline_progress_total{outcome}` and the client log line; assert both and watch them fail when disarmed.
- [x] T051-102 Device-side record of offline plays that survives a restart (FR-101), shared by web and phone.
- [x] T051-103 Server accepts dated records and keeps the newer (FR-102, FR-103); `just test-postgres`.
- [x] T051-104 ADR 0167: how positions saved offline are merged.
- [x] T051-105 Send on reconnect and refresh the rails (FR-102, FR-104).
- [x] T051-106 Kobo reports reading position and marks read (FR-105). Install on a Kobo only on Alison's go.
- [x] T051-107 "Furthest place" offer when opening a book (FR-106).
- [x] T051-108 Start time on a watch URL and "Copy link at the current time" (FR-107).
- [x] T051-109 Each offline record carries its own id and the row keeps it, so a retry after a lost answer is stored once (`repeat`), whatever time it carries (ADR 0167; schema 62, migration 0090).
- [ ] T051-110 Live progress and stops never overwrite a newer play (ADR 0167 follow-up).

## G2 — Playback with nobody watching

- [x] T051-200 Reproduce: Up Next advances with the old pref off; nothing asks after three episodes. Name the existing Up Next signal.
- [x] T051-201 Extend `pharos_up_next_total{outcome}` with `waited`, `asked`, `answered`, `timed_out`; test and disarm.
- [x] T051-202 "Play the next episode by itself" in Settings → Playback, read by the native player (FR-201). Retire or wire the old pane's switch so only one exists.
- [x] T051-203 Still watching: count, ask, stop (FR-202, FR-203), with ADR 0168 for the rule.
- [x] T051-204 Sleep timer for video in the settings sheet (FR-204, FR-205).
- [x] T051-205 Sleep timer for music in the queue panel (FR-204, FR-205). No change to the listen view.
- [x] T051-206 Keep the screen on for lyrics, karaoke and the visualiser on web, phone and TV (FR-206). On-TV check on Alison's go (not done yet).

## G3 — Player extras

- [x] T051-300 Signal first: `from` label on the report counter; `pharos_lyrics_flag_total{reason}`.
- [x] T051-301 Subtitle colour, background and height in Settings → Playback and the player's subtitle menu (FR-301).
- [x] T051-302 Report a problem on the failure panel with the trace id (FR-302).
- [x] T051-303 Flag lyrics: control, storage, Manage list (FR-303, FR-304).

G3 built 2026-12-21 (B1566–B1568, V1579–V1581, schemaVersion 51,
migration 0084). FR-302's button and trace id were already on the failure
panel from spec 038; T051-302 added only its `from` label (T051-300).

## G4 — Home and browse

- [ ] T051-400 Signal first: `ui_action` for menu actions, `pharos_resume_removed_total`, `pharos_playlist_total{action}`.
- [x] T051-401 Remove from Continue watching and Continue listening, with Undo (FR-401).
- [x] T051-402 Tile menu on right click and the Menu key; same actions on the title page (FR-402). TV check on Alison's go (not done yet).
- [x] T051-403 [ALISON] A touch gesture for the tile menu (FR-403). No answer by the build (2026-12-21): the spec's default stands, the menu's actions on the title page.
- [x] T051-404 Hand-made playlists (FR-404).
- [x] T051-405 Language selects from what the library holds (FR-405).

## G5 — Books, audiobooks and the Kobo

- [ ] T051-500 Record on a Kobo what Cobalt's player offers an audiobook (FR-503). Needs Alison's go for the device. Answered from Cobalt's source at the pinned commit only (see [kobo-cobalt-findings.md](kobo-cobalt-findings.md)); open until it is seen on a Kobo.
- [x] T051-501 Add `pharos_reader_open_total{format,outcome}` as its own commit, tested and disarmed once; then comics in the web reader (FR-501).
- [x] T051-502 Comics on the Kobo through the page path of ADR-0144 (FR-501). CBZ, CBT and CB7 open; a CBR is still refused with its reason (Pharos has no RAR reader), so FR-501's CBR part stays open as T051-509.
- [x] T051-503 Kobo search (FR-502). Search on the Books, Music and Audiobooks grids by title and author, offline within what is on the reader (V1588).
- [x] T051-504 Kobo audiobook controls found missing by T051-500 (FR-503). None missing: the SDK player has speed, sleep timer and chapters.
- [ ] T051-505 Reader bookmarks and search in the book (FR-504).
- [ ] T051-506 Audiobook bookmarks (FR-505).
- [ ] T051-508 Record on a Kobo whether Cobalt's reader can make, store and list highlights and notes (FR-905). Same device visit as T051-500; needs Alison's go. Answered from Cobalt's source only (see [kobo-cobalt-findings.md](kobo-cobalt-findings.md)); open until it is seen on a Kobo.
- [ ] T051-507 Highlights and notes (FR-905): web reader always, Kobo only if T051-508 says it can. L Kobo part built: the app syncs a book's kobo-read bookmarks, highlights and notes with the account over `/Users/{userId}/Items/{itemId}/Annotations` on opening and leaving it, with `kobo:` locators the web reader lists "From the Kobo" (V1589); a device check is still open.
- [ ] T051-509 CBR comics open in the web reader and on the Kobo (FR-501's CBR part). Both refuse a CBR today and say why: the server has no RAR reader.
- [x] T051-510 Marks on a retiring copy of a book (V1587 follow-up, from review of batch C1). A scan copied a copy's marks onto the item it is now a version of in one step and swept the copy in another, so a mark added or deleted on the copy in between, marks past the 2000 cap, and a pass that stopped between the two lost or replayed marks. Now the store carries the marks and deletes the copy in one transaction (`retire_folded_copy`), with the copy's row and marks locked on postgres, so an add or delete on the copy meanwhile waits and is answered as on a missing item; a copy whose marks would not fit stays its own item (checked before anything is merged). M.
- [x] T051-511 The Kobo rewrites another server copy's note only after the note was edited on the Kobo (V1589; from review of batch C1). A copy holding its own note, written elsewhere, is left alone and counted `kept_apart`. S.
- [x] T051-512 Comics are repacked in a drawing slot of their own, so a long comic never keeps a PDF reader waiting past the queue timeout (V1586; from review of batch C1). XS.
- [ ] T051-513 A durable record of removals (V1587 follow-up, from review of batch C2). A folded copy's retire and the deletion sweep commit before the scan's outcome is published, so a process that stops in between loses those removal ids until a full catalog refresh (the sweep had the same window before; retiring earlier widens it). Write a journal row in the retire's and the sweep's transactions, clear it once published, and replay what is left when the publisher starts. Needs a migration and an ADR. M.

## G6 — Phone and TV

- [ ] T051-600 Confirm on the bedroom TV which `:has()` rules fail (FR-601). Needs Alison's go; never at night.
- [x] T051-601 Replace the `:has()` rules with classes set from the app (FR-601).
- [x] T051-602 Test that forbids new `:has()` outside the allow-list; run the TV Playwright guard with `:has()` disabled (FR-602).
- [x] T051-604 Share in place of Copy link where a share sheet exists (FR-604). B1579, V1592, V1593.
- [ ] T051-605 Record what leaving the phone app does to a playing video, then picture in picture (FR-605).

## G7 — One wording, errors that are heard

- [x] T051-700 Wording chosen: Download (FR-904, Alison 2026-12-13).
- [x] T051-701 Apply it in the web UI, phone, TV and Kobo strings, with the test for retired words (FR-701).
- [x] T051-702 One Downloads section in Settings; old URLs redirect (FR-702).
- [x] T051-703 Roles on every error and status line, with the counting test (FR-703).
- [x] T051-704 Skip link, focus and announcement on page change (FR-704).

## G8 — Account

- [x] T051-800 Signal first: `pharos_session_revoked_total{by}` and the audit line.
- [x] T051-801 Devices list with app and last used (FR-801).
- [x] T051-802 Sign out one device and all others, with ADR 0169 (FR-802).
- [x] T051-803 What the signed-out device does with its downloads (FR-803).

## G9 — Approved product changes (Alison, 2026-12-13)

Ids for G9 are asked of the coordinator when each slice starts.

- [x] T051-900 Server address screen for the phone, TV and Kobo apps (FR-901). M
- [x] T051-901 Threat review for guest passes, written into its ADR (FR-902). Nothing ships before it is Accepted.
- [x] T051-902 Guest passes for watching together (FR-902). M
- [x] T051-903 Limit by age rating per account, enforced on the server (FR-903). Enforcement already covered every by-id route, listing, rail, search and stream; this closed the filter facets (B1593), live TV (V1602), the rating catalogue's scores (B1592) and Manage's admin switch wiping the policy (B1590), and added the age limit picker to Manage's user cards. No SQL changed; the match-nothing scope has a postgres conformance arm. Review added B1594 (Postgres 500 for an account with no library) and `PATCH /Users/{id}/Policy`. Ids: B1590, B1592, B1593, B1594, V1602, V1603, V1612. M
- [x] T051-904 Extras and trailers on the title page (FR-906): extras classified from the path, owned by a folder, left out of every listing, listed under SpecialFeatures/LocalTrailers and as an Extras rail on film and show pages, judged for access by their owner. Schema 60, migration 0088, ADR 0170, B1591, V1606–V1608. M
- [x] T051-603 Phone link filter for invite and title links (FR-603). ADR 0172, B1595, V1618–V1620.
- [x] T051-905 Reactions in a group (FR-907): five fixed faces beside Leave in the member strip, shown on the activity toast, off switch in Settings → Playback; server passes them on with a 750 ms per-member gap. Schema 59, ids V1604–V1605. S
- [ ] T051-906 Close the extras classification hand-off races (FR-906, V1607, follow-up to CodeRabbit review 6530560421: inline 5074046218, architecture items 2 and 3). One classification version on each row, bumped by every scanner row write and by the start-up backfill's mark; the backfill writes only under the version it read, and a scan settles a row (`mark_seen`, the buffered flush) only under the classification it checked, else leaves it marked to be read again. Tests pause each side at its write. M
