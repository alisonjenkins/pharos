# Feature specification: check that subtitles fit their video, and fix their timing (040)

**Created**: 2026-11-12T19:15:00Z
**Status**: Draft, for review. Nothing built.
**Scope**: A background job that checks each text subtitle track against its video's audio with the aligner (spec 039, ADR-0116). It says whether the track belongs to the video, measures a constant offset or a speed ratio, and Pharos applies that correction when it serves the track. The media files are never written.
**Decision record**: ADR-0122, ADR-0163 (timing without the language). **Bugs reserved**: B1376-B1385. **Verification**: V1346-V1355, V1548-V1553, V1514, V1555, V1559-V1565. **Bugs**: B1548 (a translated track timed for another cut is not checked), B1549 (a row from an older checker stood in for the verdict), B1555 (a cold open placed 2 s late was left uncorrected).

---

## Problem statement

- **Subtitles from another video go unnoticed.** On 2026-11-11 two episodes of one series had their video files swapped on disk. Each file's name-matched subtitles were right for the name and wrong for the picture, and nothing in Pharos could tell. It was found by hand after a viewer noticed.
- **Copies retimed by other tools can be junk.** The same swap fed an outside sync tool the wrong audio, and its `.synced.srt` copies were wrong too. Pharos serves them as readily as good ones.
- **Mistimed subtitles must be fixed by each viewer.** A track early or late by a few seconds, or drifting because it was timed for a 25 fps release, can only be corrected today with the player's subtitle delay, per viewer and per playback, and a drift cannot be corrected at all.

## What the spike showed (2026-11-12, read-only, live aligner)

Twelve dialogue cues per track, each sent with its own times padded by ±2 s, against a decoy (the text of a cue at least 10 min away) in the same window. Four tracks with English audio and English subtitles, and one with Japanese audio and English subtitles.

| Case | Median line score | Range |
|---|---|---|
| Right text, per track | 0.95, 0.95, 0.92, 0.67 | pooled min 0.27 |
| Decoy text | 0.25 pooled | max 0.53 |
| Text from the swapped episode | 0.27 pooled | max 0.37 |
| Japanese audio, English text: right / decoy | 0.175 / 0.154 | no signal |

- A per-track rule separated every track: right tracks had 8-12 of 12 cues at 0.5 or more, decoy and wrong-video runs 0-2. A single cue does not: a right cue scored 0.27 where a decoy scored 0.34.
- Offsets of +3 s and -6 s were found to within 35 ms (5-7 of 7 probes agreeing). A +20 s offset and a 25/23.976 speed ratio were not found, and those tracks then scored at wrong-video levels.
- About 4 s of aligner time per 12-cue request on the GPU, warm.
- The sample is small (4 English tracks, 120 English cues). Thresholds below are starting values to be calibrated (FR-014).

## User stories

1. As a viewer, a subtitle track that is early, late or drifting plays in time without me touching the subtitle delay.
2. As a viewer, a track that does not belong to the video I am watching is marked as such in the track menu, so I pick another one instead of reading the wrong story.
3. As the admin, I can list the items whose subtitles do not fit their video, with the reason, and see when the evidence points at a video file swapped with a sibling episode.
4. As the admin, the check never slows karaoke alignment or playback, and costs no extra RAM worth measuring.
5. As the operator, I can see from one query how many tracks each verdict holds and why, and from one log line why a given track got its verdict.

## Requirements

### Scope of a check

- FR-001. The job checks every text subtitle track of a video item: sidecar files, embedded text streams and downloaded subtitles. Image subtitles (PGS, VobSub) are out of scope.
- FR-002. A track is checked with the aligner only when its language equals the language of the audio stream it would play over (the default audio stream, by ISO 639 code after normalising 639-1/-2 forms) and its text is in the Latin alphabet after accent folding (at least 80% of its letters fold into `a`-`z`). Any other track gets verdict `unknown`, reason `language_mismatch:<sub>/<audio>` or `script:<sub>`, and no correction.
- FR-002a. The coarse search (FR-009) and every aligner request decode the stream the gate reads the language of: the coarse search with `-map 0:<stream_index>`, the aligner request by naming it in `audio_stream`, which the aligner decodes with the same map. A file with no audio stream in its probe sends no `audio_stream`, and the aligner decodes the stream ffmpeg picks. An aligner started without a stream decoder refuses a request that names one (500) rather than scoring other audio, and a request that names one without `"stages": false` is refused (400): the refine stages decode only the default audio, so they could replace a named stream's answer with placements from another track.
- FR-002b. A check's aligner requests ask for scores only (`"stages": false`): the aligner answers from its first pass and runs none of its refine stages (vocal separation, recogniser, emission), so a check never takes the GPU time or memory those stages use for karaoke. The answer's fallback says `not_asked`. A request without `stages` (karaoke) is sent and answered as before.
- FR-003. A track with no language tag takes the audio's language only when the audio is tagged and the track's text passes a cheap stopword test for that language; otherwise `unknown`, reason `language_untagged`.

### Probes

- FR-004. Up to 12 probe cues are picked, spread evenly over the track's span, each with at least 3 alignable words and text unique within the track. Removed first: SDH tags (`[...]`, `(...)` alone on a line), leading speaker labels (`NAME:`), lines with music notes, ASS lines whose style or override tags mark them as signs or songs (positioned, `\pos`/`\move`, or a style named as a sign/song), and cues shorter than 600 ms. A track with fewer than 6 probes left gets `unknown`, reason `too_few_lines:<n>`.
- FR-005. Each probe has a decoy: the text of another probe-eligible cue at least 10 min away (or the farthest one, in a short file), aligned in the probe's window.
- FR-006. The probes of one candidate go to the aligner as one request and their decoys as a second, using the existing `POST /align` contract unchanged (decoys apart, so they do not sway the offset estimate or the probes' lead clamp). A fitting track costs 2 requests; one that reaches stage 2 at most 2 per candidate tried, capped at 8 per track.

### Verdict

- FR-007. Stage 1 sends the probes from their own start, with the end padded by 2 s (a padded start would shift the aligner's offset by the pad), using the aligner's existing offset estimate (±8 s). A track **fits** when the median probe score is at least `T_median` (start 0.45) **or** at least half the probes score `T_line` (start 0.5) or more, **and** the median probe score exceeds the median decoy score by at least `T_margin` (start 0.2).
- FR-008. A track that does not fit in stage 1 goes to stage 2, the wide search, before it may be called wrong:
  - Offsets: a coarse search over ±120 s from a speech-activity match (FR-009), then the probes re-sent at the best candidate.
  - Speed ratios: 25/23.976, 23.976/25, 24/23.976 and 23.976/24, each with its own best offset.
  - Candidates are tried best match first, at most 3 (FR-006's cap of 8 requests), and a ratio-1 offset within the aligner's own ±8 s is not tried again. The first candidate that fits by the FR-007 rule wins, and no later one is sent.
- FR-009. The coarse search does not use the aligner. It decodes the audio once at 8 kHz mono on the CPU in the background-IO pool, marks 100 ms frames as speech by energy and zero-crossing rate, and slides the track's cue on/off pattern against it (per ratio), keeping the 3 best offsets by correlation. It holds at most the speech bitmap (about 30 KB for 45 min), never the audio.
- FR-010. Verdicts, with their reason carrying the numbers:
  - `fits`: stage 1 fits with an aligner offset under 400 ms (the aligner's negligible shift). Reason `median=<s> decoy=<d> hits=<k>/<n>`.
  - `retimed`: a stage-1 offset of 400 ms or more, or any stage-2 candidate, fits. Reason adds `offset_ms=<o> ratio=<r>`.
  - `wrong_video`: neither stage fits, and the stage-2 best candidate's median is within `T_margin` of its decoys. Reason as `fits`, from the best candidate.
  - `segmented`: some probes fit at one offset and others at another (two or more probes each, offsets more than 2 s apart). Reported only; no correction in this version. Reason lists the offsets.
  - `unknown`: FR-002, FR-003, FR-004, an aligner error or timeout that has used up its retries (FR-015a), a stage-2 best that is neither fitting nor decoy-level, no coarse match better than chance (`inconclusive no_candidates`), or a failed coarse decode (`inconclusive coarse_error:<error>`, not retried: a file ffmpeg cannot decode now will not decode in an hour).
- FR-011. A `wrong_video` track of an episode is checked once more against the audio of the previous and next episodes of the same season (stage 1 only). When it fits one of them, the reason adds `fits_sibling=<item id>`, and the admin list says the video file looks like that episode's. No file or metadata is changed.
- FR-011a. Flagged tracks (`wrong_video`, `segmented`) are listed on a Manage tab, "Subtitle check", with the item, track, verdict, reason and a link to the item; an entry leaves the list when a re-check after a file change no longer flags it. Each finished backfill pass that flagged anything adds one Activity entry with the counts (for example "Subtitle check: 3 possible swapped files, 5 tracks that don't fit"), never one entry per track (Alison, 2026-11-12T19:19Z).

### Serving the correction

- FR-012. A `retimed` track is served with the correction applied: each cue's start and end become `start * ratio + offset`, for SRT, WebVTT and ASS output, both for sidecars and embedded streams. The player's own subtitle delay applies on top, unchanged. A query flag `?raw=1` serves the uncorrected track.
- FR-013. The track list names a corrected track with a suffix ("(synced)") and a `wrong_video` track with "(may not match this video)". The track stays selectable. Default track selection skips `wrong_video` tracks when another track of the same language exists.

### Calibration

- FR-014. Thresholds are config values (`[subtitle_check]` `median`, `line`, `margin`) with the starting values above. Every check logs every probe and decoy score, so the thresholds can be recalibrated by query over the library before the verdicts are surfaced in the UI. Surfacing (FR-013 marks and FR-012 serving) is behind `[subtitle_check].apply`, default `false`, until a calibration run over at least 50 tracks with known answers shows no `wrong_video` verdict on a right track.

### Scheduling and cost

- FR-015. The job runs in the mould of the styling job: after a warm-up and the background leader, passes over the library, one track at a time; a row per item and track source keyed by the video's and sidecar's mtime and size and a `CHECK_VERSION`, so each track is checked once and again only when a file or the check changes.
- FR-015a. An aligner error or timeout is not a result about the file. That check stores no verdict row, only an attempt count and a retry time: it is tried again on a later pass at least 1 h later (as the karaoke queue's `RETRY_AFTER`), up to 3 attempts, and only then stored as `unknown`, reason `aligner_error:<last error>`, until a file or `CHECK_VERSION` changes. While the aligner's `/healthz` fails, the job pauses instead of spending attempts. The FR-002, FR-003 and FR-004 outcomes depend only on the files and are stored as final at once.
- FR-016. Karaoke first: the job sends no request while a karaoke alignment is queued or running in the server's align queue, and never more than one at a time. It also starts no item while the transcode scheduler has jobs queued (as the styling job does, V34).
- FR-016a. The backfill orders film libraries before TV libraries (Alison, 2026-11-12T19:15Z), and other video libraries last.
- FR-017. An item a viewer opens is put ahead of the backfill (a small deduped FIFO, as the styling job's on-demand queue).
- FR-018. Without `[lyrics].aligner_url` the job does not run; tracks have no row and are served as today.

### Observability

- FR-019. `pharos_subtitle_check_total{verdict,reason_class,stage}` counts every finished check. `reason_class` is a bounded `label()` (`fits`, `offset`, `ratio`, `decoy_level`, `segmented`, `language_mismatch`, `script`, `language_untagged`, `too_few_lines`, `aligner_error`, `inconclusive`, and `not_searched`, which only rows from before stage 2 carry). `stage` is `gate` (decided from the files, FR-002 to FR-004), `1` or `2`.
- FR-020. One log line per track, `subtitle check`, with the item id, track source and index, languages, verdict, the full reason, every probe and decoy score, the offset and ratio tried at each stage, aligner time and coarse-search time. Success and failure carry the same fields (ODD symmetry).
- FR-021. `pharos_subtitle_check_aligner_seconds` (histogram) records aligner time per check.
- FR-022. Karaoke contention needs a signal that does not exist today: `pharos_lyrics_align_wait_seconds` (histogram, no labels, buckets up to 1 h) records each karaoke job's time from queued to sent to the aligner. It ships first, on its own, so SC-003 has a baseline from before the job runs. It cannot see a karaoke request that is sent at once but then waits inside the aligner behind a check request (039 R5), so SC-003 also reads the existing `first_line_ms` field of the `lyrics: aligned` log line (queue to first timed line, which includes that wait). `first_line_ms` is only set when the aligner streams its answer (ADR-0121); a whole-JSON answer leaves it out, and `eta.actual_ms` cannot stand in because it includes the job's own compute. So SC-003, and with it `[subtitle_check].apply`, needs a streaming aligner; with a whole-JSON aligner the contention is unmeasured and the job stays log-only.

### Timing without the language (added 2026-12-02)

Found on a live episode (Alison, 2026-12-02T17:48Z): an English sidecar on Japanese audio, timed for a cut without the 90 s opening song, was 2 s off before the opening and 92.4 s off after it. FR-002 stopped the check at the language gate, so nothing flagged it, and one offset could not have fixed it.

- FR-023. A track the language gate stops (`language_mismatch`, `script`, `language_untagged`) or that has too few probes (FR-004) gets a timing-only check instead of an `unknown` verdict. It never calls the aligner. Its spoken cues (`probes::timing_cues`: the FR-004 sign, song and music removals, but no word minimum; a style name is split into words at punctuation and at a lower-to-upper case change, so `opBaixo` and `OPBaixo` read as `op` + `baixo`, and `end` is a song word; and a style whose 6 or more lines all start within 120 s, while another style's lines span more than half the track, is a song sung under its own name and is left out) are placed against a reference with `pharos_subs::check::piecewise`. A speech decode failure is retried like an aligner failure (FR-015a) and, once attempts run out, ends as `no_timing_match` with the error:
  - the **reference track**: an embedded text track of the same file, other than the one checked, with at least 50 spoken cues, taken as in sync because it was muxed with the video (the release's own track). When there are several, the one with the most cues. Its cues go through the same removals: a song or sign track follows the music or the picture, not the speech;
  - else the **speech map** of the audio stream the gate reads (FR-009).
- FR-024. The placement is a list of pieces, each a run of consecutive cues with one offset (`video = sub * ratio + offset`), at one ratio (1 or a FR-008 ratio, kept only when it beats ratio 1 by 20%) for the whole track, offsets within ±300 s. References are dense (an in-sync track covers about 70% of a dialogue-heavy episode; the speech map as much, with music under it), so a few cues line up with chance somewhere about as well as at their true offset; the search therefore works from the whole track down. The candidates are the whole track's 3 best offsets and 0 (the cues' own times). A Viterbi pass picks one per cue, charging 11 standard deviations of a cue's score for each change; each piece of at least 8 cues is then searched on its own, and its best offset joins the candidates when it is at least twice its runner-up, for up to 3 passes. Each piece's offset is refined to the 100 ms frame within ±2.5 s, and its prominence is its lift over the best offset at least 3 s away in its own ±300 s scan (not over the other candidates: a long stretch of an in-sync track can beat a wrong candidate twice over and still not stand out). Then, while a piece is weak (under 8 cues or under `T_prominence`), the weakest such piece's candidate is dropped and the pass rerun, unless that candidate is the whole track's best, 0, or the offset of a strong piece; the next weak piece is tried when the weakest cannot be dropped. Scores are in frames (cue frames on the reference beyond chance), so a long line counts for more than a short one.
- FR-025. Verdict of a timing-only check, by prominence (a lift over its runner-up's):
  - `unknown`, reason `no_timing_match`, when nothing is placed or the whole track's best offset is less than `T_prominence` (start 2.0, for both references) times the best lift anywhere else in ±300 s (at least 3 s away), unless the track splits into two or more pieces that each have at least 8 cues and `T_prominence` in their own scan (a cut near the middle makes each half the other's runner-up for the whole track). On the calibration episode (2026-12-02) the right placement stood out 3.5 times against the in-sync track and 7 times against speech; another episode's track 1.07 times.
  - A weak piece whose offset is within 2.5 s of 0 is kept at its own times (offset 0, flagged `kept` in the reason) and is not judged, at ratio 1 only (at another ratio offset 0 still moves it): a short cold open lands near its own times and need not stand out against its own scan. Unless the line starts confirm it (FR-035).
  - `fits`: one piece, ratio 1, offset within 500 ms.
  - `retimed`: every piece has at least 8 cues, a prominence of at least `T_prominence` (its own scan, FR-024), and starts no earlier than the last cue of the piece before it. The reason names each piece by the subtitle time of its first cue: `pieces=2 ref=track:<index> ratio=1.000000 [3.2s:+2.0s n=15 0.417/0.000, 62.1s:+92.4s n=352 0.408/0.117]`.
  - else `unknown`, reason `weak_pieces:<smallest cues>/x<smallest prominence>` (`out_of_order` when a piece crosses the one before).
  The stage is `timing` in FR-019's metric (a fourth bounded value), and the reason classes add `pieces`, `no_timing_match` and `weak_pieces`.
- FR-026. A row stores the pieces as JSON (`pieces_json`: `[{"from_ms":0,"offset_ms":2000}, ...]`, keyed by the subtitle time of each piece's first placed cue, plus the ratio in `ratio`), migration 0083. A one-piece `retimed` row also fills `offset_ms` as before.
- FR-027. FR-012 serving applies a piecewise correction cue by cue: a cue starting at subtitle time `t` takes the offset of the last piece with `from_ms <= t` (the first piece for earlier cues), so sign and song cues the search left out move with the lines around them. `[subtitle_check].apply_reference` (default `true`: the reference is the video's own timing) turns serving on for corrections against a reference track, separately from those against speech or the aligner (`apply`, default `false` until calibrated, FR-014); the owner chose this split on 2026-12-02. `?raw=1` (FR-012) serves any of these routes uncorrected. A correction is served only for the file the route read (a sidecar added or removed between the read and the lookup counts as `stale`; the styled track's correction must be for the sidecar signature it was made from; two sidecars of one item sharing a file name in different folders share a key and are served as read, `ambiguous`), and only while its row is current for the files on disk (the video's and the sidecar's mtime and size) and its verdict is `retimed`. The WebVTT, SRT, ASS, track-events (`stream.js`) and styled ASS routes rewrite the served text's timing lines only (`pharos_subs::check::serve`: the first `-->` line of each SRT or WebVTT cue block, so a payload line that looks like timing stays text; ASS only when the body opens with a section header and has an `[Events]` line; ASS `Dialogue:` Start and End by the `[Events]` Format line; text, styling and cue settings untouched; a body that is not UTF-8 passes through). The styled track takes the correction of the track it was built from; the HLS subtitle playlist points at the WebVTT route. Every decision counts as `pharos_subtitle_correction_total{outcome,route}` (`applied`, `raw`, `ambiguous`, `off`, `not_checked`, `stale`, `no_correction`, `not_trusted`, `store_error`), and an applied one logs `subtitle correction applied` with its pieces. Text burned into video by the transcoder reads the file directly and is not corrected yet.
- FR-028. FR-020's log line for a timing-only check carries the reference (`track:<index>` or `speech`), the whole track's best offset, lift and runner-up, and every piece with its first cue time, cue count, offset, lift and runner-up; a failure carries the same fields.
- FR-029. A film or episode a viewer opens (the native detail request, as spec 028 queues styling) is queued for the check ahead of the library pass: the job checks every queued item with tracks due before its next backfill track and while idle between passes, and the pass then skips it. The queue dedupes and holds at most 256 items; a request past that is dropped, as the pass reaches every item anyway. The queue is per replica and only the background leader runs the check, so the priority holds on the leading replica; a request a follower receives waits in that follower's queue until it leads, and the leader's pass still reaches the item. Each queued item counts in `pharos_subtitle_check_on_demand_total{outcome}` (`checked` when it had tracks due, `current` when not, `unreadable` when its item, check rows or video could not be read) and logs `subtitle check: on-demand item` with its due track count; an unreadable item is not marked done, so the pass still checks it.

### Showing and applying the check in the player (added 2026-12-04)

Found live 2026-12-04: the on-open check (FR-029) finished 17 s after the player had fetched the episode's subtitles, which are fetched once, so the first open played the track uncorrected. Alison chose that the player reloads the subtitles when the check ends, shows that a check is running, and confirms in the subtitles menu once it has run.

- FR-030. The native track list carries a timing state for each text subtitle track, from the same lookup that serves the correction (FR-027), so what the menu says is what is served: `checking` (no current row and the video is queued or being checked), `retimed` (a current row whose correction the policy applies), `checked` (a current row with nothing to apply, or one whose correction the policy leaves off), `unchecked` (anything else, including the check being off). A track a server cannot check (image, burned) is `unchecked`. The state also carries the track's timing generation (FR-034).
- FR-031. A video with a `checking` track is polled for its states while it plays: every 2 s for the first 30 s, then every 10 s, until no track is `checking` or the video closes (a slow speech check can take minutes; the poll never ends the check). Each poll counts in `pharos_subtitle_timing_poll_total{state}` with the worst state it saw (`checking`, `retimed`, `checked`, `unchecked`).
- FR-032. When the track on screen goes from `checking` to `retimed`, or its timing generation changes while it is `retimed`, the player fetches that track's script again and swaps it in place: playback does not restart, the cue on screen is redrawn at its corrected time, and the swap logs `pharos: subtitle retimed track=<index> generation=<g>`. A track that ends `checked` or `unchecked` is left as it is, and one whose retime is withdrawn (`retimed` to `checked`) is fetched again without `g`. The player never asks for `?raw=1`, so it has nothing to swap there.
- FR-033. The subtitles menu shows the state of the track on screen as one subtle line under the list, not focusable and with no change to the menu's size: `Checking timing…` while `checking`, `Timing checked` for `checked`, `Timing checked · retimed` for `retimed`, and nothing for `unchecked`. It is the same on the web, TV and phone players, which share one view; the Kobo app is out of scope here.
- FR-034. Every text track's timing state carries a **timing generation**, `<G>.<checked_at>-<h>`: `G` is `TIMING_GENERATION`, a number in the code that a change to how subtitles are retimed raises by one (it starts at 1), `checked_at` is the current row's check time and `h` a hash of what the row decided, so two checks in one second that store different corrections differ (`0` with no row). A current row the policy leaves off still reports `checked`; a video with an edition selected reports no timing. A player keeps the generation each track's script was fetched under and fetches it again when the generation differs, so raising `G` makes every player reload every track once, and a redone check does so for its own track. The URLs of a `retimed` track carry `g=<generation>`, so a browser or offline copy keyed on the URL is a new entry too. A copy kept for offline playback is not refreshed by this feature: it plays as it was kept (offline playback reports every track `unchecked`), and a viewer who wants the retimed track downloads the video again. The server counts a request carrying an older generation than the track's current one in `pharos_subtitle_timing_stale_request_total{route}`; it still serves the current correction.

## Non-goals

- Retiming each line on its own (as karaoke does for songs). A constant offset and a speed ratio cover the common cases at about a fifteenth of the cost.
- FR-035. A weak piece near its own times is confirmed by **line starts** when coverage cannot tell it from no shift (dense dialogue covers about as much at +2 s as at 0). A piece's onset score is how many of its cue starts land within 300 ms of the start of a run of reference frames, at its offset and at 0 (`Piece.onset`). A piece with at least 8 cues, a non-zero offset, at least 40% of its cue starts on line starts at its offset and at least three times as many as at 0 (at least one) is **confirmed**: it is served at its offset, not kept, it counts as judged and does not lower the placement's weakest prominence, and the reason names it `onset=<hits>/<cues>`. Found live 2026-12-05: a cold open of 23 cues found at +2.0 s with coverage 0.229 against a runner-up 0.209 was kept at +0.0 s, and 13 of its starts hit at +2.0 s against 3 at 0. Check version 4 redoes the version-3 rows that kept a piece (their reason has ` kept`); every other version-3 row stays current.
- Correcting `segmented` tracks found by the aligner stages (a different cut, removed ad breaks). Superseded for timing-only checks by FR-024/FR-025, which correct a different cut piece by piece.
- Checking translated subtitles' words. Their timing is checked by FR-023.
- Non-Latin same-language tracks (needs a romaniser in the aligner).
- Writing any media file or sidecar, or renaming swapped videos.

## Success criteria

- SC-001. On a calibration set of at least 50 tracks with known answers, no right track gets `wrong_video`, and every known swapped or wrong track gets `wrong_video` or `unknown`.
- SC-002. A track shifted by any offset within ±120 s, or timed at 25 fps for a 23.976 fps video, gets `retimed` and plays within 100 ms of the right times (median over its probes).
- SC-003. Karaoke waits do not rise while the backfill runs: neither the p95 of `pharos_lyrics_align_wait_seconds` (server queue) nor the p95 of `first_line_ms` from `lyrics: aligned` (queue to first timed line, including any wait inside the aligner) against the week before the job ran.
- SC-004. Aligner time per checked track is at most 12 s at p95 on the GPU; server RSS rises by no more than 20 MB while the job runs.

## Open questions

None open. Decided 2026-11-12: films first (FR-016a); flagged tracks go to the admin list, with one Activity entry per pass (FR-011a).
