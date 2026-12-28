//! Wire types for the extended `/sync/v1/ws` protocol — see
//! `docs/group-sync-protocol.md` §3. Jellyfin-shaped `/socket` messages
//! land in T16 phase 2 via a translation layer; the actor only ever
//! sees `ClientMsg` / `ServerMsg`.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GroupId(pub Uuid);

impl GroupId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for GroupId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for GroupId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MemberId(pub Uuid);

impl MemberId {
    /// The `by` of a command that only brings one member up to date (a join,
    /// a reconnect, a resync) or freezes the group for a buffering member.
    /// Nobody asked for it, so a client's activity log skips it.
    pub const CATCH_UP: Self = Self(Uuid::nil());

    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for MemberId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for MemberId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemberSummary {
    pub member_id: MemberId,
    pub name: String,
    pub is_leader: bool,
    /// The device a casting user is playing on (the TV's name). Absent for an
    /// ordinary member, so their wire form is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// One of the group's track choices: a stream index of the playing item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackChoice {
    /// The group has made no choice; each member keeps the player's default.
    #[default]
    Unset,
    /// The stream with this index.
    Index(u32),
    /// Subtitles off.
    Off,
}

/// A reaction a member sends the rest of the group (spec 051 FR-907). A small
/// fixed set, so a reaction carries no text a member typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reaction {
    Laugh,
    Love,
    Wow,
    Sad,
    Clap,
}

impl Reaction {
    pub const ALL: [Reaction; 5] = [
        Reaction::Laugh,
        Reaction::Love,
        Reaction::Wow,
        Reaction::Sad,
        Reaction::Clap,
    ];

    /// Stable string for logs and metric labels.
    pub fn label(self) -> &'static str {
        match self {
            Reaction::Laugh => "laugh",
            Reaction::Love => "love",
            Reaction::Wow => "wow",
            Reaction::Sad => "sad",
            Reaction::Clap => "clap",
        }
    }
}

/// The group's audio and subtitle choice and who made it last. Advisory:
/// each following client applies it to its own player (ADR-0055).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupTracks {
    pub audio: TrackChoice,
    pub subtitle: TrackChoice,
    /// `None` before any change, and when a queue change cleared the choice.
    #[serde(default)]
    pub by: Option<MemberId>,
}

/// Coarse group playback state, mirrored to Jellyfin's `GroupStateType`
/// (`Idle`/`Waiting`/`Playing`/`Paused`). Emitted in [`ServerMsg::StateUpdate`]
/// so a client can drive its SyncPlay UI (spinner while `Waiting`, etc.).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupPlayState {
    #[default]
    Idle,
    Waiting,
    Playing,
    Paused,
}

impl GroupPlayState {
    /// The `Idle|Waiting|Playing|Paused` string Jellyfin's `GroupStateType`
    /// serialises as.
    pub fn as_jellyfin_str(self) -> &'static str {
        match self {
            GroupPlayState::Idle => "Idle",
            GroupPlayState::Waiting => "Waiting",
            GroupPlayState::Playing => "Playing",
            GroupPlayState::Paused => "Paused",
        }
    }
}

/// One entry in a group's play queue. `playlist_item_id` is the server-assigned,
/// per-entry stable id the Jellyfin client echoes on every command — a
/// `SendCommand` whose `PlaylistItemId` doesn't match the client's current queue
/// item is silently dropped, so this id must stay consistent between the
/// `PlayQueue` update and the following `SendCommand`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueItemInfo {
    pub item_id: String,
    pub playlist_item_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// V8: `token` is plain `String` at the wire boundary so this type can
    /// derive `Deserialize`. Handler must wrap into `SecretString` *before*
    /// any logging/tracing and immediately drop the original. See
    /// `ws::expect_hello`.
    Hello {
        token: String,
        client: String,
        device_id: String,
        name: String,
    },
    Join {
        group_id: GroupId,
    },
    CreateAndJoin,
    Leave,
    Ping {
        client_ms: u64,
    },
    /// NTP step 2: after receiving the `Pong`, the client reports its
    /// receive timestamp (T4) so the server can compute the real
    /// round-trip time. Without this the server only knows T1/T2/T3 and
    /// RTT collapses to 0 (defeating V3 lead-time enforcement). See
    /// `docs/group-sync-protocol.md` §4.
    ClockReport {
        /// Echo of the `Ping.client_ms` (T1) this report corresponds to.
        client_ms: u64,
        /// Client's receive time of the matching `Pong` (T4).
        client_recv_ms: u64,
    },
    LeaderPlay {
        position_ms: u64,
    },
    LeaderPause,
    LeaderSeek {
        position_ms: u64,
    },
    BufferingStart {
        position_ms: u64,
    },
    BufferingEnd {
        position_ms: u64,
    },
    Heartbeat,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Welcome {
        member_id: MemberId,
        server_ms: u64,
    },
    Joined {
        group_id: GroupId,
        leader: MemberId,
        members: Vec<MemberSummary>,
        /// The name the creator gave the group on `New` (Jellyfin
        /// `GroupInfoDto.GroupName`). Empty from an older peer.
        #[serde(default)]
        group_name: String,
        /// The group's coarse play state at join time (`GroupInfoDto.State`).
        #[serde(default)]
        state: GroupPlayState,
    },
    Pong {
        client_ms_echo: u64,
        server_ms: u64,
    },
    Play {
        at_server_ms: u64,
        position_ms: u64,
        /// The member whose command caused this; `None` when the group did
        /// (everyone ready) or an older peer sent none (V395).
        /// [`MemberId::CATCH_UP`] for a catch-up or buffering command.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<MemberId>,
    },
    Pause {
        at_server_ms: u64,
        /// The frozen position the group paused at. REQUIRED on the wire:
        /// jellyfin-web's `schedulePause` seeks to the command's
        /// PositionTicks after pausing — a `Pause` without a position makes
        /// the client seek to 0:00 and desync permanently (drift correction
        /// is off by default in 10.11.8).
        position_ms: u64,
        /// The member whose command caused this; `None` when the group did
        /// (everyone ready) or an older peer sent none (V395).
        /// [`MemberId::CATCH_UP`] for a catch-up or buffering command.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<MemberId>,
    },
    Seek {
        at_server_ms: u64,
        position_ms: u64,
        /// The member whose command caused this; `None` when the group did
        /// (everyone ready) or an older peer sent none (V395).
        /// [`MemberId::CATCH_UP`] for a catch-up or buffering command.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<MemberId>,
    },
    /// The group's audio or subtitle choice changed, or a queue change cleared
    /// it. Native only: the Jellyfin translation drops it.
    Tracks {
        tracks: GroupTracks,
    },
    /// A member went onto, or came back from, its own tracks. Native only.
    MemberTracks {
        member_id: MemberId,
        own_tracks: bool,
    },
    /// `by` kept watching the end of queue entry `playlist_item_id`: no
    /// member's "Up next" plays the next item from it by itself (B1027).
    /// Native only.
    NextHeld {
        playlist_item_id: String,
        by: MemberId,
    },
    /// `by` reacted (FR-907). Sent to every member but the sender. Native only.
    Reacted {
        reaction: Reaction,
        by: MemberId,
    },
    LeaderChange {
        leader: MemberId,
    },
    MemberJoined {
        member: MemberSummary,
    },
    MemberLeft {
        member_id: MemberId,
        /// Display name of the departed member. jellyfin-web renders the wire
        /// `UserLeft` payload directly in its "left the group" toast, and real
        /// Jellyfin populates it with the USERNAME — sending the member uuid
        /// here surfaced raw uuids to the party (B37).
        name: String,
    },
    /// Coarse playback-state transition (Jellyfin `SyncPlayGroupUpdate` /
    /// `StateUpdate`). `reason` is a free-form label (e.g. the command that
    /// caused the transition) for diagnostics + the client's UI.
    StateUpdate {
        state: GroupPlayState,
        reason: String,
    },
    /// The group's play queue changed (Jellyfin `SyncPlayGroupUpdate` /
    /// `PlayQueue`). Carries the full playlist so a client (incl. a late
    /// joiner) can render it and load the current item. `is_playing` reflects
    /// whether the group intends to be playing once buffered.
    PlayQueue {
        reason: String,
        items: Vec<QueueItemInfo>,
        playing_index: usize,
        start_position_ms: u64,
        is_playing: bool,
        repeat_mode: String,
        shuffle_mode: String,
        /// Wall-clock (unix ms) of the last real queue CHANGE — NOT the moment
        /// this message was built. jellyfin-web's QueueCore drops a PlayQueue
        /// whose `LastUpdate` is `<=` the one it already applied, so a catch-up
        /// re-send of the same queue MUST carry the same value or the client
        /// re-processes it (restarting playback → "no active player"). Bumped
        /// only when the queue actually changes; reused verbatim on catch-up.
        last_update_unix_ms: u64,
    },
    Error {
        code: ErrorCode,
        detail: String,
    },
    /// The server does not consider this session a member of any group, yet
    /// the client sent a group command (it still believes it's grouped — e.g.
    /// its group was pruned while it was offline). Translated to Jellyfin's
    /// `SyncPlayGroupUpdate`/`NotInGroup`, which stock jellyfin-web handles by
    /// disabling SyncPlay locally — a VISIBLE exit instead of a silent desync
    /// where the sender applies its command locally and nobody else does (B24).
    NotInGroup,
    /// Acknowledge THIS member's departure (Jellyfin `SyncPlayGroupUpdate` /
    /// `GroupLeft`). jellyfin-web only exits SyncPlay mode on receiving this
    /// (or `NotInGroup`) — a `/SyncPlay/Leave` answered with just a 204 leaves
    /// the client wedged in group mode with playback controls hijacked (B25).
    /// `MemberLeft` can't serve here: the leaver is already out of the roster
    /// when it broadcasts, so it only ever reaches the REMAINING members.
    GroupLeft,
    /// A `/SyncPlay/Join` named a group that is neither live nor a fresh
    /// persisted snapshot. Translated to Jellyfin's `SyncPlayGroupUpdate` /
    /// `GroupDoesNotExist`, which jellyfin-web shows as a toast (V582).
    GroupDoesNotExist,
}

impl ServerMsg {
    /// The variant name, for logs and metric labels. Bounded and stable.
    pub fn kind(&self) -> &'static str {
        match self {
            ServerMsg::Welcome { .. } => "welcome",
            ServerMsg::Joined { .. } => "joined",
            ServerMsg::Pong { .. } => "pong",
            ServerMsg::Play { .. } => "play",
            ServerMsg::Pause { .. } => "pause",
            ServerMsg::Seek { .. } => "seek",
            ServerMsg::Tracks { .. } => "tracks",
            ServerMsg::MemberTracks { .. } => "member_tracks",
            ServerMsg::NextHeld { .. } => "next_held",
            ServerMsg::Reacted { .. } => "reacted",
            ServerMsg::LeaderChange { .. } => "leader_change",
            ServerMsg::MemberJoined { .. } => "member_joined",
            ServerMsg::MemberLeft { .. } => "member_left",
            ServerMsg::StateUpdate { .. } => "state_update",
            ServerMsg::PlayQueue { .. } => "play_queue",
            ServerMsg::Error { .. } => "error",
            ServerMsg::NotInGroup => "not_in_group",
            ServerMsg::GroupDoesNotExist => "group_does_not_exist",
            ServerMsg::GroupLeft => "group_left",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    AuthFailed,
    UnknownGroup,
    NotLeader,
    RateLimited,
    Internal,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn hello_token_field_is_plain_string_on_wire() {
        let h = ClientMsg::Hello {
            token: "wire-token".into(),
            client: "test".into(),
            device_id: "d1".into(),
            name: "ali".into(),
        };
        let s = serde_json::to_string(&h).unwrap();
        assert!(s.contains("\"token\":\"wire-token\""), "{s}");
        // Defensive note: handler must wrap into SecretString immediately
        // after deserializing — see ws::expect_hello.
    }

    #[test]
    fn server_play_serializes_snake_case() {
        let m = ServerMsg::Play {
            by: None,
            at_server_ms: 12345,
            position_ms: 100,
        };
        let s = serde_json::to_string(&m).unwrap();
        assert!(s.contains("\"type\":\"play\""), "{s}");
        assert!(s.contains("\"at_server_ms\":12345"), "{s}");
        assert!(s.contains("\"position_ms\":100"), "{s}");
    }

    #[test]
    fn client_join_deserialize() {
        let id = Uuid::new_v4();
        let raw = format!(r#"{{"type":"join","group_id":"{id}"}}"#);
        let parsed: ClientMsg = serde_json::from_str(&raw).unwrap();
        match parsed {
            ClientMsg::Join { group_id } => assert_eq!(group_id.0, id),
            other => panic!("expected Join, got {other:?}"),
        }
    }

    #[test]
    fn unknown_type_fails_deserialize() {
        let raw = r#"{"type":"nonsense"}"#;
        let res: Result<ClientMsg, _> = serde_json::from_str(raw);
        assert!(res.is_err());
    }

    #[test]
    fn member_ids_order_lexicographically_for_handoff() {
        // Leader election: lowest MemberId wins (lexicographic UUID).
        let a = MemberId(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap());
        let b = MemberId(Uuid::parse_str("ffffffff-ffff-ffff-ffff-ffffffffffff").unwrap());
        assert!(a < b);
    }

    #[test]
    fn play_state_jellyfin_strings() {
        assert_eq!(GroupPlayState::Idle.as_jellyfin_str(), "Idle");
        assert_eq!(GroupPlayState::Waiting.as_jellyfin_str(), "Waiting");
        assert_eq!(GroupPlayState::Playing.as_jellyfin_str(), "Playing");
        assert_eq!(GroupPlayState::Paused.as_jellyfin_str(), "Paused");
    }
}
