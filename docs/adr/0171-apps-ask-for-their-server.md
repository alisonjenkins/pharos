# ADR-0171: The phone, TV and Kobo apps ask for their server

- **Status:** Accepted
- **Date:** 2026-12-21T10:00:00Z
- **Deciders:** Alison Jenkins (spec 051 FR-901, Kobo keyboard choice 2026-12-21), Claude

## Context

The phone, TV and Kobo apps were tied to one server when they were built
(`PHAROS_TV_SERVER`, `PHAROS_KOBO_SERVER`), with a compiled-in fallback
address when the variable was unset. Anyone else running Pharos had to
rebuild the apps to use them. Spec 051 FR-901 asks each app to ask for an
address on first launch and to let the owner change it later.

Two facts shaped the design. The phone and TV keep video downloads and a
music cache keyed by the server's item ids, so ids from one server must
never be served for another. The Kobo app runs on Cobalt, which has no
text input of its own in the app, but Cobalt's runtime draws a keyboard for
a `TextEntry` (protocol 16) with an address layout.

## Decision

We will drop every compiled-in fallback address. Each app uses, in order:
the address it stored, else the one its build names, else none. With none
it shows an address screen before sign-in.

- Only an `https://` address with a host is taken (no query, fragment,
  user-info or whitespace; a trailing `/` is dropped). A refused address
  stays on the screen with its reason.
- The build scripts (`scripts/android-apk.sh`,
  `scripts/android-phone-apk.sh`, `kobo/build.sh`) and `nix build .#kobo`
  name the owner's server by default, so the owner's builds behave as
  before. An explicitly empty value builds an app that asks.
- Changing server needs a confirm, and signs out first.
  - Phone and TV: Settings › Account › Change server. The video
    downloads and the music cache are marked for removal, the process
    exits, and the next start removes them before either store opens. The
    car service in the same process reads the same stored address and, with
    none, publishes no library.
  - Kobo: the ⋯ menu › Change server. Audio stops, the change is saved,
    and the address screen opens. The shelf's downloaded books and their
    record are removed when the next address is kept, before it is saved,
    so a restart part way through asks again and loses nothing it has not
    marked; an index that cannot be read holds the change.
    The address is typed on Cobalt's runtime keyboard (`TextEntry`,
    address layout); a build-named server is offered as a one-tap choice.
- A change that cannot be marked changes nothing.

## Consequences

- Anyone can install the published apps and point them at their own
  server; the owner's builds need no typing.
- Restarting the process on change (phone/TV) is blunt but avoids
  threading a server swap through every store and the car service.
- On the Kobo, keeping the next address waits for the book record to be
  read and emptied; a record that cannot be read holds the change on the
  address screen until a later try reads it, so no old book is ever served
  under the new server's ids.
- A phone or TV that an older build ran on its compiled-in server, with no
  address stored, is treated as a server change on its first start with a
  build that names none: its downloads go before the stores open, and its
  sign-in goes when the first address is kept.
- Changing server costs every download, by design.

## Alternatives considered

- Keep the apps fixed at build time: simplest, but only the owner can use
  them.
- A server file the owner copies onto the Kobo's storage: no typing, but a
  second way to configure one app; Cobalt's keyboard made it unnecessary.
- Keep downloads across a change, keyed by server: more storage logic for a
  rare action.

## References

- specs/051-ux-round-3/spec.md FR-901, tasks T051-900.
- Invariants V1609–V1611.
- ADR-0136 (the Kobo app on Cobalt).
