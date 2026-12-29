//! Watch together (014) over the native API: `Session.group` as plain Rust
//! types. [`NativeGroup`] lists, creates and joins groups and reads the
//! server clock; [`NativeMembership`] is one joined member's commands; a
//! [`GroupUpdate`] is what the server pushes to the callback handed to
//! `create` or `join`. Times are unix milliseconds, as on the wire.

use std::rc::Rc;

use pharos_api::pharos_capnp::{
    clock_result, group, group_member, group_sink, group_summary, group_tracks, group_update,
    groups_result, guest_pass, guest_passes_result, member_seen, membership, membership_result,
    minted_guest_pass_result, seen_result, session,
};
use pharos_api::{server, Connection};

use crate::api::{read_item_ref, set_item_ref, text, ItemRef};
use crate::{read_done, CallInfo, ClientError};

/// The `by` of a command that only caught a member up, or froze the group for
/// a buffering member. Nobody chose it, so it is not a line in the activity log.
/// Equal to `MemberId::CATCH_UP` in `pharos-sync`.
pub const CATCH_UP_BY: &str = "00000000-0000-0000-0000-000000000000";

/// Someone in a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMember {
    pub id: String,
    pub name: String,
    pub buffering: bool,
    /// On their own audio and subtitles, not the group's (US7).
    pub own_tracks: bool,
}

pub use pharos_api::track_choice::TrackChoice;

/// The group's audio and subtitle choice, and the member who made it last.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupTracks {
    pub audio: TrackChoice,
    pub subtitle: TrackChoice,
    /// Member id of the last change; empty before any.
    pub by: String,
}

/// A group as the server lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSummary {
    pub id: String,
    pub name: String,
    /// What the group is watching; `None` before it has an item.
    pub item: Option<ItemRef>,
    pub members: Vec<GroupMember>,
    /// What a late joiner starts on.
    pub tracks: GroupTracks,
    /// The receiving member's own id, in the `joined` update; empty in a listing.
    pub you: String,
}

/// The server's half of one clock round trip: it received the client's
/// `client_ms_echo` at `recv_ms` and replied at `send_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockSample {
    pub client_ms_echo: u64,
    pub recv_ms: u64,
    pub send_ms: u64,
}

/// Ids one `seen` call may ask about.
pub use pharos_api::MAX_SEEN_IDS;

/// One item as one member has seen it. A film or episode has `played` and
/// `position_pct`; a series or season has `played_count` of `total_count`
/// episodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemSeen {
    pub id: ItemRef,
    pub played: bool,
    pub position_pct: u8,
    pub played_count: u32,
    pub total_count: u32,
}

/// What one group member has seen of the items asked about. An item the
/// caller may not see is missing from every member's `items`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberSeen {
    pub member: GroupMember,
    pub items: Vec<ItemSeen>,
}

/// A reaction one member sends the rest of the group (spec 051 FR-907).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reaction {
    Laugh,
    Love,
    Wow,
    Sad,
    Clap,
}

impl Reaction {
    /// The order the group panel offers them in.
    pub const ALL: [Reaction; 5] = [
        Reaction::Laugh,
        Reaction::Love,
        Reaction::Wow,
        Reaction::Sad,
        Reaction::Clap,
    ];

    fn to_wire(self) -> pharos_api::pharos_capnp::Reaction {
        use pharos_api::pharos_capnp::Reaction as W;
        match self {
            Reaction::Laugh => W::Laugh,
            Reaction::Love => W::Love,
            Reaction::Wow => W::Wow,
            Reaction::Sad => W::Sad,
            Reaction::Clap => W::Clap,
        }
    }

    fn from_wire(w: pharos_api::pharos_capnp::Reaction) -> Self {
        use pharos_api::pharos_capnp::Reaction as W;
        match w {
            W::Laugh => Reaction::Laugh,
            W::Love => Reaction::Love,
            W::Wow => Reaction::Wow,
            W::Sad => Reaction::Sad,
            W::Clap => Reaction::Clap,
        }
    }
}

/// What the server pushes to a member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupUpdate {
    Joined(GroupSummary),
    Play {
        at_server_ms: u64,
        position_ms: u64,
        /// The member who caused it; `None` when the group did.
        by: Option<String>,
    },
    Pause {
        at_server_ms: u64,
        position_ms: u64,
        /// The member who caused it; `None` when the group did.
        by: Option<String>,
    },
    Seek {
        at_server_ms: u64,
        position_ms: u64,
        /// The member who caused it; `None` when the group did.
        by: Option<String>,
    },
    /// A member joined, or its buffering changed.
    Member(GroupMember),
    /// A member left (its id).
    Left(String),
    /// The group moved to another item.
    Item {
        item: ItemRef,
        playlist_item_id: String,
        position_ms: u64,
        playing: bool,
    },
    /// The group's audio or subtitle changed.
    Tracks(GroupTracks),
    /// Member `by` kept the group watching the end of queue entry
    /// `playlist_item_id`: no "Up next" plays the next item from it.
    NextHeld {
        playlist_item_id: String,
        by: String,
    },
    /// Another member, `by`, reacted (FR-907). Since schemaVersion 59.
    Reacted {
        reaction: Reaction,
        by: String,
    },
    /// The group is over for this member, whatever the reason.
    Ended,
}

/// A guest pass as a member sees it listed (spec 051 FR-902, ADR-0173).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestPass {
    pub id: String,
    /// The guest's chosen name; the group shows it as "<name> (guest)".
    pub name: String,
    pub group_id: String,
    /// The user name of the member who minted it.
    pub minted_by: String,
    pub created_at_ms: i64,
    /// When it stops working: the redeem window's end, or once redeemed the
    /// end of the guest's evening.
    pub expires_at_ms: i64,
    pub redeemed: bool,
    /// The guest's member id in the group once it joins: match it against
    /// [`GroupMember::id`] to offer "Remove guest" on the member strip.
    pub member_id: String,
}

/// A freshly minted pass and its link, which holds the secret and is shown
/// once: `/ui/guest#<id>.<secret>`, relative to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintedGuestPass {
    pub pass: GuestPass,
    pub link: String,
}

fn read_guest_pass(p: guest_pass::Reader<'_>) -> Result<GuestPass, ClientError> {
    Ok(GuestPass {
        id: text(p.get_id())?,
        name: text(p.get_name())?,
        group_id: text(p.get_group_id())?,
        minted_by: text(p.get_minted_by())?,
        created_at_ms: p.get_created_at_ms(),
        expires_at_ms: p.get_expires_at_ms(),
        redeemed: p.get_redeemed(),
        member_id: text(p.get_member_id())?,
    })
}

/// `Session.group`.
#[derive(Clone)]
pub struct NativeGroup(group::Client);

impl NativeGroup {
    /// Pipelined: no round trip until the first call.
    pub fn new(session: &session::Client) -> Self {
        Self(session.group_request().send().pipeline.get_group())
    }

    /// The groups the signed-in user may join.
    pub async fn list(&self, call: &CallInfo) -> Result<Vec<GroupSummary>, ClientError> {
        let mut req = self.0.list_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            groups_result::Groups(list) => {
                Ok(list?.iter().map(read_summary).collect::<Result<_, _>>()?)
            }
            groups_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Starts a group on `item` at `position_ms`, with this caller as its
    /// first member. `on_update` runs for each pushed update, in order.
    pub async fn create(
        &self,
        call: &CallInfo,
        item: ItemRef,
        position_ms: u64,
        on_update: impl Fn(GroupUpdate) + 'static,
    ) -> Result<NativeMembership, ClientError> {
        let mut req = self.0.create_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_item(), item);
            p.set_position_ms(position_ms);
            p.set_sink(group_sink_client(on_update));
        }
        let reply = req.send().promise.await?;
        read_membership(reply.get()?.get_result()?)
    }

    /// Joins the group `id`; `notFound` when it has ended.
    pub async fn join(
        &self,
        call: &CallInfo,
        id: &str,
        on_update: impl Fn(GroupUpdate) + 'static,
    ) -> Result<NativeMembership, ClientError> {
        let mut req = self.0.join_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.reborrow().init_id().set_value(id);
            p.set_sink(group_sink_client(on_update));
        }
        let reply = req.send().promise.await?;
        read_membership(reply.get()?.get_result()?)
    }

    /// One clock round trip: send `client_ms` (T1), get the server's T2 and T3.
    pub async fn clock(&self, call: &CallInfo, client_ms: u64) -> Result<ClockSample, ClientError> {
        let mut req = self.0.clock_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_client_ms(client_ms);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            clock_result::Sample(s) => {
                let s = s?;
                Ok(ClockSample {
                    client_ms_echo: s.get_client_ms_echo(),
                    recv_ms: s.get_recv_ms(),
                    send_ms: s.get_send_ms(),
                })
            }
            clock_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }
}

/// One joined member of one group. Dropping it is a lost connection to the
/// server, not a leave: call [`NativeMembership::leave`].
#[derive(Clone)]
pub struct NativeMembership(membership::Client);

macro_rules! command {
    ($self:ident, $call:ident, $request:ident) => {
        command!($self, $call, $request, |_p| {})
    };
    ($self:ident, $call:ident, $request:ident, |$p:ident| $fill:block) => {{
        let mut req = $self.0.$request();
        {
            #[allow(unused_mut)]
            let mut $p = req.get();
            $call.write($p.reborrow().init_ctx());
            $fill
        }
        let reply = req.send().promise.await?;
        read_done(reply.get()?.get_result()?)
    }};
}

impl NativeMembership {
    pub async fn unpause(&self, call: &CallInfo) -> Result<(), ClientError> {
        command!(self, call, unpause_request)
    }

    pub async fn pause(&self, call: &CallInfo) -> Result<(), ClientError> {
        command!(self, call, pause_request)
    }

    pub async fn seek(&self, call: &CallInfo, position_ms: u64) -> Result<(), ClientError> {
        command!(self, call, seek_request, |p| {
            p.set_position_ms(position_ms);
        })
    }

    /// `playlist_item_id` is the queue entry the report is for (from the
    /// last `Item` update); the group drops a stale one.
    pub async fn buffering(
        &self,
        call: &CallInfo,
        position_ms: u64,
        buffering: bool,
        playlist_item_id: &str,
    ) -> Result<(), ClientError> {
        command!(self, call, buffering_request, |p| {
            p.set_position_ms(position_ms);
            p.set_buffering(buffering);
            p.set_playlist_item_id(playlist_item_id);
        })
    }

    pub async fn ready(
        &self,
        call: &CallInfo,
        position_ms: u64,
        playing: bool,
        playlist_item_id: &str,
    ) -> Result<(), ClientError> {
        command!(self, call, ready_request, |p| {
            p.set_position_ms(position_ms);
            p.set_playing(playing);
            p.set_playlist_item_id(playlist_item_id);
        })
    }

    pub async fn leave(&self, call: &CallInfo) -> Result<(), ClientError> {
        command!(self, call, leave_request)
    }

    /// Liveness beacon, every 30 s.
    pub async fn ping(&self, call: &CallInfo) -> Result<(), ClientError> {
        command!(self, call, ping_request)
    }

    /// Changes the group's audio and subtitle; a [`TrackChoice::Unset`] half
    /// is left as the group has it. Advisory: each following member applies
    /// it to their own player. `playlist_item_id` names the queue entry the
    /// pick was made on; the group drops it once it has moved to another.
    pub async fn set_tracks(
        &self,
        call: &CallInfo,
        audio: TrackChoice,
        subtitle: TrackChoice,
        playlist_item_id: &str,
    ) -> Result<(), ClientError> {
        command!(self, call, set_tracks_request, |p| {
            pharos_api::track_choice::write(p.reborrow().init_audio(), audio);
            pharos_api::track_choice::write(p.reborrow().init_subtitle(), subtitle);
            p.set_playlist_item_id(playlist_item_id);
        })
    }

    /// Moves the group to `item` from `position_ms` (014 US9): the next or
    /// previous episode, or another title. `playlist_item_id` is the entry
    /// this member moves from; the group drops the move if it has already
    /// left it. Needs a server on schemaVersion 23 or later.
    pub async fn set_item(
        &self,
        call: &CallInfo,
        item: ItemRef,
        position_ms: u64,
        playlist_item_id: &str,
    ) -> Result<(), ClientError> {
        command!(self, call, set_item_request, |p| {
            set_item_ref(p.reborrow().init_item(), item);
            p.set_position_ms(position_ms);
            p.set_playlist_item_id(playlist_item_id);
        })
    }

    /// `false` puts this member on their own tracks ("Just me"); `true`
    /// puts them back on the group's.
    /// Keeps the group watching the end of queue entry `playlist_item_id`:
    /// no member's "Up next" plays the next item from it (B1027). Since
    /// schemaVersion 33.
    pub async fn hold_next(
        &self,
        call: &CallInfo,
        playlist_item_id: &str,
    ) -> Result<(), ClientError> {
        command!(self, call, hold_next_request, |p| {
            p.set_playlist_item_id(playlist_item_id);
        })
    }

    /// Sends a reaction to the rest of the group (FR-907). The server passes
    /// on at most one per member every 750 ms and drops the rest quietly.
    /// Since schemaVersion 59.
    pub async fn react(&self, call: &CallInfo, reaction: Reaction) -> Result<(), ClientError> {
        command!(self, call, react_request, |p| {
            p.set_reaction(reaction.to_wire());
        })
    }

    pub async fn follow_tracks(&self, call: &CallInfo, follow: bool) -> Result<(), ClientError> {
        command!(self, call, follow_tracks_request, |p| {
            p.set_follow(follow);
        })
    }

    /// What each member of the group has seen of `ids` (at most 200).
    pub async fn seen(
        &self,
        call: &CallInfo,
        ids: &[ItemRef],
    ) -> Result<Vec<MemberSeen>, ClientError> {
        let mut req = self.0.seen_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            let mut list = p.init_ids(u32::try_from(ids.len()).unwrap_or(u32::MAX));
            for (i, id) in (0u32..).zip(ids) {
                set_item_ref(list.reborrow().get(i), *id);
            }
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            seen_result::Members(members) => Ok(members?
                .iter()
                .map(read_member_seen)
                .collect::<Result<_, _>>()?),
            seen_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Mints a guest pass for this group named `name` (FR-902). Refused to a
    /// guest, past the limits, or when the server has guest passes off
    /// (`notPermitted` "guest passes are switched off"). Since schemaVersion
    /// 61.
    pub async fn mint_guest_pass(
        &self,
        call: &CallInfo,
        name: &str,
    ) -> Result<MintedGuestPass, ClientError> {
        let mut req = self.0.mint_guest_pass_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_name(name);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            minted_guest_pass_result::Minted(m) => {
                let m = m?;
                Ok(MintedGuestPass {
                    pass: read_guest_pass(m.get_pass()?)?,
                    link: text(m.get_link())?,
                })
            }
            minted_guest_pass_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// This group's live guest passes. Refused like `mint_guest_pass` when
    /// the switch is off, so the UI can tell whether to offer the button.
    /// Since schemaVersion 61.
    pub async fn guest_passes(&self, call: &CallInfo) -> Result<Vec<GuestPass>, ClientError> {
        let mut req = self.0.guest_passes_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            guest_passes_result::Passes(list) => Ok(list?
                .iter()
                .map(read_guest_pass)
                .collect::<Result<_, _>>()?),
            guest_passes_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Ends one of this group's guest passes at once: the guest leaves the
    /// group and its token stops working. Since schemaVersion 61.
    pub async fn revoke_guest_pass(&self, call: &CallInfo, id: &str) -> Result<(), ClientError> {
        command!(self, call, revoke_guest_pass_request, |p| {
            p.set_id(id);
        })
    }

    /// Closes a clock round trip for the server's own estimate of the RTT.
    pub async fn clock_report(
        &self,
        call: &CallInfo,
        t1: u64,
        t2: u64,
        t3: u64,
        t4: u64,
    ) -> Result<(), ClientError> {
        command!(self, call, clock_report_request, |p| {
            p.set_t1(t1);
            p.set_t2(t2);
            p.set_t3(t3);
            p.set_t4(t4);
        })
    }
}

fn read_membership(result: membership_result::Reader<'_>) -> Result<NativeMembership, ClientError> {
    read_done(result.get_status()?)?;
    Ok(NativeMembership(result.get_membership()?))
}

fn read_member_seen(m: member_seen::Reader<'_>) -> Result<MemberSeen, capnp::Error> {
    Ok(MemberSeen {
        member: read_member(m.get_member()?)?,
        items: m
            .get_items()?
            .iter()
            .map(|i| {
                Ok(ItemSeen {
                    id: read_item_ref(i.get_id()?)?,
                    played: i.get_played(),
                    position_pct: i.get_position_pct(),
                    played_count: i.get_played_count(),
                    total_count: i.get_total_count(),
                })
            })
            .collect::<Result<_, capnp::Error>>()?,
    })
}

fn read_member(m: group_member::Reader<'_>) -> Result<GroupMember, capnp::Error> {
    Ok(GroupMember {
        id: text(m.get_id())?,
        name: text(m.get_name())?,
        buffering: m.get_buffering(),
        own_tracks: m.get_own_tracks(),
    })
}

fn read_summary(g: group_summary::Reader<'_>) -> Result<GroupSummary, capnp::Error> {
    Ok(GroupSummary {
        id: g.get_id()?.get_value()?.to_string()?,
        name: text(g.get_name())?,
        item: match g.has_item() {
            true => Some(read_item_ref(g.get_item()?)?),
            false => None,
        },
        members: g
            .get_members()?
            .iter()
            .map(read_member)
            .collect::<Result<_, _>>()?,
        tracks: read_tracks(g.get_tracks()?)?,
        you: text(g.get_you())?,
    })
}

fn read_tracks(t: group_tracks::Reader<'_>) -> Result<GroupTracks, capnp::Error> {
    Ok(GroupTracks {
        audio: pharos_api::track_choice::read(t.get_audio()?),
        subtitle: pharos_api::track_choice::read(t.get_subtitle()?),
        by: text(t.get_by())?,
    })
}

fn by(a: &group_update::at::Reader<'_>) -> Result<Option<String>, capnp::Error> {
    let by = text(a.get_by())?;
    Ok((!by.is_empty()).then_some(by))
}

fn read_update(update: group_update::Reader<'_>) -> Result<GroupUpdate, capnp::Error> {
    Ok(match update.which()? {
        group_update::Joined(g) => GroupUpdate::Joined(read_summary(g?)?),
        group_update::Play(a) => {
            let a = a?;
            GroupUpdate::Play {
                at_server_ms: a.get_at_server_ms(),
                position_ms: a.get_position_ms(),
                by: by(&a)?,
            }
        }
        group_update::Pause(a) => {
            let a = a?;
            GroupUpdate::Pause {
                at_server_ms: a.get_at_server_ms(),
                position_ms: a.get_position_ms(),
                by: by(&a)?,
            }
        }
        group_update::Seek(a) => {
            let a = a?;
            GroupUpdate::Seek {
                at_server_ms: a.get_at_server_ms(),
                position_ms: a.get_position_ms(),
                by: by(&a)?,
            }
        }
        group_update::Member(m) => GroupUpdate::Member(read_member(m?)?),
        group_update::Left(id) => GroupUpdate::Left(text(id)?),
        group_update::Item(i) => {
            let i = i?;
            GroupUpdate::Item {
                item: read_item_ref(i.get_item()?)?,
                playlist_item_id: text(i.get_playlist_item_id())?,
                position_ms: i.get_position_ms(),
                playing: i.get_playing(),
            }
        }
        group_update::Tracks(t) => GroupUpdate::Tracks(read_tracks(t?)?),
        group_update::NextHeld(h) => {
            let h = h?;
            GroupUpdate::NextHeld {
                playlist_item_id: h.get_playlist_item_id()?.to_string()?,
                by: h.get_by()?.to_string()?,
            }
        }
        group_update::Reacted(r) => {
            let r = r?;
            GroupUpdate::Reacted {
                reaction: Reaction::from_wire(r.get_reaction()?),
                by: r.get_by()?.to_string()?,
            }
        }
        group_update::Ended(_) => GroupUpdate::Ended,
    })
}

/// The `GroupSink` capability a join or create hands the server: each update
/// it pushes is read and passed to `on_update`.
fn group_sink_client(on_update: impl Fn(GroupUpdate) + 'static) -> group_sink::Client {
    server::group_sink::client(UpdateSink(on_update), &Connection::new())
}

struct UpdateSink<F>(F);

impl<F: Fn(GroupUpdate) + 'static> server::group_sink::Handler for UpdateSink<F> {
    async fn update(
        self: Rc<Self>,
        params: group_sink::UpdateParams,
        results: &mut group_sink::UpdateResults,
    ) -> Result<(), capnp::Error> {
        let update = read_update(params.get()?.get_update()?)?;
        (self.0)(update);
        results.get().init_result().set_ok(());
        Ok(())
    }
}
