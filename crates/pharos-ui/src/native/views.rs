//! The native UI's screens as pure components: data in through props,
//! navigation out through the [`Nav`] context and marks through
//! [`MarkPlayed`]. No IO here, so every screen
//! renders under `dioxus-ssr` in tests (009 FR-014).

use dioxus::prelude::*;
use pharos_client::api::{
    Credit, CreditKind, Detail, Extra, ExtraKind, Home, HomeRail, Item, ItemKind, ItemRef,
    LibraryKind, Page,
};
use pharos_client::ClientError;

use super::account::initials;
use super::art::{Art, POSTER_SIZES};
use super::browse::{QueueButtons, QueueTarget};
use super::depth;
use super::find::{self, SUGGEST_LIMIT};
use super::keymap::Mode;
use super::keys::{use_arrival_focus, use_key_mode};
use super::listen::Icon;
use super::palette::Row;
use super::platform;
use super::playback::{ends_at_label, left_to_watch, start_ms, FailureKind, Left};
use super::ports::offline_store;
use super::queue::video_kind;
use super::reader;
use super::route::Route;
use super::seen::{self, MemberSeen};
use super::tile_menu::{MenuAt, TileRail};
use super::together::can_watch_together;
use super::together_view::InThisGroup;
use super::versions;

/// Navigation, provided by the app root: a click on a [`Link`] calls it
/// instead of reloading the page.
#[derive(Clone, Copy)]
pub struct Nav(pub EventHandler<Route>);

/// The page's main area, where focus goes when a control it was on leaves
/// the page (B1540).
pub const MAIN_ID: &str = "pharos-main";

/// Marks an item watched (`true`) or unwatched, provided by the app root:
/// it stores the mark and reloads the screen. The name is what a failure
/// says it could not mark (B824).
#[derive(Clone, Copy)]
pub struct MarkPlayed(pub EventHandler<(ItemRef, bool, String)>);

/// A title to take off Continue watching or Continue listening, from a
/// tile's menu or its title page (051 FR-401).
#[derive(Clone, Debug, PartialEq)]
pub struct ResumeRemoval {
    pub id: ItemRef,
    pub kind: ItemKind,
    pub name: String,
    /// Where it resumed, which the Undo puts back.
    pub position_ms: u64,
    /// `continue_watching` or `continue_listening`.
    pub rail: &'static str,
}

/// Takes a title off Continue watching or listening, provided by the app
/// root: it clears the resume position, reloads the screen and offers an
/// Undo (051 FR-401).
#[derive(Clone, Copy)]
pub struct RemoveResume(pub EventHandler<ResumeRemoval>);

/// The last watched mark the server stored, `(item, played)`, provided by
/// the app root: a grid that does not reload with the screen shows it on
/// its tile (V1160).
#[derive(Clone, Copy)]
pub struct StoredMark(pub Signal<Option<(ItemRef, bool)>>);

/// Marks an item one of the viewer's favourites (`true`) or not, provided
/// by the app root: it stores the mark and reloads the screen. The name is
/// what a failure says it could not mark.
#[derive(Clone, Copy)]
pub struct MarkFavorite(pub EventHandler<(ItemRef, bool, String)>);

/// A button that marks `id` a favourite, or takes the mark off when
/// `favorite`. `aria-pressed` carries the state, so the label stays put and
/// nothing names the opposite action.
/// The word on a played tile's badge: a song is played, a book is read.
fn played_badge(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Audio => "Played",
        ItemKind::Book => "Read",
        _ => "Watched",
    }
}

/// Whether the screens show the device's library with no server (spec
/// 049): provided by the app root. Controls that need the server leave
/// themselves out while it is true.
#[derive(Clone, Copy)]
pub struct OfflineShown(pub Memo<bool>);

/// Whether the device's library is shown; false where no app root
/// provides it (a test, the older app).
pub fn offline_shown() -> bool {
    try_use_context::<OfflineShown>().is_some_and(|o| (o.0)())
}

#[component]
pub fn FavoriteToggle(
    id: ItemRef,
    favorite: bool,
    #[props(default)] name: String,
    /// The star alone, its word kept for screen readers: a round icon pill
    /// in an album page's row of pills (B1347/V1318).
    #[props(default)]
    icon: bool,
) -> Element {
    let mark = use_context::<MarkFavorite>();
    if offline_shown() {
        return rsx! {};
    }
    let star = if favorite { "\u{2605}" } else { "\u{2606}" };
    let class = match (favorite, icon) {
        (true, false) => "pharos-button pharos-button-secondary pharos-favorite on",
        (false, false) => "pharos-button pharos-button-secondary pharos-favorite",
        (true, true) => "pharos-button pharos-button-secondary pharos-favorite on is-icon",
        (false, true) => "pharos-button pharos-button-secondary pharos-favorite is-icon",
    };
    rsx! {
        button {
            r#type: "button",
            class,
            "data-key-action": "favorite",
            aria_pressed: if favorite { "true" } else { "false" },
            title: icon.then_some("Favourite"),
            onclick: move |_| mark.0.call((id, !favorite, name.clone())),
            span { aria_hidden: "true", "{star} " }
            span { class: "pharos-button-label", "Favourite" }
        }
    }
}

/// What a favourite mark that the server refused says.
pub fn favorite_failure_line(name: &str, favorite: bool, reason: &str) -> String {
    let what = if name.is_empty() { "this" } else { name };
    if favorite {
        format!("Couldn't add {what} to favourites: {reason}")
    } else {
        format!("Couldn't remove {what} from favourites: {reason}")
    }
}

/// Plays an item from 0 s whatever position was saved, provided by the app
/// root.
#[derive(Clone, Copy)]
pub struct PlayFromStart(pub EventHandler<ItemRef>);

/// A button that marks `id` watched, or unwatched when `played`. `what`
/// names a whole group it marks, such as "season". A song is played, not
/// watched (V752).
#[component]
pub fn WatchedToggle(
    id: ItemRef,
    played: bool,
    what: Option<String>,
    #[props(default)] listen: bool,
    #[props(default)] name: String,
    /// A tick alone, its words kept for screen readers and as its tooltip:
    /// a round icon pill in a title page's row of pills (B1353/V1324). A
    /// watched item's tick takes the accent, and `aria-pressed` says so.
    #[props(default)]
    icon: bool,
) -> Element {
    let mark = use_context::<MarkPlayed>();
    if offline_shown() {
        return rsx! {};
    }
    let state = match (listen, played) {
        (true, true) => "unplayed",
        (true, false) => "played",
        (false, true) => "unwatched",
        (false, false) => "watched",
    };
    let text = match what {
        Some(what) => format!("Mark {what} {state}"),
        None => format!("Mark {state}"),
    };
    if icon {
        return rsx! {
            button {
                r#type: "button",
                class: if played { "pharos-button pharos-button-secondary pharos-watched is-icon on" } else { "pharos-button pharos-button-secondary pharos-watched is-icon" },
                "data-key-action": "watched",
                aria_pressed: if played { "true" } else { "false" },
                title: "{text}",
                onclick: move |_| mark.0.call((id, !played, name.clone())),
                Icon { path: ICON_TICK }
                span { class: "pharos-button-label", "{text}" }
            }
        };
    }
    rsx! {
        button {
            r#type: "button",
            class: "pharos-button pharos-button-secondary",
            "data-key-action": "watched",
            onclick: move |_| mark.0.call((id, !played, name.clone())),
            "{text}"
        }
    }
}

/// A tick, for an icon-only watched mark.
pub const ICON_TICK: &str = "M9 16.2 4.8 12l-1.4 1.4L9 19 21 7l-1.4-1.4L9 16.2Z";
/// A play triangle, for a title page's Play and an episode row's.
pub const ICON_PLAY: &str =
    "M8 5.5v13a1 1 0 0 0 1.5.86l10.5-6.5a1 1 0 0 0 0-1.72L9.5 4.64A1 1 0 0 0 8 5.5Z";
/// Two people, for Watch together.
/// A tray with an arrow into it: save to this device.
pub const ICON_DOWNLOAD: &str = "M5 20h14v-2H5v2Zm14-9h-4V3H9v8H5l7 7 7-7Z";
pub const ICON_TOGETHER: &str = "M9 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8Zm7 0a3 3 0 1 0 0-6v6Zm-7 2c-4 0-7 2-7 4.5V20h14v-2.5C16 15 13 13 9 13Zm8 0c1.8.8 3 2.4 3 4.5V20h2v-2.5c0-2.2-2.2-4-5-4.5Z";

/// An `<a>` to a route. A plain click navigates in place; a modified click
/// (new tab, new window) is left to the browser. `current` marks the link to
/// the page already shown.
#[component]
pub fn Link(
    to: Route,
    class: Option<String>,
    #[props(default)] current: bool,
    #[props(default)] id: Option<String>,
    /// The key action that presses this link (spec 029), such as `play`.
    #[props(default)]
    key_action: Option<&'static str>,
    /// What the link does, for a screen reader and as its tooltip, when its
    /// text alone does not say.
    #[props(default)]
    label: Option<String>,
    /// A right click or long press on the link: a tile opens its menu
    /// (051 FR-402).
    #[props(default)]
    on_context_menu: Option<EventHandler<MouseEvent>>,
    /// A key pressed on the link: a tile opens its menu on the Menu key.
    #[props(default)]
    on_key: Option<EventHandler<KeyboardEvent>>,
    children: Element,
) -> Element {
    let nav = use_context::<Nav>();
    let href = to.path();
    rsx! {
        a {
            href: "{href}",
            class,
            id,
            "data-key-action": key_action,
            "aria-current": if current { "page" },
            "aria-label": label.clone(),
            title: label,
            onclick: move |evt: MouseEvent| {
                if evt.modifiers().is_empty() {
                    evt.prevent_default();
                    nav.0.call(to.clone());
                }
            },
            oncontextmenu: move |evt: MouseEvent| {
                if let Some(h) = on_context_menu {
                    h.call(evt);
                }
            },
            onkeydown: move |evt: KeyboardEvent| {
                if let Some(h) = on_key {
                    h.call(evt);
                }
            },
            {children}
        }
    }
}

/// The Pharos "Beam P" mark (assets/brand/README.md), drawn inline in the
/// theme's own colours: body and beam in the accent, the play button in
/// the accent's foreground, a pair every theme keeps legible (the warm
/// beacon of the standalone files would vanish on High Contrast's yellow).
/// Decorative: the heading beside it carries the name.
#[component]
pub fn BrandMark() -> Element {
    // Each mark owns its gradient: a shared id would resolve every beam to
    // the first mark on the page, and lose it if that one unmounts.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let beam = use_hook(|| {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("pharos-mark-beam-{n}")
    });
    rsx! {
        svg {
            class: "pharos-mark",
            view_box: "0 0 64 64",
            "aria-hidden": "true",
            defs {
                linearGradient {
                    id: "{beam}",
                    x1: "44",
                    x2: "64",
                    y1: "0",
                    y2: "0",
                    "gradientUnits": "userSpaceOnUse",
                    stop { class: "pharos-mark-glow", offset: "0", "stop-opacity": "0.9" }
                    stop { class: "pharos-mark-glow", offset: "1", "stop-opacity": "0" }
                }
            }
            path { d: BRAND_BEAM, fill: "url(#{beam})" }
            path { class: "pharos-mark-body", "fill-rule": "evenodd", d: BRAND_BODY }
            path { class: "pharos-mark-light", d: BRAND_PLAY }
        }
    }
}

const BRAND_BEAM: &str = "M44 22 64 12V36L44 30Z";
const BRAND_BODY: &str = "M12 10a4 4 0 0 1 4-4H32a20 20 0 0 1 0 40H24V56a4 4 0 0 1-4 4H16a4 4 0 0 1-4-4Z M26 16.5V35.5L42 26Z";
const BRAND_PLAY: &str = "M26 16.5V35.5L42 26Z";

/// The mark and the name, as the page heading.
#[component]
pub(super) fn Brand() -> Element {
    rsx! {
        h1 { class: "pharos-lockup", BrandMark {} span { "pharos" } }
    }
}

/// The frame around every signed-in screen: the bar, its search box, a
/// button per library and the trail to the page shown (outermost first).
#[component]
pub fn Shell(
    account: Element,
    search: Element,
    libraries: Vec<Item>,
    /// The library list could not be read, even on a second ask.
    #[props(default)]
    libraries_failed: bool,
    trail: Vec<Item>,
    /// This device is in a watch-together group: the Together link says so,
    /// as that page is where it is left from outside the player (B1361).
    #[props(default)]
    in_group: bool,
    children: Element,
) -> Element {
    let current = trail
        .first()
        .filter(|item| item.kind == ItemKind::Library)
        .map(|library| library.id);
    // Favourites and Together need the server (spec 049).
    let offline = offline_shown();
    // FR-704: first in the tab order, a way past the bar and the library
    // row. Not on the TV, whose remote moves between areas instead.
    let skip_link = !super::shell::current().remote_driven();
    rsx! {
        div { class: "pharos-app", "data-keys": "page",
            if skip_link {
                a {
                    class: "pharos-skip-link",
                    href: "#{MAIN_ID}",
                    onclick: move |e: MouseEvent| {
                        // In place, so the address keeps no fragment.
                        e.prevent_default();
                        platform::focus_by_id(MAIN_ID);
                    },
                    {super::page_focus::SKIP_LINK}
                }
            }
            header { class: "pharos-banner pharos-shell",
                div { class: "pharos-shell-bar",
                    Link { to: Route::Home, class: "pharos-brand", Brand {} }
                    nav { class: "pharos-shell-nav",
                        {search}
                        if !offline {
                            Link { to: Route::Favourites, "Favourites" }
                        }
                        if offline_store().is_some() || super::kept_video_view::shown_video_store().is_some() {
                            Link { to: Route::Downloads, "Downloads" }
                        }
                        if !offline {
                            if in_group {
                                Link {
                                    to: Route::Together,
                                    class: "pharos-together-link is-in-group",
                                    "Together"
                                    span { class: "pharos-in-group-dot", aria_hidden: "true" }
                                    span { class: "pharos-visually-hidden", " (you're in a group)" }
                                }
                            } else {
                                Link { to: Route::Together, "Together" }
                            }
                        }
                        {account}
                    }
                }
                if libraries_failed && libraries.is_empty() {
                    p { class: "pharos-muted pharos-library-nav-failed", role: "alert",
                        "Couldn't load your libraries. They come back when the connection does."
                    }
                }
                LibraryNav { libraries, current }
                Crumbs { trail }
            }
            main { id: MAIN_ID, class: "pharos-main", tabindex: "-1", {children} }
        }
    }
}

/// A button per library, in the home page's order.
#[component]
pub fn LibraryNav(libraries: Vec<Item>, current: Option<ItemRef>) -> Element {
    // The lit tab can sit past the edge of a phone's row, and a library's
    // grid has no heading of its own to say where it is (B1313).
    // The libraries can arrive after the trail, and a refresh can reorder,
    // rename or re-kind them (the kind sets a tab's place), so the row's
    // ids, names and kinds count as well as a new current library.
    let listed: Vec<_> = libraries
        .iter()
        .map(|library| (library.id, library.name.clone(), library.library_kind))
        .collect();
    use_effect(use_reactive!(|current, listed| {
        if current.is_some() && !listed.is_empty() {
            platform::reveal_across(".pharos-library-tab[aria-current='page']");
        }
    }));
    if libraries.is_empty() {
        return rsx! {};
    }
    let mut libraries = libraries;
    libraries.sort_by_key(|library| rail_rank(library.library_kind));
    rsx! {
        nav { class: "pharos-library-nav", aria_label: "Libraries",
            for library in libraries {
                Link {
                    key: "{library.id}",
                    to: Route::Browse(library.id),
                    class: "pharos-library-tab",
                    current: current == Some(library.id),
                    "{library.name}"
                }
            }
        }
    }
}

/// The way down to the page shown, each step a link back up to it. A lone
/// library needs no trail: its button already says where you are.
#[component]
pub fn Crumbs(trail: Vec<Item>) -> Element {
    if trail.len() < 2 {
        return rsx! {};
    }
    let last = trail.len() - 1;
    rsx! {
        nav { class: "pharos-crumbs", aria_label: "Breadcrumb",
            ol {
                for (i, item) in trail.into_iter().enumerate() {
                    li { key: "{item.id}",
                        if i == last {
                            span { "aria-current": "page", {display_name(&item)} }
                        } else {
                            Link { to: open_route(&item), {display_name(&item)} }
                        }
                    }
                }
            }
        }
    }
}

/// The id of the sign-in form's name field, which has the focus on arrival.
pub const SIGNIN_NAME: &str = "signin-name";

#[component]
pub fn SignInView(
    error: Option<String>,
    busy: bool,
    on_submit: EventHandler<(String, String)>,
    /// Another way in, under the form (the TV's Quick Connect code).
    #[props(default)]
    after: Option<Element>,
) -> Element {
    let mut name = use_signal(String::new);
    let mut password = use_signal(String::new);
    // The name field takes the focus on arrival, so a keyboard or a TV
    // remote types at once (B827).
    use_effect(|| platform::focus_by_id(SIGNIN_NAME));
    rsx! {
        div { class: "pharos-app",
            header { class: "pharos-banner", Brand {} }
            form {
                class: "pharos-login",
                id: "signin",
                onsubmit: move |evt: FormEvent| {
                    evt.prevent_default();
                    on_submit.call((name.read().clone(), password.read().clone()));
                },
                label {
                    "Name"
                    input {
                        id: SIGNIN_NAME,
                        name: "name",
                        autocomplete: "username",
                        autocapitalize: "none",
                        autocorrect: "off",
                        spellcheck: "false",
                        required: true,
                        value: "{name}",
                        oninput: move |e| name.set(e.value()),
                    }
                }
                label {
                    "Password"
                    input {
                        id: "signin-password",
                        name: "password",
                        r#type: "password",
                        autocomplete: "current-password",
                        value: "{password}",
                        oninput: move |e| password.set(e.value()),
                    }
                }
                if let Some(error) = error {
                    p { class: "pharos-error", role: "alert", "{error}" }
                }
                button { class: "pharos-button", r#type: "submit", disabled: busy,
                    if busy { "Signing in…" } else { "Sign in" }
                }
            }
            {after}
        }
    }
}

/// The address screen's field, which takes the focus on arrival.
pub const SERVER_ADDRESS_FIELD: &str = "server-address";

/// FR-901 (V1610) — the phone's and TV's first screen when the app knows no
/// server, and where Settings' "Change server" leads. Only an `https://`
/// address is taken; the check is `tv_page::usable_server`'s, run by the
/// caller, whose sentence comes back as `error`.
#[component]
pub fn ServerAddressView(
    error: Option<String>,
    /// What the field starts with: the current server when changing it.
    #[props(default)]
    current: String,
    on_submit: EventHandler<String>,
    /// Back to the server the app had, when changing it.
    #[props(default)]
    on_cancel: Option<EventHandler<()>>,
) -> Element {
    let mut address = use_signal(|| {
        if current.is_empty() {
            "https://".to_owned()
        } else {
            current.clone()
        }
    });
    use_effect(|| platform::focus_by_id(SERVER_ADDRESS_FIELD));
    rsx! {
        div { class: "pharos-app",
            header { class: "pharos-banner", Brand {} }
            form {
                class: "pharos-login",
                id: "server-address-form",
                onsubmit: move |evt: FormEvent| {
                    evt.prevent_default();
                    on_submit.call(address.read().clone());
                },
                h2 { "Your Pharos server" }
                p { class: "pharos-muted", "Enter the address you open Pharos at in a browser. It starts with https://." }
                label {
                    "Server address"
                    input {
                        id: SERVER_ADDRESS_FIELD,
                        name: "server",
                        r#type: "url",
                        inputmode: "url",
                        autocomplete: "url",
                        autocapitalize: "none",
                        autocorrect: "off",
                        spellcheck: "false",
                        required: true,
                        value: "{address}",
                        oninput: move |e| address.set(e.value()),
                    }
                }
                if let Some(error) = error {
                    p { class: "pharos-error", role: "alert", "{error}" }
                }
                button { class: "pharos-button", r#type: "submit", "Continue" }
                if let Some(cancel) = on_cancel {
                    button {
                        class: "pharos-button pharos-button-quiet",
                        r#type: "button",
                        onclick: move |_| cancel.call(()),
                        "Cancel"
                    }
                }
            }
        }
    }
}

/// A full-page state with no data to show: connecting, not enabled, an
/// error. `action` adds a retry button.
#[component]
pub fn StatusView(
    title: String,
    detail: String,
    action: Option<(String, EventHandler<()>)>,
    /// More under the action (the phone's and TV's Change server).
    #[props(default)]
    after: Option<Element>,
) -> Element {
    rsx! {
        div { class: "pharos-app",
            header { class: "pharos-banner", Brand {} }
            section { class: "pharos-status", role: "status",
                h2 { "{title}" }
                p { "{detail}" }
                if let Some((label, on_click)) = action {
                    button { class: "pharos-button", onclick: move |_| on_click.call(()), "{label}" }
                }
                if let Some(after) = after {
                    {after}
                }
            }
        }
    }
}

#[component]
pub fn Loading() -> Element {
    rsx! { p { class: "pharos-loading", role: "status", "Loading…" } }
}

/// The full player while its play is negotiated: the loading status and a
/// Back, since nothing else on screen leads out yet (038 FR-408, V1220).
#[component]
pub fn FirstLoad(on_back: EventHandler<()>) -> Element {
    rsx! {
        div { class: "pharos-watch-first-load",
            Loading {}
            button {
                class: "pharos-button pharos-watch-first-load-back",
                r#type: "button",
                onclick: move |_| on_back.call(()),
                "Back"
            }
        }
    }
}

/// The last screen's content under a cue that the next one is loading
/// (B822): dimmed, not clickable, `aria-busy`, and a "Loading…" status above
/// it. Not busy, the same wrapper lays nothing out (`display: contents`).
/// `children` keep their place in the tree either way (B1324/V1295): moving
/// them into a wrapper only while busy remounted the last screen, so a
/// library left for another replayed its arrival under the next one.
#[component]
pub fn Busy(busy: bool, children: Element) -> Element {
    rsx! {
        if busy {
            Loading {}
        }
        div {
            class: if busy { "pharos-screen-frame pharos-busy" } else { "pharos-screen-frame" },
            aria_busy: if busy { "true" },
            {children}
        }
    }
}

#[component]
pub fn ErrorNote(message: String) -> Element {
    rsx! { p { class: "pharos-error", role: "alert", "{message}" } }
}

/// Why a screen's load failed: a plain sentence for the viewer, and the raw
/// reason and trace id kept for the details line (B823).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadError {
    pub headline: String,
    /// The error as the client words it, `kind: reason`.
    pub raw: String,
    pub trace_id: Option<String>,
}

impl LoadError {
    pub fn from_client(e: &ClientError) -> Self {
        match e {
            ClientError::Api { kind, trace_id, .. } => Self::api(kind, e.to_string(), trace_id),
            ClientError::Rpc(_) => Self::transport(e.to_string()),
        }
    }

    /// The server answered with an `Error` of `kind`.
    fn api(kind: &str, raw: String, trace_id: &str) -> Self {
        let headline = match kind {
            "notFound" => "We couldn't find that. It may have been removed.",
            "notPermitted" => "You don't have access to that.",
            "revoked" => "Your session has ended. Sign in again.",
            "unavailable" => "The server can't answer right now. Try again in a moment.",
            _ => "Something went wrong loading this.",
        };
        Self {
            headline: headline.to_owned(),
            raw,
            trace_id: Some(trace_id.to_owned()).filter(|t| !t.is_empty()),
        }
    }

    /// The call never got an answer, or one this build cannot read.
    fn transport(raw: String) -> Self {
        let headline = if raw.contains("reload the page") {
            "Pharos has been updated. Reload the page."
        } else {
            "We couldn't reach the server. Check your connection and try again."
        };
        Self {
            headline: headline.to_owned(),
            raw,
            trace_id: None,
        }
    }

    /// The small details line: the raw reason, then the trace id to quote.
    pub fn details(&self) -> String {
        match &self.trace_id {
            Some(trace) => format!("Details: {} (trace {trace})", self.raw),
            None => format!("Details: {}", self.raw),
        }
    }
}

/// A screen that could not load: what happened in plain words, a "Try
/// again" that restarts the load, and the raw reason as small print (B823).
#[component]
pub fn LoadFailure(error: LoadError, on_retry: EventHandler<()>) -> Element {
    rsx! {
        div { class: "pharos-load-failure", role: "alert",
            p { class: "pharos-load-failure-title", "{error.headline}" }
            button {
                class: "pharos-button",
                r#type: "button",
                // A remote or keyboard lands on the way forward (TV, Quest).
                autofocus: true,
                onclick: move |_| on_retry.call(()),
                "Try again"
            }
            p { class: "pharos-load-failure-details", "{error.details()}" }
        }
    }
}

/// A line that says what just happened or failed, wherever the viewer is on
/// the page: fixed over the screen, an alert for a failure and a status
/// otherwise (B824).
#[component]
pub fn FlashNote(
    text: String,
    error: bool,
    /// The line offers an Undo (051 FR-401).
    #[props(default)]
    undo: bool,
    #[props(default)] on_undo: EventHandler<()>,
) -> Element {
    rsx! {
        p {
            class: if error { "pharos-flash pharos-flash-error" } else { "pharos-flash" },
            role: if error { "alert" } else { "status" },
            "{text}"
            if undo {
                " "
                button {
                    class: "pharos-button pharos-button-secondary pharos-flash-undo",
                    r#type: "button",
                    "data-key-action": "undo",
                    onclick: move |_| on_undo.call(()),
                    "Undo"
                }
            }
        }
    }
}

/// What a watched mark that the server refused says (B824).
pub fn mark_failure_line(name: &str, played: bool, reason: &str) -> String {
    let state = if played { "watched" } else { "unwatched" };
    if name.is_empty() {
        format!("Couldn't mark this {state}: {reason}")
    } else {
        format!("Couldn't mark {name} {state}: {reason}")
    }
}

/// The group ended: news, not an error, and the film plays on.
#[component]
pub fn GroupEndedNote(message: String) -> Element {
    rsx! {
        p { class: "pharos-status-note", role: "status", "{message}. You can keep watching." }
    }
}

/// Why a video is not playing: the plain-language headline the viewer reads,
/// the hint chosen by what kind of failure it was, and the raw reason and
/// trace id kept for the details line (B806, 038 FR-403/404).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayFailure {
    pub headline: &'static str,
    pub reason: String,
    /// Who can fix it: the connection, the server, the browser, the file.
    pub kind: FailureKind,
    /// Where a skip past the damage carries on from, when one is offered.
    pub skip_to_ms: Option<u64>,
    /// The server's trace id for a refusal, to quote in a report.
    pub trace_id: Option<String>,
}

impl PlayFailure {
    /// The stream broke while it played, for a reason of `kind`.
    pub fn stream(kind: FailureKind, reason: impl Into<String>) -> Self {
        Self {
            headline: "This video stopped playing.",
            reason: reason.into(),
            kind,
            skip_to_ms: None,
            trace_id: None,
        }
    }

    /// The stream broke on media that would not decode; `skip_to_ms` is
    /// where a skip past it lands, if one is offered.
    pub fn damaged(reason: impl Into<String>, skip_to_ms: Option<u64>) -> Self {
        Self {
            skip_to_ms,
            ..Self::stream(FailureKind::Damaged, reason)
        }
    }

    /// The video could not be started: the engine would not attach, the
    /// browser cannot play it, or the server refused the play.
    pub fn start(failure: StartFailure) -> Self {
        Self {
            headline: "This video could not be started.",
            reason: failure.reason,
            kind: failure.kind,
            skip_to_ms: None,
            trace_id: failure.trace_id,
        }
    }

    /// The line under the headline: what the viewer can do, by kind.
    pub fn hint(&self) -> &'static str {
        match (self.kind, self.skip_to_ms.is_some()) {
            (FailureKind::Damaged, true) => {
                "This part of the file looks damaged. Skip ahead to carry on past it."
            }
            (FailureKind::Damaged, false) => {
                "This part of the file looks damaged. Try again, or go back."
            }
            (FailureKind::Network, _) => {
                "Check your connection, then try again. Your place is kept."
            }
            (FailureKind::Server, _) => {
                "The server couldn't send this video. Try again, and report it if it keeps happening."
            }
            (FailureKind::Unplayable, _) => {
                "This browser can't play this video. Try another browser or device, or report it."
            }
        }
    }

    /// The small details line: the raw reason, then the trace id to quote.
    pub fn details(&self) -> String {
        match &self.trace_id {
            Some(trace) => format!("Details: {} (trace {trace})", self.reason),
            None => format!("Details: {}", self.reason),
        }
    }

    /// The breadcrumb a report from the panel carries.
    pub fn crumb(&self) -> String {
        format!(
            "playback failure kind={} headline={:?} {}",
            self.kind.label(),
            self.headline,
            self.details()
        )
    }

    /// The one line a compact window shows in place of the panel.
    pub fn line(&self) -> String {
        format!("{} {}", self.headline, self.reason)
    }
}

/// Why a play could not start, as the negotiation reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartFailure {
    pub kind: FailureKind,
    pub reason: String,
    pub trace_id: Option<String>,
}

impl StartFailure {
    pub fn new(kind: FailureKind, reason: impl Into<String>) -> Self {
        Self {
            kind,
            reason: reason.into(),
            trace_id: None,
        }
    }

    /// A failed call: the server's answer is the server's, with its trace
    /// id; a call that never got one is the network's.
    pub fn from_client(e: &ClientError) -> Self {
        match e {
            ClientError::Api { trace_id, .. } => Self {
                kind: FailureKind::Server,
                reason: e.to_string(),
                trace_id: Some(trace_id.clone()).filter(|t| !t.is_empty()),
            },
            ClientError::Rpc(_) => Self::new(FailureKind::Network, e.to_string()),
        }
    }
}

/// The reason alone, as a compact window's one line shows it.
impl std::fmt::Display for StartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// A playback failure over the picture: what happened in plain words, a way
/// to try again from the last position, a way out, a way to report it, and
/// the raw reason and trace id in a small details line (B806, 038 FR-403).
/// Puts the focus on the failure panel's leading button as it appears.
/// `autofocus` alone does not: a browser honours it only for the first
/// such element in a document that has no focus yet, and the panel comes
/// in over a player that holds it, so on the TV the remote stayed on the
/// player and could not reach the panel (B1600, V1623). Run from an effect,
/// after the render that drew the panel, by the panel's id: the leading
/// button is the panel's first (Skip to …, else Try again). A modal dialog
/// open over it ("Report a problem") keeps the focus: the panel waits for
/// it to close and takes the focus then, as the TV's dialogs give nothing
/// back on close. The outcome is read back from the page and logged, with
/// how long a dialog held it.
async fn take_failure_focus(button: &'static str) {
    let (mut waits, mut tries) = (0_u32, 0_u32);
    loop {
        // One step in the page: no focus while a dialog is open, so a
        // dialog that opens between two looks still keeps it.
        let outcome = platform::focus_first_unless(PLAYBACK_FAILURE_ID, MODAL_OPEN).await;
        let waited_ms = u64::from(waits) * u64::from(FAILURE_FOCUS_WAIT_MS);
        match outcome {
            FocusTry::Focused => {
                platform::info(&format!(
                    "pharos: playback failure focus to={button} outcome=focused waited_ms={waited_ms} tries={}",
                    tries.saturating_add(1)
                ));
                return;
            }
            FocusTry::DialogOpen => {
                if waits == 0 {
                    platform::info(&format!(
                        "pharos: playback failure focus to={button} outcome=waiting reason=dialog_open"
                    ));
                }
                waits = waits.saturating_add(1);
                platform::sleep_ms(FAILURE_FOCUS_WAIT_MS).await;
            }
            // The page may not have drawn the panel yet, or the look
            // failed: a few tries, a frame apart, never moving the focus.
            FocusTry::Missing => {
                tries = tries.saturating_add(1);
                if tries >= FAILURE_FOCUS_TRIES {
                    platform::warn(&format!(
                        "pharos: playback failure focus to={button} outcome=failed waited_ms={waited_ms} tries={tries} reason=not_focusable"
                    ));
                    return;
                }
                platform::sleep_ms(FAILURE_FOCUS_RETRY_MS).await;
            }
        }
    }
}

/// What one try at focusing a panel's first control found (B1600).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTry {
    /// The control took the focus.
    Focused,
    /// A modal dialog is open: nothing was focused.
    DialogOpen,
    /// No shown control, the focus did not stay, or the page did not
    /// answer: nothing was focused.
    Missing,
}

impl FocusTry {
    /// The page's answer to `platform::focus_first_unless`'s script; any
    /// other answer is `Missing`.
    pub fn from_page(answer: &str) -> Self {
        match answer {
            "focused" => Self::Focused,
            "dialog_open" => Self::DialogOpen,
            _ => Self::Missing,
        }
    }
}

/// How many times the panel tries to take the focus, and how far apart.
const FAILURE_FOCUS_TRIES: u32 = 5;
const FAILURE_FOCUS_RETRY_MS: u32 = 50;

/// The failure panel's id, which its focus on mount finds it by.
pub const PLAYBACK_FAILURE_ID: &str = "pharos-playback-failure";

/// How often a failure panel waiting on a dialog looks again.
const FAILURE_FOCUS_WAIT_MS: u32 = 250;

/// The selector a modal dialog open in the page matches.
pub const MODAL_OPEN: &str = "[aria-modal='true']";

#[component]
pub fn PlaybackFailure(
    failure: PlayFailure,
    on_retry: EventHandler<()>,
    on_back: EventHandler<()>,
    /// Carries on from `failure.skip_to_ms`; without it no skip is offered.
    #[props(default)]
    on_skip: Option<EventHandler<u64>>,
    /// Opens "Report a problem"; without it the button is not shown.
    #[props(default)]
    on_report: Option<EventHandler<()>>,
) -> Element {
    let skip = failure.skip_to_ms.zip(on_skip);
    // The way forward leads: Skip past damage when offered (B1160), else
    // Try again (B1364).
    let lead = if skip.is_some() { "skip" } else { "retry" };
    // Once, as the panel appears; the task goes with the panel.
    use_effect(move || {
        spawn(take_failure_focus(lead));
    });
    let retry_class = if skip.is_some() {
        "pharos-playback-failure-retry pharos-button is-on-video"
    } else {
        "pharos-playback-failure-retry pharos-button"
    };
    rsx! {
        div { id: PLAYBACK_FAILURE_ID, class: "pharos-playback-failure", role: "alert", "data-kind": failure.kind.label(),
            p { class: "pharos-playback-failure-title", "{failure.headline}" }
            p { class: "pharos-playback-failure-hint", "{failure.hint()}" }
            div { class: "pharos-playback-failure-actions",
                if let Some((to_ms, on_skip)) = skip {
                    button {
                        class: "pharos-playback-failure-skip pharos-button",
                        r#type: "button",
                        // Trying again only breaks at the same place.
                        autofocus: true,
                        onclick: move |_| on_skip.call(to_ms),
                        "Skip to {super::playback::clock(to_ms)}"
                    }
                }
                button {
                    class: "{retry_class}",
                    r#type: "button",
                    // A remote or keyboard lands on the way forward (TV, Quest).
                    autofocus: skip.is_none(),
                    onclick: move |_| on_retry.call(()),
                    "Try again"
                }
                button {
                    class: "pharos-playback-failure-back pharos-button is-on-video",
                    r#type: "button",
                    onclick: move |_| on_back.call(()),
                    "Back"
                }
                if let Some(on_report) = on_report {
                    button {
                        class: "pharos-playback-failure-report pharos-button is-on-video",
                        r#type: "button",
                        onclick: move |_| on_report.call(()),
                        "Report a problem"
                    }
                }
            }
            p { class: "pharos-playback-failure-details", "{failure.details()}" }
        }
    }
}

#[component]
pub fn HomeView(home: Home) -> Element {
    use_hook(|| std::rc::Rc::new(platform::rail_gestures()));
    use_context_provider(RailReach::default);
    let empty = home.rails.is_empty()
        && home.resume.is_empty()
        && home.listening.is_empty()
        && home.reading.is_empty()
        && home.next_up.is_empty();
    let admin = empty
        && try_use_context::<super::app::AccountMe>()
            .is_some_and(|me| me.me().is_some_and(|m| m.is_admin));
    let mut rails: Vec<&HomeRail> = home.rails.iter().collect();
    rails.sort_by_key(|rail| rail_rank(rail.library.library_kind));
    // Music to resume sits just before the music libraries.
    let music = rail_rank(Some(LibraryKind::Music));
    let split = rails.partition_point(|rail| rail_rank(rail.library.library_kind) < music);
    let (before_music, from_music) = rails.split_at(split);
    // Books to resume sit just before the book libraries.
    let books = rail_rank(Some(LibraryKind::Books));
    let split = from_music.partition_point(|rail| rail_rank(rail.library.library_kind) < books);
    let (music_rails, from_books) = from_music.split_at(split);
    // Each rail's place from the top, for its art (B1374).
    let next_up_row = usize::from(!home.resume.is_empty());
    let before_music_row = next_up_row + usize::from(!home.next_up.is_empty());
    let listening_row = before_music_row + before_music.len();
    let music_row = listening_row + usize::from(!home.listening.is_empty());
    let reading_row = music_row + music_rails.len();
    let books_row = reading_row + usize::from(!home.reading.is_empty());
    rsx! {
        div { class: "pharos-home",
            if empty {
                EmptyHome { admin }
            }
            if !home.resume.is_empty() {
                Rail { title: "Continue watching", items: home.resume.clone(), play: true, row: 0, menu_rail: TileRail::ContinueWatching }
            }
            if !home.next_up.is_empty() {
                Rail { title: "Next up", items: home.next_up.clone(), play: true, row: next_up_row, menu_rail: TileRail::NextUp }
            }
            for (at, rail) in before_music.iter().enumerate() {
                LibraryRail { key: "{rail.library.id}", rail: (*rail).clone(), row: before_music_row + at }
            }
            if !home.listening.is_empty() {
                Rail { title: "Continue listening", items: home.listening.clone(), row: listening_row, menu_rail: TileRail::ContinueListening }
            }
            for (at, rail) in music_rails.iter().enumerate() {
                LibraryRail { key: "{rail.library.id}", rail: (*rail).clone(), row: music_row + at }
            }
            if !home.reading.is_empty() {
                Rail { title: "Continue reading", items: home.reading.clone(), read: true, row: reading_row }
            }
            for (at, rail) in from_books.iter().enumerate() {
                LibraryRail { key: "{rail.library.id}", rail: (*rail).clone(), row: books_row + at }
            }
        }
    }
}

/// Home with nothing on it, worded for who is looking (FR-210, A18): an
/// admin is offered Manage's Libraries page, where libraries are added;
/// anyone else is told who can add one.
#[component]
fn EmptyHome(admin: bool) -> Element {
    let nav = try_use_context::<Nav>();
    rsx! {
        div { class: "pharos-empty pharos-empty-home",
            if admin {
                p { "Nothing here yet. Libraries are added in Manage, under Libraries." }
                if let Some(nav) = nav {
                    button {
                        class: "pharos-button",
                        r#type: "button",
                        onclick: move |_| super::manage::open_manage(nav, crate::views::AdminTab::Libraries),
                        "Add a library"
                    }
                }
            } else {
                p { "Nothing here yet. Ask whoever runs this server to add a library or to share one with you." }
            }
        }
    }
}

/// A library's newest items, titled with a link to the whole library.
#[component]
fn LibraryRail(rail: HomeRail, row: usize) -> Element {
    rsx! {
        Rail {
            title: rail.library.name.clone(),
            link: Route::Browse(rail.library.id),
            items: rail.latest.clone(),
            row,
            menu_rail: TileRail::Latest,
        }
    }
}

/// Where a library's rail sits on the home page: shows, films, music, books,
/// then mixed libraries. The server's order holds within one kind.
fn rail_rank(kind: Option<LibraryKind>) -> u8 {
    match kind {
        Some(LibraryKind::TvShows) => 0,
        Some(LibraryKind::Movies) => 1,
        Some(LibraryKind::Music) => 2,
        Some(LibraryKind::Books) => 3,
        Some(LibraryKind::Mixed) => 4,
        None => 5,
    }
}

/// A titled row of posters; `link` makes the title open the full listing.
#[component]
pub fn Rail(
    title: String,
    link: Option<Route>,
    items: Vec<Item>,
    /// Tiles open the reader, not the title page.
    #[props(default)]
    read: bool,
    /// Tiles play on a hold and open the title page on a press (B1340).
    #[props(default)]
    play: bool,
    /// Where the rail sits among the home page's rails, from the top.
    #[props(default)]
    row: Option<usize>,
    /// Which rail it is, for its tiles' menus (051 FR-402).
    #[props(default)]
    menu_rail: super::tile_menu::TileRail,
) -> Element {
    // How many tiles have their art, growing as the rail scrolls (B1374).
    let mut shown = use_signal(|| RAIL_FIRST_ART);
    let count = items.len();
    // On the home page a rail lower down draws no art until it, or the rail
    // above it, comes into view (B1374).
    let reach = try_use_context::<RailReach>();
    let near = match (reach, row) {
        (Some(r), Some(row)) => row < (r.rows)(),
        _ => true,
    };
    let mut watch = use_signal(|| None::<platform::SentinelWatch>);
    use_effect(use_reactive!(|row| {
        // A new row is a new pair of sections to watch.
        watch.set(None);
        let (Some(mut r), Some(row)) = (reach, row) else {
            return;
        };
        if row >= (r.rows)() {
            let mut reveal = move || {
                let want = row + 1;
                if *r.rows.peek() < want {
                    r.rows.set(want);
                }
            };
            // The rail above coming into view loads this one too, ahead
            // of it; its own coming into view covers a jump straight to it.
            let above = home_rail_id(row.saturating_sub(1));
            let own = home_rail_id(row);
            match platform::watch_sentinel(&[above.as_str(), own.as_str()], reveal) {
                Some(w) => watch.set(Some(w)),
                // Nothing can say when it comes into view: draw it now.
                None => reveal(),
            }
        }
    }));
    rsx! {
        section { class: "pharos-rail", id: row.map(home_rail_id),
            h2 { class: "pharos-rail-title",
                match link {
                    Some(to) => rsx! { Link { to, "{title}" } },
                    None => rsx! { "{title}" },
                }
            }
            ul { class: "pharos-rail-items",
                // Draw every tile the unscrolled rail shows, however wide it is.
                onmounted: move |e: MountedEvent| async move {
                    let (Ok(rect), Ok(size)) = (e.get_client_rect().await, e.get_scroll_size().await) else {
                        return;
                    };
                    let want = rail_art_reach(count, 0.0, rect.width() as i32, size.width as i32);
                    if want > *shown.peek() {
                        shown.set(want);
                    }
                },
                onscroll: move |evt: ScrollEvent| {
                    let want = rail_art_reach(
                        count,
                        evt.scroll_left(),
                        evt.client_width(),
                        evt.scroll_width(),
                    );
                    if want > *shown.peek() {
                        shown.set(want);
                    }
                },
                for (at, item) in items.into_iter().enumerate() {
                    li { key: "{item.id}", PosterTile { item: item.clone(), read, play, art: near && at < shown(), rail: menu_rail } }
                }
            }
        }
    }
}

/// Tiles a rail draws art for before its width is measured: a rail tile and
/// its gap are 10rem, so twelve span 1920 px. Once mounted, the rail draws
/// every tile its width shows plus [`RAIL_ART_AHEAD`]; the rest load as it
/// moves, instead of all at once with the page (B1374).
const RAIL_FIRST_ART: usize = 12;

/// Home rails that draw their art from the start; each one below draws its
/// art once the rail above it comes into view.
const RAIL_ROWS_AHEAD: usize = 2;

/// The element id of the home page's rail in `row`.
fn home_rail_id(row: usize) -> String {
    format!("pharos-home-rail-{row}")
}

/// How many of the home page's rails, from the top, draw their art (B1374).
#[derive(Clone, Copy)]
struct RailReach {
    rows: Signal<usize>,
}

impl Default for RailReach {
    fn default() -> Self {
        Self {
            rows: Signal::new(RAIL_ROWS_AHEAD),
        }
    }
}

/// Tiles past the right edge whose art loads ahead of a scroll reaching them.
const RAIL_ART_AHEAD: usize = 4;

/// How many of a rail's `count` tiles should have art once it is scrolled to
/// `left` (px), showing `width` of `total` px: those up to the right edge,
/// plus [`RAIL_ART_AHEAD`]. Tiles are one width, so the share of the scroll
/// width says how many are in or before the view.
fn rail_art_reach(count: usize, left: f64, width: i32, total: i32) -> usize {
    if total <= 0 {
        return count;
    }
    let right = (left + f64::from(width)).max(0.0) / f64::from(total);
    let reached = (right.min(1.0) * count as f64).ceil() as usize;
    (reached + RAIL_ART_AHEAD).min(count)
}

/// Where the shared search stands.
#[derive(Debug, Clone, PartialEq)]
pub enum Hits {
    /// Nothing asked yet: the box is blank.
    Idle,
    /// Text is typed and its matches are on the way (the debounce and the
    /// round trip), so "no matches" is not yet true (B826).
    Searching,
    /// The matches for the newest term; empty when nothing matched.
    Found(Page),
    Failed(String),
}

const SEARCH_INPUT: &str = "search-input";
const SEARCH_LIST: &str = "search-list";

/// The top bar's search box: matches from every library listed under it as
/// you type. `open` hides the list (Escape, a pick, focus gone) without
/// clearing the text; `active` is the match the arrow keys are on, and
/// `on_all` asks for every match, in the palette.
#[component]
pub fn SearchBox(
    text: String,
    hits: Hits,
    open: bool,
    active: Option<usize>,
    /// The placeholder, naming the palette's shortcut.
    hint: String,
    on_input: EventHandler<String>,
    on_key: EventHandler<KeyboardEvent>,
    on_open: EventHandler<()>,
    on_close: EventHandler<()>,
    on_all: EventHandler<()>,
) -> Element {
    let shown = open && !text.trim().is_empty() && hits != Hits::Idle;
    let active_id = active.filter(|_| shown).map(|at| option_id("search", at));
    rsx! {
        div { class: "pharos-search", role: "search",
            input {
                id: SEARCH_INPUT,
                r#type: "search",
                placeholder: "{hint}",
                autocomplete: "off",
                role: "combobox",
                "aria-label": "Search all libraries",
                "aria-autocomplete": "list",
                "aria-controls": SEARCH_LIST,
                "aria-expanded": if shown { "true" } else { "false" },
                "aria-activedescendant": active_id,
                value: "{text}",
                oninput: move |evt: FormEvent| on_input.call(evt.value()),
                onkeydown: move |evt| on_key.call(evt),
                onfocus: move |_| on_open.call(()),
                onblur: move |_| on_close.call(()),
            }
            if shown {
                div {
                    class: "pharos-search-pop",
                    // Keeps focus in the box, so its blur does not close the
                    // list before the click on a match lands.
                    onmousedown: move |evt: MouseEvent| evt.prevent_default(),
                    onclick: move |_| on_close.call(()),
                    match hits {
                        Hits::Idle => rsx! {},
                        Hits::Searching => rsx! {
                            p { class: "pharos-empty", role: "status", "Searching…" }
                        },
                        Hits::Failed(message) => rsx! { ErrorNote { message } },
                        Hits::Found(page) if page.items.is_empty() => rsx! {
                            p { class: "pharos-empty", role: "status", "No matches" }
                        },
                        Hits::Found(page) => rsx! {
                            ul { id: SEARCH_LIST, role: "listbox", "aria-label": "Matches",
                                for (at, item) in page.items.iter().take(SUGGEST_LIMIT).enumerate() {
                                    li {
                                        key: "{item.id}",
                                        id: option_id("search", at),
                                        role: "option",
                                        "aria-selected": if active == Some(at) { "true" } else { "false" },
                                        SearchHit { item: item.clone() }
                                    }
                                }
                            }
                            if page.total as usize > SUGGEST_LIMIT {
                                button {
                                    class: "pharos-search-all",
                                    onclick: move |_| on_all.call(()),
                                    "See all {page.total} matches"
                                }
                            }
                        },
                    }
                }
            }
        }
    }
}

/// The search page (FR-207): its box, then the matches grouped by kind,
/// with the cap stated when the server's page left matches out. The term is
/// in the URL, so Back from a match comes back here.
#[component]
pub fn FindView(text: String, hits: Hits, on_input: EventHandler<String>) -> Element {
    rsx! {
        section { class: "pharos-find",
            h2 { "Search" }
            input {
                id: FIND_INPUT,
                class: "pharos-find-input",
                r#type: "search",
                placeholder: "Films, shows, music, books, people",
                autocomplete: "off",
                "aria-label": "Search all libraries",
                value: "{text}",
                oninput: move |evt: FormEvent| on_input.call(evt.value()),
            }
            match hits {
                Hits::Idle => rsx! {
                    p { class: "pharos-empty", "Type to search every library." }
                },
                Hits::Searching => rsx! {
                    p { class: "pharos-empty", role: "status", "Searching…" }
                },
                Hits::Failed(message) => rsx! { ErrorNote { message } },
                Hits::Found(page) if page.items.is_empty() => rsx! {
                    p { class: "pharos-empty", role: "status", "No matches for \u{201c}{text.trim()}\u{201d}" }
                },
                Hits::Found(page) => rsx! {
                    if let Some(note) = find::cap_note(page.items.len(), page.total) {
                        p { class: "pharos-muted pharos-find-cap", role: "status", "{note}" }
                    }
                    for (heading, items) in find::grouped(&page.items) {
                        section { key: "{heading}", class: "pharos-find-group",
                            h3 { class: "pharos-section-title", "{heading} ({items.len()})" }
                            ul { class: "pharos-find-hits",
                                for item in items {
                                    li { key: "{item.id}", SearchHit { item } }
                                }
                            }
                        }
                    }
                },
            }
        }
    }
}

/// The search page's box, focused on arrival.
pub const FIND_INPUT: &str = "find-input";

fn option_id(list: &str, at: usize) -> String {
    format!("{list}-option-{at}")
}

pub const PALETTE_INPUT: &str = "palette-input";
const PALETTE_LIST: &str = "palette-list";

/// Scrolls the palette's list so its row `at` is in sight.
pub fn reveal_palette_row(at: usize) {
    platform::reveal(PALETTE_LIST, &option_id("palette", at));
}

/// The Ctrl+K / Cmd+K palette: a box over the page that goes anywhere,
/// listing `rows` under their group headings. `active` is the row Enter
/// opens; `failed` is a search that did not answer.
/// Holds the page behind a modal dialog inert while the calling component is
/// mounted, and gives the focus back to what opened it after (B825). `root`
/// selects the dialog's outermost element.
pub fn use_modal_hold(root: &'static str) {
    let hold =
        use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(platform::ModalHold::capture())));
    use_effect(move || hold.borrow_mut().engage(root));
}

#[component]
pub fn PaletteView(
    text: String,
    rows: Vec<Row>,
    active: Option<usize>,
    failed: Option<String>,
    /// A search for the typed text is on its way (B826).
    #[props(default)]
    searching: bool,
    on_input: EventHandler<String>,
    on_key: EventHandler<KeyboardEvent>,
    on_pick: EventHandler<()>,
    on_close: EventHandler<()>,
    on_command: EventHandler<super::palette::Command>,
) -> Element {
    let active_id = active.map(|at| option_id("palette", at));
    use_modal_hold(".pharos-palette");
    rsx! {
        div { class: "pharos-palette",
            div { class: "pharos-palette-backdrop", onclick: move |_| on_close.call(()) }
            div {
                class: "pharos-palette-box",
                role: "dialog",
                "aria-modal": "true",
                "aria-label": "Go to or search",
                // Esc closes from anywhere in the dialog, as its footer says,
                // not only from the input: Tab onto a result and Esc did
                // nothing (B839). The input handles its own Esc and stops it.
                onkeydown: move |evt: KeyboardEvent| {
                    if evt.key() == Key::Named(NamedKey::Escape) {
                        evt.prevent_default();
                        on_close.call(());
                    }
                },
                input {
                    id: PALETTE_INPUT,
                    r#type: "search",
                    placeholder: "Go to a page, or search every library",
                    autocomplete: "off",
                    role: "combobox",
                    "aria-label": "Go to or search",
                    "aria-autocomplete": "list",
                    "aria-controls": PALETTE_LIST,
                    "aria-expanded": "true",
                    "aria-activedescendant": active_id,
                    value: "{text}",
                    oninput: move |evt: FormEvent| on_input.call(evt.value()),
                    onkeydown: move |evt: KeyboardEvent| {
                        if evt.key() == Key::Named(NamedKey::Escape) {
                            evt.stop_propagation();
                        }
                        on_key.call(evt)
                    },
                }
                div {
                    id: PALETTE_LIST,
                    class: "pharos-palette-list",
                    role: "listbox",
                    "aria-label": "Places and matches",
                    onclick: move |_| on_pick.call(()),
                    for (group, members) in groups(&rows) {
                        ul { key: "{group}", role: "group", "aria-label": group,
                            li { class: "pharos-palette-group", role: "presentation", "{group}" }
                            for (at, row) in members {
                                li {
                                    key: "{at}",
                                    id: option_id("palette", at),
                                    role: "option",
                                    "aria-selected": if active == Some(at) { "true" } else { "false" },
                                    match row {
                                        Row::Place(place) => rsx! {
                                            Link { to: place.route.clone(), class: "pharos-search-hit",
                                                span { class: "pharos-search-text",
                                                    span { class: "pharos-search-name", "{place.label}" }
                                                    span { class: "pharos-muted", "{place.detail}" }
                                                }
                                            }
                                        },
                                        Row::Search(term) => {
                                            let again = term.clone();
                                            rsx! {
                                                // Searches again in place, so the list's click must not close it.
                                                button {
                                                    class: "pharos-search-hit pharos-palette-again",
                                                    r#type: "button",
                                                    onclick: move |evt: MouseEvent| {
                                                        evt.stop_propagation();
                                                        on_input.call(again.clone());
                                                    },
                                                    span { class: "pharos-search-text",
                                                        span { class: "pharos-search-name", "{term}" }
                                                        span { class: "pharos-muted", "Search" }
                                                    }
                                                }
                                            }
                                        }
                                        Row::Command(command) => rsx! {
                                            // Runs in place: the list's click would only close it.
                                            button {
                                                class: "pharos-search-hit pharos-palette-again",
                                                r#type: "button",
                                                onclick: move |evt: MouseEvent| {
                                                    evt.stop_propagation();
                                                    on_command.call(command);
                                                },
                                                span { class: "pharos-search-text",
                                                    span { class: "pharos-search-name", "{command.label()}" }
                                                    span { class: "pharos-muted", "{command.detail()}" }
                                                }
                                            }
                                        },
                                        Row::Recent(item) | Row::Title(item) => rsx! { SearchHit { item: item.clone() } },
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(message) = failed {
                    ErrorNote { message }
                } else if searching {
                    p { class: "pharos-empty", role: "status", "Searching…" }
                } else if rows.is_empty() {
                    p { class: "pharos-empty", role: "status", "No matches" }
                }
                p { class: "pharos-palette-keys pharos-muted",
                    "↑↓ to move · Enter to open · Esc to close"
                }
            }
        }
    }
}

/// `rows` cut into runs of one group, each row with its place in `rows`.
fn groups(rows: &[Row]) -> Vec<(&'static str, Vec<(usize, Row)>)> {
    let mut groups: Vec<(&'static str, Vec<(usize, Row)>)> = Vec::new();
    for (at, row) in rows.iter().enumerate() {
        match groups.last_mut() {
            Some((group, members)) if *group == row.group() => members.push((at, row.clone())),
            _ => groups.push((row.group(), vec![(at, row.clone())])),
        }
    }
    groups
}

/// One match in a search list: a thumbnail, the name, and what it is.
#[component]
fn SearchHit(item: Item) -> Element {
    // A season is named only by its number; say whose it is.
    let show = match item.kind {
        ItemKind::Season => item.series_name.clone(),
        _ => None,
    };
    let detail = std::iter::once(kind_name(item.kind).to_owned())
        .chain(show)
        .chain(sub_lines(&item))
        .collect::<Vec<_>>()
        .join(" · ");
    rsx! {
        Link { to: open_route(&item), class: "pharos-search-hit",
            match &item.image {
                Some(src) => rsx! { Art { src: src.clone(), sizes: "2.25rem", class: "pharos-search-thumb" } },
                None => rsx! { span { class: "pharos-search-thumb", "aria-hidden": "true", "{initial(&item.name)}" } },
            }
            span { class: "pharos-search-text",
                span { class: "pharos-search-name", "{item.name}" }
                span { class: "pharos-muted", "{detail}" }
            }
        }
    }
}

/// What an item is, in a word, for a search match.
fn kind_name(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Movie => "Film",
        ItemKind::Episode => "Episode",
        ItemKind::Audio => "Song",
        ItemKind::Book => "Book",
        ItemKind::Series => "Series",
        ItemKind::Season => "Season",
        ItemKind::Album => "Album",
        ItemKind::Artist => "Artist",
        ItemKind::Person => "Person",
        ItemKind::Collection => "Collection",
        ItemKind::Playlist => "Playlist",
        ItemKind::Channel => "Channel",
        ItemKind::Library => "Library",
        ItemKind::Other => "Item",
    }
}

/// Where a poster leads: a container opens its listing, anything else its
/// title page.
pub fn open_route(item: &Item) -> Route {
    match item.kind {
        ItemKind::Library
        | ItemKind::Series
        | ItemKind::Season
        | ItemKind::Album
        | ItemKind::Artist
        | ItemKind::Collection
        | ItemKind::Playlist => Route::Browse(item.id),
        ItemKind::Person => Route::Person(item.id),
        _ => Route::Title(item.id),
    }
}

#[component]
pub fn PosterTile(
    item: Item,
    /// Opens the reader, for a book part read.
    #[props(default)]
    read: bool,
    /// Plays on a hold (spec 038 FR-109, B1340): OK, a click or a tap opens
    /// the title page, and a held OK, button or finger plays.
    #[props(default)]
    play: bool,
    /// Draw the art; a rail leaves it out until it scrolls near (B1374).
    #[props(default = true)]
    art: bool,
    /// The rail the tile is on, for its menu (051 FR-402).
    #[props(default)]
    rail: TileRail,
) -> Element {
    let play = play && item.kind.playable();
    let nav = use_context::<Nav>();
    let mut hold = use_signal(TileHold::default);
    // 051 FR-402: the tile's menu, by right click or the Menu key; never
    // drawn on the tile itself (B1340).
    // Never a menu with nothing in it (a library or person tile, or a kind
    // this app does not know): it would hold no control to focus (CR).
    let queues = super::tile_menu::use_queues();
    let offered = super::tile_menu::use_menu_offered()
        && !read
        && !super::tile_menu::actions(&item, rail, queues).is_empty();
    let mut menu = use_signal(|| None::<MenuAt>);
    // Once its menu has been open the tile's arrival effect stays off: put
    // back on close, it would start again and the tile blink (CR #1618).
    let mut menu_seen = use_signal(|| false);
    let tile_id = super::tile_menu::tile_id(item.id, rail);
    let close_to = tile_id.clone();
    let close_menu = move |_| {
        menu.set(None);
        menu_seen.set(true);
        super::focus_after_render(close_to.clone());
    };
    let to = if read {
        Route::Read(item.id)
    } else {
        open_route(&item)
    };
    let watch = Route::Watch(item.id);
    let name = display_name(&item);
    let sub = sub_lines(&item);
    // The tile's own lines, so "Pilot" says which show and episode it is.
    let named = std::iter::once(name.as_str())
        .chain(sub.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(", ");
    let play_label = format!("Play {named}");
    let progress = progress_percent(&item);
    let rated = !ratings(item.kind, item.imdb_rating, item.critic_rating).is_empty();
    rsx! {
        Link { to, class: "pharos-poster", id: offered.then(|| tile_id.clone()),
            on_context_menu: move |evt: MouseEvent| {
                // A held finger plays rather than opening the link's menu;
                // on touch the tile's own menu is on the title page instead
                // (FR-403), so a long press on a tile that does not play
                // keeps the browser's.
                if hold.peek().touch {
                    if play {
                        evt.prevent_default();
                    }
                    return;
                }
                if offered {
                    evt.prevent_default();
                    let p = evt.client_coordinates();
                    menu.set(Some(MenuAt::Pointer(p.x, p.y)));
                }
            },
            on_key: move |evt: KeyboardEvent| {
                // The Menu key on a keyboard or a remote; Shift+F10 arrives
                // as a contextmenu event at the link's own place.
                if offered && evt.key() == Key::Named(NamedKey::ContextMenu) {
                    evt.prevent_default();
                    menu.set(Some(MenuAt::Key));
                }
            },
            // The whole tile takes the hold, its name and lines as well as
            // its art (B1341): the Link itself takes no handlers, so they
            // sit on this box, which draws nothing of its own.
            div { class: "pharos-poster-press",
                onpointerleave: move |_| if play { hold_release(hold) },
                onpointerdown: move |evt: PointerEvent| {
                    let touch = evt.pointer_type() != "mouse";
                    if (play || offered) && hold.peek().touch != touch {
                        hold.write().touch = touch;
                    }
                    if play && evt.is_primary() && evt.trigger_button() == Some(dioxus::html::input_data::MouseButton::Primary) {
                        hold_start(hold, nav, watch.clone(), evt.pointer_type());
                    }
                },
                onpointerup: move |_| if play { hold_release(hold) },
                onpointercancel: move |_| if play { hold_release(hold) },
                // The hold played: its click does not open the title page too.
                onclick: move |evt: MouseEvent| {
                    if play && hold.peek().fired {
                        evt.prevent_default();
                        evt.stop_propagation();
                        hold_clear(hold);
                    }
                },
                div { class: "pharos-poster-art",
                    onpointermove: move |evt| depth::tilt(&evt),
                    onpointerleave: move |evt| depth::untilt(&evt),
                    match &item.image {
                        Some(src) if art => rsx! { Art { src: src.clone(), sizes: POSTER_SIZES } },
                        Some(_) => rsx! {},
                        None => rsx! { ArtPlaceholder { kind: item.kind, name: item.name.clone() } },
                    }
                    if item.played {
                        span { class: "pharos-badge", {played_badge(item.kind)} }
                    }
                    if item.stereo.is_some() {
                        span { class: "pharos-badge pharos-badge-3d", title: "Has a 3D version", "3D" }
                    }
                    if item.damaged {
                        span { class: "pharos-badge pharos-badge-damaged", title: "The file is damaged", "Damaged" }
                    }
                    if let Some((short, long)) = new_children_label(&item) {
                        span { class: "pharos-badge pharos-badge-new", title: "{long}", "aria-label": "{long}", "{short}" }
                    }
                    if let Some(p) = progress {
                        div { class: "pharos-progress", style: "width: {p}%" }
                    }
                }
                span { class: "pharos-poster-name", title: "{name}", "{name}" }
                // Scores sit on the year line, off the art, where most posters
                // put their title (B1015, V974). Only films and series have them,
                // and their tiles have one sub line.
                if rated {
                    div { class: "pharos-poster-meta",
                        for line in sub {
                            span { class: "pharos-poster-sub", title: "{line}", "{line}" }
                        }
                        Ratings { kind: item.kind, imdb: item.imdb_rating, critic: item.critic_rating, tile: true }
                    }
                } else {
                    for line in sub {
                        span { class: "pharos-poster-sub", title: "{line}", "{line}" }
                    }
                }
            }
        }
        // What a held OK on the TV presses (tv_page::TILE_HOLD_JS); never
        // drawn, so neither the arrows nor Tab stop on it.
        if play {
            Link { to: Route::Watch(item.id), class: "pharos-poster-play", label: play_label, "Play" }
        }
        if let Some(at) = menu() {
            super::tile_menu::TileMenu { item: item.clone(), rail, at, on_close: close_menu }
        }
        if menu_seen() {
            span { class: "pharos-arrive-done", hidden: true }
        }
    }
}

/// How long a button or finger is held on a tile before it plays; the TV's
/// OK waits as long (`tv_page::TILE_HOLD_MS`).
const TILE_HOLD_MS: u32 = super::tv_page::TILE_HOLD_MS;

/// A pointer held on a tile that plays on a hold: which press it is (a
/// later press or a release makes an older wait moot), whether it is still
/// down, and whether it played.
#[derive(Clone, Copy, Default, PartialEq)]
struct TileHold {
    press: u64,
    down: bool,
    fired: bool,
    /// The last press on the tile was a finger or pen, whose long press
    /// opens the link's menu; a mouse's right click keeps it (B1340).
    touch: bool,
}

/// A press on a tile that plays on a hold: played if it is still down at
/// [`TILE_HOLD_MS`].
fn hold_start(mut hold: Signal<TileHold>, nav: Nav, watch: Route, via: String) {
    let press = hold.peek().press.wrapping_add(1);
    let touch = hold.peek().touch;
    hold.set(TileHold {
        press,
        down: true,
        fired: false,
        touch,
    });
    spawn(async move {
        platform::sleep_ms(TILE_HOLD_MS).await;
        if hold.peek().press != press || !hold.peek().down {
            return;
        }
        hold.write().fired = true;
        platform::info(&format!("pharos: tile hold verdict=play via={via}"));
        nav.0.call(watch);
    });
}

/// The press ended: a wait still running no longer plays.
fn hold_release(mut hold: Signal<TileHold>) {
    let h = *hold.peek();
    if h.down {
        hold.set(TileHold { down: false, ..h });
    }
}

/// The hold's click was swallowed; the next click opens the title page.
fn hold_clear(mut hold: Signal<TileHold>) {
    let h = *hold.peek();
    hold.set(TileHold { fired: false, ..h });
}

/// A latest rail's series or album tile with several new children: its
/// badge ("3 new") and the words it stands for ("3 new episodes"), spec 038
/// FR-106. `None` for any other tile.
pub fn new_children_label(item: &Item) -> Option<(String, String)> {
    let n = item.new_children;
    if n < 2 {
        return None;
    }
    let what = match item.kind {
        ItemKind::Series => "episodes",
        ItemKind::Album => "tracks",
        _ => return None,
    };
    Some((format!("{n} new"), format!("{n} new {what}")))
}

/// What stands where an item has no art: a song or album gets the music tile
/// (V751), anything else, a music video included, its initial.
#[component]
pub fn ArtPlaceholder(kind: ItemKind, name: String) -> Element {
    if matches!(kind, ItemKind::Audio | ItemKind::Album) {
        rsx! {
            div { class: "pharos-poster-placeholder pharos-art-song", aria_hidden: "true",
                span { class: "pharos-art-note", "♪" }
            }
        }
    } else {
        rsx! { div { class: "pharos-poster-placeholder", aria_hidden: "true", "{initial(&name)}" } }
    }
}

/// The id of a page's main action, focused when the page opens.
pub const MAIN_ACTION: &str = "pharos-main-action";

/// "Copy link" on a title page: this page's address, for another device or
/// person, and, where the viewer is part-way through, a link that opens the
/// player at that point (FR-107). The player offers the link at its time.
#[component]
fn CopyTitleLink(id: ItemRef, at_ms: Option<u64>) -> Element {
    // The TV and phone apps have no page address or clipboard to share.
    if !platform::can_copy_links() {
        return rsx! {};
    }
    let mut note = use_signal(|| None::<&'static str>);
    let copy = move |url: String, scope: &'static str| {
        spawn(async move {
            let copied = platform::copy_text(&url).await;
            platform::info(&format!(
                "pharos: link copy scope={scope} item={id} copied={copied}"
            ));
            note.set(Some(if copied {
                "Link copied"
            } else {
                "Could not copy the link"
            }));
        });
    };
    rsx! {
        button {
            class: "pharos-button pharos-button-secondary pharos-copy-link",
            r#type: "button",
            onclick: move |_| copy(super::watch_link::title_link(&platform::link_origin(), id), "title"),
            "Copy link"
        }
        if let Some(ms) = at_ms {
            button {
                class: "pharos-button pharos-button-secondary pharos-copy-link",
                r#type: "button",
                onclick: move |_| copy(super::watch_link::link(&platform::link_origin(), id, ms), "title_at"),
                "Copy link at {super::playback::clock(ms)}"
            }
        }
        if let Some(note) = note() {
            span { class: "pharos-muted", role: "status", "{note}" }
        }
    }
}

#[component]
pub fn TitleView(
    detail: Detail,
    /// The viewer asked to watch this item together, from this position.
    #[props(default)]
    on_watch_together: EventHandler<(ItemRef, u64)>,
    /// The viewer asked to play this part-watched item from the start.
    #[props(default)]
    on_play_from_start: EventHandler<ItemRef>,
    /// What the group's members have seen, when in one.
    #[props(default)]
    seen: Vec<MemberSeen>,
    /// The viewer is in a group: the together buttons move it here.
    #[props(default)]
    in_group: bool,
    /// The audio and subtitle pickers, under the actions.
    tracks: Option<Element>,
    /// The version chosen to play; empty is the primary.
    #[props(default)]
    version: String,
    /// Hears a new pick from the Version select.
    #[props(default)]
    on_version: Option<EventHandler<String>>,
    /// A book's Keep offline / Remove from device (browser only), or a
    /// video's Download control (where a video store is registered).
    #[props(default)]
    keep: Option<Element>,
    /// The page shows the device's copy with no server (spec 049): only
    /// what works without it is offered.
    #[props(default)]
    offline: bool,
) -> Element {
    use_ends_at_refresh();
    use_key_mode(Mode::Detail);
    use_arrival_focus(detail.item.id, MAIN_ACTION);
    let remove_resume = try_use_context::<RemoveResume>();
    let item = &detail.item;
    let group_rows = if seen.is_empty() {
        Vec::new()
    } else {
        vec![(String::new(), seen::rows(&seen, item.id))]
    };
    let facts: Vec<String> = [
        item.year.map(|y| y.to_string()),
        runtime(item.runtime_ms),
        episode_label(item),
        title_ends_at(&detail),
    ]
    .into_iter()
    .flatten()
    .collect();
    let facts = facts.join(" · ");
    let resume = progress_percent(item).is_some();
    let (cast, guests): (Vec<Credit>, Vec<Credit>) = detail
        .cast
        .iter()
        .cloned()
        .partition(|c| c.kind == CreditKind::Actor);
    let chosen = detail
        .versions
        .iter()
        .find(|v| v.id == version)
        .or(detail.versions.first());
    let version_facts = chosen.map(versions::version_facts).unwrap_or_default();
    // B1353/V1324: an episode's file facts sit under its still, where a
    // wide picture leaves room; a film's follow its overview.
    let facts_beside_art = item.kind == ItemKind::Episode;
    let version_list = (!version_facts.is_empty()).then(|| {
        rsx! {
            dl { class: "pharos-version-facts",
                for (label, value) in version_facts.iter() {
                    div {
                        dt { "{label}" }
                        dd { "{value}" }
                    }
                }
            }
        }
    });
    // A book's versions are its formats (V1391): picked the same way, named
    // by format, and its file facts already shown as the book's.
    let pick_version =
        !offline && (item.kind.playable() || detail.book.is_some()) && detail.versions.len() > 1;
    let version_list = version_list.filter(|_| detail.book.is_none());
    let pick_name = if detail.book.is_some() {
        "Format"
    } else {
        "Version"
    };
    let is_book = detail.book.is_some();
    let pick_label = move |v: &pharos_client::api::Version| {
        if is_book {
            versions::book_version_label(v)
        } else {
            versions::version_label(v)
        }
    };
    let book = detail
        .book
        .as_ref()
        .map(|b| reader::version_book(b, &detail.versions, &version));
    rsx! {
        article { class: "pharos-title", "data-kind": title_kind(item.kind),
            div { class: "pharos-title-art",
                match &item.image {
                    Some(src) => rsx! { Art { src: src.clone(), sizes: "16rem", lazy: false } },
                    None if item.kind == ItemKind::Audio => rsx! { ArtPlaceholder { kind: item.kind, name: item.name.clone() } },
                    None => rsx! {},
                }
                if facts_beside_art {
                    {version_list.clone()}
                }
            }
            div { class: "pharos-title-body",
                if let Some(series) = &item.series_name {
                    match (item.kind == ItemKind::Episode).then_some(item.parent).flatten() {
                        Some(season) => rsx! {
                            Link { to: Route::Browse(season), class: "pharos-title-up", "{series}" }
                        },
                        None => rsx! { p { class: "pharos-muted", "{series}" } },
                    }
                }
                h2 { {display_name(item)} }
                div { class: "pharos-title-facts",
                    if !facts.is_empty() {
                        p { class: "pharos-muted", "{facts}" }
                    }
                    Ratings { kind: item.kind, imdb: item.imdb_rating, critic: item.critic_rating, tile: false }
                }
                if let Some(damage) = detail.damage.clone() {
                    super::damage::DamageLine { damage }
                }
                div { class: "pharos-actions",
                    if item.kind.playable() {
                        Link {
                            to: Route::Watch(item.id),
                            class: "pharos-button",
                            id: MAIN_ACTION,
                            key_action: "play",
                            Icon { path: ICON_PLAY }
                            if resume { "Resume" } else { "Play" }
                        }
                    }
                    if let Some(book) = book.as_ref() {
                        match reader::book_action(book, detail.read_position.as_ref()) {
                            reader::BookAction::Read(label) => rsx! {
                                Link {
                                    to: Route::Read(item.id),
                                    class: "pharos-button",
                                    id: MAIN_ACTION,
                                    key_action: "play",
                                    "{label}"
                                }
                            },
                            reader::BookAction::Closed(line) => rsx! {
                                p { class: "pharos-reader-locked", "{line}" }
                            },
                        }
                        if !offline {
                            a {
                                class: "pharos-button pharos-button-secondary",
                                href: reader::version_href(item.id, &version),
                                download: "",
                                "Download"
                            }
                        }
                        if let Some(keep) = keep.clone() {
                            {keep}
                        }
                    }
                    if book.is_none() {
                        if let Some(keep) = keep.clone() {
                            {keep}
                        }
                    }
                    if item.kind.playable() && resume {
                        {
                            let id = item.id;
                            rsx! {
                                button {
                                    class: "pharos-button pharos-button-secondary",
                                    r#type: "button",
                                    "data-key-action": "restart",
                                    onclick: move |_| on_play_from_start.call(id),
                                    "Play from start"
                                }
                            }
                        }
                    }
                    // 051 FR-401/FR-403: the tile menu's Remove, here for
                    // touch, where a hold plays instead.
                    // The saved position, not a percentage: a title whose
                    // length is unknown still sits on the rail (CR).
                    if item.kind.playable() && !item.played && item.position_ms > 0 && !offline {
                        if let Some(RemoveResume(remove)) = remove_resume {
                            {
                                let removal = ResumeRemoval {
                                    id: item.id,
                                    kind: item.kind,
                                    name: display_name(item),
                                    position_ms: item.position_ms,
                                    rail: if item.kind == ItemKind::Audio { "continue_listening" } else { "continue_watching" },
                                };
                                let text = if item.kind == ItemKind::Audio { "Remove from Continue listening" } else { "Remove from Continue watching" };
                                rsx! {
                                    button {
                                        class: "pharos-button pharos-button-secondary",
                                        r#type: "button",
                                        "data-key-action": "remove-resume",
                                        onclick: move |_| {
                                            platform::info(&format!(
                                                "pharos: ui_action=title.remove_resume item={} kind={:?} rail={}",
                                                removal.id, removal.kind, removal.rail
                                            ));
                                            remove.call(removal.clone());
                                        },
                                        "{text}"
                                    }
                                }
                            }
                        }
                    }
                    if can_watch_together(item.kind) && !offline {
                        for (label, from, class, key_action) in together_starts(item, in_group) {
                            {
                                let id = item.id;
                                rsx! {
                                    button {
                                        class: "{class}",
                                        r#type: "button",
                                        "data-key-action": key_action,
                                        onclick: move |_| on_watch_together.call((id, from)),
                                        Icon { path: ICON_TOGETHER }
                                        "{label}"
                                    }
                                }
                            }
                        }
                    }
                    if matches!(open_route(item), Route::Browse(_)) {
                        Link { to: Route::Browse(item.id), class: "pharos-button", "Open" }
                    }
                    if video_kind(item.kind) && !offline {
                        QueueButtons {
                            name: display_name(item),
                            tracks: vec![item.clone()],
                            album: None,
                            kind: QueueTarget::VideoPage,
                        }
                    }
                    if video_kind(item.kind) && !offline {
                        // B1474/V1456: the file itself, for a player like
                        // VLC when there will be no signal.
                        a {
                            class: "pharos-button pharos-button-secondary pharos-download-file is-icon",
                            href: reader::version_href(item.id, &version),
                            download: "",
                            title: "Download file",
                            Icon { path: ICON_DOWNLOAD }
                            span { class: "pharos-button-label", "Download file" }
                        }
                    }
                    if item.kind.playable() && !offline {
                        CopyTitleLink { id: item.id, at_ms: saved_link_at(item) }
                    }
                    if item.kind.playable() && !offline {
                        WatchedToggle {
                            id: item.id,
                            played: item.played,
                            listen: item.kind == ItemKind::Audio,
                            name: display_name(item),
                            icon: video_kind(item.kind),
                        }
                    }
                    if item.kind.playable() && !offline {
                        FavoriteToggle { id: item.id, favorite: item.favorite, name: display_name(item), icon: video_kind(item.kind) }
                    }
                }
                if pick_version || tracks.is_some() {
                    div { class: "pharos-title-picks",
                        if pick_version {
                            label { class: "pharos-filter pharos-version-pick",
                                span { aria_hidden: "true", "{pick_name}" }
                                select {
                                    aria_label: "{pick_name}",
                                    value: "{version}",
                                    onchange: move |e| {
                                        if let Some(h) = on_version {
                                            h.call(e.value());
                                        }
                                    },
                                    for v in detail.versions.iter() {
                                        option {
                                            value: "{v.id}",
                                            selected: v.id == version,
                                            {pick_label(v)}
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(tracks) = tracks {
                            {tracks}
                        }
                    }
                }
                InThisGroup { rows: group_rows }
                if !detail.overview.is_empty() {
                    p { class: "pharos-overview", "{detail.overview}" }
                }
                if !detail.genres.is_empty() {
                    p { class: "pharos-muted", "{detail.genres.join(\", \")}" }
                }
                if !facts_beside_art {
                    {version_list}
                }
            }
        }
        if !cast.is_empty() {
            CastRail { title: "Cast".to_string(), cast }
        }
        if !guests.is_empty() {
            CastRail { title: "Guest stars".to_string(), cast: guests }
        }
        ExtrasRail { extras: detail.extras.clone() }
    }
}

/// FR-906 — the word a tile names an extra's kind by.
pub fn extra_kind_word(kind: ExtraKind) -> &'static str {
    match kind {
        ExtraKind::Trailer => "Trailer",
        ExtraKind::Featurette => "Featurette",
        ExtraKind::BehindTheScenes => "Behind the scenes",
        ExtraKind::DeletedScene => "Deleted scene",
        ExtraKind::Interview => "Interview",
        ExtraKind::Scene => "Scene",
        ExtraKind::Short => "Short",
        ExtraKind::Other => "Extra",
    }
}

/// FR-906 — an extra as its tile shows it: its kind before its name, unless
/// the name is only the kind (`Trailer`).
pub fn extra_tiles(extras: &[Extra]) -> Vec<Item> {
    extras
        .iter()
        .map(|e| {
            let word = extra_kind_word(e.kind);
            let mut item = e.item.clone();
            if !item.name.eq_ignore_ascii_case(word) {
                item.name = format!("{word}: {}", item.name);
            }
            item
        })
        .collect()
}

/// FR-906 — a film's or show's extras, under its page: a press opens the
/// extra's page, a hold plays it, as on any rail.
#[component]
pub fn ExtrasRail(extras: Vec<Extra>) -> Element {
    // Only Home installs the mouse and wheel gestures rails scroll by, and
    // drops them when it unmounts, so a title page's rail holds its own
    // (before the empty return: hooks run in the same order every render).
    use_hook(|| std::rc::Rc::new(platform::rail_gestures()));
    if extras.is_empty() {
        return rsx! {};
    }
    rsx! {
        div { class: "pharos-extras",
            Rail { title: "Extras".to_string(), items: extra_tiles(&extras), play: true }
        }
    }
}

/// A title page's kind, for its layout: an episode's wide still takes a
/// wider art column than a poster (B1353).
fn title_kind(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Episode => "episode",
        ItemKind::Movie => "movie",
        ItemKind::Book => "book",
        ItemKind::Audio => "audio",
        _ => "other",
    }
}

/// A row of the people in a title: photo (or initials), name, and the
/// character they play. A plain `<img>`, not [`Art`]: the portrait route
/// serves the provider's bytes as they are, with no resizing or AVIF.
#[component]
fn CastRail(title: String, cast: Vec<Credit>) -> Element {
    rsx! {
        section { class: "pharos-cast", aria_label: "{title}",
            h3 { "{title}" }
            ul { class: "pharos-cast-list",
                for (i, c) in cast.into_iter().enumerate() {
                    li { key: "{i}", class: "pharos-cast-member",
                        match c.person {
                            Some(id) => rsx! {
                                Link { to: Route::Person(id), class: "pharos-cast-link", CastFace { credit: c.clone() } }
                            },
                            // A server older than schemaVersion 28 names no one to open.
                            None => rsx! { CastFace { credit: c.clone() } },
                        }
                    }
                }
            }
        }
    }
}

/// A cast member's photo (or initials), name and character.
#[component]
fn CastFace(credit: Credit) -> Element {
    let c = credit;
    rsx! {
        match &c.image_url {
            Some(src) => rsx! { img { class: "pharos-cast-photo", src: platform::art_src(src), alt: "", loading: "lazy", decoding: "async" } },
            None => rsx! { div { class: "pharos-cast-photo pharos-cast-initials", aria_hidden: "true", "{initials(&c.name)}" } },
        }
        span { class: "pharos-cast-name", title: "{c.name}", "{c.name}" }
        if !c.character.is_empty() {
            span { class: "pharos-cast-character", title: "{c.character}", "{c.character}" }
        }
    }
}

/// One outside score for a title, as a chip shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rating {
    /// `imdb`, `fresh` or `rotten`: picks the chip's colour.
    pub source: &'static str,
    pub label: &'static str,
    pub value: String,
    /// The chip's tooltip, with the source spelled out.
    pub tooltip: String,
}

/// The Tomatometer at which Rotten Tomatoes calls a title fresh.
const FRESH_FROM: u16 = 60;

/// A film's or show's IMDb and Rotten Tomatoes scores, in that order,
/// whichever it has; nothing for any other kind, whose scores (an album's
/// critic score, an episode's show-level one) these chips would misname.
pub fn ratings(kind: ItemKind, imdb: Option<u16>, critic: Option<u16>) -> Vec<Rating> {
    if !matches!(kind, ItemKind::Movie | ItemKind::Series) {
        return Vec::new();
    }
    let imdb = imdb.map(|tenths| {
        let score = format!("{}.{}", tenths / 10, tenths % 10);
        Rating {
            source: "imdb",
            label: "IMDb",
            tooltip: format!("IMDb {score} out of 10"),
            value: score,
        }
    });
    let critics = critic.map(|percent| Rating {
        source: if percent >= FRESH_FROM {
            "fresh"
        } else {
            "rotten"
        },
        label: "RT",
        value: format!("{percent}%"),
        tooltip: format!("Rotten Tomatoes {percent}%"),
    });
    imdb.into_iter().chain(critics).collect()
}

/// A title's outside scores as chips; nothing when it has none. A tile's
/// chips are hidden from assistive tech so they stay out of the link's name.
#[component]
pub fn Ratings(kind: ItemKind, imdb: Option<u16>, critic: Option<u16>, tile: bool) -> Element {
    let ratings = ratings(kind, imdb, critic);
    if ratings.is_empty() {
        return rsx! {};
    }
    let (class, hidden) = match tile {
        true => ("pharos-ratings pharos-ratings-tile", Some("true")),
        false => ("pharos-ratings", None),
    };
    rsx! {
        ul { class, aria_label: "Ratings", "aria-hidden": hidden,
            for r in ratings {
                li { class: "pharos-rating pharos-rating-{r.source}", title: "{r.tooltip}",
                    span { class: "pharos-rating-source", "{r.label}" }
                    " {r.value}"
                }
            }
        }
    }
}

fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default()
}

/// "1h 42m", "48m"; nothing for an item with no runtime (a book, a folder).
pub fn runtime(ms: u64) -> Option<String> {
    let minutes = ms / 60_000;
    match (minutes / 60, minutes % 60) {
        (0, 0) => None,
        (0, m) => Some(format!("{m}m")),
        (h, 0) => Some(format!("{h}h")),
        (h, m) => Some(format!("{h}h {m}m")),
    }
}

/// "S1 · E3" for an episode with its numbers.
pub fn episode_label(item: &Item) -> Option<String> {
    match (item.kind, item.season, item.episode) {
        (ItemKind::Episode, Some(s), Some(e)) => Some(format!("S{s} · E{e}")),
        (ItemKind::Episode, None, Some(e)) => Some(format!("E{e}")),
        _ => None,
    }
}

/// The name to show for an item. An episode the library knows no title
/// for is often stored under its show's name or its file name, which the
/// tile already shows beneath; it reads "Episode 7" instead.
pub fn display_name(item: &Item) -> String {
    if item.kind == ItemKind::Episode && is_placeholder_episode_name(item) {
        return match item.episode {
            Some(e) => format!("Episode {e}"),
            None => "Episode".to_owned(),
        };
    }
    item.name.clone()
}

/// An item's name for the tab title: an episode's carries its show's.
pub fn page_name(item: &Item) -> String {
    match (&item.kind, &item.series_name) {
        (ItemKind::Episode, Some(series)) => format!("{} · {series}", display_name(item)),
        _ => display_name(item),
    }
}

/// Empty, the show's own name, or a file name with an `S01E02` in it; the
/// server's `apply_enrichment` replaces the same stand-ins.
pub fn is_placeholder_episode_name(item: &Item) -> bool {
    let fold = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let name = fold(&item.name);
    name.is_empty()
        || item.series_name.as_deref().is_some_and(|s| fold(s) == name)
        || has_season_episode_token(&item.name)
}

/// `S01E02` / `s1e2` at a word start, as a release or Sonarr file name has.
fn has_season_episode_token(name: &str) -> bool {
    let b = name.as_bytes();
    (0..b.len()).any(|i| {
        let starts_word = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
        if !starts_word || !b[i].eq_ignore_ascii_case(&b's') {
            return false;
        }
        let s = digits(i + 1);
        let e_at = i + 1 + s;
        s > 0 && b.get(e_at).is_some_and(|c| c.eq_ignore_ascii_case(&b'e')) && digits(e_at + 1) > 0
    })
}

/// The lines under a poster's name: an episode's series, then its numbers,
/// each on its own line so a long series name cannot hide the numbers. A
/// song names its artist, or its year when the file has no artist tag (V750).
/// An audiobook names its author and how long it is (ADR-0132).
fn sub_lines(item: &Item) -> Vec<String> {
    match item.kind {
        ItemKind::Episode => [item.series_name.clone(), episode_label(item)]
            .into_iter()
            .flatten()
            .collect(),
        ItemKind::Album if item.audiobook => [item.artist.clone(), runtime(item.runtime_ms)]
            .into_iter()
            .flatten()
            .collect(),
        ItemKind::Audio if item.artist.is_some() => item.artist.clone().into_iter().collect(),
        _ => item.year.map(|y| y.to_string()).into_iter().collect(),
    }
}

/// The player's heading: the show's name over "S1 · E22 · Title" for an
/// episode, a film's name over its year. An episode with only a stand-in
/// name drops it, since the numbers already say "E22".
pub fn watch_heading(item: &Item) -> (String, Option<String>) {
    match (item.kind, &item.series_name) {
        (ItemKind::Episode, Some(series)) => {
            let name = (!is_placeholder_episode_name(item)).then(|| item.name.clone());
            let line: Vec<String> = [episode_label(item), name].into_iter().flatten().collect();
            (series.clone(), (!line.is_empty()).then(|| line.join(" · ")))
        }
        (ItemKind::Episode, None) => (display_name(item), episode_label(item)),
        _ => (display_name(item), item.year.map(|y| y.to_string())),
    }
}

/// When a film or episode would end if played now, from where Play starts.
fn title_ends_at(detail: &Detail) -> Option<String> {
    let item = &detail.item;
    if !matches!(item.kind, ItemKind::Movie | ItemKind::Episode) {
        return None;
    }
    let from = start_ms(item.position_ms, item.played);
    ends_at(left_to_watch(&detail.segments, from, item.runtime_ms))
}

/// How often an "Ends at" estimate is worked out again when nothing else
/// redraws it, as on a title page or in a paused player.
#[cfg(all(feature = "web", target_arch = "wasm32"))]
const ENDS_AT_REFRESH_MS: u32 = 30_000;

/// Redraws the calling component every [`ENDS_AT_REFRESH_MS`], so an
/// "Ends at" it shows keeps up with the clock.
pub fn use_ends_at_refresh() {
    let tick = use_signal(|| 0u32);
    // The host's sleep returns at once, so this would spin there.
    #[cfg(all(feature = "web", target_arch = "wasm32"))]
    use_future(move || async move {
        let mut tick = tick;
        loop {
            platform::sleep_ms(ENDS_AT_REFRESH_MS).await;
            let next = tick.peek().wrapping_add(1);
            tick.set(next);
        }
    });
    tick();
}

/// "Ends at 10:42 PM": the local time `left` runs out if watched from now.
pub fn ends_at(left: Option<Left>) -> Option<String> {
    let left = left?;
    let time = platform::local_time(platform::wall_clock_ms() + left.ms as f64)?;
    Some(ends_at_label(&time, left.before_credits))
}

/// The title page's ways to start a group on `item`, or, `in_group`, to
/// move the viewer's group to it (014 US10): label, start position and
/// button class. A part-watched title starts where the viewer left off, or
/// over (B556/V466).
fn together_starts(
    item: &Item,
    in_group: bool,
) -> Vec<(&'static str, u64, &'static str, &'static str)> {
    let (resume, from_start, fresh) = if in_group {
        (
            "Resume for the group",
            "Play for the group from start",
            "Play for the group",
        )
    } else {
        (
            "Resume together",
            "Watch together from start",
            "Watch together",
        )
    };
    if progress_percent(item).is_some() {
        vec![
            (
                resume,
                start_ms(item.position_ms, item.played),
                "pharos-button pharos-button-secondary",
                "together",
            ),
            (
                from_start,
                0,
                "pharos-button pharos-button-secondary",
                "together-start",
            ),
        ]
    } else {
        vec![(
            fresh,
            0,
            "pharos-button pharos-button-secondary",
            "together",
        )]
    }
}

/// The saved place a "Copy link at" on the title page offers: an
/// unfinished item's position, a second in or more. Known whether or not the
/// runtime is (a percentage needs it; a link does not).
pub fn saved_link_at(item: &Item) -> Option<u64> {
    (!item.played && item.position_ms >= 1000).then_some(item.position_ms)
}

/// How far into an unfinished item the user is, 1–99.
pub fn progress_percent(item: &Item) -> Option<u64> {
    if item.played || item.position_ms == 0 || item.runtime_ms == 0 {
        return None;
    }
    Some((item.position_ms * 100 / item.runtime_ms).clamp(1, 99))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use pharos_client::api::{Book, BookFormat, ReadPosition};

    /// B1374 / V1344: an unscrolled rail reaches past its view by the
    /// look-ahead only, and scrolling extends it to the right edge plus that.
    #[test]
    fn a_rail_loads_art_up_to_its_right_edge_plus_the_look_ahead() {
        // 20 tiles over 4000 px, 1000 px shown: 5 tiles in view.
        assert_eq!(rail_art_reach(20, 0.0, 1000, 4000), 5 + RAIL_ART_AHEAD);
        assert_eq!(rail_art_reach(20, 2000.0, 1000, 4000), 15 + RAIL_ART_AHEAD);
        assert_eq!(
            rail_art_reach(20, 3000.0, 1000, 4000),
            20,
            "never past the end"
        );
        assert_eq!(
            rail_art_reach(20, 0.0, 1000, 0),
            20,
            "no layout yet: draw all"
        );
    }

    #[test]
    fn a_latest_group_says_how_many_children_are_new() {
        let with = |kind, n| Item {
            new_children: n,
            audiobook: false,
            ..item(kind)
        };
        assert_eq!(
            super::new_children_label(&with(ItemKind::Series, 3)),
            Some(("3 new".into(), "3 new episodes".into()))
        );
        assert_eq!(
            super::new_children_label(&with(ItemKind::Album, 12)),
            Some(("12 new".into(), "12 new tracks".into()))
        );
        assert_eq!(super::new_children_label(&with(ItemKind::Series, 1)), None);
        assert_eq!(super::new_children_label(&with(ItemKind::Series, 0)), None);
        assert_eq!(super::new_children_label(&with(ItemKind::Movie, 4)), None);
    }

    fn item(kind: ItemKind) -> Item {
        Item {
            id: ItemRef::Real(1),
            kind,
            name: "Name".into(),
            year: Some(2001),
            runtime_ms: 0,
            image: None,
            played: false,
            favorite: false,
            position_ms: 0,
            series_name: None,
            season: None,
            episode: None,
            parent: None,
            library_kind: None,
            imdb_rating: None,
            critic_rating: None,
            artist: None,
            stereo: None,
            damaged: false,
            new_children: 0,
            audiobook: false,
        }
    }

    #[test]
    fn the_player_heading_names_the_show_season_and_episode() {
        let episode = Item {
            name: "Future Enemies".into(),
            series_name: Some("Show AG".into()),
            season: Some(1),
            episode: Some(22),
            ..item(ItemKind::Episode)
        };
        assert_eq!(
            watch_heading(&episode),
            (
                "Show AG".to_owned(),
                Some("S1 · E22 · Future Enemies".to_owned())
            )
        );
        let stand_in = Item {
            name: "Show AG S01E22".into(),
            ..episode.clone()
        };
        assert_eq!(
            watch_heading(&stand_in),
            ("Show AG".to_owned(), Some("S1 · E22".to_owned()))
        );
        let no_show = Item {
            series_name: None,
            ..episode
        };
        assert_eq!(
            watch_heading(&no_show),
            ("Future Enemies".to_owned(), Some("S1 · E22".to_owned()))
        );
        let film = Item {
            name: "Film AU".into(),
            ..item(ItemKind::Movie)
        };
        assert_eq!(
            watch_heading(&film),
            ("Film AU".to_owned(), Some("2001".to_owned()))
        );
        let undated = Item { year: None, ..film };
        assert_eq!(watch_heading(&undated), ("Film AU".to_owned(), None));
    }

    /// FR-906: a title page lists its extras under "Extras", each tile
    /// naming its kind; a page with none draws no such row.
    #[test]
    fn a_title_lists_its_extras_by_kind() {
        let extra = |id, name: &str, kind| Extra {
            item: Item {
                id: ItemRef::Real(id),
                name: name.into(),
                ..item(ItemKind::Movie)
            },
            kind,
        };
        let extras = vec![
            extra(7, "Trailer", ExtraKind::Trailer),
            extra(8, "On set", ExtraKind::BehindTheScenes),
        ];
        let names: Vec<String> = extra_tiles(&extras).into_iter().map(|i| i.name).collect();
        assert_eq!(names, ["Trailer", "Behind the scenes: On set"]);

        let html = render({
            let extras = extras.clone();
            move || rsx! { ExtrasRail { extras: extras.clone() } }
        });
        assert!(html.contains("pharos-extras"), "{html}");
        assert!(html.contains("Extras"), "{html}");
        assert!(html.contains("Behind the scenes: On set"), "{html}");
        let none = render(|| rsx! { ExtrasRail { extras: Vec::new() } });
        assert!(!none.contains("pharos-extras"), "{none}");
    }

    /// FR-901 (V1610): the address screen starts at `https://`, or at the
    /// current server when changing it, shows a refusal as an alert, and
    /// offers Cancel only when there is a server to keep.
    #[test]
    fn the_address_screen_asks_for_an_https_address() {
        let first = render(|| rsx! { ServerAddressView { error: None, on_submit: |_| {} } });
        assert!(first.contains("value=\"https://\""), "{first}");
        assert!(first.contains("Server address"), "{first}");
        assert!(!first.contains("Cancel"), "{first}");
        assert!(!first.contains("role=\"alert\""), "{first}");

        let change = render(|| {
            rsx! {
                ServerAddressView {
                    error: Some("The address must start with https://".to_string()),
                    current: "https://media.example".to_string(),
                    on_submit: |_| {},
                    on_cancel: Some(EventHandler::new(|_| {})),
                }
            }
        });
        assert!(
            change.contains("value=\"https://media.example\""),
            "{change}"
        );
        assert!(
            change.contains("The address must start with https://"),
            "{change}"
        );
        assert!(change.contains("role=\"alert\""), "{change}");
        assert!(change.contains("Cancel"), "{change}");
    }

    #[test]
    fn a_title_in_a_group_says_who_has_seen_it() {
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: item(ItemKind::Movie),
            overview: String::new(),
            genres: Vec::new(),
            chapters: Vec::new(),
            audio_tracks: Vec::new(),
            subtitle_tracks: Vec::new(),
            trickplay: Vec::new(),
            segments: Vec::new(),
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: Vec::new(),
            damage: None,
        };
        let answer = vec![
            MemberSeen {
                member: pharos_client::group::GroupMember {
                    id: "a".into(),
                    name: "Ada".into(),
                    buffering: false,
                    own_tracks: false,
                },
                items: vec![seen::ItemSeen {
                    id: ItemRef::Real(1),
                    played: false,
                    position_pct: 40,
                    played_count: 0,
                    total_count: 0,
                }],
            },
            MemberSeen {
                member: pharos_client::group::GroupMember {
                    id: "b".into(),
                    name: "Bo".into(),
                    buffering: false,
                    own_tracks: false,
                },
                items: vec![],
            },
        ];
        let html = render({
            let detail = detail.clone();
            move || rsx! { TitleView { detail: detail.clone(), seen: answer.clone() } }
        });
        assert!(html.contains("In this group"), "{html}");
        assert!(html.contains("Ada") && html.contains("40%"), "{html}");
        assert!(html.contains("Bo") && html.contains("not seen"), "{html}");
        let alone = render(move || rsx! { TitleView { detail: detail.clone() } });
        assert!(!alone.contains("In this group"), "{alone}");
    }

    #[test]
    fn ratings_show_imdb_then_rotten_tomatoes() {
        assert!(ratings(ItemKind::Movie, None, None).is_empty());
        let r = ratings(ItemKind::Movie, Some(78), Some(92));
        assert_eq!(
            r.iter()
                .map(|r| (r.source, r.value.as_str()))
                .collect::<Vec<_>>(),
            [("imdb", "7.8"), ("fresh", "92%")]
        );
        assert_eq!(r[0].tooltip, "IMDb 7.8 out of 10");
        assert_eq!(r[1].tooltip, "Rotten Tomatoes 92%");
    }

    #[test]
    fn a_whole_imdb_score_keeps_its_tenth_and_59_percent_is_rotten() {
        let r = ratings(ItemKind::Series, Some(80), Some(59));
        assert_eq!(r[0].value, "8.0");
        assert_eq!(r[1].source, "rotten");
        assert_eq!(ratings(ItemKind::Series, None, Some(60))[0].source, "fresh");
    }

    #[test]
    fn only_films_and_shows_get_rating_chips() {
        for kind in [
            ItemKind::Episode,
            ItemKind::Album,
            ItemKind::Artist,
            ItemKind::Audio,
        ] {
            assert!(ratings(kind, Some(70), Some(70)).is_empty(), "{kind:?}");
        }
    }

    fn render(body: impl Fn() -> Element + 'static) -> String {
        let body: std::rc::Rc<dyn Fn() -> Element> = std::rc::Rc::new(body);
        let mut dom = VirtualDom::new_with_props(
            |body: std::rc::Rc<dyn Fn() -> Element>| {
                use_context_provider(|| Nav(EventHandler::new(|_: Route| {})));
                use_context_provider(|| {
                    MarkPlayed(EventHandler::new(|_: (ItemRef, bool, String)| {}))
                });
                use_context_provider(|| {
                    MarkFavorite(EventHandler::new(|_: (ItemRef, bool, String)| {}))
                });
                use_context_provider(|| RemoveResume(EventHandler::new(|_: ResumeRemoval| {})));
                body()
            },
            body,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    /// B806: a failure over the picture names what happened, offers Try
    /// again and Back, and keeps the raw reason as small print.
    #[test]
    fn a_playback_failure_offers_retry_back_and_the_raw_reason() {
        let html = render(|| {
            rsx! {
                PlaybackFailure {
                    failure: PlayFailure::stream(FailureKind::Network, "the stream failed (video segment 14: timeout)"),
                    on_retry: |_| {},
                    on_back: |_| {},
                }
            }
        });
        assert!(html.contains("This video stopped playing."), "{html}");
        assert!(
            html.contains("Try again") && html.contains(">Back<"),
            "{html}"
        );
        assert!(
            html.contains("Details: the stream failed (video segment 14: timeout)"),
            "{html}"
        );
        assert!(html.contains(r#"role="alert""#), "{html}");
    }

    /// B1600/V1623: the page's answer to a focus try maps to its outcome,
    /// and anything unknown (a failed eval) moved nothing.
    #[test]
    fn a_focus_try_reads_the_page_answer() {
        assert_eq!(FocusTry::from_page("focused"), FocusTry::Focused);
        assert_eq!(FocusTry::from_page("dialog_open"), FocusTry::DialogOpen);
        assert_eq!(FocusTry::from_page("missing"), FocusTry::Missing);
        assert_eq!(FocusTry::from_page(""), FocusTry::Missing);
    }

    /// B1600/V1623: the TV's player arrows reach the failure panel through
    /// `tv_page::PLAYER_CARDS`, which must name the class the panel is
    /// drawn with: it sits outside the player's own element, so a renamed
    /// class leaves its buttons out of the remote's reach again. Disarm
    /// check: rename the panel's class.
    #[test]
    fn the_failure_panel_is_a_card_the_tv_remote_reaches() {
        let html = render(|| {
            rsx! {
                PlaybackFailure {
                    failure: PlayFailure::stream(FailureKind::Server, "the stream failed"),
                    on_retry: |_| {},
                    on_back: |_| {},
                    on_report: |_| {},
                }
            }
        });
        let class = crate::native::tv_page::PLAYER_CARDS
            .strip_prefix('.')
            .expect("a class selector");
        assert!(html.contains(&format!(r#"class="{class}""#)), "{html}");
        assert!(!html.contains(r#"id="pharos-player""#), "{html}");
    }

    /// B1364/V1335: a playback failure leads with one primary button, the
    /// skip past damage when offered, else Try again; the rest are on-video
    /// buttons. Disarm check: give Try again the primary class always.
    #[test]
    fn a_playback_failure_has_one_primary_button() {
        let primary = |html: &str| -> Vec<String> {
            html.split("<button ")
                .skip(1)
                .filter_map(|b| b.split_once("class=\"")?.1.split('"').next())
                .filter(|c| c.contains("pharos-button") && !c.contains("is-on-video"))
                .map(str::to_owned)
                .collect()
        };
        let damaged = render(|| {
            rsx! {
                PlaybackFailure {
                    failure: PlayFailure::damaged("code 3", Some(615_000)),
                    on_retry: |_| {},
                    on_back: |_| {},
                    on_skip: |_| {},
                    on_report: |_| {},
                }
            }
        });
        assert_eq!(
            primary(&damaged),
            vec!["pharos-playback-failure-skip pharos-button".to_owned()],
            "{damaged}"
        );
        let network = render(|| {
            rsx! {
                PlaybackFailure {
                    failure: PlayFailure::stream(FailureKind::Network, "networkError"),
                    on_retry: |_| {},
                    on_back: |_| {},
                    on_report: |_| {},
                }
            }
        });
        assert_eq!(
            primary(&network),
            vec!["pharos-playback-failure-retry pharos-button".to_owned()],
            "{network}"
        );
    }

    /// B1160: media that would not decode offers a skip past it, first and
    /// focused, and says the file looks damaged rather than blaming the
    /// connection; a network failure offers no skip.
    #[test]
    fn a_decode_failure_offers_a_skip_past_the_damage() {
        let html = render(|| {
            rsx! {
                PlaybackFailure {
                    failure: PlayFailure::damaged("code 3", Some(615_000)),
                    on_retry: |_| {},
                    on_back: |_| {},
                    on_skip: |_| {},
                }
            }
        });
        assert!(html.contains("Skip to 10:15"), "{html}");
        assert!(html.contains("looks damaged"), "{html}");
        assert!(!html.contains("Check your connection"), "{html}");
        let skip = html.find("pharos-playback-failure-skip").unwrap();
        let retry = html.find("pharos-playback-failure-retry").unwrap();
        assert!(skip < retry, "the skip comes first: {html}");
        let network = render(|| {
            rsx! {
                PlaybackFailure {
                    failure: PlayFailure::stream(FailureKind::Network, "networkError"),
                    on_retry: |_| {},
                    on_back: |_| {},
                    on_skip: |_| {},
                }
            }
        });
        assert!(!network.contains("Skip to"), "{network}");
        assert!(network.contains("Check your connection"), "{network}");
        // No handler (music, a group): no skip, even with a target.
        let none = render(|| {
            rsx! {
                PlaybackFailure {
                    failure: PlayFailure::damaged("code 3", Some(615_000)),
                    on_retry: |_| {},
                    on_back: |_| {},
                }
            }
        });
        assert!(!none.contains("Skip to"), "{none}");
    }

    /// 038 FR-408, V1220: the full player's first load has a Back beside
    /// the loading status. Disarm check: without the button this fails.
    #[test]
    fn the_first_load_offers_back() {
        let html = render(|| rsx! { FirstLoad { on_back: |_| {} } });
        assert!(html.contains("Loading…"), "{html}");
        assert!(html.contains(">Back<"), "{html}");
    }

    /// B1413 / V1383: the first load stays unseen for a moment, as the
    /// player's spinner does, so a quick start never flashes its Back.
    #[test]
    fn the_first_load_shows_only_after_a_moment() {
        let css = include_str!("../../assets/pharos.css");
        let at = css
            .find(".pharos-watch-first-load {")
            .expect("first load rule");
        let rule = &css[at..at + css[at..].find('}').unwrap_or_default()];
        assert!(rule.contains("opacity: 0;"), "{rule}");
        assert!(
            rule.contains("animation: pharos-fade-in 180ms ease 300ms forwards;"),
            "{rule}"
        );
    }

    /// B822: the listing left on screen while the next one loads says so.
    #[test]
    fn a_screen_that_is_loading_the_next_one_is_dimmed_and_busy() {
        let busy = render(|| rsx! { Busy { busy: true, p { "old" } } });
        assert!(busy.contains(r#"aria-busy="true""#), "{busy}");
        assert!(
            busy.contains(r#"role="status""#) && busy.contains("Loading…"),
            "{busy}"
        );
        assert!(
            busy.contains("pharos-busy") && busy.contains("old"),
            "{busy}"
        );
        let idle = render(|| rsx! { Busy { busy: false, p { "old" } } });
        assert!(
            !idle.contains("pharos-busy")
                && !idle.contains("aria-busy")
                && !idle.contains("Loading"),
            "{idle}"
        );
        assert!(idle.contains("old"), "{idle}");
    }

    /// B1324/V1295: the screen under the busy cue is the same one, not a
    /// new mount: a library grid remounted there replayed its arrival.
    /// Disarm check: with the children moved into a wrapper only while
    /// busy, this counts three mounts.
    #[test]
    fn going_busy_and_back_keeps_the_screen_mounted() {
        use dioxus::dioxus_core::NoOpMutations;
        use std::cell::Cell;
        use std::rc::Rc;
        #[derive(Clone)]
        struct Mounts(Rc<Cell<u32>>);
        impl PartialEq for Mounts {
            fn eq(&self, other: &Self) -> bool {
                Rc::ptr_eq(&self.0, &other.0)
            }
        }
        #[component]
        fn Counted(mounts: Mounts) -> Element {
            use_hook(|| mounts.0.set(mounts.0.get() + 1));
            rsx! { p { "old" } }
        }
        #[component]
        fn Harness(mounts: Mounts, busy: Rc<Cell<bool>>) -> Element {
            rsx! {
                Busy { busy: busy.get(),
                    Counted { mounts: mounts.clone() }
                }
            }
        }
        let mounts = Mounts(Rc::new(Cell::new(0)));
        let busy = Rc::new(Cell::new(false));
        let mut dom = VirtualDom::new_with_props(
            Harness,
            HarnessProps {
                mounts: mounts.clone(),
                busy: busy.clone(),
            },
        );
        dom.rebuild_in_place();
        for now in [true, false] {
            busy.set(now);
            dom.mark_dirty(ScopeId::APP);
            dom.render_immediate(&mut NoOpMutations);
            let html = dioxus_ssr::render(&dom);
            assert_eq!(html.contains("aria-busy"), now, "{html}");
        }
        assert_eq!(mounts.0.get(), 1);
    }

    fn api_error(kind: &'static str, trace: &str) -> ClientError {
        ClientError::Api {
            kind,
            reason: "item 7".into(),
            trace_id: trace.into(),
        }
    }

    /// B823: the common failures read as sentences, the raw text is kept.
    #[test]
    fn load_failures_read_as_sentences_and_keep_the_raw_reason() {
        let missing = LoadError::from_client(&api_error("notFound", "abc123"));
        assert!(missing.headline.contains("couldn't find"), "{missing:?}");
        assert_eq!(
            missing.details(),
            "Details: notFound: item 7 (trace abc123)"
        );
        let denied = LoadError::from_client(&api_error("notPermitted", ""));
        assert!(denied.headline.contains("don't have access"));
        assert_eq!(denied.details(), "Details: notPermitted: item 7");
        let rpc = LoadError::transport("rpc: disconnected".into());
        assert!(rpc.headline.contains("reach the server"), "{rpc:?}");
        assert!(
            rpc.details().starts_with("Details: rpc"),
            "{}",
            rpc.details()
        );
        let kinds = [
            "notFound",
            "notPermitted",
            "revoked",
            "unavailable",
            "other",
        ];
        let headlines: std::collections::HashSet<_> = kinds
            .iter()
            .map(|k| LoadError::from_client(&api_error(k, "")).headline)
            .collect();
        assert_eq!(headlines.len(), kinds.len(), "every kind its own words");
    }

    #[test]
    fn a_failed_load_offers_try_again_and_the_details() {
        let error = LoadError::from_client(&api_error("unavailable", "t1"));
        let html = render(move || {
            rsx! { LoadFailure { error: error.clone(), on_retry: |_| {} } }
        });
        assert!(html.contains("Try again"), "{html}");
        assert!(html.contains(r#"role="alert""#), "{html}");
        assert!(
            html.contains("Details: unavailable: item 7 (trace t1)"),
            "{html}"
        );
    }

    /// B824: a failed mark names the item and the reason, and shows as an alert.
    #[test]
    fn a_failed_mark_names_the_item_and_the_reason() {
        assert_eq!(
            mark_failure_line("Pilot", true, "unavailable: db down"),
            "Couldn't mark Pilot watched: unavailable: db down"
        );
        assert_eq!(
            mark_failure_line("Pilot", false, "x"),
            "Couldn't mark Pilot unwatched: x"
        );
        assert_eq!(
            mark_failure_line("", true, "x"),
            "Couldn't mark this watched: x"
        );
        let html =
            render(|| rsx! { FlashNote { text: "Couldn't mark Pilot watched: x", error: true } });
        assert!(
            html.contains(r#"role="alert""#) && html.contains("Pilot"),
            "{html}"
        );
        let html = render(|| rsx! { FlashNote { text: "Saved", error: false } });
        assert!(html.contains(r#"role="status""#), "{html}");
    }

    #[test]
    fn a_group_that_ended_is_a_status_not_an_alert() {
        let html = render(|| rsx! { GroupEndedNote { message: "This group has ended" } });
        assert!(html.contains(r#"role="status""#), "{html}");
        assert!(
            !html.contains("pharos-error") && !html.contains("alert"),
            "{html}"
        );
        assert!(
            html.contains("This group has ended. You can keep watching."),
            "{html}"
        );
    }

    #[test]
    fn a_start_failure_reads_differently_from_a_broken_stream() {
        let start = PlayFailure::start(StartFailure::new(FailureKind::Unplayable, "no MSE"));
        assert_ne!(
            start.headline,
            PlayFailure::stream(FailureKind::Network, "x").headline
        );
        assert_eq!(start.line(), "This video could not be started. no MSE");
    }

    /// 038 FR-403, V1219: the hint follows the kind of failure, so a refusal
    /// or a codec the browser lacks is not blamed on the connection. Disarm
    /// check: with `hint` matching only on the skip, the server and browser
    /// lines read "Check your connection".
    #[test]
    fn the_failure_hint_names_who_can_fix_it() {
        let hint = |kind| PlayFailure::stream(kind, "x").hint();
        assert!(hint(FailureKind::Network).contains("connection"));
        assert!(hint(FailureKind::Server).contains("server"));
        assert!(hint(FailureKind::Unplayable).contains("browser"));
        assert!(hint(FailureKind::Damaged).contains("damaged"));
        let all = [
            FailureKind::Network,
            FailureKind::Server,
            FailureKind::Unplayable,
            FailureKind::Damaged,
        ];
        let distinct: std::collections::HashSet<_> = all.iter().map(|&k| hint(k)).collect();
        assert_eq!(distinct.len(), all.len());
    }

    /// 038 FR-404, V1216: a refused play shows the server's trace id small
    /// and the panel offers Report a problem; a panel without the handler
    /// has no button.
    #[test]
    fn a_refused_start_shows_its_trace_id_and_a_report_button() {
        let refused = ClientError::Api {
            kind: "unavailable",
            reason: "transcoder unavailable".to_owned(),
            trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".to_owned(),
        };
        let failure = PlayFailure::start(StartFailure::from_client(&refused));
        assert_eq!(failure.kind, FailureKind::Server);
        let html = render(move || {
            rsx! {
                PlaybackFailure {
                    failure: failure.clone(),
                    on_retry: |_| {},
                    on_back: |_| {},
                    on_report: |_| {},
                }
            }
        });
        assert!(
            html.contains("(trace 4bf92f3577b34da6a3ce929d0e0e4736)"),
            "{html}"
        );
        assert!(html.contains("Report a problem"), "{html}");
        assert!(html.contains(r#"data-kind="server""#), "{html}");
        let no_report = render(|| {
            rsx! {
                PlaybackFailure {
                    failure: PlayFailure::stream(FailureKind::Network, "x"),
                    on_retry: |_| {},
                    on_back: |_| {},
                }
            }
        });
        assert!(!no_report.contains("Report a problem"), "{no_report}");
    }

    /// The heading on `html`, open tag to close tag.
    fn heading(html: &str) -> &str {
        let start = html
            .find("<h1")
            .unwrap_or_else(|| panic!("no heading in {html}"));
        let end = html
            .find("</h1>")
            .unwrap_or_else(|| panic!("unclosed heading in {html}"));
        html.get(start..end).unwrap_or_default()
    }

    #[test]
    fn every_header_carries_the_brand_mark_and_name() {
        let pages = [
            (
                "sign-in",
                render(|| rsx! { SignInView { error: None, busy: false, on_submit: |_| {} } }),
            ),
            (
                "status",
                render(|| rsx! { StatusView { title: "Connecting", detail: "…", action: None } }),
            ),
            (
                "shell",
                render(
                    || rsx! { Shell { account: rsx! {}, search: rsx! {}, libraries: vec![], trail: vec![], p { "body" } } },
                ),
            ),
        ];
        for (page, html) in &pages {
            let h1 = heading(html);
            assert!(h1.contains(r#"class="pharos-mark""#), "{page}: {h1}");
            assert!(h1.contains(r#"aria-hidden="true""#), "{page}: {h1}");
            assert!(h1.contains("<span>pharos</span>"), "{page}: {h1}");
            // Themed by class, so no colour is baked in.
            assert!(h1.contains(r#"class="pharos-mark-body""#), "{page}: {h1}");
            assert!(!h1.contains("fill=\"#"), "{page}: {h1}");
        }
    }

    /// V1596 (FR-704): the skip link is the first thing in the frame, ahead
    /// of the bar, and names the page's main region.
    /// FR-704: the page-change focus passes over the kept last page's
    /// heading by `page_focus::RETAINED`, so the busy frame must carry it.
    #[test]
    fn a_kept_last_page_is_marked_for_the_page_focus_to_pass_over() {
        let busy = render(|| rsx! { Busy { busy: true, h2 { "Last library" } } });
        let selector = super::super::page_focus::RETAINED;
        let attribute = selector.trim_start_matches('[').trim_end_matches(']');
        assert!(busy.contains(attribute), "{busy}");
        let idle = render(|| rsx! { Busy { busy: false, h2 { "This library" } } });
        assert!(!idle.contains(attribute), "{idle}");
    }

    #[test]
    fn the_skip_link_comes_first_and_jumps_to_the_page() {
        let html = render(
            || rsx! { Shell { account: rsx! {}, search: rsx! {}, libraries: vec![], trail: vec![], p { "body" } } },
        );
        let link = html
            .find(r#"class="pharos-skip-link""#)
            .expect("a skip link");
        assert!(link < html.find("<header").expect("the bar"), "{html}");
        assert!(html.contains(r##"href="#pharos-main""##), "{html}");
        assert!(html.contains(">Skip to content</a>"), "{html}");
        let main = &html[html.find("<main").expect("a main region")..];
        assert!(
            main[..main.find('>').unwrap_or(0)].contains(r#"id="pharos-main""#),
            "{html}"
        );
    }

    #[test]
    fn two_marks_on_one_page_keep_their_own_beam() {
        let html = render(|| rsx! { BrandMark {} BrandMark {} });
        let ids: Vec<&str> = html
            .match_indices(r#"id="pharos-mark-beam-"#)
            .filter_map(|(at, _)| html.get(at + 4..).and_then(|r| r.split('"').next()))
            .collect();
        assert_eq!(ids.len(), 2, "{html}");
        assert_ne!(ids.first(), ids.last(), "{html}");
        for id in &ids {
            assert!(
                html.contains(&format!("url(#{id})")),
                "{id} unused in {html}"
            );
        }
    }

    /// The inline mark and the shipped files are one drawing.
    #[test]
    fn the_inline_mark_matches_the_shipped_svgs() {
        for (name, svg) in [
            ("mark.svg", include_str!("../../assets/brand/mark.svg")),
            (
                "favicon.svg",
                include_str!("../../assets/brand/favicon.svg"),
            ),
            ("logo.svg", include_str!("../../assets/brand/logo.svg")),
            (
                "logo-light.svg",
                include_str!("../../assets/brand/logo-light.svg"),
            ),
        ] {
            for d in [BRAND_BEAM, BRAND_BODY, BRAND_PLAY] {
                assert!(svg.contains(d), "{name} lacks {d}");
            }
        }
    }

    /// Every icon index.html and the manifest name ships in assets/brand,
    /// so the tab and home-screen icons never 404.
    #[test]
    fn every_linked_brand_file_exists() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/brand");
        let index = include_str!("../../index.html");
        let manifest = include_str!("../../assets/brand/manifest.webmanifest");
        let mut seen = 0;
        for text in [index, manifest] {
            for (at, _) in text.match_indices("/ui/assets/brand/") {
                let rest = text.get(at + "/ui/assets/brand/".len()..).unwrap_or("");
                let file: String = rest.chars().take_while(|c| *c != '"').collect();
                assert!(dir.join(&file).is_file(), "missing assets/brand/{file}");
                // The server indexes the bundle by lowercase key.
                assert_eq!(file, file.to_lowercase(), "{file}");
                seen += 1;
            }
        }
        assert!(seen >= 8, "only {seen} brand links found");
    }

    fn search_box(text: &str, hits: Hits, open: bool, active: Option<usize>) -> String {
        let text = text.to_owned();
        render(move || {
            rsx! {
                SearchBox {
                    text: text.clone(),
                    hits: hits.clone(),
                    open,
                    active,
                    hint: "Search (Ctrl+K)".to_owned(),
                    on_input: |_| {},
                    on_key: |_| {},
                    on_open: |_| {},
                    on_close: |_| {},
                    on_all: |_| {},
                }
            }
        })
    }

    fn found(count: u32) -> Hits {
        let items = (0..count)
            .map(|n| Item {
                id: ItemRef::Real(u64::from(n) + 1),
                name: format!("Match {n}"),
                ..item(ItemKind::Movie)
            })
            .collect();
        Hits::Found(Page {
            items,
            total: count,
            start: 0,
        })
    }

    #[test]
    fn the_shell_bar_holds_the_search_box() {
        let html = render(|| {
            rsx! {
                Shell {
                    account: rsx! {},
                    libraries: vec![],
                    trail: vec![],
                    search: rsx! { SearchBox {
                        text: String::new(),
                        hits: Hits::Idle,
                        open: false,
                        active: None,
                        hint: String::new(),
                        on_input: |_| {},
                        on_key: |_| {},
                        on_open: |_| {},
                        on_close: |_| {},
                        on_all: |_| {},
                    } },
                    p { "screen" }
                }
            }
        });
        let bar = html.split("</header>").next().unwrap_or_default();
        assert!(bar.contains(r#"role="search""#), "{html}");
        assert!(
            bar.contains(r#"aria-label="Search all libraries""#),
            "{html}"
        );
    }

    /// FR-207: the search page groups matches by kind and states the cap
    /// when the server's page left some out.
    #[test]
    fn the_search_page_groups_matches_and_states_the_cap() {
        let mut items = vec![
            Item {
                id: ItemRef::Real(1),
                name: "A Film".into(),
                ..item(ItemKind::Movie)
            },
            Item {
                id: ItemRef::Real(2),
                name: "A Song".into(),
                ..item(ItemKind::Audio)
            },
        ];
        items.push(Item {
            id: ItemRef::Real(3),
            name: "Another Film".into(),
            ..item(ItemKind::Movie)
        });
        let page = Page {
            items,
            total: 80,
            start: 0,
        };
        let html = render(move || {
            rsx! { FindView { text: "a".to_owned(), hits: Hits::Found(page.clone()), on_input: |_| {} } }
        });
        let films = html.find("Films (2)").expect("films heading");
        let songs = html.find("Songs (1)").expect("songs heading");
        assert!(films < songs, "{html}");
        assert!(html.contains("best 3 of 80 matches"), "{html}");
        let whole = render(move || {
            rsx! { FindView { text: "a".to_owned(), hits: found(2), on_input: |_| {} } }
        });
        assert!(!whole.contains("of 2 matches"), "{whole}");
        let none = render(move || {
            rsx! { FindView { text: "zz".to_owned(), hits: found(0), on_input: |_| {} } }
        });
        assert!(none.contains("No matches for"), "{none}");
    }

    /// FR-210: a library list that could not be read, even twice, is said.
    #[test]
    fn the_shell_says_when_the_libraries_could_not_load() {
        let shell = |failed: bool| {
            render(move || {
                rsx! {
                    Shell {
                        account: rsx! {},
                        search: rsx! {},
                        libraries: vec![],
                        libraries_failed: failed,
                        trail: vec![],
                        p { "screen" }
                    }
                }
            })
        };
        assert!(shell(true).contains("load your libraries"));
        assert!(!shell(false).contains("load your libraries"));
    }

    /// B1361 / V1332 — in a group, the bar's Together link says so, as the
    /// Together page is where the group is left from outside the player.
    #[test]
    fn the_shell_marks_together_while_in_a_group() {
        let shell = |in_group: bool| {
            render(move || {
                rsx! {
                    Shell {
                        account: rsx! {},
                        search: rsx! {},
                        libraries: vec![],
                        trail: vec![],
                        in_group,
                        p { "screen" }
                    }
                }
            })
        };
        let inside = shell(true);
        assert!(inside.contains("pharos-in-group-dot"), "{inside}");
        assert!(inside.contains("re in a group)"), "{inside}");
        let outside = shell(false);
        assert!(!outside.contains("pharos-in-group-dot"), "{outside}");
        assert!(outside.contains(">Together<"), "{outside}");
    }

    #[test]
    fn the_search_list_shows_the_first_matches_and_a_way_to_the_rest() {
        let html = search_box("match", found(9), true, Some(1));
        assert_eq!(
            html.matches(r#"role="option""#).count(),
            SUGGEST_LIMIT,
            "{html}"
        );
        assert!(html.contains("See all 9 matches"), "{html}");
        assert!(html.contains(r#"href="/ui/title/1""#), "{html}");
        assert!(html.contains("Film · 2001"), "{html}");
        assert!(
            html.contains(r#"aria-activedescendant="search-option-1""#),
            "{html}"
        );
        assert!(html.contains(r#"aria-expanded="true""#), "{html}");
    }

    #[test]
    fn the_search_list_stays_shut_until_there_is_something_to_show() {
        for (text, hits, open) in [
            ("match", found(3), false),
            ("", found(3), true),
            ("  ", found(3), true),
            ("match", Hits::Idle, true),
        ] {
            let html = search_box(text, hits, open, Some(0));
            assert!(
                !html.contains("pharos-search-pop"),
                "{text:?} {open}: {html}"
            );
            assert!(html.contains(r#"aria-expanded="false""#), "{html}");
            assert!(!html.contains("aria-activedescendant"), "{html}");
        }
    }

    #[test]
    fn the_search_list_offers_the_rest_only_when_there_are_more() {
        let html = search_box("match", found(3), true, None);
        assert!(!html.contains("See all"), "{html}");
        assert!(html.contains(r#"placeholder="Search (Ctrl+K)""#), "{html}");
    }

    #[test]
    fn the_palette_heads_each_group_and_marks_the_active_row() {
        use super::super::palette::{places, Row};
        let film = Item {
            name: "Alpha".into(),
            ..item(ItemKind::Movie)
        };
        let mut rows: Vec<Row> = places(&[], true).into_iter().map(Row::Place).collect();
        rows.push(Row::Title(film));
        let html = render(move || {
            rsx! {
                PaletteView {
                    text: "a".to_owned(),
                    rows: rows.clone(),
                    active: Some(1),
                    failed: None,
                    on_input: |_| {},
                    on_key: |_| {},
                    on_pick: |_| {},
                    on_close: |_| {},
                    on_command: |_| {},
                }
            }
        });
        assert!(html.contains(r#"role="dialog""#), "{html}");
        assert_eq!(html.matches("pharos-palette-group").count(), 2, "{html}");
        assert!(
            html.contains(">Go to<") && html.contains(">Titles<"),
            "{html}"
        );
        assert!(html.contains(r#"href="/ui/settings/appearance""#), "{html}");
        assert!(html.contains(r#"href="/ui/title/1""#), "{html}");
        assert!(
            html.contains(r#"aria-activedescendant="palette-option-1""#),
            "{html}"
        );
    }

    #[test]
    fn the_palette_shows_a_failed_search_as_an_alert_and_says_when_nothing_matched() {
        let palette = |failed: Option<String>| {
            render(move || {
                rsx! {
                    PaletteView {
                        text: "zzz".to_owned(),
                        rows: Vec::new(),
                        active: None,
                        failed: failed.clone(),
                        on_input: |_| {},
                        on_key: |_| {},
                        on_pick: |_| {},
                        on_close: |_| {},
                        on_command: |_| {},
                    }
                }
            })
        };
        let html = palette(Some("the server is busy".into()));
        assert!(html.contains(r#"role="alert""#), "{html}");
        assert!(html.contains("the server is busy"), "{html}");
        assert!(palette(None).contains("No matches"));
    }

    /// B826: while a search is on its way the boxes say so, not "No matches".
    #[test]
    fn a_search_on_its_way_says_searching_not_no_matches() {
        let html = search_box("zz", Hits::Searching, true, None);
        assert!(html.contains("Searching…"), "{html}");
        assert!(html.contains(r#"role="status""#), "{html}");
        assert!(!html.contains("No matches"), "{html}");
        let html = render(|| {
            rsx! {
                PaletteView {
                    text: "zz".to_owned(),
                    rows: Vec::new(),
                    active: None,
                    failed: None,
                    searching: true,
                    on_input: |_| {},
                    on_key: |_| {},
                    on_pick: |_| {},
                    on_close: |_| {},
                    on_command: |_| {},
                }
            }
        });
        assert!(html.contains("Searching…"), "{html}");
        assert!(!html.contains("No matches"), "{html}");
    }

    #[test]
    fn the_search_list_says_when_nothing_matched() {
        let html = search_box("zzz", found(0), true, None);
        assert!(html.contains("No matches"), "{html}");
        assert!(!html.contains(r#"role="option""#), "{html}");
    }

    #[test]
    fn sign_in_shows_the_form_and_any_error() {
        let html = render(|| rsx! { SignInView { error: None, busy: false, on_submit: |_| {} } });
        assert!(html.contains(r#"autocomplete="username""#), "{html}");
        assert!(html.contains(r#"type="password""#), "{html}");
        assert!(!html.contains("pharos-error"), "{html}");
        let html = render(|| {
            rsx! { SignInView { error: Some("Wrong name or password.".into()), busy: true, on_submit: |_| {} } }
        });
        assert!(html.contains("Wrong name or password."), "{html}");
        assert!(html.contains("Signing in…"), "{html}");
    }

    /// B827: the field that takes the focus on arrival is the name field.
    #[test]
    fn the_sign_in_focus_goes_to_the_name_field() {
        let html = render(|| rsx! { SignInView { error: None, busy: false, on_submit: |_| {} } });
        assert!(html.contains(&format!(r#"id="{SIGNIN_NAME}""#)), "{html}");
        assert_eq!(SIGNIN_NAME, "signin-name");
    }

    /// A phone keyboard would capitalise or "correct" the name, and the
    /// server then would not find the account.
    #[test]
    fn the_sign_in_name_is_left_as_typed() {
        let html = render(|| rsx! { SignInView { error: None, busy: false, on_submit: |_| {} } });
        let input = html
            .split("<input")
            .find(|i| i.contains(r#"id="signin-name""#))
            .unwrap_or_else(|| panic!("no name input in {html}"));
        for want in [
            r#"autocomplete="username""#,
            r#"autocapitalize="none""#,
            r#"autocorrect="off""#,
            r#"spellcheck="false""#,
        ] {
            assert!(input.contains(want), "missing {want} in {input}");
        }
    }

    #[test]
    fn a_status_page_says_what_is_wrong() {
        let html = render(|| {
            rsx! { StatusView { title: "Not enabled yet".to_string(), detail: "Turn it on.".to_string(), action: None } }
        });
        assert!(
            html.contains("Not enabled yet") && html.contains("Turn it on."),
            "{html}"
        );
        assert!(!html.contains("<button"), "{html}");
    }

    #[test]
    fn home_shows_each_rail_with_its_library_link() {
        let mut lib = item(ItemKind::Library);
        lib.id = ItemRef::Real(7);
        lib.name = "Films".into();
        let mut movie = item(ItemKind::Movie);
        movie.id = ItemRef::Real(42);
        movie.name = "Film BB".into();
        movie.runtime_ms = 1000;
        movie.position_ms = 250;
        let home = Home {
            reading: vec![],
            rails: vec![pharos_client::api::HomeRail {
                library: lib,
                latest: vec![movie.clone()],
            }],
            resume: vec![movie],
            listening: vec![],
            next_up: vec![],
        };
        let html = render(move || rsx! { HomeView { home: home.clone() } });
        assert!(html.contains("Continue watching"), "{html}");
        assert!(!html.contains("Continue listening"), "{html}");
        assert!(!html.contains("Next up"), "{html}");
        assert!(
            html.contains(r#"href="/ui/browse/7""#) && html.contains("Films"),
            "{html}"
        );
        assert!(
            html.contains(r#"href="/ui/title/42""#) && html.contains("Film BB"),
            "{html}"
        );
        assert!(html.contains("width: 25%"), "{html}");
    }

    #[test]
    fn home_rails_run_shows_films_listening_music_books_then_mixed() {
        let rail = |id: u64, name: &str, kind: Option<LibraryKind>| {
            let mut lib = item(ItemKind::Library);
            lib.id = ItemRef::Real(id);
            lib.name = name.into();
            lib.library_kind = kind;
            HomeRail {
                library: lib,
                latest: vec![],
            }
        };
        let mut next = item(ItemKind::Episode);
        next.id = ItemRef::Real(99);
        let mut song = item(ItemKind::Audio);
        song.id = ItemRef::Real(98);
        let mut book = item(ItemKind::Book);
        book.id = ItemRef::Real(97);
        let home = Home {
            reading: vec![book],
            rails: vec![
                rail(1, "Media", Some(LibraryKind::Mixed)),
                rail(2, "Books", Some(LibraryKind::Books)),
                rail(3, "Music", Some(LibraryKind::Music)),
                rail(4, "Movies", Some(LibraryKind::Movies)),
                rail(5, "TV Shows", Some(LibraryKind::TvShows)),
            ],
            resume: vec![item(ItemKind::Movie)],
            listening: vec![song],
            next_up: vec![next],
        };
        let html = render(move || rsx! { HomeView { home: home.clone() } });
        let at = |title: &str| {
            html.find(&format!(">{title}<"))
                .unwrap_or_else(|| panic!("no {title} in {html}"))
        };
        let order = [
            "Continue watching",
            "Next up",
            "TV Shows",
            "Movies",
            "Continue listening",
            "Music",
            "Continue reading",
            "Books",
            "Media",
        ];
        for pair in order.windows(2) {
            assert!(at(pair[0]) < at(pair[1]), "{} before {}", pair[0], pair[1]);
        }
        assert!(html.contains(r#"href="/ui/read/97""#), "{html}");
    }

    #[test]
    fn music_resumes_under_continue_listening_not_watching() {
        let mut song = item(ItemKind::Audio);
        song.id = ItemRef::Real(9);
        song.name = "Carefree".into();
        let home = Home {
            listening: vec![song],
            ..Home::default()
        };
        let html = render(move || rsx! { HomeView { home: home.clone() } });
        assert!(html.contains("Continue listening"), "{html}");
        assert!(html.contains("Carefree"), "{html}");
        assert!(!html.contains("Continue watching"), "{html}");
        assert!(!html.contains("Nothing here yet"), "{html}");
    }

    /// FR-210: an empty home tells a viewer who can add a library, and
    /// offers an admin Manage's Libraries page.
    #[test]
    fn an_empty_home_is_worded_for_who_is_looking() {
        let home = Home::default();
        let html = render(move || rsx! { HomeView { home: home.clone() } });
        assert!(html.contains("Ask whoever runs this server"), "{html}");
        assert!(!html.contains("Add a library"), "{html}");
        let admin = render(|| rsx! { EmptyHome { admin: true } });
        assert!(admin.contains("under Libraries"), "{admin}");
        assert!(admin.contains("Add a library"), "{admin}");
    }

    #[test]
    fn browse_lists_items_and_says_when_there_are_more() {
        let page = Page {
            items: vec![item(ItemKind::Series)],
            total: 3,
            start: 0,
        };
        let html = render(
            move || rsx! { crate::native::browse::GridView { title: "Shows".to_string(), page: page.clone(), library: false } },
        );
        assert!(html.contains(r#"href="/ui/browse/1""#), "{html}");
        assert!(html.contains("Showing 1 of 3."), "{html}");
    }

    /// B1374 / V1344: a long rail draws art for its first tiles only, and
    /// keeps the rest as art boxes with nothing to load.
    #[test]
    fn a_long_rail_loads_only_its_first_tiles_art() {
        let items: Vec<Item> = (0..20u64)
            .map(|n| {
                let mut movie = item(ItemKind::Movie);
                movie.id = ItemRef::Real(100 + n);
                movie.image = Some(format!("/Items/{n}/Images/Primary?tag=t"));
                movie
            })
            .collect();
        let html = render(move || rsx! { Rail { title: "Films", items: items.clone() } });
        assert_eq!(html.matches("<img").count(), RAIL_FIRST_ART, "{html}");
        assert_eq!(html.matches("pharos-poster-art").count(), 20, "{html}");
    }

    /// B1374 / V1344: home rails below the first two draw no art until they
    /// come into view.
    #[test]
    fn home_rails_past_the_first_two_wait_for_view_to_load_art() {
        let rail = |id: u64| {
            let mut lib = item(ItemKind::Library);
            lib.id = ItemRef::Real(id);
            lib.name = format!("Library {id}");
            lib.library_kind = Some(LibraryKind::Movies);
            let latest = (0..3u64)
                .map(|n| {
                    let mut movie = item(ItemKind::Movie);
                    movie.id = ItemRef::Real(id * 100 + n);
                    movie.image = Some(format!("/Items/{n}/Images/Primary?tag=t"));
                    movie
                })
                .collect();
            HomeRail {
                library: lib,
                latest,
            }
        };
        let home = Home {
            reading: vec![],
            rails: (1..=4).map(rail).collect(),
            resume: vec![],
            listening: vec![],
            next_up: vec![],
        };
        let html = render(move || rsx! { HomeView { home: home.clone() } });
        assert_eq!(html.matches("<img").count(), 2 * 3, "{html}");
        assert_eq!(html.matches("pharos-poster-art").count(), 4 * 3, "{html}");
    }

    /// Spec 022 US1 (V722): a 3D title is badged on its tile, a 2D one is not.
    #[test]
    fn a_3d_title_is_badged() {
        use pharos_client::api::Stereo;
        let mut movie = item(ItemKind::Movie);
        let flat = render({
            let movie = movie.clone();
            move || rsx! { PosterTile { item: movie.clone() } }
        });
        assert!(!flat.contains("pharos-badge-3d"), "{flat}");
        movie.stereo = Some(Stereo::HalfSideBySide);
        let tile = render(move || rsx! { PosterTile { item: movie.clone() } });
        assert!(
            tile.contains("pharos-badge-3d") && tile.contains(">3D<"),
            "{tile}"
        );
    }

    /// B940: a damaged file is badged on its tile and its title page says
    /// where it breaks, and the damaged copy is named in the version picker.
    #[test]
    fn a_damaged_title_is_badged_and_says_where() {
        use pharos_client::api::{Damage, DamageSpan, Version};
        let mut movie = item(ItemKind::Movie);
        let clean = render({
            let movie = movie.clone();
            move || rsx! { PosterTile { item: movie.clone() } }
        });
        assert!(!clean.contains("pharos-badge-damaged"), "{clean}");
        movie.damaged = true;
        let tile = render({
            let movie = movie.clone();
            move || rsx! { PosterTile { item: movie.clone() } }
        });
        assert!(
            tile.contains("pharos-badge-damaged") && tile.contains(">Damaged<"),
            "{tile}"
        );

        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: movie,
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: vec![
                Version {
                    primary: true,
                    height: 1080,
                    width: 1920,
                    damaged: true,
                    ..Default::default()
                },
                Version {
                    id: "copy".into(),
                    height: 720,
                    width: 1280,
                    ..Default::default()
                },
            ],
            damage: Some(Damage {
                verdict: "damaged".into(),
                reason: "invalid as first byte of an EBML number".into(),
                ranges: vec![DamageSpan {
                    start_ms: 600_000,
                    end_ms: 1_140_000,
                }],
                checked_at: None,
            }),
        };
        let html = render(move || rsx! { TitleView { detail: detail.clone() } });
        assert!(
            html.contains("This file is damaged at 10:00–19:00. Playback may skip or stop there."),
            "{html}"
        );
        assert!(
            html.contains(r#"title="invalid as first byte of an EBML number""#),
            "{html}"
        );
        assert!(html.contains(">1080p · Damaged</option>"), "{html}");
        assert!(html.contains(">720p</option>"), "{html}");
    }

    /// A detail with two copies of the item, the second one an admin sees
    /// the path of, for the B1353/B1356 layout tests.
    fn two_copies(kind: ItemKind) -> Detail {
        use pharos_client::api::Version;
        let copy = |id: &str, height: u32, path: &str| Version {
            id: id.into(),
            primary: id.is_empty(),
            width: height * 16 / 9,
            height,
            video_codec: "h264".into(),
            path: path.into(),
            ..Default::default()
        };
        let mut item = item(kind);
        item.critic_rating = Some(80);
        Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item,
            overview: "An overview.".into(),
            genres: vec!["Drama".into()],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: vec![
                copy("", 1080, "/media/a.mkv"),
                copy("b", 2160, "/media/b.mkv"),
            ],
            damage: None,
        }
    }

    /// The text of `html` from `from` up to the next `to` after it.
    fn between<'a>(html: &'a str, from: &str, to: &str) -> &'a str {
        let rest = html.split_once(from).map_or("", |(_, r)| r);
        rest.split_once(to).map_or(rest, |(inner, _)| inner)
    }

    /// The Download control rides the film's actions through the `keep`
    /// slot, and a title with no slot has none.
    #[test]
    fn a_films_keep_slot_draws_in_its_actions() {
        let detail = two_copies(ItemKind::Movie);
        let bare = detail.clone();
        let html = with_video_queue(move || {
            rsx! { TitleView { detail: detail.clone(), keep: rsx! { span { id: "keep-slot" } } } }
        });
        let actions = between(&html, r#"class="pharos-actions""#, "pharos-title-picks");
        assert!(actions.contains("keep-slot"), "{actions}");
        let html = with_video_queue(move || rsx! { TitleView { detail: bare.clone() } });
        assert!(!html.contains("keep-slot"), "{html}");
    }

    /// Spec 049 (V1486): offline, a film's page offers only what works with
    /// no server: Play and its keep slot stay; Watch together, the queue,
    /// the file download, the watched and favourite marks and the version
    /// picker go. Disarm check: drop `offline` from any one of those
    /// conditions and its label shows up again here.
    #[test]
    fn offline_a_films_page_offers_only_what_works_without_the_server() {
        let detail = two_copies(ItemKind::Movie);
        let html = with_video_queue(move || {
            rsx! { TitleView { detail: detail.clone(), offline: true, keep: rsx! { span { id: "keep-slot" } } } }
        });
        assert!(
            html.contains(">Play<") && html.contains("keep-slot"),
            "{html}"
        );
        for gone in [
            "Watch together",
            "pharos-queue-button",
            "Download file",
            "pharos-watched",
            "pharos-favorite",
            r#"aria-label="Version""#,
        ] {
            assert!(!html.contains(gone), "{gone} offered offline: {html}");
        }
    }

    /// Spec 049 (V1486): with the device's library shown, the watched and
    /// favourite marks leave themselves out wherever they are drawn (a
    /// series page, a track row), not only on a title page. Disarm check:
    /// drop the `offline_shown()` return from either toggle and its class
    /// shows up here.
    #[test]
    fn offline_the_marks_leave_themselves_out_everywhere() {
        let detail = two_copies(ItemKind::Movie);
        let html = with_video_queue(move || {
            let shown = use_memo(|| true);
            use_context_provider(|| OfflineShown(shown));
            rsx! { TitleView { detail: detail.clone() } }
        });
        assert!(html.contains(">Play<"), "{html}");
        for gone in ["pharos-watched", "pharos-favorite"] {
            assert!(!html.contains(gone), "{gone} offered offline: {html}");
        }
    }

    /// B1353/V1324: a film's page has one row of actions, Play first, then
    /// Watch together and round icon pills for Play next, Add to queue,
    /// Watched and Favourite, each keeping its words for screen readers;
    /// the version picker shares one row with the track pickers, after the
    /// actions; the ratings ride on the facts line. Disarm check: drawing
    /// WatchedToggle without `icon` fails the watched pill lookup.
    #[test]
    fn a_films_actions_are_one_row_of_pills_with_the_pickers_under_it() {
        let detail = two_copies(ItemKind::Movie);
        let html = with_video_queue(move || {
            rsx! { TitleView { detail: detail.clone(), tracks: rsx! { div { class: "pharos-title-tracks", "tracks" } } } }
        });
        let actions = between(&html, r#"class="pharos-actions""#, "pharos-title-picks");
        let play = actions.find(">Play<").expect("Play in the actions");
        let together = actions.find("Watch together").expect("Watch together");
        assert!(play < together, "{actions}");
        for label in ["Play Name next", "Add Name to the queue"] {
            assert!(
                actions.contains(&format!(r#"aria-label="{label}""#)),
                "{actions}"
            );
        }
        assert_eq!(
            actions
                .matches("pharos-queue-button pharos-button pharos-button-secondary is-icon")
                .count(),
            2,
            "{actions}"
        );
        assert!(
            actions.contains("pharos-watched is-icon")
                && actions.contains(r#"<span class="pharos-button-label">Mark watched</span>"#),
            "{actions}"
        );
        assert!(
            actions.contains("pharos-favorite is-icon")
                && actions.contains(r#"<span class="pharos-button-label">Favourite</span>"#),
            "{actions}"
        );
        let picks = between(&html, r#"class="pharos-title-picks""#, "pharos-overview");
        assert!(picks.contains(r#"aria-label="Version""#), "{picks}");
        assert!(picks.contains("tracks"), "{picks}");
        let facts = between(&html, r#"class="pharos-title-facts""#, "pharos-actions");
        assert!(facts.contains("pharos-ratings"), "{facts}");
    }

    /// B1474/V1456: a film's actions offer its file, of the version picked,
    /// as a download, so it can be played with no signal. Disarm check:
    /// dropping the link fails the lookup.
    #[test]
    fn a_films_actions_offer_its_file_as_a_download() {
        let detail = two_copies(ItemKind::Movie);
        let html = with_video_queue(move || {
            rsx! { TitleView { detail: detail.clone(), tracks: None, version: "b".to_string() } }
        });
        let actions = between(&html, r#"class="pharos-actions""#, "pharos-title-picks");
        let link = between(actions, "pharos-download-file", "</a>");
        assert!(
            link.contains(r#"href="/Items/"#) && link.contains("/Download?mediaSourceId="),
            "{actions}"
        );
        assert!(link.contains("-b"), "{link}");
        assert!(
            link.contains("download") && link.contains(">Download file<"),
            "{link}"
        );
    }

    /// B1356/V1327: an episode's file facts, its path among them, sit under
    /// its still; a film's follow its overview. The show's name above an
    /// episode links to its season on the show's page. Disarm check: with
    /// `facts_beside_art` always false, the episode's lookup fails.
    #[test]
    fn an_episodes_file_facts_sit_under_its_still_and_a_films_after_its_overview() {
        let mut episode = two_copies(ItemKind::Episode);
        episode.item.series_name = Some("Show".into());
        episode.item.parent = Some(ItemRef::Synth(9));
        let html = render(move || rsx! { TitleView { detail: episode.clone() } });
        let art = between(&html, r#"class="pharos-title-art""#, "pharos-title-body");
        assert!(art.contains("<dt>Path</dt><dd>/media/a.mkv</dd>"), "{art}");
        assert!(
            html.contains(r#"class="pharos-title-up""#) && html.contains(r#"href="/ui/browse/s9""#),
            "{html}"
        );
        let film = two_copies(ItemKind::Movie);
        let html = render(move || rsx! { TitleView { detail: film.clone() } });
        let art = between(&html, r#"class="pharos-title-art""#, "pharos-title-body");
        assert!(!art.contains("pharos-version-facts"), "{art}");
        let overview = html.find("pharos-overview").expect("overview");
        let facts = html.find("pharos-version-facts").expect("facts");
        assert!(overview < facts, "{html}");
    }

    /// B1353/V1324: on a TV a focused round icon pill grows to show its
    /// words, so the remote never lands on a bare icon. Disarm check:
    /// deleting the TV focus rule fails the lookup.
    #[test]
    fn a_focused_icon_pill_on_the_tv_shows_its_words() {
        let sheet = include_str!("../../assets/pharos.css");
        let hide = sheet
            .find(".pharos-button.is-icon .pharos-button-label {\n  position: absolute;")
            .expect("the hidden label");
        let show = sheet
            .find(":root[data-device=\"tv\"] .pharos-actions .pharos-button.is-icon:focus .pharos-button-label {\n  position: static;")
            .expect("the TV focus rule");
        assert!(hide < show);
    }

    fn with_video_queue(body: impl Fn() -> Element + 'static) -> String {
        render(move || {
            let queue = use_signal(super::super::queue::Queue::default);
            let shown = use_signal(|| false);
            use_context_provider(|| super::super::queue::VideoQueueCtx(queue, shown));
            body()
        })
    }

    /// Two copies of an episode: the picker names each by its file, and the
    /// chosen one's facts are listed, its path only when the server sent it.
    #[test]
    fn a_title_lists_the_chosen_versions_file() {
        use pharos_client::api::Version;
        let copy = |id: &str, height: u32, path: &str| Version {
            id: id.into(),
            primary: id.is_empty(),
            width: height * 16 / 9,
            height,
            video_codec: "h264".into(),
            path: path.into(),
            ..Default::default()
        };
        let detail = |path: &str| Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: item(ItemKind::Episode),
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: vec![copy("", 720, ""), copy("season-1", 1080, path)],
            damage: None,
        };
        let viewer = detail("");
        let html = render(move || {
            rsx! { TitleView { detail: viewer.clone(), version: "season-1".to_string() } }
        });
        assert!(
            html.contains(r#"<option value="season-1" selected=true>1080p · H.264</option>"#),
            "{html}"
        );
        assert!(html.contains("<dd>1080p · H.264</dd>"), "{html}");
        assert!(!html.contains("<dt>Path</dt>"), "{html}");
        let admin = detail("/media/TV/Show/Season 1/Show - S01E02.mkv");
        let html = render(move || {
            rsx! { TitleView { detail: admin.clone(), version: "season-1".to_string() } }
        });
        assert!(
            html.contains("<dt>Path</dt><dd>/media/TV/Show/Season 1/Show - S01E02.mkv</dd>"),
            "{html}"
        );
    }

    /// Spec 022 US1 (V722): a title with a 3D edition offers both versions
    /// beside Play, with the chosen one selected.
    #[test]
    fn a_3d_title_offers_its_versions() {
        use pharos_client::api::{Stereo, Version};
        let version = |id: &str, stereo| Version {
            id: id.into(),
            stereo,
            primary: id.is_empty(),
            ..Default::default()
        };
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: item(ItemKind::Movie),
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: vec![
                version("", None),
                version("3d-hsbs", Some(Stereo::HalfSideBySide)),
            ],
            damage: None,
        };
        let html = render(move || {
            rsx! { TitleView { detail: detail.clone(), version: "3d-hsbs".to_string() } }
        });
        assert!(html.contains(r#"aria-label="Version""#), "{html}");
        assert!(html.contains(">2D<"), "{html}");
        assert!(
            html.contains(
                r#"<option value="3d-hsbs" selected=true>3D (half side-by-side)</option>"#
            ),
            "{html}"
        );
    }

    /// B1082: a film, episode or song's title page offers a favourite
    /// mark, pressed while it is one.
    /// Disarm check: without the FavoriteToggle in TitleView, neither
    /// button renders.
    #[test]
    fn a_title_offers_a_favourite_mark() {
        let detail = |favorite: bool| {
            let mut movie = item(ItemKind::Movie);
            movie.favorite = favorite;
            Detail {
                item: movie,
                overview: String::new(),
                genres: vec![],
                chapters: vec![],
                audio_tracks: vec![],
                subtitle_tracks: vec![],
                trickplay: vec![],
                segments: vec![],
                fonts: Vec::new(),
                artists: Vec::new(),
                album: None,
                cast: Vec::new(),
                versions: Vec::new(),
                damage: None,
                book: None,
                read_position: None,
                extras: Vec::new(),
            }
        };
        let off = detail(false);
        let html = render(move || rsx! { TitleView { detail: off.clone() } });
        assert!(
            html.contains(r#"data-key-action="favorite""#)
                && html.contains(r#"aria-pressed="false""#)
                && html.contains(">Favourite<"),
            "{html}"
        );
        let on = detail(true);
        let html = render(move || rsx! { TitleView { detail: on.clone() } });
        assert!(
            html.contains(r#"aria-pressed="true""#) && html.contains("pharos-favorite on"),
            "{html}"
        );
    }

    #[test]
    fn a_refused_favourite_mark_names_the_item_and_the_reason() {
        assert_eq!(
            favorite_failure_line("Film AX", true, "unavailable: db down"),
            "Couldn't add Film AX to favourites: unavailable: db down"
        );
        assert_eq!(
            favorite_failure_line("", false, "x"),
            "Couldn't remove this from favourites: x"
        );
    }

    #[test]
    fn a_title_offers_play_or_resume_play_from_start_and_a_watched_mark() {
        let mut movie = item(ItemKind::Movie);
        movie.runtime_ms = 102 * 60_000;
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: movie.clone(),
            overview: "A heist.".into(),
            genres: vec!["Crime".into()],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: Vec::new(),
            damage: None,
        };
        let html = render(move || rsx! { TitleView { detail: detail.clone() } });
        assert!(
            !html.contains(r#"aria-label="Version""#),
            "one version, no choice"
        );
        assert!(
            html.contains(r#"href="/ui/watch/1""#) && html.contains(">Play<"),
            "{html}"
        );
        assert!(html.contains(">Mark watched<"), "{html}");
        assert!(
            !html.contains("Play from start"),
            "nothing to resume: {html}"
        );
        assert!(
            !html.contains("Remove from Continue"),
            "nothing to remove: {html}"
        );
        assert!(
            html.contains(">Watch together<") && !html.contains("Resume together"),
            "nothing to resume together: {html}"
        );
        assert!(
            html.contains("2001 · 1h 42m") && html.contains("A heist.") && html.contains("Crime"),
            "{html}"
        );

        movie.position_ms = 60_000;
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: movie,
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: Vec::new(),
            damage: None,
        };
        let html = render({
            let detail = detail.clone();
            move || rsx! { TitleView { detail: detail.clone() } }
        });
        assert!(html.contains(">Resume<"), "{html}");
        assert!(html.contains(">Play from start<"), "{html}");
        // 051 FR-401/FR-403: the tile menu's Remove is on the title page.
        assert!(
            html.contains(">Remove from Continue watching<")
                && html.contains(r#"data-key-action="remove-resume""#),
            "{html}"
        );
        assert!(html.contains(">Resume together<"), "{html}");
        assert!(html.contains(">Watch together from start<"), "{html}");
        // A title whose length is unknown still offers Remove: it sits on
        // the rail by its saved position alone.
        let mut unknown_length = detail.clone();
        unknown_length.item.runtime_ms = 0;
        let html = render(move || rsx! { TitleView { detail: unknown_length.clone() } });
        assert!(html.contains(">Remove from Continue watching<"), "{html}");

        let mut watched = item(ItemKind::Episode);
        watched.played = true;
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: watched,
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: Vec::new(),
            damage: None,
        };
        let html = render(move || rsx! { TitleView { detail: detail.clone() } });
        assert!(html.contains(">Mark unwatched<"), "{html}");
    }

    /// V466: Resume together starts the group at the saved position, the
    /// other choices at 0. Disarm check: with Resume together starting at 0,
    /// this fails.
    #[test]
    fn a_group_starts_where_the_viewer_chose() {
        let mut film = item(ItemKind::Movie);
        film.runtime_ms = 100 * 60_000;
        let starts = |i: &Item| {
            together_starts(i, false)
                .into_iter()
                .map(|(label, from, _, _)| (label, from))
                .collect::<Vec<_>>()
        };
        assert_eq!(starts(&film), vec![("Watch together", 0)]);
        film.position_ms = 60_000;
        assert_eq!(
            starts(&film),
            vec![
                ("Resume together", 60_000),
                ("Watch together from start", 0)
            ]
        );
    }

    /// B1343/V1314: Play is a title page's one primary button; every
    /// together start beside it is secondary, in a group or not.
    #[test]
    fn together_starts_are_secondary_beside_play() {
        let mut film = item(ItemKind::Movie);
        film.runtime_ms = 100 * 60_000;
        for position_ms in [0, 60_000] {
            film.position_ms = position_ms;
            for in_group in [false, true] {
                for (label, _, class, _) in together_starts(&film, in_group) {
                    assert_eq!(class, "pharos-button pharos-button-secondary", "{label}");
                }
            }
        }
    }

    /// 014 US10: in a group, the together buttons move the group to this
    /// title instead of starting another group, from the same positions.
    #[test]
    fn in_a_group_the_together_buttons_play_for_the_group() {
        let mut film = item(ItemKind::Movie);
        film.runtime_ms = 100 * 60_000;
        let starts = |i: &Item| {
            together_starts(i, true)
                .into_iter()
                .map(|(label, from, _, _)| (label, from))
                .collect::<Vec<_>>()
        };
        assert_eq!(starts(&film), vec![("Play for the group", 0)]);
        film.position_ms = 60_000;
        assert_eq!(
            starts(&film),
            vec![
                ("Resume for the group", 60_000),
                ("Play for the group from start", 0)
            ]
        );
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: film,
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: Vec::new(),
            damage: None,
        };
        let html = render(move || rsx! { TitleView { detail: detail.clone(), in_group: true } });
        assert!(html.contains(">Resume for the group<"), "{html}");
        assert!(!html.contains("together<"), "{html}");
    }

    #[test]
    fn watch_together_shows_only_for_films_and_episodes() {
        for (kind, shown) in [
            (ItemKind::Movie, true),
            (ItemKind::Episode, true),
            (ItemKind::Audio, false),
            (ItemKind::Series, false),
            (ItemKind::Album, false),
        ] {
            let detail = Detail {
                book: None,
                read_position: None,
                extras: Vec::new(),
                item: item(kind),
                overview: String::new(),
                genres: vec![],
                chapters: vec![],
                audio_tracks: vec![],
                subtitle_tracks: vec![],
                trickplay: vec![],
                segments: vec![],
                fonts: Vec::new(),
                artists: Vec::new(),
                album: None,
                cast: Vec::new(),
                versions: Vec::new(),
                damage: None,
            };
            let html = render(move || rsx! { TitleView { detail: detail.clone() } });
            assert_eq!(html.contains(">Watch together<"), shown, "{kind:?}: {html}");
        }
    }

    #[test]
    fn a_title_says_when_it_ends_and_whether_that_is_before_the_credits() {
        use pharos_client::api::{Segment, SegmentKind};
        let detail = |kind, segments| {
            let mut i = item(kind);
            i.runtime_ms = 42 * 60_000;
            Detail {
                book: None,
                read_position: None,
                extras: Vec::new(),
                item: i,
                overview: String::new(),
                genres: vec![],
                chapters: vec![],
                audio_tracks: vec![],
                subtitle_tracks: vec![],
                trickplay: vec![],
                segments,
                fonts: vec![],
                artists: Vec::new(),
                album: None,
                cast: Vec::new(),
                versions: Vec::new(),
                damage: None,
            }
        };
        let outro = Segment {
            kind: SegmentKind::Outro,
            start_ms: 40 * 60_000,
            end_ms: 42 * 60_000,
        };
        let shown = |d: Detail| render(move || rsx! { TitleView { detail: d.clone() } });

        let html = shown(detail(ItemKind::Episode, vec![outro]));
        assert!(
            html.contains("· Ends at ") && html.contains(" (before credits)"),
            "{html}"
        );
        let html = shown(detail(ItemKind::Movie, vec![]));
        assert!(
            html.contains("· Ends at ") && !html.contains("credits"),
            "{html}"
        );
        let html = shown(detail(ItemKind::Audio, vec![]));
        assert!(!html.contains("Ends at"), "{html}");
    }

    #[test]
    fn a_series_title_opens_its_listing_instead_of_playing() {
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: item(ItemKind::Series),
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: Vec::new(),
            damage: None,
        };
        let html = render(move || rsx! { TitleView { detail: detail.clone() } });
        assert!(
            !html.contains("/watch/") && !html.contains("Mark "),
            "{html}"
        );
        assert!(html.contains(r#"href="/ui/browse/1""#), "{html}");
    }

    fn book_page(format: BookFormat, position: Option<f32>) -> String {
        let detail = Detail {
            book: Some(Book {
                format,
                author: "Ada".into(),
                page_count: 0,
            }),
            read_position: position.map(|fraction| ReadPosition {
                locator: "epub1:1:0".into(),
                fraction,
                read_at_ms: 0,
            }),
            extras: Vec::new(),
            item: item(ItemKind::Book),
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: Vec::new(),
            damage: None,
        };
        render(move || rsx! { TitleView { detail: detail.clone() } })
    }

    /// V353: a book that cannot be opened has no Read action and says why.
    #[test]
    fn an_epub_offers_read_and_continue() {
        let html = book_page(BookFormat::Epub, None);
        assert!(html.contains(r#"href="/ui/read/1""#), "{html}");
        assert!(html.contains(">Read<"), "{html}");
        assert!(html.contains(r#"href="/Items/1/Download""#), "{html}");
        let html = book_page(BookFormat::Epub, Some(0.42));
        assert!(html.contains("Continue reading · 42%"), "{html}");
    }

    #[test]
    fn a_locked_book_has_no_read_action_and_says_why() {
        let html = book_page(BookFormat::Unreadable, Some(0.5));
        assert!(!html.contains("/read/") && !html.contains("Read"), "{html}");
        assert!(
            html.contains("Locked to a Kindle (DRM). Pharos can&#39;t open it.")
                || html.contains("Locked to a Kindle (DRM). Pharos can't open it."),
            "{html}"
        );
        assert!(html.contains(r#"href="/Items/1/Download""#), "{html}");
    }

    fn book_with_formats(version: &str) -> String {
        use pharos_client::api::Version;
        let v = |id: &str, name: &str, container: &str| Version {
            id: id.into(),
            name: name.into(),
            container: container.into(),
            primary: id.is_empty(),
            size_bytes: 3_000_000,
            ..Version::default()
        };
        let mut detail = Detail {
            book: Some(Book {
                format: BookFormat::Epub,
                author: "Ada".into(),
                page_count: 0,
            }),
            read_position: None,
            extras: Vec::new(),
            item: item(ItemKind::Book),
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: Vec::new(),
            damage: None,
        };
        detail.versions = vec![
            v("", "EPUB", "epub"),
            v("pdf", "PDF", "pdf"),
            v("kindle-locked", "Kindle (locked)", "azw3"),
        ];
        let version = version.to_owned();
        render(move || {
            rsx! { TitleView { detail: detail.clone(), version: version.clone() } }
        })
    }

    /// V1391: a book held in several formats offers a Format picker named by
    /// format, and the picked format decides Read and Download.
    #[test]
    fn a_book_in_several_formats_offers_a_format_picker() {
        let html = book_with_formats("");
        assert!(html.contains(r#"aria-label="Format""#), "{html}");
        for label in ["EPUB · 3 MB", "PDF · 3 MB", "Kindle (locked) · 3 MB"] {
            assert!(html.contains(label), "{label}: {html}");
        }
        assert!(html.contains(">Read<"), "{html}");
        assert!(html.contains(r#"href="/Items/1/Download""#), "{html}");
        assert!(!html.contains("pharos-version-facts"), "{html}");

        let html = book_with_formats("pdf");
        assert!(html.contains(">Read<"), "{html}");
        assert!(
            html.contains(r#"href="/Items/1/Download?mediaSourceId=1-pdf""#),
            "{html}"
        );

        let html = book_with_formats("kindle-locked");
        assert!(!html.contains(">Read<"), "{html}");
        assert!(html.contains("Locked to a Kindle (DRM)"), "{html}");
    }

    #[test]
    fn a_book_in_one_format_has_no_picker() {
        let html = book_page(BookFormat::Epub, None);
        assert!(!html.contains(r#"aria-label="Format""#), "{html}");
    }

    #[test]
    fn a_pdf_offers_read_and_continue_like_an_epub() {
        let html = book_page(BookFormat::Pdf, None);
        assert!(html.contains(r#"href="/ui/read/1""#), "{html}");
        assert!(html.contains(">Read<"), "{html}");
        assert!(html.contains(r#"href="/Items/1/Download""#), "{html}");
        let html = book_page(BookFormat::Pdf, Some(0.5));
        assert!(html.contains("Continue reading · 50%"), "{html}");
    }

    #[test]
    fn an_episode_lists_its_cast_then_its_guest_stars() {
        let credit = |name: &str, character: &str, kind, image: Option<&str>| Credit {
            person: None,
            name: name.into(),
            character: character.into(),
            kind,
            image_url: image.map(str::to_string),
        };
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: item(ItemKind::Episode),
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            versions: Vec::new(),
            cast: vec![
                credit(
                    "Jane Lead",
                    "Captain",
                    CreditKind::Actor,
                    Some("/Items/p1/Images/Primary?tag=t"),
                ),
                credit("Sam Guest", "Stranger", CreditKind::GuestStar, None),
                credit("No Role", "", CreditKind::Actor, None),
            ],
            damage: None,
        };
        let html = render(move || rsx! { TitleView { detail: detail.clone() } });
        let (Some(cast), Some(guests)) = (
            html.find(r#"aria-label="Cast""#),
            html.find(r#"aria-label="Guest stars""#),
        ) else {
            panic!("both rails drawn: {html}");
        };
        assert!(cast < guests, "{html}");
        assert!(html[cast..guests].contains("Jane Lead") && html[cast..guests].contains("Captain"));
        assert!(html[cast..guests].contains(r#"src="/Items/p1/Images/Primary?tag=t""#));
        assert!(
            html[cast..guests].contains(">NR<"),
            "initials stand in for a missing photo: {html}"
        );
        assert!(html[guests..].contains("Sam Guest") && html[guests..].contains("Stranger"));
    }

    #[test]
    fn a_cast_member_the_server_names_opens_their_page() {
        let credit = |name: &str, person| Credit {
            name: name.into(),
            character: "Captain".into(),
            kind: CreditKind::Actor,
            image_url: None,
            person,
        };
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: item(ItemKind::Movie),
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: vec![
                credit("Jane Lead", Some(ItemRef::Synth(77))),
                credit("Old Server", None),
            ],
            versions: Vec::new(),
            damage: None,
        };
        let html = render(move || rsx! { TitleView { detail: detail.clone() } });
        let link = html
            .find(r#"href="/ui/person/s77""#)
            .expect("a link to the page");
        let jane = html.find("Jane Lead").expect("jane");
        let old = html.find("Old Server").expect("old");
        assert!(link < jane && jane < old, "{html}");
        assert_eq!(html.matches("/ui/person/").count(), 1, "{html}");
    }

    #[test]
    fn a_title_with_no_cast_draws_no_cast_rail() {
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: item(ItemKind::Movie),
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            versions: Vec::new(),
            cast: vec![],
            damage: None,
        };
        let html = render(move || rsx! { TitleView { detail: detail.clone() } });
        assert!(!html.contains("pharos-cast"), "{html}");
    }

    #[test]
    fn runtimes_read_as_hours_and_minutes() {
        assert_eq!(runtime(0), None);
        assert_eq!(runtime(59_999), None);
        assert_eq!(runtime(48 * 60_000).as_deref(), Some("48m"));
        assert_eq!(runtime(120 * 60_000).as_deref(), Some("2h"));
        assert_eq!(runtime(102 * 60_000).as_deref(), Some("1h 42m"));
    }

    #[test]
    fn progress_shows_only_for_a_started_unfinished_item() {
        let mut i = item(ItemKind::Movie);
        assert_eq!(progress_percent(&i), None);
        i.runtime_ms = 1000;
        i.position_ms = 1;
        assert_eq!(progress_percent(&i), Some(1));
        i.position_ms = 1000;
        assert_eq!(progress_percent(&i), Some(99));
        i.position_ms = 500;
        assert_eq!(progress_percent(&i), Some(50));
        i.played = true;
        assert_eq!(progress_percent(&i), None);
    }

    #[test]
    fn containers_open_their_listing_and_the_rest_their_title() {
        for kind in [
            ItemKind::Library,
            ItemKind::Series,
            ItemKind::Season,
            ItemKind::Album,
            ItemKind::Artist,
            // B810: a boxset or playlist has no title page, only members.
            ItemKind::Collection,
            ItemKind::Playlist,
        ] {
            assert!(
                matches!(open_route(&item(kind)), Route::Browse(_)),
                "{kind:?}"
            );
        }
        for kind in [
            ItemKind::Movie,
            ItemKind::Episode,
            ItemKind::Book,
            ItemKind::Other,
        ] {
            assert!(
                matches!(open_route(&item(kind)), Route::Title(_)),
                "{kind:?}"
            );
        }
        assert!(
            matches!(open_route(&item(ItemKind::Person)), Route::Person(_)),
            "an actor found by search opens their page"
        );
    }

    #[test]
    fn episodes_carry_their_series_and_numbers() {
        let mut e = item(ItemKind::Episode);
        e.series_name = Some("Show".into());
        e.season = Some(1);
        e.episode = Some(3);
        assert_eq!(sub_lines(&e), ["Show", "S1 · E3"]);
        e.series_name = None;
        assert_eq!(sub_lines(&e), ["S1 · E3"]);
        assert_eq!(sub_lines(&item(ItemKind::Movie)), ["2001"]);
    }

    #[test]
    fn an_episode_without_a_title_reads_as_its_number() {
        let mut e = item(ItemKind::Episode);
        e.series_name = Some("Show Y The Next Chapter".into());
        e.season = Some(3);
        e.episode = Some(7);
        for stand_in in [
            "Show Y: The Next Chapter",
            "Show Y - The Next Chapter - S03E07 - The Distant Signal WEBRip-1080p",
            "Show.Z.S01E03.720p.HDTV.x264-GRPD",
            "",
        ] {
            e.name = stand_in.into();
            assert_eq!(display_name(&e), "Episode 7", "{stand_in}");
        }
        e.name = "The Distant Signal".into();
        assert_eq!(display_name(&e), "The Distant Signal");
        e.name = "Mass Effect".into();
        assert_eq!(display_name(&e), "Mass Effect");

        let mut film = item(ItemKind::Movie);
        film.name = "Show.S01E01".into();
        assert_eq!(display_name(&film), "Show.S01E01");
    }

    #[test]
    fn an_episode_page_is_named_with_its_show() {
        let mut e = item(ItemKind::Episode);
        e.name = "Pilot".into();
        e.series_name = Some("Show X".into());
        assert_eq!(page_name(&e), "Pilot · Show X");
        e.series_name = None;
        assert_eq!(page_name(&e), "Pilot");
        let mut film = item(ItemKind::Movie);
        film.name = "Film AX".into();
        assert_eq!(page_name(&film), "Film AX");
    }

    /// 051 FR-402, B1340: a tile on Continue watching carries the id its
    /// menu returns focus to, and draws nothing of the menu until it is
    /// opened: no badge, no hint. The menu, once open, lists the actions as
    /// buttons in a labelled dialog, Remove first.
    #[test]
    fn a_tile_hides_its_menu_until_opened() {
        let mut film = item(ItemKind::Movie);
        film.id = ItemRef::Real(9);
        film.name = "Film A".into();
        film.position_ms = 5_000;
        film.runtime_ms = 100_000;
        let shown = film.clone();
        let html = render(move || {
            rsx! { PosterTile { item: shown.clone(), play: true, rail: TileRail::ContinueWatching } }
        });
        assert!(
            html.contains(r#"id="pharos-tile-continue_watching-9""#),
            "{html}"
        );
        assert!(!html.contains("pharos-tile-menu"), "{html}");
        assert!(!html.contains("Remove from"), "{html}");

        let html = render(move || {
            rsx! {
                super::super::tile_menu::TileMenu {
                    item: film.clone(),
                    rail: TileRail::ContinueWatching,
                    at: MenuAt::Key,
                    on_close: |_| {},
                }
            }
        });
        assert!(
            html.contains(r#"role="dialog""#)
                && html.contains(r#"aria-label="Options for Film A""#),
            "{html}"
        );
        let remove = html
            .find(">Remove from Continue watching<")
            .expect("Remove");
        let watched = html.find(">Mark watched<").expect("Mark watched");
        let favourite = html.find(">Favourite<").expect("Favourite");
        assert!(remove < watched && watched < favourite, "{html}");
    }

    /// B1340, V1311: a resume tile opens its title page and plays on a
    /// hold, through an undrawn play link a held OK presses on the TV. It
    /// draws no info control, and says what a hold does.
    #[test]
    fn a_resume_tile_opens_the_title_and_plays_on_a_hold() {
        let mut e = item(ItemKind::Episode);
        e.name = "Pilot".into();
        e.series_name = Some("Show AA".into());
        e.season = Some(1);
        e.episode = Some(1);
        let id = e.id;
        let html = render(move || rsx! { PosterTile { item: e.clone(), play: true } });
        let watch = format!(r#"href="{}""#, Route::Watch(id).path());
        let title = format!(r#"href="{}""#, Route::Title(id).path());
        assert!(
            matches!(
                (html.find(&title), html.find(&watch)),
                (Some(t), Some(w)) if t < w
            ),
            "the tile opens the title, and the play link follows it: {html}"
        );
        assert!(
            html.contains(
                r#"class="pharos-poster-play" aria-label="Play Pilot, Show AA, S1 · E1""#
            ),
            "{html}"
        );
        assert!(
            !html.contains("pharos-poster-info"),
            "no info control: {html}"
        );
        // No hint either: Alison, 2026-11-11T07:46Z.
        for hint in ["pharos-poster-hold", "Hold OK", "Hold to play"] {
            assert!(!html.contains(hint), "{hint}: {html}");
        }
        let css = include_str!("../../assets/pharos.css");
        let rule = |head: &str| -> String {
            css.split(head)
                .nth(1)
                .and_then(|r| r.split('}').next())
                .unwrap_or_default()
                .to_owned()
        };
        assert!(
            rule("\n.pharos-poster-play {").contains("display: none;"),
            "the play link is never drawn, so no arrow or Tab stops on it"
        );
    }

    /// B1341 (V1312): a hold anywhere on the tile plays, so the box that
    /// takes the hold wraps the name and lines as well as the art.
    #[test]
    fn a_resume_tiles_hold_box_wraps_its_art_name_and_lines() {
        let mut e = item(ItemKind::Episode);
        e.name = "Pilot".into();
        e.series_name = Some("Show AA".into());
        e.season = Some(1);
        e.episode = Some(1);
        let html = render(move || rsx! { PosterTile { item: e.clone(), play: true } });
        let Some(press) = html.find(r#"<div class="pharos-poster-press""#) else {
            panic!("no hold box: {html}");
        };
        let (Some(art), Some(sub)) = (
            html.find("pharos-poster-art"),
            html.rfind("pharos-poster-sub"),
        ) else {
            panic!("no art or lines: {html}");
        };
        assert!(press < art, "{html}");
        // The hold box is still open at the last line: more divs opened
        // from it than closed.
        let between = &html[press..sub];
        assert!(
            between.matches("<div").count() > between.matches("</div>").count(),
            "the name and lines sit inside the hold box: {html}"
        );
        let css = include_str!("../../assets/pharos.css");
        let rule = css
            .split("\n.pharos-poster-press {")
            .nth(1)
            .and_then(|r| r.split('}').next())
            .unwrap_or_default();
        assert!(rule.contains("display: contents;"), "it draws nothing");
        // The box draws nothing, so a gap made of margin between the art
        // and the name would belong to the link alone: a hold there would
        // open the title page. The gap is the name's own padding instead.
        for head in [
            "\n.pharos-poster-name {",
            "\n:root[data-device=\"tv\"] .pharos-poster-name {",
        ] {
            let Some(rule) = css.split(head).nth(1).and_then(|r| r.split('}').next()) else {
                panic!("no rule {head}");
            };
            assert!(
                !rule.contains("margin-top") && !rule.contains("margin:"),
                "{head} {rule}"
            );
        }
    }

    #[test]
    fn a_tile_with_nothing_to_play_opens_its_page_and_has_no_play_link() {
        let series = item(ItemKind::Series);
        let html = render(move || rsx! { PosterTile { item: series.clone(), play: true } });
        assert!(!html.contains("/watch/"), "{html}");
        assert!(!html.contains("pharos-poster-play"), "{html}");
        let film = item(ItemKind::Movie);
        let html = render(move || rsx! { PosterTile { item: film.clone() } });
        assert!(
            !html.contains("/watch/"),
            "a plain tile still opens the title: {html}"
        );
        assert!(!html.contains("pharos-poster-play"), "{html}");
    }

    #[test]
    fn a_tile_puts_series_and_numbers_on_their_own_lines_with_tooltips() {
        let mut e = item(ItemKind::Episode);
        e.name = "Show BK".into();
        e.series_name = Some("Show AA".into());
        e.season = Some(1);
        e.episode = Some(1);
        let html = render(move || rsx! { PosterTile { item: e.clone() } });
        for want in [
            r#"class="pharos-poster-name" title="Show BK""#,
            r#"class="pharos-poster-sub" title="Show AA""#,
            r#"class="pharos-poster-sub" title="S1 · E1""#,
        ] {
            assert!(html.contains(want), "missing {want} in {html}");
        }
    }

    /// A tile shows its IMDb and Rotten Tomatoes scores, decorative beside
    /// the title; a tile with neither shows no ratings row.
    #[test]
    fn a_poster_tile_shows_its_imdb_and_rotten_tomatoes_scores() {
        let mut rated = item(ItemKind::Movie);
        rated.name = "Rated".into();
        rated.imdb_rating = Some(81);
        rated.critic_rating = Some(45);
        let html = render(move || rsx! { PosterTile { item: rated.clone() } });
        assert_eq!(html.matches("pharos-ratings-tile").count(), 1, "{html}");
        assert!(html.contains(r#"aria-hidden="true""#), "{html}");
        assert!(html.contains("pharos-rating pharos-rating-imdb"), "{html}");
        assert!(html.contains(r#"title="IMDb 8.1 out of 10""#), "{html}");
        assert!(
            html.contains("pharos-rating pharos-rating-rotten"),
            "{html}"
        );
        assert!(html.contains(r#"title="Rotten Tomatoes 45%""#), "{html}");

        let mut unrated = item(ItemKind::Movie);
        unrated.name = "Unrated".into();
        let html = render(move || rsx! { PosterTile { item: unrated.clone() } });
        assert!(!html.contains("pharos-ratings-tile"), "{html}");
    }

    /// B1015 (V974): a tile's scores sit on the year line under the poster,
    /// never on the art, where most posters put their title.
    #[test]
    fn a_poster_tiles_scores_sit_beside_the_year_not_on_the_art() {
        let mut rated = item(ItemKind::Movie);
        rated.name = "Film AA".into();
        rated.year = Some(1988);
        rated.critic_rating = Some(94);
        let html = render(move || rsx! { PosterTile { item: rated.clone() } });
        let art = html.find("pharos-poster-art").expect("art");
        let name = html.find("pharos-poster-name").expect("name");
        let meta = html.find("pharos-poster-meta").expect("year line");
        let ratings = html.find("pharos-ratings-tile").expect("ratings");
        assert!(art < name && name < meta && meta < ratings, "{html}");
        // The art's element has closed before the ratings start: every div
        // opened from the art onwards is closed again by then.
        let art_open = html[..art].rfind("<div").expect("art div");
        let between = &html[art_open..ratings];
        assert_eq!(
            between.matches("<div").count(),
            between.matches("</div>").count() + 1,
            "ratings must sit outside the art, inside only the year line: {html}"
        );
        assert!(html[meta..ratings].contains(r#"title="1988""#), "{html}");
    }

    /// B800 (V750): a song's card names its artist, falling back to the
    /// year when the file has no artist tag; a film keeps its year.
    #[test]
    fn a_song_card_names_its_artist_or_else_its_year() {
        let mut song = item(ItemKind::Audio);
        song.name = "Teardrop".into();
        song.artist = Some("Massive Attack".into());
        let html = render(move || rsx! { PosterTile { item: song.clone() } });
        assert!(
            html.contains(r#"class="pharos-poster-sub" title="Massive Attack""#),
            "{html}"
        );
        assert!(!html.contains(">2001<"), "{html}");

        let untagged = item(ItemKind::Audio);
        let html = render(move || rsx! { PosterTile { item: untagged.clone() } });
        assert!(html.contains(r#"title="2001""#), "{html}");

        let mut film = item(ItemKind::Movie);
        film.artist = Some("Ignored".into());
        let html = render(move || rsx! { PosterTile { item: film.clone() } });
        assert!(
            html.contains(r#"title="2001""#) && !html.contains("Ignored"),
            "{html}"
        );
    }

    /// ADR-0132: an audiobook's tile names its author and its length; a
    /// music album's keeps its year.
    #[test]
    fn an_audiobook_tile_names_its_author_and_length() {
        let mut book = item(ItemKind::Album);
        book.name = "Gadget Tales".into();
        book.artist = Some("Ada Field".into());
        book.runtime_ms = (7 * 60 + 5) * 60_000;
        book.audiobook = true;
        let html = render(move || rsx! { PosterTile { item: book.clone() } });
        assert!(html.contains(r#"title="Ada Field""#), "{html}");
        assert!(html.contains(r#"title="7h 5m""#), "{html}");

        let mut album = item(ItemKind::Album);
        album.artist = Some("Band A".into());
        album.runtime_ms = 40 * 60_000;
        let html = render(move || rsx! { PosterTile { item: album.clone() } });
        assert!(
            html.contains(r#"title="2001""#) && !html.contains("40m"),
            "{html}"
        );
    }

    /// B802 (V752): a song is marked played, not watched, on its title page
    /// and its card; a film keeps "watched".
    #[test]
    fn a_song_is_played_not_watched() {
        let mut song = item(ItemKind::Audio);
        song.played = true;
        let card = render({
            let song = song.clone();
            move || rsx! { PosterTile { item: song.clone() } }
        });
        assert!(
            card.contains(">Played<") && !card.contains("Watched"),
            "{card}"
        );
        song.played = false;
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: song,
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: Vec::new(),
            damage: None,
        };
        let page = render(move || rsx! { TitleView { detail: detail.clone() } });
        assert!(
            page.contains(">Mark played<") && !page.contains(">Mark watched<"),
            "{page}"
        );

        let mut film = item(ItemKind::Movie);
        film.played = true;
        let card = render(move || rsx! { PosterTile { item: film.clone() } });
        assert!(card.contains(">Watched<"), "{card}");
    }

    /// B801 (V751): a song with no cover gets the music tile, on its card and
    /// its title page, as does an album's card; a film with no poster, a
    /// music video included, keeps its initial.
    #[test]
    fn a_song_without_a_cover_shows_the_music_tile() {
        let song = item(ItemKind::Audio);
        let card = render({
            let song = song.clone();
            move || rsx! { PosterTile { item: song.clone() } }
        });
        assert!(
            card.contains("pharos-art-song") && card.contains("♪"),
            "{card}"
        );
        let detail = Detail {
            book: None,
            read_position: None,
            extras: Vec::new(),
            item: song,
            overview: String::new(),
            genres: vec![],
            chapters: vec![],
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            trickplay: vec![],
            segments: vec![],
            fonts: Vec::new(),
            artists: Vec::new(),
            album: None,
            cast: Vec::new(),
            versions: Vec::new(),
            damage: None,
        };
        let page = render(move || rsx! { TitleView { detail: detail.clone() } });
        assert!(page.contains("pharos-art-song"), "{page}");

        let album = item(ItemKind::Album);
        let card = render(move || rsx! { PosterTile { item: album.clone() } });
        assert!(card.contains("pharos-art-song"), "{card}");

        let film = item(ItemKind::Movie);
        let card = render(move || rsx! { PosterTile { item: film.clone() } });
        assert!(
            !card.contains("pharos-art-song") && card.contains(">N<"),
            "{card}"
        );
    }

    fn library(id: u64, kind: LibraryKind, name: &str) -> Item {
        let mut l = item(ItemKind::Library);
        l.id = ItemRef::Synth(id);
        l.library_kind = Some(kind);
        l.name = name.into();
        l
    }

    #[test]
    fn library_buttons_follow_the_home_order_and_mark_the_one_shown() {
        let libraries = vec![
            library(1, LibraryKind::Music, "Music"),
            library(2, LibraryKind::Movies, "Movies"),
            library(3, LibraryKind::TvShows, "TV Shows"),
        ];
        let html = render(move || {
            rsx! { LibraryNav { libraries: libraries.clone(), current: Some(ItemRef::Synth(2)) } }
        });
        let at = |name: &str| html.find(&format!(">{name}<")).expect(name);
        assert!(
            at("TV Shows") < at("Movies") && at("Movies") < at("Music"),
            "{html}"
        );
        assert!(html.contains(r#"href="/ui/browse/s2""#), "{html}");
        assert_eq!(html.matches(r#"aria-current="page""#).count(), 1, "{html}");
        let current = html.find(r#"aria-current="page""#).unwrap();
        assert!(current < at("Movies") && current > at("TV Shows"), "{html}");
    }

    #[test]
    fn crumbs_link_every_step_but_the_page_shown() {
        let mut series = item(ItemKind::Series);
        series.id = ItemRef::Synth(5);
        series.name = "Show X".into();
        let mut season = item(ItemKind::Season);
        season.id = ItemRef::Synth(6);
        season.name = "Season 1".into();
        let mut episode = item(ItemKind::Episode);
        episode.id = ItemRef::Real(7);
        episode.name = "Pilot".into();
        let trail = vec![
            library(1, LibraryKind::TvShows, "TV Shows"),
            series,
            season,
            episode,
        ];
        let html = render(move || rsx! { Crumbs { trail: trail.clone() } });
        for want in [
            r#"href="/ui/browse/s1""#,
            r#"href="/ui/browse/s5""#,
            r#"href="/ui/browse/s6""#,
            r#"<span aria-current="page">Pilot</span>"#,
        ] {
            assert!(html.contains(want), "missing {want} in {html}");
        }
        assert!(!html.contains("/ui/title/7"), "{html}");
    }

    #[test]
    fn a_library_alone_needs_no_crumbs() {
        let trail = vec![library(1, LibraryKind::Movies, "Movies")];
        let html = render(move || rsx! { Crumbs { trail: trail.clone() } });
        assert!(!html.contains("pharos-crumbs"), "{html}");
    }

    #[test]
    fn the_saved_place_link_needs_no_runtime() {
        let item = |position_ms, runtime_ms, played| Item {
            position_ms,
            runtime_ms,
            played,
            ..item(ItemKind::Movie)
        };
        assert_eq!(saved_link_at(&item(90_000, 0, false)), Some(90_000));
        assert_eq!(saved_link_at(&item(90_000, 600_000, false)), Some(90_000));
        assert_eq!(saved_link_at(&item(90_000, 0, true)), None);
        assert_eq!(saved_link_at(&item(900, 0, false)), None);
    }
}
