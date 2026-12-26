# ADR-0169: A user signs out their own devices, one at a time or all others

- **Status:** Proposed
- **Date:** 2026-12-21T09:00:00Z
- **Deciders:** Alison Jenkins (approved every gap of the 2026-12-13 UX audit, spec 051 G8, on 2026-12-13T21:18Z)

## Context

A Pharos account is used from browsers, TVs, a phone and e-readers, and the
server is reachable from the internet. Until now a user could end only their
own session (Sign out) or, by changing their password, every other one. An
admin could delete a device from Manage → Devices. A user who left a session
on a friend's TV, or lost a phone, had no way to end that one session, and
Settings → Devices listed devices by an opaque id with nothing to tell them
apart.

Every sign-in already issues a token for a fresh device id
(`pharos-web-<uuid>`, `pharos-native-<uuid>`, or a Jellyfin client's own), and
the server already revokes by device (`revoke_tokens_by_device`), revokes all
but one (`revoke_sessions_except`, which spares API keys), cascades a
session's child tokens (B543), and announces a revocation so open native
connections re-check at once (T025).

## Decision

We will let a signed-in user sign out any of their other devices, or all of
them, from Settings → Devices, over the native API:

- `Session.signOutDevice(deviceId)` revokes every token **of the caller's own
  account** on that device. It refuses the caller's own device (that is
  `logout`), and answers `notFound` for an API key, another user's device, or a
  device with no live sign-in, so the call reveals nothing about other
  accounts.
- `Session.signOutOtherDevices()` revokes every session token of the account
  but the caller's, sparing API keys (the same rule as a password change) and
  the caller's own media and manage tokens, and answers how many devices went.
- Both go through the existing revoke paths, so media tokens go with their
  parent in the same statement. The count, the metric and the audit line come
  from the rows the delete itself returned (`RETURNING`), so two racing
  revokes never both count one device.
- Every token is checked on every call, so a revoked device's next call is
  refused on any replica. Its open native connections close at once only on
  the replica that took the request: the revocation announcement is
  in-process. A connection held on another replica closes at its next call.
- The device list (`Session.myDevices`, `TokenStore::sessions_for`) holds only
  devices with a live, full-scope, parentless token that is not an API key, and
  shows each one's app and last use. The app is recorded at sign-in from a
  fixed set (browser and system read from `User-Agent`, or a Jellyfin client's
  `Client`/`Device`, cleaned and cut to 32 characters a part); the raw header
  is never stored. Last use is stamped when a token resolves, at most once per
  five minutes per token, and a child token stamps its parent too.
- Signal: `pharos_session_revoked_total{by}` (`user`, `password_change`,
  `admin`) once per device ended by someone other than itself, and an
  `audit: session revoked` log line naming the account, device and app.
  Refusals count in `pharos_device_sign_out_refused_total{reason}`.
- A signed-out device keeps its downloads until someone signs in on it; if
  that is another account, the previous account's downloaded videos are
  removed (kept books already were). The owner on file
  (`pharos.video_owner`) outlives a sign-out for this.

## Consequences

- A lost or borrowed device can be ended without a password change.
- `auth_tokens` gains two columns (migration 0085) and a write every five
  minutes per active token. The write is skipped by an in-process throttle,
  so with more than one replica each stamps on its own; the stamp is a hint,
  not a gate.
- Migration 0085 is a rollback boundary, like every migration before it:
  a binary from before it refuses to start on a database that has applied a
  migration it does not know (`VersionMissing(85)`). The columns are
  additive and nullable, so the old code reads the table as it did. Rolling
  the image back after 0085 has run means undoing it by hand on either
  backend (live DB writes need the owner's OK), in this order:
  1. Stop every replica of the new version and keep it from restarting
     (scale the Deployment to zero, or suspend what reconciles it). A
     replica left running fails its device-list queries once the columns
     are gone, and one that restarts applies 0085 again. The scan CronJob
     runs the same startup migrations on the same store, so suspend it
     too and move its image with the server's: an old-image scan job
     refuses a database with 0085 applied, and a new-image one applies it
     again after the rollback. Suspending stops new runs only, so also
     wait for every scan Job it already started to finish, or delete it,
     a retrying or pending one included. This holds for every migration,
     not this one alone.
  2. Run the three statements in one transaction, so an interrupted
     session leaves the schema and the migration record as they were.
     Both backends run `DROP COLUMN` inside a transaction:
     `BEGIN; ALTER TABLE auth_tokens DROP COLUMN last_used_at;
     ALTER TABLE auth_tokens DROP COLUMN client;
     DELETE FROM _sqlx_migrations WHERE version = 85; COMMIT;`
  3. Only then start the old version, and resume the scan CronJob on
     the old image.
  The next upgrade runs 0085 again. Last-use times and app labels recorded
  since are lost.
  Letting a binary start over unknown applied migrations is a decision for
  every migration, not this one's.
- The app label is only as good as the `User-Agent`: native Rust clients that
  send none show as "Pharos app". A client that names itself in `CallContext`
  would do better; that is follow-up work, not part of this decision.
- Removing the previous account's videos on a new account's sign-in ends the
  per-account sharing of one device's downloads that the kept-video store
  allowed. Spec 051 FR-803 asks for this.

## Alternatives considered

- **Revoke by token id from the list.** Exposes a token handle to the client
  for no gain: a device is what the user recognises, and every token of it
  must go.
- **An HTTP endpoint for the Jellyfin API as well.** Jellyfin has no such
  user-facing call; the Pharos UI talks the native API, and admins already
  have `DELETE /Devices`.
- **Store the raw `User-Agent`.** Unbounded, fingerprinting data on a public
  server, for a label a fixed set gives as well.
- **Stamp last use on every request.** One write per segment request.

## References

- specs/051-ux-round-3 FR-801–FR-803, T051-800–T051-803.
- V1597, V1598; ADR-0011 (one token store), ADR-0058 (media tokens), B235.
