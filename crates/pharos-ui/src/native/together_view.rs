//! Watch together's screens as pure components (014 US1, US2): the groups to
//! join, an invite link's landing, and the member strip over the player. Data
//! in through props, actions out through handlers; no IO, so they render
//! under `dioxus-ssr`.

use dioxus::prelude::*;

use super::activity::{WaitPill, LOG_LINES};
use super::seen::{initial, SeenRow};
use super::together::{
    reaction_face, reaction_label, GroupSummary, GuestPass, Member, Reaction, GUEST_NAME_MAX,
};

/// The Together page: the groups running now, what each is watching, and a
/// Join button on each (spec 038 FR-504). The group this device is in says
/// so and offers Leave group in place of Join, so leaving never needs the
/// player (B1361).
#[component]
pub fn TogetherView(
    groups: Vec<GroupSummary>,
    on_join: EventHandler<String>,
    /// What each group is watching, by group id, once looked up.
    #[props(default)]
    watching: Vec<(String, String)>,
    /// The group this device is in now, if any.
    #[props(default)]
    current: Option<String>,
    #[props(default)] on_leave: EventHandler<()>,
) -> Element {
    // In a group the list does not show (yet, or hidden from this viewer):
    // still say so, and still offer the way out.
    let unlisted = current
        .as_ref()
        .filter(|id| !groups.iter().any(|g| &g.id == *id))
        .is_some();
    rsx! {
        section { class: "pharos-together",
            h2 { "Watch together" }
            if unlisted {
                InAGroup { on_leave }
            }
            if groups.is_empty() && !unlisted {
                p { class: "pharos-empty", "No one is watching together right now" }
                p { class: "pharos-muted",
                    "To start a group, open a film or an episode and choose Watch together. "
                    "Then send the invite link to anyone who can sign in here."
                }
            }
            ul { class: "pharos-groups",
                for group in groups {
                    li {
                        key: "{group.id}",
                        class: if current.as_ref() == Some(&group.id) { "pharos-group is-current" } else { "pharos-group" },
                        div { class: "pharos-group-text",
                            span { class: "pharos-group-name", "{group.name}" }
                            if current.as_ref() == Some(&group.id) {
                                span { class: "pharos-group-you", "You're in this group" }
                            }
                            span { class: "pharos-group-watching",
                                {watching_line(&group, &watching)}
                            }
                            span { class: "pharos-muted", {member_names(&group.members)} }
                        }
                        if current.as_ref() == Some(&group.id) {
                            LeaveGroup { on_leave }
                        } else {
                            button {
                                class: "pharos-button",
                                r#type: "button",
                                onclick: {
                                    let id = group.id.clone();
                                    move |_| on_join.call(id.clone())
                                },
                                "Join"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// "You're in a group" and Leave group, for a group the page cannot show:
/// one the list leaves out, or any while the list loads or fails, so the way
/// out never waits on the list (B1361).
#[component]
pub fn InAGroup(on_leave: EventHandler<()>) -> Element {
    rsx! {
        div { class: "pharos-group is-current",
            div { class: "pharos-group-text",
                span { class: "pharos-group-name", "You're in a group" }
            }
            LeaveGroup { on_leave }
        }
    }
}

/// Leave group, on the Together page: a secondary pill, as leaving is no
/// emergency and the page's primary action is Join (ADR-0120).
#[component]
fn LeaveGroup(on_leave: EventHandler<()>) -> Element {
    rsx! {
        button {
            class: "pharos-button pharos-button-secondary pharos-group-leave",
            r#type: "button",
            onclick: move |_| on_leave.call(()),
            "Leave group"
        }
    }
}

/// Where an invite link lands: the group if it still runs, otherwise a note
/// that it has ended. An ended group is never silently replaced by a new one.
#[component]
pub fn InviteView(
    group: Option<GroupSummary>,
    on_join: EventHandler<String>,
    on_start_new: EventHandler<()>,
) -> Element {
    rsx! {
        section { class: "pharos-together",
            match group {
                Some(group) => rsx! {
                    h2 { "{group.name}" }
                    p { class: "pharos-muted", {member_names(&group.members)} }
                    div { class: "pharos-actions",
                        button {
                            class: "pharos-button",
                            r#type: "button",
                            onclick: {
                                let id = group.id.clone();
                                move |_| on_join.call(id.clone())
                            },
                            "Join"
                        }
                    }
                },
                None => rsx! {
                    h2 { "This group has ended" }
                    div { class: "pharos-actions",
                        button {
                            class: "pharos-button",
                            r#type: "button",
                            onclick: move |_| on_start_new.call(()),
                            "Start a new group"
                        }
                    }
                },
            }
        }
    }
}

/// The members over the player, and Leave. Sits in the watch page's top bar,
/// so it fades with the rest of the chrome.
#[component]
pub fn MemberStrip(
    members: Vec<Member>,
    on_leave: EventHandler<()>,
    /// Each member's mark on the item playing. Hover or focus on a member
    /// shows it.
    #[props(default)]
    seen: Vec<SeenRow>,
    /// Ids of the members not following the group's tracks.
    #[props(default)]
    own_tracks: Vec<String>,
    /// The activity log's lines, oldest first; the last three show.
    #[props(default)]
    activity: Vec<String>,
    /// Sends a reaction to the group (FR-907); `None` hides the buttons, for
    /// a viewer who turned reactions off.
    #[props(default)]
    on_react: Option<EventHandler<Reaction>>,
    /// The group's live guest passes (FR-902): a member whose id is a pass's
    /// `member_id` is that pass's guest, and gets Remove guest.
    #[props(default)]
    guests: Vec<GuestPass>,
    /// Ends a guest's pass (its id); `None` offers no Remove guest, as for a
    /// guest viewer.
    #[props(default)]
    on_remove_guest: Option<EventHandler<String>>,
) -> Element {
    let shown = activity.len().saturating_sub(LOG_LINES);
    rsx! {
        div { class: "pharos-members", role: "group", aria_label: "Watching together",
            ul { class: "pharos-member-list",
                for member in members {
                    li {
                        key: "{member.id}",
                        class: if member.buffering { "pharos-member is-buffering" } else { "pharos-member" },
                        tabindex: if seen.is_empty() { None } else { Some("0") },
                        "{member.name}"
                        if let Some(row) = seen.iter().find(|r| r.member_id == member.id) {
                            span {
                                class: "pharos-member-seen {row.mark.state()}",
                                title: "{row.name}: {row.mark.label()}",
                                " {row.mark.label()}"
                            }
                        }
                        if member.buffering {
                            span { class: "pharos-member-buffering", role: "status", " buffering" }
                        }
                        if own_tracks.contains(&member.id) {
                            span { class: "pharos-member-own-tracks", " own tracks" }
                        }
                        if let (Some(on_remove), Some(pass)) = (on_remove_guest, guest_of(&guests, &member.id)) {
                            button {
                                class: "pharos-button pharos-button-quiet is-small pharos-guest-remove",
                                r#type: "button",
                                aria_label: "Remove guest {member.name}",
                                onclick: {
                                    let id = pass.id.clone();
                                    move |_| on_remove.call(id.clone())
                                },
                                "Remove guest"
                            }
                        }
                    }
                }
            }
            if let Some(on_react) = on_react {
                div { class: "pharos-reactions", role: "group", aria_label: "React",
                    for reaction in Reaction::ALL {
                        button {
                            key: "{reaction_label(reaction)}",
                            class: "pharos-control pharos-reaction",
                            r#type: "button",
                            aria_label: "React: {reaction_face(reaction).1}",
                            title: "{reaction_face(reaction).1}",
                            onclick: move |_| on_react.call(reaction),
                            "{reaction_face(reaction).0}"
                        }
                    }
                }
            }
            button {
                class: "pharos-control pharos-member-leave",
                r#type: "button",
                onclick: move |_| on_leave.call(()),
                "Leave"
            }
            if !activity.is_empty() {
                ul { class: "pharos-activity-log", aria_label: "Recent activity",
                    for line in activity.into_iter().skip(shown) {
                        li { class: "pharos-activity-line", "{line}" }
                    }
                }
            }
        }
    }
}

/// How others join the group: its invite link to send, a button that
/// sends it and what the last send did. The button is Share where this
/// device has a share sheet and Copy link elsewhere (FR-604). Opens under
/// the player's top bar.
#[component]
pub fn InvitePanel(
    url: String,
    /// What the last send did ("Link copied"), if one was tried.
    note: Option<String>,
    /// This device has a share sheet.
    #[props(default)]
    share: bool,
    on_send: EventHandler<()>,
    on_close: EventHandler<()>,
    /// The guest half (FR-902); `None` while the server has guest passes
    /// off, or the viewer may not mint them.
    #[props(default)]
    guests: Option<GuestsView>,
    #[props(default)] on_guest: EventHandler<GuestAction>,
) -> Element {
    rsx! {
        div {
            class: "pharos-invite",
            role: "dialog",
            aria_label: "Invite to watch together",
            p { class: "pharos-invite-text",
                "Send this link to anyone who can sign in here. They join at the group's place."
            }
            input {
                id: INVITE_LINK_ID,
                class: "pharos-invite-link",
                r#type: "text",
                readonly: true,
                aria_label: "Invite link",
                value: "{url}",
            }
            div { class: "pharos-invite-actions",
                button {
                    class: "pharos-button",
                    r#type: "button",
                    onclick: move |_| on_send.call(()),
                    if share { "Share" } else { "Copy link" }
                }
                button {
                    class: "pharos-button pharos-button-secondary",
                    r#type: "button",
                    onclick: move |_| on_close.call(()),
                    "Done"
                }
                if let Some(note) = note {
                    span { class: "pharos-invite-note", role: "status", "{note}" }
                }
            }
            if let Some(guests) = guests {
                GuestInvite { guests, on_guest }
            }
        }
    }
}

/// The guest half of the invite panel as the player keeps it (FR-902).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuestsView {
    /// The group's live passes.
    pub passes: Vec<GuestPass>,
    /// The link just minted, whole: shown once, until Done.
    pub link: Option<String>,
    /// The pass the shown link redeems, so a remove of it, or its leaving
    /// the list, takes the dead link off the page.
    pub link_pass: Option<String>,
    /// Why the last mint or remove was refused, in words.
    pub refusal: Option<String>,
    /// A mint is on its way.
    pub busy: bool,
    /// What the last copy of the link did.
    pub note: Option<String>,
}

/// What the viewer did in the guest half.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestAction {
    /// Make a link for a guest of this name.
    Mint(String),
    /// Put the minted link on the clipboard.
    Copy,
    /// Done with the minted link: it is not shown again.
    Dismiss,
    /// End this pass (its id).
    Revoke(String),
}

/// The guest name field and the minted link's field, for focus and a manual
/// copy.
pub const GUEST_NAME_ID: &str = "pharos-guest-name";
pub const GUEST_LINK_ID: &str = "pharos-guest-link";

/// The pass whose guest is the member `member_id`.
pub fn guest_of<'a>(passes: &'a [GuestPass], member_id: &str) -> Option<&'a GuestPass> {
    passes
        .iter()
        .find(|p| !p.member_id.is_empty() && p.member_id == member_id)
}

/// Invite a guest (FR-902): a name, then a link that works once, on one
/// device, for tonight; the live passes, each with Remove.
#[component]
pub fn GuestInvite(guests: GuestsView, on_guest: EventHandler<GuestAction>) -> Element {
    let mut naming = use_signal(|| false);
    let mut name = use_signal(String::new);
    let GuestsView {
        passes,
        link,
        link_pass: _,
        refusal,
        busy,
        note,
    } = guests;
    rsx! {
        section { class: "pharos-guest-invite", aria_label: "Invite a guest",
            if let Some(link) = link {
                p { class: "pharos-invite-text",
                    "Send this to your guest. It works once, on one device, for tonight."
                }
                input {
                    id: GUEST_LINK_ID,
                    class: "pharos-invite-link",
                    r#type: "text",
                    readonly: true,
                    aria_label: "Guest link",
                    value: "{link}",
                }
                div { class: "pharos-invite-actions",
                    button {
                        class: "pharos-button is-small",
                        r#type: "button",
                        onclick: move |_| on_guest.call(GuestAction::Copy),
                        "Copy guest link"
                    }
                    button {
                        class: "pharos-button pharos-button-secondary is-small",
                        r#type: "button",
                        onclick: move |_| {
                            naming.set(false);
                            name.set(String::new());
                            on_guest.call(GuestAction::Dismiss);
                        },
                        "Done"
                    }
                    if let Some(note) = note {
                        span { class: "pharos-invite-note", role: "status", "{note}" }
                    }
                }
            } else if naming() {
                form {
                    class: "pharos-guest-form",
                    onsubmit: move |evt: FormEvent| {
                        evt.prevent_default();
                        on_guest.call(GuestAction::Mint(name.peek().clone()));
                    },
                    label { r#for: GUEST_NAME_ID, class: "pharos-invite-text", "Guest's name" }
                    input {
                        id: GUEST_NAME_ID,
                        class: "pharos-invite-link",
                        r#type: "text",
                        maxlength: "{GUEST_NAME_MAX}",
                        autocomplete: "off",
                        value: "{name}",
                        oninput: move |evt: FormEvent| name.set(evt.value()),
                    }
                    div { class: "pharos-invite-actions",
                        button {
                            class: "pharos-button is-small",
                            r#type: "submit",
                            disabled: busy,
                            if busy { "Making a link…" } else { "Make guest link" }
                        }
                        button {
                            class: "pharos-button pharos-button-quiet is-small",
                            r#type: "button",
                            // A mint still on its way is dismissed with the
                            // form: its link does not show after a Cancel,
                            // though its pass stays listed for Remove
                            // (CodeRabbit 5081772508).
                            onclick: move |_| {
                                naming.set(false);
                                on_guest.call(GuestAction::Dismiss);
                            },
                            "Cancel"
                        }
                    }
                }
            } else {
                div { class: "pharos-invite-actions",
                    button {
                        class: "pharos-button pharos-button-secondary is-small pharos-guest-start",
                        r#type: "button",
                        title: "A link for someone without an account here, good for tonight",
                        onclick: move |_| {
                            naming.set(true);
                            super::focus_after_render(GUEST_NAME_ID.to_owned());
                        },
                        "Invite a guest"
                    }
                }
            }
            if let Some(refusal) = refusal {
                p { class: "pharos-guest-refusal", role: "alert", "{refusal}" }
            }
            if !passes.is_empty() {
                ul { class: "pharos-guest-list", aria_label: "Guests",
                    for pass in passes {
                        li { key: "{pass.id}", class: "pharos-guest",
                            span { class: "pharos-guest-name", "{pass.name}" }
                            span { class: "pharos-guest-state",
                                if pass.redeemed { " joined" } else { " waiting" }
                            }
                            button {
                                class: "pharos-button pharos-button-quiet is-small",
                                r#type: "button",
                                aria_label: "Remove {pass.name}",
                                onclick: {
                                    let id = pass.id.clone();
                                    move |_| on_guest.call(GuestAction::Revoke(id.clone()))
                                },
                                "Remove"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// What handing a link to the share sheet did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareOutcome {
    /// The sheet took the link.
    Shared,
    /// The person closed the sheet without sharing: nothing to say or fall
    /// back to.
    Cancelled,
    /// The sheet could not open; carries why.
    Failed(String),
}

impl ShareOutcome {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Cancelled => "cancelled",
            Self::Failed(_) => "failed",
        }
    }

    /// Only a failed share falls back to the clipboard.
    pub fn falls_back(&self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

/// The note under the invite after a send: a share says nothing, since the
/// sheet already showed what happened; a copy says whether it landed.
pub fn invite_note(share: Option<&ShareOutcome>, copied: Option<bool>) -> Option<&'static str> {
    match (share, copied) {
        (_, Some(true)) => Some("Link copied"),
        // The keyboard hint is for a browser's clipboard; after a share sheet
        // failed (the phone has no clipboard to fall back to) say that.
        (Some(ShareOutcome::Failed(_)), _) => Some("Could not share the link"),
        (_, Some(false)) => Some("Press Ctrl+C to copy the link"),
        _ => None,
    }
}

/// The log line for one send of the invite link.
pub fn invite_send_log(share: Option<&ShareOutcome>, copied: Option<bool>) -> String {
    let (outcome, reason) = match share {
        Some(ShareOutcome::Failed(why)) => ("failed", why.as_str()),
        Some(o) => (o.label(), "none"),
        None => ("not_offered", "none"),
    };
    let fallback = match copied {
        Some(true) => "copied",
        Some(false) => "copy_refused",
        None => "none",
    };
    format!("pharos: invite send share={outcome} reason={reason} fallback={fallback}")
}

/// The invite link's field, selected for a manual copy when the clipboard
/// refuses.
pub const INVITE_LINK_ID: &str = "pharos-invite-link";

/// The newest activity line over the video. It sits beside the chrome, not in
/// it, so it stays visible while the controls are hidden; the caller passes
/// `None` once the line is older than the toast time.
#[component]
pub fn ActivityToast(line: Option<String>) -> Element {
    let Some(line) = line else {
        return rsx! {};
    };
    rsx! { div { class: "pharos-activity-toast", role: "status", aria_live: "polite", "{line}" } }
}

/// The group notes' content, apart from the toast, as the watch page passes
/// it through the player.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotesView {
    pub connection: Option<String>,
    pub wait: Option<WaitPill>,
    pub status: Option<String>,
    pub undo: bool,
}

/// What the viewer needs to know about the group over the video, stacked
/// under the top bar and outside the chrome, so each shows whether or not
/// the controls are up (spec 038 G5): a lost connection, who the group waits
/// on, a group that ended or could not be rejoined, Leave's undo, and the
/// newest activity line.
#[component]
pub fn GroupNotes(
    #[props(default)] connection: Option<String>,
    #[props(default)] wait: Option<WaitPill>,
    #[props(default)] status: Option<String>,
    /// Leave's undo, while it can still be taken.
    #[props(default)]
    undo: bool,
    #[props(default)] on_undo: EventHandler<()>,
    #[props(default)] toast: Option<String>,
) -> Element {
    // The toast saying who it waits on repeats the pill.
    let toast = toast.filter(|t| wait.as_ref().is_none_or(|w| w.text() != *t));
    if connection.is_none() && wait.is_none() && status.is_none() && !undo && toast.is_none() {
        return rsx! {};
    }
    rsx! {
        div { class: "pharos-watch-notes",
            if let Some(line) = connection {
                p { class: "pharos-watch-note pharos-connection-lost", role: "status",
                    super::root_data::RootFlag { name: super::root_data::PLAYER_LOST }
                    "{line}"
                }
            }
            if let Some(pill) = wait {
                p {
                    class: if matches!(pill, WaitPill::Ready) { "pharos-wait-pill is-ready" } else { "pharos-wait-pill" },
                    role: "status",
                    aria_live: "polite",
                    {pill.text()}
                }
            }
            if let Some(message) = status {
                p { class: "pharos-watch-note", role: "status", "{message}. You can keep watching." }
            }
            if undo {
                p { class: "pharos-watch-note pharos-leave-undo", role: "status",
                    "You left the group. "
                    button {
                        class: "pharos-button pharos-button-secondary",
                        r#type: "button",
                        onclick: move |_| on_undo.call(()),
                        "Undo"
                    }
                }
            }
            ActivityToast { line: toast }
        }
    }
}

/// "In this group": what each member has seen of the item shown. `rows` has
/// one entry per member, each with the marks to show (a series page shows the
/// series' and the season's). Nothing renders outside a group.
#[component]
pub fn InThisGroup(rows: Vec<(String, Vec<SeenRow>)>) -> Element {
    if rows.is_empty() {
        return rsx! {};
    }
    rsx! {
        section { class: "pharos-group-seen", aria_label: "In this group",
            h3 { class: "pharos-section-title", "In this group" }
            for (scope, marks) in rows {
                if !scope.is_empty() {
                    p { class: "pharos-muted", "{scope}" }
                }
                ul { class: "pharos-seen-list",
                    for row in marks {
                        li { key: "{row.member_id}", class: "pharos-seen {row.mark.state()}",
                            span { class: "pharos-seen-name", "{row.name}" }
                            span { class: "pharos-seen-mark", " {row.mark.label()}" }
                        }
                    }
                }
            }
        }
    }
}

/// Small initials for who has seen an episode, on its row. Members who have
/// not seen it show dimmed, so the row says who is still to catch up.
#[component]
pub fn SeenDots(rows: Vec<SeenRow>) -> Element {
    if rows.is_empty() {
        return rsx! {};
    }
    rsx! {
        span { class: "pharos-seen-dots", role: "group", aria_label: "Seen by",
            for row in rows {
                span {
                    key: "{row.member_id}",
                    class: "pharos-seen-dot {row.mark.state()}",
                    title: "{row.name}: {row.mark.label()}",
                    role: "img",
                    aria_label: "{row.name}: {row.mark.label()}",
                    "{initial(&row.name)}"
                }
            }
        }
    }
}

/// "Watching <title>", or what the group is waiting on before it has one.
fn watching_line(group: &GroupSummary, watching: &[(String, String)]) -> String {
    match (group.item, watching.iter().find(|(id, _)| *id == group.id)) {
        (None, _) => "Choosing what to watch".to_owned(),
        (Some(_), Some((_, title))) => format!("Watching {title}"),
        (Some(_), None) => "Watching something".to_owned(),
    }
}

fn member_names(members: &[Member]) -> String {
    match members {
        [] => "Empty".to_owned(),
        _ => members
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::native::seen::Mark;
    use pharos_client::api::ItemRef;

    fn render(body: impl Fn() -> Element + 'static) -> String {
        let body: std::rc::Rc<dyn Fn() -> Element> = std::rc::Rc::new(body);
        let mut dom =
            VirtualDom::new_with_props(|body: std::rc::Rc<dyn Fn() -> Element>| body(), body);
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    fn member(id: &str, name: &str, buffering: bool) -> Member {
        Member {
            id: id.into(),
            name: name.into(),
            buffering,
            own_tracks: false,
        }
    }

    fn group() -> GroupSummary {
        GroupSummary {
            id: "g1".into(),
            name: "Friday film".into(),
            item: None,
            members: vec![member("a", "Ada", false), member("b", "Bo", true)],
            tracks: crate::native::track_follow::GroupTracksView::default(),
            you: String::new(),
        }
    }

    #[test]
    fn no_groups_says_no_one_is_watching() {
        let html = render(|| rsx! { TogetherView { groups: vec![], on_join: |_| {} } });
        assert!(
            html.contains("No one is watching together right now"),
            "{html}"
        );
        assert!(!html.contains(">Join<"), "{html}");
    }

    #[test]
    fn no_groups_says_how_to_start_one() {
        let html = render(|| rsx! { TogetherView { groups: vec![], on_join: |_| {} } });
        assert!(html.contains("choose Watch together"), "{html}");
        assert!(html.contains("invite link"), "{html}");
    }

    #[test]
    fn each_group_says_what_it_is_watching() {
        let html = render(|| {
            let mut playing = group();
            playing.item = Some(ItemRef::Real(7));
            let mut unknown = group();
            unknown.id = "g2".into();
            unknown.item = Some(ItemRef::Real(8));
            let mut idle = group();
            idle.id = "g3".into();
            rsx! { TogetherView {
                groups: vec![playing, unknown, idle],
                on_join: |_| {},
                watching: vec![("g1".to_owned(), "A Film (1999)".to_owned())],
            } }
        });
        assert!(html.contains("Watching A Film (1999)"), "{html}");
        assert!(html.contains("Watching something"), "{html}");
        assert!(html.contains("Choosing what to watch"), "{html}");
    }

    #[test]
    fn each_group_lists_its_members_with_a_join_button() {
        let html = render(|| rsx! { TogetherView { groups: vec![group()], on_join: |_| {} } });
        assert!(
            html.contains("Friday film") && html.contains("Ada, Bo"),
            "{html}"
        );
        assert!(html.contains(">Join<"), "{html}");
        assert!(!html.contains("No one is watching"), "{html}");
    }

    fn pass(id: &str, name: &str, member_id: &str) -> GuestPass {
        GuestPass {
            id: id.into(),
            name: name.into(),
            group_id: "g1".into(),
            minted_by: "ali".into(),
            created_at_ms: 0,
            expires_at_ms: 0,
            redeemed: !member_id.is_empty(),
            member_id: member_id.into(),
        }
    }

    fn panel(guests: Option<GuestsView>) -> String {
        let mut dom = VirtualDom::new_with_props(
            |guests: Option<GuestsView>| {
                rsx! {
                    InvitePanel {
                        url: "http://h/ui/together/g1",
                        note: None,
                        on_send: |_| {},
                        on_close: |_| {},
                        guests,
                    }
                }
            },
            guests,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    /// FR-902: the invite panel offers Invite a guest only while the server
    /// lists guest passes (`None` when it refused).
    #[test]
    fn the_guest_invite_shows_only_when_guest_passes_answer() {
        let off = panel(None);
        assert!(!off.contains("Invite a guest"), "{off}");
        assert!(off.contains("Copy link"), "the member invite stays: {off}");
        let on = panel(Some(GuestsView::default()));
        assert!(on.contains(">Invite a guest<"), "{on}");
        assert!(
            on.contains(
                r#"class="pharos-button pharos-button-secondary is-small pharos-guest-start""#
            ),
            "the button family's secondary pill: {on}"
        );
    }

    /// A minted link shows whole, with Copy and the once-tonight note.
    #[test]
    fn a_minted_link_shows_with_copy_and_how_long_it_works() {
        let html = panel(Some(GuestsView {
            passes: vec![pass("p1", "Sam", "")],
            link: Some("https://h.example/ui/guest#ab.cd".into()),
            ..GuestsView::default()
        }));
        assert!(
            html.contains(r#"value="https://h.example/ui/guest#ab.cd""#),
            "{html}"
        );
        assert!(html.contains(">Copy guest link<"), "{html}");
        assert!(
            html.contains("works once, on one device, for tonight"),
            "{html}"
        );
        assert!(!html.contains(">Invite a guest<"), "{html}");
        assert!(html.contains("Sam"), "{html}");
        assert!(html.contains(" waiting"), "{html}");
        assert!(html.contains(r#"aria-label="Remove Sam""#), "{html}");
    }

    /// A refused mint says why as an alert.
    #[test]
    fn a_refused_mint_says_why_as_an_alert() {
        let html = panel(Some(GuestsView {
            refusal: Some(super::super::together::GuestRefusal::GroupLimit { max: 8 }.text()),
            ..GuestsView::default()
        }));
        assert!(html.contains(r#"role="alert""#), "{html}");
        assert!(html.contains("already has 8 guest passes"), "{html}");
        let quiet = panel(Some(GuestsView::default()));
        assert!(!quiet.contains(r#"role="alert""#), "{quiet}");
    }

    /// A joined guest on the strip gets Remove guest, matched by its member
    /// id; no one else does, and a viewer who may not remove sees none.
    #[test]
    fn a_joined_guest_on_the_strip_can_be_removed() {
        fn strip(removable: bool) -> String {
            let mut dom = VirtualDom::new_with_props(
                |removable: bool| {
                    rsx! {
                        MemberStrip {
                            members: vec![
                                Member { id: "a".into(), name: "Ali".into(), buffering: false, own_tracks: false },
                                Member { id: "g".into(), name: "Sam (guest)".into(), buffering: false, own_tracks: false },
                            ],
                            on_leave: |_| {},
                            guests: vec![pass("p1", "Sam", "g"), pass("p2", "Jo", "")],
                            on_remove_guest: removable.then_some(EventHandler::new(|_id: String| {})),
                        }
                    }
                },
                removable,
            );
            dom.rebuild_in_place();
            dioxus_ssr::render(&dom)
        }
        let html = strip(true);
        assert_eq!(html.matches(">Remove guest<").count(), 1, "{html}");
        assert!(
            html.contains(r#"aria-label="Remove guest Sam (guest)""#),
            "{html}"
        );
        assert!(!strip(false).contains("Remove guest"));
    }

    /// FR-907: the member strip offers the five reactions, each named for a
    /// screen reader, and none when the viewer turned them off.
    #[test]
    fn the_member_strip_offers_reactions_unless_turned_off() {
        fn strip(on: bool) -> String {
            let mut dom = VirtualDom::new_with_props(
                |on: bool| {
                    rsx! {
                        MemberStrip {
                            members: vec![Member { id: "a".into(), name: "Sam".into(), buffering: false, own_tracks: false }],
                            on_leave: |_| {},
                            on_react: on.then_some(EventHandler::new(|_r: Reaction| {})),
                        }
                    }
                },
                on,
            );
            dom.rebuild_in_place();
            dioxus_ssr::render(&dom)
        }
        let html = strip(true);
        assert_eq!(html.matches("pharos-reaction\"").count(), 5, "{html}");
        assert!(html.contains(r#"aria-label="React: laughing""#), "{html}");
        assert!(!strip(false).contains("pharos-reaction"));
    }

    /// B1361 / V1332 — the group this device is in offers Leave group, not
    /// Join, and says it is yours; the other groups still offer Join.
    #[test]
    fn the_group_you_are_in_offers_leave_instead_of_join() {
        let mut other = group();
        other.id = "g2".into();
        other.name = "Other film".into();
        let html = render(move || {
            rsx! { TogetherView {
                groups: vec![group(), other.clone()],
                on_join: |_| {},
                current: Some(group().id),
                on_leave: |_| {},
            } }
        });
        assert_eq!(html.matches(">Leave group<").count(), 1, "{html}");
        assert_eq!(html.matches(">Join<").count(), 1, "{html}");
        assert!(html.contains("re in this group"), "{html}");
        assert!(
            html.contains(r#"class="pharos-button pharos-button-secondary pharos-group-leave""#),
            "Leave group takes the family's base class and its secondary kind: {html}"
        );
    }

    /// B1361 — in a group the list does not show, the page still says so and
    /// still offers the way out, even when nothing else is listed.
    #[test]
    fn a_group_missing_from_the_list_can_still_be_left() {
        let html = render(|| {
            rsx! { TogetherView {
                groups: vec![],
                on_join: |_| {},
                current: Some("gone".to_owned()),
                on_leave: |_| {},
            } }
        });
        assert!(html.contains("re in a group"), "{html}");
        assert!(html.contains(">Leave group<"), "{html}");
        assert!(!html.contains("No one is watching together"), "{html}");
    }

    #[test]
    fn outside_a_group_the_page_offers_no_leave() {
        let html = render(|| rsx! { TogetherView { groups: vec![group()], on_join: |_| {} } });
        assert!(!html.contains("Leave group"), "{html}");
    }

    #[test]
    fn a_live_invite_offers_to_join() {
        let html = render(|| {
            rsx! { InviteView { group: Some(group()), on_join: |_| {}, on_start_new: |_| {} } }
        });
        assert!(
            html.contains("Friday film") && html.contains(">Join<"),
            "{html}"
        );
        assert!(!html.contains("has ended"), "{html}");
    }

    #[test]
    fn an_ended_invite_says_so_and_offers_a_new_group() {
        let html = render(|| {
            rsx! { InviteView { group: None, on_join: |_| {}, on_start_new: |_| {} } }
        });
        assert!(html.contains("This group has ended"), "{html}");
        assert!(html.contains(">Start a new group<"), "{html}");
        assert!(!html.contains(">Join<"), "{html}");
    }

    #[test]
    fn the_strip_names_members_marks_buffering_and_offers_leave() {
        let html = render(|| {
            rsx! { MemberStrip {
                members: vec![member("a", "Ada", false), member("b", "Bo", true)],
                on_leave: |_| {},
            } }
        });
        assert!(html.contains("Ada") && html.contains("Bo"), "{html}");
        assert_eq!(html.matches("pharos-member-buffering").count(), 1, "{html}");
        assert!(html.contains(">Leave<"), "{html}");
        assert!(!html.contains("pharos-member-seen"), "{html}");
    }

    fn row(id: &str, name: &str, mark: Mark) -> SeenRow {
        SeenRow {
            member_id: id.into(),
            name: name.into(),
            mark,
        }
    }

    #[test]
    fn the_strip_shows_each_members_mark_on_the_item_playing() {
        let html = render(|| {
            rsx! { MemberStrip {
                members: vec![member("a", "Ada", false), member("b", "Bo", false)],
                on_leave: |_| {},
                seen: vec![row("a", "Ada", Mark::Seen), row("b", "Bo", Mark::Partway(40))],
            } }
        });
        assert!(
            html.contains("is-seen") && html.contains("> seen<"),
            "{html}"
        );
        assert!(
            html.contains("40%") && html.contains("is-partway"),
            "{html}"
        );
    }

    #[test]
    fn the_strip_marks_members_on_their_own_tracks() {
        let html = render(|| {
            rsx! { MemberStrip {
                members: vec![member("a", "Ada", false), member("b", "Bo", false)],
                on_leave: |_| {},
                own_tracks: vec!["b".to_owned()],
            } }
        });
        assert_eq!(
            html.matches("pharos-member-own-tracks").count(),
            1,
            "{html}"
        );
        let (ada, bo) = html.split_once("Bo").expect("Bo is listed");
        assert!(
            !ada.contains("own-tracks") && bo.contains("own tracks"),
            "{html}"
        );
    }

    #[test]
    fn the_strip_lists_the_last_three_activity_lines() {
        let lines = ["one", "two", "three", "four"].map(String::from).to_vec();
        let html = render(move || {
            rsx! { MemberStrip {
                members: vec![member("a", "Ada", false)],
                on_leave: |_| {},
                activity: lines.clone(),
            } }
        });
        assert_eq!(html.matches("pharos-activity-line").count(), 3, "{html}");
        assert!(!html.contains(">one<"), "{html}");
        assert!(html.contains(">four<"), "{html}");
    }

    #[test]
    fn no_activity_shows_no_log() {
        let html = render(|| {
            rsx! { MemberStrip { members: vec![member("a", "Ada", false)], on_leave: |_| {} } }
        });
        assert!(!html.contains("pharos-activity"), "{html}");
    }

    #[test]
    fn the_toast_shows_a_line_and_nothing_without_one() {
        let html =
            render(|| rsx! { ActivityToast { line: Some("Sam paused at 12:04".to_owned()) } });
        assert!(
            html.contains("pharos-activity-toast") && html.contains("Sam paused at 12:04"),
            "{html}"
        );
        let html = render(|| rsx! { ActivityToast { line: None } });
        assert!(!html.contains("pharos-activity-toast"), "{html}");
    }

    #[test]
    fn group_notes_stack_what_is_happening_and_nothing_when_quiet() {
        let html = render(|| rsx! { GroupNotes {} });
        assert!(!html.contains("pharos-watch-notes"), "{html}");
        let html = render(|| {
            rsx! { GroupNotes {
                connection: Some("Connection lost. Reconnecting…".to_owned()),
                wait: Some(WaitPill::Waiting("Waiting for Sam".to_owned())),
                status: Some("This group has ended".to_owned()),
                undo: true,
                toast: Some("Bo joined".to_owned()),
            } }
        });
        let at = |needle: &str| {
            html.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {html}"))
        };
        assert!(at("Connection lost") < at("Waiting for Sam"), "{html}");
        assert!(at("Waiting for Sam") < at("This group has ended. You can keep watching."));
        assert!(at(">Undo<") < at("Bo joined"), "{html}");
        assert!(!html.contains("role=\"alert\""), "news, not alerts: {html}");
    }

    #[test]
    fn the_toast_does_not_repeat_the_wait_pill() {
        let html = render(|| {
            rsx! { GroupNotes {
                wait: Some(WaitPill::Waiting("Waiting for Sam".to_owned())),
                toast: Some("Waiting for Sam".to_owned()),
            } }
        });
        assert_eq!(html.matches("Waiting for Sam").count(), 1, "{html}");
        assert!(!html.contains("pharos-activity-toast"), "{html}");
        let ready = render(|| rsx! { GroupNotes { wait: Some(WaitPill::Ready) } });
        assert!(
            ready.contains("is-ready") && ready.contains("Everyone"),
            "{ready}"
        );
    }

    #[test]
    fn in_this_group_names_each_member_with_a_mark() {
        let html = render(|| {
            rsx! { InThisGroup { rows: vec![(String::new(), vec![
                row("a", "Ada", Mark::Episodes { seen: 6, of: 10 }),
                row("b", "Bo", Mark::NotSeen),
            ])] } }
        });
        assert!(html.contains("In this group"), "{html}");
        assert!(
            html.contains("Ada") && html.contains("6/10 episodes"),
            "{html}"
        );
        assert!(html.contains("Bo") && html.contains("not seen"), "{html}");
    }

    #[test]
    fn outside_a_group_nothing_is_shown() {
        let html = render(|| rsx! { InThisGroup { rows: vec![] } SeenDots { rows: vec![] } });
        assert!(
            !html.contains("In this group") && !html.contains("pharos-seen"),
            "{html}"
        );
    }

    #[test]
    fn an_episode_row_shows_an_initial_per_member_dimmed_when_unseen() {
        let html = render(|| {
            rsx! { SeenDots { rows: vec![
                row("a", "Ada", Mark::Seen),
                row("b", "Bo", Mark::NotSeen),
            ] } }
        });
        assert_eq!(html.matches("pharos-seen-dot ").count(), 2, "{html}");
        assert!(
            html.contains("is-seen") && html.contains("is-unseen"),
            "{html}"
        );
        assert!(html.contains(">A<") && html.contains(">B<"), "{html}");
    }

    #[test]
    fn the_invite_panel_shows_the_link_to_copy_and_what_the_copy_did() {
        let link = "https://pharos.example/ui/together/g1";
        let html = render(move || {
            rsx! { InvitePanel { url: link, note: None, on_send: |_| {}, on_close: |_| {} } }
        });
        assert!(html.contains(&format!(r#"value="{link}""#)), "{html}");
        assert!(html.contains("readonly"), "{html}");
        assert!(
            html.contains(">Copy link<") && html.contains(">Done<"),
            "{html}"
        );
        assert!(!html.contains("pharos-invite-note"), "{html}");
        let copied = render(move || {
            rsx! { InvitePanel {
                url: link,
                note: Some("Link copied".to_owned()),
                on_send: |_| {},
                on_close: |_| {},
            } }
        });
        assert!(copied.contains(">Link copied<"), "{copied}");
    }

    /// FR-604: a device with a share sheet offers Share in place of Copy link.
    #[test]
    fn the_invite_panel_offers_share_where_there_is_a_share_sheet() {
        let html = render(|| {
            rsx! { InvitePanel {
                url: "https://pharos.example/ui/together/g1",
                note: None,
                share: true,
                on_send: |_| {},
                on_close: |_| {},
            } }
        });
        assert!(html.contains(">Share<"), "{html}");
        assert!(!html.contains(">Copy link<"), "{html}");
    }

    #[test]
    fn a_send_says_only_what_the_sheet_did_not() {
        let failed = ShareOutcome::Failed("no_activity".into());
        assert_eq!(invite_note(Some(&ShareOutcome::Shared), None), None);
        assert_eq!(invite_note(Some(&ShareOutcome::Cancelled), None), None);
        assert_eq!(invite_note(Some(&failed), Some(true)), Some("Link copied"));
        assert_eq!(
            invite_note(Some(&failed), Some(false)),
            Some("Could not share the link")
        );
        assert_eq!(
            invite_note(None, Some(false)),
            Some("Press Ctrl+C to copy the link")
        );
        assert!(!ShareOutcome::Cancelled.falls_back());
        assert!(failed.falls_back());
    }

    /// The failure path names its cause as the success path names its
    /// outcome (ODD symmetry).
    #[test]
    fn every_invite_send_is_logged_with_its_reason() {
        let failed = ShareOutcome::Failed("no_activity".into());
        assert_eq!(
            invite_send_log(Some(&failed), Some(true)),
            "pharos: invite send share=failed reason=no_activity fallback=copied"
        );
        assert_eq!(
            invite_send_log(Some(&ShareOutcome::Cancelled), None),
            "pharos: invite send share=cancelled reason=none fallback=none"
        );
        assert_eq!(
            invite_send_log(None, Some(false)),
            "pharos: invite send share=not_offered reason=none fallback=copy_refused"
        );
    }
}
