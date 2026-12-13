# ADR-0166: Burned subtitles take the served timing correction

- **Status:** Accepted
- **Date:** 2026-12-13T22:00:00Z
- **Deciders:** Alison Jenkins (chose 2026-12-02 to serve corrections automatically when an in-sync track agrees, ADR-0163; asked 2026-12-13 for corrected timings to be served; the burn path was found then and built as its follow-up)

## Context

ADR-0163 serves a subtitle track's stored timing correction from the text
routes (WebVTT, SRT, ASS, track events, styled ASS) when an in-sync embedded
track placed it. A client that cannot draw a text or ASS track itself gets it
burned into the video instead. The burn hands libass the track's extracted
`.ass` script from the subtitle cache (or the source file), so it drew the
track as it is: the same track was in time on one client and out of time on
another (B1557).

Burned segments are cached on disk under a name built from their identity
(`SegmentIdentity`), and served `immutable` for a year, so a browser keeps
them by URL. A change to what a burn draws must therefore change both the
cache name and the URL, or old bytes keep being served.

## Decision

We will draw a burned text subtitle with the correction the text routes
serve (spec 040 FR-035, V1568):

- The segment handler looks the correction up with the same lookup and
  policy as the text routes (`subtitle_correction::lookup`), so speech and
  aligner corrections still wait for `[subtitle_check].apply`.
- The track's `.ass` script is rewritten by `pharos_subs::check::serve` into
  a file of its own in the subtitle cache (`SubtitleKind::RetimedAss`, named
  by the correction's stamp: a hash of its ratio and pieces). libass reads
  that file; the script is untouched.
- `SegmentOpts.burn_subtitle_timing` carries the stamp, and a segment that
  draws the subtitle with it is cached as `..._t<stamp>.ts`. No stamp adds
  nothing, so every existing segment keeps its name.
- The variant playlists add `bt=<stamp>` to segment and init URLs when the
  request's `SubtitleStreamIndex` names an embedded track with a served
  correction. The segment handlers look the correction up again; a burned
  segment whose `bt=` is not the stamp it drew is served `no-store` with no
  ETag, so a URL is only ever held `immutable` with the timing it names.
- Every burned segment counts in
  `pharos_subtitle_correction_total{outcome,route="burn"}`, with `unservable`
  for a trusted correction the burn could not draw.

## Consequences

- A retimed track looks the same burned or drawn by the client.
- A retime re-encodes that track's burned segments once (new cache name),
  and the old ones age out of the cache.
- The segment path does one more correction lookup per burned text segment
  (a sidecar scan, a store read and two stats), the same work a text route
  does per request.
- A retime that lands mid-playback changes the bytes of later segments at
  once; until the next playlist fetch their URLs still name the old stamp,
  so those segments go out `no-store` rather than `immutable`.
- Image subtitles are not checked and still burn as they are.

## Alternatives considered

- **Correct the subtitle timeline inside the filter graph** (offset the
  `setpts` sandwich per piece). Only one offset fits a filter, and a
  piecewise correction would need a graph per piece.
- **Put the stamp in the URL only and read it in the segment handler.** The
  server would then trust a client-held value for what it draws and caches;
  looking it up again keeps the cache honest.
- **No `bt=` in URLs.** A browser that played the track before a retime
  would keep drawing the old timing from its cache for a year.

## References

- spec 040 FR-027, FR-034, FR-035; V1553, V1568; B1557.
- ADR-0163 (serving corrections).
