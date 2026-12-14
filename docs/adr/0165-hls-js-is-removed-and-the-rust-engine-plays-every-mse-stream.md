# ADR-0165: hls.js is removed and the Rust engine plays every MSE stream

- **Status:** Accepted
- **Date:** 2026-12-13T21:25:00Z
- **Deciders:** Alison Jenkins
- **Supersedes:** ADR-0035, ADR-0151, and ADR-0152 in part (its Android default and hls.js stand-in; the engine still runs in the page as ADR-0152 decided).

## Context

ADR-0151 made the Rust HLS engine (spec 031, ADR-0071) the default on the
web and kept the vendored hls.js (ADR-0035) for one release as the way back:
a Playback setting ("hls.js (older)"), the `?engine=hlsjs` override, and a
hand-back from the Rust engine for a stream it would not play. The Android
apps kept hls.js as their default (`tv_page::DEFAULT_MSE_ENGINE`) until the
engine had played on a device. ADR-0151 planned the removal once the Android
default switched and nothing needed the way back.

Since then the web has played on the Rust engine for three weeks. Web
clients always get fMP4, and the hand-back is only reachable for a stream
shape the server does not make for them (live, encrypted, byte-range, MPEG-TS)
or a codec the browser refuses, where hls.js fails too. Keeping two engines
costs a 624 KB script in the Android APKs and the web bundle's vendor folder,
two Android players, a second set of telemetry labels and a setting most
people never read.

The Rust engine has not yet been watched on a TV or a phone with it as the
default (the T031-18 device check). That play is this change's merge gate.

## Decision

We will delete hls.js and play every Media Source Extensions stream with the
Rust engine, on the web and in the Android apps:

- `Engine` has no `HlsJs` and there is no `MseEngine`, Playback setting,
  stored choice (`pharos.player.engine` is ignored) or `?engine=` override.
  `choose_engine` picks native HLS where the browser has it, else the Rust
  engine where MSE exists, else `Unsupported` (V1506).
- The Android WebView's own HLS is stood in for by the Rust engine, not
  hls.js (`tv_page::hls_engine_used`, `cause=android`), so every Android HLS
  play is the Rust engine.
- A stream the Rust engine refuses (`HlsRefusal`: `unsupported_tag`,
  `not_fmp4`, `live`, `codec`, `no_variant`) is a plain `Unplayable`
  playback error that logs and reports its cause and the offending value
  (`pharos: playback error engine=rust type=unplayable cause=… value=…`,
  V1567). Nothing takes it over.
- The vendored `hls.min.js` and its licence leave the repository, the web
  bundle (`flake.nix`) and the Android build (`include_str!`). A kept video
  no longer fetches a player script to play offline: the engine is part of
  the app's own wasm, which the shell already keeps.
- The verdict line keeps its shape: `pharos: playback engine=rust
  reason=default`, or `reason=fallback cause=<platform> asked=<engine>` when
  the platform substitutes. The `asked_by` field is gone.

## Consequences

- One HLS engine to maintain, test and instrument. The Android APKs and the
  web bundle each lose the 624 KB script; the Android page no longer
  evaluates it on the first play.
- No way back on a device: a regression in the Rust engine reaches everyone
  and has to be fixed forward. Before this change, the query
  `{namespace="pharos"} |= "client event" |= "mode=\"hlsjs\""` showed who still
  played hls.js; after it, `{namespace="pharos"} |= "client event" |=
  "type=\"unplayable\""` shows each refused stream with its cause and value.
- Android plays the copy surface (spec 041, `caps.copy_surface`) through the
  Rust engine. Its ABR only switches between renditions cut on the same
  segment grid (`same_grid`), so where a copy variant's keyframe grid differs
  from the encoded rungs the engine stays on its rendition and logs
  `pharos: abr rung skipped … reason=grid`, where hls.js switched by time.
- TV, phone and Safari performance of the engine are still not measured
  against hls.js; after this change they can only be measured against
  earlier builds of the engine.

## Alternatives considered

- **Flip only the Android default and keep hls.js one more release.**
  Rejected: ADR-0151 already gave the web that release, and the Android apps
  carry the script whether or not it plays.
- **Keep the hand-back for live or encrypted streams.** Rejected: the server
  makes neither for these clients, and hls.js could not play a codec the
  browser refuses either.

## References

- spec 031 (`specs/031-rust-hls-engine/`), T031-49.
- ADR-0035, ADR-0071, ADR-0151, ADR-0152.
- `crates/pharos-ui/src/native/playback.rs` (`choose_engine`, `HlsRefusal`),
  `hls_web.rs` (`refuse`), `tv_page.rs` (`hls_engine_used`).
