//! Group actor — one tokio task per active group. Owns membership, leader,
//! per-member clock offsets, and broadcast policy. mpsc inbox; member sinks
//! are owned, not shared (V18).
//!
//! V3: scheduling lead time is `MIN_LEAD_MS + max(member.median_rtt)/2` so
//! a slow member never gets a Play scheduled in its past.
//! V19: per-member buffering — one member's BufferingStart pauses the group
//! once; a second BufferingStart while paused is a no-op (no buffer storm).
//! V20: actor never sees Jellyfin shapes; only `ServerMsg` flows out.

use super::clock::ClockOffset;
use super::delivery::Delivery;
use super::messages::{
    ErrorCode, GroupId, GroupPlayState, GroupTracks, MemberId, MemberSummary, QueueItemInfo,
    ServerMsg, TrackChoice,
};
use super::persistence::GroupPersistence;
use pharos_core::UserId;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, oneshot};
use uuid::Uuid;

/// Minimum delay between "server decides to play" and `at_server_ms`.
/// Each member subtracts its own offset to schedule locally — see
/// `docs/group-sync-protocol.md` §4.
pub const MIN_LEAD_MS: u64 = 200;

/// B38 — upper bound on the RTT-derived part of the scheduling lead.
/// `lead_time_ms` = MIN_LEAD_MS + min(max_rtt/2, this). Belt-and-braces with
/// the clock-sample discard (`clock::MAX_SAMPLE_RTT_MS`): even if bad samples
/// slip in, no command is ever scheduled more than ~2.2s out.
pub const MAX_HALF_RTT_LEAD_MS: u64 = 2_000;

/// How long the readiness gate waits for every member to report `Ready`
/// before starting anyway. Bounds the WAITING state so a silent or wedged
/// client can never block the whole group forever (the failure mode behind
/// jellyfin#8140 / #5619). A client that is genuinely still buffering when
/// this fires will re-sync via its own drift correction.
///
/// 30s, not 5s: a member joining mid-playback must hydrate the whole play
/// queue (jellyfin-web fetches every item's metadata — a full season is
/// hundreds of requests) AND buffer the first segment before its player fires
/// `playbackstart` and posts `Ready`. At 5s the anti-wedge fired first, the
/// group's `Unpause` reached the slow joiner before its player was active (so
/// it was dropped — "no active player"), and the joiner was stranded on a
/// spinner. A late `Ready` still heals via [`GroupState::send_playback_state`],
/// but the wider window lets the common case resolve cleanly with everyone in.
pub const READY_TIMEOUT_MS: u64 = 30_000;

/// B55 — anti-wedge bound on the V19 buffering freeze. One member's
/// `BufferingStart` pauses the whole group; if that member then buffers
/// forever, or vanishes mid-buffer without a matching `BufferingEnd` (socket
/// drop, tab close, crash), the group would stay frozen indefinitely. When the
/// freeze has stood this long the actor force-clears every buffering flag and
/// resumes; a member genuinely still buffering re-syncs via its own drift
/// correction. Matches `READY_TIMEOUT_MS` — the buffering client's slow path
/// is the same order of magnitude as a slow joiner's.
pub const BUFFERING_MAX_MS: u64 = 30_000;

/// B137 — anti-wedge bound on a gate a HUMAN opened by pressing play, and on
/// the remaining wait after a play press lands on an already-open gate.
///
/// Deliberately far below `READY_TIMEOUT_MS`. That constant is sized for
/// clients that are genuinely loading, where measured real acks reach 18.1s,
/// and shortening it globally would start the group without members that were
/// about to arrive. But a press changes what the wait MEANS: someone is
/// watching the spinner from the first second, and the members a
/// `BufferingUnpause` gate holds are the ones B137 showed frequently cannot
/// ack at all. Three separate 30s hangs in one film on 2026-07-27 were this.
///
/// 5s is above the observed bulk of acks (under 3s), so a member that CAN
/// answer still gets to; one that cannot no longer costs the room half a
/// minute. A member genuinely still buffering re-reports `BufferingStart` and
/// re-freezes the group (V19).
pub const UNPAUSE_GATE_TIMEOUT_MS: u64 = 5_000;

/// B182 — the same bound, for a gate opened by a SEEK.
///
/// B137's argument was made about `BufferingUnpause` and applies verbatim here;
/// only the trigger differs. Measured on the deployment 2026-08-01, **5 of 9
/// seeks ran the full 30s** — `pharos_syncplay_gate_total{reason="seek",
/// outcome="anti_wedge"} 5`, `gate_wait_seconds_sum 150.005`, i.e. 30.0s each
/// — against 2 that resolved in ~4s. Both members were flagged buffering and
/// neither ever acked, which is precisely the "cannot answer" case B137 named.
///
/// The distinction that decides the timeout is NOT who opened the gate but
/// whether the member has to LOAD A NEW ITEM to satisfy it. `READY_TIMEOUT_MS`
/// is sized for that — real acks reaching 18.1s while a client fetches an
/// init segment and fills a buffer — and `QueueChange`/`NextItem`/
/// `PlaylistItem` all genuinely do it. A seek does not: the item is already
/// loaded, and if the target is inside the buffered range the player has
/// nothing to transition THROUGH, so jellyfin-web emits no `Ready` and the
/// gate is unsatisfiable from the instant it opens. Waiting 30s for an answer
/// that cannot exist is the hang, not the patience.
///
/// A member genuinely still fetching re-reports `BufferingStart` and re-freezes
/// the group (V19) — the same contract B137's bound relies on.
pub const SEEK_GATE_TIMEOUT_MS: u64 = 5_000;

/// B184 — how soon after an `Unpause` superseded a V19 freeze a NEW freeze
/// counts as the same stall rather than a fresh one.
///
/// Sized off the live loop it exists to break: the re-freeze arrived **3
/// seconds** after the supersede (freeze at 13.4s of the item, superseded,
/// re-frozen at 16.5s). 8s covers that with room, while staying far below any
/// plausible gap between two genuinely separate stalls — a member that plays
/// for eight uninterrupted seconds and then buffers again has recovered and
/// hit something new, and deserves the full B137 escape hatch again.
pub const REFREEZE_LOOP_WINDOW_MS: u64 = 8_000;

/// T83 — how long a member may stay SILENT (no socket KeepAlive, no
/// `/SyncPlay/Ping`, no command) before the group prunes it as a ghost.
/// jellyfin-web KeepAlives every ~30s, so a live client refreshes several
/// times per TTL; a hydrated post-restart roster entry whose device never
/// reconnects exceeds it and is removed instead of wedging every readiness
/// gate to the anti-wedge timeout forever.
pub const MEMBER_TTL_MS: u64 = 150_000;

/// B167 — how long a group with NO connected member and no sign of life of any
/// kind may sit before it is dissolved WHOLE.
///
/// There is deliberately no per-member equivalent. A member whose socket is
/// gone holds nothing: `follower_ids` filters on `connected`, so it blocks no
/// readiness gate and freezes no group. Evicting it individually therefore buys
/// only a tidier participants list, and costs a viewer their watch party — and
/// the server cannot tell "closed the tab" from "reconnecting" at all, because
/// the only evidence is silence, which both produce.
///
/// Every attempt to separate them with a duration has failed, in the same
/// direction, twice: 150 s evicted a member 12 s before its client reconnected,
/// so it became 600 s; then a deploy on 2026-07-29 closed every socket in a
/// party and the clients took 12, 22 and 22 minutes to come back, so 600 s
/// evicted the two people who were quietly watching while sparing the one
/// pressing buttons. A third number would fail the same way — there is no
/// reconnect delay a browser cannot exceed.
///
/// So the decision moved off the member and onto the GROUP, where the evidence
/// is unambiguous: if not one member has a socket and nobody has made a sound,
/// there is no watch party left to protect. It survives whole or it dies whole;
/// it is never quietly thinned. Sized far beyond any observed blackout.
pub const GROUP_ABANDONED_MS: u64 = 7_200_000;

/// B1362 — how long a group may sit without playing before it ends, whoever
/// is still connected to it.
///
/// [`GROUP_ABANDONED_MS`] only reaps a group nobody holds a socket in. A tab
/// left open on a phone keeps its socket, and rejoins after every prune and
/// every reload (B665, B893), so a group started one evening was still holding
/// that phone the next morning with nothing playing and no way out outside
/// the player (B1361). Silence from the members cannot decide this: they ping.
/// Playback can. A group that has not played for three hours is over; a paused
/// break shorter than that is kept.
pub const GROUP_IDLE_MS: u64 = 10_800_000;

/// Why a group with members in it was ended by the server rather than by its
/// last member leaving: the `cause` label on
/// `pharos_syncplay_group_dissolved_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DissolveCause {
    /// Nobody held a socket and nothing was heard for [`GROUP_ABANDONED_MS`].
    Abandoned,
    /// Nothing played for [`GROUP_IDLE_MS`], members connected or not.
    Idle,
}

impl DissolveCause {
    pub fn label(self) -> &'static str {
        match self {
            Self::Abandoned => "abandoned",
            Self::Idle => "idle",
        }
    }
}

/// How long a member's socket must have been gone before its reconnect
/// forces a real `Seek` rather than trusting the ordinary catch-up `Play`
/// alone to reposition it.
///
/// Live 2026-08-30 (Film AI): a WAN member's socket dropped and came
/// back repeatedly over 90 minutes (`pharos_syncplay_socket_gone_seconds`).
/// Every single reconnect already ran the existing catch-up path and sent a
/// correctly-extrapolated `Play{position_ms}` — and she still drifted
/// minutes behind. A `Play` is what an idle-paused player expects to resume
/// FROM; jellyfin-web's own comments elsewhere note it does not reliably
/// reposition a player that thinks it never stopped. Only a `Seek` is
/// documented (via `schedulePause`) to force a hard `currentTime` set. 30s is
/// comfortably past ordinary command/ack chatter, so it fires only on a
/// stall long enough that passive drift correction has already failed.
pub const FORCE_RESEEK_AFTER_OUTAGE_MS: u64 = 30_000;

/// [`FORCE_RESEEK_AFTER_OUTAGE_MS`] in seconds, matching the unit
/// `record_socket_return` measures in — converted once so callers compare
/// like units directly instead of scaling the measured value at each site.
const FORCE_RESEEK_AFTER_OUTAGE_SECS: f64 = FORCE_RESEEK_AFTER_OUTAGE_MS as f64 / 1000.0;

/// How often the actor sweeps for TTL-expired members.
const MEMBER_PRUNE_TICK_MS: u64 = 30_000;

/// B210 — the most a resume after a buffering freeze is delayed so the member
/// that recovered can catch up to the frozen position. A recovering member is
/// already playing from where it stalled: jellyfin-web only reports Buffering
/// after 3 s of `waiting`, and a stream reload adds a few seconds more, so a
/// few seconds behind is the normal case. Anything far beyond that is a client
/// whose position cannot be trusted, and holding the whole room for it would
/// be the wedge this file keeps fixing — beyond the cap the room resumes on
/// the ordinary lead and the member is left to its own drift correction.
pub const MAX_RESUME_CATCH_UP_MS: u64 = 5_000;

/// B226 — how recently the current queue entry must have become current for
/// a `NextItem` naming it (or sending no `PlaylistItemId` at all) to be
/// treated as the SAME race that produced B37's stale case, rather than a
/// second genuine advance.
///
/// jellyfin-web's `onPlaybackStopped` resolves `getCurrentUser()` before
/// reading `getCurrentPlaylistItemId()`: if the first `NextItem`'s `PlayQueue`
/// has already landed by the time that promise settles, the SECOND request's
/// body names the item the queue is ALREADY on — B37's `pli_is_stale` sees a
/// match and waves it through, advancing a second time and skipping an
/// episode. 10s comfortably covers the 1-46s production gap between the two
/// requests (2026-09-13 19:14:26 / 19:14:29) while staying well under any
/// plausible gap between two genuinely separate presses of Next.
const NEXT_ITEM_DEBOUNCE_MS: u64 = 10_000;

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Most entries one group's play queue may hold. Every member's client
/// fetches metadata for the whole queue on each update, so an unbounded
/// `/SyncPlay/Queue` loop is a cheap way to make every update expensive.
pub const MAX_QUEUE_LEN: usize = 5_000;

/// Where `/SyncPlay/Queue` inserts new entries — Jellyfin's `GroupQueueMode`.
/// Variant names are the wire strings, so the HTTP body deserialises straight
/// into it and an unknown mode is rejected rather than guessed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum QueueMode {
    /// Append after the last entry.
    #[default]
    Queue,
    /// Insert directly after the playing entry.
    QueueNext,
}

#[derive(Debug)]
pub enum GroupMsg {
    /// Register a member in the group's roster. The member's socket sink is
    /// held by the per-replica `MemberSinks` (registered by the caller before
    /// this message), not the actor — so no sink travels here, and the same
    /// message re-adds a member that reconnected onto a different replica.
    AddMember {
        member_id: MemberId,
        name: String,
        /// The signed-in user behind the member. A queue change is judged by
        /// what every member's user may see; `None` (a member admitted by a
        /// replica that predates this field) can see nothing.
        user: Option<UserId>,
        reply: oneshot::Sender<Joined>,
    },
    /// Register a cast seat already classified and bound to its cast. When the
    /// owner's Controller carries the same binding the seat is hidden from the
    /// first instant, so other members are never told it joined.
    AddCastSeat {
        member_id: MemberId,
        name: String,
        cast: CastBinding,
        reply: oneshot::Sender<Joined>,
    },
    RemoveMember {
        member_id: MemberId,
    },
    /// The member's `/socket` dropped but it is KEPT in the roster for the
    /// reconnect grace (jellyfin-web reconnects its socket constantly). Mark it
    /// disconnected so no readiness gate / buffering freeze waits on it — a
    /// socket with no live delivery can never ack, so leaving it in a gate
    /// freezes the whole group until the 30s anti-wedge. Local to this replica
    /// (never forwarded): socket liveness is per-replica. Reconnect (AddMember /
    /// ResyncMember) marks it connected again.
    MemberSocketLost {
        member_id: MemberId,
    },
    LeaderPlay {
        sender: MemberId,
        position_ms: u64,
    },
    LeaderPause {
        sender: MemberId,
    },
    LeaderSeek {
        sender: MemberId,
        position_ms: u64,
    },
    ObserveClock {
        member_id: MemberId,
        t1: u64,
        t2: u64,
        t3: u64,
        t4: u64,
    },
    BufferingStart {
        member_id: MemberId,
        position_ms: u64,
        /// The queue entry the client is buffering (jellyfin-web sends it on
        /// every Buffering/Ready POST). `None` = legacy/native path.
        playlist_item_id: Option<String>,
    },
    BufferingEnd {
        member_id: MemberId,
    },
    /// Jellyfin HTTP `/SyncPlay/Unpause`. Unlike the native [`LeaderPlay`]
    /// (which broadcasts immediately), this enters the readiness gate: the
    /// group starts only once every member has reported `Ready` (or the
    /// timeout fires), so a slow/transcoding client doesn't start late.
    ///
    /// [`LeaderPlay`]: GroupMsg::LeaderPlay
    Unpause {
        sender: MemberId,
    },
    /// Jellyfin HTTP `/SyncPlay/Pause` — SHARED control: any member may pause
    /// (Jellyfin's default group mode), unlike the leader-gated native
    /// [`LeaderPause`](GroupMsg::LeaderPause).
    PauseShared {
        sender: MemberId,
    },
    /// Jellyfin HTTP `/SyncPlay/Seek` — gated seek (re-buffer then resume).
    SeekTo {
        sender: MemberId,
        position_ms: u64,
    },
    /// Jellyfin HTTP `/SyncPlay/Ready` — this member has buffered the current
    /// item and is ready to start. Clears the member from the readiness gate.
    MemberReady {
        member_id: MemberId,
        position_ms: u64,
        /// The queue entry this Ready is FOR. A Ready for a stale entry (the
        /// old episode's teardown transition racing a queue change) must not
        /// satisfy the new item's readiness gate (B37) — real Jellyfin
        /// validates this id against the current item.
        playlist_item_id: Option<String>,
        /// Whether the member's player is PLAYING as it reports ready
        /// (jellyfin-web's `ReadyRequestDto.IsPlaying`). A member playing
        /// while the group is paused has dropped the group's Pause and must
        /// be pulled back; a paused member reporting into a paused group is
        /// settled and must be left alone (the command loop `ready_while_group
        /// _paused_sends_nothing` guards).
        is_playing: bool,
    },
    /// Jellyfin HTTP `/SyncPlay/SetNewQueue` — replace the playlist and start
    /// (leader only). `item_ids` are library item ids; the server assigns a
    /// `playlist_item_id` per entry.
    SetNewQueue {
        sender: MemberId,
        item_ids: Vec<String>,
        /// Item durations, INDEX-ALIGNED with `item_ids`. Built by mapping over
        /// that same vec so alignment is structural rather than a convention;
        /// a short vec degrades to `None` (unclamped) rather than misassigning.
        item_runtimes_ms: Vec<Option<u64>>,
        playing_index: usize,
        start_position_ms: u64,
    },
    /// Jump to a specific queue entry by its `playlist_item_id` (leader only).
    SetPlaylistItem {
        sender: MemberId,
        playlist_item_id: String,
    },
    /// Native `Membership.setItem` (014 US9): replace the queue with one item,
    /// as [`SetNewQueue`](GroupMsg::SetNewQueue) does, unless `from` names an
    /// entry that is no longer the playing one. Two members whose autoplay
    /// both fire at an episode's end send the same `from`; the second is
    /// dropped, so the group moves once.
    MoveToItem {
        sender: MemberId,
        /// The entry the sender is moving from; `None` skips the check.
        from: Option<String>,
        item_id: String,
        /// The item's duration, when resolvable (see [`QueueEntry::runtime_ms`]).
        runtime_ms: Option<u64>,
        start_position_ms: u64,
    },
    /// Jellyfin HTTP `/SyncPlay/Queue` — add items to the existing queue
    /// without disturbing playback.
    Queue {
        sender: MemberId,
        item_ids: Vec<String>,
        /// Index-aligned with `item_ids`, as for [`GroupMsg::SetNewQueue`].
        item_runtimes_ms: Vec<Option<u64>>,
        mode: QueueMode,
    },
    /// Jellyfin HTTP `/SyncPlay/RemoveFromPlaylist` — drop entries by
    /// `playlist_item_id`, or (`clear_playlist`) everything but the playing
    /// entry, which goes too only with `clear_playing_item`.
    RemoveFromPlaylist {
        sender: MemberId,
        playlist_item_ids: Vec<String>,
        clear_playlist: bool,
        clear_playing_item: bool,
    },
    /// Jellyfin HTTP `/SyncPlay/MovePlaylistItem` — reposition one entry.
    /// `new_index` is clamped into the queue; the playing entry stays the
    /// playing entry wherever it ends up.
    MovePlaylistItem {
        sender: MemberId,
        playlist_item_id: String,
        new_index: i64,
    },
    /// Advance to the next / previous queue entry (leader only).
    /// `playlist_item_id` is the entry the CLIENT believes is playing —
    /// real Jellyfin no-ops the request when it doesn't match the current
    /// entry, which dedupes double-presses and racing Next from two members.
    NextItem {
        sender: MemberId,
        playlist_item_id: Option<String>,
    },
    PreviousItem {
        sender: MemberId,
        playlist_item_id: Option<String>,
    },
    /// Set repeat / shuffle mode (leader only). `mode` is the Jellyfin string
    /// (`RepeatNone|RepeatOne|RepeatAll`, `Sorted|Shuffle`).
    SetRepeatMode {
        sender: MemberId,
        mode: String,
    },
    SetShuffleMode {
        sender: MemberId,
        mode: String,
    },
    /// Set the group's display name (from the `/SyncPlay/New` request). Any
    /// member may set it — jellyfin-web only sends it at creation.
    SetGroupName {
        name: String,
    },
    /// Change the group's audio and/or subtitle choice (US7). A `Unset` choice
    /// leaves that one as it is. Advisory: the server records and announces it,
    /// each following client applies it to its own player (ADR-0055).
    SetTracks {
        sender: MemberId,
        audio: TrackChoice,
        subtitle: TrackChoice,
        /// The queue entry the pick was made on; `None` skips the stale check.
        playlist_item_id: Option<String>,
    },
    /// The sender cancelled "Up next" on queue entry `playlist_item_id`: the
    /// group keeps watching its end, so every member's countdown stops
    /// (B1027). `None` skips the stale check.
    HoldNext {
        sender: MemberId,
        playlist_item_id: Option<String>,
    },
    /// The sender reacted (FR-907): every other member is told, at most one
    /// reaction per member per [`REACTION_MIN_GAP`].
    React {
        sender: MemberId,
        reaction: crate::messages::Reaction,
    },
    /// `follow` false puts the member on its own tracks ("Just me"): group
    /// track changes are announced as before but are not meant for it. `true`
    /// puts it back on the group's.
    FollowTracks {
        member_id: MemberId,
        follow: bool,
    },
    /// Jellyfin HTTP `/SyncPlay/SetIgnoreWait` — the client asks to be
    /// excluded from (or re-included in) group waits. jellyfin-web posts
    /// `true` when it halts its own playback (player never started within its
    /// 30s budget) and `false` when it re-follows group playback.
    SetIgnoreWait {
        member_id: MemberId,
        ignore: bool,
    },
    /// Re-classify a member (e.g. a Cast adapter registering its TV seat, or a
    /// remote-control client turning into a `Controller`). Non-`Player` kinds
    /// leave every gate and freeze they were holding and never join one again.
    /// Like `SetIgnoreWait` there is no reply: the new kind is observable on
    /// the next roster / `Snapshot`.
    SetMemberKind {
        member: MemberId,
        kind: MemberKind,
        cast: Option<CastBinding>,
    },
    /// A member's `/socket` reconnected (its fresh sink is already swapped into
    /// the per-replica `MemberSinks`; the member persists across socket churn).
    /// Re-sends the catch-up so the reconnected client immediately re-syncs to
    /// the group's current state. Also the re-hydration path: a member landing
    /// on a new replica after a deploy resyncs through here.
    ResyncMember {
        member_id: MemberId,
        /// Fills in the user of a member that has none recorded (one restored
        /// from a snapshot written before members recorded their user).
        user: Option<UserId>,
    },
    /// Liveness beacon (T83): the member's `/socket` KeepAlive (every ~30s in
    /// jellyfin-web) and its periodic `/SyncPlay/Ping` both refresh the
    /// member's `last_seen`. A member silent past [`MEMBER_TTL_MS`] is a GHOST
    /// (typically a post-restart hydrated roster entry whose device never
    /// reconnected) and gets pruned — otherwise every readiness gate waits the
    /// full anti-wedge timeout on it, forever.
    MemberPing {
        member_id: MemberId,
    },
    /// Seed the group's queue from the CREATOR's already-active playback at
    /// group creation, WITHOUT disturbing the creator (no broadcast, no
    /// readiness gate). Real Jellyfin seeds a new group's play queue from the
    /// creating session's now-playing item; jellyfin-web does NOT re-send its
    /// queue when SyncPlay is enabled on an already-playing leader (its
    /// `playbackstart` already fired), so the group would otherwise stay
    /// queue-less until the leader manually re-triggers playback — and any
    /// member who joins in that window gets `GroupJoined` but no media and is
    /// stranded (`send_catch_up` no-ops on an empty queue). Applied only when
    /// the queue is still empty (a real `SetNewQueue` that already landed wins).
    SeedQueue {
        item_id: String,
        /// The seeded item's duration, when resolvable — see
        /// [`QueueEntry::runtime_ms`].
        runtime_ms: Option<u64>,
        position_ms: u64,
        is_paused: bool,
    },
    Snapshot {
        reply: oneshot::Sender<GroupSnapshot>,
    },
}

/// The serializable subset of [`GroupMsg`] a non-owner replica forwards to the
/// owner over the bus (Phase B4.3d). It omits the reply-carrying variants
/// (`Snapshot`; `AddMember`'s reply is synthesized locally and the real
/// `Joined` flows back via delivery) — those never cross replicas.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RemoteCommand {
    AddMember {
        member_id: MemberId,
        name: String,
        /// `default`: a replica that predates the field sends none.
        #[serde(default)]
        user: Option<UserId>,
    },
    AddCastSeat {
        member_id: MemberId,
        name: String,
        cast: CastBinding,
    },
    RemoveMember {
        member_id: MemberId,
    },
    Resync {
        member_id: MemberId,
        #[serde(default)]
        user: Option<UserId>,
    },
    LeaderPlay {
        sender: MemberId,
        position_ms: u64,
    },
    LeaderPause {
        sender: MemberId,
    },
    LeaderSeek {
        sender: MemberId,
        position_ms: u64,
    },
    ObserveClock {
        member_id: MemberId,
        t1: u64,
        t2: u64,
        t3: u64,
        t4: u64,
    },
    BufferingStart {
        member_id: MemberId,
        position_ms: u64,
        #[serde(default)]
        playlist_item_id: Option<String>,
    },
    BufferingEnd {
        member_id: MemberId,
    },
    Unpause {
        sender: MemberId,
    },
    PauseShared {
        sender: MemberId,
    },
    SeekTo {
        sender: MemberId,
        position_ms: u64,
    },
    MemberReady {
        member_id: MemberId,
        position_ms: u64,
        #[serde(default)]
        playlist_item_id: Option<String>,
        /// `default` (false = "not playing") keeps an older peer's envelope
        /// decodable; a missing flag reads as settled, never as out of sync.
        #[serde(default)]
        is_playing: bool,
    },
    MemberPing {
        member_id: MemberId,
    },
    SetNewQueue {
        sender: MemberId,
        item_ids: Vec<String>,
        /// Index-aligned durations. `default` for wire compatibility: an older
        /// peer sends none, which reads as "unknown" and simply leaves the
        /// position unclamped rather than bounding it wrongly.
        #[serde(default)]
        item_runtimes_ms: Vec<Option<u64>>,
        playing_index: usize,
        start_position_ms: u64,
    },
    SetPlaylistItem {
        sender: MemberId,
        playlist_item_id: String,
    },
    MoveToItem {
        sender: MemberId,
        #[serde(default)]
        from: Option<String>,
        item_id: String,
        #[serde(default)]
        runtime_ms: Option<u64>,
        start_position_ms: u64,
    },
    Queue {
        sender: MemberId,
        item_ids: Vec<String>,
        #[serde(default)]
        item_runtimes_ms: Vec<Option<u64>>,
        mode: QueueMode,
    },
    RemoveFromPlaylist {
        sender: MemberId,
        playlist_item_ids: Vec<String>,
        clear_playlist: bool,
        clear_playing_item: bool,
    },
    MovePlaylistItem {
        sender: MemberId,
        playlist_item_id: String,
        new_index: i64,
    },
    NextItem {
        sender: MemberId,
        #[serde(default)]
        playlist_item_id: Option<String>,
    },
    PreviousItem {
        sender: MemberId,
        #[serde(default)]
        playlist_item_id: Option<String>,
    },
    SetRepeatMode {
        sender: MemberId,
        mode: String,
    },
    SetShuffleMode {
        sender: MemberId,
        mode: String,
    },
    SetGroupName {
        name: String,
    },
    SetTracks {
        sender: MemberId,
        audio: TrackChoice,
        subtitle: TrackChoice,
        /// The queue entry the pick was made on; `None` skips the stale check.
        #[serde(default)]
        playlist_item_id: Option<String>,
    },
    FollowTracks {
        member_id: MemberId,
        follow: bool,
    },
    HoldNext {
        sender: MemberId,
        #[serde(default)]
        playlist_item_id: Option<String>,
    },
    React {
        sender: MemberId,
        reaction: crate::messages::Reaction,
    },
    SetIgnoreWait {
        member_id: MemberId,
        ignore: bool,
    },
    SetMemberKind {
        member: MemberId,
        kind: MemberKind,
        cast: Option<CastBinding>,
    },
}

impl RemoteCommand {
    /// The `GroupMsg` an owner's actor applies for this forwarded command. For
    /// `AddMember` a throwaway reply channel is used — the caller on the remote
    /// replica already answered its own handler, and the real `Joined` reaches
    /// the member via delivery.
    pub fn into_group_msg(self) -> GroupMsg {
        match self {
            RemoteCommand::AddMember {
                member_id,
                name,
                user,
            } => {
                let (reply, _rx) = oneshot::channel();
                GroupMsg::AddMember {
                    member_id,
                    name,
                    user,
                    reply,
                }
            }
            RemoteCommand::AddCastSeat {
                member_id,
                name,
                cast,
            } => {
                let (reply, _rx) = oneshot::channel();
                GroupMsg::AddCastSeat {
                    member_id,
                    name,
                    cast,
                    reply,
                }
            }
            RemoteCommand::RemoveMember { member_id } => GroupMsg::RemoveMember { member_id },
            RemoteCommand::Resync { member_id, user } => GroupMsg::ResyncMember { member_id, user },
            RemoteCommand::LeaderPlay {
                sender,
                position_ms,
            } => GroupMsg::LeaderPlay {
                sender,
                position_ms,
            },
            RemoteCommand::LeaderPause { sender } => GroupMsg::LeaderPause { sender },
            RemoteCommand::LeaderSeek {
                sender,
                position_ms,
            } => GroupMsg::LeaderSeek {
                sender,
                position_ms,
            },
            RemoteCommand::ObserveClock {
                member_id,
                t1,
                t2,
                t3,
                t4,
            } => GroupMsg::ObserveClock {
                member_id,
                t1,
                t2,
                t3,
                t4,
            },
            RemoteCommand::BufferingStart {
                member_id,
                position_ms,
                playlist_item_id,
            } => GroupMsg::BufferingStart {
                member_id,
                position_ms,
                playlist_item_id,
            },
            RemoteCommand::BufferingEnd { member_id } => GroupMsg::BufferingEnd { member_id },
            RemoteCommand::Unpause { sender } => GroupMsg::Unpause { sender },
            RemoteCommand::PauseShared { sender } => GroupMsg::PauseShared { sender },
            RemoteCommand::SeekTo {
                sender,
                position_ms,
            } => GroupMsg::SeekTo {
                sender,
                position_ms,
            },
            RemoteCommand::MemberReady {
                member_id,
                position_ms,
                playlist_item_id,
                is_playing,
            } => GroupMsg::MemberReady {
                member_id,
                position_ms,
                playlist_item_id,
                is_playing,
            },
            RemoteCommand::MemberPing { member_id } => GroupMsg::MemberPing { member_id },
            RemoteCommand::SetNewQueue {
                sender,
                item_ids,
                item_runtimes_ms,
                playing_index,
                start_position_ms,
            } => GroupMsg::SetNewQueue {
                sender,
                item_ids,
                item_runtimes_ms,
                playing_index,
                start_position_ms,
            },
            RemoteCommand::SetPlaylistItem {
                sender,
                playlist_item_id,
            } => GroupMsg::SetPlaylistItem {
                sender,
                playlist_item_id,
            },
            RemoteCommand::MoveToItem {
                sender,
                from,
                item_id,
                runtime_ms,
                start_position_ms,
            } => GroupMsg::MoveToItem {
                sender,
                from,
                item_id,
                runtime_ms,
                start_position_ms,
            },
            RemoteCommand::Queue {
                sender,
                item_ids,
                item_runtimes_ms,
                mode,
            } => GroupMsg::Queue {
                sender,
                item_ids,
                item_runtimes_ms,
                mode,
            },
            RemoteCommand::RemoveFromPlaylist {
                sender,
                playlist_item_ids,
                clear_playlist,
                clear_playing_item,
            } => GroupMsg::RemoveFromPlaylist {
                sender,
                playlist_item_ids,
                clear_playlist,
                clear_playing_item,
            },
            RemoteCommand::MovePlaylistItem {
                sender,
                playlist_item_id,
                new_index,
            } => GroupMsg::MovePlaylistItem {
                sender,
                playlist_item_id,
                new_index,
            },
            RemoteCommand::NextItem {
                sender,
                playlist_item_id,
            } => GroupMsg::NextItem {
                sender,
                playlist_item_id,
            },
            RemoteCommand::PreviousItem {
                sender,
                playlist_item_id,
            } => GroupMsg::PreviousItem {
                sender,
                playlist_item_id,
            },
            RemoteCommand::SetRepeatMode { sender, mode } => {
                GroupMsg::SetRepeatMode { sender, mode }
            }
            RemoteCommand::SetShuffleMode { sender, mode } => {
                GroupMsg::SetShuffleMode { sender, mode }
            }
            RemoteCommand::SetGroupName { name } => GroupMsg::SetGroupName { name },
            RemoteCommand::SetTracks {
                sender,
                audio,
                subtitle,
                playlist_item_id,
            } => GroupMsg::SetTracks {
                sender,
                audio,
                subtitle,
                playlist_item_id,
            },
            RemoteCommand::FollowTracks { member_id, follow } => {
                GroupMsg::FollowTracks { member_id, follow }
            }
            RemoteCommand::HoldNext {
                sender,
                playlist_item_id,
            } => GroupMsg::HoldNext {
                sender,
                playlist_item_id,
            },
            RemoteCommand::React { sender, reaction } => GroupMsg::React { sender, reaction },
            RemoteCommand::SetIgnoreWait { member_id, ignore } => {
                GroupMsg::SetIgnoreWait { member_id, ignore }
            }
            RemoteCommand::SetMemberKind { member, kind, cast } => {
                GroupMsg::SetMemberKind { member, kind, cast }
            }
        }
    }
}

#[derive(Debug)]
pub struct Joined {
    pub group_id: GroupId,
    pub leader: MemberId,
    pub members: Vec<MemberSummary>,
    pub group_name: String,
    pub state: GroupPlayState,
}

/// See [`GroupState::listing`].
#[derive(Debug, PartialEq, Eq)]
struct Listing {
    name: String,
    members: Vec<(MemberId, String, bool)>,
    queue: Vec<String>,
    playing: usize,
}

#[derive(Debug, Clone)]
pub struct GroupSnapshot {
    pub id: GroupId,
    pub leader: Option<MemberId>,
    pub member_count: usize,
    pub buffering_member_count: usize,
    /// Which members are buffering (a roster entry's flag), for a surface that
    /// shows each member's state. `buffering_member_count` is its length.
    pub buffering_members: Vec<MemberId>,
    /// Coarse playback state for the `/SyncPlay/List` `GroupInfoDto`.
    pub play_state: GroupPlayState,
    /// Human-readable group name (what the creator's client sent on `New`).
    pub group_name: String,
    /// Member display names — the `Participants` the join dialog renders.
    pub participants: Vec<String>,
    /// The id of each entry of `participants`, in the same order.
    pub participant_ids: Vec<MemberId>,
    /// Each member's user, `None` where none is recorded. In no particular
    /// order: it is not aligned with `participants`; use `participant_users`.
    pub member_users: Vec<Option<UserId>>,
    /// The user of each entry of `participants`, in the same order.
    pub participant_users: Vec<Option<UserId>>,
    /// Wire item id of the queue entry currently playing (T87 — lets the
    /// HTTP seek handler prewarm that item's segments). None on an empty
    /// queue.
    pub current_item_id: Option<String>,
    /// Number of entries in the play queue.
    pub queue_len: usize,
    /// Wire item id of every queue entry, in order: who may see the group
    /// depends on who may see all of them.
    pub queue_item_ids: Vec<String>,
    /// Every cast seat in the roster, with the Controller it is paired with.
    pub cast_seats: Vec<CastSeatInfo>,
    /// The group's audio and subtitle choice: what a late joiner starts on.
    pub tracks: GroupTracks,
    /// The members on their own tracks, not following the group's.
    pub own_tracks_members: Vec<MemberId>,
}

/// One cast seat as the roster holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastSeatInfo {
    pub seat: MemberId,
    pub name: String,
    pub cast: CastBinding,
    /// The Controller carrying the same binding, i.e. the owner's player.
    pub controller: Option<MemberId>,
}

/// What a roster entry is. Closed enum, not a bool pair, so a "controller that
/// is also a seat" is unrepresentable. Only `Player` members ack readiness
/// gates and report buffering; the others hear every group update but never
/// hold a gate (V139, V161).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MemberKind {
    #[default]
    Player,
    Controller,
    CastSeat,
}

/// The cast a `Controller` / `CastSeat` member belongs to: the TV's name and
/// the user who owns the session. Two members with equal bindings are the same
/// cast and are shown as one roster entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CastBinding {
    pub tv: String,
    pub owner: String,
}

struct MemberRec {
    name: String,
    user: Option<UserId>,
    kind: MemberKind,
    cast: Option<CastBinding>,
    offset: ClockOffset,
    buffering: bool,
    /// On their own audio and subtitles ("Just me"), not the group's (US7).
    /// Not persisted: a member that comes back after a takeover follows the
    /// group again.
    own_tracks: bool,
    /// Jellyfin `/SyncPlay/SetIgnoreWait` — the client halted its own playback
    /// (e.g. its player never started) and asked to be left out of group
    /// waits. Excluded from every readiness-gate pending set until it posts
    /// `IgnoreWait: false` (or a `Ready`, which implies it re-followed).
    ignore_wait: bool,
    /// Whether this member currently has a live `/socket` on this replica. A
    /// readiness gate / buffering freeze only ever waits on CONNECTED members
    /// (see `follower_ids`): a member whose socket dropped can never ack, so
    /// counting it freezes the whole group until the 30s anti-wedge. Flipped
    /// `false` by `MemberSocketLost` (kept in the roster for the reconnect
    /// grace), back `true` on reconnect (AddMember / ResyncMember). Not
    /// persisted — socket liveness is per-replica; a hydrated member is assumed
    /// connected until a socket-loss event or the ghost prune says otherwise.
    connected: bool,
    /// The member's last sign of life (any attributed message — KeepAlive-
    /// driven `MemberPing`, clock reports, Ready, commands). `tokio::time::
    /// Instant` (monotonic, test-clock-aware), NOT wall clock. NOT persisted:
    /// a hydrating replica stamps "now", giving every roster entry a full
    /// [`MEMBER_TTL_MS`] to reconnect after a deploy.
    last_seen: tokio::time::Instant,
    /// When this replica last knew the member had NO `/socket` here — set by
    /// `MemberSocketLost` and by hydration (which has never seen the socket),
    /// cleared on reconnect. Feeds `pharos_syncplay_socket_gone_seconds`.
    ///
    /// This is the number every reconnect-grace constant has been guessed at
    /// twice without ever measuring: how long a real client actually takes to
    /// come back. B167 measured it at 12–22 MINUTES against a 600 s grace.
    socket_gone_since: Option<(tokio::time::Instant, SocketGoneCause)>,
}

/// Why a member currently has no socket — the `cause` label on
/// `pharos_syncplay_socket_gone_seconds`. Bounded and stable: two variants,
/// asserted distinct in `socket_gone_causes_are_distinct_and_stable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SocketGoneCause {
    /// The socket dropped while this replica held it — a client-side close, a
    /// network blip, or our own drain closing it on shutdown.
    SocketLost,
    /// This replica hydrated the member from a persisted snapshot and has
    /// never seen its socket. The post-deploy population.
    Hydrated,
}

impl SocketGoneCause {
    fn label(self) -> &'static str {
        match self {
            SocketGoneCause::SocketLost => "socket_lost",
            SocketGoneCause::Hydrated => "hydrated",
        }
    }
}

/// Record how long a member's socket was gone, once it comes back. Called from
/// every reconnect path (`AddMember` re-add, `ResyncMember`) — the histogram
/// only answers "how long do reconnects really take" if it is exhaustive.
/// Returns the outage duration so a long one can also trigger a forced reseek
/// (see [`FORCE_RESEEK_AFTER_OUTAGE_MS`]) — `None` when the member's socket
/// was never marked gone (an ordinary re-add, not a reconnect).
/// Whether a group message changes the persisted snapshot, so the actor
/// writes it after handling. Liveness, clock and reactions never do: a burst
/// of reactions (most of them throttled) must not queue snapshot upserts.
fn persists(msg: &GroupMsg) -> bool {
    !matches!(
        msg,
        GroupMsg::Snapshot { .. }
            | GroupMsg::ObserveClock { .. }
            | GroupMsg::MemberPing { .. }
            | GroupMsg::React { .. }
    )
}

fn record_socket_return(rec: &mut MemberRec) -> Option<f64> {
    let (since, cause) = rec.socket_gone_since.take()?;
    let outage_secs = since.elapsed().as_secs_f64();
    metrics::histogram!(
        "pharos_syncplay_socket_gone_seconds",
        "cause" => cause.label(),
    )
    .record(outage_secs);
    Some(outage_secs)
}

/// Canonical form of a playlist item id for comparison. The engine mints
/// dashless lowercase hex, but the Jellyfin SDKs echo ids as `Guid`s and may
/// send them dashed or upper-cased.
fn pli_key(id: &str) -> String {
    id.chars()
        .filter(|c| *c != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

/// One entry in the group's play queue.
struct QueueEntry {
    item_id: String,
    playlist_item_id: String,
    /// The item's duration, when the server could resolve it.
    ///
    /// The group extrapolates position from a wall-clock anchor, so without
    /// this it has no idea an item has ENDED and counts on forever — a group
    /// left Playing quietly aimed a joiner 5 h 39 m into a 2 h film (T114,
    /// measured 2026-08-15). `None` when the item did not resolve, which
    /// simply restores the unclamped behaviour rather than inventing a bound.
    runtime_ms: Option<u64>,
}

/// The group's play queue (playlist + cursor + modes).
#[derive(Default)]
struct PlayQueue {
    items: Vec<QueueEntry>,
    playing_index: usize,
    repeat_mode: String,
    shuffle_mode: String,
    /// Wall-clock (unix ms) of the last real change to this queue, monotonic.
    /// Stamped on every outbound `PlayQueue` as `last_update_unix_ms` so a
    /// catch-up re-send carries the SAME value the client already applied and
    /// its `LastUpdate <=` staleness guard drops the duplicate.
    updated_unix_ms: u64,
}

impl PlayQueue {
    /// Add `entries` at the tail, or directly after the playing entry for
    /// [`QueueMode::QueueNext`]. The playing entry keeps its index either way.
    fn enqueue(&mut self, entries: Vec<QueueEntry>, mode: QueueMode) {
        let at = match mode {
            QueueMode::Queue => self.items.len(),
            QueueMode::QueueNext => self.playing_index.saturating_add(1).min(self.items.len()),
        };
        self.items.splice(at..at, entries);
    }

    /// Drop the entries named in `ids`; returns whether the PLAYING entry was
    /// one of them. A removed playing entry hands over to the nearest
    /// surviving entry before it (the first entry when it was first), as in
    /// Jellyfin's `RemoveFromPlaylist`; `playing_index` is 0 on an empty queue.
    fn remove_entries(&mut self, ids: &[String]) -> bool {
        let wanted: HashSet<String> = ids.iter().map(|id| pli_key(id)).collect();
        let named = |e: &QueueEntry| wanted.contains(&pli_key(&e.playlist_item_id));
        let playing_removed = self.items.get(self.playing_index).is_some_and(named);
        let removed_before = self
            .items
            .iter()
            .take(self.playing_index)
            .filter(|e| named(e))
            .count();
        self.items.retain(|e| !named(e));
        self.playing_index = if playing_removed {
            self.playing_index
                .saturating_sub(removed_before.saturating_add(1))
        } else {
            self.playing_index.saturating_sub(removed_before)
        };
        playing_removed
    }

    /// Move the entry named `id` to `new_index` (clamped into the queue, so a
    /// negative index lands first and an oversized one last); the playing
    /// entry stays the playing entry. Returns false when no entry has that id.
    fn move_entry(&mut self, id: &str, new_index: i64) -> bool {
        let key = pli_key(id);
        let Some(old) = self
            .items
            .iter()
            .position(|e| pli_key(&e.playlist_item_id) == key)
        else {
            return false;
        };
        let playing = self
            .items
            .get(self.playing_index)
            .map(|e| e.playlist_item_id.clone());
        let moved = self.items.remove(old);
        let new_index = usize::try_from(new_index.max(0))
            .unwrap_or(usize::MAX)
            .min(self.items.len());
        self.items.insert(new_index, moved);
        if let Some(playing) = playing {
            if let Some(at) = self
                .items
                .iter()
                .position(|e| e.playlist_item_id == playing)
            {
                self.playing_index = at;
            }
        }
        true
    }

    /// Empty the queue, keeping the playing entry (as the only one) unless
    /// `clear_playing`; returns whether the playing entry is gone.
    fn clear_entries(&mut self, clear_playing: bool) -> bool {
        let keep = if clear_playing || self.playing_index >= self.items.len() {
            None
        } else {
            Some(self.items.swap_remove(self.playing_index))
        };
        self.items.clear();
        self.items.extend(keep);
        self.playing_index = 0;
        clear_playing
    }

    fn item_infos(&self) -> Vec<QueueItemInfo> {
        self.items
            .iter()
            .map(|e| QueueItemInfo {
                item_id: e.item_id.clone(),
                playlist_item_id: e.playlist_item_id.clone(),
            })
            .collect()
    }
}

/// Why a readiness gate was opened.
///
/// Two names, deliberately: `wire()` is jellyfin protocol — jellyfin-web
/// matches `GroupStateUpdate.reason` case-sensitively against its own OSD
/// strings, so it may only ever be one of those. `label()` is ours, and is
/// finer-grained on purpose: FIVE distinct situations all broadcast
/// `"Unpause"` to clients, and collapsing them in telemetry is exactly what
/// made the 2026-07-28 group-watch wedge unreadable — `gate opened,
/// reason=Unpause` cannot distinguish a queue advance from a resume being
/// held on a buffering member, and those two have opposite diagnoses.
///
/// Metric labels are a dashboard contract: bounded, stable, and asserted
/// distinct in `gate_reason_labels_are_distinct_and_stable`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GateReason {
    /// A gated group seek — the only reason carrying a non-zero `not_before`.
    Seek,
    /// An explicit resume held on the members currently flagged buffering.
    BufferingUnpause,
    /// `SetNewQueue` — every member is loading a fresh queue.
    QueueChange,
    /// `SetPlaylistItem` — a jump to another entry in the existing queue.
    PlaylistItem,
    NextItem,
    PreviousItem,
    /// A gate restored from a snapshot that predates reason persistence. Its
    /// own bucket rather than a guess: attributing it to a real reason would
    /// put fabricated counts on a dashboard.
    Restored,
}

impl GateReason {
    /// The `GroupStateUpdate.reason` string broadcast to clients. Matched
    /// case-sensitively by jellyfin-web — never widen this set to make a
    /// metric read better; add a `label()` variant instead.
    fn wire(self) -> &'static str {
        match self {
            GateReason::Seek => "Seek",
            GateReason::BufferingUnpause
            | GateReason::QueueChange
            | GateReason::PlaylistItem
            | GateReason::NextItem
            | GateReason::PreviousItem
            | GateReason::Restored => "Unpause",
        }
    }

    /// The metric/log label. Exhaustive by construction so a new variant is a
    /// compile error here rather than a silently mislabelled series.
    pub fn label(self) -> &'static str {
        match self {
            GateReason::Seek => "seek",
            GateReason::BufferingUnpause => "buffering_unpause",
            GateReason::QueueChange => "queue_change",
            GateReason::PlaylistItem => "playlist_item",
            GateReason::NextItem => "next_item",
            GateReason::PreviousItem => "previous_item",
            GateReason::Restored => "restored",
        }
    }

    /// How long this gate may hold the group before the anti-wedge fires.
    ///
    /// Not one number, because the two kinds of wait are not alike. A queue
    /// change or a seek is waiting on clients that are genuinely LOADING, and
    /// measured real acks run to 18.1s (four days of production gates: bulk
    /// under 3s, tail 15.5s and 18.1s) — cutting the global bound would
    /// truncate legitimate waits and start the group without members that were
    /// about to arrive.
    ///
    /// A `BufferingUnpause` gate is different in kind. A human pressed play, so
    /// the wait is being experienced from the instant it opens rather than
    /// discovered 30s later; and its holdouts are precisely the members flagged
    /// buffering, which B137 established frequently CANNOT ack at all — the
    /// freeze paused them and jellyfin-web posts Ready only on a transition.
    /// Waiting 30s on a member that has no way to answer is not patience, it is
    /// a hang. Bound it hard; a member genuinely still buffering re-reports
    /// `BufferingStart` and re-freezes the group (V19), the same contract the
    /// supersede in B137 relies on.
    fn timeout_ms(self) -> u64 {
        match self {
            GateReason::BufferingUnpause => UNPAUSE_GATE_TIMEOUT_MS,
            // B182 — a seek does not load a new item, so it cannot inherit the
            // timeout sized for loading one. See `SEEK_GATE_TIMEOUT_MS`.
            GateReason::Seek => SEEK_GATE_TIMEOUT_MS,
            // These four DO load a new item, which is what `READY_TIMEOUT_MS`
            // is sized for (measured acks out to 18.1s). `Restored` keeps it
            // because a gate rebuilt from a snapshot cannot know which it was.
            GateReason::QueueChange
            | GateReason::PlaylistItem
            | GateReason::NextItem
            | GateReason::PreviousItem
            | GateReason::Restored => READY_TIMEOUT_MS,
        }
    }

    /// Inverse of `label()`, for a gate restored from a snapshot. An unknown
    /// string (a snapshot written by a NEWER build during a rolling deploy)
    /// maps to `Restored` rather than panicking or guessing.
    fn from_label(s: &str) -> GateReason {
        match s {
            "seek" => GateReason::Seek,
            "buffering_unpause" => GateReason::BufferingUnpause,
            "queue_change" => GateReason::QueueChange,
            "playlist_item" => GateReason::PlaylistItem,
            "next_item" => GateReason::NextItem,
            "previous_item" => GateReason::PreviousItem,
            _ => GateReason::Restored,
        }
    }
}

/// How a V19 buffering freeze ENDED.
///
/// The freeze is the one piece of group state with no client-visible trace:
/// it broadcasts a bare `Pause`, indistinguishable from a user pressing
/// pause. So "the group is frozen because someone is buffering" and "the
/// group is paused" looked identical in the record, and a freeze that ended
/// only because a viewer manually seeked out of it left nothing behind at
/// all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FreezeOutcome {
    /// The last buffering member signalled recovery and the group resumed on
    /// its own. The healthy path.
    Recovered,
    /// A deliberate play/pause/seek overrode the freeze. Distinguishes "it
    /// healed" from "a human had to intervene" — the 2026-07-28 wedge ended
    /// this way, via a manual seek, after the group sat frozen for 11.3s.
    Superseded,
    /// `BUFFERING_MAX_MS` fired: the member never reported recovery and the
    /// group was force-unfrozen. Always a defect.
    AntiWedge,
}

impl FreezeOutcome {
    pub fn label(self) -> &'static str {
        match self {
            FreezeOutcome::Recovered => "recovered",
            FreezeOutcome::Superseded => "superseded",
            FreezeOutcome::AntiWedge => "anti_wedge",
        }
    }
}

/// How a readiness gate ENDED. Every gate terminates in exactly one of these,
/// so the four buckets sum to the number of gates opened — if they ever fail
/// to, a code path is dropping a gate without saying so.
///
/// The bucket that matters is `AntiWedge`: it is the difference between "the
/// group waited and then everyone was ready" and "the group hung until a
/// timeout rescued it". Those were indistinguishable before this existed,
/// which is why the 2026-07-28 wedge had to be found by reading raw lines
/// rather than by a query.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GateOutcome {
    /// Every member acked. The healthy path.
    Resolved,
    /// The `READY_TIMEOUT_MS` anti-wedge fired: at least one member never
    /// acked and the group was force-started without it. Always a defect,
    /// even though the group recovers.
    AntiWedge,
    /// A deliberate play/pause overrode the gate before it could resolve.
    Superseded,
    /// A new gate opened over this one (e.g. a seek during a queue change).
    Replaced,
}

impl GateOutcome {
    pub fn label(self) -> &'static str {
        match self {
            GateOutcome::Resolved => "resolved",
            GateOutcome::AntiWedge => "anti_wedge",
            GateOutcome::Superseded => "superseded",
            GateOutcome::Replaced => "replaced",
        }
    }
}

/// Record a gate's terminal outcome. One call per gate, on every path that
/// ends one — the counter is only meaningful if it is exhaustive.
fn record_gate_outcome(reason: GateReason, opened_at: tokio::time::Instant, outcome: GateOutcome) {
    let waited = opened_at.elapsed();
    metrics::counter!(
        "pharos_syncplay_gate_total",
        "reason" => reason.label(),
        "outcome" => outcome.label(),
    )
    .increment(1);
    metrics::histogram!(
        "pharos_syncplay_gate_wait_seconds",
        "reason" => reason.label(),
        "outcome" => outcome.label(),
    )
    .record(waited.as_secs_f64());
}

/// How a `NextItem` request was resolved. Every request ends in exactly one
/// of these — if they ever fail to sum to the request count, a path is
/// returning without recording an outcome. Instrumented BEFORE the B226 fix
/// lands (ODD): B37's existing `pli_is_stale` dedupe only catches a request
/// naming a DIFFERENT entry than current, so production shows ~4 of 16
/// auto-advance transitions as two back-to-back `advanced` with no
/// `end_of_queue`/`stale` between them — the double-advance this counter
/// exists to make visible.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NextItemOutcome {
    /// `playing_index` moved to the next entry. The common case.
    Advanced,
    /// B37 — the request named an entry other than current; ignored.
    Stale,
    /// Already on the last queue entry; a no-op, previously silent.
    EndOfQueue,
    /// B226 — the request named the current entry (or sent none at all)
    /// inside `NEXT_ITEM_DEBOUNCE_MS` of it becoming current; ignored.
    Debounced,
}

impl NextItemOutcome {
    fn label(self) -> &'static str {
        match self {
            NextItemOutcome::Advanced => "advanced",
            NextItemOutcome::Stale => "stale",
            NextItemOutcome::EndOfQueue => "end_of_queue",
            NextItemOutcome::Debounced => "debounced",
        }
    }
}

fn record_next_item_outcome(outcome: NextItemOutcome) {
    metrics::counter!(
        "pharos_syncplay_next_item_total",
        "outcome" => outcome.label(),
    )
    .increment(1);
}

/// What became of a native `setItem` (014 US9), counted as
/// `pharos_syncplay_move_to_item_total{outcome}`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MoveToItemOutcome {
    /// The group's queue is now the item.
    Moved,
    /// The sender moved from an entry that is no longer playing; ignored.
    Stale,
    /// The sender is not a member of this group; ignored.
    NotInGroup,
    /// No item named; ignored.
    NoItem,
}

impl MoveToItemOutcome {
    fn label(self) -> &'static str {
        match self {
            MoveToItemOutcome::Moved => "moved",
            MoveToItemOutcome::Stale => "stale",
            MoveToItemOutcome::NotInGroup => "not_in_group",
            MoveToItemOutcome::NoItem => "no_item",
        }
    }
}

fn record_move_to_item_outcome(outcome: MoveToItemOutcome) {
    metrics::counter!(
        "pharos_syncplay_move_to_item_total",
        "outcome" => outcome.label(),
    )
    .increment(1);
}

/// What became of a group-tracks command (US7). The label set is the dashboard
/// contract for `pharos_group_tracks_total`, asserted in
/// `tracks_outcome_labels_are_distinct_and_stable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TracksOutcome {
    /// The group's choice, or the member's following, changed and was announced.
    Applied,
    /// The sender is not in the group's roster; nothing changed.
    NotInGroup,
    /// Nothing to change: the group already had that choice, or the member
    /// already followed (or did not follow) as asked.
    Unchanged,
    /// The pick was made on a queue entry the group has since moved on from;
    /// stream indexes belong to one item, so it is dropped (B37).
    Stale,
}

impl TracksOutcome {
    pub fn label(self) -> &'static str {
        match self {
            TracksOutcome::Applied => "applied",
            TracksOutcome::NotInGroup => "not_in_group",
            TracksOutcome::Unchanged => "unchanged",
            TracksOutcome::Stale => "stale",
        }
    }
}

fn record_tracks_outcome(outcome: TracksOutcome) {
    metrics::counter!("pharos_group_tracks_total", "outcome" => outcome.label()).increment(1);
}

/// What became of a member's "keep watching the end" (B1027). The label set
/// is the contract for `pharos_group_next_hold_total`, asserted in
/// `next_hold_outcome_labels_are_distinct_and_stable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextHoldOutcome {
    /// The hold was recorded and announced to every member.
    Applied,
    /// The sender is not in the group's roster.
    NotInGroup,
    /// The playing entry was already held.
    Unchanged,
    /// The hold names an entry the group has since moved on from (B37).
    Stale,
    /// The group plays nothing, so there is no end to hold.
    NoItem,
}

impl NextHoldOutcome {
    pub fn label(self) -> &'static str {
        match self {
            NextHoldOutcome::Applied => "applied",
            NextHoldOutcome::NotInGroup => "not_in_group",
            NextHoldOutcome::Unchanged => "unchanged",
            NextHoldOutcome::Stale => "stale",
            NextHoldOutcome::NoItem => "no_item",
        }
    }
}

/// What became of a member's reaction (FR-907). The `outcome` label of
/// `pharos_group_reaction_total`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReactionOutcome {
    /// Passed on to every other member.
    Sent,
    /// The sender is not in the group's roster.
    NotInGroup,
    /// The sender reacted less than [`REACTION_MIN_GAP`] ago: dropped.
    Throttled,
}

impl ReactionOutcome {
    pub fn label(self) -> &'static str {
        match self {
            ReactionOutcome::Sent => "sent",
            ReactionOutcome::NotInGroup => "not_in_group",
            ReactionOutcome::Throttled => "throttled",
        }
    }
}

/// The shortest gap between two reactions from one member that are both
/// passed on, so a held key or a script cannot flood the group.
pub const REACTION_MIN_GAP: std::time::Duration = std::time::Duration::from_millis(750);

/// Pass `sender`'s reaction on to the rest of the group.
fn react(
    state: &mut GroupState,
    sender: MemberId,
    reaction: crate::messages::Reaction,
) -> ReactionOutcome {
    if !state.members.contains_key(&sender) {
        return ReactionOutcome::NotInGroup;
    }
    let now = tokio::time::Instant::now();
    if let Some(last) = state.last_reaction.get(&sender) {
        if now.duration_since(*last) < REACTION_MIN_GAP {
            return ReactionOutcome::Throttled;
        }
    }
    state.last_reaction.insert(sender, now);
    state.broadcast_except(
        sender,
        ServerMsg::Reacted {
            reaction,
            by: sender,
        },
    );
    ReactionOutcome::Sent
}

fn record_next_hold_outcome(outcome: NextHoldOutcome) {
    metrics::counter!("pharos_group_next_hold_total", "outcome" => outcome.label()).increment(1);
}

/// The playback state a member was hydrated with when it joined, reconnected,
/// or acked late. Bounded label set — asserted distinct in
/// `hydrate_states_have_distinct_labels`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HydrateState {
    /// Group is playing: the member was aimed at an EXTRAPOLATED position.
    Playing,
    /// Group is paused: the member was aimed at a stored position.
    Paused,
    /// Group has no playback at all — the member was told nothing.
    Idle,
}

impl HydrateState {
    fn label(self) -> &'static str {
        match self {
            HydrateState::Playing => "playing",
            HydrateState::Paused => "paused",
            HydrateState::Idle => "idle",
        }
    }
}

/// Record one member hydration. `anchor_age` is `Some` only for the playing
/// case, where the position sent is the anchor plus that age — the term that
/// grows without bound when an anchor stops being refreshed, and the one
/// number that says whether a joiner was aimed somewhere real.
fn record_hydrate(state: HydrateState, anchor_age_ms: Option<u64>) {
    metrics::counter!(
        "pharos_syncplay_hydrate_total",
        "state" => state.label(),
    )
    .increment(1);
    if let Some(age_ms) = anchor_age_ms {
        metrics::histogram!("pharos_syncplay_hydrate_anchor_age_seconds")
            .record(age_ms as f64 / 1000.0);
    }
}

/// How far past an item's runtime the model must reach before the group is
/// settled at the end rather than merely clamped.
///
/// A probed duration is not exact, so settling the instant the model touches
/// it would pause a group a second early on a rounding difference. The clamp
/// alone is harmless and immediate; the STATE change waits until the model is
/// unambiguously past the end, where no plausible probe error explains it.
const EOF_SETTLE_GRACE_MS: u64 = 10_000;

/// Bound an extrapolated position by the item's runtime.
///
/// The group derives position as `anchor + wall-clock elapsed`, which is only
/// true while playback is really advancing at 1×. It keeps counting through
/// the film ending, every client closing its tab, or a local pause whose
/// command never arrived — so the value grows without limit. On 2026-08-15 a
/// group left Playing for 3 h 42 m aimed a joiner at 5 h 39 m, past the end of
/// any film, and that joiner's player clamped to the final segment and stuck
/// there (T114).
///
/// `None` runtime means the item did not resolve: no bound is known, so none
/// is applied. Inventing one would be worse than the drift.
fn clamp_to_runtime(raw_ms: u64, runtime_ms: Option<u64>) -> u64 {
    match runtime_ms {
        Some(runtime) => raw_ms.min(runtime),
        None => raw_ms,
    }
}

/// The readiness gate: while `Some`, the group is in `Waiting` and will not
/// broadcast the pending `Play`/`Pause` until every member in `pending` has
/// reported `Ready` (or `deadline` fires — the anti-wedge timeout).
struct WaitingGate {
    pending: HashSet<MemberId>,
    /// Why this gate exists. Carried so the RESOLVE and TIMEOUT paths can name
    /// it too — knowing a gate opened is useless without knowing which gate
    /// the later outcome belongs to.
    reason: GateReason,
    /// When the gate opened, for `waited_ms` on its outcome. Monotonic, not
    /// persisted: a gate restored on another pod re-arms from the takeover,
    /// since an instant from another process's clock means nothing here.
    opened_at: tokio::time::Instant,
    /// B38 — server-clock instant (the broadcast command's `at_server_ms`)
    /// before which NO legitimate `Ready` can exist: clients execute the
    /// command AT that time, so an earlier Ready is a spurious player
    /// transition (e.g. the pause wiggle right after a Seek broadcast) and
    /// must not count toward the gate. 0 = no scheduled command (queue-change
    /// gates), accept immediately.
    not_before_server_ms: u64,
    /// Whether the group should be `Playing` (true) or `Paused` (false) once
    /// the gate resolves — e.g. a seek while paused resolves to paused.
    resume_playing: bool,
    position_ms: u64,
    deadline: tokio::time::Instant,
}

/// Last broadcast playback state. V19 — kept on the actor so a late
/// joiner (or a network-blip reconnect) immediately syncs to the
/// group's current position instead of staying frozen at its own
/// startup time.
#[derive(Debug, Clone, Copy)]
enum PlaybackState {
    Idle,
    Playing {
        position_ms: u64,
        /// `server_ms_now()` at the moment of the last `Play`.
        anchor_server_ms: u64,
    },
    Paused {
        position_ms: u64,
    },
}

struct GroupState {
    id: GroupId,
    /// Wall-clock (unix ms) time base. `server_ms` is measured as
    /// `unix_now_ms() - epoch_unix_ms`, so ANY replica derives the same
    /// monotonic-looking clock from the same epoch — the property that lets a
    /// group's actor migrate to another replica after a deploy without shifting
    /// already-scheduled `at_server_ms` instants. (Replica wall clocks are
    /// NTP-synced; on the single-node cluster they are the same clock.)
    epoch_unix_ms: u64,
    members: HashMap<MemberId, MemberRec>,
    leader: Option<MemberId>,
    group_paused_due_to_buffering: bool,
    /// When the V19 buffering freeze started (monotonic; NOT persisted). Arms
    /// the buffering anti-wedge deadline in the actor loop so a member that
    /// buffers forever — or vanishes mid-buffer without a `BufferingEnd` —
    /// can never freeze the group past `BUFFERING_MAX_MS`. `None` whenever the
    /// group is not frozen for buffering. (B55.)
    buffering_since: Option<tokio::time::Instant>,
    /// B184 — when an `Unpause` last SUPERSEDED a V19 buffering freeze.
    ///
    /// B137 made an explicit resume override the freeze and clear every
    /// member's flag, on the reasoning that a frozen member has no player
    /// transition left to make and so can never prove recovery; the V19
    /// guarantee was to be "preserved by re-report". Re-report does work — and
    /// when the member has NOT recovered it works immediately, which is a loop,
    /// not a recovery. Measured live 2026-08-01: freeze (20.9s, superseded) →
    /// re-freeze 3s later → freeze (30.0s, superseded), across which playback
    /// advanced from 13.4s to 16.5s. Two seconds of video on repeat for a
    /// minute, which is what the room actually experiences.
    ///
    /// Monotonic, NOT persisted: it bounds a loop measured in seconds, and a
    /// replica takeover that forgets it costs one extra supersede.
    freeze_superseded_at: Option<tokio::time::Instant>,
    /// Intent captured when the V19 buffering freeze engages: was the group
    /// PLAYING at that moment (→ resume Playing when it lifts) or not. Without
    /// it, every freeze-recovery path force-resumed Playing — so a user pause
    /// during/around a member's buffer, or a track-change reload while already
    /// paused, played the group out from under the pause. Persisted so a
    /// mid-freeze replica takeover resumes to the right state.
    buffering_resume_playing: bool,
    /// When the CURRENT queue entry (`queue.playing_index`) became current —
    /// set wherever `playing_index` changes (`SetNewQueue`, `SeedQueue`,
    /// `SetPlaylistItem`, `NextItem`, `PreviousItem`). Monotonic and NOT
    /// persisted, like `buffering_since`/`freeze_superseded_at` above: it
    /// bounds a race measured in seconds (B226's `NEXT_ITEM_DEBOUNCE_MS`), and
    /// a replica takeover that forgets it simply treats the item as "old" —
    /// i.e. never debounces — which is the safe default (never block a
    /// legitimate `NextItem` after a restart/handoff).
    item_started_at: Option<tokio::time::Instant>,
    /// B226 — when the current item became current VIA A `NextItem` ADVANCE
    /// specifically, as opposed to any other queue change. Narrower than
    /// `item_started_at` on purpose: the production race is two back-to-back
    /// `/SyncPlay/NextItem` requests, so only a `NextItem` itself should ever
    /// be eligible to debounce the NEXT `NextItem` — a `NextItem` arriving
    /// just after `SetNewQueue`/`SeedQueue`/`SetPlaylistItem`/`PreviousItem`
    /// is a normal first press and must not be suppressed. Cleared (`None`)
    /// by every one of those other transitions. Not persisted, like
    /// `item_started_at`.
    next_item_advanced_at: Option<tokio::time::Instant>,
    /// B1362 — since when the group has not been playing, as the prune tick
    /// last saw it; `None` while it plays. Monotonic and NOT persisted: a
    /// takeover starts the count again, which only ever keeps a group longer.
    idle_since: Option<tokio::time::Instant>,
    playback: PlaybackState,
    queue: PlayQueue,
    /// B183 — whether the current queue has ever been BROADCAST, as opposed to
    /// only seeded into server state by `SeedQueue`.
    ///
    /// A seed deliberately sends nobody a `PlayQueue`: it exists so the creator
    /// is not reloaded mid-episode, and it fills server state alone. The cost
    /// is that NO client is bound to the server-minted `playlist_item_id` — the
    /// seed's own log says so, `creator_bound = false` — and a group in that
    /// state cannot start a joiner. Measured on the deployment 2026-08-01: a
    /// member joined a seed-only group three times in 90s and never sent a
    /// single `Ready`, while the same member joined a broadcast-backed group
    /// and readied in 5s.
    ///
    /// `true` by default so a group restored from a snapshot never re-promotes:
    /// it has necessarily broadcast already, and a spurious promote would
    /// reload every member's player after a deploy.
    queue_broadcast: bool,
    /// The group's audio and subtitle choice (US7). Not persisted: a takeover
    /// starts the group with no choice, and the next change sets it.
    tracks: GroupTracks,
    /// The queue entry `tracks` was chosen for; a different playing entry
    /// clears them (the new item's streams differ).
    tracks_pli: Option<String>,
    /// The queue entry whose end the group keeps watching, and who asked
    /// (B1027). Only meaningful while that entry plays. Not persisted.
    next_held: Option<(String, MemberId)>,
    /// When each member last had a reaction passed on (FR-907). Not persisted.
    last_reaction: HashMap<MemberId, tokio::time::Instant>,
    /// `Some` while the readiness gate is open (group is `Waiting`).
    waiting: Option<WaitingGate>,
    /// Display name shown in the join dialog (set from `/SyncPlay/New`).
    group_name: String,
    /// How outbound `ServerMsg`s reach members. `LocalDelivery` on the
    /// single-replica path (straight to local sinks); `BusDelivery` under
    /// Postgres (publish to every replica). The actor never touches sinks.
    delivery: Arc<dyn Delivery>,
    /// Where the group snapshot is persisted after each mutation (Phase B4.3c).
    /// `None` on the single-replica / SQLite path (groups never leave the
    /// process); `Some` under Postgres so another replica can take over.
    persistence: Option<Arc<dyn GroupPersistence>>,
}

impl GroupState {
    fn new(
        id: GroupId,
        epoch_unix_ms: u64,
        delivery: Arc<dyn Delivery>,
        persistence: Option<Arc<dyn GroupPersistence>>,
    ) -> Self {
        Self {
            id,
            epoch_unix_ms,
            members: HashMap::new(),
            leader: None,
            group_paused_due_to_buffering: false,
            buffering_since: None,
            freeze_superseded_at: None,
            buffering_resume_playing: false,
            item_started_at: None,
            next_item_advanced_at: None,
            idle_since: None,
            playback: PlaybackState::Idle,
            queue: PlayQueue::default(),
            // A fresh group has no queue at all; the first real broadcast sets this.
            queue_broadcast: true,
            tracks: GroupTracks::default(),
            tracks_pli: None,
            next_held: None,
            last_reaction: HashMap::new(),
            waiting: None,
            group_name: "Watch Party".to_string(),
            delivery,
            persistence,
        }
    }

    /// Write the current snapshot to the persistence sink (fire-and-forget).
    /// No-op when persistence isn't wired (single-replica path). A serialize
    /// failure (not reachable for this plain data) simply skips the write; the
    /// next mutation re-attempts.
    fn persist(&self) {
        if let Some(p) = &self.persistence {
            if let Ok(json) = serde_json::to_string(&self.to_persist()) {
                p.persist(self.id, self.epoch_unix_ms, json);
            }
        }
    }

    fn server_ms_now(&self) -> u64 {
        unix_now_ms().saturating_sub(self.epoch_unix_ms)
    }

    /// Coarse playback state for snapshots / `StateUpdate`.
    fn play_state(&self) -> GroupPlayState {
        if self.waiting.is_some() {
            return GroupPlayState::Waiting;
        }
        match self.playback {
            PlaybackState::Idle => GroupPlayState::Idle,
            PlaybackState::Playing { .. } => GroupPlayState::Playing,
            PlaybackState::Paused { .. } => GroupPlayState::Paused,
        }
    }

    fn current_position_ms(&self) -> u64 {
        clamp_to_runtime(self.raw_position_ms(), self.current_item_runtime_ms())
    }

    /// The position BEFORE the runtime clamp — what the wall-clock model
    /// believes. Kept separate so the end-of-item check can see how far past
    /// the end the model has actually run, which the clamped value hides.
    fn raw_position_ms(&self) -> u64 {
        match self.playback {
            PlaybackState::Idle => 0,
            PlaybackState::Paused { position_ms } => position_ms,
            PlaybackState::Playing {
                position_ms,
                anchor_server_ms,
            } => position_ms + self.server_ms_now().saturating_sub(anchor_server_ms),
        }
    }

    /// Runtime of the item the queue is currently on, when known.
    fn current_item_runtime_ms(&self) -> Option<u64> {
        self.queue
            .items
            .get(self.queue.playing_index)
            .and_then(|e| e.runtime_ms)
    }

    /// B1362 — how long the group has gone without playing as of `now`,
    /// starting the count on the first tick that finds it not playing and
    /// clearing it on any tick that finds it playing. Counted from the tick,
    /// not from the pause itself, so it can only ever run late by one tick.
    fn idle_ms(&mut self, now: tokio::time::Instant) -> u64 {
        if matches!(self.playback, PlaybackState::Playing { .. }) {
            self.idle_since = None;
            return 0;
        }
        let since = *self.idle_since.get_or_insert(now);
        now.saturating_duration_since(since).as_millis() as u64
    }

    /// Settle a group whose model has run past the end of its item.
    ///
    /// The clamp keeps every READ honest, but on its own the model goes on
    /// counting, so the group reports Playing forever and a joiner is told to
    /// start a finished film. This is the bounded state change: once the model
    /// is past the end by more than [`EOF_SETTLE_GRACE_MS`] — far enough that a
    /// probe-duration rounding error cannot explain it — the group settles
    /// Paused at the end, which is what actually happened in the room.
    ///
    /// Returns whether it settled, so the caller can log it once rather than
    /// on every tick.
    fn settle_if_past_end(&mut self) -> bool {
        if !matches!(self.playback, PlaybackState::Playing { .. }) {
            return false;
        }
        let Some(runtime) = self.current_item_runtime_ms() else {
            return false;
        };
        if self.raw_position_ms() <= runtime.saturating_add(EOF_SETTLE_GRACE_MS) {
            return false;
        }
        self.playback = PlaybackState::Paused {
            position_ms: runtime,
        };
        true
    }

    /// Send one member the current queue + playback state so it (re)syncs to the
    /// group — used both for a fresh join and for a socket reconnect. Never
    /// mutates group state (esp. never advances `playing_index`).
    fn send_catch_up(&self, member_id: MemberId) {
        if !self.queue.items.is_empty() {
            // Instrument the outbound handshake: the PLI a member is hydrated
            // with is what its later Ready must echo to satisfy a gate. A
            // seeded group mints a server-side PLI the creator never received,
            // so logging exactly which PLI each member was handed makes the
            // seed mismatch visible instead of inferred.
            tracing::info!(
                group = %self.id,
                member = %member_id,
                pli = self.current_playlist_item_id().unwrap_or(""),
                position_ms = self.current_position_ms(),
                is_playing = matches!(self.playback, PlaybackState::Playing { .. }),
                "syncplay: sent catch-up PlayQueue to member"
            );
            self.send_one(
                member_id,
                ServerMsg::PlayQueue {
                    reason: "user_joined".into(),
                    items: self.queue.item_infos(),
                    playing_index: self.queue.playing_index,
                    start_position_ms: self.current_position_ms(),
                    is_playing: matches!(self.playback, PlaybackState::Playing { .. }),
                    repeat_mode: self.queue.repeat_mode.clone(),
                    shuffle_mode: self.queue.shuffle_mode.clone(),
                    // Reuse the queue's current change-timestamp (do NOT bump) —
                    // this is the same queue the client may already have, so it
                    // must look NO newer or the client re-processes it.
                    last_update_unix_ms: self.queue.updated_unix_ms,
                },
            );
            if let Some((pli, by)) = self.held_next() {
                self.send_one(
                    member_id,
                    ServerMsg::NextHeld {
                        playlist_item_id: pli.to_string(),
                        by,
                    },
                );
            }
        }
        self.send_playback_state(member_id);
    }

    /// The hold on the playing entry's end, if it is held (B1027).
    fn held_next(&self) -> Option<(&str, MemberId)> {
        let (pli, by) = self.next_held.as_ref()?;
        (Some(pli.as_str()) == self.current_playlist_item_id()).then_some((pli.as_str(), *by))
    }

    /// Send just the live playback command (Play, or Seek+Pause) to a single
    /// member — the current position/state WITHOUT the `PlayQueue`. Used to
    /// resume a member that already loaded the current item but missed the
    /// group's live Play/Pause (see the late-`Ready` path in `MemberReady`).
    /// Re-sending the `PlayQueue` here would make jellyfin-web reload the
    /// player from scratch, so this deliberately omits it.
    fn send_playback_state(&self, member_id: MemberId) {
        let server_ms = self.server_ms_now();
        match self.playback {
            // A joiner hydrated into an idle group is told NOTHING — the same
            // shape as the seeded-but-unbound queue (B186), where the only
            // evidence was a line that did not appear. Say so.
            PlaybackState::Idle => {
                record_hydrate(HydrateState::Idle, None);
                tracing::info!(
                    group = %self.id,
                    member = %member_id,
                    state = HydrateState::Idle.label(),
                    "syncplay: hydrated member with no playback state"
                );
            }
            PlaybackState::Playing {
                position_ms,
                anchor_server_ms,
            } => {
                // `elapsed` is the whole extrapolation: the position this
                // member is told to start at is the anchor PLUS however long
                // the group has been running on that anchor. An anchor that
                // stopped being refreshed keeps inflating this until a joiner
                // is aimed past the end of the item and its player clamps to
                // the final segment — invisible before this line, because the
                // catch-up `PlayQueue` beside it was logged and the `Play`
                // that actually places the playhead was not.
                let elapsed = server_ms.saturating_sub(anchor_server_ms);
                let at_server_ms = server_ms + MIN_LEAD_MS;
                // Clamped, like every other read of the position. This is the
                // path that actually places a joiner's playhead, so an
                // unclamped value here is the whole T114 failure: aimed past
                // the end, the player lands on the final segment and stops.
                let sent_position_ms =
                    clamp_to_runtime(position_ms + elapsed, self.current_item_runtime_ms());
                record_hydrate(HydrateState::Playing, Some(elapsed));
                tracing::info!(
                    group = %self.id,
                    member = %member_id,
                    state = HydrateState::Playing.label(),
                    position_ms = sent_position_ms,
                    anchor_position_ms = position_ms,
                    anchor_age_ms = elapsed,
                    at_server_ms,
                    lead_ms = MIN_LEAD_MS,
                    "syncplay: hydrated member with playback state"
                );
                self.send_one(
                    member_id,
                    ServerMsg::Play {
                        by: Some(MemberId::CATCH_UP),
                        at_server_ms,
                        position_ms: sent_position_ms,
                    },
                );
            }
            PlaybackState::Paused { position_ms } => {
                // A single Pause suffices: jellyfin-web's schedulePause seeks
                // to the command's PositionTicks after pausing. (This also
                // survives the client's pre-time-sync queue, which keeps only
                // the LAST queued command.)
                let position_ms = clamp_to_runtime(position_ms, self.current_item_runtime_ms());
                let at_server_ms = server_ms + MIN_LEAD_MS;
                // No anchor: a paused position is stored outright, so there is
                // no extrapolation to report. Recording a 0 age here would be
                // a lie that reads as "freshly anchored" on a dashboard.
                record_hydrate(HydrateState::Paused, None);
                tracing::info!(
                    group = %self.id,
                    member = %member_id,
                    state = HydrateState::Paused.label(),
                    position_ms,
                    at_server_ms,
                    lead_ms = MIN_LEAD_MS,
                    "syncplay: hydrated member with playback state"
                );
                self.send_one(
                    member_id,
                    ServerMsg::Pause {
                        by: Some(MemberId::CATCH_UP),
                        at_server_ms,
                        position_ms,
                    },
                );
            }
        }
    }

    /// Force ONE returning member to reseat its playhead via a real `Seek`,
    /// instead of trusting `send_catch_up`'s passive `Play{position_ms}` to
    /// reposition a client that has been stalled long enough
    /// ([`FORCE_RESEEK_AFTER_OUTAGE_MS`]) that drift correction has already
    /// failed once this reconnect cycle.
    ///
    /// Sends `Seek` ALONE, not `Seek` then `Play` — a reconnect is exactly
    /// when a client's clock offset is coldest, and jellyfin-web's
    /// pre-time-sync command queue keeps only the LAST queued command (the
    /// `Pause` case above survives it for the same reason: it is the only
    /// message in flight). Two back-to-back sends here would risk the queue
    /// collapsing to just the trailing `Play`, silently dropping the `Seek`
    /// and reintroducing the exact drift this exists to fix. A real `Seek`
    /// is a player transition, so V139 (`jellyfin-web posts Ready only on a
    /// transition`) guarantees this member reports back; `MemberReady`'s
    /// existing "no gate open, group already Playing" branch already heals a
    /// late Ready with a freshly-computed `send_playback_state` — reused
    /// as-is rather than duplicated here.
    ///
    /// Deliberately does NOT go through `enter_waiting`/`resolve_waiting`: that
    /// machinery's resume (`start_playing`) broadcasts `Play` to the WHOLE
    /// group, which would re-hitch alison and jana's already-fine playback for
    /// the sake of correcting jana alone. Nobody else needs to wait on this
    /// member's ack — the rest of the group already committed to the current
    /// timeline — so this sends directly to just this one sink and touches no
    /// shared group state. Idle when a group-wide gate is already open (own
    /// `state.waiting`), a live buffering freeze, or the group isn't Playing:
    /// this is a courtesy correction for the common steady-Playing case, not a
    /// reason to contend with whatever the shared gate machinery is already
    /// reasoning about.
    fn force_reseek_one(&self, member_id: MemberId, outage_secs: f64) {
        if self.waiting.is_some() || self.group_paused_due_to_buffering {
            return;
        }
        let PlaybackState::Playing {
            position_ms,
            anchor_server_ms,
        } = self.playback
        else {
            return;
        };
        let server_ms = self.server_ms_now();
        let elapsed = server_ms.saturating_sub(anchor_server_ms);
        let at_server_ms = server_ms + MIN_LEAD_MS;
        let sent_position_ms =
            clamp_to_runtime(position_ms + elapsed, self.current_item_runtime_ms());
        metrics::counter!("pharos_syncplay_forced_reseek_total").increment(1);
        tracing::info!(
            group = %self.id,
            member = %member_id,
            outage_secs,
            position_ms = sent_position_ms,
            "syncplay: forcing a real seek for a member returning from a long socket outage"
        );
        self.send_one(
            member_id,
            ServerMsg::Seek {
                by: Some(MemberId::CATCH_UP),
                at_server_ms,
                position_ms: sent_position_ms,
            },
        );
    }

    /// Broadcast the current queue to every member (Jellyfin `PlayQueue`).
    /// This is the single funnel for a *real* queue change, so it bumps the
    /// queue's change-timestamp — kept strictly monotonic so two changes in the
    /// same wall-clock millisecond still each look newer to the client's
    /// `LastUpdate <=` staleness guard.
    fn broadcast_play_queue(&mut self, reason: &str, is_playing: bool, start_position_ms: u64) {
        self.queue.updated_unix_ms = unix_now_ms().max(self.queue.updated_unix_ms + 1);
        // Every member now holds this queue and its `playlist_item_id`, so the
        // group is bound and a joiner can be started from it (B183).
        self.queue_broadcast = true;
        tracing::info!(
            group = %self.id,
            reason,
            pli = self.current_playlist_item_id().unwrap_or(""),
            start_position_ms,
            is_playing,
            recipients = self.members.len(),
            "syncplay: broadcast PlayQueue"
        );
        self.broadcast(ServerMsg::PlayQueue {
            reason: reason.to_string(),
            items: self.queue.item_infos(),
            playing_index: self.queue.playing_index,
            start_position_ms,
            is_playing,
            repeat_mode: self.queue.repeat_mode.clone(),
            shuffle_mode: self.queue.shuffle_mode.clone(),
            last_update_unix_ms: self.queue.updated_unix_ms,
        });
        self.clear_tracks_if_item_changed();
        self.clear_hold_if_item_changed();
    }

    /// A hold is for one visit to an entry: once another entry plays it is
    /// over, so coming back to the held entry counts down again (B1027).
    fn clear_hold_if_item_changed(&mut self) {
        if self
            .next_held
            .as_ref()
            .is_some_and(|(pli, _)| Some(pli.as_str()) != self.current_playlist_item_id())
        {
            self.next_held = None;
        }
    }

    /// The group's tracks were chosen for one queue entry; once another plays
    /// they are meaningless, so clear them and tell the members.
    fn clear_tracks_if_item_changed(&mut self) {
        if self.tracks == GroupTracks::default()
            || self.tracks_pli.as_deref() == self.current_playlist_item_id()
        {
            return;
        }
        self.tracks = GroupTracks::default();
        self.tracks_pli = None;
        self.broadcast(ServerMsg::Tracks {
            tracks: GroupTracks::default(),
        });
    }

    /// Turn a queue that was only SEEDED into one every member actually holds.
    ///
    /// A seeded queue has never been sent to anyone: the seed deliberately
    /// declines to broadcast so a creator mid-film is not reloaded, and its own
    /// log records the cost as `creator_bound = false`. Until it is promoted, no
    /// client holds the server-minted `playlist_item_id`, so a group command has
    /// no queue entry on the client to apply against — the server dispatches it
    /// and nothing happens.
    ///
    /// Returns whether a promotion actually occurred.
    fn promote_seed_only_queue(&mut self, trigger: &str) -> bool {
        if self.queue_broadcast || self.queue.items.is_empty() {
            return false;
        }
        let is_playing = matches!(self.playback, PlaybackState::Playing { .. });
        let position_ms = self.current_position_ms();
        tracing::info!(
            group = %self.id,
            trigger,
            position_ms,
            is_playing,
            members = self.members.len(),
            "syncplay: promoting a seed-only queue to a broadcast (B183/B186)"
        );
        metrics::counter!(
            "pharos_syncplay_queue_promoted_total",
            "trigger" => trigger.to_owned(),
        )
        .increment(1);
        self.broadcast_play_queue("new_playlist", is_playing, position_ms);
        for mid in self.members.keys().copied().collect::<Vec<_>>() {
            self.send_playback_state(mid);
        }
        true
    }

    /// Whether the group is playing or about to be: during a readiness gate
    /// `playback` is parked Paused while the gate's `resume_playing` says what
    /// it settles to (right after SetNewQueue / SetPlaylistItem).
    fn intends_playing(&self) -> bool {
        matches!(self.playback, PlaybackState::Playing { .. })
            || self.waiting.as_ref().is_some_and(|w| w.resume_playing)
    }

    /// Broadcast a queue edit that leaves playback as it is (Queue, QueueNext,
    /// RemoveItems, MoveItem): `IsPlaying` and the start position are the
    /// group's live ones, as in Jellyfin's `GetPlayQueueUpdate`.
    fn broadcast_queue_edit(&mut self, reason: &str) {
        let is_playing = self.intends_playing();
        let position_ms = self.current_position_ms();
        self.broadcast_play_queue(reason, is_playing, position_ms);
    }

    /// The `playlist_item_id` of the queue entry the group currently plays.
    fn current_playlist_item_id(&self) -> Option<&str> {
        self.queue
            .items
            .get(self.queue.playing_index)
            .map(|e| e.playlist_item_id.as_str())
    }

    /// Replace the queue with `item_ids`, playing `playing_index` from
    /// `start_position_ms`, and hold the group until every member is ready
    /// on it. `item_runtimes_ms` is index-aligned with `item_ids`.
    fn set_new_queue(
        &mut self,
        item_ids: Vec<String>,
        item_runtimes_ms: &[Option<u64>],
        playing_index: usize,
        start_position_ms: u64,
    ) {
        self.queue.items = item_ids
            .into_iter()
            .enumerate()
            .map(|(i, item_id)| QueueEntry {
                item_id,
                playlist_item_id: Uuid::new_v4().simple().to_string(),
                // Index-aligned by construction (the caller maps over this
                // same list). A short or absent vec reads as unknown, which
                // leaves the position unclamped — never misassigns another
                // item's duration to this one.
                runtime_ms: item_runtimes_ms.get(i).copied().flatten(),
            })
            .collect();
        self.queue.playing_index = playing_index.min(self.queue.items.len().saturating_sub(1));
        self.item_started_at = Some(tokio::time::Instant::now());
        self.next_item_advanced_at = None;
        self.broadcast_play_queue("new_playlist", true, start_position_ms);
        // Settle playback at the NEW item's start before the gate opens.
        // Without this, `self.playback` still holds the previous item's
        // `Playing{old_pos, old_anchor}` through the whole gate — so the new
        // item's BufferingStart reads a stale Playing and broadcasts a Pause
        // at the old (growing) position, and a join/reconnect mid-gate is
        // told to play the new item from the old position. (SeekTo settles
        // Paused first for the same reason.)
        self.playback = PlaybackState::Paused {
            position_ms: start_position_ms,
        };
        let pending = self.follower_ids();
        self.enter_waiting(pending, true, start_position_ms, GateReason::QueueChange, 0);
    }

    /// B37 — a client-reported `PlaylistItemId` that names anything OTHER
    /// than the current queue entry is STALE: the client hasn't applied the
    /// latest queue change yet (or its old player raced a teardown
    /// transition). `None` (legacy / ws-native callers) is never stale.
    fn pli_is_stale(&self, pli: &Option<String>) -> bool {
        match (pli.as_deref(), self.current_playlist_item_id()) {
            (Some(sent), Some(current)) => sent != current,
            _ => false,
        }
    }

    /// How long the current queue entry has been current, in milliseconds.
    /// `None` when unknown — a group hydrated from a snapshot (B226: never
    /// persisted) or one that has never changed item.
    fn item_age_ms(&self) -> Option<u64> {
        self.item_started_at
            .map(|t| u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX))
    }

    /// B226 — true when the current item became current recently enough, AND
    /// so little of it has played, that a `NextItem` naming it (or carrying no
    /// `PlaylistItemId`) is almost certainly the jellyfin-web async race on
    /// [`NEXT_ITEM_DEBOUNCE_MS`], not a deliberate second press.
    /// `item_started_at` unknown (hydrated, or a group that never changed
    /// item) never debounces — see the field's own doc comment.
    fn next_item_recently_started(&self) -> bool {
        let Some(advanced_at) = self.next_item_advanced_at else {
            return false;
        };
        let age_ms = u64::try_from(advanced_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        age_ms < NEXT_ITEM_DEBOUNCE_MS && self.current_position_ms() < NEXT_ITEM_DEBOUNCE_MS
    }

    /// Re-send the CURRENT play queue to one member (catch-up). Deliberately
    /// keeps `updated_unix_ms` unchanged: jellyfin-web applies a PlayQueue
    /// only when its LastUpdate is NEWER than what it has, so an up-to-date
    /// client drops this as a duplicate while a behind client (the one whose
    /// stale Ready triggered it) applies it and loads the right item.
    fn send_play_queue_to(&self, member_id: MemberId) {
        tracing::info!(
            group = %self.id,
            member = %member_id,
            pli = self.current_playlist_item_id().unwrap_or(""),
            "syncplay: re-sent PlayQueue to one member"
        );
        self.send_one(
            member_id,
            ServerMsg::PlayQueue {
                reason: "set_current_item".to_string(),
                items: self.queue.item_infos(),
                playing_index: self.queue.playing_index,
                start_position_ms: 0,
                is_playing: matches!(self.playback, PlaybackState::Playing { .. }),
                repeat_mode: self.queue.repeat_mode.clone(),
                shuffle_mode: self.queue.shuffle_mode.clone(),
                last_update_unix_ms: self.queue.updated_unix_ms,
            },
        );
    }

    /// The members a readiness gate may wait on: everyone not opted out via
    /// `SetIgnoreWait` (a halted client never posts `Ready`, so waiting on it
    /// only ever runs the gate into the anti-wedge timeout).
    fn follower_ids(&self) -> HashSet<MemberId> {
        self.members
            .iter()
            // A gate only waits on members that opted in AND have a live socket:
            // a disconnected member can never ack, so including it freezes the
            // group until the 30s anti-wedge (it stays in the roster for the
            // reconnect grace and rejoins gates once its socket is back).
            // Only Players ack: a Controller or CastSeat never will (V139, V161).
            .filter(|(_, m)| m.kind == MemberKind::Player && !m.ignore_wait && m.connected)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Drop every V19 buffering-freeze bookkeeping field. A deliberate pause, a
    /// seek, or a resume all supersede an in-flight freeze; this is the ONE
    /// place those flags are cleared so no path forgets one (a stray
    /// `buffering_since` re-arms the anti-wedge and phantom-resumes the group
    /// ~30s later). Does not touch `playback`.
    /// `outcome` attributes the end of the freeze. Only the FIRST call while a
    /// freeze is live records — later calls see the flag already down and
    /// no-op, which is what makes attribution correct where the paths nest:
    /// `resume_after_buffering` reports `Recovered` and then delegates to
    /// `start_playing`, whose own clear would otherwise re-report it as
    /// `Superseded`.
    fn clear_buffering_freeze(&mut self, outcome: FreezeOutcome) {
        if self.group_paused_due_to_buffering {
            let held = self
                .buffering_since
                .map(|t| t.elapsed())
                .unwrap_or_default();
            let still_buffering = self.members.values().filter(|m| m.buffering).count();
            tracing::info!(
                group = %self.id,
                outcome = outcome.label(),
                held_ms = held.as_millis() as u64,
                still_buffering,
                "syncplay: buffering freeze lifted"
            );
            metrics::counter!(
                "pharos_syncplay_buffering_freeze_total",
                "outcome" => outcome.label(),
            )
            .increment(1);
            metrics::histogram!(
                "pharos_syncplay_buffering_freeze_seconds",
                "outcome" => outcome.label(),
            )
            .record(held.as_secs_f64());
        }
        self.group_paused_due_to_buffering = false;
        self.buffering_since = None;
        self.buffering_resume_playing = false;
    }

    /// Lift a V19 buffering freeze, resuming per the intent captured when it
    /// engaged: `Playing` if the group was playing (the normal mid-play stall),
    /// else settle `Paused` (a freeze that engaged around a paused group / a
    /// user paused during the freeze). Clears the freeze bookkeeping either way.
    /// Caller must ensure the freeze should lift (no buffering members, no open
    /// readiness gate). `outcome` says why it lifts — the last holder recovered
    /// or left (`Recovered`), or the deadline forced it (`AntiWedge`).
    ///
    /// `recovered_at_ms` is the position the recovering member reported it is
    /// already PLAYING from, when known. It stalled there and jellyfin-web
    /// only reported the stall 3 s later, so it is behind the frozen room;
    /// jellyfin-web never seeks a player that is behind a Play, and sync
    /// correction is off by default, so resuming the room at once left that
    /// member permanently behind. Real Jellyfin delays everyone else's Unpause
    /// by the lag instead (`WaitingGroupState`, "is recovering, group will
    /// resume in {Delay}") — the room pauses a moment longer and the member
    /// meets it at the frozen position (B210).
    fn resume_after_buffering(&mut self, outcome: FreezeOutcome, recovered_at_ms: Option<u64>) {
        let position_ms = self.current_position_ms();
        let resume_playing = self.buffering_resume_playing;
        // Report BEFORE delegating: `start_playing` clears the freeze too, and
        // whichever call lands first owns the attribution.
        self.clear_buffering_freeze(outcome);
        if resume_playing {
            let behind_ms = recovered_at_ms
                .map(|r| position_ms.saturating_sub(r))
                .unwrap_or(0);
            let catch_up_ms = behind_ms.min(MAX_RESUME_CATCH_UP_MS);
            if behind_ms > 0 {
                tracing::info!(
                    group = %self.id,
                    frozen_position_ms = position_ms,
                    recovered_at_ms = recovered_at_ms.unwrap_or(0),
                    behind_ms,
                    catch_up_ms,
                    capped = behind_ms > catch_up_ms,
                    "syncplay: resume delayed so the recovering member catches the room up"
                );
                metrics::histogram!("pharos_syncplay_resume_catch_up_seconds")
                    .record(catch_up_ms as f64 / 1000.0);
            }
            self.start_playing_after(position_ms, "Ready", catch_up_ms, None);
        } else {
            self.playback = PlaybackState::Paused { position_ms };
            self.broadcast(ServerMsg::StateUpdate {
                state: GroupPlayState::Paused,
                reason: "Ready".into(),
            });
        }
    }

    /// The position the model reaches at `server_ms` (clamped to the item's
    /// runtime). For a paused or idle group this is the stored position.
    fn position_at_ms(&self, server_ms: u64) -> u64 {
        let raw = match self.playback {
            PlaybackState::Idle => 0,
            PlaybackState::Paused { position_ms } => position_ms,
            PlaybackState::Playing {
                position_ms,
                anchor_server_ms,
            } => position_ms + server_ms.saturating_sub(anchor_server_ms),
        };
        clamp_to_runtime(raw, self.current_item_runtime_ms())
    }

    /// Freeze playback into `Paused` at the position clients reach at
    /// `at_server_ms` — the Pause's own `When` — and return it (Idle stays Idle
    /// at 0). The value every outbound `Pause` must carry: jellyfin-web's
    /// `schedulePause` pauses AT `When` and then seeks to the command's
    /// PositionTicks, so a position taken at issue time rewinds every client by
    /// the lead, and a missing one seeks them to 0:00.
    fn freeze_paused_position(&mut self, at_server_ms: u64) -> u64 {
        let position_ms = self.position_at_ms(at_server_ms);
        if !matches!(self.playback, PlaybackState::Idle) {
            self.playback = PlaybackState::Paused { position_ms };
        }
        position_ms
    }

    /// Start group playback NOW: anchor `Playing` and broadcast the scheduled
    /// `Play` + `StateUpdate`. `reason` must be one of jellyfin-web's OSD
    /// strings ('Unpause' / 'Ready' — matched case-sensitively).
    fn start_playing(&mut self, position_ms: u64, reason: &str, by: Option<MemberId>) {
        self.start_playing_after(position_ms, reason, 0, by);
    }

    /// `start_playing` with the schedule pushed out by `extra_lead_ms` beyond
    /// the ordinary transport lead — the room waits that much longer before
    /// unpausing, which is how a member already playing from behind catches
    /// it up (B210). A member already at the position simply unpauses later.
    fn start_playing_after(
        &mut self,
        position_ms: u64,
        reason: &str,
        extra_lead_ms: u64,
        by: Option<MemberId>,
    ) {
        let server_ms = self.server_ms_now();
        let at_server_ms = server_ms + self.lead_time_ms().max(extra_lead_ms);
        // C — anchor at the SCHEDULED start instant (`at_server_ms`), NOT `now`.
        // Clients play `position_ms` AT `at_server_ms` (Jellyfin's `When`), so
        // anchoring at `now` made the server model run `lead_time` ahead of every
        // client: each pause then broadcast a position `lead` in the future,
        // clients jumped forward on pause, and the persisted paused position
        // re-anchored on resume — the forward creep compounded per pause.
        // Anchoring at `at_server_ms` makes `current_position_ms` read exactly
        // what clients play (and `position_ms` during the pre-roll window, where
        // the saturating_sub clamps the not-yet-started playback to the start).
        self.playback = PlaybackState::Playing {
            position_ms,
            anchor_server_ms: at_server_ms,
        };
        self.clear_buffering_freeze(FreezeOutcome::Superseded);
        self.broadcast(ServerMsg::Play {
            at_server_ms,
            position_ms,
            by,
        });
        self.broadcast(ServerMsg::StateUpdate {
            state: GroupPlayState::Playing,
            reason: reason.to_string(),
        });
    }

    /// Open the readiness gate: enter `Waiting` until every member in
    /// `pending` reports `Ready` (or the anti-wedge deadline fires), then
    /// start (or re-pause) the group. `pending` must only contain members
    /// that WILL post a `Ready` — i.e. players about to load/buffer something
    /// (a queue change or a just-broadcast Seek). jellyfin-web only posts
    /// `Ready` on a player transition, so gating on an idle paused player
    /// deadlocks until the timeout.
    fn enter_waiting(
        &mut self,
        pending: HashSet<MemberId>,
        resume_playing: bool,
        position_ms: u64,
        reason: GateReason,
        not_before_server_ms: u64,
    ) {
        // An empty group can't resolve a gate; nothing to wait on.
        if self.members.is_empty() {
            return;
        }
        // A gate opening over a live one ends that one. Account for it rather
        // than dropping it silently, or the outcome counter stops summing to
        // the number of gates opened and the `anti_wedge` share is understated.
        if let Some(prev) = self.waiting.take() {
            tracing::info!(
                group = %self.id,
                gate = prev.reason.label(),
                superseded_by = reason.label(),
                waited_ms = prev.opened_at.elapsed().as_millis() as u64,
                pending = prev.pending.len(),
                "syncplay: readiness gate replaced"
            );
            record_gate_outcome(prev.reason, prev.opened_at, GateOutcome::Replaced);
        }
        // Name the members being waited ON, not just how many. `pending=1` was
        // the whole record of the 2026-07-28 wedge: it could not say WHICH
        // member held the group, so answering "why did play do nothing?"
        // required correlating three other log streams by hand.
        tracing::info!(
            group = %self.id,
            pending = pending.len(),
            pending_members = ?pending.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
            resume_playing,
            position_ms,
            reason = reason.wire(),
            gate = reason.label(),
            not_before_server_ms,
            lead_ms = self.lead_time_ms(),
            "syncplay: readiness gate opened"
        );
        // B137 — a gate opened while a V19 freeze is armed must not RESET the
        // clock the group is already running against. The freeze's anti-wedge
        // arm is skipped whenever a gate is in flight ("that path owns the
        // resume"), so opening a gate silently swapped a deadline that had
        // already been counting down for a fresh full-length one: on
        // 2026-07-28 a resume pressed 8s into a freeze pushed recovery from
        // 19:51:01 out to 19:51:09. Cap at the earlier of the two — a gate may
        // shorten the wait the group is under, never lengthen it.
        let mut deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(reason.timeout_ms());
        if let Some(since) = self.buffering_since {
            let freeze_deadline = since + std::time::Duration::from_millis(BUFFERING_MAX_MS);
            if freeze_deadline < deadline {
                tracing::info!(
                    group = %self.id,
                    gate = reason.label(),
                    inherited_ms = (freeze_deadline - tokio::time::Instant::now()).as_millis() as u64,
                    "syncplay: gate inherits the armed buffering deadline rather than restarting it"
                );
                deadline = freeze_deadline;
            }
        }
        self.waiting = Some(WaitingGate {
            pending,
            reason,
            opened_at: tokio::time::Instant::now(),
            resume_playing,
            position_ms,
            not_before_server_ms,
            deadline,
        });
        // Nobody to wait on (e.g. every member opted out of waits): resolve
        // straight away — no Waiting broadcast, no timeout detour.
        if self.waiting.as_ref().is_some_and(|w| w.pending.is_empty()) {
            self.resolve_waiting(GateOutcome::Resolved);
            return;
        }
        self.broadcast(ServerMsg::StateUpdate {
            state: GroupPlayState::Waiting,
            reason: reason.wire().to_string(),
        });
    }

    /// Resolve the readiness gate: schedule the pending `Play` (or settle
    /// `Paused`) and broadcast it. Called when the last member reports
    /// `Ready`, or when the anti-wedge timeout fires.
    fn resolve_waiting(&mut self, outcome: GateOutcome) {
        let Some(w) = self.waiting.take() else {
            return;
        };
        // `outcome` distinguishes "everyone acked" from "the anti-wedge fired
        // and we started without them" — the same call resolves both, and the
        // second is a defect that used to be indistinguishable from the first.
        tracing::info!(
            group = %self.id,
            resume_playing = w.resume_playing,
            position_ms = w.position_ms,
            gate = w.reason.label(),
            outcome = outcome.label(),
            waited_ms = w.opened_at.elapsed().as_millis() as u64,
            "syncplay: readiness gate resolved"
        );
        record_gate_outcome(w.reason, w.opened_at, outcome);
        if w.resume_playing {
            self.start_playing(w.position_ms, "Ready", None);
        } else {
            // The members already applied the Seek broadcast at gate entry and
            // sit paused at the position — re-sending it would re-trigger their
            // seek→Ready cycle. Just settle the group state. Clear any freeze
            // bookkeeping too (defence: SeekTo clears it up front, but this
            // keeps the invariant that a settled-Paused group holds no freeze).
            self.clear_buffering_freeze(FreezeOutcome::Superseded);
            self.playback = PlaybackState::Paused {
                position_ms: w.position_ms,
            };
            self.broadcast(ServerMsg::StateUpdate {
                state: GroupPlayState::Paused,
                reason: "Ready".into(),
            });
        }
    }

    /// Cancel the open gate because a deliberate play/pause overrode it. Named
    /// rather than `waiting = None` so the gate is accounted for: a silently
    /// dropped gate is a gate whose wait time and reason never reach the
    /// counter, which understates how often gates are opened needlessly.
    fn cancel_gate(&mut self, outcome: GateOutcome) {
        let Some(w) = self.waiting.take() else {
            return;
        };
        tracing::info!(
            group = %self.id,
            gate = w.reason.label(),
            outcome = outcome.label(),
            waited_ms = w.opened_at.elapsed().as_millis() as u64,
            pending = w.pending.len(),
            pending_members = ?w.pending.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
            "syncplay: readiness gate cancelled"
        );
        record_gate_outcome(w.reason, w.opened_at, outcome);
    }

    /// Ack the open readiness gate for a member that is PRESENT and signalling
    /// readiness (`Ready` or `BufferingEnd`, or opting out via `SetIgnoreWait`):
    /// drop it from the pending set and resolve if it was the last holdout — but
    /// ONLY once the gated command's scheduled `at_server_ms` has arrived (B38).
    /// An ack before that instant is a stale player transition (the pause-wiggle
    /// right after a Seek broadcast, or a pre-seek `BufferingEnd`): counting it
    /// resolves the gate early and fires `Play` before clients run their
    /// scheduled seek, snapping everyone back to the pre-seek position. Returns
    /// whether the gate resolved. No-op when no gate is open or the ack is
    /// premature (the member stays pending until its real, post-schedule ack).
    fn ack_gate(&mut self, member_id: MemberId) -> bool {
        let now = self.server_ms_now();
        let premature = self
            .waiting
            .as_ref()
            .is_some_and(|w| now < w.not_before_server_ms);
        if premature {
            tracing::debug!(
                group = %self.id, member = %member_id,
                "syncplay: gate ack before the scheduled command time — ignored (B38)"
            );
            return false;
        }
        let (was_pending, remaining) = self
            .waiting
            .as_mut()
            .map(|w| (w.pending.remove(&member_id), w.pending.len()))
            .unwrap_or((false, 0));
        let resolved = was_pending && remaining == 0;
        // Instrument the gate-ack receipt: the success path was previously
        // silent, so a gate that ran to the anti-wedge timeout gave no way to
        // tell whether NO ack arrived or an arriving ack was not counted. Name
        // the member, whether it was actually in the pending set, and how many
        // holdouts remain (0 + resolved = this ack released the group).
        tracing::info!(
            group = %self.id,
            member = %member_id,
            was_pending,
            remaining_pending = remaining,
            resolved,
            "syncplay: readiness gate ack"
        );
        if resolved {
            self.resolve_waiting(GateOutcome::Resolved);
        }
        resolved
    }

    /// Perform a gated group SEEK to `position_ms`. Reconciles any in-flight
    /// V19 buffering freeze (a seek re-buffers everyone, so the old freeze is
    /// moot — but capture its play intent first, since the freeze forced
    /// `Paused`), preserves the play/pause intent (an open Seek gate carries the
    /// true one; B58), broadcasts the Seek NOW so clients can ACK it, and opens
    /// a readiness gate on the followers with `not_before = at_server_ms` so a
    /// pre-schedule ack can't resolve it early (B38). Shared by the HTTP
    /// `SeekTo` and the leader/native `LeaderSeek` so both behave identically.
    fn seek_to(&mut self, position_ms: u64, by: Option<MemberId>) {
        let was_frozen_playing =
            self.group_paused_due_to_buffering && self.buffering_resume_playing;
        self.clear_buffering_freeze(FreezeOutcome::Superseded);
        let resume = match self.waiting.as_ref() {
            Some(w) => w.resume_playing,
            None => was_frozen_playing || matches!(self.playback, PlaybackState::Playing { .. }),
        };
        let at_server_ms = self.server_ms_now() + self.lead_time_ms();
        self.playback = PlaybackState::Paused { position_ms };
        self.broadcast(ServerMsg::Seek {
            at_server_ms,
            position_ms,
            by,
        });
        let pending = self.follower_ids();
        self.enter_waiting(pending, resume, position_ms, GateReason::Seek, at_server_ms);
    }

    /// Lowest-MemberId-wins election among Players. Deterministic, no voting
    /// needed.
    fn elect_leader(&mut self) {
        // A Controller or CastSeat never acks and has no player to command, so
        // while any Player is connected only Players are candidates. With no
        // connected Player the pool is the whole roster, so a group of only
        // non-players still has a leader.
        let any_player = self
            .members
            .values()
            .any(|m| m.kind == MemberKind::Player && m.connected);
        let candidates = || {
            self.members
                .iter()
                .filter(move |(_, m)| !any_player || (m.kind == MemberKind::Player && m.connected))
        };
        // Prefer the lowest-id member that is still LIVE (seen within
        // MEMBER_TTL_MS). A dead-socket ghost lingers in the roster for up to
        // ~150s before the T83 prune removes it; electing it as leader would
        // make every leader-gated command (Play/Pause/Seek) error with
        // NotLeader for the real, live members until the prune fires. Fall back
        // to plain lowest-id when none look live (e.g. right after a deploy,
        // before anyone has re-pinged) so the group is never leaderless.
        let now = tokio::time::Instant::now();
        let live_min = candidates()
            .filter(|(_, m)| {
                now.saturating_duration_since(m.last_seen).as_millis() as u64 <= MEMBER_TTL_MS
            })
            .map(|(id, _)| *id)
            .min();
        self.leader = live_min.or_else(|| candidates().map(|(id, _)| *id).min());
    }

    /// True when a non-Player leads while a connected Player could.
    fn leader_should_yield_to_player(&self) -> bool {
        let leads_non_player = self
            .leader
            .and_then(|id| self.members.get(&id))
            .is_some_and(|m| m.kind != MemberKind::Player);
        leads_non_player
            && self
                .members
                .values()
                .any(|m| m.kind == MemberKind::Player && m.connected)
    }

    fn lead_time_ms(&self) -> u64 {
        let half_max_rtt = self
            .members
            .values()
            .map(|m| m.offset.max_rtt_ms() / 2)
            .max()
            .unwrap_or(0);
        // B38 — clamp: an unclamped lead let one member's pathological RTT
        // schedule every command tens of seconds into the future for the
        // WHOLE group (observed live: ~40s frozen seek). A member whose real
        // half-RTT exceeds the cap gets its command slightly in the past and
        // heals via drift correction — vastly better than freezing everyone.
        MIN_LEAD_MS + half_max_rtt.min(MAX_HALF_RTT_LEAD_MS)
    }

    /// V19: one slow / wedged member must not block the actor or delay
    /// broadcasts to everyone else. Delivery is fire-and-forget (a full sink
    /// drops; the member reconciles via the next state catch-up).
    ///
    /// Broadcasts are expanded over the actor's OWN roster (not the replica's
    /// sink table) so a socket that registered its sink before its `AddMember`
    /// was processed receives nothing until the actor admits it — see the
    /// delivery module docs.
    fn broadcast(&self, msg: ServerMsg) {
        for mid in self.members.keys() {
            self.delivery.deliver(*mid, msg.clone());
        }
    }

    /// Broadcast to everyone except one member (the "someone joined"
    /// notification the joiner itself must not receive).
    fn broadcast_except(&self, except: MemberId, msg: ServerMsg) {
        for mid in self.members.keys() {
            if *mid != except {
                self.delivery.deliver(*mid, msg.clone());
            }
        }
    }

    fn send_one(&self, to: MemberId, msg: ServerMsg) {
        self.delivery.deliver(to, msg);
    }

    /// A Controller and a CastSeat share this cast binding.
    fn cast_is_paired(&self, cast: &CastBinding) -> bool {
        let has = |kind: MemberKind| {
            self.members
                .values()
                .any(|m| m.kind == kind && m.cast.as_ref() == Some(cast))
        };
        has(MemberKind::Controller) && has(MemberKind::CastSeat)
    }

    /// A CastSeat whose Controller exists is folded into the Controller's
    /// roster entry, so join and leave broadcasts must not name it.
    fn is_hidden_seat(&self, member_id: MemberId) -> bool {
        self.members.get(&member_id).is_some_and(|m| {
            m.kind == MemberKind::CastSeat
                && m.cast.as_ref().is_some_and(|c| self.cast_is_paired(c))
        })
    }

    /// The roster as clients see it. A user casting to a TV has a Controller
    /// and a CastSeat bound to the same cast (same TV, same owner); they show as
    /// ONE entry, the Controller's, with the TV as `device`. Derived on every
    /// call and never stored, so the underlying members are untouched.
    /// What a group list shows of this group: its name, who is in it and
    /// who leads, and its queue (which decides who may see it). Not its play
    /// state, which a pause or a member buffering flips.
    fn listing(&self) -> Listing {
        Listing {
            name: self.group_name.clone(),
            members: self
                .member_summaries()
                .into_iter()
                .map(|m| (m.member_id, m.name, m.is_leader))
                .collect(),
            queue: self.queue.items.iter().map(|e| e.item_id.clone()).collect(),
            playing: self.queue.playing_index,
        }
    }

    fn member_summaries(&self) -> Vec<MemberSummary> {
        let paired = |cast: &CastBinding| self.cast_is_paired(cast);
        let mut out: Vec<_> = self
            .members
            .iter()
            .filter(|(_, m)| {
                !(m.kind == MemberKind::CastSeat && m.cast.as_ref().is_some_and(paired))
            })
            .map(|(id, m)| {
                let pair = m
                    .cast
                    .as_ref()
                    .filter(|c| m.kind == MemberKind::Controller && paired(c));
                let seat_leads = pair.is_some_and(|c| {
                    self.members.iter().any(|(sid, s)| {
                        s.kind == MemberKind::CastSeat
                            && s.cast.as_ref() == Some(c)
                            && Some(*sid) == self.leader
                    })
                });
                MemberSummary {
                    member_id: *id,
                    name: m.name.clone(),
                    is_leader: Some(*id) == self.leader || seat_leads,
                    device: pair.map(|c| c.tv.clone()),
                }
            })
            .collect();
        out.sort_by_key(|s| s.member_id);
        out
    }

    fn cast_seats(&self) -> Vec<CastSeatInfo> {
        let mut seats: Vec<CastSeatInfo> = self
            .members
            .iter()
            .filter(|(_, m)| m.kind == MemberKind::CastSeat)
            .filter_map(|(id, m)| {
                let cast = m.cast.clone()?;
                let controller = self
                    .members
                    .iter()
                    .find(|(_, c)| {
                        c.kind == MemberKind::Controller && c.cast.as_ref() == Some(&cast)
                    })
                    .map(|(cid, _)| *cid);
                Some(CastSeatInfo {
                    seat: *id,
                    name: m.name.clone(),
                    cast,
                    controller,
                })
            })
            .collect();
        seats.sort_by_key(|s| s.seat);
        seats
    }

    /// Serialize the whole coordination state to the opaque blob the store
    /// holds (Phase B4.3c). Per-connection data that a re-hydrating replica
    /// re-derives is deliberately dropped: each member's clock offset (re-
    /// estimated from fresh NTP pings on reconnect) and buffering flag (reset —
    /// the client re-reports). The readiness-gate deadline (a `tokio::Instant`,
    /// neither serializable nor portable) is reconstructed on hydrate.
    fn to_persist(&self) -> PersistState {
        PersistState {
            members: self
                .members
                .iter()
                .map(|(id, m)| PersistMember {
                    id: *id,
                    name: m.name.clone(),
                    user: m.user,
                    ignore_wait: m.ignore_wait,
                    kind: m.kind,
                    cast: m.cast.clone(),
                })
                .collect(),
            leader: self.leader,
            group_paused_due_to_buffering: self.group_paused_due_to_buffering,
            buffering_resume_playing: self.buffering_resume_playing,
            playback: match self.playback {
                PlaybackState::Idle => PersistPlayback::Idle,
                PlaybackState::Playing {
                    position_ms,
                    anchor_server_ms,
                } => PersistPlayback::Playing {
                    position_ms,
                    anchor_server_ms,
                },
                PlaybackState::Paused { position_ms } => PersistPlayback::Paused { position_ms },
            },
            queue_items: self
                .queue
                .items
                .iter()
                .map(|e| PersistQueueItem {
                    item_id: e.item_id.clone(),
                    playlist_item_id: e.playlist_item_id.clone(),
                    runtime_ms: e.runtime_ms,
                })
                .collect(),
            playing_index: self.queue.playing_index,
            repeat_mode: self.queue.repeat_mode.clone(),
            shuffle_mode: self.queue.shuffle_mode.clone(),
            queue_updated_unix_ms: self.queue.updated_unix_ms,
            waiting: self.waiting.as_ref().map(|w| PersistWaiting {
                pending: w.pending.iter().copied().collect(),
                resume_playing: w.resume_playing,
                position_ms: w.position_ms,
                reason: w.reason.label().to_string(),
            }),
            group_name: self.group_name.clone(),
        }
    }

    /// Rebuild a group's state from a persisted snapshot (the takeover path).
    /// Members are restored with fresh clock offsets + cleared buffering flags;
    /// a still-open readiness gate gets a fresh deadline so the anti-wedge
    /// timeout still fires on the new owner.
    fn apply_persist(&mut self, ps: PersistState) {
        // Stamp every restored member "seen now", but NOT connected: a
        // hydrated member is one whose socket this replica has never seen. It
        // therefore holds no readiness gate until its `/socket` registers (and
        // `ResyncMember` marks it connected), and (B167) it is never pruned
        // individually at all — only GROUP_ABANDONED_MS can reap it, with the
        // rest of a group nobody came back to.
        // Claiming `connected: true` here asserted a socket that does not
        // exist — which both made gates wait on absent members and put every
        // restored member on the short TTL, evicting one 12 s before its client
        // finished reconnecting.
        let now = tokio::time::Instant::now();
        self.members = ps
            .members
            .into_iter()
            .map(|m| {
                (
                    m.id,
                    MemberRec {
                        own_tracks: false,
                        name: m.name,
                        user: m.user,
                        offset: ClockOffset::default(),
                        buffering: false,
                        ignore_wait: m.ignore_wait,
                        kind: m.kind,
                        cast: m.cast,
                        connected: false,
                        last_seen: now,
                        socket_gone_since: Some((now, SocketGoneCause::Hydrated)),
                    },
                )
            })
            .collect();
        self.leader = ps.leader;
        self.group_paused_due_to_buffering = ps.group_paused_due_to_buffering;
        // Back-fill a frozen-but-fieldless (pre-field) snapshot as "was
        // playing" — a freeze only ever engages from a Playing group.
        self.buffering_resume_playing =
            ps.buffering_resume_playing || ps.group_paused_due_to_buffering;
        // B55 — a group hydrated mid-freeze restores members with cleared
        // buffering flags (they re-report on reconnect), so the BufferingEnd
        // auto-resume can never fire on its own. Re-arm the anti-wedge deadline
        // (fresh, like the readiness gate below) so the new owner resumes
        // instead of squatting frozen forever.
        self.buffering_since = self
            .group_paused_due_to_buffering
            .then(tokio::time::Instant::now);
        self.playback = match ps.playback {
            PersistPlayback::Idle => PlaybackState::Idle,
            PersistPlayback::Playing {
                position_ms,
                anchor_server_ms,
            } => PlaybackState::Playing {
                position_ms,
                anchor_server_ms,
            },
            PersistPlayback::Paused { position_ms } => PlaybackState::Paused { position_ms },
        };
        self.queue.items = ps
            .queue_items
            .into_iter()
            .map(|e| QueueEntry {
                item_id: e.item_id,
                playlist_item_id: e.playlist_item_id,
                runtime_ms: e.runtime_ms,
            })
            .collect();
        self.queue.playing_index = ps.playing_index;
        self.queue.repeat_mode = ps.repeat_mode;
        self.queue.shuffle_mode = ps.shuffle_mode;
        self.queue.updated_unix_ms = ps.queue_updated_unix_ms;
        self.waiting = ps.waiting.map(|w| {
            let reason = GateReason::from_label(&w.reason);
            WaitingGate {
                pending: w.pending.into_iter().collect(),
                reason,
                opened_at: tokio::time::Instant::now(),
                resume_playing: w.resume_playing,
                position_ms: w.position_ms,
                // Not persisted: the spurious-Ready window is ~lead-sized (≤2.2s)
                // and a takeover mid-gate re-arms the deadline anyway.
                not_before_server_ms: 0,
                // Re-armed in full on the new owner, on the bound the gate's own
                // reason sets — a restored seek gate is still a seek gate.
                deadline: tokio::time::Instant::now()
                    + std::time::Duration::from_millis(reason.timeout_ms()),
            }
        });
        self.group_name = ps.group_name;
    }
}

// ---------------------------------------------------------------------------
// Persisted snapshot (Phase B4.3c). Mirrors `GroupState` minus per-connection
// data (sinks, clock offsets, buffering flags) and the non-portable readiness
// deadline — everything a re-hydrating replica re-derives. Serialized to the
// opaque `state_json` the store holds.
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct PersistMember {
    id: MemberId,
    name: String,
    /// `default`: a snapshot written before members recorded their user
    /// loads with none, which can see nothing.
    #[serde(default)]
    user: Option<UserId>,
    /// `default` keeps older snapshots deserializable.
    #[serde(default)]
    ignore_wait: bool,
    /// `default` (Player) keeps pre-cast snapshots loading unchanged.
    #[serde(default)]
    kind: MemberKind,
    #[serde(default)]
    cast: Option<CastBinding>,
}

#[derive(Serialize, Deserialize)]
enum PersistPlayback {
    Idle,
    Playing {
        position_ms: u64,
        anchor_server_ms: u64,
    },
    Paused {
        position_ms: u64,
    },
}

#[derive(Serialize, Deserialize)]
struct PersistQueueItem {
    item_id: String,
    playlist_item_id: String,
    /// `default` so snapshots written before the runtime existed still load —
    /// they restore as "unknown", which leaves the position unclamped exactly
    /// as it was before, rather than failing to deserialise.
    #[serde(default)]
    runtime_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct PersistWaiting {
    pending: Vec<MemberId>,
    resume_playing: bool,
    position_ms: u64,
    /// `GateReason::label()`. `default` (empty) keeps snapshots written before
    /// this field deserializable; it decodes to `Restored`.
    #[serde(default)]
    reason: String,
}

#[derive(Serialize, Deserialize)]
struct PersistState {
    members: Vec<PersistMember>,
    leader: Option<MemberId>,
    group_paused_due_to_buffering: bool,
    /// Resume intent captured when the freeze engaged. `default` keeps older
    /// snapshots (written before this field) deserializable; `apply_persist`
    /// back-fills a frozen-but-fieldless snapshot as "was playing" (the only
    /// state a freeze engages from).
    #[serde(default)]
    buffering_resume_playing: bool,
    playback: PersistPlayback,
    queue_items: Vec<PersistQueueItem>,
    playing_index: usize,
    repeat_mode: String,
    shuffle_mode: String,
    /// Preserve the queue's change-timestamp across a deploy/takeover so a
    /// hydrated replica re-sends the SAME `LastUpdate` and clients don't
    /// re-process the queue. `default` keeps older snapshots deserializable.
    #[serde(default)]
    queue_updated_unix_ms: u64,
    waiting: Option<PersistWaiting>,
    group_name: String,
}

/// Whether a persisted group snapshot's roster contains `member_id` (B24 —
/// membership recovery after a deploy). Member ids are DETERMINISTIC per
/// device (`hub::member_id_for_device`), so a reconnecting device derives the
/// same id the snapshot recorded and the server can re-attach it to its group
/// without the client re-joining. Malformed / older JSON is simply `false`.
pub fn snapshot_contains_member(state_json: &str, member_id: MemberId) -> bool {
    serde_json::from_str::<PersistState>(state_json)
        .map(|ps| ps.members.iter().any(|m| m.id == member_id))
        .unwrap_or(false)
}

/// The display fields of a persisted snapshot, for the `/SyncPlay/List`
/// surface (B28): after a restart — or on a replica that doesn't own the
/// group — the in-memory registry knows nothing, but the party still exists
/// in the store and MUST stay joinable from the client's group picker.
pub struct SnapshotSummary {
    pub group_name: String,
    pub participants: Vec<String>,
    /// The id of each entry of `participants`, in the same order.
    pub participant_ids: Vec<MemberId>,
    /// Each member's user, `None` where the snapshot recorded none.
    pub member_users: Vec<Option<UserId>>,
    pub play_state: GroupPlayState,
    /// Wire item id of every queue entry, in order.
    pub queue_item_ids: Vec<String>,
}

/// Parse a persisted snapshot's display summary. `None` for malformed JSON.
pub fn snapshot_summary(state_json: &str) -> Option<SnapshotSummary> {
    let ps: PersistState = serde_json::from_str(state_json).ok()?;
    let play_state = if ps.waiting.is_some() {
        GroupPlayState::Waiting
    } else {
        match ps.playback {
            PersistPlayback::Idle => GroupPlayState::Idle,
            PersistPlayback::Playing { .. } => GroupPlayState::Playing,
            PersistPlayback::Paused { .. } => GroupPlayState::Paused,
        }
    };
    Some(SnapshotSummary {
        group_name: ps.group_name,
        member_users: ps.members.iter().map(|m| m.user).collect(),
        participant_ids: ps.members.iter().map(|m| m.id).collect(),
        participants: ps.members.into_iter().map(|m| m.name).collect(),
        play_state,
        queue_item_ids: ps.queue_items.into_iter().map(|q| q.item_id).collect(),
    })
}

#[derive(Clone)]
pub struct GroupHandle {
    pub group_id: GroupId,
    pub tx: mpsc::Sender<GroupMsg>,
    /// Wall-clock (unix ms) time base captured at spawn. It IS the actor's
    /// `server_ms` origin (`server_ms = unix_now_ms() - epoch_unix_ms`), so a
    /// member's socket adds a `ServerMsg`'s `at_server_ms` to this to produce
    /// the absolute UTC `When` the Jellyfin client schedules against. Exposed on
    /// the handle so the HTTP layer can stash it in the session hub *before*
    /// `AddMember` triggers any late-joiner catch-up broadcast (else the first
    /// command carries `When = 0`). Persisted with the group snapshot so a new
    /// owner after a deploy reuses the same origin.
    pub epoch_unix_ms: u64,
}

impl GroupHandle {
    /// Spawn a fresh group actor delivering through `delivery` (local sinks on
    /// a single replica, the cross-replica bus under Postgres). No persistence.
    pub fn spawn(group_id: GroupId, delivery: Arc<dyn Delivery>) -> Self {
        Self::spawn_inner(group_id, unix_now_ms(), delivery, None, None, None)
    }

    /// [`Self::spawn`], announcing on `listing` each time what a group list
    /// shows of it changes, and when it ends.
    pub(crate) fn spawn_listed(
        group_id: GroupId,
        delivery: Arc<dyn Delivery>,
        listing: broadcast::Sender<GroupId>,
    ) -> Self {
        Self::spawn_inner(group_id, unix_now_ms(), delivery, None, None, Some(listing))
    }

    /// Spawn a group actor that persists its snapshot after every mutation, and
    /// optionally hydrates its initial state from a prior snapshot (the takeover
    /// path: another replica owned this group before a deploy). `epoch_unix_ms`
    /// must be the group's persisted origin so scheduling stays absolute across
    /// the handoff; for a brand-new group pass `unix_now_ms()`.
    pub fn spawn_persistent(
        group_id: GroupId,
        epoch_unix_ms: u64,
        delivery: Arc<dyn Delivery>,
        persistence: Arc<dyn GroupPersistence>,
        hydrate_from: Option<&str>,
    ) -> Self {
        Self::spawn_persistent_listed(
            group_id,
            epoch_unix_ms,
            delivery,
            persistence,
            hydrate_from,
            None,
        )
    }

    /// [`Self::spawn_persistent`], announcing listing changes as
    /// [`Self::spawn_listed`] does when `listing` is given.
    pub(crate) fn spawn_persistent_listed(
        group_id: GroupId,
        epoch_unix_ms: u64,
        delivery: Arc<dyn Delivery>,
        persistence: Arc<dyn GroupPersistence>,
        hydrate_from: Option<&str>,
        listing: Option<broadcast::Sender<GroupId>>,
    ) -> Self {
        let hydrated =
            hydrate_from.and_then(|json| serde_json::from_str::<PersistState>(json).ok());
        Self::spawn_inner(
            group_id,
            epoch_unix_ms,
            delivery,
            Some(persistence),
            hydrated,
            listing,
        )
    }

    fn spawn_inner(
        group_id: GroupId,
        epoch_unix_ms: u64,
        delivery: Arc<dyn Delivery>,
        persistence: Option<Arc<dyn GroupPersistence>>,
        hydrate: Option<PersistState>,
        listing: Option<broadcast::Sender<GroupId>>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<GroupMsg>(256);
        let mut state = GroupState::new(group_id, epoch_unix_ms, delivery, persistence);
        // A hydrated takeover starts already populated, so it must not treat
        // itself as brand-new (which would terminate on the first empty check).
        // ANY hydration counts as "has had members" (a group only persists
        // after its creator joined) — so a crash-orphaned EMPTY snapshot
        // hydrates into an actor that terminates on its first message and
        // deletes the orphan row, instead of idling forever (B29).
        let mut ever_joined = false;
        if let Some(ps) = hydrate {
            state.apply_persist(ps);
            ever_joined = true;
        }
        tokio::spawn(async move {
            // A brand-new group has no members yet — it must NOT terminate on
            // the empty check before its creator's AddMember lands (else a New
            // that sends anything first, e.g. SetGroupName, kills the group
            // before anyone joins). Only terminate once it has HAD a member and
            // then lost the last one — OR when nobody ever joins within the
            // join deadline (B30: a /SyncPlay/New whose caller's AddMember
            // failed — e.g. no socket registered yet — left an IMMORTAL empty
            // group squatting in the picker forever).
            let spawned_at = tokio::time::Instant::now();
            const NEVER_JOINED_DEADLINE_MS: u64 = 120_000;
            let mut prune_tick =
                tokio::time::interval(std::time::Duration::from_millis(MEMBER_PRUNE_TICK_MS));
            prune_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut listed = state.listing();
            // Listable from the start: the list shows a group before anyone
            // joins it.
            if let Some(listing) = &listing {
                let _ = listing.send(state.id);
            }
            loop {
                // Only a mutating message, or a prune that removed someone,
                // can change what a list shows; clock, ping and snapshot
                // traffic and the gate and buffering timeouts cannot.
                let mut relist = false;
                // Arm the readiness-gate timeout only while waiting, so a
                // silent/wedged member can never block the group forever.
                let deadline = state.waiting.as_ref().map(|w| w.deadline);
                // B55 — arm the buffering anti-wedge deadline only while the
                // group is frozen for buffering.
                let buffering_deadline = state
                    .buffering_since
                    .map(|t| t + std::time::Duration::from_millis(BUFFERING_MAX_MS));
                tokio::select! {
                    maybe = rx.recv() => {
                        let Some(msg) = maybe else { break };
                        // Snapshot/ObserveClock/MemberPing/React don't change
                        // persisted state; skip a write for them (ObserveClock
                        // and the KeepAlive-driven MemberPing are high-frequency,
                        // and a burst of reactions must not queue snapshots).
                        let mutates = persists(&msg);
                        handle(&mut state, msg).await;
                        relist = mutates;
                        if mutates {
                            state.persist();
                        }
                    }
                    _ = async {
                        // `deadline` is Some in this arm (guarded below).
                        tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)).await
                    }, if deadline.is_some() => {
                        // Timeout: drop still-pending members from the gate and
                        // start anyway (anti-wedge). They re-sync via their own
                        // drift correction. A gate with NOBODY pending is not a
                        // hang: its last holdout left inside the lead window and
                        // `release_gate_holds_for` aimed the deadline at the
                        // schedule instant — that is an ordinary resolve.
                        let outcome = match state.waiting.as_ref() {
                            Some(w) if w.pending.is_empty() => GateOutcome::Resolved,
                            _ => GateOutcome::AntiWedge,
                        };
                        if let Some(w) = state.waiting.as_ref() {
                            if outcome == GateOutcome::AntiWedge {
                                tracing::warn!(
                                    group = %state.id,
                                    pending = ?w.pending.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
                                    reason = "anti-wedge timeout",
                                    gate = w.reason.label(),
                                    waited_ms = w.opened_at.elapsed().as_millis() as u64,
                                    frozen_for_buffering = state.group_paused_due_to_buffering,
                                    "syncplay: readiness gate timed out; starting without stragglers"
                                );
                            }
                        }
                        state.resolve_waiting(outcome);
                        state.persist();
                    }
                    _ = async {
                        // `buffering_deadline` is Some in this arm (guarded below).
                        tokio::time::sleep_until(buffering_deadline.unwrap_or_else(tokio::time::Instant::now)).await
                    }, if buffering_deadline.is_some() => {
                        // B55 — the V19 buffering freeze has stood past
                        // BUFFERING_MAX_MS: the buffering member is stuck or gone
                        // without a BufferingEnd. Force-clear every buffering flag
                        // and resume; a member still genuinely buffering re-syncs
                        // via its own drift correction (same contract as the
                        // readiness-gate anti-wedge above). Skip if a readiness
                        // gate is mid-flight — that path owns the resume.
                        tracing::warn!(
                            group = %state.id,
                            reason = "buffering anti-wedge timeout",
                            "syncplay: buffering freeze timed out; resuming group"
                        );
                        for m in state.members.values_mut() {
                            m.buffering = false;
                        }
                        if state.waiting.is_none() {
                            // Resume per the captured intent (Playing normally;
                            // Paused if the freeze engaged around a user pause).
                            // Forced by the deadline: `anti_wedge`, not
                            // `recovered` — every 30 s freeze on 2026-08-28 and
                            // 2026-09-06 was counted as recovered (B209).
                            state.resume_after_buffering(FreezeOutcome::AntiWedge, None);
                        } else {
                            // A gate owns the resume; disarm the freeze so this
                            // arm doesn't spin.
                            state.clear_buffering_freeze(FreezeOutcome::AntiWedge);
                            // B137 — but a `buffering_unpause` gate was opened
                            // ON these very flags, and we have just given up on
                            // them. Clearing the cause while leaving the effect
                            // held the group for a SECOND full timeout: the
                            // flags went at BUFFERING_MAX_MS and the gate ran
                            // on to its own deadline waiting for acks from
                            // members nobody is buffering on any more. Release
                            // it here. Scoped to the gate the freeze itself
                            // created — an unrelated Seek gate keeps its own
                            // deadline, since its members owe a real ack.
                            let owns = state
                                .waiting
                                .as_ref()
                                .is_some_and(|w| w.reason == GateReason::BufferingUnpause);
                            if owns {
                                tracing::warn!(
                                    group = %state.id,
                                    reason = "buffering anti-wedge timeout",
                                    "syncplay: releasing the gate opened on the flags just cleared"
                                );
                                state.resolve_waiting(GateOutcome::AntiWedge);
                            }
                        }
                        state.persist();
                    }
                    _ = prune_tick.tick() => {
                        // T114 — a group left Playing counts on forever, so
                        // settle it once the model is unambiguously past the
                        // end of its item. Done on the existing tick rather
                        // than on a timer of its own: nothing is waiting on
                        // the precise instant, and the position every READ
                        // sees is already clamped.
                        if state.settle_if_past_end() {
                            metrics::counter!("pharos_syncplay_settled_past_end_total")
                                .increment(1);
                            tracing::info!(
                                group = %state.id,
                                position_ms = state.current_position_ms(),
                                pli = state.current_playlist_item_id().unwrap_or(""),
                                "syncplay: group ran past the end of its item — settled at the end"
                            );
                            state.persist();
                        }
                        let now = tokio::time::Instant::now();
                        let silent_ms = |m: &MemberRec| {
                            now.saturating_duration_since(m.last_seen).as_millis() as u64
                        };

                        // T83 — ghost prune, now scoped to the ONLY member that
                        // costs the group anything by staying: one we still
                        // believe holds a socket, gone silent past
                        // MEMBER_TTL_MS. `follower_ids` counts it, so every
                        // readiness gate waits on an ack from a dead TCP peer
                        // until the anti-wedge timeout. It has to go.
                        //
                        // B167 — a DISCONNECTED member is NOT pruned here, at
                        // any age. See GROUP_ABANDONED_MS: it holds nothing, so
                        // eviction buys only a tidier roster, and two graces in
                        // a row proved that no duration separates "gone" from
                        // "slow to reconnect". Its seat is kept until it comes
                        // back or the whole group is abandoned.
                        let ghosts: Vec<(MemberId, u64)> = state
                            .members
                            .iter()
                            .filter(|(_, m)| m.connected && silent_ms(m) > MEMBER_TTL_MS)
                            .map(|(id, m)| (*id, silent_ms(m)))
                            .collect();
                        // A sole member is never removed for silence: that
                        // ends the group under a host waiting for guests. Its
                        // socket closing still frees its gates, and
                        // GROUP_ABANDONED_MS reaps it if nobody returns.
                        let sole = state.members.len() == 1;
                        let ghosts = if sole { Vec::new() } else { ghosts };
                        let pruned_any = !ghosts.is_empty();
                        for (id, silent) in ghosts {
                            // Carry the values the verdict was reached ON.
                            // "pruned as a ghost" alone cost an evening of
                            // reconstruction (B167): the log named neither how
                            // long the member had been silent nor which grace it
                            // was judged against.
                            tracing::info!(
                                group = %state.id, member = %id, connected = true,
                                silent_ms = silent, ttl_ms = MEMBER_TTL_MS,
                                "syncplay: pruning unresponsive member (dead socket)"
                            );
                            metrics::counter!(
                                "pharos_syncplay_member_pruned_total",
                                "connected" => "true",
                                "cause" => "silence_ttl",
                            )
                            .increment(1);
                            remove_member(&mut state, id);
                        }

                        // The retained population, as a number rather than as
                        // an absence of log lines: members holding a seat while
                        // their client reconnects. If this sits high forever,
                        // reconnects are broken — which is exactly what nobody
                        // could see on 2026-07-29.
                        let awaiting = state.members.values().filter(|m| !m.connected).count();
                        metrics::gauge!("pharos_syncplay_members_awaiting_reconnect")
                            .set(awaiting as f64);

                        // B167 / B29 — abandonment is decided for the group as a
                        // whole: nobody holds a socket AND nothing has been heard
                        // from anyone (HTTP commands count) for GROUP_ABANDONED_MS.
                        // This is what still reaps orphaned snapshots after a
                        // restart nobody returns from, without ever thinning a
                        // group that still has someone in it.
                        let quiet_ms = state.members.values().map(silent_ms).min().unwrap_or(0);
                        let abandoned = !state.members.is_empty()
                            && state.members.values().all(|m| !m.connected)
                            && quiet_ms > GROUP_ABANDONED_MS;
                        if abandoned {
                            tracing::info!(
                                group = %state.id,
                                members = state.members.len(),
                                quiet_ms,
                                threshold_ms = GROUP_ABANDONED_MS,
                                cause = DissolveCause::Abandoned.label(),
                                "syncplay: dissolving abandoned group (no sockets, no activity)"
                            );
                            metrics::counter!(
                                "pharos_syncplay_group_dissolved_total",
                                "cause" => DissolveCause::Abandoned.label(),
                            )
                            .increment(1);
                            state.members.clear();
                        }
                        // B1362 — a group nothing has played in for
                        // GROUP_IDLE_MS ends, connected members and all. They
                        // are told, so their clients stop rejoining it.
                        let idle_ms = state.idle_ms(now);
                        let idle = !abandoned
                            && !state.members.is_empty()
                            && idle_ms > GROUP_IDLE_MS;
                        if idle {
                            let connected =
                                state.members.values().filter(|m| m.connected).count();
                            tracing::info!(
                                group = %state.id,
                                members = state.members.len(),
                                connected,
                                idle_ms,
                                threshold_ms = GROUP_IDLE_MS,
                                playback = ?state.play_state(),
                                cause = DissolveCause::Idle.label(),
                                "syncplay: ending idle group (nothing played)"
                            );
                            metrics::counter!(
                                "pharos_syncplay_group_dissolved_total",
                                "cause" => DissolveCause::Idle.label(),
                            )
                            .increment(1);
                            state.broadcast(ServerMsg::GroupLeft);
                            state.members.clear();
                        }
                        if pruned_any || abandoned || idle {
                            relist = true;
                            state.persist();
                        }
                    }
                }
                if let Some(listing) = listing.as_ref().filter(|_| relist) {
                    let now = state.listing();
                    if now != listed {
                        listed = now;
                        let _ = listing.send(state.id);
                    }
                }
                ever_joined |= !state.members.is_empty();
                if ever_joined && state.members.is_empty() {
                    // Had members, now empty → terminate. Registry respawns on
                    // the next Join. Drop the persisted snapshot so a stale group
                    // can't be re-hydrated after everyone has left.
                    if let Some(p) = &state.persistence {
                        p.remove(state.id);
                    }
                    break;
                }
                // B30 — nobody EVER joined within the deadline: the creator's
                // AddMember never arrived (e.g. New without a registered
                // socket). Dissolve instead of squatting in the picker forever.
                if !ever_joined
                    && spawned_at.elapsed().as_millis() as u64 > NEVER_JOINED_DEADLINE_MS
                {
                    tracing::info!(group = %state.id, "syncplay: dissolving never-joined group (join deadline)");
                    if let Some(p) = &state.persistence {
                        p.remove(state.id);
                    }
                    break;
                }
            }
            // Ended: a list must drop it, whatever it showed last.
            if let Some(listing) = &listing {
                let _ = listing.send(state.id);
            }
        });
        Self {
            tx,
            group_id,
            epoch_unix_ms,
        }
    }

    /// Request a `GroupSnapshot` from the actor. Returns `None` when
    /// the actor has terminated (every member left). Used by the HTTP
    /// `/SyncPlay/List` surface.
    pub async fn snapshot(&self) -> Option<GroupSnapshot> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(GroupMsg::Snapshot { reply: tx }).await.ok()?;
        rx.await.ok()
    }
}

/// Remove a member from the roster: re-elect leadership if needed, notify the
/// remaining members, and unblock any readiness gate it was pending in.
/// Shared by the explicit `RemoveMember` (socket teardown / Leave) and the
/// T83 ghost prune.
fn remove_member(state: &mut GroupState, member_id: MemberId) {
    let was_leader = state.leader == Some(member_id);
    let hidden = state.is_hidden_seat(member_id);
    // Capture the display name BEFORE the roster drop — the wire `UserLeft`
    // toast renders this string verbatim (B37: a uuid here reached users).
    let name = state
        .members
        .get(&member_id)
        .map(|m| m.name.clone())
        .unwrap_or_default();
    tracing::info!(group = %state.id, member = %member_id, user = %name, "syncplay: member removed from group");
    state.members.remove(&member_id);
    if was_leader {
        state.elect_leader();
        if let Some(new_leader) = state.leader {
            state.broadcast(ServerMsg::LeaderChange { leader: new_leader });
        }
    }
    if !hidden {
        state.broadcast(ServerMsg::MemberLeft { member_id, name });
    }
    release_gate_holds_for(state, member_id);
}

/// Move leadership off a non-Player once a connected Player exists, announcing
/// the change the same way `remove_member` does (one `LeaderChange`, no
/// playback command).
fn yield_leadership_to_player(state: &mut GroupState) {
    if !state.leader_should_yield_to_player() {
        return;
    }
    state.elect_leader();
    if let Some(new_leader) = state.leader {
        state.broadcast(ServerMsg::LeaderChange { leader: new_leader });
    }
}

/// Free any readiness gate / buffering freeze that is only still waiting on
/// `member_id` because it can no longer ack — because it LEFT (roster already
/// dropped it) or its SOCKET dropped (still in the roster for the reconnect
/// grace, marked disconnected). Never touches the roster; the caller owns that.
fn release_gate_holds_for(state: &mut GroupState, member_id: MemberId) {
    // Drop it from the pending set (it will never ack). Resolve only if it was
    // the last holdout AND the gated command's schedule time has passed
    // (E / B38) — a disconnect inside a Seek gate's lead window must not resolve
    // early and snap everyone to the pre-seek position; the anti-wedge deadline
    // still resumes the group if this leaves an empty-but-premature gate.
    if let Some(w) = state.waiting.as_mut() {
        w.pending.remove(&member_id);
    }
    let now_server_ms = state.server_ms_now();
    let resolve = state.waiting.as_ref().is_some_and(|w| {
        w.pending.is_empty() && !state.members.is_empty() && now_server_ms >= w.not_before_server_ms
    });
    if resolve {
        state.resolve_waiting(GateOutcome::Resolved);
    } else if !state.members.is_empty() {
        // Empty but premature: nobody is left to ack, and no later ack can
        // resolve it (an ack from a member that was never pending does not
        // count). Without this the gate ran to its anti-wedge deadline and
        // was counted as a hang. Pull the deadline in to the schedule instant
        // instead; the timer arm resolves an EMPTY gate as `resolved`.
        if let Some(w) = state.waiting.as_mut() {
            if w.pending.is_empty() {
                let remaining_ms = w.not_before_server_ms.saturating_sub(now_server_ms);
                let at =
                    tokio::time::Instant::now() + std::time::Duration::from_millis(remaining_ms);
                if at < w.deadline {
                    tracing::info!(
                        group = %state.id,
                        gate = w.reason.label(),
                        remaining_ms,
                        "syncplay: gate emptied inside the lead window — resolving at its schedule time"
                    );
                    w.deadline = at;
                }
            }
        }
    }
    // B55 — the same member must not wedge the V19 buffering freeze either. If
    // the group is frozen for buffering and this was the last member still
    // buffering, lift the freeze now (same auto-resume as BufferingEnd) instead
    // of waiting out the anti-wedge deadline. Skipped when a readiness gate is
    // open — that path owns the resume.
    if state.group_paused_due_to_buffering
        && !state.members.is_empty()
        && state.waiting.is_none()
        && !state.members.values().any(|m| m.buffering)
    {
        tracing::info!(group = %state.id, "syncplay: buffering holder gone — lifting freeze");
        state.resume_after_buffering(FreezeOutcome::Recovered, None);
    }
}

/// The member a message is ATTRIBUTED to, for liveness tracking (T83): any
/// message a client causes counts as a sign of life. `AddMember` stamps its
/// own fresh record; `RemoveMember`/`Snapshot`/`SetGroupName` carry no
/// attributable member.
fn msg_member(msg: &GroupMsg) -> Option<MemberId> {
    match msg {
        GroupMsg::MemberPing { member_id }
        | GroupMsg::MemberReady { member_id, .. }
        | GroupMsg::BufferingStart { member_id, .. }
        | GroupMsg::BufferingEnd { member_id }
        | GroupMsg::ObserveClock { member_id, .. }
        | GroupMsg::SetIgnoreWait { member_id, .. }
        | GroupMsg::FollowTracks { member_id, .. }
        | GroupMsg::SetMemberKind {
            member: member_id, ..
        }
        | GroupMsg::ResyncMember { member_id, .. } => Some(*member_id),
        GroupMsg::LeaderPlay { sender, .. }
        | GroupMsg::SetTracks { sender, .. }
        | GroupMsg::HoldNext { sender, .. }
        | GroupMsg::React { sender, .. }
        | GroupMsg::LeaderPause { sender }
        | GroupMsg::LeaderSeek { sender, .. }
        | GroupMsg::Unpause { sender }
        | GroupMsg::PauseShared { sender }
        | GroupMsg::SeekTo { sender, .. }
        | GroupMsg::SetNewQueue { sender, .. }
        | GroupMsg::SetPlaylistItem { sender, .. }
        | GroupMsg::MoveToItem { sender, .. }
        | GroupMsg::Queue { sender, .. }
        | GroupMsg::RemoveFromPlaylist { sender, .. }
        | GroupMsg::MovePlaylistItem { sender, .. }
        | GroupMsg::NextItem { sender, .. }
        | GroupMsg::PreviousItem { sender, .. }
        | GroupMsg::SetRepeatMode { sender, .. }
        | GroupMsg::SetShuffleMode { sender, .. } => Some(*sender),
        GroupMsg::AddMember { .. }
        | GroupMsg::AddCastSeat { .. }
        | GroupMsg::RemoveMember { .. }
        | GroupMsg::Snapshot { .. } => None,
        // A socket loss is the OPPOSITE of a sign of life — never refresh
        // last_seen for it (that would keep a ghost alive past its TTL).
        GroupMsg::SetGroupName { .. }
        | GroupMsg::SeedQueue { .. }
        | GroupMsg::MemberSocketLost { .. } => None,
    }
}

/// Whether this command controls the group's playback of the queue it already
/// has — as opposed to replacing that queue.
///
/// These are the messages that are MEANINGLESS to a client which does not hold
/// the queue: the server dispatches them against a `playlist_item_id` the
/// client has never seen. The queue-replacing messages are excluded because
/// they broadcast a queue themselves; promoting first would only send it twice.
fn controls_existing_queue(msg: &GroupMsg) -> bool {
    matches!(
        msg,
        GroupMsg::Unpause { .. }
            | GroupMsg::PauseShared { .. }
            | GroupMsg::SeekTo { .. }
            | GroupMsg::LeaderPlay { .. }
            | GroupMsg::LeaderPause { .. }
            | GroupMsg::LeaderSeek { .. }
            | GroupMsg::Queue { .. }
            | GroupMsg::RemoveFromPlaylist { .. }
            | GroupMsg::MovePlaylistItem { .. }
    )
}

/// Admit a member to the roster, or treat a duplicate as a reconnect (B57).
/// `kind`/`cast` let a cast seat arrive already classified, so a seat paired
/// with its Controller is never announced to the others.
fn add_member(
    state: &mut GroupState,
    member_id: MemberId,
    name: String,
    user: Option<UserId>,
    kind: MemberKind,
    cast: Option<CastBinding>,
    reply: oneshot::Sender<Joined>,
) {
    // B57 — idempotent re-add: a duplicate New/Join for a member already
    // in the roster (client retry, or the New/Join churn a socket race
    // can trigger) must NOT reset the member's buffering/ignore_wait
    // flags or fire a spurious "user joined" toast to everyone. Treat it
    // as a reconnect: refresh name + liveness, re-send this member's own
    // Joined + catch-up (so its fresh client re-syncs), and reply — but
    // skip the roster-wide MemberJoined broadcast.
    if let Some(rec) = state.members.get_mut(&member_id) {
        rec.name = name.clone();
        rec.user = user.or(rec.user);
        rec.last_seen = tokio::time::Instant::now();
        // The socket is back — the member is a gate follower again.
        rec.connected = true;
        let outage_secs = record_socket_return(rec);
        let summaries = state.member_summaries();
        let leader = state.leader.unwrap_or(member_id);
        let _ = reply.send(Joined {
            group_id: state.id,
            leader,
            members: summaries.clone(),
            group_name: state.group_name.clone(),
            state: state.play_state(),
        });
        state.send_one(
            member_id,
            ServerMsg::Joined {
                group_id: state.id,
                leader,
                members: summaries,
                group_name: state.group_name.clone(),
                state: state.play_state(),
            },
        );
        state.send_catch_up(member_id);
        if let Some(secs) = outage_secs.filter(|s| *s >= FORCE_RESEEK_AFTER_OUTAGE_SECS) {
            state.force_reseek_one(member_id, secs);
        }
        yield_leadership_to_player(state);
        return;
    }
    let was_empty = state.members.is_empty();
    state.members.insert(
        member_id,
        MemberRec {
            name: name.clone(),
            user,
            offset: ClockOffset::default(),
            buffering: false,
            own_tracks: false,
            ignore_wait: false,
            kind,
            cast,
            connected: true,
            last_seen: tokio::time::Instant::now(),
            socket_gone_since: None,
        },
    );
    if was_empty {
        state.elect_leader();
    }
    let summaries = state.member_summaries();
    let leader = state.leader.unwrap_or(member_id); // Always Some after election above.
    let _ = reply.send(Joined {
        group_id: state.id,
        leader,
        members: summaries.clone(),
        group_name: state.group_name.clone(),
        state: state.play_state(),
    });
    // Notify the joiner over its own sink too (not just the oneshot
    // reply), so the HTTP-driven join path — where the reply goes to the
    // HTTP handler, not the socket — still delivers `GroupJoined` to the
    // client. The WS path's socket receives the same message.
    state.send_one(
        member_id,
        ServerMsg::Joined {
            group_id: state.id,
            leader,
            members: summaries.clone(),
            group_name: state.group_name.clone(),
            state: state.play_state(),
        },
    );
    // Tell existing members someone joined (not the joiner itself).
    let me = MemberSummary {
        member_id,
        name,
        is_leader: Some(member_id) == state.leader,
        device: None,
    };
    if !state.is_hidden_seat(member_id) {
        state.broadcast_except(member_id, ServerMsg::MemberJoined { member: me });
    }
    yield_leadership_to_player(state);
    // B183 — a queue that was only SEEDED has never been sent to anyone,
    // so no client holds its `playlist_item_id` and the group is not
    // startable: the joiner below would get a catch-up nobody else can
    // follow, and the creator would remain unbound (the seed logs
    // exactly that, `creator_bound = false`). Promote it to a real
    // broadcast the moment a SECOND member arrives — which is the first
    // moment the seed's whole reason for existing, "do not disturb the
    // creator", stops being free.
    //
    // This reproduces by hand what the operator had to do manually
    // during the 2026-08-01 session: recreate the group and re-start
    // playback inside it. The creator's player reloads once, at the
    // instant it invited somebody, and lands at the position it was
    // already playing.
    //
    // No readiness gate: a gate here would be opened on members that
    // may have nothing to transition through, which is the wedge B182
    // is about. The playback state below resumes everyone directly.
    if state.promote_seed_only_queue("join") {
        return;
    }
    // Queue + playback catch-up so the new member loads the SAME item at
    // the group's current position. Adding a member NEVER mutates
    // `playing_index` (A6: a join must not advance the group).
    state.send_catch_up(member_id);
}

/// Hold the playing entry's end for the group and announce it (B1027).
fn hold_next(
    state: &mut GroupState,
    sender: MemberId,
    playlist_item_id: &Option<String>,
) -> NextHoldOutcome {
    if !state.members.contains_key(&sender) {
        return NextHoldOutcome::NotInGroup;
    }
    if state.pli_is_stale(playlist_item_id) {
        return NextHoldOutcome::Stale;
    }
    let Some(current) = state.current_playlist_item_id().map(str::to_string) else {
        return NextHoldOutcome::NoItem;
    };
    if state.held_next().is_some() {
        return NextHoldOutcome::Unchanged;
    }
    state.next_held = Some((current.clone(), sender));
    state.broadcast(ServerMsg::NextHeld {
        playlist_item_id: current,
        by: sender,
    });
    NextHoldOutcome::Applied
}

async fn handle(state: &mut GroupState, msg: GroupMsg) {
    // T83 — any attributed message is a sign of life.
    if let Some(id) = msg_member(&msg) {
        if let Some(m) = state.members.get_mut(&id) {
            m.last_seen = tokio::time::Instant::now();
        }
    }
    // B186 — B183 promoted a seed-only queue when a SECOND member arrived, on
    // the reasoning that inviting somebody is the moment "do not disturb the
    // creator" stops being free. It is not the only such moment. A creator
    // watching alone never triggers it, so their group stays unbound
    // indefinitely: pressing play posts `/SyncPlay/Unpause`, the server accepts
    // it and dispatches it, and nothing happens — observed live on 2026-08-02,
    // a group seeded at `creator_bound = false` whose unpause returned 204 with
    // no gate open, no freeze, and no other trace.
    //
    // Issuing a group playback command is itself an unambiguous request for
    // group behaviour, so it earns the same one-off reload the join path
    // already accepts. Promote FIRST, then let the command run against a queue
    // the client actually holds.
    if controls_existing_queue(&msg) {
        state.promote_seed_only_queue("command");
    }
    match msg {
        GroupMsg::AddMember {
            member_id,
            name,
            user,
            reply,
        } => add_member(
            state,
            member_id,
            name,
            user,
            MemberKind::Player,
            None,
            reply,
        ),
        GroupMsg::AddCastSeat {
            member_id,
            name,
            cast,
            reply,
        } => {
            // The seat plays for its owner: it is the owner's user, so the
            // per-member access checks (V201) judge it as that user.
            let owner = Uuid::parse_str(&cast.owner).ok().map(UserId);
            add_member(
                state,
                member_id,
                name,
                owner,
                MemberKind::CastSeat,
                Some(cast),
                reply,
            )
        }
        GroupMsg::ResyncMember { member_id, user } => {
            // A reconnected socket for an existing member (its fresh sink is
            // already in the replica's MemberSinks): re-send the catch-up so it
            // immediately re-syncs. The member (and its place in any readiness
            // gate) is untouched. Ignored if the member isn't in the roster.
            if state.members.contains_key(&member_id) {
                // The socket is back — the member is a gate follower again.
                let outage_secs = state.members.get_mut(&member_id).and_then(|rec| {
                    rec.connected = true;
                    rec.user = rec.user.or(user);
                    record_socket_return(rec)
                });
                yield_leadership_to_player(state);
                // A reconnect (page reload / deploy rollover) hands a FRESH
                // jellyfin-web Manager whose `groupInfo` is null and whose
                // SyncPlay is not enabled. Lead the catch-up with `Joined`
                // (→ GroupJoined) so it re-establishes `groupInfo` + re-enables
                // SyncPlay BEFORE the queue/playback commands — otherwise the
                // client ignores the resumed Unpause ("SyncPlay not enabled")
                // and crashes reading `groupInfo.Participants` on the PlayQueue,
                // poisoning SyncPlay for the whole session. `enableSyncPlay` is
                // idempotent client-side, so a live socket-blip re-join is a
                // no-op there.
                state.send_one(
                    member_id,
                    ServerMsg::Joined {
                        group_id: state.id,
                        leader: state.leader.unwrap_or(member_id),
                        members: state.member_summaries(),
                        group_name: state.group_name.clone(),
                        state: state.play_state(),
                    },
                );
                state.send_catch_up(member_id);
                if let Some(secs) = outage_secs.filter(|s| *s >= FORCE_RESEEK_AFTER_OUTAGE_SECS) {
                    state.force_reseek_one(member_id, secs);
                }
            } else {
                // B168 — the socket came back holding an attachment to THIS
                // group, but the roster no longer has this member: it was
                // removed while its socket was down. Two parties disagree, and
                // only one of them can see it — the client is still rendering
                // the SyncPlay UI and free-running its player against a group
                // that has moved on. That disagreement is the desync.
                //
                // Say so. `GroupLeft` makes stock jellyfin-web exit SyncPlay
                // (Manager.processGroupUpdate → disableSyncPlay), which is
                // honest and recoverable — the alternative, silence, waits for
                // the user to press something before the truth arrives, and on
                // 2026-07-29 that took eleven minutes.
                //
                // Deliberately NOT broadcast to every group-less socket on
                // connect: `disableSyncPlay(true)` toasts "SyncPlay disabled",
                // so an unconditional send would fire on every page load. This
                // fires only where the server holds contradictory evidence.
                tracing::info!(
                    group = %state.id, member = %member_id,
                    "syncplay: socket returned to a group it is no longer in — telling client GroupLeft"
                );
                metrics::counter!("pharos_syncplay_stale_membership_healed_total").increment(1);
                state.send_one(member_id, ServerMsg::GroupLeft);
            }
        }
        GroupMsg::RemoveMember { member_id } => {
            remove_member(state, member_id);
        }
        GroupMsg::MemberSocketLost { member_id } => {
            // The /socket dropped but the member is KEPT in the roster for the
            // reconnect grace. Mark it disconnected + clear its buffering flag
            // so no readiness gate / buffering freeze waits on it (it can't ack
            // with no socket → the whole group would freeze to the 30s
            // anti-wedge), then release any hold it currently has. A no-op if it
            // is already gone from the roster.
            if let Some(rec) = state.members.get_mut(&member_id) {
                rec.connected = false;
                rec.buffering = false;
                // Start the clock the reconnect histogram reads. Don't restamp
                // a member already counted as gone (a duplicate loss event
                // would reset the measurement and under-report the gap).
                rec.socket_gone_since
                    .get_or_insert((tokio::time::Instant::now(), SocketGoneCause::SocketLost));
            } else {
                return;
            }
            tracing::info!(
                group = %state.id, member = %member_id,
                "syncplay: member socket lost — excluded from gates until reconnect"
            );
            release_gate_holds_for(state, member_id);
        }
        GroupMsg::MemberPing { member_id } => {
            // Liveness only — the shared touch at the top of `handle` already
            // refreshed `last_seen_server_ms`.
            let _ = member_id;
        }
        GroupMsg::LeaderPlay {
            sender,
            position_ms,
        } => {
            if state.leader != Some(sender) {
                state.send_one(
                    sender,
                    ServerMsg::Error {
                        code: ErrorCode::NotLeader,
                        detail: "only leader may issue Play".into(),
                    },
                );
                return;
            }
            let server_ms = state.server_ms_now();
            let at_server_ms = server_ms + state.lead_time_ms();
            // B — a deliberate play overrides any pending gate + freeze; clear
            // them so a later resolve_waiting / anti-wedge can't contradict it.
            state.cancel_gate(GateOutcome::Superseded);
            state.clear_buffering_freeze(FreezeOutcome::Superseded);
            // C — anchor at the scheduled start instant, not `now` (see
            // start_playing): clients play `position_ms` at `at_server_ms`.
            state.playback = PlaybackState::Playing {
                position_ms,
                anchor_server_ms: at_server_ms,
            };
            state.broadcast(ServerMsg::Play {
                at_server_ms,
                position_ms,
                by: Some(sender),
            });
        }
        GroupMsg::LeaderPause { sender } => {
            if state.leader != Some(sender) {
                state.send_one(
                    sender,
                    ServerMsg::Error {
                        code: ErrorCode::NotLeader,
                        detail: "only leader may issue Pause".into(),
                    },
                );
                return;
            }
            let at_server_ms = state.server_ms_now() + state.lead_time_ms();
            // B — cancel any pending readiness gate. A gate opened by an HTTP
            // client (NextItem/SeekTo, resume_playing=true) would otherwise
            // survive this pause and, on a follower's later Ready or the 30s
            // anti-wedge, `resolve_waiting → start_playing` would override the
            // pause and force the group back to Playing. Mirrors PauseShared.
            state.cancel_gate(GateOutcome::Superseded);
            // A deliberate pause supersedes an in-flight V19 buffering freeze.
            state.clear_buffering_freeze(FreezeOutcome::Superseded);
            // Freeze position at the moment we paused so late joiners
            // get the correct still-frame.
            let position_ms = state.freeze_paused_position(at_server_ms);
            state.broadcast(ServerMsg::Pause {
                at_server_ms,
                position_ms,
                by: Some(sender),
            });
        }
        GroupMsg::LeaderSeek {
            sender,
            position_ms,
        } => {
            if state.leader != Some(sender) {
                state.send_one(
                    sender,
                    ServerMsg::Error {
                        code: ErrorCode::NotLeader,
                        detail: "only leader may issue Seek".into(),
                    },
                );
                return;
            }
            // D — route through the SAME gated seek as the HTTP `SeekTo` path.
            // The old inline body opened no readiness gate (followers re-buffered
            // while the group clock ran on → each resumed behind by its rebuffer
            // latency), ignored an in-flight V19 freeze (settled Paused + left
            // the anti-wedge armed for a ~30s phantom resume), and re-anchored
            // Playing at `now`. `seek_to` fixes all three.
            state.seek_to(position_ms, Some(sender));
        }
        GroupMsg::ObserveClock {
            member_id,
            t1,
            t2,
            t3,
            t4,
        } => {
            if let Some(rec) = state.members.get_mut(&member_id) {
                rec.offset.observe(t1, t2, t3, t4);
            }
        }
        GroupMsg::BufferingStart {
            member_id,
            position_ms: _,
            playlist_item_id,
        } => {
            // B37 — a Buffering report for a STALE queue entry is the old
            // player stalling mid-teardown while the group already moved on
            // (next episode). Freezing the whole group for it wedges the new
            // item's start; instead pull the behind client forward.
            if state.pli_is_stale(&playlist_item_id) {
                tracing::info!(
                    group = %state.id, member = %member_id,
                    sent = playlist_item_id.as_deref().unwrap_or(""),
                    current = state.current_playlist_item_id().unwrap_or(""),
                    "syncplay: stale-item Buffering ignored; re-sending queue"
                );
                state.send_play_queue_to(member_id);
                return;
            }
            if let Some(rec) = state.members.get_mut(&member_id) {
                if rec.kind != MemberKind::Player {
                    tracing::info!(
                        group = %state.id,
                        member = %member_id,
                        kind = ?rec.kind,
                        "syncplay: buffering report from a non-player ignored (V139)"
                    );
                    return;
                }
                rec.buffering = true;
            }
            // V19: one corrective Pause, not a storm. If already paused due
            // to another member's buffering, do nothing. Only a PLAYING group
            // freezes: buffer isolation exists to pause a party that is playing
            // when one member stalls — a group that is already Paused (a user
            // pause, or a track-change reload while paused) has nothing to
            // isolate, and freezing it would resume Playing on the reload's
            // Ready, playing out from under the pause.
            if !state.group_paused_due_to_buffering
                && matches!(state.playback, PlaybackState::Playing { .. })
                && state.members.values().any(|m| m.buffering)
            {
                // Symmetry with the lift line: the freeze must state where it
                // stopped the group and how many members it is waiting on, or
                // a lift 30s later cannot be read against its own start.
                tracing::info!(
                    group = %state.id,
                    member = %member_id,
                    position_ms = state.current_position_ms(),
                    buffering_members = state.members.values().filter(|m| m.buffering).count(),
                    members = state.members.len(),
                    "syncplay: member buffering — freezing group (V19)"
                );
                state.group_paused_due_to_buffering = true;
                // Capture resume intent BEFORE freeze_paused_position() below
                // overwrites Playing → Paused. Guarded on Playing above, so this
                // is always true here; kept explicit so the recovery paths read
                // one field rather than re-deriving intent from clobbered state.
                state.buffering_resume_playing = true;
                // B55 — arm the anti-wedge deadline the moment the freeze
                // engages so a member buffering forever (or vanishing mid-buffer
                // without a BufferingEnd) can't hold the group past
                // BUFFERING_MAX_MS.
                state.buffering_since = Some(tokio::time::Instant::now());
                let at_server_ms = state.server_ms_now() + MIN_LEAD_MS;
                // Freeze playback state too, the same way LeaderPause does.
                // Without this, `playback` stays `Playing` for the whole
                // buffering window, so a member joining during the window
                // hits the late-joiner catch-up and is told to *Play* —
                // desynced from everyone else who is paused. (V19 buffer
                // isolation.)
                let position_ms = state.freeze_paused_position(at_server_ms);
                // To everyone EXCEPT the member that is buffering (real
                // Jellyfin: `SyncPlayBroadcastType.AllReady`). Its element is
                // stalled mid-load; pausing it there means it never fires
                // `playing`, so it never posts the Ready that lifts this
                // freeze — measured live as 30 s freezes ending only at the
                // anti-wedge, and as the room's owner pressing play every few
                // minutes on 2026-09-06 (B208). Left alone it recovers on its
                // own, Readys, and the resume below brings it back in line.
                state.broadcast_except(
                    member_id,
                    ServerMsg::Pause {
                        by: Some(MemberId::CATCH_UP),
                        at_server_ms,
                        position_ms,
                    },
                );
            }
        }
        GroupMsg::BufferingEnd { member_id } => {
            if let Some(rec) = state.members.get_mut(&member_id) {
                rec.buffering = false;
            }
            // B57 — a member the group is WAITING on (an Unpause opened a gate
            // on the members that were buffering) signals its recovery with
            // BufferingEnd, not Ready (ws-native / native clients). If the gate
            // never counted BufferingEnd it could only clear via the 30s
            // anti-wedge — a needless hang on every mid-buffer Unpause. Treat it
            // like MemberReady: drop the member from the gate and resolve when
            // it was the last holdout — honouring the B38 not_before guard so a
            // STALE pre-seek BufferingEnd inside the lead window can't resolve a
            // Seek gate early (E).
            state.ack_gate(member_id);
            // B27 — same auto-resume as the HTTP path's MemberReady: the
            // buffering-caused freeze lifts the moment the last buffering
            // member recovers (Jellyfin parity; ws-native clients report
            // BufferingEnd instead of Ready).
            if state.group_paused_due_to_buffering
                && !state.members.values().any(|m| m.buffering)
                && state.waiting.is_none()
            {
                state.resume_after_buffering(FreezeOutcome::Recovered, None);
            }
        }
        GroupMsg::Unpause { sender } => {
            // A gate is already open (queue load / seek in flight): it
            // resolves on its members' Readys — do NOT replace it. (Replacing
            // reset the anti-wedge deadline, so a user spamming Unpause used
            // to extend the group's hang indefinitely.)
            if let Some(w) = state.waiting.as_ref() {
                // A user pressing play and NOTHING happening was, until now,
                // entirely unrecorded: the press was dropped here in silence,
                // so the server's account of the 2026-07-28 wedge showed a
                // frozen group and no evidence anyone had tried to resume it.
                // Name the gate holding the press and who it waits on — that
                // is the whole answer to "why did play do nothing?".
                tracing::info!(
                    group = %state.id,
                    sender = %sender,
                    gate = w.reason.label(),
                    waited_ms = w.opened_at.elapsed().as_millis() as u64,
                    pending = w.pending.len(),
                    pending_members = ?w.pending.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
                    frozen_for_buffering = state.group_paused_due_to_buffering,
                    "syncplay: unpause ignored — a readiness gate is already open"
                );
                metrics::counter!(
                    "pharos_syncplay_unpause_ignored_total",
                    "gate" => w.reason.label(),
                )
                .increment(1);
                // B137 — the gate is NOT replaced (that would reset the
                // anti-wedge deadline, the old spam-play-to-extend-the-hang
                // bug), but the press is no longer thrown away either. It
                // carries two facts worth acting on:
                //
                // 1. The sender is asserting it is ready to play NOW. If it is
                //    a holdout, it has just answered — and it will never answer
                //    any other way, having no player transition to make while
                //    the Play it wants is withheld. Ack it; if it was the last
                //    holdout the group starts immediately instead of waiting
                //    out the timeout.
                // 2. A human is watching a spinner. Whatever tolerance the gate
                //    was sized for, it was sized for a wait nobody had noticed
                //    yet. Cap the REMAINING wait — strictly shortening, never
                //    extending, so a second press cannot push recovery out.
                if let Some(rec) = state.members.get_mut(&sender) {
                    rec.buffering = false;
                }
                let press_grace = std::time::Duration::from_millis(UNPAUSE_GATE_TIMEOUT_MS);
                // The cap applies ONLY to a gate the press itself is waiting
                // out. jellyfin-web sends `Unpause` automatically right after
                // `SetNewQueue` — measured 8 dropped presses against exactly 8
                // queue-change gates in the E2E harness, i.e. every single
                // one — so on a queue change the press is protocol chatter, not
                // a human watching a spinner. Capping there would put a 5s
                // bound on precisely the wait that legitimately runs longest:
                // a new episode's first segment needs a cold transcode, and
                // measured real acks reach 18.1s. That would trade this hang
                // for a desync at every episode boundary.
                //
                // The ACK below is unconditional and correct either way: the
                // sender has asserted readiness, whoever sent it.
                // So the cap is gated on the gate having been open a while. An
                // automatic press lands within ~1s of the command that opened
                // the gate; a person presses play after watching nothing happen.
                // Below the threshold the press is chatter and the gate keeps
                // its full bound; above it, someone is waiting.
                let human_press = state
                    .waiting
                    .as_ref()
                    .is_some_and(|w| w.opened_at.elapsed() >= press_grace);
                if human_press {
                    let capped = tokio::time::Instant::now() + press_grace;
                    if let Some(w) = state.waiting.as_mut() {
                        if capped < w.deadline {
                            w.deadline = capped;
                        }
                    }
                }
                state.ack_gate(sender);
                return;
            }
            // The member that issued the Unpause is asserting "play now"; its
            // player is idle-paused waiting for the group `Play`, NOT buffering.
            // A stale `buffering` flag on it (e.g. a scrub-storm BufferingStart
            // whose BufferingEnd was lost) must not gate the very command it
            // issued: jellyfin-web emits `Ready` only on a player TRANSITION,
            // and the sender undergoes none (it is waiting on the withheld
            // Play), so a gate opened on it self-deadlocks until the 30s
            // anti-wedge (the Buffy join-wedge, 2026-07-22). Clear the sender's
            // flag so it is never in its own gate — the ACK-semantics invariant:
            // never gate the command's own author. A sender genuinely still
            // buffering re-reports BufferingStart and re-freezes the group (V19).
            if let Some(rec) = state.members.get_mut(&sender) {
                rec.buffering = false;
            }
            // B137 — the same argument, one member over. A V19 freeze PAUSES
            // every member it captures, and a paused player awaiting a withheld
            // Play undergoes no transition, so it can never post the
            // Ready/BufferingEnd that would clear its flag. Trusting the
            // sender's implicit recovery while distrusting everyone else's had
            // no principled basis: the distrusted member has no mechanism to
            // prove recovery, so the gate could only end at the anti-wedge.
            //
            // An explicit resume is user intent and supersedes the freeze,
            // exactly as PauseShared already does. The V19 guarantee is
            // preserved by re-report, not by holding: a member genuinely still
            // buffering sends BufferingStart again and re-freezes the group.
            // That is the same contract the sender-clear above has always
            // relied on — this only stops applying it selectively.
            if state.group_paused_due_to_buffering {
                // B184 — but only once per stall. A freeze that BEGAN moments
                // after the last supersede is proof the previous one was
                // premature: the member re-reported `BufferingStart`, which is
                // exactly the mechanism B137 relies on to stay safe, and it
                // reported it because it never recovered. Superseding again
                // just restarts the loop, and the room watches the same two
                // seconds until whoever is stalling gives up or the link
                // improves.
                //
                // Deliberately NOT a blanket refusal. The FIRST supersede is
                // B137's escape hatch and stays exactly as it was — a member
                // whose flag is stale has no other way to say so, and taking
                // that away reinstates the hang B137 fixed. This declines only
                // the repeat, where the member has already demonstrated, by
                // re-reporting, that it is genuinely still buffering.
                let refreeze_after_supersede =
                    match (state.freeze_superseded_at, state.buffering_since) {
                        (Some(superseded), Some(froze)) => {
                            froze >= superseded
                                && froze.duration_since(superseded)
                                    < std::time::Duration::from_millis(REFREEZE_LOOP_WINDOW_MS)
                        }
                        _ => false,
                    };
                if refreeze_after_supersede {
                    tracing::info!(
                        group = %state.id,
                        sender = %sender,
                        held_ms = state
                            .buffering_since
                            .map(|t| t.elapsed().as_millis() as u64)
                            .unwrap_or(0),
                        buffering_members =
                            state.members.values().filter(|m| m.buffering).count(),
                        "syncplay: unpause declined — the group re-froze right after the \
                         last supersede, so the member never recovered (B184)"
                    );
                    metrics::counter!("pharos_syncplay_unpause_declined_total", "reason" => "refreeze_loop")
                        .increment(1);
                    return;
                }
                tracing::info!(
                    group = %state.id,
                    sender = %sender,
                    held_ms = state
                        .buffering_since
                        .map(|t| t.elapsed().as_millis() as u64)
                        .unwrap_or(0),
                    buffering_members = state.members.values().filter(|m| m.buffering).count(),
                    "syncplay: explicit unpause supersedes the V19 buffering freeze (B137)"
                );
                state.clear_buffering_freeze(FreezeOutcome::Superseded);
                state.freeze_superseded_at = Some(tokio::time::Instant::now());
                for m in state.members.values_mut() {
                    m.buffering = false;
                }
            }
            let position_ms = state.current_position_ms();
            // jellyfin-web only posts `Ready` on a player transition, so an
            // already-buffered paused player never ACKs a withheld Unpause —
            // gating here deadlocked until the anti-wedge fired (a guaranteed
            // 30s hang on every resume, and the eventual play() landed
            // outside the user's activation window → autoplay-blocked).
            // Start immediately; gate only on members actually buffering.
            let buffering: HashSet<MemberId> = state
                .members
                .iter()
                .filter(|(_, m)| m.buffering && !m.ignore_wait && m.kind == MemberKind::Player)
                .map(|(id, _)| *id)
                .collect();
            if buffering.is_empty() {
                state.start_playing(position_ms, "Unpause", Some(sender));
            } else {
                // not_before = 0 is correct here: unlike a Seek, the Unpause gate
                // broadcasts NO scheduled command that clients execute at a future
                // instant, so a member's Ready/BufferingEnd means "done buffering"
                // whenever it arrives and must count immediately. (A member still
                // buffering does not send Ready, so there is no spurious-ack source
                // to guard against — flooring this rejects legitimate fast acks.)
                state.enter_waiting(
                    buffering,
                    true,
                    position_ms,
                    GateReason::BufferingUnpause,
                    0,
                );
            }
        }
        GroupMsg::PauseShared { sender } => {
            // Immediate group pause (no readiness gate). Freeze the position so
            // a late joiner gets the correct still-frame, then broadcast.
            let at_server_ms = state.server_ms_now() + state.lead_time_ms();
            // Cancel any pending readiness gate — we're pausing, not starting.
            state.cancel_gate(GateOutcome::Superseded);
            // A deliberate pause supersedes an in-flight V19 buffering freeze:
            // clear its bookkeeping so a member's later Ready / the anti-wedge
            // timer can't force-resume the group out from under this pause.
            state.clear_buffering_freeze(FreezeOutcome::Superseded);
            let position_ms = state.freeze_paused_position(at_server_ms);
            state.broadcast(ServerMsg::Pause {
                at_server_ms,
                position_ms,
                by: Some(sender),
            });
            state.broadcast(ServerMsg::StateUpdate {
                state: GroupPlayState::Paused,
                reason: "Pause".into(),
            });
        }
        GroupMsg::SeekTo {
            sender,
            position_ms,
        } => {
            // Shared with LeaderSeek — see `GroupState::seek_to`.
            state.seek_to(position_ms, Some(sender));
        }
        GroupMsg::MemberReady {
            member_id,
            position_ms,
            playlist_item_id,
            is_playing,
        } => {
            // B37 — the poisoned-gate bug: jellyfin-web posts Ready on EVERY
            // player transition, including the OLD episode's teardown right
            // after a NextItem queue change. Counting that stale Ready toward
            // the new item's readiness gate released Play before anyone had
            // the next episode loaded. Real Jellyfin validates the Ready's
            // PlaylistItemId against the current entry — do the same, and
            // re-send the queue so a genuinely behind client catches up and
            // posts a fresh (valid) Ready.
            if state.pli_is_stale(&playlist_item_id) {
                tracing::info!(
                    group = %state.id, member = %member_id,
                    sent = playlist_item_id.as_deref().unwrap_or(""),
                    current = state.current_playlist_item_id().unwrap_or(""),
                    "syncplay: stale-item Ready ignored; re-sending queue"
                );
                state.send_play_queue_to(member_id);
                return;
            }
            if let Some(rec) = state.members.get_mut(&member_id) {
                rec.buffering = false;
                // jellyfin-web re-follows group playback before posting Ready,
                // so a Ready implies the member no longer wants ignoring.
                rec.ignore_wait = false;
            }
            if state.waiting.is_some() {
                // B38 — a Ready arriving BEFORE the gated command's scheduled
                // at_server_ms cannot be an ACK of it (clients execute the
                // command AT that instant): it's a spurious player transition,
                // e.g. the pause wiggle right after a Seek broadcast. Counting
                // those resolved the gate ~1s after a Seek — long before any
                // client ran its scheduled seek — so the server's Play then
                // CANCELLED the clients' pending seek callbacks and everyone
                // resumed from the pre-seek position. `ack_gate` centralises the
                // guard (E).
                state.ack_gate(member_id);
            } else if state.group_paused_due_to_buffering
                && !state.members.values().any(|m| m.buffering)
            {
                // B27 — the freeze was INVOLUNTARY (a member's mid-play
                // buffering paused the group, V19 buffer isolation); the last
                // recovering member's Ready must resume the party
                // automatically. Real Jellyfin does exactly this
                // (WaitingGroupState issues an internal Unpause once
                // IsBuffering() clears); without it every network hiccup
                // paused the group until a human pressed play. Resume per the
                // captured intent — a freeze that engaged around a user pause
                // settles Paused rather than force-playing. A member that is
                // already playing again reports where from, so the room can
                // wait for it (B210); a paused one is wherever it is told.
                state.resume_after_buffering(
                    FreezeOutcome::Recovered,
                    is_playing.then_some(position_ms),
                );
            } else if matches!(state.playback, PlaybackState::Playing { .. }) {
                // No waiting gate: the group already resolved (often because
                // the ready-timeout fired before THIS member's player finished
                // loading, so it dropped the broadcast Unpause — "no active
                // player"). Heal it: replay the live playback state to just
                // this member so a slow-to-start client still catches up
                // instead of being stranded paused while everyone else plays.
                // Only while Playing — a paused member is already settled, and
                // healing it with another Pause would re-trigger its Ready
                // (command loop).
                state.send_playback_state(member_id);
            } else if is_playing && matches!(state.playback, PlaybackState::Paused { .. }) {
                // The mirror case: the member's player is PLAYING while the
                // group is paused, so it dropped the group's Pause (its player
                // was not active when the Pause arrived — the same race the
                // branch above heals with a Play). Pull it back. Real Jellyfin
                // does this from PausedGroupState on a Ready that reports
                // playing. No loop: a paused member reports `is_playing =
                // false`, which stays silent above.
                tracing::info!(
                    group = %state.id,
                    member = %member_id,
                    "syncplay: member reports playing into a paused group — re-sending Pause"
                );
                metrics::counter!("pharos_syncplay_ready_heal_total", "group_state" => "paused")
                    .increment(1);
                state.send_playback_state(member_id);
            }
        }
        GroupMsg::SetMemberKind { member, kind, cast } => {
            if let Some(rec) = state.members.get_mut(&member) {
                rec.kind = kind;
                rec.cast = cast;
                if kind != MemberKind::Player {
                    rec.buffering = false;
                    release_gate_holds_for(state, member);
                }
            }
            yield_leadership_to_player(state);
        }
        GroupMsg::SetTracks {
            sender,
            audio,
            subtitle,
            playlist_item_id,
        } => {
            if !state.members.contains_key(&sender) {
                tracing::info!(group = %state.id, member = %sender, "syncplay: tracks from a non-member ignored");
                record_tracks_outcome(TracksOutcome::NotInGroup);
                return;
            }
            // A pick made on the previous entry would land on the one the group
            // has moved to: its stream indexes mean nothing there.
            if state.pli_is_stale(&playlist_item_id) {
                tracing::info!(
                    group = %state.id, member = %sender,
                    sent = playlist_item_id.as_deref().unwrap_or(""),
                    current = state.current_playlist_item_id().unwrap_or(""),
                    "syncplay: stale-item tracks change ignored"
                );
                record_tracks_outcome(TracksOutcome::Stale);
                return;
            }
            let mut next = state.tracks.clone();
            if audio != TrackChoice::Unset {
                next.audio = audio;
            }
            if subtitle != TrackChoice::Unset {
                next.subtitle = subtitle;
            }
            if next.audio == state.tracks.audio && next.subtitle == state.tracks.subtitle {
                tracing::info!(
                    group = %state.id, member = %sender, ?audio, ?subtitle,
                    "syncplay: tracks change matches the group's — nothing to announce"
                );
                record_tracks_outcome(TracksOutcome::Unchanged);
                return;
            }
            next.by = Some(sender);
            tracing::info!(
                group = %state.id, member = %sender, audio = ?next.audio, subtitle = ?next.subtitle,
                "syncplay: group tracks changed"
            );
            state.tracks = next;
            state.tracks_pli = state.current_playlist_item_id().map(str::to_string);
            record_tracks_outcome(TracksOutcome::Applied);
            state.broadcast(ServerMsg::Tracks {
                tracks: state.tracks.clone(),
            });
        }
        GroupMsg::HoldNext {
            sender,
            playlist_item_id,
        } => {
            let outcome = hold_next(state, sender, &playlist_item_id);
            tracing::info!(
                group = %state.id, member = %sender,
                sent = playlist_item_id.as_deref().unwrap_or(""),
                current = state.current_playlist_item_id().unwrap_or(""),
                outcome = outcome.label(),
                "syncplay: up next hold"
            );
            record_next_hold_outcome(outcome);
        }
        GroupMsg::React { sender, reaction } => {
            let outcome = react(state, sender, reaction);
            tracing::info!(
                group = %state.id, member = %sender,
                reaction = reaction.label(),
                outcome = outcome.label(),
                "syncplay: reaction"
            );
            metrics::counter!(
                "pharos_group_reaction_total",
                "outcome" => outcome.label(),
                "reaction" => reaction.label(),
            )
            .increment(1);
        }
        GroupMsg::FollowTracks { member_id, follow } => {
            let Some(rec) = state.members.get_mut(&member_id) else {
                tracing::info!(group = %state.id, member = %member_id, "syncplay: follow-tracks from a non-member ignored");
                record_tracks_outcome(TracksOutcome::NotInGroup);
                return;
            };
            if rec.own_tracks == !follow {
                record_tracks_outcome(TracksOutcome::Unchanged);
                return;
            }
            rec.own_tracks = !follow;
            tracing::info!(group = %state.id, member = %member_id, follow, "syncplay: member's track following changed");
            record_tracks_outcome(TracksOutcome::Applied);
            state.broadcast(ServerMsg::MemberTracks {
                member_id,
                own_tracks: !follow,
            });
        }
        GroupMsg::SetIgnoreWait { member_id, ignore } => {
            if let Some(rec) = state.members.get_mut(&member_id) {
                rec.ignore_wait = ignore;
            }
            // A member opting out has HALTED its own playback: it will never
            // post the Ready/BufferingEnd the group is waiting on. Release it
            // from BOTH gates it could be holding.
            if ignore {
                // 1) The readiness gate (Seek / Unpause in flight). Honours the
                // B38 not_before guard via ack_gate (E) — an opt-out inside a
                // Seek gate's lead window must not resolve it early.
                state.ack_gate(member_id);
                // 2) The V19 buffering freeze. A buffering freeze opens NO
                // readiness gate (BufferingStart broadcasts a bare Pause), so
                // the branch above is a no-op for it and `rec.buffering` would
                // stay set forever — the resume checks in BufferingEnd /
                // MemberReady only fire on a member EVENT, and no further event
                // arrives for a halted member. So the group stayed frozen until
                // the 30s anti-wedge. This is the audio/subtitle track-change
                // wedge: the reloading member's cold transcode overran its start
                // budget, it posted SetIgnoreWait, and nothing cleared its
                // buffering flag. Clear it here and actively re-run the resume
                // check (mirrors BufferingEnd's B27 auto-resume).
                if let Some(rec) = state.members.get_mut(&member_id) {
                    rec.buffering = false;
                }
                if state.group_paused_due_to_buffering
                    && !state.members.values().any(|m| m.buffering)
                    && state.waiting.is_none()
                {
                    state.resume_after_buffering(FreezeOutcome::Recovered, None);
                }
            }
        }
        GroupMsg::SetNewQueue {
            sender: _,
            item_ids,
            item_runtimes_ms,
            playing_index,
            start_position_ms,
        } => {
            // B57 — an empty queue has nothing to play: setting it and opening a
            // readiness gate would leave the group reporting Playing with no
            // current item (a wedge that only a later non-empty queue clears).
            // jellyfin-web never sends this, but a malformed/racing client could.
            if item_ids.is_empty() {
                tracing::warn!(group = %state.id, "syncplay: SetNewQueue with empty queue ignored");
                return;
            }
            state.set_new_queue(
                item_ids,
                &item_runtimes_ms,
                playing_index,
                start_position_ms,
            );
        }
        GroupMsg::MoveToItem {
            sender,
            from,
            item_id,
            runtime_ms,
            start_position_ms,
        } => {
            if !state.members.contains_key(&sender) {
                tracing::info!(group = %state.id, member = %sender, "syncplay: move to item from a non-member ignored");
                record_move_to_item_outcome(MoveToItemOutcome::NotInGroup);
                return;
            }
            // The sender moved on from an entry the group has already left:
            // another member's identical move (both autoplays at an episode's
            // end) won, and applying this one would move the group twice.
            if state.pli_is_stale(&from) {
                tracing::info!(
                    group = %state.id, member = %sender, item = %item_id,
                    sent = from.as_deref().unwrap_or(""),
                    current = state.current_playlist_item_id().unwrap_or(""),
                    "syncplay: move to item from a stale entry ignored"
                );
                record_move_to_item_outcome(MoveToItemOutcome::Stale);
                return;
            }
            if item_id.is_empty() {
                record_move_to_item_outcome(MoveToItemOutcome::NoItem);
                return;
            }
            tracing::info!(
                group = %state.id, member = %sender, item = %item_id,
                from = from.as_deref().unwrap_or(""),
                start_position_ms,
                "syncplay: group moved to item"
            );
            record_move_to_item_outcome(MoveToItemOutcome::Moved);
            state.set_new_queue(vec![item_id], &[runtime_ms], 0, start_position_ms);
        }
        GroupMsg::SeedQueue {
            item_id,
            runtime_ms,
            position_ms,
            is_paused,
        } => {
            // Seed the group's queue from the creator's already-active playback
            // WITHOUT disturbing the creator: no broadcast (the creator drives
            // playback from its own player and must not be reloaded) and no
            // readiness gate. This only fills server state so a LATER joiner's
            // `send_catch_up` has a queue to hydrate them from. A real
            // `SetNewQueue` that already landed always wins — never clobber it.
            if !state.queue.items.is_empty() {
                return;
            }
            if item_id.is_empty() {
                return;
            }
            state.queue.items = vec![QueueEntry {
                item_id,
                playlist_item_id: Uuid::new_v4().simple().to_string(),
                runtime_ms,
            }];
            state.queue.playing_index = 0;
            state.item_started_at = Some(tokio::time::Instant::now());
            state.next_item_advanced_at = None;
            // Bump the change-timestamp so a fresh joiner's catch-up PlayQueue
            // looks newer than its (empty) client state and is applied.
            state.queue.updated_unix_ms = unix_now_ms().max(state.queue.updated_unix_ms + 1);
            // Nobody has been told about this queue — not even the creator,
            // deliberately (see below). B183: the first joiner promotes it.
            state.queue_broadcast = false;
            state.playback = if is_paused {
                PlaybackState::Paused { position_ms }
            } else {
                PlaybackState::Playing {
                    position_ms,
                    anchor_server_ms: state.server_ms_now(),
                }
            };
            tracing::info!(
                group = %state.id,
                position_ms,
                is_paused,
                pli = state.current_playlist_item_id().unwrap_or(""),
                // The load-bearing choice: seeding fills SERVER state only and
                // sends the creator NO PlayQueue, so the creator's player never
                // learns this server-minted PLI and is not SyncPlay-managed for
                // the item. Its later Ready cannot match, so any gate it is in
                // (the first seek) runs to the anti-wedge. Named here so the
                // trace shows the creator was left unbound at seed time.
                creator_bound = false,
                "syncplay: seeded group queue from creator's active playback"
            );
        }
        GroupMsg::SetPlaylistItem {
            sender,
            playlist_item_id,
        } => {
            if let Some(idx) = state
                .queue
                .items
                .iter()
                .position(|e| e.playlist_item_id == playlist_item_id)
            {
                state.queue.playing_index = idx;
                state.item_started_at = Some(tokio::time::Instant::now());
                state.next_item_advanced_at = None;
                state.broadcast_play_queue("set_current_item", true, 0);
                // Settle at the new item's start before the gate (see SetNewQueue).
                state.playback = PlaybackState::Paused { position_ms: 0 };
                let pending = state.follower_ids();
                state.enter_waiting(pending, true, 0, GateReason::PlaylistItem, 0);
            } else {
                // A jump to an entry the queue does not hold (a client behind
                // a queue change, or a stale id after a takeover) is a silent
                // 204 to the caller — say which id missed and what the queue
                // currently holds, or the "clicked an episode, nothing
                // happened" report has no server-side trace at all.
                tracing::warn!(
                    group = %state.id,
                    sender = %sender,
                    requested = %playlist_item_id,
                    current = state.current_playlist_item_id().unwrap_or(""),
                    queue_len = state.queue.items.len(),
                    "syncplay: SetPlaylistItem for an entry not in the queue — ignored"
                );
                metrics::counter!("pharos_syncplay_command_ignored_total", "command" => "set_playlist_item", "reason" => "unknown_entry").increment(1);
            }
        }
        GroupMsg::Queue {
            sender,
            item_ids,
            item_runtimes_ms,
            mode,
        } => {
            if state.queue.items.len().saturating_add(item_ids.len()) > MAX_QUEUE_LEN {
                tracing::warn!(
                    group = %state.id, sender = %sender,
                    requested = item_ids.len(),
                    queue_len = state.queue.items.len(),
                    "syncplay: Queue would exceed the queue cap — ignored"
                );
                metrics::counter!("pharos_syncplay_command_ignored_total", "command" => "queue", "reason" => "queue_full").increment(1);
                return;
            }
            if item_ids.is_empty() || state.queue.items.is_empty() {
                // Nothing to add, or no queue to add to: a queue with no
                // playing entry would make the first appended item "current"
                // with no playback behind it. Jellyfin's group would hold the
                // items with no playing index; we have no such state, so the
                // client's own SetNewQueue is the way to start one.
                tracing::warn!(
                    group = %state.id, sender = %sender,
                    requested = item_ids.len(),
                    queue_len = state.queue.items.len(),
                    "syncplay: Queue with nothing to add or no queue to extend — ignored"
                );
                metrics::counter!("pharos_syncplay_command_ignored_total", "command" => "queue", "reason" => "nothing_to_queue").increment(1);
                return;
            }
            let entries = item_ids
                .into_iter()
                .enumerate()
                .map(|(i, item_id)| QueueEntry {
                    item_id,
                    playlist_item_id: Uuid::new_v4().simple().to_string(),
                    runtime_ms: item_runtimes_ms.get(i).copied().flatten(),
                })
                .collect();
            state.queue.enqueue(entries, mode);
            let reason = match mode {
                QueueMode::Queue => "queue",
                QueueMode::QueueNext => "queue_next",
            };
            state.broadcast_queue_edit(reason);
        }
        GroupMsg::RemoveFromPlaylist {
            sender,
            playlist_item_ids,
            clear_playlist,
            clear_playing_item,
        } => {
            if state.queue.items.is_empty() {
                tracing::warn!(
                    group = %state.id, sender = %sender,
                    "syncplay: RemoveFromPlaylist on an empty queue — ignored"
                );
                metrics::counter!("pharos_syncplay_command_ignored_total", "command" => "remove_from_playlist", "reason" => "empty_queue").increment(1);
                return;
            }
            let was_playing = state.intends_playing();
            let playing_removed = if clear_playlist {
                state.queue.clear_entries(clear_playing_item)
            } else {
                state.queue.remove_entries(&playlist_item_ids)
            };
            if !playing_removed {
                state.broadcast_queue_edit("remove_items");
                return;
            }
            // The playing entry is gone. Tell everyone the new queue, then
            // either restart on the entry that took its place (Jellyfin's
            // RestartCurrentItem) or, with nothing left, stop the group.
            // The gate is deliberate: on RemoveItems jellyfin-web (12.2
            // QueueCore) calls setCurrentPlaylistItem when the playing entry
            // changed, the same load path as NextItem/SetCurrentItem, so every
            // client loads the replacement and posts Ready.
            state.item_started_at = Some(tokio::time::Instant::now());
            state.next_item_advanced_at = None;
            if state.queue.items.is_empty() {
                state.broadcast_play_queue("remove_items", false, 0);
                state.cancel_gate(GateOutcome::Superseded);
                state.clear_buffering_freeze(FreezeOutcome::Superseded);
                state.playback = PlaybackState::Idle;
                state.item_started_at = None;
                state.broadcast(ServerMsg::StateUpdate {
                    state: GroupPlayState::Idle,
                    reason: "Stop".into(),
                });
            } else {
                state.broadcast_play_queue("remove_items", was_playing, 0);
                state.playback = PlaybackState::Paused { position_ms: 0 };
                let pending = state.follower_ids();
                state.enter_waiting(pending, was_playing, 0, GateReason::PlaylistItem, 0);
            }
        }
        GroupMsg::MovePlaylistItem {
            sender,
            playlist_item_id,
            new_index,
        } => {
            if !state.queue.move_entry(&playlist_item_id, new_index) {
                tracing::warn!(
                    group = %state.id, sender = %sender,
                    requested = %playlist_item_id,
                    queue_len = state.queue.items.len(),
                    "syncplay: MovePlaylistItem for an entry not in the queue — ignored"
                );
                metrics::counter!("pharos_syncplay_command_ignored_total", "command" => "move_playlist_item", "reason" => "unknown_entry").increment(1);
                return;
            }
            state.broadcast_queue_edit("move_item");
        }
        GroupMsg::NextItem {
            sender,
            playlist_item_id,
        } => {
            // B37 — real-Jellyfin dedupe: the request names the entry the
            // client believes is playing. A mismatch means the client is
            // behind (or two members raced Next) — advancing again would skip
            // an episode. No-op, like NextItemGroupRequest does.
            if state.pli_is_stale(&playlist_item_id) {
                tracing::info!(
                    group = %state.id, member = %sender,
                    sent = playlist_item_id.as_deref().unwrap_or(""),
                    current = state.current_playlist_item_id().unwrap_or(""),
                    "syncplay: NextItem for stale entry ignored (double-press/race)"
                );
                record_next_item_outcome(NextItemOutcome::Stale);
                return;
            }
            let previous_pli = state.current_playlist_item_id().unwrap_or("").to_string();
            let item_age_ms = state.item_age_ms();
            let position_ms = state.current_position_ms();
            if state.next_item_recently_started() {
                // B226 — the request names the entry the queue is ALREADY
                // on (or carries no PlaylistItemId), but that entry only
                // just became current: this is the jellyfin-web async race
                // (NEXT_ITEM_DEBOUNCE_MS's doc comment), not a second press.
                tracing::info!(
                    group = %state.id,
                    member = %sender,
                    sent = playlist_item_id.as_deref().unwrap_or(""),
                    previous = %previous_pli,
                    item_age_ms = ?item_age_ms,
                    position_ms,
                    "syncplay: NextItem debounced — current item just started (B226)"
                );
                record_next_item_outcome(NextItemOutcome::Debounced);
                return;
            }
            if state.queue.playing_index + 1 < state.queue.items.len() {
                state.queue.playing_index += 1;
                state.item_started_at = Some(tokio::time::Instant::now());
                state.next_item_advanced_at = state.item_started_at;
                tracing::info!(
                    group = %state.id, index = state.queue.playing_index,
                    member = %sender,
                    sent = playlist_item_id.as_deref().unwrap_or(""),
                    previous = %previous_pli,
                    item_age_ms = ?item_age_ms,
                    position_ms,
                    "syncplay: queue advanced to next item"
                );
                record_next_item_outcome(NextItemOutcome::Advanced);
                state.broadcast_play_queue("next_item", true, 0);
                // Settle at the new item's start before the gate (see SetNewQueue).
                // This is the dominant binge/auto-advance path — without it every
                // next-episode transition of a playing group broadcast a Pause at
                // the old episode's growing position and stranded mid-gate joiners.
                state.playback = PlaybackState::Paused { position_ms: 0 };
                let pending = state.follower_ids();
                state.enter_waiting(pending, true, 0, GateReason::NextItem, 0);
            } else {
                // Previously a silent no-op: a NextItem that arrives when the
                // group is already on the last queue entry left no trace at
                // all, indistinguishable from the request never reaching the
                // actor. Symmetric with the advanced branch above.
                tracing::info!(
                    group = %state.id,
                    member = %sender,
                    sent = playlist_item_id.as_deref().unwrap_or(""),
                    previous = %previous_pli,
                    item_age_ms = ?item_age_ms,
                    position_ms,
                    "syncplay: NextItem at end of queue — no-op"
                );
                record_next_item_outcome(NextItemOutcome::EndOfQueue);
            }
        }
        GroupMsg::PreviousItem {
            sender,
            playlist_item_id,
        } => {
            if state.pli_is_stale(&playlist_item_id) {
                tracing::info!(
                    group = %state.id, member = %sender,
                    "syncplay: PreviousItem for stale entry ignored"
                );
                return;
            }
            if state.queue.playing_index > 0 {
                state.queue.playing_index -= 1;
                state.item_started_at = Some(tokio::time::Instant::now());
                // Previous is the user's deliberate undo, never the B226
                // race — clearing this means an immediately-following
                // NextItem is never debounced by a Previous press.
                state.next_item_advanced_at = None;
                tracing::info!(
                    group = %state.id, index = state.queue.playing_index,
                    "syncplay: queue moved to previous item"
                );
                state.broadcast_play_queue("previous_item", true, 0);
                // Settle at the new item's start before the gate (see SetNewQueue).
                state.playback = PlaybackState::Paused { position_ms: 0 };
                let pending = state.follower_ids();
                state.enter_waiting(pending, true, 0, GateReason::PreviousItem, 0);
            }
        }
        GroupMsg::SetRepeatMode { sender: _, mode } => {
            state.queue.repeat_mode = mode;
            state.broadcast_play_queue("repeat_mode", false, state.current_position_ms());
        }
        GroupMsg::SetShuffleMode { sender: _, mode } => {
            state.queue.shuffle_mode = mode;
            state.broadcast_play_queue("shuffle_mode", false, state.current_position_ms());
        }
        GroupMsg::SetGroupName { name } => {
            if !name.trim().is_empty() {
                state.group_name = name;
            }
        }
        GroupMsg::Snapshot { reply } => {
            let summaries = state.member_summaries();
            let snap = GroupSnapshot {
                id: state.id,
                leader: state.leader,
                member_count: state.members.len(),
                buffering_member_count: state.members.values().filter(|m| m.buffering).count(),
                buffering_members: state
                    .members
                    .iter()
                    .filter(|(_, m)| m.buffering)
                    .map(|(id, _)| *id)
                    .collect(),
                play_state: state.play_state(),
                group_name: state.group_name.clone(),
                participants: summaries.iter().map(|s| s.name.clone()).collect(),
                participant_ids: summaries.iter().map(|s| s.member_id).collect(),
                member_users: state.members.values().map(|m| m.user).collect(),
                participant_users: summaries
                    .iter()
                    .map(|s| state.members.get(&s.member_id).and_then(|m| m.user))
                    .collect(),
                current_item_id: state
                    .queue
                    .items
                    .get(state.queue.playing_index)
                    .map(|e| e.item_id.clone()),
                queue_len: state.queue.items.len(),
                queue_item_ids: state
                    .queue
                    .items
                    .iter()
                    .map(|e| e.item_id.clone())
                    .collect(),
                cast_seats: state.cast_seats(),
                tracks: state.tracks.clone(),
                own_tracks_members: state
                    .members
                    .iter()
                    .filter(|(_, m)| m.own_tracks)
                    .map(|(id, _)| *id)
                    .collect(),
            };
            let _ = reply.send(snap);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::delivery::{LocalDelivery, MemberSinks};
    use std::sync::Mutex;
    use std::time::Duration;

    /// The `gate` label is a dashboard contract: it is the only thing that
    /// distinguishes the five situations that all broadcast `"Unpause"` on the
    /// wire. A rename or an accidental collision breaks every query silently,
    /// and a collision is the worse failure — two situations summing into one
    /// series reads as a healthy bucket rather than a missing one.
    #[test]
    fn gate_reason_labels_are_distinct_and_stable() {
        const ALL: [GateReason; 7] = [
            GateReason::Seek,
            GateReason::BufferingUnpause,
            GateReason::QueueChange,
            GateReason::PlaylistItem,
            GateReason::NextItem,
            GateReason::PreviousItem,
            GateReason::Restored,
        ];
        assert_eq!(GateReason::Seek.label(), "seek");
        assert_eq!(GateReason::BufferingUnpause.label(), "buffering_unpause");
        assert_eq!(GateReason::QueueChange.label(), "queue_change");
        assert_eq!(GateReason::PlaylistItem.label(), "playlist_item");
        assert_eq!(GateReason::NextItem.label(), "next_item");
        assert_eq!(GateReason::PreviousItem.label(), "previous_item");
        assert_eq!(GateReason::Restored.label(), "restored");

        let labels: std::collections::HashSet<&str> = ALL.iter().map(|r| r.label()).collect();
        assert_eq!(labels.len(), ALL.len(), "gate labels collide: {labels:?}");

        // The WIRE strings are jellyfin protocol and deliberately NOT distinct
        // — five reasons share "Unpause". Pin the set so a future variant
        // cannot quietly introduce a string jellyfin-web does not match.
        for r in ALL {
            assert!(
                matches!(r.wire(), "Seek" | "Unpause"),
                "{:?} broadcasts {:?}, which jellyfin-web will not match",
                r,
                r.wire()
            );
        }

        // Persistence round-trips the label, so a gate surviving a pod
        // takeover keeps its reason instead of collapsing into `restored`.
        for r in ALL {
            assert_eq!(GateReason::from_label(r.label()), r);
        }
        assert_eq!(GateReason::from_label(""), GateReason::Restored);
        assert_eq!(GateReason::from_label("who_knows"), GateReason::Restored);
    }

    /// The `outcome` label on `pharos_syncplay_gate_total`. `anti_wedge` is
    /// the alarm value — if it ever collided with `resolved`, a hanging group
    /// would sum into the healthy bucket and the alert would never fire.
    #[test]
    fn gate_outcome_labels_are_distinct_and_stable() {
        const ALL: [GateOutcome; 4] = [
            GateOutcome::Resolved,
            GateOutcome::AntiWedge,
            GateOutcome::Superseded,
            GateOutcome::Replaced,
        ];
        assert_eq!(GateOutcome::Resolved.label(), "resolved");
        assert_eq!(GateOutcome::AntiWedge.label(), "anti_wedge");
        assert_eq!(GateOutcome::Superseded.label(), "superseded");
        assert_eq!(GateOutcome::Replaced.label(), "replaced");

        let labels: std::collections::HashSet<&str> = ALL.iter().map(|o| o.label()).collect();
        assert_eq!(labels.len(), ALL.len(), "gate outcomes collide: {labels:?}");
    }

    /// B24 — `snapshot_contains_member` recognises a member id in a REAL
    /// persisted snapshot (produced by the actor's own persistence hook, not a
    /// hand-written JSON that could drift from `PersistState`).
    #[tokio::test]
    async fn snapshot_contains_member_matches_real_persisted_state() {
        struct Capture(Mutex<Option<String>>);
        impl crate::persistence::GroupPersistence for Capture {
            fn persist(&self, _g: GroupId, _e: u64, state_json: String) {
                *self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(state_json);
            }
            fn remove(&self, _g: GroupId) {}
        }
        let capture = Arc::new(Capture(Mutex::new(None)));
        let sinks = MemberSinks::new();
        let delivery = Arc::new(LocalDelivery::new(sinks.clone()));
        let h =
            GroupHandle::spawn_persistent(GroupId::new(), 1_000, delivery, capture.clone(), None);
        let member = MemberId::new();
        let (sink_tx, _sink_rx) = mpsc::channel(8);
        sinks.insert(member, 1, sink_tx);
        let (rtx, rrx) = oneshot::channel();
        h.tx.send(GroupMsg::AddMember {
            user: None,
            member_id: member,
            name: "alison".into(),
            reply: rtx,
        })
        .await
        .unwrap();
        let _ = rrx.await.unwrap();
        // The persistence hook fires on mutation; poll briefly for the write.
        let mut json = None;
        for _ in 0..100 {
            json = capture
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if json.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let json = json.expect("snapshot persisted after AddMember");
        assert!(
            snapshot_contains_member(&json, member),
            "roster member found"
        );
        assert!(
            !snapshot_contains_member(&json, MemberId::new()),
            "foreign member not found"
        );
        assert!(!snapshot_contains_member("not json", member));
    }

    /// Spawn a group whose delivery goes to an in-process `MemberSinks`, the
    /// same wiring the single-replica server uses. Return the sinks so tests can
    /// register each member's socket before `AddMember`.
    fn spawn_group() -> (GroupHandle, MemberSinks) {
        let sinks = MemberSinks::new();
        let delivery = Arc::new(LocalDelivery::new(sinks.clone()));
        let h = GroupHandle::spawn(GroupId::new(), delivery);
        (h, sinks)
    }

    /// Test persistence sink: captures the latest snapshot the actor wrote, so a
    /// second (hydrated) actor can be built from it — modelling takeover.
    #[derive(Default)]
    struct CapturePersistence {
        latest: Mutex<Option<(GroupId, u64, String)>>,
    }
    impl GroupPersistence for CapturePersistence {
        fn persist(&self, group_id: GroupId, epoch_unix_ms: u64, state_json: String) {
            *self.latest.lock().unwrap() = Some((group_id, epoch_unix_ms, state_json));
        }
        fn remove(&self, _group_id: GroupId) {
            *self.latest.lock().unwrap() = None;
        }
    }

    async fn snapshot_of(h: &GroupHandle) -> GroupSnapshot {
        let (tx, rx) = oneshot::channel();
        h.tx.send(GroupMsg::Snapshot { reply: tx }).await.unwrap();
        rx.await.unwrap()
    }

    /// Register `mid`'s sink in `sinks` (as the socket layer does) then send
    /// `AddMember`. Drains the self-`Joined` so tests see the post-join stream.
    async fn join(
        h: &GroupHandle,
        sinks: &MemberSinks,
        mid: MemberId,
        name: &str,
    ) -> mpsc::Receiver<ServerMsg> {
        let (tx, mut rx) = mpsc::channel(64);
        sinks.insert(mid, 1, tx);
        let (reply_tx, reply_rx) = oneshot::channel();
        h.tx.send(GroupMsg::AddMember {
            user: None,
            member_id: mid,
            name: name.into(),
            reply: reply_tx,
        })
        .await
        .unwrap();
        let joined = reply_rx.await.unwrap();
        let first = rx.recv().await;
        assert!(
            matches!(first, Some(ServerMsg::Joined { .. })),
            "first message to a joiner must be Joined, got {first:?}"
        );
        let _ = joined;
        rx
    }

    /// T83 — a member that stops signalling (no KeepAlive-driven ping, no
    /// commands) past MEMBER_TTL_MS is pruned as a ghost; a member that keeps
    /// pinging survives indefinitely. Paused-clock test: `advance` drives both
    /// the prune interval and the TTL arithmetic deterministically.
    #[tokio::test(start_paused = true)]
    async fn ghost_member_is_pruned_while_pinging_member_survives() {
        let (h, sinks) = spawn_group();
        let alive = MemberId::new();
        let ghost = MemberId::new();
        let _rx_alive = join(&h, &sinks, alive, "alive").await;
        let _rx_ghost = join(&h, &sinks, ghost, "ghost").await;
        assert_eq!(snapshot_of(&h).await.participants.len(), 2);

        // 7 × 30s = 210s > MEMBER_TTL_MS (150s). "alive" pings every 30s;
        // "ghost" stays silent. Snapshot after each step is a processing
        // barrier (the actor is a single loop).
        for _ in 0..7 {
            tokio::time::advance(std::time::Duration::from_millis(MEMBER_PRUNE_TICK_MS)).await;
            h.tx.send(GroupMsg::MemberPing { member_id: alive })
                .await
                .unwrap();
            let _ = snapshot_of(&h).await;
        }
        let snap = snapshot_of(&h).await;
        assert_eq!(
            snap.participants,
            vec!["alive".to_string()],
            "ghost pruned, pinger survives"
        );
    }

    /// B1006 — a group whose only member is its host is never ended by the
    /// silence prune: a host waiting for guests (hidden tab, slow rejoin) that
    /// stays quiet past MEMBER_TTL_MS keeps the group and the seat.
    /// Disarm check: with the prune also taking a sole member, the actor ends
    /// and the snapshot answers `None`.
    #[tokio::test(start_paused = true)]
    async fn a_sole_host_silent_past_the_ttl_keeps_its_group() {
        let (h, sinks) = spawn_group();
        let host = MemberId::new();
        let _rx = join(&h, &sinks, host, "host").await;
        for _ in 0..8 {
            tokio::time::advance(Duration::from_millis(MEMBER_PRUNE_TICK_MS)).await;
            let _ = h.snapshot().await;
        }
        assert_eq!(
            h.snapshot().await.map(|g| g.participants),
            Some(vec!["host".to_string()]),
            "the host alone stays seated"
        );
    }

    /// A member whose socket is GONE is awaiting a reconnect, not haunting the
    /// group: it holds no readiness gate (`follower_ids` filters on
    /// `connected`), so pruning it on the same 150 s TTL as a live-but-silent
    /// ghost buys nothing and costs the reconnect.
    ///
    /// Live 2026-07-25: a deploy hydrated the group at 21:15:58; `apply_persist`
    /// stamped every restored member seen-now, giving each exactly
    /// MEMBER_TTL_MS. The LAN member reconnected in 28 s. The WAN member's
    /// jellyfin-web socket backoff took 162 s — so the prune fired at 21:18:28,
    /// its socket registered at 21:18:40, and 12 seconds decided that its next
    /// SyncPlay command answered "NotInGroup". Its socket did not genuinely drop
    /// until twelve minutes later; it was never unresponsive.
    #[tokio::test(start_paused = true)]
    async fn a_disconnected_member_survives_long_enough_to_reconnect() {
        let (h, sinks) = spawn_group();
        let stayed = MemberId::new();
        let dropped = MemberId::new();
        let _rx_stayed = join(&h, &sinks, stayed, "stayed").await;
        let _rx_dropped = join(&h, &sinks, dropped, "dropped").await;
        h.tx.send(GroupMsg::MemberSocketLost { member_id: dropped })
            .await
            .unwrap();

        // Well past MEMBER_TTL_MS (150 s), the window that evicted lace.
        for _ in 0..8 {
            tokio::time::advance(Duration::from_millis(MEMBER_PRUNE_TICK_MS)).await;
            h.tx.send(GroupMsg::MemberPing { member_id: stayed })
                .await
                .unwrap();
            let _ = snapshot_of(&h).await;
        }
        assert_eq!(
            snapshot_of(&h).await.participants.len(),
            2,
            "a member awaiting reconnect must not be pruned on the ghost TTL"
        );

        // The late reconnect lands and heals the member.
        h.tx.send(GroupMsg::ResyncMember {
            member_id: dropped,
            user: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        for _ in 0..8 {
            tokio::time::advance(Duration::from_millis(MEMBER_PRUNE_TICK_MS)).await;
            for m in [stayed, dropped] {
                h.tx.send(GroupMsg::MemberPing { member_id: m })
                    .await
                    .unwrap();
            }
            let _ = snapshot_of(&h).await;
        }
        assert_eq!(
            snapshot_of(&h).await.participants.len(),
            2,
            "the reconnected member is a full member again"
        );
    }

    /// B167 — THE regression test for the 2026-07-29 eviction. A deploy closed
    /// every socket in a watch party; two members' browsers took 22 minutes to
    /// reconnect, and the 600 s grace removed them mid-film while the third —
    /// who happened to keep pressing buttons, refreshing its `last_seen` — was
    /// spared. Quietly watching must not be what gets you evicted.
    ///
    /// This test previously asserted the OPPOSITE (a disconnected member is
    /// pruned once the grace lapses). That contract is what broke the party:
    /// it treats silence as death, and a reconnecting client is silent.
    #[tokio::test(start_paused = true)]
    async fn a_disconnected_member_keeps_its_seat_while_the_group_is_alive() {
        let (h, sinks) = spawn_group();
        let stayed = MemberId::new();
        let gone = MemberId::new();
        let _rx_stayed = join(&h, &sinks, stayed, "stayed").await;
        let _rx_gone = join(&h, &sinks, gone, "gone").await;
        h.tx.send(GroupMsg::MemberSocketLost { member_id: gone })
            .await
            .unwrap();

        // An hour — six times the old grace, and well past the 22 minutes a
        // real browser took.
        let ticks = (3_600_000 / MEMBER_PRUNE_TICK_MS) + 2;
        for _ in 0..ticks {
            tokio::time::advance(Duration::from_millis(MEMBER_PRUNE_TICK_MS)).await;
            h.tx.send(GroupMsg::MemberPing { member_id: stayed })
                .await
                .unwrap();
            let _ = snapshot_of(&h).await;
        }

        let mut participants = snapshot_of(&h).await.participants;
        participants.sort();
        assert_eq!(
            participants,
            vec!["gone".to_string(), "stayed".to_string()],
            "a member whose socket is gone holds no gate and blocks nothing — \
             evicting it only destroys the membership its client is trying to \
             reconnect to"
        );

        // And the seat is still there to come back to.
        h.tx.send(GroupMsg::ResyncMember {
            member_id: gone,
            user: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        assert_eq!(
            snapshot_of(&h).await.participants.len(),
            2,
            "the returning member rejoins its own group, not a new one"
        );
    }

    /// B168 — a socket that comes back to a group whose roster has dropped it
    /// must be TOLD. On 2026-07-29 two evicted members reconnected and the
    /// server said nothing; their clients kept rendering SyncPlay and
    /// free-running their players, and the first either user heard of it was
    /// eleven minutes later when one of them pressed pause. Silence on the
    /// reconnect path is what turns an eviction into a desync.
    #[tokio::test]
    async fn a_socket_returning_to_a_group_it_was_removed_from_is_told() {
        let (h, sinks) = spawn_group();
        let stayed = MemberId::new();
        let evicted = MemberId::new();
        let _rx_stayed = join(&h, &sinks, stayed, "stayed").await;
        let mut rx_evicted = join(&h, &sinks, evicted, "evicted").await;

        h.tx.send(GroupMsg::RemoveMember { member_id: evicted })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        // Drain everything the removal itself produced.
        while rx_evicted.try_recv().is_ok() {}

        // The client's socket returns, still attached to this group.
        h.tx.send(GroupMsg::ResyncMember {
            member_id: evicted,
            user: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        let mut told = false;
        while let Ok(msg) = rx_evicted.try_recv() {
            if matches!(msg, ServerMsg::GroupLeft) {
                told = true;
            }
        }
        assert!(
            told,
            "a reconnecting client the group no longer knows must be told it \
             is out — otherwise it keeps playing against a group that has \
             moved on, which is exactly what 'we got out of sync' looks like"
        );
    }

    /// The other half of B167: retention is not amnesty. A group where NOBODY
    /// holds a socket and nothing has been heard from anyone is over, and is
    /// dissolved WHOLE — never thinned member by member.
    #[tokio::test(start_paused = true)]
    async fn a_group_nobody_returns_to_is_dissolved_whole() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (h, sinks) = spawn_group();
        let a = MemberId::new();
        let b = MemberId::new();
        let _rx_a = join(&h, &sinks, a, "a").await;
        let _rx_b = join(&h, &sinks, b, "b").await;
        for id in [a, b] {
            h.tx.send(GroupMsg::MemberSocketLost { member_id: id })
                .await
                .unwrap();
        }
        let _ = snapshot_of(&h).await;

        // Halfway to the threshold the party is still intact — dissolution is
        // not just "eventually", it is bounded below too.
        for _ in 0..((GROUP_ABANDONED_MS / 2) / MEMBER_PRUNE_TICK_MS) {
            tokio::time::advance(Duration::from_millis(MEMBER_PRUNE_TICK_MS)).await;
            let _ = snapshot_of(&h).await;
        }
        assert_eq!(
            snapshot_of(&h).await.participants.len(),
            2,
            "a group must not dissolve before the abandonment threshold"
        );

        for _ in 0..((GROUP_ABANDONED_MS / 2) / MEMBER_PRUNE_TICK_MS) + 2 {
            tokio::time::advance(Duration::from_millis(MEMBER_PRUNE_TICK_MS)).await;
            tokio::task::yield_now().await;
        }
        for _ in 0..200 {
            if h.tx.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            h.tx.is_closed(),
            "an abandoned group must dissolve, or orphans haunt the join picker"
        );
        assert_eq!(dissolved_count(&snapshotter, DissolveCause::Abandoned), 1);
        assert_eq!(dissolved_count(&snapshotter, DissolveCause::Idle), 0);
    }

    /// How many times `pharos_syncplay_group_dissolved_total{cause}` was
    /// counted, as `snapshotter` saw it.
    fn dissolved_count(
        snapshotter: &pharos_test_metrics::CumulativeSnapshotter,
        cause: DissolveCause,
    ) -> u64 {
        use metrics_util::debugging::DebugValue;
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(ck, _, _, v)| {
                let k = ck.key();
                let ours = k.name() == "pharos_syncplay_group_dissolved_total"
                    && k.labels()
                        .any(|l| l.key() == "cause" && l.value() == cause.label());
                match (ours, v) {
                    (true, DebugValue::Counter(n)) => Some(n),
                    _ => None,
                }
            })
            .sum()
    }

    /// Advance paused time one prune tick at a time for `ms`, pinging `ids`
    /// before each tick so the silence prune never touches them: only the
    /// idle rule can end the group.
    async fn tick_with_pings(h: &GroupHandle, ids: &[MemberId], ms: u64) {
        for _ in 0..(ms / MEMBER_PRUNE_TICK_MS) {
            for id in ids {
                let _ = h.tx.send(GroupMsg::MemberPing { member_id: *id }).await;
            }
            tokio::time::advance(Duration::from_millis(MEMBER_PRUNE_TICK_MS)).await;
            tokio::task::yield_now().await;
        }
    }

    async fn wait_closed(h: &GroupHandle) -> bool {
        for _ in 0..200 {
            if h.tx.is_closed() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        h.tx.is_closed()
    }

    /// B1362 / V1333 — a group nothing has played in for GROUP_IDLE_MS ends,
    /// even while its members hold sockets and ping, and each member is told
    /// `GroupLeft` so its client stops rejoining. Before it, the group stays.
    #[tokio::test(start_paused = true)]
    async fn a_connected_group_nothing_plays_in_ends_after_the_idle_limit() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (h, sinks) = spawn_group();
        let a = MemberId::new();
        let b = MemberId::new();
        let mut rx_a = join(&h, &sinks, a, "a").await;
        let mut rx_b = join(&h, &sinks, b, "b").await;

        tick_with_pings(&h, &[a, b], GROUP_IDLE_MS - 2 * MEMBER_PRUNE_TICK_MS).await;
        assert_eq!(
            snapshot_of(&h).await.participants.len(),
            2,
            "a group must not end before the idle limit"
        );
        while rx_a.try_recv().is_ok() {}
        while rx_b.try_recv().is_ok() {}

        tick_with_pings(&h, &[a, b], 4 * MEMBER_PRUNE_TICK_MS).await;
        assert!(
            wait_closed(&h).await,
            "a group idle past the limit must end, connected members or not"
        );
        for (name, rx) in [("a", &mut rx_a), ("b", &mut rx_b)] {
            let mut told = false;
            while let Ok(msg) = rx.try_recv() {
                told |= matches!(msg, ServerMsg::GroupLeft);
            }
            assert!(told, "member {name} must be told its group ended");
        }
        assert_eq!(dissolved_count(&snapshotter, DissolveCause::Idle), 1);
        assert_eq!(dissolved_count(&snapshotter, DissolveCause::Abandoned), 0);
    }

    /// B1362 — playing is what keeps a group: one that plays through the idle
    /// limit stays, and the count starts again once it stops.
    #[tokio::test(start_paused = true)]
    async fn a_playing_group_is_not_ended_for_idleness() {
        let (h, sinks) = spawn_group();
        let a = MemberId::new();
        let _rx_a = join(&h, &sinks, a, "a").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: a,
            position_ms: 0,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        tick_with_pings(&h, &[a], GROUP_IDLE_MS + 4 * MEMBER_PRUNE_TICK_MS).await;
        assert_eq!(
            snapshot_of(&h).await.participants.len(),
            1,
            "a group that is playing is never idle"
        );

        h.tx.send(GroupMsg::LeaderPause { sender: a })
            .await
            .unwrap();
        tick_with_pings(&h, &[a], GROUP_IDLE_MS - 2 * MEMBER_PRUNE_TICK_MS).await;
        assert_eq!(
            snapshot_of(&h).await.participants.len(),
            1,
            "the idle count starts when playing stops, not when the group began"
        );
        tick_with_pings(&h, &[a], 4 * MEMBER_PRUNE_TICK_MS).await;
        assert!(wait_closed(&h).await, "paused past the limit, it ends");
    }

    /// The `cause` label on `pharos_syncplay_group_dissolved_total` is a
    /// dashboard contract: stable strings, distinct.
    #[test]
    fn dissolve_causes_are_distinct_and_stable() {
        assert_eq!(DissolveCause::Abandoned.label(), "abandoned");
        assert_eq!(DissolveCause::Idle.label(), "idle");
    }

    /// B30 — a group NOBODY ever joined (New whose caller's AddMember failed)
    /// dissolves at the join deadline instead of squatting forever.
    #[tokio::test(start_paused = true)]
    async fn never_joined_group_dissolves_at_join_deadline() {
        let (h, _sinks) = spawn_group();
        // Name it (the New handler does) — still no members.
        h.tx.send(GroupMsg::SetGroupName {
            name: "ghost town".into(),
        })
        .await
        .unwrap();
        // Advance past the 120s join deadline (prune tick wakes the loop).
        for _ in 0..6 {
            tokio::time::advance(Duration::from_secs(30)).await;
            tokio::task::yield_now().await;
        }
        for _ in 0..200 {
            if h.tx.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(h.tx.is_closed(), "never-joined group must dissolve");
    }

    /// B30 guard-rail: the join deadline must NOT kill a group whose creator
    /// joined — a live (pinging) group survives well past it. (A joined-but-
    /// silent group is the T83 ghost path, covered separately.)
    #[tokio::test(start_paused = true)]
    async fn joined_group_survives_past_join_deadline() {
        let (h, sinks) = spawn_group();
        let m = MemberId::new();
        let _rx = join(&h, &sinks, m, "pinger").await;
        for _ in 0..10 {
            tokio::time::advance(Duration::from_secs(30)).await;
            h.tx.send(GroupMsg::MemberPing { member_id: m })
                .await
                .unwrap();
            let _ = snapshot_of(&h).await;
        }
        assert!(
            !h.tx.is_closed(),
            "joined + pinging group must survive well past the join deadline"
        );
    }

    /// REAL-TIME probe (not paused clock): hydrated roster with no reconnects
    /// must ghost-prune + dissolve within ~TTL+tick. Ignored by default (slow);
    /// run explicitly when chasing live prune failures.
    #[tokio::test]
    #[ignore]
    async fn realtime_hydrated_ghosts_prune() {
        let capture1 = Arc::new(CapturePersistence::default());
        let sinks = MemberSinks::new();
        let delivery = Arc::new(LocalDelivery::new(sinks.clone()));
        let gid = GroupId::new();
        let h1 =
            GroupHandle::spawn_persistent(gid, 1_000, delivery.clone(), capture1.clone(), None);
        let _r1 = join(&h1, &sinks, MemberId::new(), "a").await;
        let _r2 = join(&h1, &sinks, MemberId::new(), "b").await;
        let json = capture1.latest.lock().unwrap().clone().unwrap().2;
        drop(h1);
        let capture2 = Arc::new(CapturePersistence::default());
        capture2.persist(gid, 1_000, json.clone());
        let h2 = GroupHandle::spawn_persistent(
            gid,
            1_000,
            Arc::new(LocalDelivery::new(MemberSinks::new())),
            capture2.clone(),
            Some(&json),
        );
        // TTL 150s + tick 30s + slack.
        tokio::time::sleep(Duration::from_secs(200)).await;
        assert!(h2.tx.is_closed(), "actor must dissolve in real time");
        assert!(capture2.latest.lock().unwrap().is_none(), "row removed");
    }

    /// B29 probe — a hydrated EMPTY snapshot (crash orphan) must dissolve on
    /// its first tick and REMOVE its row.
    #[tokio::test(start_paused = true)]
    async fn hydrated_empty_snapshot_dissolves_immediately() {
        let capture = Arc::new(CapturePersistence::default());
        let gid = GroupId::new();
        // Empty-roster snapshot json, produced by serializing a fresh state.
        let empty_state = GroupState::new(
            gid,
            1_000,
            Arc::new(LocalDelivery::new(MemberSinks::new())),
            None,
        );
        let json = serde_json::to_string(&empty_state.to_persist()).unwrap();
        capture.persist(gid, 1_000, json.clone());
        let h = GroupHandle::spawn_persistent(
            gid,
            1_000,
            Arc::new(LocalDelivery::new(MemberSinks::new())),
            capture.clone(),
            Some(&json),
        );
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(31)).await;
            tokio::task::yield_now().await;
        }
        for _ in 0..200 {
            if h.tx.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(h.tx.is_closed(), "hydrated-empty actor must terminate");
        assert!(
            capture.latest.lock().unwrap().is_none(),
            "hydrated-empty group's row must be removed"
        );
    }

    /// B29 — a hydrated group whose members NEVER reconnect must dissolve by
    /// itself: hydration stamps the roster "seen now" but NOT connected, the
    /// group is declared abandoned after GROUP_ABANDONED_MS (B167 moved this
    /// verdict from the member to the group), and the emptied actor terminates
    /// AND deletes its persisted snapshot. This is what keeps orphaned
    /// snapshots (pod restarted, everyone gone) from haunting the join picker
    /// for 48h.
    #[tokio::test(start_paused = true)]
    async fn hydrated_group_with_no_show_members_dissolves_and_removes_snapshot() {
        // Produce a REAL snapshot: an actor with one member persists its state.
        let capture1 = Arc::new(CapturePersistence::default());
        let sinks = MemberSinks::new();
        let delivery = Arc::new(LocalDelivery::new(sinks.clone()));
        let gid = GroupId::new();
        let h1 =
            GroupHandle::spawn_persistent(gid, 1_000, delivery.clone(), capture1.clone(), None);
        let _rx = join(&h1, &sinks, MemberId::new(), "ghost").await;
        let json = capture1
            .latest
            .lock()
            .unwrap()
            .clone()
            .expect("snapshot persisted")
            .2;
        drop(h1);

        // "Restart": hydrate the snapshot on a fresh actor; nobody reconnects.
        let capture2 = Arc::new(CapturePersistence::default());
        // Seed the capture as non-empty so we can observe the REMOVE.
        capture2.persist(gid, 1_000, json.clone());
        let h2 = GroupHandle::spawn_persistent(
            gid,
            1_000,
            Arc::new(LocalDelivery::new(MemberSinks::new())),
            capture2.clone(),
            Some(&json),
        );

        // Abandonment threshold + prune tick (30s) → the no-show roster is
        // reaped and the actor dissolves. Advance well past it.
        for _ in 0..((GROUP_ABANDONED_MS / MEMBER_PRUNE_TICK_MS) + 2) {
            tokio::time::advance(Duration::from_secs(30)).await;
            tokio::task::yield_now().await;
        }
        for _ in 0..200 {
            if h2.tx.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(h2.tx.is_closed(), "orphan group actor must terminate");
        assert!(
            capture2.latest.lock().unwrap().is_none(),
            "orphan group's snapshot must be REMOVED on dissolution"
        );
    }

    /// The `cause` label on `pharos_syncplay_socket_gone_seconds`. The two
    /// causes must never collide: `hydrated` is the post-deploy population
    /// whose reconnect latency justified B167's rule change, and averaging it
    /// into ordinary `socket_lost` blips would hide exactly the tail that
    /// matters.
    #[test]
    fn socket_gone_causes_are_distinct_and_stable() {
        const ALL: [SocketGoneCause; 2] = [SocketGoneCause::SocketLost, SocketGoneCause::Hydrated];
        assert_eq!(SocketGoneCause::SocketLost.label(), "socket_lost");
        assert_eq!(SocketGoneCause::Hydrated.label(), "hydrated");
        let labels: std::collections::HashSet<&str> = ALL.iter().map(|c| c.label()).collect();
        assert_eq!(
            labels.len(),
            ALL.len(),
            "socket-gone causes collide: {labels:?}"
        );
    }

    /// How long a client actually takes to get its `/socket` back is THE
    /// number both reconnect graces were guessed at without: 150 s, then
    /// 600 s, while the real figure on 2026-07-29 was 12–22 minutes. Measure
    /// it, so the next grace is set from data instead of from optimism.
    #[tokio::test(start_paused = true)]
    async fn a_members_reconnect_gap_is_measured() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, sinks, _rx1, _m1) = fresh().await;
        let (m2, mut _rx2) = add_member(&h, &sinks, "second").await;

        h.tx.send(GroupMsg::MemberSocketLost { member_id: m2 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;

        // Deliberately UNDER both prune graces: this test's claim is that the
        // gap is measured at all. Whether a member survives a gap longer than
        // a grace is the fix's claim, tested separately — a test that advanced
        // past the graces here would be asserting two things and would race
        // the prune tick.
        tokio::time::advance(Duration::from_secs(120)).await;
        h.tx.send(GroupMsg::ResyncMember {
            member_id: m2,
            user: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        let found = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(ck, _, _, v)| {
                let k = ck.key();
                if k.name() != "pharos_syncplay_socket_gone_seconds" {
                    return None;
                }
                let labels: Vec<String> = k
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                Some((labels, v))
            });

        let (labels, value) = found.expect(
            "a member's socket coming back must record how long it was gone — \
             without it, every reconnect grace is a guess",
        );
        assert!(
            labels.contains(&"cause=socket_lost".to_string()),
            "the measurement must name why the socket was gone; got {labels:?}"
        );
        let DebugValue::Histogram(samples) = value else {
            panic!("expected a histogram, got {value:?}");
        };
        let secs = samples.first().expect("one sample").into_inner();
        assert!(
            (secs - 120.0).abs() < 1.0,
            "must record the real gap (120s), got {secs}"
        );
    }

    /// 2026-08-30 (Film AI) — a member whose socket was gone long enough
    /// that the ordinary catch-up `Play` had already failed to reposition it
    /// once must ALSO get a real `Seek` on reconnect. Sent alone (never
    /// immediately after another message to the same sink): jellyfin-web's
    /// pre-time-sync command queue keeps only the LAST queued command, so a
    /// `Seek` immediately followed by a `Play` risks the queue collapsing to
    /// just the `Play` and silently dropping the correction.
    #[tokio::test(start_paused = true)]
    async fn a_long_socket_outage_forces_a_seek_on_reconnect() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        h.tx.send(GroupMsg::MemberSocketLost { member_id: m2 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        tokio::time::advance(Duration::from_millis(FORCE_RESEEK_AFTER_OUTAGE_MS + 5_000)).await;

        let mut rx2b = join(&h, &sinks, m2, "second").await;
        let _ = snapshot_of(&h).await;
        drop(rx2);

        let mut saw_seek = false;
        let mut messages_after_seek = 0u32;
        while let Ok(msg) = rx2b.try_recv() {
            if saw_seek {
                messages_after_seek += 1;
            }
            if matches!(msg, ServerMsg::Seek { .. }) {
                saw_seek = true;
            }
        }
        assert!(
            saw_seek,
            "a member returning from a >{FORCE_RESEEK_AFTER_OUTAGE_MS}ms outage must get a real \
             Seek — the ordinary catch-up Play alone already failed to reseat it once"
        );
        assert_eq!(
            messages_after_seek, 0,
            "the Seek must be the LAST message sent on reconnect: a trailing Play risks the \
             client's pre-time-sync queue collapsing to just the Play and dropping the Seek"
        );
    }

    /// The forced reseek is a correction for a GENUINE stall, not chatter on
    /// every ordinary reconnect — a page reload or a brief WiFi blip must not
    /// pay for a Seek nobody needed.
    #[tokio::test(start_paused = true)]
    async fn a_brief_socket_blip_does_not_force_a_reseek() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        h.tx.send(GroupMsg::MemberSocketLost { member_id: m2 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        tokio::time::advance(Duration::from_secs(5)).await;

        let mut rx2b = join(&h, &sinks, m2, "second").await;
        let _ = snapshot_of(&h).await;
        drop(rx2);

        let mut saw_seek = false;
        let mut saw_play = false;
        while let Ok(msg) = rx2b.try_recv() {
            match msg {
                ServerMsg::Seek { .. } => saw_seek = true,
                ServerMsg::Play { .. } => saw_play = true,
                _ => {}
            }
        }
        assert!(
            saw_play,
            "the ordinary catch-up must still resume the member"
        );
        assert!(
            !saw_seek,
            "a brief blip well under the threshold must not force an extra Seek"
        );
    }

    /// T114 — the clamp. An extrapolated position is bounded by the item's
    /// runtime, and by nothing when the runtime is unknown.
    #[test]
    fn a_position_is_bounded_by_the_items_runtime() {
        // Film AV's real numbers from the incident: the model said 5 h 39 m
        // into a 1 h 57 m film.
        assert_eq!(clamp_to_runtime(20_337_295, Some(7_026_771)), 7_026_771);
        // Inside the item, untouched.
        assert_eq!(clamp_to_runtime(3_278_036, Some(7_026_771)), 3_278_036);
        assert_eq!(clamp_to_runtime(7_026_771, Some(7_026_771)), 7_026_771);
        // Unknown runtime: no bound is known, so none is imposed. Inventing
        // one would be worse than the drift it is meant to stop.
        assert_eq!(clamp_to_runtime(20_337_295, None), 20_337_295);
    }

    /// A joiner is never aimed past the end of the film.
    ///
    /// This is the whole user-visible point of T114: on 2026-08-15 a member
    /// joined a group whose model had drifted past the runtime, her player
    /// clamped to the final segment, and it 500'd there on every retry
    /// (B189). Seeded at a position already past the end, because the drift
    /// itself needs hours of wall clock to reproduce and the hydration path
    /// cannot tell how the position got there.
    ///
    /// Seeded past the end by LESS than [`EOF_SETTLE_GRACE_MS`]. The actor's
    /// prune tick fires at spawn and settles a group further past the end into
    /// Paused, so a deeper seed made the joiner get a `Pause` instead of the
    /// `Play` this test reads whenever the tick won the `select!` race after
    /// the seed (failed under CPU load). Inside the grace the settle cannot
    /// run, leaving only the clamp under test.
    #[tokio::test]
    async fn a_joiner_is_never_hydrated_past_the_end_of_the_item() {
        const RUNTIME_MS: u64 = 7_026_771;
        const PAST_END_WITHIN_GRACE_MS: u64 = EOF_SETTLE_GRACE_MS / 2;
        let (h, sinks, _rx1, _m1) = fresh().await;
        h.tx.send(GroupMsg::SeedQueue {
            item_id: "42".into(),
            runtime_ms: Some(RUNTIME_MS),
            position_ms: RUNTIME_MS + PAST_END_WITHIN_GRACE_MS,
            is_paused: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        let (_m2, mut rx2) = add_member(&h, &sinks, "joiner").await;
        let mut aimed_at = None;
        while let Ok(Some(msg)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), rx2.recv()).await
        {
            if let ServerMsg::Play { position_ms, .. } = msg {
                aimed_at = Some(position_ms);
                break;
            }
        }
        let aimed_at = aimed_at.expect("the joiner must be told where to play");
        assert!(
            aimed_at <= RUNTIME_MS,
            "a joiner aimed past the end of the media lands on the final \
             segment and stops there; got {aimed_at} for a {RUNTIME_MS}ms item"
        );
    }

    /// The group stops claiming to be playing a film that has finished.
    ///
    /// The clamp keeps every read honest but leaves the model counting, so the
    /// group reports Playing forever. Past the end by more than the grace, it
    /// settles at the end instead.
    #[tokio::test(start_paused = true)]
    async fn a_group_past_the_end_settles_rather_than_counting_forever() {
        const RUNTIME_MS: u64 = 600_000;
        let (h, _sinks, _rx1, _m1) = fresh().await;
        h.tx.send(GroupMsg::SeedQueue {
            item_id: "42".into(),
            runtime_ms: Some(RUNTIME_MS),
            // Well past the end — beyond any probe-rounding explanation.
            position_ms: RUNTIME_MS + 600_000,
            is_paused: false,
        })
        .await
        .unwrap();
        let snap = snapshot_of(&h).await;
        assert_eq!(snap.play_state, GroupPlayState::Playing, "seeded playing");

        // Outlive the prune tick, which is where the check runs. Polled
        // rather than asserted once: `advance` releases the timer but does not
        // guarantee the actor has processed the tick before the next message,
        // and a snapshot that overtakes it reads Playing. Asserting once made
        // this test pass or fail on scheduler order — it failed roughly one
        // run in two.
        let mut play_state = GroupPlayState::Playing;
        for _ in 0..20 {
            tokio::time::advance(std::time::Duration::from_millis(
                MEMBER_PRUNE_TICK_MS + 1_000,
            ))
            .await;
            play_state = snapshot_of(&h).await.play_state;
            if play_state == GroupPlayState::Paused {
                break;
            }
        }
        assert_eq!(
            play_state,
            GroupPlayState::Paused,
            "a group whose item has ended must not still report Playing"
        );
    }

    /// The settle waits out the grace, so a probed duration that is a shade
    /// short cannot pause a group before the film has actually finished.
    #[tokio::test(start_paused = true)]
    async fn a_group_barely_past_the_runtime_is_not_settled_early() {
        const RUNTIME_MS: u64 = 600_000;
        let (h, _sinks, _rx1, _m1) = fresh().await;
        h.tx.send(GroupMsg::SeedQueue {
            item_id: "42".into(),
            runtime_ms: Some(RUNTIME_MS),
            // Inside the grace: the kind of gap a rounding difference explains.
            position_ms: RUNTIME_MS + (EOF_SETTLE_GRACE_MS / 2),
            is_paused: false,
        })
        .await
        .unwrap();
        tokio::time::advance(std::time::Duration::from_millis(
            MEMBER_PRUNE_TICK_MS + 1_000,
        ))
        .await;
        let snap = snapshot_of(&h).await;
        assert_eq!(
            snap.play_state,
            GroupPlayState::Playing,
            "a second past a probed runtime is not evidence the film ended"
        );
    }

    /// The `state` label on the hydrate signal. Three distinct values, because
    /// the three cases fail differently: `playing` carries an extrapolation
    /// that can run away, `paused` carries a stored position that cannot, and
    /// `idle` means the member was handed nothing at all.
    #[test]
    fn hydrate_states_have_distinct_labels() {
        const ALL: [HydrateState; 3] = [
            HydrateState::Playing,
            HydrateState::Paused,
            HydrateState::Idle,
        ];
        assert_eq!(HydrateState::Playing.label(), "playing");
        assert_eq!(HydrateState::Paused.label(), "paused");
        assert_eq!(HydrateState::Idle.label(), "idle");
        let labels: std::collections::HashSet<&str> = ALL.iter().map(|s| s.label()).collect();
        assert_eq!(
            labels.len(),
            ALL.len(),
            "hydrate states collide: {labels:?}"
        );
    }

    /// The anchor age must be reported in SECONDS and ONLY for the playing
    /// case. A paused group stores its position outright, so there is no
    /// extrapolation; recording a 0 there would read on a dashboard as a
    /// freshly-anchored group rather than as "not applicable".
    #[test]
    fn hydrate_anchor_age_is_seconds_and_playing_only() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        record_hydrate(HydrateState::Playing, Some(90_000));
        record_hydrate(HydrateState::Paused, None);
        record_hydrate(HydrateState::Idle, None);

        let samples: Vec<f64> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, _, _, _)| ck.key().name() == "pharos_syncplay_hydrate_anchor_age_seconds")
            .flat_map(|(_, _, _, v)| match v {
                DebugValue::Histogram(s) => {
                    s.into_iter().map(|f| f.into_inner()).collect::<Vec<f64>>()
                }
                other => panic!("expected a histogram, got {other:?}"),
            })
            .collect();
        assert_eq!(
            samples,
            vec![90.0],
            "exactly one sample, in seconds, for the playing case alone"
        );
    }

    /// The load-bearing claim: hydrating a member into a PLAYING group records
    /// the anchor age. The position that member is aimed at is its anchor plus
    /// that age, so an anchor that stopped being refreshed walks a joiner off
    /// the end of the item — the 2026-08-15 stuck-joiner shape, which was
    /// undiagnosable because this call site logged and counted nothing while
    /// the catch-up `PlayQueue` beside it recorded five fields.
    #[tokio::test]
    async fn hydrating_a_member_into_a_playing_group_records_the_anchor_age() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, sinks, mut leader_rx, leader) = fresh().await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        // Drain the leader's own Play so the group is settled in `Playing`
        // before the joiner arrives.
        assert!(matches!(
            leader_rx.recv().await,
            Some(ServerMsg::Play { .. })
        ));

        let (_m2, _rx2) = add_member(&h, &sinks, "joiner").await;
        let _ = snapshot_of(&h).await;

        let snap = snapshotter.snapshot().into_vec();
        let counted = snap
            .iter()
            .filter(|(ck, _, _, _)| ck.key().name() == "pharos_syncplay_hydrate_total")
            .any(|(ck, _, _, _)| {
                ck.key()
                    .labels()
                    .any(|l| l.key() == "state" && l.value() == "playing")
            });
        assert!(
            counted,
            "a member hydrated into a playing group must be counted; got {snap:?}"
        );
        let has_age = snap.iter().any(|(ck, _, _, v)| {
            ck.key().name() == "pharos_syncplay_hydrate_anchor_age_seconds"
                && matches!(v, DebugValue::Histogram(s) if !s.is_empty())
        });
        assert!(
            has_age,
            "the extrapolation a joiner is aimed with must be measured; got {snap:?}"
        );
    }

    /// A fresh group with one member ("first", the leader). Returns the shared
    /// `MemberSinks` so the test can add more members via `add_member`.
    async fn fresh() -> (
        GroupHandle,
        MemberSinks,
        mpsc::Receiver<ServerMsg>,
        MemberId,
    ) {
        let (h, sinks) = spawn_group();
        let mid = MemberId::new();
        let rx = join(&h, &sinks, mid, "first").await;
        (h, sinks, rx, mid)
    }

    /// Add another member to an existing group + its sinks.
    async fn add_member(
        h: &GroupHandle,
        sinks: &MemberSinks,
        name: &str,
    ) -> (MemberId, mpsc::Receiver<ServerMsg>) {
        let mid = MemberId::new();
        let rx = join(h, sinks, mid, name).await;
        (mid, rx)
    }

    #[tokio::test]
    async fn first_member_becomes_leader() {
        let (h, _sinks, _rx, mid) = fresh().await;
        let (tx, rx) = oneshot::channel();
        h.tx.send(GroupMsg::Snapshot { reply: tx }).await.unwrap();
        let snap = rx.await.unwrap();
        assert_eq!(snap.leader, Some(mid));
        assert_eq!(snap.member_count, 1);
    }

    #[tokio::test]
    async fn fresh_group_survives_a_message_before_its_first_member() {
        // Regression: a New that sends SetGroupName before AddMember must not
        // kill the member-less group (the actor's empty-check used to terminate
        // it before the creator ever joined → "can't create a group").
        let (h, sinks) = spawn_group();
        h.tx.send(GroupMsg::SetGroupName {
            name: "Movie Night".into(),
        })
        .await
        .unwrap();
        // The actor must still be alive to accept the creator.
        let (tx, rx) = mpsc::channel(8);
        let mid = MemberId::new();
        sinks.insert(mid, 1, tx);
        let (reply_tx, reply_rx) = oneshot::channel();
        h.tx.send(GroupMsg::AddMember {
            user: None,
            member_id: mid,
            name: "ali".into(),
            reply: reply_tx,
        })
        .await
        .expect("actor must still be alive after a pre-member message");
        let joined = reply_rx.await.expect("AddMember must complete");
        assert_eq!(joined.leader, mid);
        drop(rx);
    }

    #[tokio::test]
    async fn snapshot_reports_group_name_and_member_names() {
        // The join dialog renders GroupName + Participants from the snapshot —
        // these must be the real name + usernames, not the group id / member-N.
        let (h, sinks, _rx, _mid) = fresh().await;
        let _ = add_member(&h, &sinks, "gf").await;
        h.tx.send(GroupMsg::SetGroupName {
            name: "Movie Night".into(),
        })
        .await
        .unwrap();
        let (tx, rx) = oneshot::channel();
        h.tx.send(GroupMsg::Snapshot { reply: tx }).await.unwrap();
        let snap = rx.await.unwrap();
        assert_eq!(snap.group_name, "Movie Night");
        let mut names = snap.participants.clone();
        names.sort();
        assert_eq!(names, vec!["first".to_string(), "gf".to_string()]);
    }

    #[tokio::test]
    async fn joined_carries_group_name_and_play_state() {
        // V581 — GroupJoined renders GroupName + State from Joined; a
        // joiner must see the creator's name and the live play state, not
        // placeholders.
        let (h, sinks, _rx, _mid) = fresh().await;
        h.tx.send(GroupMsg::SetGroupName {
            name: "Movie Night".into(),
        })
        .await
        .unwrap();
        let mid = MemberId::new();
        let (tx, mut rx) = mpsc::channel(64);
        sinks.insert(mid, 1, tx);
        let (reply_tx, reply_rx) = oneshot::channel();
        h.tx.send(GroupMsg::AddMember {
            user: None,
            member_id: mid,
            name: "late".into(),
            reply: reply_tx,
        })
        .await
        .unwrap();
        let joined = reply_rx.await.unwrap();
        assert_eq!(joined.group_name, "Movie Night");
        assert_eq!(joined.state, GroupPlayState::Idle);
        match rx.recv().await {
            Some(ServerMsg::Joined {
                group_name, state, ..
            }) => {
                assert_eq!(group_name, "Movie Night");
                assert_eq!(state, GroupPlayState::Idle);
            }
            other => panic!("expected Joined, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn non_leader_play_returns_not_leader_error() {
        let (h, sinks, _rx_leader, _leader) = fresh().await;
        let (other_mid, mut other_rx) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: other_mid,
            position_ms: 0,
        })
        .await
        .unwrap();
        let msg = other_rx.recv().await.unwrap();
        match msg {
            ServerMsg::Error { code, .. } => assert_eq!(code, ErrorCode::NotLeader),
            other => panic!("expected Error/NotLeader, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn leader_play_broadcasts_to_all_members() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (_other, mut other_rx) = add_member(&h, &sinks, "second").await;
        // Drain MemberJoined sent to leader.
        let _ = leader_rx.recv().await.unwrap();

        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 5000,
        })
        .await
        .unwrap();

        let m1 = leader_rx.recv().await.unwrap();
        let m2 = other_rx.recv().await.unwrap();
        let check = |m: ServerMsg| match m {
            ServerMsg::Play {
                by: _,
                at_server_ms,
                position_ms,
            } => {
                assert_eq!(position_ms, 5000);
                assert!(at_server_ms >= MIN_LEAD_MS);
            }
            other => panic!("expected Play, got {other:?}"),
        };
        check(m1);
        check(m2);
    }

    /// V395: a group play, pause or seek carries the member whose command
    /// caused it, whichever command path it came by.
    #[tokio::test]
    async fn a_group_play_pause_and_seek_name_the_sender() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (other, mut other_rx) = add_member(&h, &sinks, "second").await;
        let _ = leader_rx.recv().await.unwrap();
        let by_of = |m: ServerMsg| match m {
            ServerMsg::Play { by, .. }
            | ServerMsg::Pause { by, .. }
            | ServerMsg::Seek { by, .. } => by,
            other => panic!("expected a transport message, got {other:?}"),
        };
        let next = async |rx: &mut mpsc::Receiver<ServerMsg>| {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let m = rx.recv().await.unwrap();
                    if matches!(
                        m,
                        ServerMsg::Play { .. } | ServerMsg::Pause { .. } | ServerMsg::Seek { .. }
                    ) {
                        return m;
                    }
                }
            })
            .await
            .expect("a transport message within 2 s")
        };
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        assert_eq!(
            by_of(next(&mut other_rx).await),
            Some(leader),
            "leader play"
        );
        h.tx.send(GroupMsg::LeaderPause { sender: leader })
            .await
            .unwrap();
        assert_eq!(
            by_of(next(&mut other_rx).await),
            Some(leader),
            "leader pause"
        );
        h.tx.send(GroupMsg::Unpause { sender: other })
            .await
            .unwrap();
        assert_eq!(by_of(next(&mut other_rx).await), Some(other), "unpause");
        h.tx.send(GroupMsg::LeaderSeek {
            sender: leader,
            position_ms: 4_000,
        })
        .await
        .unwrap();
        assert_eq!(
            by_of(next(&mut other_rx).await),
            Some(leader),
            "leader seek"
        );
        h.tx.send(GroupMsg::PauseShared { sender: other })
            .await
            .unwrap();
        assert_eq!(
            by_of(next(&mut other_rx).await),
            Some(other),
            "shared pause"
        );
        h.tx.send(GroupMsg::SeekTo {
            sender: other,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        assert_eq!(by_of(next(&mut other_rx).await), Some(other), "shared seek");
    }

    /// V395: a start the group makes on its own (the readiness gate gives up
    /// waiting) names no one.
    #[tokio::test(start_paused = true)]
    async fn a_gate_resolved_start_names_no_one() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (_m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 9_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        tokio::time::advance(Duration::from_millis(SEEK_GATE_TIMEOUT_MS + 500)).await;
        let _ = snapshot_of(&h).await;
        let mut started = None;
        while let Ok(m) = rx2.try_recv() {
            if let ServerMsg::Play { by, .. } = m {
                started = Some(by);
            }
        }
        assert_eq!(started, Some(None), "the gate's start is the group's own");
    }

    #[test]
    fn tracks_outcome_labels_are_distinct_and_stable() {
        let all = [
            (TracksOutcome::Applied, "applied"),
            (TracksOutcome::NotInGroup, "not_in_group"),
            (TracksOutcome::Unchanged, "unchanged"),
            (TracksOutcome::Stale, "stale"),
        ];
        let mut seen = HashSet::new();
        for (outcome, label) in all {
            assert_eq!(outcome.label(), label);
            assert!(seen.insert(label), "{label} repeated");
        }
    }

    async fn tracks_of(h: &GroupHandle) -> GroupTracks {
        snapshot_of(h).await.tracks
    }

    async fn queue_two(h: &GroupHandle, leader: MemberId, first: &str) {
        h.tx.send(GroupMsg::SetNewQueue {
            sender: leader,
            item_ids: vec![first.into(), "99".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
    }

    async fn next_tracks(rx: &mut mpsc::Receiver<ServerMsg>) -> GroupTracks {
        let m = recv_matching(rx, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::Tracks { .. })
        })
        .await
        .expect("a tracks message within 2 s");
        let ServerMsg::Tracks { tracks } = m else {
            unreachable!()
        };
        tracks
    }

    /// V396: a member's audio or subtitle change reaches every member, names
    /// who made it, and a choice left `Unset` is left as it was.
    #[tokio::test]
    async fn a_tracks_change_reaches_every_member_and_keeps_the_unset_half() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::SetTracks {
            sender: m1,
            audio: TrackChoice::Index(2),
            subtitle: TrackChoice::Off,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let want = GroupTracks {
            audio: TrackChoice::Index(2),
            subtitle: TrackChoice::Off,
            by: Some(m1),
        };
        assert_eq!(next_tracks(&mut rx1).await, want);
        assert_eq!(next_tracks(&mut rx2).await, want);

        h.tx.send(GroupMsg::SetTracks {
            sender: m2,
            audio: TrackChoice::Unset,
            subtitle: TrackChoice::Index(5),
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let want = GroupTracks {
            audio: TrackChoice::Index(2),
            subtitle: TrackChoice::Index(5),
            by: Some(m2),
        };
        assert_eq!(next_tracks(&mut rx1).await, want);
        assert_eq!(tracks_of(&h).await, want);
    }

    /// V396: a late joiner starts on the group's tracks (the snapshot the
    /// native `joined` is built from).
    #[tokio::test]
    async fn a_late_joiner_finds_the_groups_tracks_in_the_snapshot() {
        let (h, sinks, _rx1, m1) = fresh().await;
        h.tx.send(GroupMsg::SetTracks {
            sender: m1,
            audio: TrackChoice::Index(1),
            subtitle: TrackChoice::Unset,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let (_m2, _rx2) = add_member(&h, &sinks, "late").await;
        let snap = snapshot_of(&h).await;
        assert_eq!(snap.tracks.audio, TrackChoice::Index(1));
        assert_eq!(snap.tracks.subtitle, TrackChoice::Unset);
        assert_eq!(snap.tracks.by, Some(m1));
    }

    /// V396: "Just me" and "Follow group" are announced and show in the
    /// snapshot; a track change does not touch an own-tracks member's flag.
    #[tokio::test]
    async fn a_member_can_leave_and_rejoin_the_groups_tracks() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::FollowTracks {
            member_id: m2,
            follow: false,
        })
        .await
        .unwrap();
        let m = recv_matching(&mut rx1, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::MemberTracks { .. })
        })
        .await
        .unwrap();
        assert!(matches!(
            m,
            ServerMsg::MemberTracks { member_id, own_tracks: true } if member_id == m2
        ));
        h.tx.send(GroupMsg::SetTracks {
            sender: m1,
            audio: TrackChoice::Index(3),
            subtitle: TrackChoice::Unset,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let snap = snapshot_of(&h).await;
        assert_eq!(snap.own_tracks_members, vec![m2]);
        assert_eq!(snap.tracks.audio, TrackChoice::Index(3));

        h.tx.send(GroupMsg::FollowTracks {
            member_id: m2,
            follow: true,
        })
        .await
        .unwrap();
        assert!(snapshot_of(&h).await.own_tracks_members.is_empty());
    }

    /// V396: moving the group to another item clears its tracks and says so;
    /// adding to the queue without changing what plays does not.
    #[tokio::test]
    async fn a_queue_change_clears_the_tracks_but_an_enqueue_does_not() {
        let (h, _sinks, mut rx1, m1) = fresh().await;
        queue_two(&h, m1, "10").await;
        h.tx.send(GroupMsg::SetTracks {
            sender: m1,
            audio: TrackChoice::Index(2),
            subtitle: TrackChoice::Index(4),
            playlist_item_id: None,
        })
        .await
        .unwrap();
        assert_eq!(next_tracks(&mut rx1).await.audio, TrackChoice::Index(2));

        h.tx.send(GroupMsg::Queue {
            sender: m1,
            item_ids: vec!["50".into()],
            item_runtimes_ms: Vec::new(),
            mode: QueueMode::Queue,
        })
        .await
        .unwrap();
        assert_eq!(tracks_of(&h).await.audio, TrackChoice::Index(2));

        queue_two(&h, m1, "20").await;
        assert_eq!(next_tracks(&mut rx1).await, GroupTracks::default());
        assert_eq!(tracks_of(&h).await, GroupTracks::default());
    }

    /// V396: a pick made on the entry the group has since left is dropped, not
    /// applied to the entry it moved to.
    #[tokio::test]
    async fn a_tracks_pick_from_the_previous_item_is_dropped() {
        let (h, _sinks, mut rx1, m1) = fresh().await;
        let plis = seed_queue(&h, m1, &mut rx1).await;
        h.tx.send(GroupMsg::NextItem {
            sender: m1,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        h.tx.send(GroupMsg::SetTracks {
            sender: m1,
            audio: TrackChoice::Index(3),
            subtitle: TrackChoice::Unset,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        assert_eq!(tracks_of(&h).await, GroupTracks::default());

        h.tx.send(GroupMsg::SetTracks {
            sender: m1,
            audio: TrackChoice::Index(3),
            subtitle: TrackChoice::Unset,
            playlist_item_id: Some(plis[1].clone()),
        })
        .await
        .unwrap();
        assert_eq!(tracks_of(&h).await.audio, TrackChoice::Index(3));
    }

    /// V396, ODD: every outcome of a tracks command is counted under its own
    /// label. Disarmed once, with `record_tracks_outcome` not incrementing:
    /// this went red.
    #[tokio::test]
    async fn every_tracks_outcome_is_counted_under_its_label() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, _sinks, mut rx1, m1) = fresh().await;
        let plis = seed_queue(&h, m1, &mut rx1).await;
        let send_tracks = async |sender: MemberId, audio: TrackChoice, pli: &str| {
            h.tx.send(GroupMsg::SetTracks {
                sender,
                audio,
                subtitle: TrackChoice::Unset,
                playlist_item_id: Some(pli.to_string()),
            })
            .await
            .unwrap();
        };
        send_tracks(m1, TrackChoice::Index(1), &plis[0]).await; // applied
        send_tracks(m1, TrackChoice::Index(1), &plis[0]).await; // unchanged
        send_tracks(m1, TrackChoice::Index(2), &plis[1]).await; // stale
        send_tracks(MemberId::new(), TrackChoice::Index(2), &plis[0]).await; // not in group
        let _ = snapshot_of(&h).await;

        let snap = snapshotter.snapshot().into_vec();
        let count = |outcome: &str| -> u64 {
            snap.iter()
                .filter(|(ck, _, _, _)| ck.key().name() == "pharos_group_tracks_total")
                .filter(|(ck, _, _, _)| {
                    ck.key()
                        .labels()
                        .any(|l| l.key() == "outcome" && l.value() == outcome)
                })
                .map(|(_, _, _, v)| match v {
                    DebugValue::Counter(n) => *n,
                    _ => 0,
                })
                .sum()
        };
        assert_eq!(count("applied"), 1, "{snap:?}");
        assert_eq!(count("unchanged"), 1, "{snap:?}");
        assert_eq!(count("stale"), 1, "{snap:?}");
        assert_eq!(count("not_in_group"), 1, "{snap:?}");
    }

    #[test]
    fn next_hold_outcome_labels_are_distinct_and_stable() {
        let all = [
            (NextHoldOutcome::Applied, "applied"),
            (NextHoldOutcome::NotInGroup, "not_in_group"),
            (NextHoldOutcome::Unchanged, "unchanged"),
            (NextHoldOutcome::Stale, "stale"),
            (NextHoldOutcome::NoItem, "no_item"),
        ];
        let mut seen = HashSet::new();
        for (outcome, label) in all {
            assert_eq!(outcome.label(), label);
            assert!(seen.insert(label), "{label} repeated");
        }
    }

    async fn next_held(rx: &mut mpsc::Receiver<ServerMsg>) -> Option<(String, MemberId)> {
        let m = recv_matching(rx, Duration::from_millis(500), |m| {
            matches!(m, ServerMsg::NextHeld { .. })
        })
        .await?;
        let ServerMsg::NextHeld {
            playlist_item_id,
            by,
        } = m
        else {
            unreachable!()
        };
        Some((playlist_item_id, by))
    }

    /// V986: one member's "keep watching the end" reaches every member,
    /// naming the entry and who held it; holding it again announces nothing.
    #[tokio::test]
    async fn a_next_hold_reaches_every_member_once() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let plis = seed_queue(&h, m1, &mut rx1).await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::HoldNext {
            sender: m2,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        assert_eq!(next_held(&mut rx1).await, Some((plis[0].clone(), m2)));
        assert_eq!(next_held(&mut rx2).await, Some((plis[0].clone(), m2)));

        h.tx.send(GroupMsg::HoldNext {
            sender: m1,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        assert_eq!(next_held(&mut rx1).await, None);
    }

    #[test]
    fn a_reaction_does_not_rewrite_the_persisted_snapshot() {
        let react = GroupMsg::React {
            sender: crate::messages::MemberId(uuid::Uuid::nil()),
            reaction: crate::messages::Reaction::Laugh,
        };
        assert!(!persists(&react), "a reaction is not persisted state");
    }

    #[test]
    fn reaction_labels_are_distinct_and_stable() {
        use crate::messages::Reaction;
        let outcomes = [
            (ReactionOutcome::Sent, "sent"),
            (ReactionOutcome::NotInGroup, "not_in_group"),
            (ReactionOutcome::Throttled, "throttled"),
        ];
        let mut seen = HashSet::new();
        for (outcome, label) in outcomes {
            assert_eq!(outcome.label(), label);
            assert!(seen.insert(label), "{label} repeated");
        }
        let reactions: HashSet<_> = Reaction::ALL.iter().map(|r| r.label()).collect();
        assert_eq!(reactions.len(), Reaction::ALL.len());
    }

    async fn reacted(
        rx: &mut mpsc::Receiver<ServerMsg>,
    ) -> Option<(crate::messages::Reaction, MemberId)> {
        let m = recv_matching(rx, Duration::from_millis(300), |m| {
            matches!(m, ServerMsg::Reacted { .. })
        })
        .await?;
        let ServerMsg::Reacted { reaction, by } = m else {
            unreachable!()
        };
        Some((reaction, by))
    }

    /// V1604: a reaction reaches every other member, naming who sent it, and
    /// not the sender; a second one inside `REACTION_MIN_GAP` is dropped, and
    /// each outcome counts under `pharos_group_reaction_total{outcome,reaction}`.
    /// Disarm check: with the gap check removed, the second reaction arrives.
    /// Paused time: each empty wait below advances the clock 300 ms, so the
    /// second reaction lands 300 ms after the first, inside the 750 ms gap,
    /// however busy the runner is.
    #[tokio::test(start_paused = true)]
    async fn a_reaction_reaches_the_others_and_a_flood_is_dropped() {
        use crate::messages::Reaction;
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, sinks, mut rx1, _m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        let react = async |sender: MemberId, reaction: Reaction| {
            h.tx.send(GroupMsg::React { sender, reaction })
                .await
                .unwrap();
        };
        react(m2, Reaction::Laugh).await;
        assert_eq!(reacted(&mut rx1).await, Some((Reaction::Laugh, m2)));
        assert_eq!(reacted(&mut rx2).await, None, "the sender is not told");

        react(m2, Reaction::Clap).await; // inside the gap
        assert_eq!(reacted(&mut rx1).await, None, "a flood is dropped");
        react(MemberId::new(), Reaction::Wow).await; // not in the group
        assert_eq!(reacted(&mut rx1).await, None);

        tokio::time::sleep(REACTION_MIN_GAP).await;
        react(m2, Reaction::Love).await;
        assert_eq!(reacted(&mut rx1).await, Some((Reaction::Love, m2)));
        let _ = snapshot_of(&h).await;

        let snap = snapshotter.snapshot().into_vec();
        let count = |outcome: &str| -> u64 {
            snap.iter()
                .filter(|(ck, _, _, _)| ck.key().name() == "pharos_group_reaction_total")
                .filter(|(ck, _, _, _)| {
                    ck.key()
                        .labels()
                        .any(|l| l.key() == "outcome" && l.value() == outcome)
                })
                .map(|(_, _, _, v)| match v {
                    DebugValue::Counter(n) => *n,
                    _ => 0,
                })
                .sum()
        };
        assert_eq!(count("sent"), 2, "{snap:?}");
        assert_eq!(count("throttled"), 1, "{snap:?}");
        assert_eq!(count("not_in_group"), 1, "{snap:?}");
    }

    /// V986: a member joining or coming back while the end is held is told so
    /// with its catch-up; once the group moves on the hold is over.
    #[tokio::test]
    async fn a_joiner_learns_of_the_hold_until_the_group_moves_on() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let plis = seed_queue(&h, m1, &mut rx1).await;
        h.tx.send(GroupMsg::HoldNext {
            sender: m1,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let (_m2, mut rx2) = add_member(&h, &sinks, "late").await;
        assert_eq!(next_held(&mut rx2).await, Some((plis[0].clone(), m1)));

        h.tx.send(GroupMsg::NextItem {
            sender: m1,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        let (_m3, mut rx3) = add_member(&h, &sinks, "later").await;
        assert_eq!(next_held(&mut rx3).await, None);
    }

    /// V986: a hold is for one visit to the entry; going back to it after
    /// the group moved on counts down again.
    #[tokio::test]
    async fn a_hold_does_not_come_back_with_its_entry() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let plis = seed_queue(&h, m1, &mut rx1).await;
        h.tx.send(GroupMsg::HoldNext {
            sender: m1,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        h.tx.send(GroupMsg::NextItem {
            sender: m1,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        h.tx.send(GroupMsg::PreviousItem {
            sender: m1,
            playlist_item_id: Some(plis[1].clone()),
        })
        .await
        .unwrap();
        let snap = snapshot_of(&h).await;
        assert_eq!(
            snap.current_item_id.as_deref(),
            Some("10"),
            "back on the held entry"
        );
        let (_m2, mut rx2) = add_member(&h, &sinks, "late").await;
        assert_eq!(next_held(&mut rx2).await, None);
    }

    /// V986, ODD: every outcome of a hold is counted under its own label.
    #[tokio::test]
    async fn every_next_hold_outcome_is_counted_under_its_label() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, _sinks, mut rx1, m1) = fresh().await;
        let hold = async |sender: MemberId, pli: Option<&str>| {
            h.tx.send(GroupMsg::HoldNext {
                sender,
                playlist_item_id: pli.map(str::to_string),
            })
            .await
            .unwrap();
        };
        hold(m1, None).await; // no item
        let plis = seed_queue(&h, m1, &mut rx1).await;
        hold(m1, Some(&plis[1])).await; // stale
        hold(MemberId::new(), Some(&plis[0])).await; // not in group
        hold(m1, Some(&plis[0])).await; // applied
        hold(m1, Some(&plis[0])).await; // unchanged
        let _ = snapshot_of(&h).await;

        let snap = snapshotter.snapshot().into_vec();
        let count = |outcome: &str| -> u64 {
            snap.iter()
                .filter(|(ck, _, _, _)| ck.key().name() == "pharos_group_next_hold_total")
                .filter(|(ck, _, _, _)| {
                    ck.key()
                        .labels()
                        .any(|l| l.key() == "outcome" && l.value() == outcome)
                })
                .map(|(_, _, _, v)| match v {
                    DebugValue::Counter(n) => *n,
                    _ => 0,
                })
                .sum()
        };
        for outcome in ["no_item", "stale", "not_in_group", "applied", "unchanged"] {
            assert_eq!(count(outcome), 1, "{outcome}: {snap:?}");
        }
    }

    #[tokio::test]
    async fn late_ready_after_group_playing_heals_the_member() {
        // Regression: a member whose player finishes loading AFTER the group
        // already started playing (e.g. its transcode start outran the
        // ready-timeout, so it dropped the broadcast Unpause with "no active
        // player") must still be told to play when it finally reports Ready —
        // not left stranded paused while everyone else watches.
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "slow").await;
        // Drain the MemberJoined the leader receives for m2.
        let _ = leader_rx.recv().await.unwrap();

        // Group starts playing (LeaderPlay broadcasts directly — no gate left).
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 5000,
        })
        .await
        .unwrap();
        // Drain the broadcast Play both members receive.
        let _ = leader_rx.recv().await.unwrap();
        let _ = m2_rx.recv().await.unwrap();

        // m2 reports Ready only now — after the group is already Playing and
        // there is no waiting gate.
        h.tx.send(GroupMsg::MemberReady {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();

        // It must be healed with a fresh Play at (at least) the live position.
        match m2_rx.recv().await.unwrap() {
            ServerMsg::Play { position_ms, .. } => assert!(
                position_ms >= 5000,
                "heal Play should resume at the live position, got {position_ms}"
            ),
            other => panic!("expected a heal Play for the late-ready member, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn leader_handoff_on_leader_remove() {
        let (h, sinks, _leader_rx, leader) = fresh().await;
        let (m2_id, mut m2_rx) = add_member(&h, &sinks, "b").await;
        let (m3_id, mut m3_rx) = add_member(&h, &sinks, "c").await;
        h.tx.send(GroupMsg::RemoveMember { member_id: leader })
            .await
            .unwrap();
        // m2 and m3 should both see exactly one LeaderChange + one MemberLeft
        // before any other messages. Order may interleave with their earlier
        // MemberJoined notifications; drain until we find LeaderChange.
        let new_leader = std::cmp::min(m2_id, m3_id);
        let mut seen_leader_change = false;
        for _ in 0..10 {
            tokio::select! {
                Some(m) = m2_rx.recv() => {
                    if let ServerMsg::LeaderChange { leader: l } = m {
                        assert_eq!(l, new_leader);
                        seen_leader_change = true;
                        break;
                    }
                }
                Some(m) = m3_rx.recv() => {
                    if let ServerMsg::LeaderChange { leader: l } = m {
                        assert_eq!(l, new_leader);
                        seen_leader_change = true;
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => break,
            }
        }
        assert!(seen_leader_change, "no LeaderChange observed");
    }

    #[tokio::test]
    async fn buffering_pauses_group_only_once() {
        // V19: a single broadcast of Pause across the group; subsequent
        // BufferingStart from another member does NOT trigger a second
        // broadcast. Each broadcast = one Pause per member sink.
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "b").await;
        let (m3, mut m3_rx) = add_member(&h, &sinks, "c").await;

        // The group must be PLAYING for a member's buffer to freeze it (V19
        // buffer isolation only pauses a playing party).
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 0,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // Drain MemberJoined + the Play notifications.
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}
        while m3_rx.try_recv().is_ok() {}

        // First buffering report → exactly one Pause per NON-buffering member.
        // The buffering member itself gets nothing: pausing its element
        // mid-load stops it from ever emitting `playing`, so it could never
        // post the Ready that lifts the freeze (real Jellyfin: `AllReady`).
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        assert!(matches!(
            leader_rx.recv().await.unwrap(),
            ServerMsg::Pause { .. }
        ));
        assert!(matches!(
            m3_rx.recv().await.unwrap(),
            ServerMsg::Pause { .. }
        ));
        let _ = snapshot_of(&h).await;
        assert!(
            m2_rx.try_recv().is_err(),
            "the buffering member must not be sent the freeze Pause — a paused \
             element never fires `playing`, so it could never Ready"
        );

        // Second buffering report from a different member while group is
        // already paused → no broadcast, no Pause on any sink.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m3,
            position_ms: 0,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let mut extra_pauses = 0;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                Some(m) = leader_rx.recv() => if matches!(m, ServerMsg::Pause { .. }) { extra_pauses += 1 },
                Some(m) = m2_rx.recv() => if matches!(m, ServerMsg::Pause { .. }) { extra_pauses += 1 },
                Some(m) = m3_rx.recv() => if matches!(m, ServerMsg::Pause { .. }) { extra_pauses += 1 },
            }
        }
        assert_eq!(extra_pauses, 0, "buffer storm: extra Pauses observed");
    }

    /// V395: a command that only catches a member up, or freezes the group for
    /// a buffering member, is marked so the activity log does not report it as
    /// the group's own play or pause.
    #[tokio::test]
    async fn catch_up_and_buffering_commands_carry_the_catch_up_marker() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "b").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 10_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let buffering = recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::Pause { .. })
        })
        .await
        .expect("a buffering pause");
        let ServerMsg::Pause { by, .. } = buffering else {
            unreachable!()
        };
        assert_eq!(by, Some(MemberId::CATCH_UP));

        let (_late, mut late_rx) = add_member(&h, &sinks, "late").await;
        let catch_up = recv_matching(&mut late_rx, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::Pause { .. })
        })
        .await
        .expect("a catch-up pause");
        let ServerMsg::Pause { by, .. } = catch_up else {
            unreachable!()
        };
        assert_eq!(by, Some(MemberId::CATCH_UP));
    }

    #[tokio::test]
    async fn late_joiner_during_buffer_pause_gets_pause_not_play() {
        // V19: while the group is paused waiting on a buffering member, a
        // freshly-joined member must NOT be told to Play (which would
        // desync it from the paused cohort). The buffering pause freezes
        // playback state, so the late joiner's catch-up yields Seek+Pause.
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut _m2_rx) = add_member(&h, &sinks, "b").await;
        while leader_rx.try_recv().is_ok() {}

        // Leader is playing.
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 10_000,
        })
        .await
        .unwrap();
        // m2 buffers → group pauses + freezes.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: None,
        })
        .await
        .unwrap();

        // Late joiner during the buffer-pause window.
        let (_late, mut late_rx) = add_member(&h, &sinks, "late").await;
        // Collect a few messages; must include Pause and must NOT include Play.
        let mut saw_pause = false;
        let mut saw_play = false;
        for _ in 0..6 {
            match tokio::time::timeout(Duration::from_millis(100), late_rx.recv()).await {
                Ok(Some(ServerMsg::Pause { .. })) => saw_pause = true,
                Ok(Some(ServerMsg::Play { .. })) => saw_play = true,
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        assert!(saw_pause, "late joiner should receive Pause");
        assert!(
            !saw_play,
            "late joiner must NOT receive Play during buffer pause"
        );
    }

    #[tokio::test]
    async fn observe_clock_extends_lead_time_for_high_rtt() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (_m2, _m2_rx) = add_member(&h, &sinks, "b").await;
        // Drain.
        while leader_rx.try_recv().is_ok() {}

        // Inject a sample with RTT = 1000ms.
        h.tx.send(GroupMsg::ObserveClock {
            member_id: leader,
            t1: 0,
            t2: 50,
            t3: 60,
            t4: 1010, // T4 - T1 = 1010 ; T3 - T2 = 10 ; rtt = 1000
        })
        .await
        .unwrap();

        // Snapshot to ensure the observe was processed.
        let (tx, rx) = oneshot::channel();
        h.tx.send(GroupMsg::Snapshot { reply: tx }).await.unwrap();
        let _ = rx.await.unwrap();

        // Capture server_ms at time of issue.
        let before = std::time::Instant::now();
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 0,
        })
        .await
        .unwrap();
        let msg = leader_rx.recv().await.unwrap();
        let elapsed_since_send = before.elapsed().as_millis() as u64;

        match msg {
            ServerMsg::Play { at_server_ms, .. } => {
                // Lead time = MIN_LEAD_MS + max_rtt/2 = 200 + 500 = 700.
                // at_server_ms is measured from group start; we can't
                // pin it exactly but it must be at least 700 ms ahead
                // of "now-on-server", which translates to: at_server_ms
                // should exceed elapsed_since_send + 700 - small slack.
                assert!(
                    at_server_ms >= 700 - 50,
                    "at_server_ms={at_server_ms} elapsed_since_send={elapsed_since_send}; expected >= 650"
                );
            }
            other => panic!("expected Play, got {other:?}"),
        }
    }

    #[test]
    fn remote_command_maps_to_group_msg() {
        // A forwarded command must reconstruct the matching GroupMsg on the
        // owner. Spot-check a few variants incl. AddMember (synthetic reply).
        let m = MemberId::new();
        assert!(matches!(
            RemoteCommand::AddMember {
                user: None,
                member_id: m,
                name: "x".into()
            }
            .into_group_msg(),
            GroupMsg::AddMember { member_id, .. } if member_id == m
        ));
        assert!(matches!(
            RemoteCommand::Resync { member_id: m, user: None }.into_group_msg(),
            GroupMsg::ResyncMember { member_id, .. } if member_id == m
        ));
        assert!(matches!(
            RemoteCommand::PauseShared { sender: m }.into_group_msg(),
            GroupMsg::PauseShared { sender } if sender == m
        ));
        assert!(matches!(
            RemoteCommand::SetNewQueue {
                sender: m,
                item_ids: vec!["a".into()],
                item_runtimes_ms: Vec::new(),
                playing_index: 0,
                start_position_ms: 9
            }
            .into_group_msg(),
            GroupMsg::SetNewQueue {
                start_position_ms: 9,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn snapshot_persists_and_hydrates_onto_a_new_replica() {
        // Phase B4.3c: drive a group through real mutations on "replica A",
        // capturing each persisted snapshot; then spawn a fresh actor on
        // "replica B" hydrated from that snapshot (the deploy takeover) and
        // assert the coordination state — leader, roster, queue, playback,
        // group name — carried across.
        let cap = Arc::new(CapturePersistence::default());
        let sinks_a = MemberSinks::new();
        let gid = GroupId::new();
        let epoch = unix_now_ms();
        let a = GroupHandle::spawn_persistent(
            gid,
            epoch,
            Arc::new(LocalDelivery::new(sinks_a.clone())),
            cap.clone(),
            None,
        );

        // Two members; leader sets a queue and starts playing.
        let leader = MemberId::new();
        let _lr = join(&a, &sinks_a, leader, "leader").await;
        let m2 = MemberId::new();
        let _r2 = join(&a, &sinks_a, m2, "gf").await;
        a.tx.send(GroupMsg::SetGroupName {
            name: "Movie Night".into(),
        })
        .await
        .unwrap();
        a.tx.send(GroupMsg::SetNewQueue {
            sender: leader,
            item_ids: vec!["ep1".into(), "ep2".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 1,
            start_position_ms: 4200,
        })
        .await
        .unwrap();
        // Drain the actor by round-tripping a Snapshot so all writes landed.
        let snap_a = snapshot_of(&a).await;

        // Grab the last persisted blob (the takeover source).
        let (cap_gid, cap_epoch, json) = cap.latest.lock().unwrap().clone().expect("persisted");
        assert_eq!(cap_gid, gid);
        assert_eq!(cap_epoch, epoch, "epoch persisted for a stable time base");

        // Replica B hydrates a fresh actor from the snapshot. Its members'
        // sinks re-register on THIS replica (reconnect), but for the state
        // assertion we only need the roster/queue/leader to have carried over.
        let sinks_b = MemberSinks::new();
        let b = GroupHandle::spawn_persistent(
            gid,
            cap_epoch,
            Arc::new(LocalDelivery::new(sinks_b)),
            cap.clone(),
            Some(&json),
        );
        let snap_b = snapshot_of(&b).await;

        assert_eq!(snap_b.leader, Some(leader), "leader survived takeover");
        assert_eq!(snap_b.member_count, 2, "roster survived takeover");
        assert_eq!(snap_b.group_name, "Movie Night");
        assert_eq!(snap_b.play_state, snap_a.play_state);
        let mut names = snap_b.participants.clone();
        names.sort();
        assert_eq!(names, vec!["gf".to_string(), "leader".to_string()]);
    }

    #[tokio::test]
    async fn reconnect_resync_resends_group_joined_first() {
        // A reconnected socket (page reload / deploy rollover) is a FRESH
        // jellyfin-web Manager whose `this.groupInfo` is null and whose SyncPlay
        // is not enabled. The catch-up MUST lead with `Joined` (→ GroupJoined),
        // or the client (a) logs "SyncPlay not enabled, ignoring command" for the
        // Unpause and (b) crashes reading `this.groupInfo.Participants` on the
        // PlayQueue — poisoning SyncPlay for the whole session.
        let (h, sinks, _leader_rx, leader) = fresh().await;
        h.tx.send(GroupMsg::SetNewQueue {
            sender: leader,
            item_ids: vec!["ep1".into(), "ep2".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 0,
        })
        .await
        .unwrap();

        // Second member joins, then drain everything its own join produced.
        let (gf, mut gf_rx) = add_member(&h, &sinks, "gf").await;
        let _ = snapshot_of(&h).await; // flush the actor
        while gf_rx.try_recv().is_ok() {}

        // Now simulate the reconnect: its fresh sink is already swapped in, the
        // actor re-sends the catch-up.
        h.tx.send(GroupMsg::ResyncMember {
            member_id: gf,
            user: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await; // flush the actor

        let first = gf_rx.try_recv().expect("catch-up must send something");
        assert!(
            matches!(first, ServerMsg::Joined { .. }),
            "reconnect catch-up must lead with Joined (GroupJoined), got {first:?}"
        );
        // The queue + playback state still follow.
        let mut saw_queue = false;
        while let Ok(msg) = gf_rx.try_recv() {
            if matches!(msg, ServerMsg::PlayQueue { .. }) {
                saw_queue = true;
            }
        }
        assert!(
            saw_queue,
            "reconnect catch-up must still resend the PlayQueue"
        );
    }

    /// ODD signal test for the seed-path instrumentation: a group seeded from
    /// the creator's already-active playback (`SeedQueue`) leaves the creator
    /// UNBOUND — it receives no PlayQueue, so its player never learns the
    /// server-minted `playlist_item_id`. A LATER joiner's catch-up, by contrast,
    /// DOES carry that server PLI. The two never match, which is why the
    /// creator's Ready can't satisfy a gate (the live wedge, 2026-07-26). This
    /// pins the facts the `creator_bound=false` seed log and the
    /// `sent catch-up PlayQueue` log narrate; if seeding is ever changed to bind
    /// the creator, this test must be updated in lockstep with the trace.
    #[tokio::test]
    async fn seed_leaves_creator_unbound_but_hydrates_joiner_with_server_pli() {
        let (h, sinks, mut creator_rx, _creator) = fresh().await;
        let _ = snapshot_of(&h).await; // flush the join
        while creator_rx.try_recv().is_ok() {} // drain join traffic

        // Creator hits "create group" while already playing: SeedQueue fills
        // server state only.
        h.tx.send(GroupMsg::SeedQueue {
            item_id: "nge_ep1".into(),
            runtime_ms: None,
            position_ms: 31_667,
            is_paused: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await; // flush the seed

        // The creator was sent NOTHING (creator_bound=false): no PlayQueue that
        // would hand it the server PLI.
        while let Ok(msg) = creator_rx.try_recv() {
            assert!(
                !matches!(msg, ServerMsg::PlayQueue { .. }),
                "seed must NOT send the creator a PlayQueue (unbound), got {msg:?}"
            );
        }

        // A later joiner's catch-up DOES carry the server-minted PLI — the value
        // the creator never received, and thus can never echo in a Ready.
        let (_joiner, mut joiner_rx) = add_member(&h, &sinks, "jana").await;
        let _ = snapshot_of(&h).await;
        let mut server_pli = None;
        while let Ok(msg) = joiner_rx.try_recv() {
            if let ServerMsg::PlayQueue { items, .. } = msg {
                server_pli = items.first().map(|i| i.playlist_item_id.clone());
            }
        }
        let server_pli = server_pli.expect("joiner catch-up must carry a PlayQueue");
        assert!(
            !server_pli.is_empty(),
            "seeded queue must mint a non-empty server PLI the creator never saw"
        );
    }

    /// B186 — a creator watching ALONE never gets a second member, so B183's
    /// join-triggered promotion never fires and the group stays unbound
    /// forever. Live 2026-08-02: a group seeded at `creator_bound = false`,
    /// then `command dispatched command=unpause` returning 204 with no gate
    /// open, no freeze and no other trace — the server did everything right
    /// and the film stayed paused, because the client held no queue entry for
    /// the command to apply to.
    ///
    /// Pressing play is an unambiguous request for group behaviour, so it earns
    /// the same one-off reload the join path already accepts.
    #[tokio::test]
    async fn a_solo_creators_unpause_binds_the_seeded_queue() {
        let (h, _sinks, mut creator_rx, creator) = fresh().await;
        let _ = snapshot_of(&h).await;
        while creator_rx.try_recv().is_ok() {}

        h.tx.send(GroupMsg::SeedQueue {
            item_id: "iron_man".into(),
            runtime_ms: None,
            position_ms: 51_212,
            is_paused: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // Precondition: the seed bound nobody. Without this the test could pass
        // on a seed that had already broadcast, proving nothing.
        while let Ok(msg) = creator_rx.try_recv() {
            assert!(
                !matches!(msg, ServerMsg::PlayQueue { .. }),
                "seed must leave the creator unbound, got {msg:?}"
            );
        }

        // The creator — still the only member — pauses, then presses play.
        h.tx.send(GroupMsg::PauseShared { sender: creator })
            .await
            .unwrap();
        h.tx.send(GroupMsg::Unpause { sender: creator })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;

        let mut queue_pli = None;
        let mut resumed = false;
        while let Ok(msg) = creator_rx.try_recv() {
            match msg {
                ServerMsg::PlayQueue { items, .. } => {
                    queue_pli = items.first().map(|i| i.playlist_item_id.clone());
                }
                ServerMsg::Play { .. } => resumed = true,
                _ => {}
            }
        }
        let pli = queue_pli.expect(
            "a solo creator's group command must promote the seeded queue — \
             without a PlayQueue the client holds no entry to apply it to, which \
             is a play button that does nothing",
        );
        assert!(!pli.is_empty(), "promoted queue must carry a server PLI");
        assert!(
            resumed,
            "the unpause must still take effect after the promotion"
        );
    }

    /// B184 — an unpause breaks a V19 freeze ONCE; a re-freeze moments later
    /// means the member never recovered, and superseding again is a loop.
    ///
    /// Live 2026-08-01: freeze (held 20.9s, `superseded`) -> re-freeze 3s later
    /// -> freeze (held 30.0s, `superseded`), across which playback advanced
    /// from 13.4s to 16.5s of the episode. The room watched two seconds of
    /// video on repeat for a minute. jellyfin-web auto-fires `Unpause` about a
    /// second after a queue change, so this needs no human pressing anything.
    ///
    /// The FIRST supersede must still work — that is B137's escape hatch for a
    /// member holding a stale flag it has no transition left to clear — so this
    /// asserts both halves.
    #[tokio::test(start_paused = true)]
    async fn an_unpause_breaks_a_buffering_freeze_once_but_not_on_a_loop() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, _rx2) = add_member(&h, &sinks, "jana").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 13_461,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}

        // jana stalls -> V19 freezes the group.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 13_461,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "a buffering member must freeze the group (V19)"
        );

        // Her client auto-unpauses. B137: this supersedes the freeze.
        h.tx.send(GroupMsg::Unpause { sender: m2 }).await.unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Playing,
            "the FIRST unpause must still break the freeze — removing that \
             reinstates the hang B137 fixed"
        );

        // She never actually recovered: 3s later she re-reports, exactly as
        // measured live.
        tokio::time::advance(Duration::from_millis(3_000)).await;
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 16_541,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "the re-report must re-freeze the group"
        );

        // The auto-unpause fires again. THIS one must be declined, or the loop
        // runs until the link improves.
        h.tx.send(GroupMsg::Unpause { sender: m2 }).await.unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "a re-freeze right after a supersede proves the member never \
             recovered; superseding again is the replay loop"
        );

        // Declining must not become a hang: the freeze still ends the honest
        // way, when the member actually recovers. (It is anti-wedge bounded
        // too — see `buffering_freeze_times_out_via_anti_wedge`.) This is the
        // whole difference between waiting for a real answer and looping on a
        // fake one.
        h.tx.send(GroupMsg::BufferingEnd { member_id: m2 })
            .await
            .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Playing,
            "a genuine recovery must still resume the group"
        );
    }

    /// B183 — a joiner into a SEED-ONLY group must leave everyone bound to one
    /// queue, creator included.
    ///
    /// The seed deliberately tells nobody, so that a creator already watching is
    /// not reloaded. That is free while the creator is alone and stops being
    /// free the instant it invites somebody: no client holds the server-minted
    /// `playlist_item_id`, so the joiner is handed a queue nobody else can
    /// follow and the creator can never satisfy a gate. Live on 2026-08-01 a
    /// member joined such a group THREE times in 90 seconds and never sent a
    /// single `Ready`; the operator had to destroy the group and restart
    /// playback inside a fresh one, which is precisely the broadcast this now
    /// performs automatically.
    ///
    /// The assertion is that both members hold the SAME pli — that is what
    /// "bound" means operationally, since a Ready echoing a pli the group does
    /// not recognise satisfies nothing.
    #[tokio::test]
    async fn a_joiner_promotes_a_seed_only_queue_so_every_member_is_bound() {
        let (h, sinks, mut creator_rx, _creator) = fresh().await;
        let _ = snapshot_of(&h).await;
        while creator_rx.try_recv().is_ok() {}

        h.tx.send(GroupMsg::SeedQueue {
            item_id: "nge_ep1".into(),
            runtime_ms: None,
            position_ms: 609_254,
            is_paused: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        // Still alone: the seed must stay silent, or it defeats its own purpose.
        while let Ok(msg) = creator_rx.try_recv() {
            assert!(
                !matches!(msg, ServerMsg::PlayQueue { .. }),
                "seeding must not disturb a creator who is still alone: {msg:?}"
            );
        }

        let (_joiner, mut joiner_rx) = add_member(&h, &sinks, "jana").await;
        let _ = snapshot_of(&h).await;

        let pli_of = |rx: &mut tokio::sync::mpsc::Receiver<ServerMsg>| {
            let mut found = None;
            while let Ok(msg) = rx.try_recv() {
                if let ServerMsg::PlayQueue { items, .. } = msg {
                    found = items.first().map(|i| i.playlist_item_id.clone());
                }
            }
            found
        };
        let joiner_pli = pli_of(&mut joiner_rx).expect("the joiner must get a queue");
        let creator_pli = pli_of(&mut creator_rx).expect(
            "the creator must be bound once somebody joins — without this it \
             holds no server pli and can never satisfy a gate",
        );
        assert_eq!(
            creator_pli, joiner_pli,
            "both members must follow the SAME queue entry"
        );
    }

    /// B182 — a seek gate must not wait the new-item timeout.
    ///
    /// `READY_TIMEOUT_MS` is sized for a client LOADING a new item (measured
    /// acks out to 18.1s). A seek loads nothing: the item is already open, and
    /// when the target sits inside the buffered range the player has nothing to
    /// transition through, so jellyfin-web emits no `Ready` at all — the same
    /// "cannot answer" case B137 established for the unpause gate. Measured on
    /// the deployment 2026-08-01, 5 of 9 seeks ran the FULL 30s
    /// (`gate_wait_seconds_sum{reason="seek",outcome="anti_wedge"} 150.005`).
    ///
    /// Asserted as a bound rather than an exact value: the point is that a room
    /// full of people is not held for half a minute by an answer that cannot
    /// arrive.
    #[tokio::test(start_paused = true)]
    async fn a_seek_gate_gives_up_long_before_the_new_item_timeout() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (_m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // A seek nobody ever acks — the live shape.
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 866_103,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "the seek must have opened a gate"
        );

        tokio::time::advance(Duration::from_millis(SEEK_GATE_TIMEOUT_MS + 500)).await;
        let _ = snapshot_of(&h).await;
        assert_ne!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "the gate must have given up by {SEEK_GATE_TIMEOUT_MS}ms; on the \
             30s new-item timeout this is still open and the room is frozen"
        );
    }

    /// A seek gate restored from a snapshot (a pod takeover mid-seek) kept its
    /// reason but was re-armed on the 30 s new-item timeout regardless — six
    /// times the bound B182 set for a seek. The restored gate must honour its
    /// own reason's timeout.
    #[tokio::test(start_paused = true)]
    async fn a_restored_seek_gate_keeps_the_seek_timeout() {
        let member = MemberId::new();
        let ps = PersistState {
            members: vec![PersistMember {
                user: None,
                id: member,
                name: "one".into(),
                ignore_wait: false,
                kind: MemberKind::Player,
                cast: None,
            }],
            leader: Some(member),
            group_paused_due_to_buffering: false,
            buffering_resume_playing: false,
            playback: PersistPlayback::Paused {
                position_ms: 60_000,
            },
            queue_items: vec![PersistQueueItem {
                item_id: "1".into(),
                playlist_item_id: "pli-1".into(),
                runtime_ms: None,
            }],
            playing_index: 0,
            repeat_mode: String::new(),
            shuffle_mode: String::new(),
            queue_updated_unix_ms: 1,
            waiting: Some(PersistWaiting {
                pending: vec![member],
                resume_playing: true,
                position_ms: 60_000,
                reason: GateReason::Seek.label().to_string(),
            }),
            group_name: "g".into(),
        };
        let json = serde_json::to_string(&ps).unwrap();
        let sinks = MemberSinks::new();
        let delivery = Arc::new(LocalDelivery::new(sinks.clone()));
        let (tx, mut rx) = mpsc::channel(64);
        sinks.insert(member, 1, tx);
        let h = GroupHandle::spawn_persistent(
            GroupId::new(),
            1_000,
            delivery,
            Arc::new(CapturePersistence::default()),
            Some(&json),
        );
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "the gate must be restored open"
        );

        tokio::time::advance(Duration::from_millis(SEEK_GATE_TIMEOUT_MS + 500)).await;
        let _ = snapshot_of(&h).await;
        assert_ne!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "a restored seek gate must give up by {SEEK_GATE_TIMEOUT_MS}ms, not {READY_TIMEOUT_MS}ms"
        );
        let play = recv_matching(&mut rx, Duration::from_millis(100), |m| {
            matches!(
                m,
                ServerMsg::Play {
                    position_ms: 60_000,
                    ..
                }
            )
        })
        .await;
        assert!(
            play.is_some(),
            "the resolved gate resumes at the seek target"
        );
    }

    /// B27 — a mid-play buffering freeze is INVOLUNTARY: when the last
    /// buffering member reports Ready, the group must resume by itself
    /// (Jellyfin parity — WaitingGroupState issues an internal Unpause).
    /// Previously it stayed paused until a human pressed play.
    #[tokio::test]
    async fn buffering_freeze_auto_resumes_on_last_ready() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        // Leader = the FIRST member (election runs only on the empty-join;
        // a later, lower id does NOT usurp).
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // m2 stalls: group freezes with ONE corrective Pause (V19).
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        let mut saw_pause = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Pause { .. }) {
                saw_pause = true;
            }
        }
        assert!(saw_pause, "buffering must freeze the group with a Pause");

        // m2 recovers → Ready (the HTTP wire pairing) → the group must
        // RESUME on its own: both members receive a scheduled Play.
        h.tx.send(GroupMsg::MemberReady {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        let mut m1_play = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                m1_play = true;
            }
        }
        let mut m2_play = false;
        while let Ok(msg) = rx2.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                m2_play = true;
            }
        }
        assert!(
            m1_play && m2_play,
            "last buffering member's Ready must auto-resume the whole group"
        );
        let snap = snapshot_of(&h).await;
        assert_eq!(snap.play_state, GroupPlayState::Playing);
    }

    /// Track-change wedge (Root Cause C): a member whose cold transcode reload
    /// overran its start budget posts `SetIgnoreWait(true)` to opt out of the
    /// wait. A V19 buffering freeze opens no readiness gate, so opting out must
    /// ALSO clear the member's buffering flag and actively re-resume — otherwise
    /// the group stays frozen until the 30s anti-wedge (the reported "stuck
    /// syncing, had to seek back to recover" symptom).
    #[tokio::test]
    async fn set_ignore_wait_clears_buffering_freeze_and_resumes() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // m2 reloads for a track change → BufferingStart freezes the group.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "buffering must freeze the group"
        );

        // m2's cold reload overruns the budget → it opts out. This must lift the
        // freeze immediately, NOT wait out BUFFERING_MAX_MS.
        h.tx.send(GroupMsg::SetIgnoreWait {
            member_id: m2,
            ignore: true,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        let mut m1_play = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                m1_play = true;
            }
        }
        assert!(
            m1_play,
            "opting a buffering member out must resume the group without the 30s anti-wedge"
        );
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Playing,
            "group must be Playing again after the opt-out"
        );
    }

    /// A member whose /socket dropped must NOT hold an open readiness gate:
    /// the group resolves for the still-connected members instead of freezing
    /// until the 30s anti-wedge. The dropped member is KEPT in the roster for
    /// the reconnect grace and resyncs when its socket returns. This is the
    /// "one friend's flaky connection freezes the whole group" bug (Loki:
    /// repeated `readiness gate timed out` while a member's socket flapped and
    /// its HTTP `Ready`/`Pause`/`Seek` were dropped for minutes).
    #[tokio::test]
    async fn socket_loss_frees_the_gate_without_dropping_the_member() {
        let (h, sinks) = spawn_group();
        let m1 = MemberId::new();
        let m2 = MemberId::new();
        let mut rx1 = join(&h, &sinks, m1, "one").await;
        let _rx2 = join(&h, &sinks, m2, "two").await;

        // Open a readiness gate on both members (SetNewQueue → Unpause gate).
        h.tx.send(GroupMsg::SetNewQueue {
            sender: m1,
            item_ids: vec!["1".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "SetNewQueue opens a readiness gate"
        );
        while rx1.try_recv().is_ok() {}

        // m1 is ready; only the (about-to-disconnect) m2 remains pending.
        h.tx.send(GroupMsg::MemberReady {
            member_id: m1,
            position_ms: 0,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "gate still waits on m2 before its socket drops"
        );

        // m2's socket drops. The gate must resolve for m1 NOW, not in 30s.
        h.tx.send(GroupMsg::MemberSocketLost { member_id: m2 })
            .await
            .unwrap();
        let snap = snapshot_of(&h).await;
        assert_eq!(
            snap.play_state,
            GroupPlayState::Playing,
            "a dropped socket must not hold the gate — the group resumes for the rest"
        );
        assert_eq!(
            snap.participants.len(),
            2,
            "the dropped member is kept in the roster for the reconnect grace"
        );
        let mut got_play = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                got_play = true;
            }
        }
        assert!(
            got_play,
            "the still-connected member gets the resolved Play"
        );
    }

    /// A gate whose LAST holdout drops out INSIDE the scheduled command's lead
    /// window is empty but premature: B38 forbids resolving before
    /// `not_before`, and nothing later re-checks. Every later ack sees
    /// `was_pending = false`, so the gate sat until its anti-wedge deadline
    /// (5 s for a seek) and was counted as a hang. It must resolve the moment
    /// the schedule instant passes — as `resolved`, not `anti_wedge`.
    #[tokio::test]
    async fn a_gate_emptied_inside_the_lead_window_resolves_at_the_schedule_time() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}

        // Seek → gate on both, not_before = now + lead (200 ms, no RTT samples).
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 60_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}

        // Both sockets blip immediately — inside the lead window.
        for mid in [m1, m2] {
            h.tx.send(GroupMsg::MemberSocketLost { member_id: mid })
                .await
                .unwrap();
        }
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "premature: the gate must not resolve before the seek's schedule time"
        );

        // Well before SEEK_GATE_TIMEOUT_MS (5 s) — just past the lead — the
        // empty gate must have resolved and Play must have gone out.
        let play = recv_matching(&mut rx1, Duration::from_millis(1_500), |m| {
            matches!(
                m,
                ServerMsg::Play {
                    position_ms: 60_000,
                    ..
                }
            )
        })
        .await;
        assert!(
            play.is_some(),
            "an empty gate must resolve at its schedule time, not at the anti-wedge deadline"
        );
    }

    /// After a socket loss, a NEW gate must not wait on the disconnected member
    /// either — it's excluded from the followers until it reconnects, so a
    /// gate opened during the reconnect grace resolves on the live members.
    #[tokio::test]
    async fn a_new_gate_does_not_wait_on_a_disconnected_member() {
        let (h, sinks) = spawn_group();
        let m1 = MemberId::new();
        let m2 = MemberId::new();
        let mut rx1 = join(&h, &sinks, m1, "one").await;
        let _rx2 = join(&h, &sinks, m2, "two").await;

        h.tx.send(GroupMsg::MemberSocketLost { member_id: m2 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}

        // Open a gate AFTER m2 is gone; only m1 is a follower now.
        h.tx.send(GroupMsg::SetNewQueue {
            sender: m1,
            item_ids: vec!["1".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        // m1 readies — the gate must resolve without waiting on the absent m2.
        h.tx.send(GroupMsg::MemberReady {
            member_id: m1,
            position_ms: 0,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Playing,
            "a gate opened during the grace must not wait on a disconnected member"
        );
    }

    /// A reconnect restores the member to the followers, so it participates in
    /// gates again (the group waits on it once its socket is back).
    #[tokio::test]
    async fn reconnect_restores_a_member_to_the_gate() {
        let (h, sinks) = spawn_group();
        let m1 = MemberId::new();
        let m2 = MemberId::new();
        let mut rx1 = join(&h, &sinks, m1, "one").await;
        let _rx2 = join(&h, &sinks, m2, "two").await;

        h.tx.send(GroupMsg::MemberSocketLost { member_id: m2 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;

        // m2's socket comes back (idempotent re-join refreshes the member).
        let _rx2b = join(&h, &sinks, m2, "two").await;
        while rx1.try_recv().is_ok() {}

        // A fresh gate must now WAIT on m2 again — m1 readying alone is not enough.
        h.tx.send(GroupMsg::SetNewQueue {
            sender: m1,
            item_ids: vec!["1".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        h.tx.send(GroupMsg::MemberReady {
            member_id: m1,
            position_ms: 0,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "a reconnected member is a follower again — the gate waits on it"
        );
    }

    /// Root Cause A: a deliberate pause DURING a member's buffer freeze must
    /// win — the later Ready must NOT force-resume the group out from under the
    /// user's pause. Before the intent capture, every freeze recovery path
    /// called start_playing unconditionally.
    #[tokio::test]
    async fn user_pause_during_buffer_freeze_is_not_overridden_by_ready() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // m2 buffers → group freezes (was playing → resume intent = play).
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        // The user deliberately pauses while m2 is still buffering.
        h.tx.send(GroupMsg::PauseShared { sender: m1 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // m2 recovers → Ready. The group must STAY paused, not resume.
        h.tx.send(GroupMsg::MemberReady {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        let mut saw_play = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                saw_play = true;
            }
        }
        assert!(
            !saw_play,
            "a Ready after a deliberate pause must not force-resume the group"
        );
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "group must remain paused after the user pause"
        );
    }

    /// Root Cause A (already-paused variant): a track-change reload while the
    /// group is PAUSED must not engage the freeze, so the reload's Ready leaves
    /// the group paused rather than resuming Playing.
    #[tokio::test]
    async fn buffer_while_paused_does_not_resume_the_group() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        h.tx.send(GroupMsg::PauseShared { sender: m1 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // m2 reloads for a track change while the group is paused.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 1_000,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        h.tx.send(GroupMsg::BufferingEnd { member_id: m2 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        let mut saw_play = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                saw_play = true;
            }
        }
        assert!(
            !saw_play,
            "a track-change reload while paused must not resume the group"
        );
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "group must stay paused"
        );
    }

    /// B55 — the SOLE buffering member disconnecting (socket drop / Leave) must
    /// lift the V19 freeze immediately, not strand the rest of the group frozen
    /// forever waiting on a BufferingEnd that will never come.
    #[tokio::test]
    async fn buffering_freeze_lifts_when_sole_buffering_member_leaves() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // m2 stalls → group freezes.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let snap = snapshot_of(&h).await;
        assert_eq!(snap.play_state, GroupPlayState::Paused, "freeze engaged");

        // m2 (the only buffering member) leaves WITHOUT a BufferingEnd. The
        // remaining member must be resumed, not left frozen.
        h.tx.send(GroupMsg::RemoveMember { member_id: m2 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        let mut m1_play = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                m1_play = true;
            }
        }
        assert!(
            m1_play,
            "sole buffering member leaving must resume the group"
        );
        assert_eq!(snapshot_of(&h).await.play_state, GroupPlayState::Playing);
    }

    /// B137 follow-up, hang 3 of 2026-07-27: a `BufferingStart` on an
    /// already-PAUSED group flags the member without engaging a freeze, so the
    /// supersede does not apply and the Unpause still gates — on a member that
    /// may have no transition to make. That cost 30s (22:12:56 -> 22:13:26).
    /// A gate a human opened by pressing play is bounded far tighter than one
    /// waiting on clients that are genuinely loading.
    #[tokio::test(start_paused = true)]
    async fn a_gate_opened_by_a_play_press_is_bounded_tightly() {
        let (h, sinks, mut _rx1, m1) = fresh().await;
        let (m2, mut _rx2) = add_member(&h, &sinks, "slow").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // Pause, THEN flag m2: no freeze engages, so the Unpause gates.
        h.tx.send(GroupMsg::PauseShared { sender: m1 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        h.tx.send(GroupMsg::Unpause { sender: m1 }).await.unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "precondition: the press must open a gate on the flagged member"
        );

        // m2 never acks. Well short of READY_TIMEOUT_MS, the group must move.
        tokio::time::advance(Duration::from_millis(UNPAUSE_GATE_TIMEOUT_MS + 500)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Playing,
            "a gate the user opened must not hold the room for the full \
             loading-client timeout"
        );
    }

    /// B137 follow-up, hang 2 of 2026-07-27: a press landing on an ALREADY-open
    /// gate was discarded outright, so a viewer pressing play during a Seek
    /// gate's 30s wait changed nothing (22:12:29 press, group moved 22:12:44).
    /// The press must not REPLACE the gate — that resets the anti-wedge and is
    /// the old spam-to-extend bug — but it must still be acted on: the sender
    /// has answered, and the remaining wait is capped.
    #[tokio::test(start_paused = true)]
    async fn a_press_into_an_open_gate_acks_the_sender_and_caps_the_wait() {
        let (h, sinks, mut _rx1, m1) = fresh().await;
        let (_m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        let (_m3, mut _rx3) = add_member(&h, &sinks, "third").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // A seek gates on the followers; nobody acks.
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "precondition: a Seek gate must be open"
        );

        // 10s in, a viewer presses play. The old code dropped this silently and
        // the group waited out the remaining 20s.
        tokio::time::advance(Duration::from_secs(10)).await;
        h.tx.send(GroupMsg::Unpause { sender: m1 }).await.unwrap();
        let _ = snapshot_of(&h).await;

        // The wait is now capped, not restarted: the group must move within the
        // press grace, well before the Seek gate's own 30s would have expired.
        tokio::time::advance(Duration::from_millis(UNPAUSE_GATE_TIMEOUT_MS + 500)).await;
        tokio::task::yield_now().await;
        assert_ne!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "a press must shorten the remaining wait, not vanish"
        );
    }

    /// The regression the E2E harness caught, and the reason verification is
    /// not a formality: `pharos_syncplay_unpause_ignored_total{gate="queue_change"}`
    /// read 8 against exactly 8 queue-change gates — jellyfin-web sends
    /// `Unpause` AUTOMATICALLY right after `SetNewQueue`, so on a queue change
    /// the press is protocol chatter, not a human watching a spinner.
    ///
    /// Capping there would put a 5s bound on the wait that legitimately runs
    /// longest — a new episode's first segment needs a cold transcode, and
    /// measured real acks reach 18.1s — trading a rare hang for a desync at
    /// EVERY episode boundary.
    #[tokio::test(start_paused = true)]
    async fn the_automatic_press_after_a_queue_change_does_not_cap_the_gate() {
        let (h, sinks, mut _rx1, m1) = fresh().await;
        let (_m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        h.tx.send(GroupMsg::SetNewQueue {
            sender: m1,
            item_ids: vec!["ep2".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "precondition: the queue change must gate"
        );

        // jellyfin-web's automatic Unpause, immediately after the queue change.
        h.tx.send(GroupMsg::Unpause { sender: m1 }).await.unwrap();
        let _ = snapshot_of(&h).await;

        // Well past the press grace but well inside the queue-change bound: a
        // client still loading the new episode must NOT have been abandoned.
        tokio::time::advance(Duration::from_millis(UNPAUSE_GATE_TIMEOUT_MS * 2)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "an automatic post-queue-change press must not shorten the gate — \
             doing so desyncs every episode boundary whose first segment needs \
             a cold transcode"
        );
    }

    /// The other half of the press rule: capping must be one-directional. A
    /// second press, or a press arriving when little time is left, must never
    /// push the deadline back out — that was the spam-play-extends-the-hang
    /// bug the discard was originally protecting against.
    #[tokio::test(start_paused = true)]
    async fn repeated_presses_never_push_the_deadline_back_out() {
        let (h, sinks, mut _rx1, m1) = fresh().await;
        let (_m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // Wait past the chatter threshold so the presses count as human, then
        // press: the first caps the remaining wait to the grace window.
        tokio::time::advance(Duration::from_millis(UNPAUSE_GATE_TIMEOUT_MS)).await;
        h.tx.send(GroupMsg::Unpause { sender: m1 }).await.unwrap();
        let _ = snapshot_of(&h).await;
        // Spam more presses right up to the edge of that window.
        for _ in 0..4 {
            tokio::time::advance(Duration::from_millis(UNPAUSE_GATE_TIMEOUT_MS / 5)).await;
            h.tx.send(GroupMsg::Unpause { sender: m1 }).await.unwrap();
            let _ = snapshot_of(&h).await;
        }
        // Now at first-press + 4/5 of the window. Step just past the FIRST
        // press's cap and no further: if any later press re-armed the window,
        // its deadline is ~4/5 of a window away still and the group is stuck
        // here. Advancing a full window instead would let a re-armed deadline
        // expire too, and the test would pass either way — it did, until this
        // was checked by disarming the guard.
        tokio::time::advance(Duration::from_millis(UNPAUSE_GATE_TIMEOUT_MS / 4)).await;
        tokio::task::yield_now().await;
        assert_ne!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "spamming play must not extend the hang — capping is one-way"
        );
    }

    /// B137 — the 2026-07-28 deadlock. A member reports buffering, the group
    /// freezes, and the freeze PAUSES that member's player: jellyfin-web posts
    /// `Ready` only on a player transition, so a paused player awaiting a
    /// withheld `Play` can never clear its own flag. Pressing play used to open
    /// a gate on exactly that member and hang until the anti-wedge.
    ///
    /// An explicit resume is user intent and supersedes the freeze. V19 is
    /// preserved by re-report, not by holding — asserted below.
    #[tokio::test(start_paused = true)]
    async fn an_explicit_unpause_supersedes_a_buffering_freeze() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut _rx2) = add_member(&h, &sinks, "stalled").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // m2 stalls: the group freezes. m2 will never signal recovery — it has
        // no transition to report, which is the entire defect.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "precondition: the group must be frozen"
        );
        while rx1.try_recv().is_ok() {}

        // A viewer presses play, well inside BUFFERING_MAX_MS so the anti-wedge
        // cannot be what rescues this.
        tokio::time::advance(Duration::from_secs(8)).await;
        h.tx.send(GroupMsg::Unpause { sender: m1 }).await.unwrap();
        let _ = snapshot_of(&h).await;

        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Playing,
            "an explicit unpause must supersede the freeze, not gate on a \
             member that cannot ack"
        );
        let mut played = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                played = true;
            }
        }
        assert!(played, "the group must actually be told to play");

        // V19 is preserved by RE-REPORT: a member genuinely still buffering
        // says so again and freezes the group afresh. Without this the fix
        // would trade a deadlock for a loss of buffer isolation.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "a member genuinely still buffering must be able to re-freeze the \
             group — buffer isolation survives the override"
        );
    }

    /// B137, second half: pressing play must not make the hang LONGER. The
    /// freeze's anti-wedge arm is skipped while a gate is in flight, so opening
    /// a gate used to swap a deadline already counting down for a fresh
    /// full-length one — on 2026-07-28 a press 8s into a freeze pushed recovery
    /// from 19:51:01 out to 19:51:09. A gate may shorten the group's wait,
    /// never lengthen it.
    #[tokio::test(start_paused = true)]
    async fn a_gate_opened_during_a_freeze_inherits_the_armed_deadline() {
        let (h, sinks, mut _rx1, m1) = fresh().await;
        let (m2, mut _rx2) = add_member(&h, &sinks, "stalled").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // 25s into a 30s freeze, a queue change opens a gate. A queue change,
        // not an Unpause or a Seek: both of those now clear the freeze on their
        // way in (supersede / seek reconciliation), so neither leaves an armed
        // deadline to inherit. A SetNewQueue does not, and is the path that
        // still stacks a gate on top of a live freeze.
        tokio::time::advance(Duration::from_secs(25)).await;
        h.tx.send(GroupMsg::SetNewQueue {
            sender: m1,
            item_ids: vec!["ep2".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "precondition: the queue change must open a gate over the freeze"
        );

        // The group must be released within the freeze's REMAINING 5s, not
        // 30s after the seek. Advance past the original deadline only.
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        assert_ne!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "the gate restarted the clock the group was already running \
             against — a press must never extend the hang"
        );
    }

    /// A user pressing play while a gate is open is DROPPED — correctly, since
    /// replacing the gate would reset the anti-wedge deadline and extend the
    /// hang. But dropping it silently is how "I pressed play twice and nothing
    /// happened" became unanswerable on 2026-07-28: the press left no trace at
    /// all, so the record showed a frozen group and no sign anyone had tried.
    #[tokio::test(start_paused = true)]
    async fn an_unpause_dropped_by_an_open_gate_is_recorded() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, sinks, mut _rx1, m1) = fresh().await;
        let (_m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // Open a gate nobody acks, then press play into it.
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "precondition: a gate must be open for the unpause to hit"
        );
        h.tx.send(GroupMsg::Unpause { sender: m1 }).await.unwrap();
        let _ = snapshot_of(&h).await;

        let found = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(ck, _, _, v)| {
                let k = ck.key();
                if k.name() != "pharos_syncplay_unpause_ignored_total" {
                    return None;
                }
                let labels: Vec<String> = k
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                Some((labels, v))
            });

        let (labels, value) = found.expect(
            "an unpause dropped by an open gate must be counted — a user \
             pressing play and nothing happening is otherwise invisible",
        );
        assert!(
            labels.contains(&"gate=seek".to_string()),
            "the drop must name the gate that swallowed it; got {labels:?}"
        );
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one dropped unpause, got {value:?}"
        );
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "the drop must remain a DROP — recording it must not start playback"
        );
    }

    /// The 2026-07-28 group-watch shape: a freeze that ends because a HUMAN
    /// seeked out of it, not because the buffering member recovered. Both end
    /// the freeze, and before `FreezeOutcome` both were equally silent — the
    /// freeze broadcasts a bare `Pause`, so a group frozen on a stalled member
    /// and a group a user paused are the same observation. `superseded` is
    /// what says a viewer had to intervene.
    #[tokio::test(start_paused = true)]
    async fn a_freeze_ended_by_a_manual_seek_is_counted_as_superseded() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, sinks, mut _rx1, m1) = fresh().await;
        let (m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // m2 stalls: the group freezes and m2 never reports recovery — it has
        // no player transition to report, which is the whole defect.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "precondition: the group must actually be frozen"
        );

        // The viewer gives up waiting and seeks — well inside BUFFERING_MAX_MS,
        // so the anti-wedge cannot be what ends this freeze.
        tokio::time::advance(Duration::from_secs(11)).await;
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 900,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        let found = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(ck, _, _, v)| {
                let k = ck.key();
                if k.name() != "pharos_syncplay_buffering_freeze_total" {
                    return None;
                }
                let labels: Vec<String> = k
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                Some((labels, v))
            });

        let (labels, value) = found.expect(
            "a buffering freeze that ends must say HOW it ended — a freeze \
             lifted by manual intervention is otherwise indistinguishable from \
             one the group recovered from on its own",
        );
        assert!(
            labels.contains(&"outcome=superseded".to_string()),
            "a freeze ended by a seek is superseded, not recovered; got {labels:?}"
        );
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one freeze end, got {value:?}"
        );
    }

    /// B55 — a member that buffers FOREVER (never sends BufferingEnd, never
    /// disconnects) must not hold the group frozen past BUFFERING_MAX_MS: the
    /// anti-wedge deadline force-clears the freeze and resumes.
    #[tokio::test(start_paused = true)]
    async fn buffering_freeze_times_out_via_anti_wedge() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}

        // m2 stalls and never recovers.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 1_500,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "freeze engaged"
        );

        // Advance past the anti-wedge deadline; the loop wakes and resumes.
        tokio::time::advance(Duration::from_millis(BUFFERING_MAX_MS + 1_000)).await;
        tokio::task::yield_now().await;
        let _ = snapshot_of(&h).await;
        let mut m1_play = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                m1_play = true;
            }
        }
        assert!(
            m1_play,
            "buffering freeze must time out and resume the group"
        );
        assert_eq!(snapshot_of(&h).await.play_state, GroupPlayState::Playing);

        // The lift was forced by the deadline, so it is an `anti_wedge`, never
        // a `recovered`: live on 2026-08-28 and 2026-09-06 every 30 s freeze
        // was counted as recovered (`held_ms=30001`), hiding the defect.
        let outcomes: Vec<(String, DebugValue)> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, _, _, _)| ck.key().name() == "pharos_syncplay_buffering_freeze_total")
            .map(|(ck, _, _, v)| {
                let outcome = ck
                    .key()
                    .labels()
                    .find(|l| l.key() == "outcome")
                    .map(|l| l.value().to_string())
                    .unwrap_or_default();
                (outcome, v)
            })
            .collect();
        assert!(
            outcomes
                .iter()
                .any(|(o, v)| o == "anti_wedge" && matches!(v, DebugValue::Counter(1))),
            "a deadline-forced lift must count as anti_wedge; got {outcomes:?}"
        );
        assert!(
            !outcomes.iter().any(|(o, _)| o == "recovered"),
            "a deadline-forced lift must not be counted as recovered; got {outcomes:?}"
        );
    }

    /// A member that recovers from its own stall is already PLAYING again by
    /// the time it posts Ready, from the position it stalled at — behind the
    /// frozen room by the stall, the reload and jellyfin-web's 3 s buffering
    /// threshold. Resuming the room at its frozen position immediately left
    /// that member permanently behind: jellyfin-web only seeks a player that
    /// is AHEAD of a Play, and sync correction is off by default. Real
    /// Jellyfin delays everyone else's Unpause by that lag so the recovering
    /// client catches up; do the same.
    #[tokio::test]
    async fn a_recovering_member_behind_the_room_delays_the_resume() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 10_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 9_000,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let (pause_at, frozen) = match recv_matching(&mut rx1, Duration::from_millis(500), |m| {
            matches!(m, ServerMsg::Pause { .. })
        })
        .await
        {
            Some(ServerMsg::Pause {
                by: _,
                at_server_ms,
                position_ms,
            }) => (at_server_ms, position_ms),
            other => panic!("expected the freeze Pause, got {other:?}"),
        };

        // m2 recovers, playing again from 2 s behind the frozen position.
        h.tx.send(GroupMsg::MemberReady {
            member_id: m2,
            position_ms: frozen - 2_000,
            playlist_item_id: None,
            is_playing: true,
        })
        .await
        .unwrap();
        let (play_at, play_pos) = match recv_matching(&mut rx1, Duration::from_millis(500), |m| {
            matches!(m, ServerMsg::Play { .. })
        })
        .await
        {
            Some(ServerMsg::Play {
                by: _,
                at_server_ms,
                position_ms,
            }) => (at_server_ms, position_ms),
            other => panic!("expected the resume Play, got {other:?}"),
        };
        assert!(
            (frozen.saturating_sub(50)..=frozen + 50).contains(&play_pos),
            "the room resumes at its frozen position {frozen}, got {play_pos}"
        );
        // The freeze Pause was itself scheduled MIN_LEAD_MS after the freeze
        // instant, so a resume issued ~immediately and pushed 2 s out lands
        // ~1.8 s after the Pause's When. Without the catch-up it lands at the
        // plain lead: ~0 ms after it.
        let delay = play_at.saturating_sub(pause_at) + MIN_LEAD_MS;
        assert!(
            (1_900..=2_600).contains(&delay),
            "the resume must be scheduled ~2 s out so the recovering member (2 s behind, \
             already playing) reaches the frozen position as the room unpauses; got {delay} ms"
        );
    }

    /// B57 — a duplicate AddMember for a member already in the roster (New/Join
    /// retry or churn) must be idempotent: preserve the member's buffering flag
    /// and fire NO second "user joined" toast to the others.
    #[tokio::test]
    async fn duplicate_add_member_is_idempotent() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        // m2 is buffering → group frozen, buffering_member_count == 1.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}

        // Re-add m2 (a duplicate join).
        let (reply_tx, reply_rx) = oneshot::channel();
        h.tx.send(GroupMsg::AddMember {
            user: None,
            member_id: m2,
            name: "second".into(),
            reply: reply_tx,
        })
        .await
        .unwrap();
        let _ = reply_rx.await;
        let snap = snapshot_of(&h).await;
        assert_eq!(snap.member_count, 2, "no phantom third member");
        assert_eq!(
            snap.buffering_member_count, 1,
            "re-add must NOT reset the buffering flag"
        );
        assert_eq!(snap.buffering_members, [m2], "and the snapshot names it");
        let mut dup_join = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::MemberJoined { .. }) {
                dup_join = true;
            }
        }
        assert!(!dup_join, "duplicate re-add must not toast a second join");
    }

    /// B57 — SetNewQueue with an empty queue is ignored (never leaves the group
    /// reporting Playing with no current item).
    #[tokio::test]
    async fn empty_set_new_queue_is_ignored() {
        let (h, _sinks, _rx, _m1) = fresh().await;
        h.tx.send(GroupMsg::SetNewQueue {
            sender: _m1,
            item_ids: vec![],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        let snap = snapshot_of(&h).await;
        assert_eq!(
            snap.play_state,
            GroupPlayState::Idle,
            "empty queue must not start playback"
        );
    }

    /// Root Cause A: a queue change (NextItem here) on a PLAYING group must
    /// settle `playback` at the new item's start BEFORE opening the readiness
    /// gate. Otherwise the stale `Playing{old_pos}` persists through the gate,
    /// so (1) the new item's buffering freezes the group with a Pause at the OLD
    /// growing position, and (2) a mid-transition joiner is told to play the new
    /// item from the old position while everyone else waits at 0.
    #[tokio::test]
    async fn next_item_settles_new_start_before_gate() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;

        // A 2-item queue, brought to Playing at a non-zero position.
        h.tx.send(GroupMsg::SetNewQueue {
            sender: m1,
            item_ids: vec!["ep1".into(), "ep2".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 30_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        for mid in [m1, m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 30_000,
                playlist_item_id: None,
                is_playing: false,
            })
            .await
            .unwrap();
        }
        let _ = snapshot_of(&h).await;
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Playing,
            "group should be playing ep1"
        );
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // Advance to the next episode (None pli => not stale => advances).
        h.tx.send(GroupMsg::NextItem {
            sender: m1,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // A follower buffers the NEW item. The group must NOT freeze-Pause: the
        // playback is settled Paused at the new start, so the V19 freeze guard
        // (which only fires on a Playing group) is false.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        let mut saw_pause = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Pause { .. }) {
                saw_pause = true;
            }
        }
        assert!(
            !saw_pause,
            "a next-item transition must not broadcast a stale-position Pause"
        );

        // A member joining mid-transition must catch up to the NEW item's start
        // (position 0, not playing), not the old episode's growing position.
        let (_m3, mut rx3) = add_member(&h, &sinks, "joiner").await;
        let _ = snapshot_of(&h).await;
        let mut checked = false;
        while let Ok(msg) = rx3.try_recv() {
            if let ServerMsg::PlayQueue {
                start_position_ms,
                is_playing,
                playing_index,
                ..
            } = msg
            {
                assert_eq!(playing_index, 1, "joiner must be on the new item");
                assert_eq!(
                    start_position_ms, 0,
                    "joiner must catch up at the new item's start, not the old position"
                );
                assert!(
                    !is_playing,
                    "joiner must not be told to play while the transition gate is open"
                );
                checked = true;
            }
        }
        assert!(checked, "joiner must receive a PlayQueue catch-up");
    }

    /// B57 — a member the group is WAITING on (Unpause opened a gate on the
    /// buffering member) that recovers via BufferingEnd (not Ready) must resolve
    /// the gate promptly, not hang until the 30s anti-wedge.
    #[tokio::test]
    async fn buffering_end_resolves_an_open_unpause_gate() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        // Pause first: a BufferingStart on a PAUSED group flags the member
        // without engaging a V19 freeze (there is no playing party to
        // isolate), which is the path on which an Unpause still gates. Since
        // B137 an unpause into an ACTIVE freeze supersedes it outright, so
        // that route no longer opens a gate to resolve — see
        // `an_explicit_unpause_supersedes_a_buffering_freeze`.
        h.tx.send(GroupMsg::PauseShared { sender: m1 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        // Leader presses play while m2 still buffers → gate opens on m2.
        h.tx.send(GroupMsg::Unpause { sender: m1 }).await.unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "Unpause on a buffering member opens a gate"
        );
        while rx1.try_recv().is_ok() {}

        // m2 recovers via BufferingEnd (ws-native signal) → gate must resolve.
        h.tx.send(GroupMsg::BufferingEnd { member_id: m2 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        let mut m1_play = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                m1_play = true;
            }
        }
        assert!(m1_play, "BufferingEnd must resolve the gate and resume");
        assert_eq!(snapshot_of(&h).await.play_state, GroupPlayState::Playing);
    }

    /// Buffy join-wedge (2026-07-22): a seek-storm left the LEADER carrying a
    /// stale `buffering` flag (a `BufferingStart` whose `BufferingEnd` was lost
    /// while paused). When the leader then pressed play, the `Unpause` gate
    /// computed its pending set from that stale flag and opened a gate on the
    /// leader ITSELF. jellyfin-web emits `Ready` only on a player transition,
    /// and the member that issued the Unpause undergoes none (it is idle-paused
    /// waiting for the very `Play` the gate is withholding), so the gate
    /// self-deadlocked until the 30s anti-wedge — the user had to seek to
    /// escape. The Unpause author asserts readiness by issuing the command; it
    /// must never be in its own gate.
    #[tokio::test]
    async fn unpause_does_not_gate_on_its_own_sender_with_a_stale_buffering_flag() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (_m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        // Group playing, then paused (the leader paused to wait for the joiner).
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 2_694,
        })
        .await
        .unwrap();
        h.tx.send(GroupMsg::PauseShared { sender: m1 })
            .await
            .unwrap();
        // The leader's player buffers while paused (post-seek re-buffer) but its
        // BufferingEnd is lost — a stale `buffering=true` on the leader. Paused,
        // so this opens no freeze; it only sets the flag.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m1,
            position_ms: 2_694,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}

        // The leader presses play. The gate must not wait on the leader itself.
        h.tx.send(GroupMsg::Unpause { sender: m1 }).await.unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Playing,
            "Unpause must not open a gate on its own sender's stale buffering flag"
        );
        let mut m1_play = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                m1_play = true;
            }
        }
        assert!(m1_play, "the leader that pressed play must receive Play");
    }

    /// The signal that a group HUNG, as opposed to waiting and then proceeding
    /// normally. Both end in `resolve_waiting`, and before `GateOutcome` they
    /// were indistinguishable — a group rescued by the 30s anti-wedge looked
    /// exactly like one whose members all acked promptly. That is why the
    /// 2026-07-28 wedge had to be found by reading raw log lines: no query
    /// could count it. `outcome="anti_wedge"` is the alarm.
    #[tokio::test(start_paused = true)]
    async fn a_gate_that_times_out_is_counted_as_anti_wedge() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        // Thread-local: the actor task shares this thread under the
        // current-thread runtime, so its emissions land in this snapshot.
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, sinks, mut _rx1, m1) = fresh().await;
        let (_m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // Open a gate and let NOBODY ack it.
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "precondition: the gate must actually be open"
        );

        tokio::time::advance(Duration::from_millis(READY_TIMEOUT_MS + 1_000)).await;
        tokio::task::yield_now().await;
        let _ = snapshot_of(&h).await;

        let found = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(ck, _, _, v)| {
                let k = ck.key();
                if k.name() != "pharos_syncplay_gate_total" {
                    return None;
                }
                let labels: Vec<String> = k
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                if labels.iter().any(|l| l == "outcome=anti_wedge") {
                    Some((labels, v))
                } else {
                    None
                }
            });

        let (labels, value) = found.expect(
            "a gate resolved by the anti-wedge timeout must emit \
             pharos_syncplay_gate_total{outcome=\"anti_wedge\"} — it is the only \
             signal that the group hung rather than waited",
        );
        assert!(
            labels.contains(&"reason=seek".to_string()),
            "the outcome must name WHICH gate hung; got {labels:?}"
        );
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one timed-out gate, got {value:?}"
        );
    }

    /// B58 — scrubbing the timeline while playing sends a burst of Seeks. Each
    /// Seek sets playback=Paused, so a second Seek arriving before the first's
    /// gate resolves must NOT recompute resume=false and leave the group stuck
    /// Paused after the seek. The group was playing; it must resume playing.
    #[tokio::test(start_paused = true)]
    async fn seek_burst_while_playing_stays_playing() {
        let (h, sinks, mut _rx1, m1) = fresh().await;
        let (_m2, mut _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // First seek opens a gate (resume intent = playing).
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        // Second seek arrives before the gate resolves — the burst.
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 8_000,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "still gated on the follower"
        );

        // Gate resolves via the anti-wedge timeout; the group must land Playing.
        tokio::time::advance(Duration::from_millis(READY_TIMEOUT_MS + 1_000)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Playing,
            "a seek burst while playing must resume playing, not stick paused"
        );
    }

    /// B27 guard-rail: a VOLUNTARY pause (someone pressed pause) must NOT be
    /// overridden by a stray Ready — auto-resume applies only to the
    /// buffering-caused freeze.
    #[tokio::test]
    async fn voluntary_pause_is_not_auto_resumed_by_ready() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 1_000,
        })
        .await
        .unwrap();
        // Someone pauses on purpose.
        h.tx.send(GroupMsg::PauseShared { sender: m1 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // A late Ready trickles in (e.g. a slow player finishing its load).
        h.tx.send(GroupMsg::MemberReady {
            member_id: m2,
            position_ms: 1_000,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while let Ok(msg) = rx1.try_recv() {
            assert!(
                !matches!(msg, ServerMsg::Play { .. }),
                "a voluntary pause must stay paused"
            );
        }
        let snap = snapshot_of(&h).await;
        assert_eq!(snap.play_state, GroupPlayState::Paused);
    }

    /// Receive until `f` matches or `budget` elapses. Returns the match.
    async fn recv_matching(
        rx: &mut mpsc::Receiver<ServerMsg>,
        budget: Duration,
        f: impl Fn(&ServerMsg) -> bool,
    ) -> Option<ServerMsg> {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(m)) if f(&m) => return Some(m),
                Ok(Some(_)) => continue,
                _ => return None,
            }
        }
    }

    #[tokio::test]
    async fn unpause_with_nobody_buffering_starts_immediately() {
        // jellyfin-web only posts /SyncPlay/Ready on a player transition, so a
        // paused idle player never ACKs a withheld Unpause. Gating here
        // deadlocked until the 30s anti-wedge — a guaranteed hang on every
        // resume. Unpause must broadcast Play immediately.
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (_m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 10_000,
        })
        .await
        .unwrap();
        h.tx.send(GroupMsg::PauseShared { sender: leader })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        h.tx.send(GroupMsg::Unpause { sender: leader })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;

        // Both members get the Play right away — and NO Waiting state first.
        for rx in [&mut leader_rx, &mut m2_rx] {
            let mut saw_play = false;
            while let Ok(m) = rx.try_recv() {
                match m {
                    ServerMsg::Play { position_ms, .. } => {
                        assert!(position_ms >= 10_000);
                        saw_play = true;
                    }
                    ServerMsg::StateUpdate { state, .. } => assert_ne!(
                        state,
                        GroupPlayState::Waiting,
                        "unpause of a non-buffering group must not enter Waiting"
                    ),
                    _ => {}
                }
            }
            assert!(saw_play, "unpause must broadcast Play immediately");
        }
    }

    #[tokio::test]
    async fn seed_queue_hydrates_a_late_joiner() {
        // Regression (live incident): a leader who was ALREADY playing when the
        // group formed never re-sends its queue (jellyfin-web's `playbackstart`
        // fired before SyncPlay was enabled), so the group stays queue-less and
        // a member joining mid-playback gets `GroupJoined` but no media —
        // `send_catch_up` no-ops on an empty queue, stranding the joiner with a
        // blank player. Seeding the queue from the creator's now-playing
        // (`SeedQueue`) must make a subsequent join hydrate properly.
        let (h, sinks, mut leader_rx, _leader) = fresh().await;
        // What `/SyncPlay/New` sends right after AddMember (leader playing @ 90s).
        h.tx.send(GroupMsg::SeedQueue {
            item_id: "ep1".into(),
            runtime_ms: None,
            position_ms: 90_000,
            is_paused: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        // The seed must NOT disturb the already-playing creator: sending it a
        // PlayQueue would reload its player mid-episode.
        while let Ok(m) = leader_rx.try_recv() {
            assert!(
                !matches!(m, ServerMsg::PlayQueue { .. }),
                "seeding must not reload the already-playing creator's player"
            );
        }
        // A late joiner now gets a real catch-up instead of nothing.
        let (_m2, mut m2_rx) = add_member(&h, &sinks, "lace").await;
        let pq = recv_matching(&mut m2_rx, Duration::from_secs(1), |m| {
            matches!(m, ServerMsg::PlayQueue { .. })
        })
        .await
        .expect("late joiner must receive a PlayQueue catch-up");
        match pq {
            ServerMsg::PlayQueue {
                items,
                is_playing,
                start_position_ms,
                ..
            } => {
                assert_eq!(items.len(), 1, "seeded single-item queue");
                assert_eq!(items[0].item_id, "ep1");
                assert!(is_playing, "seeded-playing group catches up as playing");
                assert!(
                    start_position_ms >= 90_000,
                    "catch-up resumes at (or past) the seeded position"
                );
            }
            other => panic!("expected PlayQueue, got {other:?}"),
        }
        // …and a Play command so the joiner actually starts.
        let play = recv_matching(&mut m2_rx, Duration::from_secs(1), |m| {
            matches!(m, ServerMsg::Play { .. })
        })
        .await;
        assert!(play.is_some(), "joiner must also get a Play to start");
    }

    #[tokio::test]
    async fn seed_queue_ignored_when_queue_already_set() {
        // A real SetNewQueue that already landed always wins — a seed racing the
        // leader's own queue push must never clobber it.
        let (h, _sinks, _leader_rx, leader) = fresh().await;
        h.tx.send(GroupMsg::SetNewQueue {
            sender: leader,
            item_ids: vec!["real1".into(), "real2".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 1,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        h.tx.send(GroupMsg::SeedQueue {
            item_id: "seed".into(),
            runtime_ms: None,
            position_ms: 5_000,
            is_paused: false,
        })
        .await
        .unwrap();
        let snap = snapshot_of(&h).await;
        assert_eq!(
            snap.current_item_id.as_deref(),
            Some("real2"),
            "seed must not clobber an already-set queue"
        );
    }

    #[tokio::test]
    async fn unpause_gates_only_on_buffering_members() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "slow").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        // Pause, THEN let m2 buffer: on a paused group the flag is set without
        // a V19 freeze, so the Unpause below still gates rather than
        // superseding (B137). What is under test here is who the gate contains,
        // which is unchanged: the sender is never in its own gate.
        h.tx.send(GroupMsg::PauseShared { sender: leader })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        // Unpause while m2 is still buffering → gate on m2 ONLY.
        h.tx.send(GroupMsg::Unpause { sender: leader })
            .await
            .unwrap();
        let waiting = recv_matching(&mut leader_rx, Duration::from_millis(500), |m| {
            matches!(
                m,
                ServerMsg::StateUpdate {
                    state: GroupPlayState::Waiting,
                    ..
                }
            )
        })
        .await;
        assert!(waiting.is_some(), "unpause with a buffering member gates");

        // The leader never posts Ready (its player is idle-paused, no
        // transition) — only m2's Ready must resolve the gate.
        h.tx.send(GroupMsg::MemberReady {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();
        let play = recv_matching(&mut leader_rx, Duration::from_millis(500), |m| {
            matches!(m, ServerMsg::Play { .. })
        })
        .await;
        assert!(
            play.is_some(),
            "the buffering member's Ready alone must resolve the gate"
        );
    }

    /// H: leader election must skip a dead-socket GHOST (a member silent past
    /// MEMBER_TTL_MS but not yet T83-pruned) even when it has the lowest id —
    /// otherwise every leader-gated command errors NotLeader for the live
    /// members until the ghost is pruned. Unit-tested on `elect_leader` directly
    /// so the T83 prune (which would empty the group under a time-advance) can't
    /// interfere.
    #[tokio::test(start_paused = true)]
    async fn leader_election_skips_a_lower_id_ghost() {
        let stale = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_millis(MEMBER_TTL_MS + 1_000)).await;
        let fresh = tokio::time::Instant::now();

        let mut state = GroupState::new(
            GroupId::new(),
            0,
            Arc::new(LocalDelivery::new(MemberSinks::new())),
            None,
        );
        // ghost has the LOWER id but a stale last_seen; live is higher-id, fresh.
        let ghost =
            MemberId(uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap());
        let live = MemberId(uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap());
        let mk = |last_seen| MemberRec {
            own_tracks: false,
            user: None,
            socket_gone_since: None,
            name: "m".into(),
            offset: ClockOffset::default(),
            buffering: false,
            ignore_wait: false,
            kind: MemberKind::Player,
            cast: None,
            connected: true,
            last_seen,
        };
        state.members.insert(ghost, mk(stale));
        state.members.insert(live, mk(fresh));

        state.elect_leader();
        assert_eq!(
            state.leader,
            Some(live),
            "a live member must win over a lower-id ghost"
        );

        // With NO live member, fall back to the lowest id so the group is never
        // leaderless.
        state.members.get_mut(&live).unwrap().last_seen = stale;
        state.elect_leader();
        assert_eq!(
            state.leader,
            Some(ghost),
            "with no live member, fall back to the lowest id"
        );
    }

    /// C: playback is anchored at the SCHEDULED start instant, not `now`, so
    /// the server's position model matches what clients actually play. A pause
    /// during the pre-roll (sub-`lead`) window must report the START position,
    /// not one advanced by `lead` (which, pre-fix, made every pause jump clients
    /// forward and compounded over repeated pauses).
    #[tokio::test]
    async fn play_position_does_not_run_ahead_of_clients_by_lead() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (_m2, _rx2) = add_member(&h, &sinks, "second").await;
        // No clock observations → lead == MIN_LEAD (200ms).
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 10_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}

        // Well within the ~200ms pre-roll: playback hasn't started for clients.
        tokio::time::sleep(Duration::from_millis(80)).await;
        h.tx.send(GroupMsg::PauseShared { sender: m1 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        let mut pause_pos = None;
        while let Ok(msg) = rx1.try_recv() {
            if let ServerMsg::Pause { position_ms, .. } = msg {
                pause_pos = Some(position_ms);
            }
        }
        let pos = pause_pos.expect("pause must broadcast a position");
        // Issued 80 ms into a 200 ms pre-roll, scheduled 200 ms later: clients
        // have played ~80 ms by the Pause's When. The bug this guards reported
        // ~10280 (anchored at issue time, so the model ran a full lead ahead).
        assert!(
            (10_000..10_150).contains(&pos),
            "pre-roll pause must report where clients are at its When (~10080), not lead-advanced; got {pos}"
        );
    }

    /// B: a leader Pause must cancel an open readiness gate (e.g. an HTTP
    /// client's in-flight SeekTo/NextItem gate). Otherwise a follower's later
    /// Ready — or the 30s anti-wedge — resolves the stale gate and force-resumes
    /// the group, overriding the leader's pause.
    #[tokio::test]
    async fn leader_pause_cancels_an_open_gate() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (_m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        // Open a gate (a seek in flight).
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 60_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "seek should open a gate"
        );
        // The leader pauses while the gate is open.
        h.tx.send(GroupMsg::LeaderPause { sender: m1 })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // Past the seek's schedule time, the followers ACK the (now-cancelled)
        // seek. The group must STAY paused — no gate remains to resolve.
        tokio::time::sleep(Duration::from_millis(400)).await;
        for mid in [m1, _m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 60_000,
                playlist_item_id: None,
                is_playing: false,
            })
            .await
            .unwrap();
        }
        let _ = snapshot_of(&h).await;
        let mut saw_play = false;
        while let Ok(msg) = rx1.try_recv() {
            if matches!(msg, ServerMsg::Play { .. }) {
                saw_play = true;
            }
        }
        assert!(
            !saw_play,
            "a leader pause must cancel the gate so no later Ready resumes the group"
        );
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Paused,
            "group must remain paused after the leader pause"
        );
    }

    /// V575: a leader Play must cancel an open readiness gate, so a follower's
    /// later Ready cannot resolve the stale gate and re-play its position.
    #[tokio::test]
    async fn leader_play_cancels_an_open_gate() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, _rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 60_000,
        })
        .await
        .unwrap();
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "seek should open a gate"
        );
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}

        tokio::time::sleep(Duration::from_millis(400)).await;
        for mid in [m1, m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 60_000,
                playlist_item_id: None,
                is_playing: false,
            })
            .await
            .unwrap();
        }
        let _ = snapshot_of(&h).await;
        while let Ok(msg) = rx1.try_recv() {
            assert!(
                !matches!(
                    msg,
                    ServerMsg::Play {
                        position_ms: 60_000,
                        ..
                    }
                ),
                "stale seek gate re-played after a leader play: {msg:?}"
            );
        }
        assert_eq!(snapshot_of(&h).await.play_state, GroupPlayState::Playing);
    }

    /// D: a LeaderSeek (native/ws path) must behave like the HTTP SeekTo —
    /// open a readiness gate and resume playing on the followers' Ready — not
    /// broadcast a lone Seek that leaves the group ungated and drifting.
    #[tokio::test]
    async fn leader_seek_opens_a_gate_and_resumes_on_ready() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        h.tx.send(GroupMsg::LeaderSeek {
            sender: m1,
            position_ms: 60_000,
        })
        .await
        .unwrap();
        // Seek broadcast now + a gate opens.
        let seek = recv_matching(&mut m2_rx, Duration::from_millis(500), |m| {
            matches!(
                m,
                ServerMsg::Seek {
                    position_ms: 60_000,
                    ..
                }
            )
        })
        .await;
        assert!(seek.is_some(), "LeaderSeek must broadcast the Seek");
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "LeaderSeek must open a readiness gate (not leave the group ungated)"
        );

        tokio::time::sleep(Duration::from_millis(400)).await;
        for mid in [m1, m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 60_000,
                playlist_item_id: None,
                is_playing: false,
            })
            .await
            .unwrap();
        }
        let play = recv_matching(&mut m2_rx, Duration::from_millis(500), |m| {
            matches!(
                m,
                ServerMsg::Play {
                    position_ms: 60_000,
                    ..
                }
            )
        })
        .await;
        assert!(
            play.is_some(),
            "LeaderSeek gate must resume playing at the target on all-Ready"
        );
    }

    /// E: a stale ack (a pre-seek BufferingEnd here) arriving during a SEEK
    /// gate's lead window — before the seek's scheduled at_server_ms — must NOT
    /// resolve the gate and fire Play early (which cancels clients' pending
    /// seeks and snaps everyone back to the pre-seek position). ack_gate honours
    /// the B38 not_before guard on every ack path, not just MemberReady.
    #[tokio::test]
    async fn premature_ack_does_not_resolve_seek_gate() {
        let (h, sinks, mut rx1, m1) = fresh().await;
        let (m2, mut rx2) = add_member(&h, &sinks, "second").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: m1,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // Seek → opens a gate with not_before = at_server_ms (server_ms + lead).
        h.tx.send(GroupMsg::SeekTo {
            sender: m1,
            position_ms: 60_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}
        while rx2.try_recv().is_ok() {}

        // Stale acks from BOTH holdouts arrive IMMEDIATELY (within the lead
        // window): a pre-seek BufferingEnd and an opt-out. Neither may resolve.
        h.tx.send(GroupMsg::BufferingEnd { member_id: m1 })
            .await
            .unwrap();
        h.tx.send(GroupMsg::BufferingEnd { member_id: m2 })
            .await
            .unwrap();
        let early = recv_matching(&mut rx2, Duration::from_millis(100), |m| {
            matches!(m, ServerMsg::Play { .. })
        })
        .await;
        assert!(
            early.is_none(),
            "a premature ack must not resolve the seek gate"
        );
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "gate must stay open past a premature ack"
        );

        // After the schedule time, real Readys resolve it → Play at the target.
        tokio::time::sleep(Duration::from_millis(400)).await;
        for mid in [m1, m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 60_000,
                playlist_item_id: None,
                is_playing: false,
            })
            .await
            .unwrap();
        }
        let play = recv_matching(&mut rx2, Duration::from_millis(500), |m| {
            matches!(
                m,
                ServerMsg::Play {
                    position_ms: 60_000,
                    ..
                }
            )
        })
        .await;
        assert!(
            play.is_some(),
            "post-schedule Readys must resolve the gate at the seek target"
        );
    }

    #[tokio::test]
    async fn seek_broadcasts_seek_at_gate_entry_then_play_on_ready() {
        // The Seek command must be DELIVERED when the gate opens — clients
        // ACK it with Ready after re-buffering (scheduleSeek's 'ready'
        // handler). Withholding it deadlocked the gate.
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        h.tx.send(GroupMsg::SeekTo {
            sender: leader,
            position_ms: 60_000,
        })
        .await
        .unwrap();
        // Both members receive the Seek immediately (gate still open).
        for rx in [&mut leader_rx, &mut m2_rx] {
            let seek = recv_matching(rx, Duration::from_millis(500), |m| {
                matches!(
                    m,
                    ServerMsg::Seek {
                        position_ms: 60_000,
                        ..
                    }
                )
            })
            .await;
            assert!(seek.is_some(), "Seek must be broadcast at gate entry");
        }
        // B38 — Readys before the Seek's scheduled at_server_ms are treated
        // as spurious transitions; wait past MIN_LEAD like a real client.
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Both ACK → the gate resolves to Play (seek-while-playing resumes).
        for mid in [leader, m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 60_000,
                playlist_item_id: None,
                is_playing: false,
            })
            .await
            .unwrap();
        }
        let play = recv_matching(&mut m2_rx, Duration::from_millis(500), |m| {
            matches!(
                m,
                ServerMsg::Play {
                    position_ms: 60_000,
                    ..
                }
            )
        })
        .await;
        assert!(play.is_some(), "all-Ready must resume playback at the seek");
    }

    /// Root Cause B: a SEEK issued while the group is frozen for a member's
    /// buffer must resume PLAYING after the re-buffer, not silently settle
    /// Paused. The freeze forced `playback = Paused`, so the pre-fix resume
    /// computation read `false` and the group stayed paused after the seek —
    /// the "seek left us paused, had to press play" recovery step. Clearing the
    /// freeze up front (which also nulls `buffering_since`, killing the ~30s
    /// phantom-resume timer) and carrying the captured play intent fixes both.
    #[tokio::test]
    async fn seek_during_buffer_freeze_resumes_playing() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // m2 buffers → group freezes (Paused, resume intent = play).
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 5_000,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        // A seek arrives DURING the freeze.
        h.tx.send(GroupMsg::SeekTo {
            sender: leader,
            position_ms: 60_000,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        // B38 — Readys must land after the Seek's scheduled at_server_ms.
        tokio::time::sleep(Duration::from_millis(300)).await;
        for mid in [leader, m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 60_000,
                playlist_item_id: None,
                is_playing: false,
            })
            .await
            .unwrap();
        }
        // The gate must resolve to PLAY (not settle Paused) — proves the seek
        // carried the freeze's play intent.
        let play = recv_matching(&mut m2_rx, Duration::from_millis(500), |m| {
            matches!(
                m,
                ServerMsg::Play {
                    position_ms: 60_000,
                    ..
                }
            )
        })
        .await;
        assert!(
            play.is_some(),
            "a seek during a buffer freeze must resume playing at the target"
        );
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Playing,
            "group must be Playing after the seek+ready, not stuck Paused"
        );
    }

    #[tokio::test]
    async fn ignore_wait_member_is_excluded_and_releases_open_gates() {
        // A member that halted its playback (SetIgnoreWait true) must not
        // hold any gate: excluded from new pending sets, and removed from an
        // open gate (resolving it if it was the last holdout).
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "halted").await;
        h.tx.send(GroupMsg::SetNewQueue {
            sender: leader,
            item_ids: vec!["ep1".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        // Leader ACKs; the gate still waits on m2.
        h.tx.send(GroupMsg::MemberReady {
            member_id: leader,
            position_ms: 0,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();
        // m2 halts → its pending slot is released → gate resolves now.
        h.tx.send(GroupMsg::SetIgnoreWait {
            member_id: m2,
            ignore: true,
        })
        .await
        .unwrap();
        let play = recv_matching(&mut leader_rx, Duration::from_millis(500), |m| {
            matches!(m, ServerMsg::Play { .. })
        })
        .await;
        assert!(
            play.is_some(),
            "a halting member must release the gate it held"
        );

        // And the NEXT gate must not wait on the ignoring member at all.
        h.tx.send(GroupMsg::SeekTo {
            sender: leader,
            position_ms: 30_000,
        })
        .await
        .unwrap();
        // B38 — ACK after the Seek's scheduled time, like a real client.
        tokio::time::sleep(Duration::from_millis(300)).await;
        h.tx.send(GroupMsg::MemberReady {
            member_id: leader,
            position_ms: 30_000,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();
        let play = recv_matching(&mut leader_rx, Duration::from_millis(500), |m| {
            matches!(m, ServerMsg::Play { .. })
        })
        .await;
        assert!(
            play.is_some(),
            "gates must resolve without the ignore-wait member's Ready"
        );
    }

    #[tokio::test]
    async fn pause_broadcast_carries_the_frozen_position() {
        // jellyfin-web's schedulePause seeks to the command's PositionTicks —
        // a Pause without the frozen position seeks the client to 0:00 and
        // permanently desyncs it (drift correction is off by default).
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (_m2, _m2_rx) = add_member(&h, &sinks, "gf").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 10_000,
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        h.tx.send(GroupMsg::PauseShared { sender: leader })
            .await
            .unwrap();
        let pause = recv_matching(&mut leader_rx, Duration::from_millis(500), |m| {
            matches!(m, ServerMsg::Pause { .. })
        })
        .await;
        match pause {
            Some(ServerMsg::Pause { position_ms, .. }) => assert!(
                (10_000..10_500).contains(&position_ms),
                "Pause must carry the freeze position, got {position_ms}"
            ),
            other => panic!("expected Pause, got {other:?}"),
        }
    }

    /// jellyfin-web executes a Pause AT `When`: it pauses, then seeks to the
    /// command's PositionTicks. So the position a Pause carries must be the
    /// one clients reach at `at_server_ms`, not the one the model held when
    /// the command was issued — freezing at issue time rewound every pause by
    /// the whole lead (200 ms with no RTT samples, up to 2.2 s), and every
    /// late joiner got that rewound frame too. Exact arithmetic: both instants
    /// come from the server clock, so the expected value is deterministic.
    #[tokio::test]
    async fn pause_position_is_where_clients_are_at_the_scheduled_instant() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (_m2, _m2_rx) = add_member(&h, &sinks, "gf").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 10_000,
        })
        .await
        .unwrap();
        let play_at = match recv_matching(&mut leader_rx, Duration::from_millis(500), |m| {
            matches!(m, ServerMsg::Play { .. })
        })
        .await
        {
            Some(ServerMsg::Play { at_server_ms, .. }) => at_server_ms,
            other => panic!("expected Play, got {other:?}"),
        };
        // Past the pre-roll: clients are genuinely playing.
        tokio::time::sleep(Duration::from_millis(300)).await;
        h.tx.send(GroupMsg::PauseShared { sender: leader })
            .await
            .unwrap();
        let (pause_at, pause_pos) =
            match recv_matching(&mut leader_rx, Duration::from_millis(500), |m| {
                matches!(m, ServerMsg::Pause { .. })
            })
            .await
            {
                Some(ServerMsg::Pause {
                    by: _,
                    at_server_ms,
                    position_ms,
                }) => (at_server_ms, position_ms),
                other => panic!("expected Pause, got {other:?}"),
            };
        assert_eq!(
            pause_pos,
            10_000 + (pause_at - play_at),
            "Pause must carry the position clients reach at its own When, \
             not the position {} ms earlier (the lead)",
            MIN_LEAD_MS
        );
    }

    #[tokio::test]
    async fn ready_while_group_paused_sends_nothing() {
        // The late-Ready heal must only fire while the group is Playing. A
        // paused member is already settled; healing it with another Pause
        // would re-trigger its Ready → an endless command loop.
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        h.tx.send(GroupMsg::PauseShared { sender: leader })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        h.tx.send(GroupMsg::MemberReady {
            member_id: m2,
            position_ms: 5_000,
            playlist_item_id: None,
            is_playing: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        assert!(
            m2_rx.try_recv().is_err(),
            "no heal commands while the group is paused"
        );
    }

    /// The mirror of the Playing heal. A member whose Ready says its player
    /// is PLAYING while the group is paused has dropped the group's Pause
    /// (its player was not active when the Pause arrived — the same "no
    /// active player" race the Playing branch heals with a Play). Pull it
    /// back with the group's Pause. No loop: a paused member reports
    /// `is_playing = false`, which the test above pins to silence.
    #[tokio::test]
    async fn ready_reporting_playing_into_a_paused_group_is_paused() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 5_000,
        })
        .await
        .unwrap();
        h.tx.send(GroupMsg::PauseShared { sender: leader })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        h.tx.send(GroupMsg::MemberReady {
            member_id: m2,
            position_ms: 7_000,
            playlist_item_id: None,
            is_playing: true,
        })
        .await
        .unwrap();
        let pause = recv_matching(&mut m2_rx, Duration::from_millis(200), |m| {
            matches!(m, ServerMsg::Pause { .. })
        })
        .await;
        assert!(
            matches!(pause, Some(ServerMsg::Pause { position_ms, .. }) if position_ms < 6_000),
            "a member playing into a paused group must be sent the group's Pause; got {pause:?}"
        );
        assert!(
            leader_rx.try_recv().is_err(),
            "the heal is addressed to the out-of-sync member only"
        );
    }

    /// Pull `last_update_unix_ms` from the next `PlayQueue` on `rx`.
    async fn next_queue_ts(rx: &mut mpsc::Receiver<ServerMsg>) -> u64 {
        loop {
            match rx.recv().await.expect("expected a PlayQueue") {
                ServerMsg::PlayQueue {
                    last_update_unix_ms,
                    ..
                } => return last_update_unix_ms,
                _ => continue,
            }
        }
    }

    #[tokio::test]
    async fn catch_up_reuses_stable_queue_last_update() {
        // jellyfin-web drops a PlayQueue whose LastUpdate is `<=` the one it
        // already applied. So a catch-up re-send of the SAME queue must carry
        // the SAME timestamp — otherwise the client re-processes it and restarts
        // playback (the "no active player" loop). A REAL queue change must bump.
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        h.tx.send(GroupMsg::SetNewQueue {
            sender: leader,
            item_ids: vec!["ep1".into(), "ep2".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        let t_queue = next_queue_ts(&mut leader_rx).await;
        assert!(
            t_queue > 0,
            "a real queue change stamps a nonzero timestamp"
        );

        // A reconnecting member's catch-up must reuse that exact timestamp.
        let (gf, mut gf_rx) = add_member(&h, &sinks, "gf").await;
        let _ = snapshot_of(&h).await;
        while gf_rx.try_recv().is_ok() {}
        h.tx.send(GroupMsg::ResyncMember {
            member_id: gf,
            user: None,
        })
        .await
        .unwrap();
        let t_catch_up = next_queue_ts(&mut gf_rx).await;
        assert_eq!(
            t_catch_up, t_queue,
            "catch-up must reuse the queue's timestamp, not stamp a fresh one"
        );

        // A genuine change (advance the cursor) must produce a STRICTLY newer
        // timestamp so the client does apply it.
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let t_next = next_queue_ts(&mut leader_rx).await;
        assert!(
            t_next > t_queue,
            "a real queue change must bump the timestamp ({t_next} > {t_queue})"
        );
    }

    /// B37 — helper: set a 3-entry queue and return each entry's
    /// playlist_item_id (captured from the PlayQueue broadcast).
    async fn seed_queue(
        h: &GroupHandle,
        leader: MemberId,
        rx: &mut mpsc::Receiver<ServerMsg>,
    ) -> Vec<String> {
        h.tx.send(GroupMsg::SetNewQueue {
            sender: leader,
            item_ids: vec!["10".into(), "11".into(), "12".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        let Some(ServerMsg::PlayQueue { items, .. }) =
            recv_matching(rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::PlayQueue { .. })
            })
            .await
        else {
            panic!("no PlayQueue broadcast after SetNewQueue");
        };
        items.into_iter().map(|i| i.playlist_item_id).collect()
    }

    /// B37 — the poisoned-gate bug behind the Show U ep20→21 incident:
    /// jellyfin-web posts Ready on EVERY player transition, including the OLD
    /// episode's teardown right after NextItem. A Ready naming a stale queue
    /// entry must NOT satisfy the new item's readiness gate — the sender gets
    /// a PlayQueue catch-up instead, and Play fires only once every member is
    /// ready FOR THE NEW ENTRY.
    #[tokio::test]
    async fn stale_ready_does_not_resolve_queue_change_gate() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        // Settle the initial load gate (both ready for entry 0).
        for mid in [leader, m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 0,
                playlist_item_id: Some(plis[0].clone()),
                is_playing: false,
            })
            .await
            .unwrap();
        }
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        // Advance to entry 1 — a fresh gate opens on both members.
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        // Leader's old player emits a teardown transition → STALE Ready.
        h.tx.send(GroupMsg::MemberReady {
            member_id: leader,
            position_ms: 0,
            playlist_item_id: Some(plis[0].clone()),
            is_playing: false,
        })
        .await
        .unwrap();
        // m2 is genuinely ready for the NEW entry.
        h.tx.send(GroupMsg::MemberReady {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: Some(plis[1].clone()),
            is_playing: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // Leader got the queue change + a catch-up re-send, but NO Play yet —
        // its stale Ready must still be pending in the gate.
        let mut saw_catch_up = false;
        while let Ok(m) = leader_rx.try_recv() {
            match m {
                ServerMsg::Play { .. } => {
                    panic!("stale Ready must not resolve the gate (B37)")
                }
                ServerMsg::PlayQueue { reason, .. } if reason == "set_current_item" => {
                    saw_catch_up = true;
                }
                _ => {}
            }
        }
        assert!(
            saw_catch_up,
            "a stale Ready must trigger a PlayQueue catch-up to its sender"
        );

        // Leader posts the CORRECT Ready → gate resolves → Play to everyone.
        h.tx.send(GroupMsg::MemberReady {
            member_id: leader,
            position_ms: 0,
            playlist_item_id: Some(plis[1].clone()),
            is_playing: false,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        for rx in [&mut leader_rx, &mut m2_rx] {
            let mut saw_play = false;
            while let Ok(m) = rx.try_recv() {
                if matches!(m, ServerMsg::Play { .. }) {
                    saw_play = true;
                }
            }
            assert!(
                saw_play,
                "gate must resolve once every member is ready for the new entry"
            );
        }
    }

    /// B37 — the catch-up re-send must reuse the queue's LastUpdate, so an
    /// up-to-date client's `LastUpdate <=` guard drops it as a duplicate
    /// while a behind client applies it.
    #[tokio::test]
    async fn stale_ready_catch_up_reuses_queue_timestamp() {
        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        let Some(ServerMsg::PlayQueue {
            last_update_unix_ms: t_change,
            ..
        }) = recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::PlayQueue { .. })
        })
        .await
        else {
            panic!("no queue-change broadcast");
        };
        h.tx.send(GroupMsg::MemberReady {
            member_id: leader,
            position_ms: 0,
            playlist_item_id: Some(plis[0].clone()),
            is_playing: false,
        })
        .await
        .unwrap();
        let Some(ServerMsg::PlayQueue {
            last_update_unix_ms: t_catch_up,
            ..
        }) = recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::PlayQueue { .. })
        })
        .await
        else {
            panic!("no catch-up after stale Ready");
        };
        assert_eq!(
            t_catch_up, t_change,
            "catch-up must not mint a fresh LastUpdate (it would replay on every client)"
        );
    }

    /// B37 — a Buffering report naming a stale entry is the OLD player
    /// stalling mid-teardown; it must not freeze the whole group.
    #[tokio::test]
    async fn stale_buffering_does_not_freeze_group() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        for mid in [leader, m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 0,
                playlist_item_id: Some(plis[0].clone()),
                is_playing: false,
            })
            .await
            .unwrap();
        }
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}

        // m2's OLD player reports buffering for the stale entry.
        h.tx.send(GroupMsg::BufferingStart {
            member_id: m2,
            position_ms: 0,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while let Ok(m) = leader_rx.try_recv() {
            assert!(
                !matches!(m, ServerMsg::Pause { .. }),
                "stale-entry buffering must not pause the group (B37)"
            );
        }
        // The stale reporter gets pulled forward instead.
        let mut saw_catch_up = false;
        while let Ok(m) = m2_rx.try_recv() {
            if matches!(&m, ServerMsg::PlayQueue { reason, .. } if reason == "set_current_item") {
                saw_catch_up = true;
            }
        }
        assert!(
            saw_catch_up,
            "stale buffering must trigger a queue catch-up"
        );
    }

    /// A jump to an entry the queue does not hold was a silent no-op: the
    /// caller got 204 and the server wrote nothing. The ignore must be
    /// counted so "clicked an episode, nothing happened" is a query.
    #[tokio::test]
    async fn set_playlist_item_for_an_unknown_entry_is_counted() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, _sinks, mut rx1, m1) = fresh().await;
        h.tx.send(GroupMsg::SetNewQueue {
            sender: m1,
            item_ids: vec!["1".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while rx1.try_recv().is_ok() {}

        h.tx.send(GroupMsg::SetPlaylistItem {
            sender: m1,
            playlist_item_id: "not-in-this-queue".into(),
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        assert!(
            rx1.try_recv().is_err(),
            "an unknown entry must not broadcast a queue or open a gate"
        );
        let counted = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .any(|(ck, _, _, v)| {
                ck.key().name() == "pharos_syncplay_command_ignored_total"
                    && ck
                        .key()
                        .labels()
                        .any(|l| l.key() == "reason" && l.value() == "unknown_entry")
                    && matches!(v, DebugValue::Counter(1))
            });
        assert!(
            counted,
            "the ignored jump must emit pharos_syncplay_command_ignored_total{{reason=\"unknown_entry\"}}"
        );
    }

    /// B37 — real-Jellyfin NextItem dedupe: the request names the entry the
    /// client believes is playing; a mismatch (double-press, or two members
    /// racing Next) must NOT advance again and skip an episode.
    ///
    /// The final "valid follow-up" is sent past B226's debounce window
    /// (`NEXT_ITEM_DEBOUNCE_MS`): sent immediately, naming the entry the
    /// queue JUST advanced to is indistinguishable from the double-advance
    /// race B226 exists to catch (see `next_item_naming_the_just_advanced_
    /// entry_is_debounced`) — this test is about the STALE-id case alone,
    /// so it steps past that window rather than asserting the ambiguous case.
    #[tokio::test(start_paused = true)]
    async fn next_item_for_stale_entry_is_ignored() {
        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        let Some(ServerMsg::PlayQueue { playing_index, .. }) =
            recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::PlayQueue { .. })
            })
            .await
        else {
            panic!("first NextItem must broadcast the queue change");
        };
        assert_eq!(playing_index, 1);
        // Double-press: still names entry 0 → ignored.
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while let Ok(m) = leader_rx.try_recv() {
            assert!(
                !matches!(m, ServerMsg::PlayQueue { .. }),
                "stale NextItem must not advance the queue again (B37)"
            );
        }
        // A VALID follow-up (naming the now-current entry), well past B226's
        // debounce window, advances normally.
        tokio::time::advance(Duration::from_millis(NEXT_ITEM_DEBOUNCE_MS + 1_000)).await;
        tokio::task::yield_now().await;
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[1].clone()),
        })
        .await
        .unwrap();
        let Some(ServerMsg::PlayQueue { playing_index, .. }) =
            recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::PlayQueue { .. })
            })
            .await
        else {
            panic!("valid NextItem must broadcast");
        };
        assert_eq!(playing_index, 2);
    }

    /// 014 US9 — a member's `setItem` replaces the queue with the item, from
    /// the position asked, for every member.
    #[tokio::test(start_paused = true)]
    async fn move_to_item_replaces_the_queue_with_the_item() {
        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        h.tx.send(GroupMsg::MoveToItem {
            sender: leader,
            from: Some(plis[0].clone()),
            item_id: "20".into(),
            runtime_ms: Some(1_200_000),
            start_position_ms: 4_000,
        })
        .await
        .unwrap();
        let Some(ServerMsg::PlayQueue {
            items,
            playing_index,
            start_position_ms,
            ..
        }) = recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::PlayQueue { .. })
        })
        .await
        else {
            panic!("MoveToItem must broadcast the new queue");
        };
        let ids: Vec<_> = items.iter().map(|i| i.item_id.as_str()).collect();
        assert_eq!(ids, ["20"]);
        assert_eq!((playing_index, start_position_ms), (0, 4_000));
        assert_ne!(items[0].playlist_item_id, plis[0], "a new entry");
    }

    /// 014 US9 — two members' autoplay at an episode's end both move the
    /// group from the same entry; the second finds that entry gone and is
    /// dropped, so the group moves once, not twice.
    #[tokio::test(start_paused = true)]
    async fn move_to_item_from_a_stale_entry_is_ignored() {
        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        let next = |item: &str| GroupMsg::MoveToItem {
            sender: leader,
            from: Some(plis[0].clone()),
            item_id: item.into(),
            runtime_ms: None,
            start_position_ms: 0,
        };
        h.tx.send(next("20")).await.unwrap();
        assert!(
            recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::PlayQueue { .. })
            })
            .await
            .is_some(),
            "the first move broadcasts"
        );
        h.tx.send(next("21")).await.unwrap();
        let snap = snapshot_of(&h).await;
        while let Ok(m) = leader_rx.try_recv() {
            assert!(
                !matches!(m, ServerMsg::PlayQueue { .. }),
                "a move from a stale entry must not move the group again"
            );
        }
        assert_eq!(snap.queue_item_ids, ["20"]);
    }

    /// Every `setItem` outcome's label is distinct and stable.
    #[test]
    fn move_to_item_outcome_labels_are_distinct() {
        const ALL: [MoveToItemOutcome; 4] = [
            MoveToItemOutcome::Moved,
            MoveToItemOutcome::Stale,
            MoveToItemOutcome::NotInGroup,
            MoveToItemOutcome::NoItem,
        ];
        let labels: std::collections::HashSet<&str> = ALL.iter().map(|o| o.label()).collect();
        assert_eq!(labels.len(), ALL.len(), "{labels:?}");
        assert_eq!(MoveToItemOutcome::Moved.label(), "moved");
        assert_eq!(MoveToItemOutcome::Stale.label(), "stale");
    }

    /// B226 (ODD) — every `NextItem` outcome's label is distinct and stable.
    /// `EndOfQueue` was a silent no-op before this: unlisted here, it would
    /// never have been visible that the branch returns without counting
    /// anything.
    #[test]
    fn next_item_outcome_labels_are_distinct() {
        const ALL: [NextItemOutcome; 4] = [
            NextItemOutcome::Advanced,
            NextItemOutcome::Stale,
            NextItemOutcome::EndOfQueue,
            NextItemOutcome::Debounced,
        ];
        assert_eq!(NextItemOutcome::Advanced.label(), "advanced");
        assert_eq!(NextItemOutcome::Stale.label(), "stale");
        assert_eq!(NextItemOutcome::EndOfQueue.label(), "end_of_queue");
        assert_eq!(NextItemOutcome::Debounced.label(), "debounced");
        let labels: std::collections::HashSet<&str> = ALL.iter().map(|o| o.label()).collect();
        assert_eq!(
            labels.len(),
            ALL.len(),
            "next_item outcome labels collide: {labels:?}"
        );
    }

    /// B226 (ODD) — every `NextItem` outcome increments
    /// `pharos_syncplay_next_item_total{outcome}`: a stale double-press, a
    /// genuine advance, and a request at the end of the queue (previously a
    /// silent no-op, indistinguishable from the message never reaching the
    /// actor) must each leave a distinct, countable trace.
    ///
    /// Each genuine advance below is separated by B226's debounce window
    /// (`NEXT_ITEM_DEBOUNCE_MS`) — sent back-to-back, a second advance naming
    /// the entry the queue just moved to is exactly the race B226 debounces
    /// (see `next_item_naming_the_just_advanced_entry_is_debounced`), so this
    /// test steps the clock past it to isolate the three outcomes it is
    /// actually about.
    #[tokio::test(start_paused = true)]
    async fn next_item_outcomes_are_counted() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;

        // Stale: current is plis[0], request names plis[1].
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[1].clone()),
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // Advanced twice: plis[0] -> index 1, then plis[1] -> index 2.
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        tokio::time::advance(Duration::from_millis(NEXT_ITEM_DEBOUNCE_MS + 1_000)).await;
        tokio::task::yield_now().await;
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[1].clone()),
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        // End of queue: already on the last entry (plis[2]).
        tokio::time::advance(Duration::from_millis(NEXT_ITEM_DEBOUNCE_MS + 1_000)).await;
        tokio::task::yield_now().await;
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[2].clone()),
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;

        let counted = |outcome: &str| -> u64 {
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .find_map(|(ck, _, _, v)| {
                    let k = ck.key();
                    if k.name() != "pharos_syncplay_next_item_total" {
                        return None;
                    }
                    if !k
                        .labels()
                        .any(|l| l.key() == "outcome" && l.value() == outcome)
                    {
                        return None;
                    }
                    match v {
                        DebugValue::Counter(n) => Some(n),
                        _ => None,
                    }
                })
                .unwrap_or(0)
        };

        assert_eq!(
            counted("stale"),
            1,
            "the mismatched request must count as stale"
        );
        assert_eq!(
            counted("advanced"),
            2,
            "both genuine advances must be counted"
        );
        assert_eq!(
            counted("end_of_queue"),
            1,
            "a NextItem at the end of the queue must be counted, not silently dropped"
        );
    }

    /// B226 — the jellyfin-web async race: a SECOND `NextItem` that names the
    /// entry the queue JUST advanced to (because the caller's PlayQueue had
    /// already landed by the time it read `getCurrentPlaylistItemId()`) must
    /// not advance again. B37's `pli_is_stale` alone lets this through — sent
    /// equals current — so this is a distinct guard, not a duplicate test.
    #[tokio::test]
    async fn next_item_naming_the_just_advanced_entry_is_debounced() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;

        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        let Some(ServerMsg::PlayQueue { playing_index, .. }) =
            recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::PlayQueue { .. })
            })
            .await
        else {
            panic!("first NextItem must broadcast the queue change");
        };
        assert_eq!(playing_index, 1);

        // The race: a second request arrives naming entry 1 — the one the
        // queue is ALREADY on — well inside the debounce window.
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[1].clone()),
        })
        .await
        .unwrap();
        let snap = snapshot_of(&h).await;
        while let Ok(m) = leader_rx.try_recv() {
            assert!(
                !matches!(m, ServerMsg::PlayQueue { .. }),
                "a debounced NextItem must not advance the queue again (B226)"
            );
        }
        assert_eq!(
            snap.current_item_id.as_deref(),
            Some("11"),
            "the queue must still be on entry 1 (item_id \"11\"), not entry 2"
        );

        let debounced = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(ck, _, _, v)| {
                let k = ck.key();
                if k.name() != "pharos_syncplay_next_item_total" {
                    return None;
                }
                if !k
                    .labels()
                    .any(|l| l.key() == "outcome" && l.value() == "debounced")
                {
                    return None;
                }
                match v {
                    DebugValue::Counter(n) => Some(n),
                    _ => None,
                }
            });
        assert_eq!(
            debounced,
            Some(1),
            "the debounced request must be counted, not merely dropped"
        );
    }

    /// B226 — the same race with NO `PlaylistItemId` at all (a legacy /
    /// ws-native caller, or a client that sends an empty body). `pli_is_stale`
    /// never treats `None` as stale, so without the debounce this also
    /// double-advances.
    #[tokio::test]
    async fn next_item_with_no_pli_is_debounced_when_item_just_started() {
        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;

        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        let Some(ServerMsg::PlayQueue { playing_index, .. }) =
            recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::PlayQueue { .. })
            })
            .await
        else {
            panic!("first NextItem must broadcast the queue change");
        };
        assert_eq!(playing_index, 1);

        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        let snap = snapshot_of(&h).await;
        while let Ok(m) = leader_rx.try_recv() {
            assert!(
                !matches!(m, ServerMsg::PlayQueue { .. }),
                "a debounced None-PLI NextItem must not advance the queue (B226)"
            );
        }
        assert_eq!(snap.current_item_id.as_deref(), Some("11"));
    }

    /// B226 — once the debounce window has passed (or the item has actually
    /// played), a second `NextItem` naming the current entry is a genuine
    /// advance, not a race, and must go through.
    #[tokio::test(start_paused = true)]
    async fn next_item_advances_once_debounce_window_has_elapsed() {
        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;

        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[0].clone()),
        })
        .await
        .unwrap();
        let Some(ServerMsg::PlayQueue { playing_index, .. }) =
            recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::PlayQueue { .. })
            })
            .await
        else {
            panic!("first NextItem must broadcast the queue change");
        };
        assert_eq!(playing_index, 1);

        tokio::time::advance(Duration::from_millis(NEXT_ITEM_DEBOUNCE_MS + 1_000)).await;
        tokio::task::yield_now().await;

        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: Some(plis[1].clone()),
        })
        .await
        .unwrap();
        let Some(ServerMsg::PlayQueue { playing_index, .. }) =
            recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::PlayQueue { .. })
            })
            .await
        else {
            panic!("a NextItem past the debounce window must advance (B226 must not over-fire)");
        };
        assert_eq!(playing_index, 2);
    }

    /// B37 — the `MemberLeft` broadcast must carry the member's display name:
    /// the wire `UserLeft` toast renders it verbatim (a uuid reached users).
    #[tokio::test]
    async fn member_left_carries_display_name() {
        let (h, sinks, mut leader_rx, _leader) = fresh().await;
        let (m2, _m2_rx) = add_member(&h, &sinks, "jana").await;
        h.tx.send(GroupMsg::RemoveMember { member_id: m2 })
            .await
            .unwrap();
        let Some(ServerMsg::MemberLeft { name, .. }) =
            recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::MemberLeft { .. })
            })
            .await
        else {
            panic!("no MemberLeft broadcast");
        };
        assert_eq!(name, "jana");
    }

    /// B38 — one member's pathological RTT must not schedule commands tens of
    /// seconds into the future for the whole group (observed live: a ~40s
    /// frozen seek). The RTT-derived lead is clamped.
    #[tokio::test]
    async fn seek_lead_is_clamped_against_pathological_rtt() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, _m2_rx) = add_member(&h, &sinks, "laggy").await;
        // rtt = (t4-t1) - (t3-t2) = 9_998ms — below the sample-discard bound,
        // far above the lead clamp. Unclamped lead would be ~5.2s.
        h.tx.send(GroupMsg::ObserveClock {
            member_id: m2,
            t1: 0,
            t2: 4_999,
            t3: 4_999,
            t4: 9_998,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        h.tx.send(GroupMsg::SeekTo {
            sender: leader,
            position_ms: 90_000,
        })
        .await
        .unwrap();
        let Some(ServerMsg::Seek { at_server_ms, .. }) =
            recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::Seek { .. })
            })
            .await
        else {
            panic!("no Seek broadcast");
        };
        // server_ms is measured from group creation — the whole test runs in
        // well under a second, so an unclamped lead (>5s) is unambiguous.
        assert!(
            at_server_ms < 3_500,
            "lead must be clamped (MIN_LEAD + 2s cap), got at_server_ms={at_server_ms}"
        );
    }

    /// B38 — the poisoned seek gate: jellyfin-web emits spurious player
    /// transitions (→ Ready posts) immediately after a Seek broadcast, long
    /// before any client runs its SCHEDULED seek at `When`. Those must not
    /// resolve the gate — the resulting early Play cancels the clients'
    /// pending seek callbacks and the whole group resumes from the pre-seek
    /// position.
    #[tokio::test]
    async fn ready_before_seek_schedule_time_does_not_resolve_gate() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        // Give the group a real lead (700ms: MIN_LEAD 200 + rtt 1s / 2). The
        // gate compares against the wall clock, so tokio's paused time cannot
        // skip the wait; a short lead keeps the real sleep small.
        h.tx.send(GroupMsg::ObserveClock {
            member_id: m2,
            t1: 0,
            t2: 500,
            t3: 500,
            t4: 1_000,
        })
        .await
        .unwrap();
        // The group must be PLAYING for the seek gate to resume with Play.
        h.tx.send(GroupMsg::LeaderPlay {
            sender: leader,
            position_ms: 0,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}
        h.tx.send(GroupMsg::SeekTo {
            sender: leader,
            position_ms: 90_000,
        })
        .await
        .unwrap();
        // Spurious instant Readys from BOTH members (well before When).
        for mid in [leader, m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 0,
                playlist_item_id: None,
                is_playing: false,
            })
            .await
            .unwrap();
        }
        let _ = snapshot_of(&h).await;
        while let Ok(m) = leader_rx.try_recv() {
            assert!(
                !matches!(m, ServerMsg::Play { .. }),
                "premature Readys must not resolve a seek gate (B38)"
            );
        }
        while m2_rx.try_recv().is_ok() {}
        // Past When (lead 700ms), the same Readys are legitimate ACKs.
        tokio::time::sleep(Duration::from_millis(800)).await;
        for mid in [leader, m2] {
            h.tx.send(GroupMsg::MemberReady {
                member_id: mid,
                position_ms: 90_000,
                playlist_item_id: None,
                is_playing: false,
            })
            .await
            .unwrap();
        }
        let got = recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::Play { .. })
        })
        .await;
        assert!(
            got.is_some(),
            "post-When Readys must resolve the gate and broadcast Play"
        );
    }

    /// T87 — the snapshot names the currently-playing queue entry so the
    /// HTTP seek handler can prewarm its segments.
    #[tokio::test]
    async fn snapshot_carries_current_item_id() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let _ = &sinks;
        assert_eq!(snapshot_of(&h).await.current_item_id, None);
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        let _ = plis;
        assert_eq!(snapshot_of(&h).await.current_item_id.as_deref(), Some("10"));
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        assert_eq!(snapshot_of(&h).await.current_item_id.as_deref(), Some("11"));
    }
    fn entry(item_id: &str) -> QueueEntry {
        QueueEntry {
            item_id: item_id.into(),
            playlist_item_id: format!("pli-{item_id}"),
            runtime_ms: None,
        }
    }

    fn queue_of(ids: &[&str], playing_index: usize) -> PlayQueue {
        PlayQueue {
            items: ids.iter().map(|i| entry(i)).collect(),
            playing_index,
            ..PlayQueue::default()
        }
    }

    fn item_ids(q: &PlayQueue) -> Vec<&str> {
        q.items.iter().map(|e| e.item_id.as_str()).collect()
    }

    #[test]
    fn enqueue_appends_at_the_tail_and_keeps_the_playing_entry() {
        let mut q = queue_of(&["a", "b", "c"], 1);
        q.enqueue(vec![entry("x"), entry("y")], QueueMode::Queue);
        assert_eq!(item_ids(&q), ["a", "b", "c", "x", "y"]);
        assert_eq!(q.playing_index, 1);
    }

    #[test]
    fn enqueue_next_inserts_right_after_the_playing_entry() {
        let mut q = queue_of(&["a", "b", "c"], 1);
        q.enqueue(vec![entry("x"), entry("y")], QueueMode::QueueNext);
        assert_eq!(item_ids(&q), ["a", "b", "x", "y", "c"]);
        assert_eq!(q.playing_index, 1);

        let mut last = queue_of(&["a", "b"], 1);
        last.enqueue(vec![entry("x")], QueueMode::QueueNext);
        assert_eq!(item_ids(&last), ["a", "b", "x"]);
    }

    /// Collect the next `PlayQueue` on `rx` as (reason, item ids, playlist
    /// item ids, playing index, is_playing, last_update).
    async fn next_play_queue(
        rx: &mut mpsc::Receiver<ServerMsg>,
    ) -> (String, Vec<String>, Vec<String>, usize, bool, u64) {
        let Some(ServerMsg::PlayQueue {
            reason,
            items,
            playing_index,
            is_playing,
            last_update_unix_ms,
            ..
        }) = recv_matching(rx, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::PlayQueue { .. })
        })
        .await
        else {
            panic!("expected a PlayQueue broadcast");
        };
        (
            reason,
            items.iter().map(|i| i.item_id.clone()).collect(),
            items.into_iter().map(|i| i.playlist_item_id).collect(),
            playing_index,
            is_playing,
            last_update_unix_ms,
        )
    }

    #[tokio::test]
    async fn queue_broadcasts_the_extended_queue_to_every_member() {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (_m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        let (_, _, _, _, _, before) = next_play_queue(&mut m2_rx).await;

        h.tx.send(GroupMsg::Queue {
            sender: leader,
            item_ids: vec!["20".into(), "21".into()],
            item_runtimes_ms: Vec::new(),
            mode: QueueMode::Queue,
        })
        .await
        .unwrap();

        for rx in [&mut leader_rx, &mut m2_rx] {
            let (reason, ids, new_plis, playing, _, after) = next_play_queue(rx).await;
            assert_eq!(reason, "queue");
            assert_eq!(ids, ["10", "11", "12", "20", "21"]);
            assert_eq!(
                &new_plis[..3],
                plis.as_slice(),
                "existing entries keep their ids"
            );
            assert_eq!(playing, 0, "playback is not disturbed");
            assert!(
                after > before,
                "LastUpdate must advance so clients apply it"
            );
        }
    }

    #[tokio::test]
    async fn queue_next_inserts_after_the_playing_entry() {
        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        let _ = seed_queue(&h, leader, &mut leader_rx).await;
        h.tx.send(GroupMsg::Queue {
            sender: leader,
            item_ids: vec!["20".into()],
            item_runtimes_ms: Vec::new(),
            mode: QueueMode::QueueNext,
        })
        .await
        .unwrap();
        let (reason, ids, _, playing, _, _) = next_play_queue(&mut leader_rx).await;
        assert_eq!(reason, "queue_next");
        assert_eq!(ids, ["10", "20", "11", "12"]);
        assert_eq!(playing, 0);
    }

    #[tokio::test]
    async fn queue_with_no_items_or_no_queue_is_ignored() {
        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        h.tx.send(GroupMsg::Queue {
            sender: leader,
            item_ids: vec!["20".into()],
            item_runtimes_ms: Vec::new(),
            mode: QueueMode::Queue,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        assert_eq!(snapshot_of(&h).await.current_item_id, None);
        assert!(
            leader_rx.try_recv().is_err(),
            "no queue to extend, no broadcast"
        );

        let _ = seed_queue(&h, leader, &mut leader_rx).await;
        h.tx.send(GroupMsg::Queue {
            sender: leader,
            item_ids: Vec::new(),
            item_runtimes_ms: Vec::new(),
            mode: QueueMode::Queue,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while let Ok(m) = leader_rx.try_recv() {
            assert!(!matches!(m, ServerMsg::PlayQueue { reason, .. } if reason == "queue"));
        }
    }

    #[tokio::test]
    async fn queue_beyond_the_cap_is_ignored_by_the_group() {
        let (h, _sinks, mut leader_rx, leader) = fresh().await;
        let _ = seed_queue(&h, leader, &mut leader_rx).await;
        let fill = |n: usize| GroupMsg::Queue {
            sender: leader,
            item_ids: (0..n).map(|i| i.to_string()).collect(),
            item_runtimes_ms: Vec::new(),
            mode: QueueMode::Queue,
        };
        h.tx.send(fill(MAX_QUEUE_LEN - 3)).await.unwrap();
        let (_, ids, _, _, _, _) = next_play_queue(&mut leader_rx).await;
        assert_eq!(ids.len(), MAX_QUEUE_LEN);
        h.tx.send(fill(1)).await.unwrap();
        assert_eq!(snapshot_of(&h).await.queue_len, MAX_QUEUE_LEN);
    }

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn remove_before_the_playing_entry_keeps_it_playing() {
        let mut q = queue_of(&["a", "b", "c", "d"], 2);
        assert!(!q.remove_entries(&ids(&["pli-a", "pli-d"])));
        assert_eq!(item_ids(&q), ["b", "c"]);
        assert_eq!(q.playing_index, 1);
        assert_eq!(q.items[q.playing_index].item_id, "c");
    }

    #[test]
    fn removing_the_playing_entry_falls_back_to_the_one_before_it() {
        let mut q = queue_of(&["a", "b", "c"], 2);
        assert!(q.remove_entries(&ids(&["pli-c"])));
        assert_eq!(item_ids(&q), ["a", "b"]);
        assert_eq!(q.playing_index, 1, "the entry before the removed one");

        let mut q = queue_of(&["a", "b", "c", "d"], 2);
        assert!(q.remove_entries(&ids(&["pli-b", "pli-c"])));
        assert_eq!(item_ids(&q), ["a", "d"]);
        assert_eq!(q.playing_index, 0, "nearest survivor before both");
    }

    #[test]
    fn removing_the_first_playing_entry_picks_the_next_one() {
        let mut q = queue_of(&["a", "b"], 0);
        assert!(q.remove_entries(&ids(&["pli-a"])));
        assert_eq!(item_ids(&q), ["b"]);
        assert_eq!(q.playing_index, 0);
    }

    #[test]
    fn removing_everything_empties_the_queue() {
        let mut q = queue_of(&["a", "b"], 1);
        assert!(q.remove_entries(&ids(&["pli-a", "pli-b"])));
        assert!(q.items.is_empty());
        assert_eq!(q.playing_index, 0);
    }

    #[test]
    fn remove_matches_ids_however_the_client_spells_them() {
        let mut q = queue_of(&["a", "b"], 0);
        assert!(!q.remove_entries(&ids(&["PLI-B"])));
        assert_eq!(item_ids(&q), ["a"]);
    }

    #[test]
    fn clear_keeps_the_playing_entry_unless_told_otherwise() {
        let mut q = queue_of(&["a", "b", "c"], 1);
        assert!(!q.clear_entries(false));
        assert_eq!(item_ids(&q), ["b"]);
        assert_eq!(q.playing_index, 0);

        let mut q = queue_of(&["a", "b", "c"], 1);
        assert!(q.clear_entries(true));
        assert!(q.items.is_empty());
    }

    #[test]
    fn move_entry_repositions_and_the_playing_entry_follows_its_item() {
        // Playing "b" (index 1); move an entry from before it to after it.
        let mut q = queue_of(&["a", "b", "c", "d"], 1);
        assert!(q.move_entry("pli-a", 3));
        assert_eq!(item_ids(&q), ["b", "c", "d", "a"]);
        assert_eq!(q.items[q.playing_index].item_id, "b");

        // Move the playing entry itself.
        let mut q = queue_of(&["a", "b", "c"], 0);
        assert!(q.move_entry("pli-a", 2));
        assert_eq!(item_ids(&q), ["b", "c", "a"]);
        assert_eq!(q.items[q.playing_index].item_id, "a");

        // From after the playing entry to before it.
        let mut q = queue_of(&["a", "b", "c"], 1);
        assert!(q.move_entry("pli-c", 0));
        assert_eq!(item_ids(&q), ["c", "a", "b"]);
        assert_eq!(q.items[q.playing_index].item_id, "b");
    }

    #[test]
    fn move_entry_clamps_the_index_and_rejects_unknown_ids() {
        let mut q = queue_of(&["a", "b", "c"], 0);
        assert!(q.move_entry("pli-b", 99));
        assert_eq!(item_ids(&q), ["a", "c", "b"]);
        assert!(q.move_entry("pli-b", -5));
        assert_eq!(item_ids(&q), ["b", "a", "c"]);
        assert_eq!(q.items[q.playing_index].item_id, "a");

        assert!(!q.move_entry("pli-zzz", 1));
        assert_eq!(item_ids(&q), ["b", "a", "c"]);
    }

    #[tokio::test]
    async fn moving_an_entry_broadcasts_the_new_order_without_touching_playback() {
        let (h, leader, mut leader_rx, mut m2_rx, plis) = two_member_group_with_queue().await;
        let (_, _, _, _, _, before) = {
            h.tx.send(GroupMsg::Queue {
                sender: leader,
                item_ids: vec!["13".into()],
                item_runtimes_ms: Vec::new(),
                mode: QueueMode::Queue,
            })
            .await
            .unwrap();
            let _ = next_play_queue(&mut m2_rx).await;
            next_play_queue(&mut leader_rx).await
        };
        h.tx.send(GroupMsg::MovePlaylistItem {
            sender: leader,
            playlist_item_id: plis[2].clone(),
            new_index: 0,
        })
        .await
        .unwrap();
        for rx in [&mut leader_rx, &mut m2_rx] {
            let (reason, ids, new_plis, playing, _, after) = next_play_queue(rx).await;
            assert_eq!(reason, "move_item");
            assert_eq!(ids, ["12", "10", "11", "13"]);
            assert_eq!(new_plis[0], plis[2]);
            assert_eq!(playing, 1, "the playing entry (10) follows its item");
            assert!(after > before);
        }
        assert_eq!(snapshot_of(&h).await.current_item_id.as_deref(), Some("10"));
    }

    #[tokio::test]
    async fn moving_an_unknown_entry_is_ignored() {
        let (h, leader, mut leader_rx, _m2_rx, _plis) = two_member_group_with_queue().await;
        h.tx.send(GroupMsg::MovePlaylistItem {
            sender: leader,
            playlist_item_id: "not-in-this-queue".into(),
            new_index: 0,
        })
        .await
        .unwrap();
        let _ = snapshot_of(&h).await;
        while let Ok(m) = leader_rx.try_recv() {
            assert!(
                !matches!(m, ServerMsg::PlayQueue { .. }),
                "an unknown entry must not broadcast a queue"
            );
        }
    }

    async fn two_member_group_with_queue() -> (
        GroupHandle,
        MemberId,
        mpsc::Receiver<ServerMsg>,
        mpsc::Receiver<ServerMsg>,
        Vec<String>,
    ) {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (_m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        let _ = next_play_queue(&mut m2_rx).await;
        (h, leader, leader_rx, m2_rx, plis)
    }

    async fn ready_all(h: &GroupHandle, members: &[MemberId], pli: &str) {
        for mid in members {
            h.tx.send(GroupMsg::MemberReady {
                member_id: *mid,
                position_ms: 0,
                playlist_item_id: Some(pli.to_string()),
                is_playing: false,
            })
            .await
            .unwrap();
        }
    }

    /// Two members and a three-entry queue, both Ready for entry 0 so the
    /// initial gate has resolved and the group is Playing.
    async fn playing_group() -> (
        GroupHandle,
        Vec<MemberId>,
        mpsc::Receiver<ServerMsg>,
        mpsc::Receiver<ServerMsg>,
        Vec<String>,
    ) {
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        let _ = next_play_queue(&mut m2_rx).await;
        ready_all(&h, &[leader, m2], &plis[0]).await;
        for rx in [&mut leader_rx, &mut m2_rx] {
            let play = recv_matching(rx, Duration::from_secs(2), |m| {
                matches!(m, ServerMsg::Play { .. })
            })
            .await;
            assert!(play.is_some(), "the load gate must resolve to Play");
        }
        (h, vec![leader, m2], leader_rx, m2_rx, plis)
    }

    #[tokio::test]
    async fn removing_the_playing_entry_before_anyone_is_ready_still_resumes_playing() {
        // Right after SetNewQueue `playback` is parked Paused behind the gate,
        // but the gate resolves to Playing: the edit must say so.
        let (h, sinks, mut leader_rx, leader) = fresh().await;
        let (m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        let plis = seed_queue(&h, leader, &mut leader_rx).await;
        let _ = next_play_queue(&mut m2_rx).await;
        h.tx.send(GroupMsg::RemoveFromPlaylist {
            sender: leader,
            playlist_item_ids: vec![plis[0].clone()],
            clear_playlist: false,
            clear_playing_item: false,
        })
        .await
        .unwrap();
        for rx in [&mut leader_rx, &mut m2_rx] {
            let (reason, ids, _, playing, is_playing, _) = next_play_queue(rx).await;
            assert_eq!(reason, "remove_items");
            assert_eq!(ids, ["11", "12"]);
            assert_eq!(playing, 0);
            assert!(is_playing, "the gate was heading to Playing");
        }
        // The replacement gate must also resolve to Playing.
        ready_all(&h, &[leader, m2], &plis[1]).await;
        let play = recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::Play { .. })
        })
        .await;
        assert!(play.is_some(), "the replacement gate must resume playing");
    }

    #[tokio::test]
    async fn removing_the_playing_entry_of_a_playing_group_keeps_it_playing() {
        let (h, members, mut leader_rx, mut m2_rx, plis) = playing_group().await;
        h.tx.send(GroupMsg::RemoveFromPlaylist {
            sender: members[0],
            playlist_item_ids: vec![plis[0].clone()],
            clear_playlist: false,
            clear_playing_item: false,
        })
        .await
        .unwrap();
        for rx in [&mut leader_rx, &mut m2_rx] {
            let (_, _, _, _, is_playing, _) = next_play_queue(rx).await;
            assert!(is_playing);
        }
        ready_all(&h, &members, &plis[1]).await;
        let play = recv_matching(&mut leader_rx, Duration::from_secs(2), |m| {
            matches!(m, ServerMsg::Play { .. })
        })
        .await;
        assert!(play.is_some(), "the replacement entry must start playing");
    }

    #[tokio::test]
    async fn removing_the_playing_entry_of_a_paused_group_keeps_it_paused() {
        let (h, members, mut leader_rx, mut m2_rx, plis) = playing_group().await;
        h.tx.send(GroupMsg::PauseShared { sender: members[0] })
            .await
            .unwrap();
        let _ = snapshot_of(&h).await;
        while leader_rx.try_recv().is_ok() {}
        while m2_rx.try_recv().is_ok() {}
        h.tx.send(GroupMsg::RemoveFromPlaylist {
            sender: members[0],
            playlist_item_ids: vec![plis[0].clone()],
            clear_playlist: false,
            clear_playing_item: false,
        })
        .await
        .unwrap();
        let (_, _, _, _, is_playing, _) = next_play_queue(&mut leader_rx).await;
        assert!(!is_playing);
        ready_all(&h, &members, &plis[1]).await;
        let _ = snapshot_of(&h).await;
        while let Ok(m) = leader_rx.try_recv() {
            assert!(
                !matches!(m, ServerMsg::Play { .. }),
                "a paused group must not start playing"
            );
        }
        assert_eq!(snapshot_of(&h).await.play_state, GroupPlayState::Paused);
    }

    #[tokio::test]
    async fn removing_a_queued_entry_broadcasts_the_shorter_queue_to_every_member() {
        let (h, leader, mut leader_rx, mut m2_rx, plis) = two_member_group_with_queue().await;
        h.tx.send(GroupMsg::RemoveFromPlaylist {
            sender: leader,
            playlist_item_ids: vec![plis[2].clone()],
            clear_playlist: false,
            clear_playing_item: false,
        })
        .await
        .unwrap();
        for rx in [&mut leader_rx, &mut m2_rx] {
            let (reason, ids, new_plis, playing, _, _) = next_play_queue(rx).await;
            assert_eq!(reason, "remove_items");
            assert_eq!(ids, ["10", "11"]);
            assert_eq!(new_plis, plis[..2]);
            assert_eq!(playing, 0, "the playing entry was not touched");
        }
    }

    #[tokio::test]
    async fn removing_the_playing_entry_moves_playback_to_a_neighbour() {
        let (h, leader, mut leader_rx, mut m2_rx, plis) = two_member_group_with_queue().await;
        h.tx.send(GroupMsg::NextItem {
            sender: leader,
            playlist_item_id: None,
        })
        .await
        .unwrap();
        for rx in [&mut leader_rx, &mut m2_rx] {
            let _ = next_play_queue(rx).await;
        }
        h.tx.send(GroupMsg::RemoveFromPlaylist {
            sender: leader,
            playlist_item_ids: vec![plis[1].clone()],
            clear_playlist: false,
            clear_playing_item: false,
        })
        .await
        .unwrap();
        for rx in [&mut leader_rx, &mut m2_rx] {
            let (reason, ids, _, playing, is_playing, _) = next_play_queue(rx).await;
            assert_eq!(reason, "remove_items");
            assert_eq!(ids, ["10", "12"]);
            assert_eq!(playing, 0, "falls back to the entry before the removed one");
            assert!(is_playing, "playback continues on the neighbour");
        }
        assert_eq!(
            snapshot_of(&h).await.play_state,
            GroupPlayState::Waiting,
            "the neighbour loads behind a readiness gate"
        );
        assert_eq!(snapshot_of(&h).await.current_item_id.as_deref(), Some("10"));
    }

    #[tokio::test]
    async fn removing_the_last_entry_stops_the_group() {
        let (h, sinks, mut rx, leader) = fresh().await;
        let (_m2, mut m2_rx) = add_member(&h, &sinks, "gf").await;
        h.tx.send(GroupMsg::SetNewQueue {
            sender: leader,
            item_ids: vec!["10".into()],
            item_runtimes_ms: Vec::new(),
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
        let (_, _, plis, _, _, _) = next_play_queue(&mut rx).await;
        let _ = next_play_queue(&mut m2_rx).await;

        h.tx.send(GroupMsg::RemoveFromPlaylist {
            sender: leader,
            playlist_item_ids: plis,
            clear_playlist: false,
            clear_playing_item: false,
        })
        .await
        .unwrap();
        for rx in [&mut rx, &mut m2_rx] {
            let (reason, ids, _, _, is_playing, _) = next_play_queue(rx).await;
            assert_eq!(reason, "remove_items");
            assert!(ids.is_empty());
            assert!(!is_playing);
            let idle = recv_matching(rx, Duration::from_secs(2), |m| {
                matches!(
                    m,
                    ServerMsg::StateUpdate {
                        state: GroupPlayState::Idle,
                        ..
                    }
                )
            })
            .await;
            assert!(idle.is_some(), "an emptied queue must stop the group");
        }
        let snap = snapshot_of(&h).await;
        assert_eq!(snap.current_item_id, None);
        assert_eq!(snap.play_state, GroupPlayState::Idle);
    }

    #[tokio::test]
    async fn clearing_the_playlist_keeps_only_the_playing_entry() {
        let (h, leader, mut leader_rx, mut m2_rx, plis) = two_member_group_with_queue().await;
        h.tx.send(GroupMsg::RemoveFromPlaylist {
            sender: leader,
            playlist_item_ids: Vec::new(),
            clear_playlist: true,
            clear_playing_item: false,
        })
        .await
        .unwrap();
        for rx in [&mut leader_rx, &mut m2_rx] {
            let (reason, ids, new_plis, playing, _, _) = next_play_queue(rx).await;
            assert_eq!(reason, "remove_items");
            assert_eq!(ids, ["10"]);
            assert_eq!(new_plis, plis[..1]);
            assert_eq!(playing, 0);
        }
    }

    /// A cast seat plays for its owner, so it records the owner's user. A seat
    /// with no user reads as an unknown member, and every queue change in its
    /// group is then refused (V201).
    /// Disarm check: with the seat added with no user, the snapshot holds `None`.
    #[tokio::test(start_paused = true)]
    async fn a_cast_seat_records_its_owners_user() {
        let owner = UserId::new();
        let h = GroupHandle::spawn(
            GroupId::new(),
            Arc::new(LocalDelivery::new(MemberSinks::new())),
        );
        let (reply, joined) = oneshot::channel();
        h.tx.send(GroupMsg::AddCastSeat {
            member_id: MemberId::new(),
            name: "owner".into(),
            cast: CastBinding {
                tv: "Living Room".into(),
                owner: owner.0.simple().to_string(),
            },
            reply,
        })
        .await
        .unwrap();
        joined.await.unwrap();
        assert_eq!(snapshot_of(&h).await.member_users, vec![Some(owner)]);
    }

    /// `participant_users` pairs each listed member with its own user, which
    /// `member_users` (map order) cannot.
    /// Disarm check: with `participant_users` built from `member_users`, the
    /// pairs come out swapped on some runs and this fails.
    #[tokio::test(start_paused = true)]
    async fn participant_users_line_up_with_participants() {
        let h = GroupHandle::spawn(
            GroupId::new(),
            Arc::new(LocalDelivery::new(MemberSinks::new())),
        );
        let mut users = std::collections::HashMap::new();
        for name in ["a", "b", "c", "d", "e", "f"] {
            let (user, member) = (UserId::new(), MemberId::new());
            let (reply, joined) = oneshot::channel();
            h.tx.send(GroupMsg::AddMember {
                member_id: member,
                name: name.into(),
                user: Some(user),
                reply,
            })
            .await
            .unwrap();
            joined.await.unwrap();
            users.insert(member, Some(user));
        }
        let snap = snapshot_of(&h).await;
        assert_eq!(snap.participant_ids.len(), 6);
        for (id, user) in snap.participant_ids.iter().zip(&snap.participant_users) {
            assert_eq!(user, &users[id]);
        }
    }

    /// A member records the user behind it: on the snapshot the HTTP layer
    /// reads, in the persisted state, and across the bus. A snapshot or bus
    /// command written before the field existed still decodes, with no user,
    /// and a reconnect fills the user in.
    /// Disarm check: with `ResyncMember` ignoring its user, the restored
    /// member stays unknown.
    #[tokio::test(start_paused = true)]
    async fn a_member_records_its_user_and_old_state_loads_without_one() {
        let user = UserId::new();
        let member = MemberId::new();
        let h = GroupHandle::spawn(
            GroupId::new(),
            Arc::new(LocalDelivery::new(MemberSinks::new())),
        );
        let (reply, joined) = oneshot::channel();
        h.tx.send(GroupMsg::AddMember {
            member_id: member,
            name: "one".into(),
            user: Some(user),
            reply,
        })
        .await
        .unwrap();
        joined.await.unwrap();
        assert_eq!(snapshot_of(&h).await.member_users, vec![Some(user)]);

        let mut old = serde_json::to_value(PersistState {
            members: vec![PersistMember {
                user: Some(user),
                id: member,
                name: "one".into(),
                ignore_wait: false,
                kind: MemberKind::Player,
                cast: None,
            }],
            leader: Some(member),
            group_paused_due_to_buffering: false,
            buffering_resume_playing: false,
            playback: PersistPlayback::Idle,
            queue_items: Vec::new(),
            playing_index: 0,
            repeat_mode: String::new(),
            shuffle_mode: String::new(),
            queue_updated_unix_ms: 1,
            waiting: None,
            group_name: "g".into(),
        })
        .unwrap();
        old["members"][0]
            .as_object_mut()
            .unwrap()
            .remove("user")
            .unwrap();
        let old = old.to_string();
        let summary = snapshot_summary(&old).expect("an old snapshot still loads");
        assert_eq!(summary.member_users, vec![None]);

        let restored = GroupHandle::spawn_persistent(
            GroupId::new(),
            1_000,
            Arc::new(LocalDelivery::new(MemberSinks::new())),
            Arc::new(CapturePersistence::default()),
            Some(&old),
        );
        assert_eq!(snapshot_of(&restored).await.member_users, vec![None]);
        restored
            .tx
            .send(GroupMsg::ResyncMember {
                member_id: member,
                user: Some(user),
            })
            .await
            .unwrap();
        assert_eq!(snapshot_of(&restored).await.member_users, vec![Some(user)]);

        for old_wire in [
            serde_json::json!({ "AddMember": { "member_id": member, "name": "one" } }),
            serde_json::json!({ "Resync": { "member_id": member } }),
        ] {
            let cmd: RemoteCommand = serde_json::from_value(old_wire).unwrap();
            match cmd.into_group_msg() {
                GroupMsg::AddMember { user, .. } | GroupMsg::ResyncMember { user, .. } => {
                    assert_eq!(user, None);
                }
                other => panic!("{other:?}"),
            }
        }
    }
}
