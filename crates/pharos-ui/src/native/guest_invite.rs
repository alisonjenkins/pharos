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

/// The panel after `guestPasses` answered: the passes listed, what was on
/// show kept. A refusal that means "no guests here" hides it (`None`); any
/// other leaves it as it was.
pub fn after_list(
    shown: Option<GuestsView>,
    answer: Result<Vec<GuestPass>, GuestRefusal>,
) -> Option<GuestsView> {
    match answer {
        Ok(passes) => Some(GuestsView {
            passes,
            ..shown.unwrap_or_default()
        }),
        Err(GuestRefusal::Off | GuestRefusal::NotAllowed) => None,
        Err(_) => shown,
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
            view.refusal = None;
            view.passes.retain(|p| p.id != minted.pass.id);
            view.passes.push(minted.pass);
        }
        Err(GuestRefusal::Off) => return None,
        Err(refusal) => view.refusal = Some(refusal.text()),
    }
    Some(view)
}

/// The guest half's state, and its handler, for the player showing `group`.
pub fn use_guest_invites(
    together: Together,
    group: &GroupView,
) -> (Option<GuestsView>, EventHandler<GuestAction>) {
    let mut guests = use_signal(|| None::<GuestsView>);
    let key = roster_key(group);
    let listing = together.clone();
    use_effect(use_reactive!(|(key,)| {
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
            platform::info(&format!("pharos: guest passes outcome={verdict}"));
            let shown = guests.peek().clone();
            guests.set(after_list(shown, answer));
        });
    }));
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
                    let shown = guests.peek().clone().unwrap_or_default();
                    guests.set(after_mint(shown, &platform::link_origin(), answer));
                });
            }
            GuestAction::Copy => {
                let Some(link) = guests.peek().as_ref().and_then(|g| g.link.clone()) else {
                    return;
                };
                spawn(async move {
                    let copied = platform::copy_text(&link).await;
                    platform::info(&format!("pharos: guest link copy copied={copied}"));
                    if !copied {
                        platform::select_field(GUEST_LINK_ID);
                    }
                    if let Some(g) = guests.write().as_mut() {
                        g.note = Some(
                            if copied {
                                "Link copied"
                            } else {
                                "Select the link and copy it"
                            }
                            .to_owned(),
                        );
                    }
                });
            }
            GuestAction::Dismiss => {
                if let Some(g) = guests.write().as_mut() {
                    g.link = None;
                    g.note = None;
                    g.refusal = None;
                }
            }
            GuestAction::Revoke(id) => {
                spawn(async move {
                    let answer = client.revoke_guest_pass(id.clone()).await;
                    let outcome = match &answer {
                        Ok(()) => "revoked",
                        Err(r) => r.label(),
                    };
                    platform::info(&format!(
                        "pharos: guest pass revoke pass={id} outcome={outcome}"
                    ));
                    if let Some(g) = guests.write().as_mut() {
                        match answer {
                            // Gone already is gone: off the list either way.
                            Ok(()) | Err(GuestRefusal::Gone) => {
                                g.passes.retain(|p| p.id != id);
                                g.refusal = None;
                            }
                            Err(refusal) => g.refusal = Some(refusal.text()),
                        }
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
}
