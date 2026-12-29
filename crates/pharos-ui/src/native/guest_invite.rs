//! Invite a guest from the watch page (spec 051 FR-902, ADR-0173): the
//! state behind the invite panel's guest half and the member strip's Remove
//! guest, over the group session's [`GroupClient`].
//!
//! The panel shows only while the server answers `guestPasses`: switched off
//! (or a server older than the methods) hides it, so no one is offered a
//! button that can only be refused. The minted link holds the pass's secret:
//! it is shown once, never logged, and dropped on Done.

use dioxus::prelude::*;

use super::group_app::Together;
use super::group_session::GroupView;
use super::platform;
use super::together::{guest_link_url, guest_name, GroupClient as _, GuestPass, GuestRefusal};
use super::together_view::{GuestAction, GuestsView, GUEST_LINK_ID};

/// What changes the group's passes as the viewer sees them: the group, and
/// who is in it (a guest joining redeems its pass; one leaving may have been
/// removed).
fn roster_key(view: &GroupView) -> String {
    if !view.active {
        return String::new();
    }
    let mut ids: Vec<&str> = view.members.iter().map(|m| m.id.as_str()).collect();
    ids.sort_unstable();
    format!(
        "{}|{}",
        view.id.as_deref().unwrap_or_default(),
        ids.join(",")
    )
}

/// When a `guestPasses` request was sent: the roster it was for, and the
/// panel's list sequence then, which every later list request and every
/// mint or remove reply moves on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListStamp {
    pub roster: String,
    pub seq: u64,
}

/// What became of a `guestPasses` reply.
#[derive(Debug, Clone, PartialEq)]
pub enum ListReply {
    /// Shown.
    Applied(Option<GuestsView>),
    /// From before a membership change, a later list, a mint or a remove:
    /// its snapshot may miss a pass minted since or keep one removed since,
    /// so it changes nothing (CodeRabbit 5081309891, 5081309899).
    Stale,
}

/// A `guestPasses` reply sent at `sent`, landing at `now`.
pub fn after_list_reply(
    shown: Option<GuestsView>,
    sent: &ListStamp,
    now: &ListStamp,
    answer: Result<Vec<GuestPass>, GuestRefusal>,
) -> ListReply {
    if sent != now {
        return ListReply::Stale;
    }
    ListReply::Applied(after_list(shown, answer))
}

/// The panel after `guestPasses` answered: the passes listed, what was on
/// show kept. A refusal that means "no guests here" hides it (`None`); any
/// other leaves it as it was. A shown link whose pass is no longer listed
/// is dead, so it comes off the page with a word why.
pub fn after_list(
    shown: Option<GuestsView>,
    answer: Result<Vec<GuestPass>, GuestRefusal>,
) -> Option<GuestsView> {
    match answer {
        Ok(passes) => {
            let mut view = GuestsView {
                passes,
                ..shown.unwrap_or_default()
            };
            let gone = view
                .link_pass
                .as_ref()
                .filter(|id| !view.passes.iter().any(|p| &p.id == *id))
                .cloned();
            if let Some(id) = gone {
                drop_link_of(&mut view, &id);
            }
            Some(view)
        }
        Err(GuestRefusal::Off | GuestRefusal::NotAllowed) => None,
        Err(_) => shown,
    }
}

/// What the panel says when the shown link's pass is gone.
pub const LINK_GONE: &str = "That guest link was removed, so it no longer works.";

/// Takes the shown link off the page when it is `pass`'s (CodeRabbit
/// 5081309903): a removed pass's link would only be refused.
fn drop_link_of(view: &mut GuestsView, pass: &str) {
    if view.link_pass.as_deref() == Some(pass) {
        view.link = None;
        view.link_pass = None;
        view.note = None;
        view.refusal = Some(LINK_GONE.to_owned());
    }
}

/// The panel after a remove of `id` answered.
pub fn after_revoke(view: &mut GuestsView, id: &str, answer: Result<(), GuestRefusal>) {
    match answer {
        // Gone already is gone: off the list either way.
        Ok(()) | Err(GuestRefusal::Gone) => {
            view.passes.retain(|p| p.id != id);
            view.refusal = None;
            drop_link_of(view, id);
        }
        Err(refusal) => view.refusal = Some(refusal.text()),
    }
}

/// The panel after a mint answered: the whole link to send, or why not.
pub fn after_mint(
    shown: GuestsView,
    origin: &str,
    answer: Result<super::together::MintedGuestPass, GuestRefusal>,
) -> Option<GuestsView> {
    let mut view = GuestsView {
        busy: false,
        note: None,
        ..shown
    };
    match answer {
        Ok(minted) => {
            view.link = Some(guest_link_url(origin, &minted.link));
            view.link_pass = Some(minted.pass.id.clone());
            view.refusal = None;
            view.passes.retain(|p| p.id != minted.pass.id);
            view.passes.push(minted.pass);
        }
        Err(GuestRefusal::Off) => return None,
        Err(refusal) => view.refusal = Some(refusal.text()),
    }
    Some(view)
}

/// A mint's reply, applied only when nothing has happened since it was
/// sent that makes it another panel's (CodeRabbit 5079662480, 5079662552):
/// `sent` and `now` are the panel's generation then and now, which a group
/// change, a Leave or a close of the panel moves on. A stale reply shows no
/// link; a pass it minted for `group`, the one still shown, is listed all
/// the same, so it keeps its Remove and the limit it counts against is
/// visible (CodeRabbit 5080808537).
pub fn after_mint_reply(
    shown: Option<GuestsView>,
    sent: u64,
    now: u64,
    group: &str,
    origin: &str,
    answer: Result<super::together::MintedGuestPass, GuestRefusal>,
) -> Option<GuestsView> {
    if sent != now {
        let mut shown = shown?;
        if let Ok(minted) = answer {
            if !group.is_empty() && minted.pass.group_id == group {
                shown.passes.retain(|p| p.id != minted.pass.id);
                shown.passes.push(minted.pass);
            }
        }
        return Some(shown);
    }
    after_mint(shown.unwrap_or_default(), origin, answer)
}

/// What the guest half says after one send of its link.
pub fn guest_link_note(
    share: Option<&super::together_view::ShareOutcome>,
    copied: Option<bool>,
) -> Option<&'static str> {
    match (share, copied) {
        (_, Some(true)) => Some("Link copied"),
        (Some(super::together_view::ShareOutcome::Failed(_)), _) => {
            Some("Could not share the link")
        }
        (_, Some(false)) => Some("Select the link and copy it"),
        _ => None,
    }
}

/// Whether a `guestPasses` answer leaves the half hidden for a passing
/// failure: nothing was shown, and the refusal was not "no guests here".
/// The list is then asked for again when the invite panel next opens
/// (CodeRabbit 5081772504), so a blip does not hide the half until the
/// roster changes.
pub fn hidden_by_a_blip(
    shown: Option<&GuestsView>,
    answer: &Result<Vec<GuestPass>, GuestRefusal>,
) -> bool {
    shown.is_none()
        && matches!(answer, Err(r) if !matches!(r, GuestRefusal::Off | GuestRefusal::NotAllowed))
}

/// The guest half's state, and its handler, for the player showing `group`,
/// whose invite panel is `open` or not.
pub fn use_guest_invites(
    together: Together,
    group: &GroupView,
    open: bool,
) -> (Option<GuestsView>, EventHandler<GuestAction>) {
    let mut guests = use_signal(|| None::<GuestsView>);
    // The last list failed for now with nothing shown: the panel's next
    // opening asks again.
    let mut blipped = use_signal(|| false);
    // Moves on with every group change and every close of the panel, so a
    // mint reply sent before it is dropped (see `after_mint_reply`).
    let mut generation = use_signal(|| 0u64);
    let group_id = if group.active {
        group.id.clone().unwrap_or_default()
    } else {
        String::new()
    };
    // The group the panel shows now, read by a mint reply when it lands.
    let mut group_now = use_signal(String::new);
    use_effect(use_reactive!(|(group_id,)| {
        group_now.set(group_id.clone());
        let next = *generation.peek() + 1;
        generation.set(next);
    }));
    let key = roster_key(group);
    let listing = together.clone();
    // Where the list stands now: a reply stamped otherwise is stale.
    let mut list_now = use_signal(ListStamp::default);
    // Moved on by a mint or remove reply, to ask for the list again.
    let mut refresh = use_signal(|| 0u64);
    let asked = refresh();
    use_effect(use_reactive!(|(key, asked)| {
        let sent = ListStamp {
            roster: key.clone(),
            seq: list_now.peek().seq + 1,
        };
        list_now.set(sent.clone());
        if key.is_empty() {
            if guests.peek().is_some() {
                guests.set(None);
            }
            return;
        }
        let Some(session) = listing.current() else {
            return;
        };
        let client = session.client().clone();
        spawn(async move {
            let answer = client.guest_passes().await;
            let verdict = match &answer {
                Ok(passes) => format!("listed passes={}", passes.len()),
                Err(r) => format!("refused reason={}", r.label()),
            };
            let now = list_now.peek().clone();
            let shown = guests.peek().clone();
            if sent == now {
                blipped.set(hidden_by_a_blip(shown.as_ref(), &answer));
            }
            match after_list_reply(shown, &sent, &now, answer) {
                ListReply::Applied(next) => {
                    platform::info(&format!(
                        "pharos: guest passes outcome={verdict} refresh={asked}"
                    ));
                    guests.set(next);
                }
                ListReply::Stale => platform::info(&format!(
                    "pharos: guest passes outcome={verdict} verdict=dropped reason=stale sent_seq={} now_seq={} roster_changed={}",
                    sent.seq,
                    now.seq,
                    sent.roster != now.roster
                )),
            }
        });
    }));
    use_effect(use_reactive!(|(open,)| {
        if open && *blipped.peek() {
            platform::info(
                "pharos: guest passes verdict=asked_again reason=panel_opened_after_failure",
            );
            blipped.set(false);
            let next = *refresh.peek() + 1;
            refresh.set(next);
        }
    }));
    // A mint or remove changed the passes: any list still out is stale,
    // and the list is asked for again.
    let mut passes_changed = move || {
        let mut now = list_now.write();
        now.seq += 1;
        drop(now);
        let next = *refresh.peek() + 1;
        refresh.set(next);
    };
    let on_guest = EventHandler::new(move |action: GuestAction| {
        let Some(session) = together.current() else {
            return;
        };
        let client = session.client().clone();
        match action {
            GuestAction::Mint(name) => {
                let Some(shown) = guests.peek().clone() else {
                    return;
                };
                let name = match guest_name(&name) {
                    Ok(name) => name,
                    Err(refusal) => {
                        platform::info(&format!(
                            "pharos: guest pass mint outcome=refused reason={} where=client",
                            refusal.label()
                        ));
                        guests.set(Some(GuestsView {
                            refusal: Some(refusal.text()),
                            ..shown
                        }));
                        return;
                    }
                };
                if shown.busy {
                    return;
                }
                guests.set(Some(GuestsView {
                    busy: true,
                    refusal: None,
                    ..shown
                }));
                let sent = *generation.peek();
                spawn(async move {
                    let answer = client.mint_guest_pass(name).await;
                    // The pass id only: the link carries the secret.
                    match &answer {
                        Ok(m) => platform::info(&format!(
                            "pharos: guest pass mint outcome=minted pass={}",
                            m.pass.id
                        )),
                        Err(r) => platform::info(&format!(
                            "pharos: guest pass mint outcome=refused reason={}",
                            r.label()
                        )),
                    }
                    let now = *generation.peek();
                    if sent != now {
                        platform::info(&format!(
                            "pharos: guest pass mint reply verdict=dropped reason=panel_moved_on sent={sent} now={now}"
                        ));
                    }
                    if answer.is_ok() {
                        passes_changed();
                    }
                    let shown = guests.peek().clone();
                    let group = group_now.peek().clone();
                    guests.set(after_mint_reply(
                        shown,
                        sent,
                        now,
                        &group,
                        &platform::link_origin(),
                        answer,
                    ));
                });
            }
            GuestAction::Copy => {
                let Some(link) = guests.peek().as_ref().and_then(|g| g.link.clone()) else {
                    return;
                };
                spawn(async move {
                    // The share sheet first, before any other wait (it needs
                    // the click's activation): the phone has no clipboard
                    // (CodeRabbit 5079662487), as the member invite does.
                    let shared = if platform::can_share() {
                        Some(platform::share_link(&link).await)
                    } else {
                        None
                    };
                    let copied = match &shared {
                        Some(s) if !s.falls_back() => None,
                        _ => Some(platform::copy_text(&link).await),
                    };
                    platform::info(&format!(
                        "pharos: guest link send shared={} copied={copied:?}",
                        shared.as_ref().map_or("not_offered", |s| s.label())
                    ));
                    if copied == Some(false) {
                        platform::select_field(GUEST_LINK_ID);
                    }
                    if let Some(g) = guests.write().as_mut() {
                        g.note = guest_link_note(shared.as_ref(), copied).map(str::to_owned);
                    }
                });
            }
            GuestAction::Dismiss => {
                let next = *generation.peek() + 1;
                generation.set(next);
                if let Some(g) = guests.write().as_mut() {
                    g.link = None;
                    g.link_pass = None;
                    g.note = None;
                    g.refusal = None;
                    g.busy = false;
                }
            }
            GuestAction::Revoke(id) => {
                // A reply from before a group change or a close of the
                // panel puts no refusal on the panel shown now (CodeRabbit
                // 5082269671); the list still refreshes.
                let sent = *generation.peek();
                spawn(async move {
                    let answer = client.revoke_guest_pass(id.clone()).await;
                    let outcome = match &answer {
                        Ok(()) => "revoked",
                        Err(r) => r.label(),
                    };
                    platform::info(&format!(
                        "pharos: guest pass revoke pass={id} outcome={outcome}"
                    ));
                    if matches!(answer, Ok(()) | Err(GuestRefusal::Gone)) {
                        passes_changed();
                    }
                    let now = *generation.peek();
                    if sent != now {
                        platform::info(&format!(
                            "pharos: guest pass revoke reply verdict=dropped reason=panel_moved_on sent={sent} now={now}"
                        ));
                        return;
                    }
                    if let Some(g) = guests.write().as_mut() {
                        after_revoke(g, &id, answer);
                    }
                });
            }
        }
    });
    (guests(), on_guest)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::native::together::{Member, MintedGuestPass};

    fn pass(id: &str, name: &str) -> GuestPass {
        GuestPass {
            id: id.into(),
            name: name.into(),
            group_id: "g1".into(),
            minted_by: "ali".into(),
            created_at_ms: 0,
            expires_at_ms: 0,
            redeemed: false,
            member_id: String::new(),
        }
    }

    /// FR-902: the guest half shows only while the server lists passes; off,
    /// or not allowed, hides it; a passing failure leaves it as it was.
    #[test]
    fn the_invite_button_shows_only_while_guest_passes_answer() {
        assert_eq!(after_list(None, Err(GuestRefusal::Off)), None);
        assert_eq!(after_list(None, Err(GuestRefusal::NotAllowed)), None);
        let listed = after_list(None, Ok(vec![pass("p1", "Sam")]));
        assert_eq!(listed.as_ref().map(|g| g.passes.len()), Some(1));
        let kept = after_list(listed.clone(), Err(GuestRefusal::Other("rpc".into())));
        assert_eq!(kept, listed);
        assert_eq!(after_list(listed, Err(GuestRefusal::Off)), None);
    }

    /// A first list that failed for now leaves the half hidden but marks it
    /// to be asked for again when the panel opens; "no guests here" and a
    /// failure over a shown list do not.
    #[test]
    fn a_first_list_that_failed_for_now_is_asked_again() {
        let blip = Err(GuestRefusal::Other("timed out".into()));
        assert!(hidden_by_a_blip(None, &blip));
        assert!(!hidden_by_a_blip(None, &Err(GuestRefusal::Off)));
        assert!(!hidden_by_a_blip(None, &Err(GuestRefusal::NotAllowed)));
        assert!(!hidden_by_a_blip(None, &Ok(Vec::new())));
        assert!(!hidden_by_a_blip(Some(&GuestsView::default()), &blip));
    }

    /// A mint shows the whole link on the page's origin and lists the pass;
    /// a refusal says why in words, and switched off hides the half.
    #[test]
    fn a_mint_shows_the_whole_link_or_why_not() {
        let minted = MintedGuestPass {
            pass: pass("p1", "Sam"),
            link: "/ui/guest#ab.cd".into(),
        };
        let view =
            after_mint(GuestsView::default(), "https://h.example", Ok(minted)).expect("shown");
        assert_eq!(
            view.link.as_deref(),
            Some("https://h.example/ui/guest#ab.cd")
        );
        assert_eq!(view.passes.len(), 1);
        assert!(!view.busy);

        let refused = after_mint(
            GuestsView {
                busy: true,
                ..GuestsView::default()
            },
            "https://h.example",
            Err(GuestRefusal::MemberLimit { max: 3 }),
        )
        .expect("shown");
        assert!(refused.link.is_none());
        assert!(
            refused
                .refusal
                .as_deref()
                .is_some_and(|r| r.contains("3 guest passes")),
            "{refused:?}"
        );
        assert_eq!(
            after_mint(GuestsView::default(), "", Err(GuestRefusal::Off)),
            None
        );
    }

    #[test]
    fn the_passes_are_asked_for_again_as_the_roster_changes() {
        let member = |id: &str| Member {
            id: id.into(),
            name: id.into(),
            buffering: false,
            own_tracks: false,
        };
        let mut view = GroupView {
            active: true,
            id: Some("g1".into()),
            members: vec![member("b"), member("a")],
            ..GroupView::default()
        };
        assert_eq!(roster_key(&view), "g1|a,b");
        view.members.push(member("guest"));
        assert_eq!(roster_key(&view), "g1|a,b,guest");
        view.active = false;
        assert_eq!(roster_key(&view), "");
    }

    /// CodeRabbit 5079662480 / 5079662552: a mint reply sent before a group
    /// change, a Leave or a close of the panel shows no link; a current one
    /// shows its link. 5080808537: a stale reply's pass for the group still
    /// shown is listed (so it can be removed); another group's is not.
    /// Disarm checks (run once each, went red): with `after_mint_reply`
    /// ignoring the generations, the stale link showed; with a stale reply
    /// dropped whole, as before, the closed panel listed no pass.
    #[test]
    fn a_mint_reply_from_before_the_panel_moved_on_shows_no_link() {
        let minted = || {
            Ok(MintedGuestPass {
                pass: pass("p1", "Sam"),
                link: "/ui/guest#ab.cd".into(),
            })
        };
        assert_eq!(
            after_mint_reply(None, 1, 2, "g1", "https://h", minted()),
            None
        );
        let closed = after_mint_reply(
            Some(GuestsView::default()),
            3,
            4,
            "g1",
            "https://h",
            minted(),
        )
        .expect("shown");
        assert_eq!(closed.link, None, "no link from a closed panel");
        assert_eq!(closed.passes, vec![pass("p1", "Sam")], "its pass is listed");
        let elsewhere = GuestsView::default();
        assert_eq!(
            after_mint_reply(Some(elsewhere.clone()), 3, 4, "g2", "https://h", minted()),
            Some(elsewhere),
            "another group's pass is not listed"
        );
        let shown = after_mint_reply(
            Some(GuestsView::default()),
            5,
            5,
            "g1",
            "https://h",
            minted(),
        )
        .expect("shown");
        assert_eq!(shown.link.as_deref(), Some("https://h/ui/guest#ab.cd"));
    }

    /// CodeRabbit 5079662487: a link the share sheet took says nothing; one
    /// it could not take says so; a refused copy asks to select it.
    /// A list reply from before a later list, a mint, a remove or a
    /// membership change is stale: it would bring back a removed pass or
    /// hide a minted one, so it changes nothing.
    #[test]
    fn a_list_reply_from_before_the_passes_changed_is_dropped() {
        let stamp = |roster: &str, seq| ListStamp {
            roster: roster.into(),
            seq,
        };
        let shown = GuestsView {
            passes: vec![pass("p2", "Kim")],
            ..GuestsView::default()
        };
        let old = || Ok(vec![pass("p1", "Sam")]);
        // A mint or remove since moved the sequence on.
        assert_eq!(
            after_list_reply(
                Some(shown.clone()),
                &stamp("g1|a", 1),
                &stamp("g1|a", 2),
                old()
            ),
            ListReply::Stale
        );
        // So did the membership.
        assert_eq!(
            after_list_reply(
                Some(shown.clone()),
                &stamp("g1|a", 3),
                &stamp("g1|a,b", 3),
                old()
            ),
            ListReply::Stale
        );
        let ListReply::Applied(Some(now)) =
            after_list_reply(Some(shown), &stamp("g1|a", 3), &stamp("g1|a", 3), old())
        else {
            panic!("a current reply is shown");
        };
        assert_eq!(now.passes, vec![pass("p1", "Sam")]);
    }

    /// The shown link names its pass: removing that pass, or a list that no
    /// longer has it, takes the link off with a word why; another pass's
    /// remove leaves it.
    #[test]
    fn a_removed_pass_takes_its_link_off_the_page() {
        let minted = MintedGuestPass {
            pass: pass("p1", "Sam"),
            link: "p1.secret".into(),
        };
        let shown = after_mint(GuestsView::default(), "https://h", Ok(minted)).expect("shown");
        assert_eq!(shown.link_pass.as_deref(), Some("p1"));

        let mut other = shown.clone();
        other.passes.push(pass("p2", "Kim"));
        after_revoke(&mut other, "p2", Ok(()));
        assert!(other.link.is_some());

        for answer in [Ok(()), Err(GuestRefusal::Gone)] {
            let mut view = shown.clone();
            after_revoke(&mut view, "p1", answer);
            assert_eq!(
                (view.link.as_deref(), view.link_pass.as_deref()),
                (None, None)
            );
            assert_eq!(view.refusal.as_deref(), Some(LINK_GONE));
            assert!(view.passes.is_empty());
        }

        let listed = after_list(Some(shown.clone()), Ok(vec![pass("p2", "Kim")])).expect("shown");
        assert_eq!(listed.link, None);
        assert_eq!(listed.refusal.as_deref(), Some(LINK_GONE));
        let kept = after_list(Some(shown), Ok(vec![pass("p1", "Sam")])).expect("shown");
        assert!(kept.link.is_some());
    }

    #[test]
    fn the_guest_link_note_follows_the_share_sheet() {
        use crate::native::together_view::ShareOutcome;
        assert_eq!(guest_link_note(Some(&ShareOutcome::Shared), None), None);
        assert_eq!(guest_link_note(Some(&ShareOutcome::Cancelled), None), None);
        assert_eq!(
            guest_link_note(Some(&ShareOutcome::Failed("no app".into())), Some(false)),
            Some("Could not share the link")
        );
        assert_eq!(guest_link_note(None, Some(true)), Some("Link copied"));
        assert_eq!(
            guest_link_note(None, Some(false)),
            Some("Select the link and copy it")
        );
    }
}
