# ADR-0170: Extras are stored rows owned by a folder, hidden from every listing

- **Status:** Accepted
- **Date:** 2026-12-21T09:30:00Z
- **Deciders:** Alison (FR-906 approved 2026-12-13), Claude

## Context

Spec 051 FR-906: videos that sit beside a film or show as extras (trailers,
featurettes, deleted scenes, interviews) are listed on its title page under
"Extras" and play in the same player, and never appear in rails, Next Up or
search results by default. Before this, a film's `trailer.mkv` was stored as a
film of its own, a show's `Extras/` folder was stored as season-0 specials
(B1591), and `/Items/{id}/SpecialFeatures` and `/LocalTrailers` answered empty.

An extra needs everything an item has to play (probe, tracks, trickplay,
stream routes), so it has to be a `media_items` row. What makes it different is
where it may be listed and who may see it. Adding a fifth `MediaKind` would
put an extra through the 2026-07 kind audit again (226 `MediaKind::Movie`
sites, most of them predicates the compiler cannot point at).

## Decision

We will store an extra as an ordinary video row (kind `Movie`, no series) with
three nullable columns (migration 0088): `extra_type` (the `ExtraKind` token),
`extra_owner` (the owner's folder) and `extra_owner_stem` (the film's file stem
when the extra's name says which film).

- **Classification (V1607)** is a pure function of the path in
  `pharos-scanner::extras`: a video under a folder named for a kind of extra
  (`Trailers`, `Featurettes`, `Behind The Scenes`, `Deleted Scenes`,
  `Interviews`, `Scenes`, `Shorts`, `Other`, `Extras`, `Bonus`,
  `Special Features`, `<Show> Extras`) whose parent holds a video, a season
  folder or `tvshow.nfo`; or a name ending `-trailer`, `.featurette`,
  `_interview` and the like (Jellyfin's suffixes, `-`/`.`/`_` only, never a
  space), or named just `trailer`, unless it carries an episode number. The
  owner is the show folder for a show, else the folder the film sits in.
- **Owner by folder, not id**: a file can be classified before its film has a
  row, and a re-id of the film keeps its extras. A film's extras are those in
  its folder named after it, plus those naming no film when the folder holds
  one film only.
- **Hidden by default (V1606)**: the store's query builder always adds
  `extra_type IS NULL` unless the query names its items by id or asks for one
  owner's extras (`MediaFilters::extras_of`); search, entity counts, resume,
  online matching and ratings lookups leave extras out; the browse cache and
  DLNA drop them. `list()` keeps them, for the backfills.
- **Access by owner (V1608)**: an extra carries no rating or tags, so the
  parental cap and tag lists judge it by the film it is named after, or by
  anything in its owner folder (`ItemHidden::OwnerHidden`).
- **Existing rows** are reclassified by a start-up pass on the background
  leader (`extras_backfill`), because the incremental scan skips unchanged
  files and a probe-version bump would re-probe every video.
- **Wire**: Jellyfin `SpecialFeatures` / `LocalTrailers` (bare arrays, with
  `ExtraType`); native `ItemDetail.extras @15 :List(Extra)` (schema 60, queue
  may renumber), an older client ignores it.

## Consequences

- No listing can show an extra by forgetting a filter: the default hides it.
  A new SQL that reads `media_items` directly for a user-facing list has to add
  `extra_type IS NULL` itself; the conformance test covers the shared builder,
  search and matching.
- A restricted viewer's check on an extra costs one more read (the row) and one
  owner query; an unrestricted viewer's costs nothing.
- An extra-named folder at the top of a library (a library called `Shorts`)
  is not an extras folder: the folder rule looks only strictly below the
  library root, in the scanner and in the backfill alike.
- Whether a video is an extra depends on the files beside it (a film added to
  or removed from its folder), not on its own bytes, so the scan checks an
  unchanged video's classification before skipping it
  (`pharos_scan_reprobe_total{reason="extra_changed"}`); that check lists a
  folder only when an extras-named folder sits above the video.
- **Rollback.** Migration 0088 and the start-up backfill change existing
  rows in place (an episode in an extras folder becomes a film with no series
  or episode number, and its unlocked title becomes the extra's), with no
  before-image. A binary from before 0088 refuses to open a database that has
  it, so rolling the binary back is not a recovery path on its own. The
  recovery path is restoring the database from a backup taken before the
  upgrade: on the Postgres deployment, a CloudNativePG restore or
  point-in-time recovery to before the upgrade (ADR-0015); on SQLite, the
  database file copied while the server was stopped. Rolling forward is the
  other path: every column the backfill writes is derived from the files, so
  a fixed binary rebuilds them with `pharos scan --force`. A before-image
  table and restore command were judged out of proportion for data the files
  can rebuild.
- A stored extra whose path no longer names one is logged
  (`pharos_extras_backfill_total{verdict="stale"}`) and left for a full rescan.

## Alternatives considered

- **A new `MediaKind::Extra`**: the strongest guarantee on paper, but it
  reopens the kind audit across the server and UI for a set of rows that play
  exactly like films.
- **An `extras` link table keyed by owner id**: needs the owner's row first,
  breaks when the film is re-identified, and every listing still needs a
  NOT EXISTS against it.
- **Re-probing to reclassify**: correct but re-reads every video over NFS.

## References

- specs/051-ux-round-3/spec.md FR-906; tasks.md T051-904.
- B1591, V1606, V1607, V1608 in specs/001-pharos-baseline.
