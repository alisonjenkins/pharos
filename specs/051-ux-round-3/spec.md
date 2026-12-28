# Spec 051 — UX round 3 (gap audit of 2026-12-13)

- **Status:** Draft. No code yet. Decisions marked **[ALISON]** are open and
  block only the requirement that names them.
- **Date:** 2026-12-13T21:30:00Z
- **Source:** static UX audit of `main` at `7172438` (2026-12-13), aimed at
  what shipped after spec 038: the Kobo app, the phone app, offline and
  downloads, gapless music, karaoke, books and audiobooks, watching together
  and subtitle checking. Nothing was built or run, and no TV, Shield or Kobo
  was touched. Requirements whose evidence is "read in the code, not seen on
  the device" say **unconfirmed**, and the first task of each group is to
  reproduce the problem.
- **ADRs:** written with the change that makes the decision: how positions
  saved offline are merged (G1), the still-watching rule (G2), sessions a
  user can end (G8), guest passes (G9; its number is asked of the
  coordinator).
- **Claimed ids:** B1558–B1587, V1569–V1598, ADR 0167–0169 (entries go into
  `001-pharos-baseline/bugs.md` / `invariants.md` with the fix, not before).
  Split per group in `tasks.md`.
- **Predecessors:** the 2026-11-08 audit (B805–B839) and spec 038 (the
  2026-11-10 audit). Nothing here repeats them. Two items they named in one
  word and never built (wake lock, playlists) are taken up where a newer
  feature makes them matter.

## Problem

The first two rounds removed dead ends and made the player answer by touch
and remote. Since then the product grew sideways: four apps, offline copies,
books, karaoke. The gaps left are where those pieces do not meet.

- A position saved offline, or on the Kobo, never reaches the server, so the
  other devices show the wrong place.
- Playback keeps going with nobody watching: no off switch for the next
  episode, no "Still watching?", and a sleep timer for audiobooks only.
- Things a viewer does often have no short way: dropping a title from
  Continue watching, signing out a lost device, reporting a failure from the
  screen that failed.
- The same idea has three names (keep, download, offline) across the apps.
- The stylesheet leans on a selector the TV WebView lacks.

## Scope and rules

- Eight groups, G1–G8, each sized to be one thread, and G9, seven
  approved product changes that are one thread each. Groups are independent
  unless a requirement says otherwise.
- **Video dominates the player.** No requirement adds permanent chrome over
  the picture.
- **The music player's look and layout do not change.** Anything here that
  touches music (sleep timer, flag lyrics, playlists) goes in the queue panel
  or an existing menu, and a change to the listen view itself is **[ALISON]**.
- **Home tiles carry no badge and no hint** (B1340). The tile menu of G4 is
  reached without one.
- **Buttons are the slim-pill family** (ADR 0120).
- **Performance may only improve, and RAM is scarce.** A requirement that
  would spend either says so and is **[ALISON]**.
- **ODD.** Each group names its signal. Where the audit found none, the first
  commit of the group adds it, separately from the fix.
- Fixtures and examples use invented titles only.

## G1 — Your place follows you

### Problem

- A download plays without the server, and its position stays on the device:
  the offline playback grant refuses every report
  (`crates/pharos-ui/src/native/offline_library.rs`, `NoGrant`). Specs 048
  and 049 each put "sending offline progress to the server" out of scope for
  slice 1 and no later slice took it. A film watched on a flight is unwatched
  everywhere else and Next Up does not move.
- The Kobo keeps reading progress on the reader and never marks a book read
  (`kobo/README.md`), so Continue reading and the Read state filter are wrong
  for exactly the books read on the reader.
- A watch URL carries no time, so a moment cannot be linked.

### Requirements

- **FR-101** While a downloaded video, song or audiobook plays without the
  server, the device records what the server would have been told: item,
  position, finished or not, and when. The record survives the app closing.
- **FR-102** When the server is next reached, the records are sent, oldest
  first. The server keeps a record only when it is newer than what it holds
  for that item, so an evening watched online later is not undone by an
  older offline record. Each record sent, kept or dropped is logged with its
  item, both times and the verdict.
- **FR-103** A record that the server refuses (item gone, access revoked) is
  dropped and logged, never retried for ever.
- **FR-104** The home rails on that device refresh once the records are sent.
- **FR-105** The Kobo reports a book's position to Pharos as the web reader
  does, when it has a connection, and marks the book read at its end. A
  position saved with no connection is sent later, under FR-102's rule.
- **FR-106** Opening a book on any device offers the furthest place another
  device reported, once, and never moves the reader without asking.
- **FR-107** A watch URL may carry a start time (`?t=` in seconds). The title
  page's and the player's Copy link offers "at the current time". A link
  with a time opens there and does not overwrite the saved position until
  playback has run for the minimum resume point.

### Signal

`pharos_offline_progress_total{outcome}` (sent, kept, older, refused) on the
server, and the client log line `pharos: offline progress item=… at=…
verdict=…`. FR-105: `pharos_kobo_progress_total{outcome}` or the existing
progress counter with a `client` label, whichever exists when G1 starts.

## G2 — Playback with nobody watching

### Problem

- The only "Auto-play next episode" switch is in the old preferences pane
  (`crates/pharos-ui/src/views/prefs.rs`) and the native player never reads
  it. Up Next always counts down and goes.
- Nothing asks whether anyone is still there. A viewer who falls asleep has
  the season played through, every resume point moved, and a transcode held.
- The sleep timer is built for audiobooks only
  (`crates/pharos-ui/src/native/audiobook.rs`). Gapless playback already
  stops for it (`gapless.rs`, `Refusal::SleepTimer`).
- No app asks the screen to stay on. A browser keeps it on for video, but
  karaoke, the lyrics view and the visualiser are sound with a picture, so
  the screen can dim or a TV screensaver can start mid-song (**unconfirmed**
  on the TV).

### Requirements

- **FR-201** Settings → Playback has "Play the next episode by itself",
  stored with the account and on by default. Off, Up Next still shows the
  next episode and waits for a press.
- **FR-202** After three episodes in a row with no input from the viewer,
  the next Up Next asks "Still watching?" in the Up Next card's place and
  waits. Any input resets the count. In a group the question is not asked.
- **FR-203** If nobody answers FR-202 the player stops as the Stop key does,
  so the position is saved and the transcode is released.
- **FR-204** The sleep timer is offered for video (in the player's settings
  sheet) and for music (in the queue panel): a set of durations, "end of
  this episode" or "end of this song", and Off. At its end, playback fades
  and pauses and the position is saved.
- **FR-205** While a timer runs, its remaining time shows where it was set,
  and nowhere over the picture.
- **FR-206** While the lyrics view, karaoke or the visualiser is on screen
  and sound is playing, the screen stays on: a screen wake lock on the web,
  the keep-screen-on flag in the phone and TV apps. It is released on pause,
  on leaving the view and when the tab is hidden.

### Signal

`pharos_up_next_total{outcome}` gains `waited` (auto-advance off) and
`asked`, `answered`, `timed_out` (still watching), sent with the existing
client telemetry when the viewer opted in; the same values are logged as
`ui_action`. FR-204: `ui_action sleep_timer set=… fired=…`.

## G3 — Player extras

- **FR-301** Subtitle look: beside size, the viewer chooses text colour
  (white, yellow), background (none, shade, solid) and height (normal,
  raised). `SubtitleStyle` already carries these
  (`crates/pharos-subs/src/frame.rs`); the UI passes only size
  (`crates/pharos-ui/src/native/subtitles.rs`, `style_for`). Saved on the
  device as size is. Styled (ASS) tracks keep their own look.
- **FR-302** The playback failure panel has "Report a problem", which opens
  the same sheet the palette opens (`report.rs`), with the failed play's
  trace id already in it. Reachable by remote and by touch.
- **FR-303** The lyrics view has one control, after the last line of the
  lyrics panel and not on the lyrics themselves (the view has no menu;
  Alison chose this place on 2026-12-21), to flag the song's lyrics as "wrong song" or
  "out of time". A flag is stored per song with who and when, and an admin
  sees the list in Manage. Flagging twice does nothing more.
- **FR-304** A flag does not change what plays. Re-aligning or replacing
  lyrics stays the karaoke thread's.

Signal: `pharos_lyrics_flag_total{reason}`; FR-302 is counted by the
existing report counter with a `from` label (`palette`, `privacy`,
`failure_panel`).

## G4 — Home and browse

- **FR-401** A title can be removed from Continue watching and from Continue
  listening. Removing clears the saved position and nothing else: watched
  state, favourites and history stay. An Undo shows for 5 s.
- **FR-402** A tile has a menu: Remove from Continue watching (when it is
  there), Mark watched or unwatched, Play next, Add to queue, Favourite.
  Opened by right click on a desktop and by the Menu key on a remote and
  keyboard. Tap still opens the page and hold still plays (B1340), and the
  tile shows no badge or hint for the menu. The same actions are on the
  title page.
- **FR-403** On touch, where hold is taken, the menu is reached from the
  title page only. **[ALISON]** if a touch gesture for it is wanted.
- **FR-404** Playlists made by hand: "Save queue as playlist", "Add to
  playlist" on a song, an album and the tile menu, and reorder and remove
  inside a playlist. They sit in the Playlists tab beside saved mixes, each
  marked as a mix or a list. The listen view does not change. Play on a
  list queues the entries of its first entry's sort, songs or films and
  episodes: songs and videos play from two separate queues, and neither
  hands over to the other, so a mixed list plays one sort at a time. Its
  other entries still play from the list page.
- **FR-405** The audio, subtitle and description language selects offer
  every language the library has a track or description in, by name, with
  the nine now fixed in code (`account_settings.rs`,
  `DESCRIPTION_LANGUAGES`) first.

Signal: `ui_action` lines for each menu action with the tile's kind and the
rail; `pharos_resume_removed_total`; `pharos_playlist_total{action}`.

## G5 — Books, audiobooks and the Kobo

- **FR-501** Comics (CBZ, CBR) open in the web reader and on the Kobo as
  pages, as a PDF's pages do on the Kobo (ADR-0144). The web reader's "Comic
  reading is coming" and the Kobo's "can't open comic books yet" go.
- **FR-502** The Kobo's Books, Audiobooks and Music grids have Search by
  title and author, typed on the reader's keyboard, with results as the
  same grid.
- **FR-503** First task: record on a Kobo which of speed, sleep timer and
  chapter list Cobalt's player gives an audiobook (**unconfirmed**; the
  app's own code has none). What is missing is added, matching the web
  audiobook controls.
- **FR-504** The web reader has bookmarks (add, list, jump, remove) and
  search inside the book. Bookmarks are stored with the account.
- **FR-505** An audiobook has bookmarks: add at the current time with an
  optional note, list, jump, remove.
- **FR-506** Highlights and notes in books: see FR-905.

Signal: a new server counter, `pharos_reader_open_total{format,outcome}`,
counted where a book's file or pages are served to a reader (the download
and page routes), with `format` the served format (`epub`, `pdf_pages`,
`cbz`, `cbr`, `text`) and `outcome` one of `served`, `unsupported`,
`too_large`, `failed`. T051-501 adds it as its own first commit, asserts
each label in a unit test and shows the test failing with the counter
disarmed. `pharos_book_pages_total` stays as it is. Search and bookmarks
log `ui_action`.

## G6 — Phone and TV

- **FR-601** No rule in `pharos.css` depends on `:has()` for layout or for
  what is hidden. The states the 21 rules now read (full player, mini bar,
  reader open, letter and year rails, seek preview) are classes set from the
  app. First task: confirm on the bedroom TV which rules fail today
  (**unconfirmed**), with Alison's go for touching the TV.
- **FR-602** A test fails when a new `:has()` appears in the stylesheet
  outside a marked allow-list of purely decorative rules.
- **FR-603** The phone app opens Together invite links and title links to
  its server itself (an Android link filter for the build's server), and
  falls back to the browser when signed out.
- **FR-604** Copy link becomes Share on the phone app and on browsers with
  a share sheet; Copy link stays elsewhere.
- **FR-605** Leaving the phone app while a video plays keeps it in a
  picture-in-picture window; closing the window stops as Stop does
  (**unconfirmed** what happens today; first task records it).

Signal: FR-601 is proven by the TV Playwright guard (spec 038 G6) run with
`:has()` disabled; `ui_action link_opened from=…`.

## G7 — One wording, and errors that are heard

- **FR-701** One verb and one noun for copies on the device, in all
  four apps (FR-904): **Download**, **Downloads**, "Remove download",
  "On this device". Today books say "Keep offline", music "Keep for
  offline", video "Download", the Kobo "Download and read".
- **FR-702** Settings has one Downloads section with a part per kind
  (video, music, books), in place of "Offline" and "Offline music" and the
  phone's separate Downloads page. The old URLs still open it.
- **FR-703** Every error line has `role="alert"` and every status line
  `role="status"`. Today 23 of 44 error lines and 8 of 15 notices have
  neither. A test counts them.
- **FR-704** A "Skip to content" link is first in the tab order, and a page
  change moves focus to the new page's heading and announces its name.

Signal: none needed beyond the test for FR-703; FR-701 is checked by a test
that the retired words appear nowhere in the UI strings.

## G8 — Account

- **FR-801** Settings → Devices shows, for each device signed in to the
  account, its name, app and when it was last used.
- **FR-802** Each device but this one has Sign out. It ends that device's
  session at once and asks first. "Sign out everywhere else" does all.
- **FR-803** The signed-out device returns to sign-in the next time it
  calls the server, keeps its downloads until someone signs in, and removes
  them if another account does.

Signal: `pharos_session_revoked_total{by}` (`user`, `password_change`,
`admin`), and an audit log line naming the account and device.

## G9 — Approved product changes

Alison approved all seven on 2026-12-13T21:21:50Z. Each is its own slice;
none blocks G1–G8.

- **FR-901** The phone, TV and Kobo apps ask for a server address on first
  run when the build names none, and Settings can change it. A build that
  names a server keeps today's behaviour. Only `https://` addresses are
  taken; changing server signs out and removes that server's downloads
  after asking. (M)
- **FR-902** Guest passes for watching together: a member of a group can
  mint a link good for that group only and for one evening. A guest can
  watch and is listed as a guest; a guest cannot browse, search, download,
  start playback of anything else or outlive the group. **A threat review
  comes first** (the server is public): its findings and the limits chosen
  (rate limits, how many passes, who may mint, revocation, what the WAF
  sees) go into its ADR, and nothing ships before it is Accepted. (M)
- **FR-903** An account can be limited to an age rating. Items above the
  limit, and items with no rating when the admin chooses so, are absent
  from every listing, search, rail, link and stream for that account,
  enforced on the server and not only hidden in the UI. Set by an admin in
  Manage. (M)
- **FR-904** FR-701's wording is **Download**: "Download", "Downloads",
  "Remove download", "On this device". FR-701 is no longer open.
- **FR-905** Highlights and notes in books (FR-506 is no longer open):
  select text to highlight, add a note, list and jump, stored with the
  account. On the Kobo only if Cobalt's reader allows it; T051-508 records
  that before T051-507 decides. (L)
- **FR-906** Extras and trailers: videos that sit beside a film or show as
  extras are listed on its title page under "Extras" and play in the same
  player. They never appear in rails, Next Up or search results by
  default. Needs the native schema to carry them (schema number from the
  merge queue). (M)
- **FR-907** Reactions in a group: a small fixed set, sent from the group
  panel and shown as the activity toast already is, never over the middle
  of the picture, and off for anyone who turns them off. (S)

Signal: `pharos_guest_pass_total{outcome}` and an audit line per pass
minted, used, refused and expired; for FR-903 the existing
`pharos_item_access_denied_total{reason="parental_rating"}` (a refused
read by id; listings are narrowed in the query) and
`pharos_live_tv_access_denied_total{reason="unrated_blocked"}`; for FR-906
`pharos_scan_extra_total{kind}`, `pharos_extras_backfill_total{verdict}`,
`pharos_extras_listed_total{outcome}` and the access reason `owner_hidden`;
`ui_action` for the rest.

Still open: **[ALISON]** FR-403, a touch gesture for the tile menu.

## Out of scope

- Translations and the automated accessibility run (spec 009), recorded by
  the 2026-11-09 spec audit.
- Offline pages on the Kobo (its slice of spec 049).
- Background downloads on Android (already a question with its own thread).
- The Chromecast receiver idea.
