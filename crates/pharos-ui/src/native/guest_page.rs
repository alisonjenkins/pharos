//! The guest page, `/ui/guest#<id>.<secret>` (spec 051 FR-902, ADR-0173).
//!
//! Someone without an account opens a member's guest link. The page takes
//! the fragment off the address bar at once, so the secret is not left on
//! show; redeems it at [`REDEEM_PATH`](pharos_client::guest::REDEEM_PATH)
//! for a guest token it keeps in memory only (never storage or a cookie);
//! opens a native session with the token, joins the pass's group, and shows
//! the group's player with nothing around it: no library, no search, no
//! cast, no downloads, no settings. A header says whose watch party this is
//! and as whom, with a Leave button. When the group ends or the pass is
//! revoked, the session closes and the page says the party has ended.
//!
//! [`Root`](super::app::Root) picks guest mode as the page loads, from the
//! path alone, so none of the signed-in app runs for a guest. The browser is
//! the only platform that opens this page; the apps' platforms answer the
//! I/O here with refusals, so the module builds everywhere and its rules are
//! tested on the host.

use std::rc::Rc;

use dioxus::prelude::*;
use futures_util::future::LocalBoxFuture;
use futures_util::StreamExt as _;
use pharos_client::api::ItemRef;
use pharos_client::guest::GuestLink;
use pharos_client::CallInfo;
use serde::Deserialize;

use super::group_app::{AppEnv, AppSession, VideoPlayer};
use super::group_session::{GroupPlayer, GroupView, Session, Ui};
use super::platform;
use super::playback::{
    resolve_engine, Engine, FragmentEvent, MediaEvent, OnFatal, OnFragment, PlaybackEngine,
};
use super::route::Route;
use super::together::Groups;
use super::track_follow::{TrackMap, TrackPicks};
use super::watch_view::{Control, Controls, WatchView, VIDEO_ID};

/// Whether `path` is the guest page: the app then runs in guest mode.
pub fn is_guest_path(path: &str) -> bool {
    Route::parse(path) == Route::Guest
}

/// What `POST /pharos/guest/redeem` answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedeemReply {
    Status {
        status: u16,
        /// `Retry-After` in seconds, on a 429.
        retry_after: Option<u64>,
        body: String,
    },
    /// The request itself failed (network down, server gone).
    Failed(String),
}

/// A redeemed pass: the guest token and the group it is for.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Redeemed {
    /// Held in memory for this page load only.
    pub token: String,
    pub pass_id: String,
    pub group_id: String,
    /// "<name> (guest)", as the group shows the guest.
    pub name: String,
    pub expires_at_ms: i64,
}

impl std::fmt::Debug for Redeemed {
    /// Never the token.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redeemed")
            .field("token", &"<redacted>")
            .field("pass_id", &self.pass_id)
            .field("group_id", &self.group_id)
            .field("name", &self.name)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// Why the guest page cannot show the party.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestFailure {
    /// No fragment, or not a guest link's shape.
    BadLink,
    /// 401: no such pass, or the wrong secret.
    WrongLink,
    /// 409: the pass was already used, on another device or an earlier visit.
    Used,
    /// 410: expired, removed, or the group ended.
    Expired,
    /// 403: locked after wrong tries, switched off, or no longer usable.
    NotUsable,
    /// 429: too many tries; again after the wait, when the server said it.
    Busy { retry_after: Option<u64> },
    /// 503, or the server could not be reached.
    Unreachable(String),
    /// Redeemed, but the group could not be joined.
    Join(String),
}

impl GuestFailure {
    /// The failure for a redeem answer that was not a usable 200.
    pub fn of_reply(reply: &RedeemReply) -> Self {
        match reply {
            RedeemReply::Failed(e) => Self::Unreachable(e.clone()),
            RedeemReply::Status {
                status,
                retry_after,
                ..
            } => match status {
                401 => Self::WrongLink,
                403 => Self::NotUsable,
                409 => Self::Used,
                410 => Self::Expired,
                429 => Self::Busy {
                    retry_after: *retry_after,
                },
                other => Self::Unreachable(format!("the server answered {other}")),
            },
        }
    }

    /// What the page says, in plain words.
    pub fn text(&self) -> String {
        match self {
            Self::BadLink => {
                "This link isn't complete. Ask whoever sent it to copy it again.".to_owned()
            }
            Self::WrongLink => {
                "This guest link isn't right. Ask whoever sent it for a new one.".to_owned()
            }
            Self::Used => {
                "This guest link has already been used. It works once, on one device; ask for a new one."
                    .to_owned()
            }
            Self::Expired => "This guest link has expired, or the watch party has ended.".to_owned(),
            Self::NotUsable => {
                "This guest link can't be used any more. Ask whoever sent it for a new one."
                    .to_owned()
            }
            Self::Busy {
                retry_after: Some(secs),
            } => format!(
                "Too many tries just now. Try again in {}.",
                super::together::wait_words(*secs)
            ),
            Self::Busy { retry_after: None } => {
                "Too many tries just now. Try again in a little while.".to_owned()
            }
            Self::Unreachable(detail) => {
                format!("Couldn't reach the server. Try again in a moment. ({detail})")
            }
            Self::Join(detail) => format!("Couldn't join the watch party ({detail})."),
        }
    }

    /// A stable label for the logs.
    pub fn label(&self) -> &'static str {
        match self {
            Self::BadLink => "bad_link",
            Self::WrongLink => "wrong_link",
            Self::Used => "used",
            Self::Expired => "expired",
            Self::NotUsable => "not_usable",
            Self::Busy { .. } => "busy",
            Self::Unreachable(_) => "unreachable",
            Self::Join(_) => "join",
        }
    }

    /// Whether trying again later may work, so the page offers Try again.
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Busy { .. } | Self::Unreachable(_))
    }
}

/// A redeem answer as the page acts on it: the pass, or why not.
pub fn redeemed(reply: &RedeemReply) -> Result<Redeemed, GuestFailure> {
    match reply {
        RedeemReply::Status {
            status: 200, body, ..
        } => serde_json::from_str::<Redeemed>(body)
            .map_err(|e| GuestFailure::Unreachable(format!("unreadable answer: {e}"))),
        other => Err(GuestFailure::of_reply(other)),
    }
}

/// The guest link in a fragment, or [`GuestFailure::BadLink`].
pub fn link_of(fragment: Option<&str>) -> Result<GuestLink, GuestFailure> {
    fragment
        .and_then(GuestLink::parse)
        .ok_or(GuestFailure::BadLink)
}

/// A session opened with the guest token, and the socket's close: it
/// resolves with the close reason, and holds the connection until then.
/// Only the session's group: a guest session refuses (and counts) every
/// other capability, so the page asks for none
/// ([`guest_group`](pharos_client::guest::guest_group)).
pub struct GuestOpen {
    pub groups: Groups,
    pub closed: LocalBoxFuture<'static, String>,
}

/// Why the guest session would not open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenFailure {
    /// The server refused the token: the pass was removed or its group ended.
    Ended,
    Failed(String),
}

/// The item's id as the Jellyfin routes spell it (32 hex digits).
pub fn wire_id(item: ItemRef) -> String {
    match item {
        ItemRef::Real(n) => format!("{n:032x}"),
        ItemRef::Synth(h) => format!("{h:016x}{h:016x}"),
    }
}

/// What the guest's browser asks `PlaybackInfo` for: H.264 and AAC in MP4
/// played as is, anything else as an HLS transcode.
pub const PLAYBACK_INFO_BODY: &str = r#"{"DeviceProfile":{"DirectPlayProfiles":[{"Type":"Video","Container":"mp4,m4v","VideoCodec":"h264","AudioCodec":"aac,mp3"}],"TranscodingProfiles":[{"Type":"Video","Container":"ts","Protocol":"hls","VideoCodec":"h264","AudioCodec":"aac"}]}}"#;

/// The stream the guest plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestStream {
    /// Same-origin and token-free: it carries the playback's session id,
    /// which the server takes as the credential for that playback's URLs.
    pub url: String,
    pub is_hls: bool,
    pub title: String,
    pub runtime_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PlaybackInfoWire {
    #[serde(default)]
    media_sources: Vec<SourceWire>,
    #[serde(default)]
    error_code: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SourceWire {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "ETag")]
    e_tag: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    run_time_ticks: Option<u64>,
    #[serde(default)]
    supports_direct_play: bool,
    #[serde(default)]
    supports_direct_stream: bool,
    #[serde(default)]
    transcoding_url: Option<String>,
}

/// The stream for `item` from its `PlaybackInfo` answer: the file as is when
/// the server lets this browser play it, else its HLS transcode.
pub fn pick_stream(item: ItemRef, json: &str) -> Result<GuestStream, String> {
    let info: PlaybackInfoWire =
        serde_json::from_str(json).map_err(|e| format!("unreadable playback answer: {e}"))?;
    let source = info.media_sources.into_iter().next().ok_or_else(|| {
        info.error_code
            .clone()
            .unwrap_or_else(|| "no media source".to_owned())
    })?;
    let runtime_ms = source.run_time_ticks.unwrap_or(0) / 10_000;
    let (url, is_hls) = if source.supports_direct_play || source.supports_direct_stream {
        (
            format!(
                "/Videos/{}/stream?static=true&MediaSourceId={}&tag={}",
                wire_id(item),
                source.id,
                source.e_tag
            ),
            false,
        )
    } else if let Some(url) = source.transcoding_url.filter(|u| !u.is_empty()) {
        (url, true)
    } else {
        return Err(info
            .error_code
            .unwrap_or_else(|| "this browser can't play it".to_owned()));
    };
    Ok(GuestStream {
        url,
        is_hls,
        title: source.name,
        runtime_ms,
    })
}

/// The header's line: whose party, and as whom.
pub fn header_line(group: &str, guest: &str) -> String {
    match group.trim() {
        "" => format!("Watching together as {guest}"),
        group => format!("Watching with {group} as {guest}"),
    }
}

/// Where the guest page is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// Redeeming the link, opening the session, joining.
    Opening,
    Watching,
    Failed(GuestFailure),
    /// The group ended, or the pass was removed.
    Ended,
    /// The guest left.
    Left,
}

/// The page once the guest's socket closed with `reason`: the server closes
/// it as `revoked` when the pass is removed or its group ends; any other
/// close is the connection, which Try again opens anew on the same pass.
pub fn after_close(reason: &str) -> Stage {
    if reason == "revoked" {
        Stage::Ended
    } else {
        Stage::Failed(GuestFailure::Unreachable(
            "the connection to the server dropped".to_owned(),
        ))
    }
}

fn call(action: &str) -> CallInfo {
    CallInfo {
        ui_route: "guest".into(),
        ui_action: action.into(),
        client_version: env!("CARGO_PKG_VERSION").into(),
        ..CallInfo::default()
    }
}

/// What the page knows once in the party.
#[derive(Clone)]
struct Party {
    session: Rc<AppSession>,
    /// Kept for media requests only, never stored.
    token: String,
    group: String,
    guest: String,
}

impl PartialEq for Party {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.session, &other.session) && self.group == other.group
    }
}

/// The guest page: the app in guest mode.
#[component]
pub fn GuestRoot() -> Element {
    let mut stage = use_signal(|| Stage::Opening);
    let mut party = use_signal(|| None::<Party>);
    let mut view = use_signal(GroupView::default);
    let ui = use_coroutine(move |mut rx: UnboundedReceiver<Ui>| async move {
        while let Some(ui) = rx.next().await {
            match ui {
                Ui::View(v) => {
                    if v.ended.is_some() && *stage.peek() == Stage::Watching {
                        platform::info("pharos: guest party outcome=ended reason=group_ended");
                        stage.set(Stage::Ended);
                    }
                    view.set(v);
                }
                // The player follows the group's item from the view.
                Ui::Navigate(item) => {
                    platform::info(&format!("pharos: guest party item={item}"));
                }
            }
        }
    });
    // The fragment is read and cleared once, as the page loads.
    let fragment = use_hook(platform::take_guest_fragment);
    let attempt = use_signal(|| 0u32);
    // The redeemed pass, once there is one: a pass redeems once, so Try again
    // after a dropped connection opens the session with it again.
    let mut held = use_signal(|| None::<Redeemed>);
    use_effect(move || {
        let _ = attempt();
        let link = match link_of(fragment.as_deref()) {
            Ok(link) => link,
            Err(failure) => {
                platform::info(&format!(
                    "pharos: guest redeem outcome=refused reason={} where=client",
                    failure.label()
                ));
                stage.set(Stage::Failed(failure));
                return;
            }
        };
        stage.set(Stage::Opening);
        party.set(None);
        spawn(async move {
            let kept = held.peek().clone();
            let pass = match kept {
                Some(pass) => pass,
                None => {
                    let reply = platform::redeem_guest(link.redeem_body()).await;
                    let status = match &reply {
                        RedeemReply::Status { status, .. } => status.to_string(),
                        RedeemReply::Failed(_) => "none".to_owned(),
                    };
                    match redeemed(&reply) {
                        Ok(pass) => {
                            platform::info(&format!(
                                "pharos: guest redeem outcome=redeemed pass={} group={}",
                                pass.pass_id, pass.group_id
                            ));
                            held.set(Some(pass.clone()));
                            pass
                        }
                        Err(failure) => {
                            platform::info(&format!(
                                "pharos: guest redeem outcome=refused pass={} status={status} reason={}",
                                link.id,
                                failure.label()
                            ));
                            stage.set(Stage::Failed(failure));
                            return;
                        }
                    }
                }
            };
            let open = match platform::open_guest(&call("open"), &pass.token).await {
                Ok(open) => open,
                Err(e) => {
                    platform::warn(&format!("pharos: guest session open failed: {e:?}"));
                    stage.set(match e {
                        OpenFailure::Ended => Stage::Ended,
                        OpenFailure::Failed(d) => Stage::Failed(GuestFailure::Unreachable(d)),
                    });
                    return;
                }
            };
            let GuestOpen { groups, closed } = open;
            // Holds the connection for the page's life; its close ends the party.
            spawn(async move {
                let reason = closed.await;
                if !matches!(*stage.peek(), Stage::Watching | Stage::Opening) {
                    return;
                }
                let next = after_close(&reason);
                platform::info(&format!(
                    "pharos: guest party outcome=closed close={reason:?} verdict={}",
                    match &next {
                        Stage::Ended => "ended",
                        _ => "retry",
                    }
                ));
                stage.set(next);
            });
            let session = Session::new(groups, AppEnv::new(ui));
            match session.join(&pass.group_id).await {
                Ok(group) => {
                    platform::info(&format!(
                        "pharos: guest join outcome=joined group={}",
                        pass.group_id
                    ));
                    party.set(Some(Party {
                        session,
                        token: pass.token,
                        group: group.name,
                        guest: pass.name,
                    }));
                    if *stage.peek() == Stage::Opening {
                        stage.set(Stage::Watching);
                    }
                }
                Err(e) => {
                    platform::warn(&format!("pharos: guest join failed: {}", e.0));
                    stage.set(if e.is_gone() {
                        Stage::Ended
                    } else {
                        Stage::Failed(GuestFailure::Join(e.0))
                    });
                }
            }
        });
    });
    let on_leave = move |_| {
        let Some(p) = party.peek().clone() else {
            return;
        };
        platform::info("pharos: guest party outcome=left");
        stage.set(Stage::Left);
        spawn(async move { p.session.leave().await });
    };
    let shown = stage();
    let joined = party();
    let v = view();
    rsx! {
        GuestFrame {
            stage: shown.clone(),
            heading: joined.as_ref().map(|p| header_line(&p.group, &p.guest)),
            on_leave,
            on_retry: move |_| {
                let mut attempt = attempt;
                attempt += 1;
            },
            if let (Stage::Watching, Some(p)) = (&shown, joined) {
                match v.item {
                    Some(item) => rsx! {
                        GuestPlayer {
                            key: "{item}",
                            item,
                            party: p.clone(),
                            view: v.clone(),
                            on_leave,
                        }
                    },
                    None => rsx! {
                        p { class: "pharos-guest-wait", role: "status", "Waiting for the group to start something…" }
                    },
                }
            }
        }
    }
}

/// The guest page's frame: the header with Leave, or what went wrong.
/// `children` is the player, while watching.
#[component]
pub fn GuestFrame(
    stage: Stage,
    heading: Option<String>,
    on_leave: EventHandler<()>,
    #[props(default)] on_retry: EventHandler<()>,
    #[props(default)] children: Element,
) -> Element {
    rsx! {
        main { class: "pharos-guest-page",
            match stage {
                Stage::Opening => rsx! {
                    p { class: "pharos-guest-status", role: "status", "Joining the watch party…" }
                },
                Stage::Watching => rsx! {
                    header { class: "pharos-guest-header",
                        p { class: "pharos-guest-heading", {heading.unwrap_or_default()} }
                        button {
                            class: "pharos-button pharos-button-secondary is-small",
                            r#type: "button",
                            onclick: move |_| on_leave.call(()),
                            "Leave"
                        }
                    }
                    {children}
                },
                Stage::Failed(failure) => rsx! {
                    section { class: "pharos-guest-status",
                        h1 { "Can't join this watch party" }
                        p { role: "alert", {failure.text()} }
                        if failure.retryable() {
                            button {
                                class: "pharos-button is-small",
                                r#type: "button",
                                onclick: move |_| on_retry.call(()),
                                "Try again"
                            }
                        }
                    }
                },
                Stage::Ended => rsx! {
                    section { class: "pharos-guest-status",
                        h1 { role: "status", "This watch party has ended" }
                        p { "Thanks for watching. You can close this page." }
                    }
                },
                Stage::Left => rsx! {
                    section { class: "pharos-guest-status",
                        h1 { role: "status", "You left the watch party" }
                        p { "This guest link works only once, so ask for a new one to come back." }
                    }
                },
            }
        }
    }
}

/// The group's item, played for the guest: its stream from `PlaybackInfo` on
/// the guest token, the watch page's player around it, the group driving it.
#[component]
fn GuestPlayer(
    item: ItemRef,
    party: Party,
    view: GroupView,
    on_leave: EventHandler<()>,
) -> Element {
    let token = party.token.clone();
    let stream = use_resource(move || {
        let token = token.clone();
        async move {
            let json = platform::guest_playback_info(&wire_id(item), &token).await?;
            pick_stream(item, &json)
        }
    });
    let picked = stream.read().clone();
    match picked {
        None => rsx! {
            p { class: "pharos-guest-wait", role: "status", "Loading the video…" }
        },
        Some(Err(e)) => {
            platform::warn(&format!(
                "pharos: guest playback outcome=failed item={item} reason={e}"
            ));
            rsx! {
                p { class: "pharos-guest-wait", role: "alert", "Couldn't load the video ({e})." }
            }
        }
        Some(Ok(s)) => rsx! {
            GuestVideo { item, stream: s, party, view, on_leave }
        },
    }
}

#[component]
fn GuestVideo(
    item: ItemRef,
    stream: GuestStream,
    party: Party,
    view: GroupView,
    on_leave: EventHandler<()>,
) -> Element {
    let session = Rc::clone(&party.session);
    let mut controls = use_signal(|| Controls {
        runtime_ms: stream.runtime_ms,
        ..Controls::default()
    });
    // The guest follows the group's tracks; its own pick is not offered.
    let tracks = use_coroutine(|mut rx: UnboundedReceiver<TrackPicks>| async move {
        while let Some(picks) = rx.next().await {
            platform::info(&format!(
                "pharos: guest tracks pick ignored picks={picks:?}"
            ));
        }
    });
    let engine = use_hook(|| Rc::new(std::cell::RefCell::new(None::<Box<dyn PlaybackEngine>>)));
    let fatal =
        super::app::use_outside_channel(move |mut rx: UnboundedReceiver<String>| async move {
            while let Some(reason) = rx.next().await {
                platform::warn(&format!(
                    "pharos: guest playback outcome=fatal item={item} reason={reason}"
                ));
            }
        });
    let video: Rc<dyn GroupPlayer> = use_hook(|| {
        Rc::new(VideoPlayer {
            id: VIDEO_ID,
            audio: Vec::new(),
            subtitles: Vec::new(),
            map: TrackMap::default(),
            version: String::new(),
            tracks,
        })
    });
    use_hook({
        let (session, video, engine) = (Rc::clone(&session), Rc::clone(&video), Rc::clone(&engine));
        let stream = stream.clone();
        move || {
            let verdict = resolve_engine(
                stream.is_hls,
                platform::plays_hls(),
                platform::has_mse(),
                super::app::mse_engine_choice(),
                platform::hls_engine_used,
            );
            platform::info(&format!(
                "pharos: guest playback item={item} hls={} engine={:?}",
                stream.is_hls, verdict.engine
            ));
            let start_ms = session.start_for(item).unwrap_or(0);
            spawn(async move {
                // Mounted first: the engine attaches to the rendered element.
                platform::sleep_ms(0).await;
                if verdict.engine == Engine::Unsupported {
                    platform::warn("pharos: guest playback outcome=failed reason=no_hls");
                    return;
                }
                let on_fatal: OnFatal = Rc::new(move |f: super::playback::Fatal| {
                    let _ = fatal.send(f.reason);
                });
                let on_fragment: OnFragment = Rc::new(|_: FragmentEvent| {});
                match platform::engine(verdict.engine).await {
                    Ok(mut e) => {
                        match e.attach(VIDEO_ID, &stream.url, start_ms, on_fatal, on_fragment) {
                            Ok(()) => *engine.borrow_mut() = Some(e),
                            Err(e) => platform::warn(&format!(
                                "pharos: guest playback outcome=failed item={item} reason={e}"
                            )),
                        }
                    }
                    Err(e) => platform::warn(&format!(
                        "pharos: guest playback outcome=failed item={item} reason={e}"
                    )),
                }
                session.set_watching(Some(item));
                session.set_player(Some(video));
            });
        }
    });
    use_drop({
        let (session, engine) = (Rc::clone(&session), Rc::clone(&engine));
        move || {
            session.set_player(None);
            session.set_watching(None);
            engine.borrow_mut().take();
        }
    });
    let on_media = {
        let session = Rc::clone(&session);
        move |event: MediaEvent| {
            controls.write().media = platform::media_state(VIDEO_ID);
            session.on_media(event);
        }
    };
    let on_control = {
        let session = Rc::clone(&session);
        move |control: Control| guest_control(&session, control)
    };
    let now = u64::try_from(platform::unix_ms()).unwrap_or(0);
    rsx! {
        WatchView {
            guest_viewer: true,
            title: stream.title.clone(),
            controls: controls(),
            on_media,
            on_control,
            item_id: item,
            members: view.members.clone(),
            on_leave: move |_| on_leave.call(()),
            activity: view.log.lines(),
            toast: view.log.toast(now).map(str::to_owned),
            autoplay: false,
        }
    }
}

/// What the guest's controls do: play, pause and seek go to the group as
/// any member's do; the rest stays on this device; anything that would
/// lead out of the party does nothing.
fn guest_control(session: &AppSession, control: Control) {
    match control {
        Control::TogglePlay => {
            if !session.toggle_play() {
                platform::toggle_play(VIDEO_ID);
            }
        }
        Control::Seek(ms) | Control::ReturnFromSeek(ms) => {
            if !session.seek(ms) {
                platform::seek_ms(VIDEO_ID, ms);
            }
        }
        Control::Volume { volume, muted } => platform::set_volume(VIDEO_ID, volume, muted),
        Control::Fullscreen => platform::toggle_fullscreen(),
        Control::PictureInPicture => platform::toggle_pip(VIDEO_ID),
        Control::React(reaction) => {
            let sent = session.react(reaction);
            platform::info(&format!(
                "pharos: group reaction sent={sent} reaction={} viewer=guest",
                super::together::reaction_label(reaction)
            ));
        }
        other => platform::info(&format!("pharos: guest control ignored control={other:?}")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";

    fn status(status: u16, retry_after: Option<u64>, body: &str) -> RedeemReply {
        RedeemReply::Status {
            status,
            retry_after,
            body: body.into(),
        }
    }

    #[test]
    fn only_the_guest_path_runs_guest_mode() {
        assert!(is_guest_path("/ui/guest"));
        assert!(is_guest_path("/ui/guest/"));
        assert!(is_guest_path("/ui/Guest#abc.def"));
        assert!(!is_guest_path("/ui/"));
        assert!(!is_guest_path("/ui/together/g1"));
        assert_eq!(Route::Guest.path(), "/ui/guest");
    }

    /// A fragment that is missing or not a link's shape is a bad link, said
    /// so before anything is sent.
    #[test]
    fn a_bad_fragment_is_refused_before_any_request() {
        assert_eq!(link_of(None).err(), Some(GuestFailure::BadLink));
        assert_eq!(link_of(Some("#")).err(), Some(GuestFailure::BadLink));
        assert_eq!(link_of(Some("#abc.def")).err(), Some(GuestFailure::BadLink));
        let good = format!("#{ID}.{}", "a".repeat(64));
        assert_eq!(link_of(Some(&good)).unwrap().id, ID);
        assert!(GuestFailure::BadLink.text().contains("isn't complete"));
    }

    /// Each redeem refusal reads in plain words; 429's wait is named.
    #[test]
    fn each_redeem_refusal_says_what_happened() {
        let cases = [
            (
                status(401, None, ""),
                GuestFailure::WrongLink,
                "isn't right",
            ),
            (
                status(403, None, ""),
                GuestFailure::NotUsable,
                "can't be used",
            ),
            (
                status(409, None, ""),
                GuestFailure::Used,
                "already been used",
            ),
            (status(410, None, ""), GuestFailure::Expired, "expired"),
            (
                status(429, Some(30), ""),
                GuestFailure::Busy {
                    retry_after: Some(30),
                },
                "Try again in 30 seconds",
            ),
        ];
        for (reply, failure, words) in cases {
            assert_eq!(redeemed(&reply).err(), Some(failure.clone()));
            assert!(failure.text().contains(words), "{}", failure.text());
        }
        let down = redeemed(&status(503, None, "")).unwrap_err();
        assert!(down.retryable());
        assert!(!GuestFailure::Used.retryable());
        assert!(matches!(
            redeemed(&RedeemReply::Failed("offline".into())),
            Err(GuestFailure::Unreachable(_))
        ));
    }

    #[test]
    fn a_redeemed_pass_is_read_and_its_token_never_printed() {
        let body = r#"{"token":"SECRET-T","passId":"p1","groupId":"g1","name":"Sam (guest)","expiresAtMs":5}"#;
        let pass = redeemed(&status(200, None, body)).unwrap();
        assert_eq!(pass.group_id, "g1");
        assert_eq!(pass.name, "Sam (guest)");
        assert!(!format!("{pass:?}").contains("SECRET-T"));
        assert!(matches!(
            redeemed(&status(200, None, "{}")),
            Err(GuestFailure::Unreachable(_))
        ));
    }

    #[test]
    fn the_stream_is_the_file_when_it_plays_as_is_else_its_transcode() {
        let direct = r#"{"MediaSources":[{"Id":"src","ETag":"ps1","Name":"A Film","RunTimeTicks":600000000,"SupportsDirectPlay":true}],"PlaySessionId":"ps1"}"#;
        let s = pick_stream(ItemRef::Real(255), direct).unwrap();
        assert_eq!(
            s.url,
            "/Videos/000000000000000000000000000000ff/stream?static=true&MediaSourceId=src&tag=ps1"
        );
        assert!(!s.is_hls);
        assert_eq!((s.title.as_str(), s.runtime_ms), ("A Film", 60_000));

        let hls = r#"{"MediaSources":[{"Id":"src","TranscodingUrl":"/videos/ff/master.m3u8?PlaySessionId=ps1"}]}"#;
        let s = pick_stream(ItemRef::Real(255), hls).unwrap();
        assert!(s.is_hls);
        assert_eq!(s.url, "/videos/ff/master.m3u8?PlaySessionId=ps1");

        let none = r#"{"MediaSources":[],"ErrorCode":"NoCompatibleStream"}"#;
        assert_eq!(
            pick_stream(ItemRef::Real(1), none).unwrap_err(),
            "NoCompatibleStream"
        );
    }

    /// A revoked close is the party's end; any other is the connection,
    /// which Try again opens anew.
    #[test]
    fn a_revoked_close_ends_the_party_and_any_other_can_be_retried() {
        assert_eq!(after_close("revoked"), Stage::Ended);
        match after_close("") {
            Stage::Failed(f) => assert!(f.retryable(), "{f:?}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_header_names_the_party_and_the_guest() {
        assert_eq!(
            header_line("Friday film", "Sam (guest)"),
            "Watching with Friday film as Sam (guest)"
        );
        assert_eq!(
            header_line(" ", "Sam (guest)"),
            "Watching together as Sam (guest)"
        );
    }

    fn frame(stage: Stage) -> String {
        let mut dom = VirtualDom::new_with_props(
            |stage: Stage| {
                rsx! {
                    GuestFrame {
                        stage,
                        heading: Some("Watching with Friday film as Sam (guest)".to_owned()),
                        on_leave: |_| {},
                        p { class: "the-player", "player" }
                    }
                }
            },
            stage,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    /// FR-902: the guest page is the header, Leave and the player, with no
    /// way into the library, search, settings or downloads.
    #[test]
    fn the_guest_page_has_no_library_navigation() {
        let html = frame(Stage::Watching);
        assert!(
            html.contains("Watching with Friday film as Sam (guest)"),
            "{html}"
        );
        assert!(html.contains(">Leave<"), "{html}");
        assert!(html.contains("the-player"), "{html}");
        for absent in [
            "href",
            "Home",
            "Search",
            "Settings",
            "Downloads",
            "pharos-nav",
        ] {
            assert!(!html.contains(absent), "{absent} in {html}");
        }
    }

    #[test]
    fn a_refusal_is_an_alert_and_an_ended_party_says_so() {
        let html = frame(Stage::Failed(GuestFailure::Used));
        assert!(html.contains(r#"role="alert""#), "{html}");
        assert!(html.contains("already been used"), "{html}");
        assert!(!html.contains("Try again"), "{html}");
        assert!(!html.contains("the-player"), "{html}");
        let busy = frame(Stage::Failed(GuestFailure::Busy { retry_after: None }));
        assert!(busy.contains("Try again"), "{busy}");
        assert!(frame(Stage::Ended).contains("This watch party has ended"));
    }
}
