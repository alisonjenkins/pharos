# ADR-0173: Guest passes for watching together, and their threat review

- **Status:** Accepted
- **Date:** 2026-12-21T09:45:00Z (accepted 2026-12-21T09:38Z, with guests allowed to pause and seek)
- **Deciders:** Alison (to accept), Claude

## Context

Spec 051 FR-902: a member of a watch-together group can mint a link good for
that group only and for one evening. A guest can watch and is listed as a
guest; a guest cannot browse, search, download, start playback of anything
else, or outlive the group. The server is public, so a threat review comes
first and nothing ships before this ADR is Accepted.

What exists (main 74f8d94):

- Tokens carry a closed `TokenScope` (`Full`, `Playback`, `Media`) with
  deny-by-default route allowlists matched on method and registered pattern
  (`auth_extractor.rs`), refusals counted as `pharos_token_scope_refused_total`.
  Child tokens (`parent_hash`, `ON DELETE CASCADE`) never outlive their parent.
- A watch-together invite today is only the group id (`/together/{id}`); the
  receiver must sign in with a full account. SyncPlay and `Group.join` need a
  `Full` token. A member's identity is `user:device`; a member with no user
  sees nothing.
- Every stream route checks the user's access to the item (`check_item`);
  the PlaySessionId capability is already bound to one item (ADR-0100).
- Revocation is announced in-process (`Revocations`); native sockets close at
  once, Jellyfin requests fail at their next lookup.
- The only rate limit is `LoginThrottle` (per user, and per IP when
  `trusted_proxies` is set). A ModSecurity/CRS WAF sits in front; its rules are
  not in this repository, so no limit may rely on it.
- Nothing has a guest or temporary user.

## Threat review

Assets: the library (titles are private), members' accounts, transcode
capacity, and the group itself. Attacker: anyone on the internet, including
someone the link was forwarded to.

| # | Threat | Mitigation decided below |
|---|---|---|
| T1 | The link is forwarded or posted publicly | One device per pass (first redemption binds it); the guest is named and listed as a guest; any member can revoke; it dies with the group and at the evening's end |
| T2 | Guessing a pass | 256-bit secret, stored only as SHA-256; redeem throttled per IP and per pass id; 5 wrong secrets lock the pass |
| T3 | The secret leaks through logs, Referer or the WAF | The secret travels in the URL fragment (never sent by the browser) and then in a POST body; server logs carry the pass id only |
| T4 | A guest reaches the library (browse, search, item pages, images of other items, downloads, OPDS, admin) | New `Guest` scope, deny by default; an `{id}` on an allowed route must be in the group's queue at request time; a test walks every registered route (as `route_auth_audit` does) and fails on any route the scope reaches that is not on the list |
| T5 | A guest starts other playback, or changes the queue to something else | A guest may pause, unpause and seek, and reports buffering and ready, as any member does (Alison, on acceptance); no queue command (add, remove, move, next, previous, play-now) is taken from a guest; playback negotiation refuses an item not playing in the group |
| T6 | A member queues something the guest should not see | Visibility is the minter's: V201's queue check counts the guest as the minter, so a queue the minter cannot see is refused for the whole group |
| T7 | The guest outlives the group | Guest token is a child of a per-pass root revoked when the group dissolves, when the pass is revoked, when the minter loses access or is deleted, and at `expires_at`; revocation is announced so sockets close |
| T8 | Abuse of capacity (many guests, many transcodes) | Live passes: 3 per minter per group, 8 per group; minting 10 per user per hour; a guest's stream counts against the minter's `max_active_sessions` and `max_connections_per_user` |
| T9 | Minting by someone who should not | Only a signed-in member of the group, on a `Full` token, whose policy allows creating groups (`SyncPlayAccess::CreateAndJoinGroups`); never a guest or a scoped token; an admin switch turns the feature off server-wide |
| T10 | Group enumeration or member data | A guest sees only its group's state; it cannot list groups; members see the guest's chosen name; the guest sees members' display names (as any member does) |
| T11 | Casting, downloads, offline copies | Refused to the Guest scope; the guest UI does not offer them |
| T12 | A guest name used to impersonate | Name is 1–32 printable characters, always shown with "(guest)", never matching a user name in the group |

## Decision

We will add guest passes as follows.

- **Pass**: table `guest_passes` (id, group id, minter user id, secret hash,
  name, created_at, expires_at, redeemed_at, device id, failed_attempts,
  revoked_at, revoke_cause). The link is `/ui/guest#<id>.<secret>`.
- **Lifetime**: unredeemed, a pass expires 12 h after minting; redeemed, the
  guest's token expires at the earlier of 8 h after redemption and the group's
  end. One redemption per pass.
- **Identity**: redeeming creates a token of scope `Guest { pass }` whose
  parent is the pass's root token; the guest joins the group as a
  member whose `user` is the minter for every visibility check and whose
  label is "<name> (guest)". The guest may pause, unpause and seek like any
  member, but never changes the queue (T5).
- **Scope**: the group's join/state/leave calls (SyncPlay and native), the
  playback routes and images for items in the group's queue, playback
  reporting, `/System/Info/Public`. Nothing else.
- **Limits**: as T2 and T8; refusals answer 429 with Retry-After.
- **Revocation**: from the member strip by any non-guest member, from Manage
  by an admin, and automatically as in T7 (`RevokeCause::GuestPassEnded`).
- **Signals**: `pharos_guest_pass_total{outcome}` with outcomes `minted`,
  `redeemed`, `refused_limit`, `refused_secret`, `refused_locked`,
  `refused_expired`, `refused_used`, `revoked`, `expired`, `group_ended`; one
  audit line per event carrying pass id, group id, minter, and the reason;
  `pharos_token_scope_refused_total{scope="guest"}` for anything the scope
  blocks.
- **Switch**: `[together] guest_passes = true` by default; false hides the
  button and refuses minting and redeeming.

## Implementation notes

Recorded when the feature was built, before it landed. Each narrows the
decision or names a detail it left open; none widens what a guest reaches.

- Playback reporting (`/Sessions/Playing*`) is not on the guest allowlist:
  those routes write the token user's progress, and a guest's user is the
  minter.
- Guests reach the group through the native API only (no Jellyfin SyncPlay
  REST and no `/socket`).
- The redeem path is `POST /pharos/guest/redeem`, beside `/pharos/session`,
  and needs an `Origin` in `allowed_origins`.
- Extra refusal outcomes `refused_disabled`, `refused_invalid`,
  `refused_not_permitted` and `refused_unavailable` (a mint or redeem the
  store could not decide, or a mint on a group another replica holds), so no
  refusal goes uncounted.
- Turning the switch off also ends guests already redeemed.
- Admin revoke and list are REST (`GET /pharos/guest/passes`,
  `DELETE /pharos/guest/passes/{id}`), since the native `Admin` capability
  is not served.
- The hourly mint refusal answers `Retry-After: 3600`.
- The guest's member device id is set by the server (`pharos-guest-<pass>`).
- Group end is found by a sweeper that follows the group registry's listing
  events and also runs every 60 s.
- Item images stay public (V225), so the queue check on image routes adds
  nothing beyond what an anonymous caller already gets.
- The minter's session count includes redeemed guest tokens.

## Consequences

- A guest never holds an account. Their token ends with the evening (at
  most 8 h, or the group's end, or a revoke); ending a pass marks its row
  revoked rather than deleting it, so the pass record (the guest's name,
  device id and minter) stays until the sweeper deletes it seven days after
  it was minted. The audit lines live as long as the logs are kept.
- Every new route must be classified for the Guest scope; the route-walk test
  makes forgetting one a failing build rather than a leak.
- Guests use the minter's transcode budget, so a minter with many guests may
  hit their own session cap.
- The WAF sees a POST to `/guest/redeem` and normal playback requests; it may
  need an exclusion for the redeem body if CRS flags it (unknown until live).

## Alternatives considered

- **A temporary user account**: reuses all access code but leaves rows, names
  and policy behind, and makes "outlive the group" a cleanup job.
- **Sharing the minter's PlaySessionId**: one item only, breaks on the next
  queue item, and carries the minter's identity to the guest.
- **Leaving limits to the WAF**: its rules are not in this repository and may
  change without the server knowing.

## References

- specs/051-ux-round-3/spec.md FR-902; tasks.md T051-901, T051-902.
- ADR-0100 (play capability), ADR-0128 (reader passwords), ADR-0150 (play
  session lease), V201, V229.
