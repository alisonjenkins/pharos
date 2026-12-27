# What Cobalt gives the Kobo app (T051-500, T051-508)

Read from Cobalt's source at the commit `kobo/cobalt.env` pins
(5ac30a46), with `kobo/cobalt.patch` applied, on 2026-12-21. Not yet seen
on a device; a look on the reader at the next install would confirm it, so
T051-500 and T051-508 stay open until then.

## Audiobooks (FR-503)

The SDK's `AudioPlayer` (`crates/kobo-sdk/src/audio.rs`) is a player an app
embeds, and the app already uses it (`AudioPlayer::stream`). It draws its
own screen with:

- speed: 75 %, 100 % and 125 % presets plus finer steps, clamped;
- sleep timer: off, 15, 30, 45 or 60 minutes, or the end of the chapter;
- chapter list, previous and next chapter;
- 30 s skips, and a Bluetooth headphones picker.

So nothing the web audiobook controls offer is missing (T051-504 closes
with no code). The app can also read position, duration and chapters and
set speed itself.

## Highlights, notes and bookmarks (FR-905)

The reader the app embeds (`kobo-read`, shown by `kobo-bookview`) keeps per
book: bookmarks (`toggle_bookmark`, `bookmarks`), paragraph highlights
(`toggle_highlight`, `highlights`) and range annotations with a note
(`create_annotation`, `annotate`, `edit_annotation_note`,
`remove_annotation`, `annotations`, at most 2048), plus search in the book
(`search`, at most 256 results). All of it lives in the book's `Memory`,
which encodes and decodes and which the app already stores on its shelf
record. Nothing sends it anywhere, so syncing it with the account is the
app's work: read `Memory` and post it.

So the Kobo side of T051-507 is in scope.

## Comics (FR-501)

The app's page reader (`ShelfComic`, from the patch) opens a CBZ off the
card. It takes PNG and JPEG pages only, at most 4 MiB a page and 2048
entries; no CBR. The server's `pages=pictures` copy meets all of that for
CBZ, CBT and CB7; a CBR the server cannot read either (no RAR reader), so it
stays refused (T051-509).

## Search (FR-502)

`kobo_sdk::keyboard::TextEntry` asks the runtime for its keyboard, and
`ScreenBuilder::text_entry` puts a field on a screen.
