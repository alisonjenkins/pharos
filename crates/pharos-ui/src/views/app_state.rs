//! Top-level routing + state.
//!
//! `RootApp` owns three signals:
//! - `user`: `Option<LoggedInUser>` — `None` shows the login screen.
//! - `route`: `AppRoute::{Library, Player(item_id)}` — drives the
//!   main pane once authenticated.
//! - `error`: optional surfacing text for the login form.
//!
//! Under `feature = "web"` the login submission calls into
//! `crate::client::web::authenticate`; without the feature the
//! component still renders (host-build / tests) but submitting does
//! nothing useful.

use crate::api_types::{ItemKind, LibraryItem, LoggedInUser};
use crate::client::{
    ActivityEntry, AdminUser, ApiKey, BrandingConfig, DeviceEntry, DuplicateFilm, FixDone,
    IntegrityReport, ItemChapter, ItemDetail, ItemMetadata, LibraryFolder, LiveChannel,
    LiveProgram, LocalizationCulture, LogEntry, LyricsFlag, MetadataSaveError, PluginEntry,
    QuickConnectInitiate, RemoteSession, ScheduledTask, SearchHint, SeriesIdentity, ShowCandidate,
    ShowDetail, UserConfiguration,
};
use crate::client::{PolicyEdit, RatingChoice};
use crate::views::admin::{fix_summary, PICK_PROMPT};
use crate::views::server_picker::{load_saved_servers, save_servers};
use crate::views::{
    AdminAction, AdminTab, AdminView, CreateUserAttempt, DeepSearchState, DetailAction,
    IdentityFocus, IdentitySearchState, ItemDetailView, LibraryView, LiveTvAction, LiveTvStatus,
    LiveTvView, LoginAttempt, LoginForm, MetadataState, PickPrompt, PlayerView, PrefsAction,
    PrefsTab, PrefsView, QuickConnectAuthorizeAction, QuickConnectAuthorizeView,
    QuickConnectGuestAction, QuickConnectGuestStatus, QuickConnectGuestView, RemoteAction,
    RemoteControlView, SavedServer, SearchStatus, SearchView, ServerPickerAction, ServerPickerView,
};
use dioxus::prelude::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppRoute {
    Library,
    Detail {
        item_id: String,
    },
    Player {
        item_id: String,
        kind: ItemKind,
        chapters: Vec<ItemChapter>,
        run_time_ticks: u64,
    },
    LivePlayer {
        channel_id: String,
    },
    Admin,
    Search,
    LiveTv,
    Prefs(PrefsTab),
    Remote,
    SelectServer,
    /// T63 follow-on — admin enters a code to authorize a guest's
    /// QuickConnect request.
    QuickConnectAuthorize,
}

#[component]
pub fn RootApp() -> Element {
    let user = use_signal::<Option<LoggedInUser>>(|| None);
    let route = use_signal::<AppRoute>(|| AppRoute::Library);
    let error = use_signal::<Option<String>>(|| None);
    // Pre-login server-picker toggle. None: show LoginForm. Some: show
    // ServerPickerPane. Post-login the same flow is reachable via
    // `AppRoute::SelectServer`.
    let mut pre_login_picker = use_signal(|| false);
    // Pre-login QuickConnect guest toggle.
    let mut pre_login_qc = use_signal(|| false);

    rsx! {
        div {
            class: "pharos-app",
            header { class: "pharos-banner", h1 { "pharos" } }
            main {
                class: "pharos-main",
                match user.read().as_ref() {
                    None => if *pre_login_picker.read() {
                        rsx! {
                            ServerPickerPane {
                                on_done: move |_| pre_login_picker.set(false),
                            }
                        }
                    } else if *pre_login_qc.read() {
                        rsx! {
                            QuickConnectGuestPane {
                                user: user,
                                on_done: move |_| pre_login_qc.set(false),
                            }
                        }
                    } else {
                        rsx! {
                            div {
                                class: "pharos-pre-login",
                                LoginGate { user: user, error: error }
                                button {
                                    class: "pharos-qc-toggle",
                                    onclick: move |_| pre_login_qc.set(true),
                                    "Use Quick Connect"
                                }
                                button {
                                    class: "pharos-switch-server",
                                    onclick: move |_| pre_login_picker.set(true),
                                    "Switch server"
                                }
                                p {
                                    class: "pharos-active-server",
                                    "Connected to: {active_server_label()}"
                                }
                            }
                        }
                    },
                    Some(_) => rsx! {
                        Authenticated {
                            user: user,
                            route: route,
                        }
                    },
                }
            }
        }
    }
}

#[component]
fn LoginGate(user: Signal<Option<LoggedInUser>>, error: Signal<Option<String>>) -> Element {
    rsx! {
        LoginForm {
            error: error.read().clone(),
            on_submit: move |attempt: LoginAttempt| {
                let mut user = user;
                let mut error = error;
                spawn(async move {
                    match login_via_client(&attempt).await {
                        Ok(u) => {
                            user.set(Some(u));
                            error.set(None);
                        }
                        Err(e) => error.set(Some(e)),
                    }
                });
            }
        }
    }
}

/// Visible label for the current active server. Strips
/// `https?://` prefix so the chrome stays compact.
fn active_server_label() -> String {
    let url = server_base_from_window();
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .to_string()
}

#[component]
fn Authenticated(user: Signal<Option<LoggedInUser>>, route: Signal<AppRoute>) -> Element {
    let server_base = server_base_from_window();
    let items_resource = {
        let user_for_resource = user;
        use_resource(move || {
            let base = server_base.clone();
            async move {
                let token = user_for_resource
                    .read()
                    .as_ref()
                    .map(|u| u.access_token.clone())
                    .unwrap_or_default();
                fetch_library(&base, &token).await
            }
        })
    };

    let current_route = route.read().clone();
    let is_admin = user.read().as_ref().map(|u| u.is_admin).unwrap_or(false);
    let current_user_id = user
        .read()
        .as_ref()
        .map(|u| u.id.clone())
        .unwrap_or_default();
    let access_token = user
        .read()
        .as_ref()
        .map(|u| u.access_token.clone())
        .unwrap_or_default();
    rsx! {
        nav {
            class: "pharos-nav",
            button {
                class: "pharos-nav-library",
                onclick: move |_| route.set(AppRoute::Library),
                "Library"
            }
            button {
                class: "pharos-nav-search",
                onclick: move |_| route.set(AppRoute::Search),
                "Search"
            }
            button {
                class: "pharos-nav-livetv",
                onclick: move |_| route.set(AppRoute::LiveTv),
                "Live TV"
            }
            button {
                class: "pharos-nav-prefs",
                onclick: move |_| route.set(AppRoute::Prefs(PrefsTab::Display)),
                "Preferences"
            }
            button {
                class: "pharos-nav-remote",
                onclick: move |_| route.set(AppRoute::Remote),
                "Remote"
            }
            button {
                class: "pharos-nav-server",
                onclick: move |_| route.set(AppRoute::SelectServer),
                "Server"
            }
            button {
                class: "pharos-nav-qc-authorize",
                onclick: move |_| route.set(AppRoute::QuickConnectAuthorize),
                "Quick Connect"
            }
            if is_admin {
                button {
                    class: "pharos-nav-admin",
                    onclick: move |_| route.set(AppRoute::Admin),
                    "Admin"
                }
            }
        }
        match current_route {
            AppRoute::Library => rsx! {
                LibraryPane {
                    items_resource: items_resource,
                    on_select: move |id: String| {
                        route.set(AppRoute::Detail { item_id: id });
                    }
                }
            },
            AppRoute::Detail { item_id } => rsx! {
                DetailPane {
                    item_id: item_id.clone(),
                    access_token: access_token.clone(),
                    server_base: server_base_from_window(),
                    current_user_id: current_user_id.clone(),
                    on_play: move |args: (String, ItemKind, Vec<ItemChapter>, u64)| {
                        let (id, kind, chapters, run_time_ticks) = args;
                        route.set(AppRoute::Player {
                            item_id: id,
                            kind,
                            chapters,
                            run_time_ticks,
                        });
                    },
                    on_back: move |_| { route.set(AppRoute::Library); },
                }
            },
            AppRoute::Player {
                item_id,
                kind,
                chapters,
                run_time_ticks,
            } => rsx! {
                PlayerPane {
                    item_id: item_id.clone(),
                    kind: kind,
                    access_token: access_token.clone(),
                    server_base: server_base_from_window(),
                    chapters: chapters.clone(),
                    run_time_ticks: run_time_ticks,
                    on_back: move |_| { route.set(AppRoute::Library); },
                }
            },
            AppRoute::Admin => rsx! {
                LegacyAdminPane {
                    access_token: access_token.clone(),
                    server_base: server_base_from_window(),
                    current_user_id: current_user_id.clone(),
                }
            },
            AppRoute::Search => rsx! {
                SearchPane {
                    access_token: access_token.clone(),
                    server_base: server_base_from_window(),
                    on_select: move |id: String| {
                        route.set(AppRoute::Detail { item_id: id });
                    }
                }
            },
            AppRoute::LiveTv => rsx! {
                LiveTvPane {
                    access_token: access_token.clone(),
                    server_base: server_base_from_window(),
                    on_tune: move |id: String| {
                        route.set(AppRoute::LivePlayer { channel_id: id });
                    }
                }
            },
            AppRoute::LivePlayer { channel_id } => rsx! {
                LivePlayerPane {
                    channel_id: channel_id.clone(),
                    server_base: server_base_from_window(),
                    on_back: move |_| { route.set(AppRoute::LiveTv); },
                }
            },
            AppRoute::Prefs(tab) => rsx! {
                PrefsPane {
                    access_token: access_token.clone(),
                    server_base: server_base_from_window(),
                    current_user_id: current_user_id.clone(),
                    active_tab: tab,
                    on_select_tab: move |t: PrefsTab| { route.set(AppRoute::Prefs(t)); },
                }
            },
            AppRoute::Remote => rsx! {
                RemotePane {
                    access_token: access_token.clone(),
                    server_base: server_base_from_window(),
                }
            },
            AppRoute::SelectServer => rsx! {
                ServerPickerPane {
                    on_done: move |_| { route.set(AppRoute::Library); },
                }
            },
            AppRoute::QuickConnectAuthorize => rsx! {
                QuickConnectAuthorizePane {
                    access_token: access_token.clone(),
                    server_base: server_base_from_window(),
                    on_done: move |_| { route.set(AppRoute::Library); },
                }
            }
        }
    }
}

#[component]
fn SearchPane(
    access_token: String,
    server_base: String,
    on_select: EventHandler<String>,
) -> Element {
    let mut query = use_signal(String::new);
    let hits = use_signal::<Vec<SearchHint>>(Vec::new);
    let status = use_signal::<SearchStatus>(|| SearchStatus::Idle);

    let do_search = {
        let access_token = access_token.clone();
        let server_base = server_base.clone();
        let mut hits = hits;
        let mut status = status;
        move |term: String| {
            let token = access_token.clone();
            let base = server_base.clone();
            if term.trim().is_empty() {
                hits.set(Vec::new());
                status.set(SearchStatus::Idle);
                return;
            }
            status.set(SearchStatus::Loading);
            spawn(async move {
                match fetch_search_hints(&base, &token, &term).await {
                    Ok(v) if v.is_empty() => {
                        hits.set(Vec::new());
                        status.set(SearchStatus::Empty);
                    }
                    Ok(v) => {
                        hits.set(v);
                        status.set(SearchStatus::Idle);
                    }
                    Err(e) => status.set(SearchStatus::Error(e)),
                }
            });
        }
    };

    let q_for_render = query.read().clone();
    let hits_now = hits.read().clone();
    let status_now = status.read().clone();

    rsx! {
        SearchView {
            query: q_for_render,
            hits: hits_now,
            status: status_now,
            on_query: move |q: String| {
                query.set(q.clone());
                do_search.clone()(q);
            },
            on_play: move |id: String| {
                // Click on a search hit routes to detail; user
                // hits Play from there. Matches jellyfin-web flow.
                on_select.call(id);
            },
        }
    }
}

#[component]
fn DetailPane(
    item_id: String,
    access_token: String,
    server_base: String,
    current_user_id: String,
    on_play: EventHandler<(String, ItemKind, Vec<ItemChapter>, u64)>,
    on_back: EventHandler<()>,
) -> Element {
    let reload = use_signal(|| 0u32);
    let status = use_signal::<Option<String>>(|| None);
    let detail_resource = {
        let id = item_id.clone();
        let token = access_token.clone();
        let base = server_base.clone();
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let id = id.clone();
            let token = token.clone();
            let base = base.clone();
            async move { fetch_item_detail_via_client(&base, &token, &id).await }
        })
    };

    let action_handler = {
        let access_token = access_token.clone();
        let server_base = server_base.clone();
        let item_id_for_handler = item_id.clone();
        let mut reload_signal = reload;
        let mut status_signal = status;
        let on_back = on_back;
        let on_play = on_play;
        move |action: DetailAction| {
            let token = access_token.clone();
            let base = server_base.clone();
            let id = item_id_for_handler.clone();
            match action {
                DetailAction::Back => on_back.call(()),
                DetailAction::Play => {
                    // Read the latest fetched detail to learn the kind +
                    // pass chapters / total runtime through to the
                    // PlayerView so it can render the chapter strip.
                    let detail_snapshot = detail_resource
                        .read()
                        .as_ref()
                        .and_then(|r| r.as_ref().ok())
                        .cloned();
                    let kind = detail_snapshot
                        .as_ref()
                        .map(|d| d.kind)
                        .unwrap_or(ItemKind::Movie);
                    let chapters = detail_snapshot
                        .as_ref()
                        .map(|d| d.chapters.clone())
                        .unwrap_or_default();
                    let run_time_ticks = detail_snapshot
                        .as_ref()
                        .map(|d| d.run_time_ticks)
                        .unwrap_or(0);
                    on_play.call((id, kind, chapters, run_time_ticks));
                }
                DetailAction::TogglePlayed => {
                    let played_now = detail_resource
                        .read()
                        .as_ref()
                        .and_then(|r| r.as_ref().ok())
                        .map(|d| d.played)
                        .unwrap_or(false);
                    let user_id = current_user_id.clone();
                    spawn(async move {
                        match toggle_played(&base, &token, &user_id, &id, !played_now).await {
                            Ok(()) => {
                                status_signal.set(None);
                                let n = *reload_signal.read();
                                reload_signal.set(n.wrapping_add(1));
                            }
                            Err(e) => {
                                status_signal.set(Some(format!("Played toggle failed: {e}")));
                            }
                        }
                    });
                }
                DetailAction::ToggleFavorite => {
                    let fav_now = detail_resource
                        .read()
                        .as_ref()
                        .and_then(|r| r.as_ref().ok())
                        .map(|d| d.is_favorite)
                        .unwrap_or(false);
                    let user_id = current_user_id.clone();
                    spawn(async move {
                        match toggle_favorite(&base, &token, &user_id, &id, !fav_now).await {
                            Ok(()) => {
                                status_signal.set(None);
                                let n = *reload_signal.read();
                                reload_signal.set(n.wrapping_add(1));
                            }
                            Err(e) => {
                                status_signal.set(Some(format!("Favourite toggle failed: {e}")));
                            }
                        }
                    });
                }
            }
        }
    };

    let value = detail_resource.read_unchecked();
    // Still loading: said as a status, not an error (V1594).
    let pending = value.is_none();
    let (detail_opt, fetch_err) = match value.as_ref() {
        None => (None, Some("loading…".to_string())),
        Some(Ok(d)) => (Some(d.clone()), None),
        Some(Err(e)) => (None, Some(e.clone())),
    };
    let combined_status = fetch_err.or_else(|| status.read().clone());

    match detail_opt {
        Some(detail) => {
            let primary_image_url = if detail.has_primary_image {
                Some(format!("{server_base}/Items/{item_id}/Images/Primary"))
            } else {
                None
            };
            let backdrop_image_url = if detail.has_backdrop_image {
                Some(format!("{server_base}/Items/{item_id}/Images/Backdrop"))
            } else {
                None
            };
            // Cast portraits use the public `<img>` route; no api_key
            // needed (matches the Items/Images/Primary contract).
            let person_image_url_template =
                Some(format!("{server_base}/Items/{{person_id}}/Images/Primary"));
            rsx! {
                ItemDetailView {
                    detail: detail,
                    error: combined_status,
                    primary_image_url: primary_image_url,
                    backdrop_image_url: backdrop_image_url,
                    person_image_url_template: person_image_url_template,
                    on_action: action_handler,
                }
            }
        }
        None => rsx! {
            div {
                class: "pharos-detail-loading",
                button {
                    class: "pharos-detail-back",
                    onclick: move |_| on_back.call(()),
                    "← Back"
                }
                if pending {
                    p { class: "pharos-detail-loading-status", role: "status", "loading…" }
                } else if let Some(s) = combined_status.as_ref() {
                    p { class: "pharos-error", role: "alert", "{s}" }
                } else {
                    p { "loading…" }
                }
            }
        },
    }
}

/// The older app's Manage, signed in with its own token.
#[component]
fn LegacyAdminPane(access_token: String, server_base: String, current_user_id: String) -> Element {
    let token = use_signal(|| access_token);
    rsx! { AdminPane { access_token: token, server_base, current_user_id } }
}

#[component]
pub fn AdminPane(
    access_token: Signal<String>,
    server_base: String,
    current_user_id: String,
    /// The tab to open on; the first (Users) when not given.
    #[props(default)]
    initial_tab: AdminTab,
    /// A show's series id the Show identity tab opens its "This show" card on.
    #[props(default)]
    initial_focus: Option<String>,
    /// Told each tab shown, the first included, so the page can keep it in
    /// its URL (FR-209).
    #[props(default)]
    on_tab: Option<EventHandler<AdminTab>>,
) -> Element {
    let reload = use_signal(|| 0u32);
    let status = use_signal::<Option<String>>(|| None);
    let active_tab = use_signal::<AdminTab>(move || initial_tab);
    use_effect(move || {
        let tab = *active_tab.read();
        if let Some(on_tab) = on_tab {
            on_tab.call(tab);
        }
    });
    // One policy save per user at a time (B1590 review): two quick picks
    // for one user would otherwise run as independent tasks and could land
    // out of order, the earlier pick winning. A user's entry is `None` while
    // their save is in flight, then the policy-save sequence number it
    // finished at; their controls stay disabled until a users load that
    // began at or after that number has landed, so the next pick starts from
    // what the server now holds. Different users stay independent.
    let policy_saving =
        use_signal::<std::collections::BTreeMap<String, Option<u64>>>(Default::default);
    let policy_save_seq = use_signal(|| 0u64);
    // An age limit the server refused as picked from a stale rating list:
    // the user's name and the policy-save sequence number it finished at.
    // The alert's words follow the rating list's reload (B1590 review).
    let policy_alert = use_signal::<Option<(String, u64)>>(|| None);
    let users_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.peek().clone();
            let started_at = *policy_save_seq.peek();
            async move { (started_at, fetch_admin_users(&base, &token).await) }
        })
    };
    let libraries_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.peek().clone();
            async move { fetch_virtual_folders(&base, &token).await }
        })
    };
    // FR-903: the rating table for the age limit picker. The table is server
    // configuration, so it is read with the user list.
    let ratings_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            // Reload refetches it too, after a failed read or a restart that
            // changed the table.
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.peek().clone();
            // Tells a load begun after a stale-rating refusal from the
            // stale answer it replaces (see policy_alert).
            let started_at = *policy_save_seq.peek();
            async move { (started_at, fetch_rating_choices(&base, &token).await) }
        })
    };
    // Counts this page's successful sound-format saves (see device_deny_saved).
    let device_save_seq = use_signal::<u64>(|| 0);
    let devices_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.peek().clone();
            let started_at = *device_save_seq.peek();
            async move { (started_at, fetch_devices(&base, &token).await) }
        })
    };
    let activity_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.peek().clone();
            async move { fetch_activity_entries(&base, &token).await }
        })
    };
    let scheduled_tasks_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.peek().clone();
            async move { fetch_scheduled_tasks(&base, &token).await }
        })
    };
    // Grouping walks every film, so it runs only while its tab is open.
    let duplicates_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let open = *active_tab.read() == AdminTab::Duplicates;
            let base = base.clone();
            let token = token.peek().clone();
            async move {
                if open {
                    Some(fetch_duplicate_films(&base, &token).await)
                } else {
                    None
                }
            }
        })
    };
    // Rows the admin queued from this page, shown as Queued until the server's
    // own `RecheckPending` arrives with the next load.
    let integrity_queued = use_signal::<Vec<String>>(Vec::new);
    let integrity_errors = use_signal::<Vec<(String, String)>>(Vec::new);
    let deep_queued = use_signal::<Vec<String>>(Vec::new);
    let deep_errors = use_signal::<Vec<(String, String)>>(Vec::new);
    // Bumped by the poll below to re-load the tab while a deep check is in progress.
    let integrity_tick = use_signal(|| 0u32);
    // Identifies the one pending poll timer; every load supersedes the last,
    // so reloads and clicks never stack timer chains.
    let integrity_poll_gen = use_signal(|| 0u32);
    let deep_search = use_signal(DeepSearchState::default);
    // Identifies the newest keystroke so an older search never lands.
    let deep_search_gen = use_signal(|| 0u32);
    let metadata_search = use_signal(DeepSearchState::default);
    let metadata_search_gen = use_signal(|| 0u32);
    let metadata = use_signal(MetadataState::default);
    // Reads every file's verdict, so it runs only while its tab is open.
    let integrity_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        let mut queued_signal = integrity_queued;
        let mut deep_queued_signal = deep_queued;
        let mut tick_signal = integrity_tick;
        let mut poll_gen_signal = integrity_poll_gen;
        use_resource(move || {
            let _bust = reload_signal.read();
            let _tick = tick_signal.read();
            let open = *active_tab.read() == AdminTab::Integrity;
            let base = base.clone();
            let token = token.peek().clone();
            async move {
                let generation = poll_gen_signal.peek().wrapping_add(1);
                poll_gen_signal.set(generation);
                if open {
                    let report = fetch_integrity_report(&base, &token).await;
                    // The server now says which rows are pending; holding the
                    // local mark past this would keep a finished row Queued.
                    if report.is_ok() {
                        queued_signal.set(Vec::new());
                        deep_queued_signal.set(Vec::new());
                    }
                    // Closing the tab re-runs this resource with `open` false,
                    // which supersedes the timer; so does nothing being in progress.
                    if crate::views::admin::deep_poll_wanted(&report) {
                        spawn(async move {
                            sleep_ms(DEEP_CHECK_POLL_MS).await;
                            if crate::views::admin::generation_current(
                                generation,
                                *poll_gen_signal.peek(),
                            ) {
                                let n = *tick_signal.peek();
                                tick_signal.set(n.wrapping_add(1));
                            }
                        });
                    }
                    Some(report)
                } else {
                    None
                }
            }
        })
    };
    let lyrics_flag_errors = use_signal::<Vec<(String, String)>>(Vec::new);
    // Flags from the listeners, so it runs only while its tab is open.
    let lyrics_flags_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let open = *active_tab.read() == AdminTab::LyricsFlags;
            let base = base.clone();
            let token = token.peek().clone();
            async move {
                if open {
                    Some(fetch_lyrics_flags(&base, &token).await)
                } else {
                    None
                }
            }
        })
    };
    let focus = use_signal(move || initial_focus.clone());
    // The focused show's record; read again after every fix.
    let focus_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let open = *active_tab.read() == AdminTab::ShowIdentity;
            let wanted = focus.read().clone();
            let base = base.clone();
            let token = token.peek().clone();
            async move {
                match wanted.filter(|_| open) {
                    Some(id) => Some(fetch_show_identity(&base, &token, &id).await),
                    None => None,
                }
            }
        })
    };
    let identity_search = use_signal(IdentitySearchState::default);
    let identity_prompt = use_signal::<Option<PickPrompt>>(|| None);
    // Plans every folder on the server, so it runs only while its tab is open.
    let identity_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let open = *active_tab.read() == AdminTab::ShowIdentity;
            let base = base.clone();
            let token = token.peek().clone();
            async move {
                if open {
                    Some(fetch_series_identity(&base, &token).await)
                } else {
                    None
                }
            }
        })
    };
    let plugins_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.peek().clone();
            async move { fetch_plugins(&base, &token).await }
        })
    };
    let logs_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.peek().clone();
            async move { fetch_logs(&base, &token).await }
        })
    };
    let api_keys_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.peek().clone();
            async move { fetch_api_keys(&base, &token).await }
        })
    };
    let branding_resource = {
        let base = server_base.clone();
        let token = access_token;
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.peek().clone();
            async move { fetch_branding(&base, &token).await }
        })
    };
    let new_api_key_secret = use_signal::<Option<String>>(|| None);
    // Sound-format lists saved since the last device load, and the devices
    // whose save is in flight: one save per device at a time, each built on
    // the last, so two quick toggles cannot overwrite each other. Saves for
    // different devices run side by side. Each saved list carries the save's
    // sequence number; a device load records the number it started at, and a
    // saved list stops applying once a load that started after it lands, so a
    // change made elsewhere since is not overwritten by a stale list.
    let device_deny_saved =
        use_signal::<std::collections::HashMap<String, (u64, Vec<String>)>>(Default::default);
    let device_saving = use_signal::<std::collections::BTreeSet<String>>(Default::default);
    // Dismiss hides the open tab's load error too; the next tab, reload or
    // action shows it again if it is still there.
    let fetch_err_hidden = use_signal(|| false);

    let action_handler = {
        let server_base = server_base.clone();
        let mut reload_signal = reload;
        let mut status_signal = status;
        let mut active_tab_signal = active_tab;
        let mut new_secret_signal = new_api_key_secret;
        let mut queued_signal = integrity_queued;
        let mut errors_signal = integrity_errors;
        let mut lyrics_errors_signal = lyrics_flag_errors;
        let mut deep_queued_signal = deep_queued;
        let mut deep_errors_signal = deep_errors;
        let deep_search_signal = deep_search;
        let deep_search_gen_signal = deep_search_gen;
        let metadata_search_signal = metadata_search;
        let metadata_search_gen_signal = metadata_search_gen;
        let metadata_signal = metadata;
        let mut fetch_err_hidden_signal = fetch_err_hidden;
        let mut identity_search_signal = identity_search;
        let mut identity_prompt_signal = identity_prompt;
        let mut focus_signal = focus;
        let mut device_deny_saved_signal = device_deny_saved;
        let mut device_saving_signal = device_saving;
        let mut device_save_seq_signal = device_save_seq;
        let mut policy_saving_signal = policy_saving;
        let mut policy_save_seq_signal = policy_save_seq;
        let mut policy_alert_signal = policy_alert;
        move |action: AdminAction| {
            let token = access_token.peek().clone();
            let base = server_base.clone();
            if let AdminAction::SetUserPolicy { user_id, .. } = &action {
                let loaded_at = users_resource
                    .peek()
                    .as_ref()
                    .map(|(started_at, _)| *started_at);
                let busy = crate::views::admin::policy_saves_pending(
                    &policy_saving_signal.peek(),
                    loaded_at,
                );
                if busy.contains(user_id) {
                    return;
                }
                policy_saving_signal.write().insert(user_id.clone(), None);
                policy_alert_signal.set(None);
            }
            if let AdminAction::SetDeviceAudioDeny { device_id, .. } = &action {
                if !device_saving_signal.write().insert(device_id.clone()) {
                    return;
                }
            }
            if action == AdminAction::DismissStatus {
                status_signal.set(None);
                policy_alert_signal.set(None);
                fetch_err_hidden_signal.set(true);
                return;
            }
            fetch_err_hidden_signal.set(false);
            if let AdminAction::SelectTab(t) = action {
                active_tab_signal.set(t);
                status_signal.set(None);
                return;
            }
            if action == AdminAction::IdentityUnfocus {
                focus_signal.set(None);
                return;
            }
            // Names, not ids, in what the status line says.
            let name_of = |id: &str| -> String {
                users_resource
                    .peek()
                    .as_ref()
                    .and_then(|(_, r)| r.as_ref().ok())
                    .and_then(|users| users.iter().find(|u| u.id == id))
                    .map_or_else(|| id.to_string(), |u| u.name.clone())
            };
            let subject = match &action {
                AdminAction::DeleteUser(id)
                | AdminAction::SetUserPolicy { user_id: id, .. }
                | AdminAction::ResetUserPassword { user_id: id, .. } => name_of(id),
                AdminAction::RevokeApiKey { key_id } => api_keys_resource
                    .peek()
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|keys| keys.iter().find(|k| k.id == *key_id))
                    .map_or_else(|| key_id.clone(), |k| k.app_name.clone()),
                AdminAction::SetDeviceAudioDeny { device_id, .. } => devices_resource
                    .peek()
                    .as_ref()
                    .and_then(|(_, r)| r.as_ref().ok())
                    .and_then(|devices| devices.iter().find(|d| d.id == *device_id))
                    .map_or_else(|| device_id.clone(), |d| d.name.clone()),
                _ => String::new(),
            };
            if let AdminAction::DeepSearch { term } = action {
                debounced_hit_search(
                    base,
                    token,
                    term,
                    deep_search_signal,
                    deep_search_gen_signal,
                );
                return;
            }
            if let AdminAction::MetadataSearch { term } = action {
                debounced_hit_search(
                    base,
                    token,
                    term,
                    metadata_search_signal,
                    metadata_search_gen_signal,
                );
                return;
            }
            if let AdminAction::MetadataOpen { id } = action {
                let mut state = metadata_signal;
                // A save in flight would replace the reopened form when it
                // answers, losing whatever was typed into it meanwhile.
                if state.peek().saving {
                    status_signal.set(Some("Wait for the save to finish.".into()));
                    return;
                }
                state.with_mut(|s| {
                    s.opening = Some(id.clone());
                    s.open = None;
                    s.error = None;
                    s.refusals.clear();
                });
                spawn(async move {
                    let found = fetch_item_metadata(&base, &token, &id).await;
                    // A newer pick supersedes this one.
                    if state.peek().opening.as_deref() != Some(id.as_str()) {
                        return;
                    }
                    state.with_mut(|s| {
                        s.opening = None;
                        match found {
                            Ok(view) => {
                                s.open = Some(view);
                                s.rev = s.rev.wrapping_add(1);
                                s.saving = false;
                            }
                            Err(e) => s.error = Some(e),
                        }
                    });
                });
                return;
            }
            if let AdminAction::MetadataSave { id, fields, unlock } = action {
                let mut state = metadata_signal;
                let name = state
                    .peek()
                    .open
                    .as_ref()
                    .map_or_else(|| id.clone(), |m| m.name.clone());
                state.with_mut(|s| {
                    s.saving = true;
                    s.refusals.clear();
                });
                spawn(async move {
                    let result = save_item_metadata(&base, &token, &id, &fields, &unlock).await;
                    state.with_mut(|s| s.saving = false);
                    match result {
                        Ok(view) => {
                            let saved = view.name.clone();
                            // The admin may have opened another item meanwhile.
                            if state.peek().open.as_ref().is_some_and(|m| m.id == id) {
                                state.with_mut(|s| {
                                    s.open = Some(view);
                                    s.rev = s.rev.wrapping_add(1);
                                    s.refusals.clear();
                                });
                            }
                            status_signal.set(Some(format!("Saved {saved}.")));
                        }
                        Err(MetadataSaveError::Refused { field, reason }) => {
                            if state.peek().open.as_ref().is_some_and(|m| m.id == id) {
                                state.with_mut(|s| s.refusals = vec![(field, reason)]);
                            } else {
                                status_signal
                                    .set(Some(format!("Couldn't save {name}: {field}: {reason}")));
                            }
                        }
                        Err(e) => {
                            status_signal.set(Some(format!("Couldn't save {name}: {e}")));
                        }
                    }
                });
                return;
            }
            spawn(async move {
                match action {
                    AdminAction::Refresh => {}
                    AdminAction::LibraryRefresh => match library_refresh(&base, &token).await {
                        Ok(()) => status_signal.set(Some(
                            "Scanning every library for new and changed files.".into(),
                        )),
                        Err(e) => status_signal.set(Some(format!("Couldn't start the scan: {e}"))),
                    },
                    AdminAction::ScanLibrary { item_id, name } => {
                        match library_scan(&base, &token, &item_id).await {
                            Ok(()) => status_signal
                                .set(Some(format!("Scanning {name} for new and changed files."))),
                            Err(e) => status_signal
                                .set(Some(format!("Couldn't start the scan of {name}: {e}"))),
                        }
                    }
                    AdminAction::CreateUser(CreateUserAttempt { name, password }) => {
                        match create_user(&base, &token, &name, &password).await {
                            Ok(()) => status_signal.set(Some(format!("Added {name}."))),
                            Err(e) => status_signal.set(Some(format!("Couldn't add {name}: {e}"))),
                        }
                    }
                    AdminAction::DeleteUser(id) => match delete_user(&base, &token, &id).await {
                        Ok(()) => status_signal.set(Some(format!("Deleted {subject}."))),
                        Err(e) => {
                            status_signal.set(Some(format!("Couldn't delete {subject}: {e}")))
                        }
                    },
                    AdminAction::SetUserPolicy { user_id, edit } => {
                        let saved = set_user_policy(&base, &token, &user_id, &edit).await;
                        // Held until the reload below has landed; the reload
                        // starts at this number.
                        let seq = *policy_save_seq_signal.peek() + 1;
                        policy_save_seq_signal.set(seq);
                        policy_saving_signal
                            .write()
                            .insert(user_id.clone(), Some(seq));
                        match saved {
                            Ok(()) => status_signal.set(Some(match &edit {
                                PolicyEdit::Admin(true) => format!("{subject} is now an admin."),
                                PolicyEdit::Admin(false) => {
                                    format!("{subject} is no longer an admin.")
                                }
                                PolicyEdit::AgeLimit(None) => {
                                    format!("{subject} has no age limit now.")
                                }
                                PolicyEdit::AgeLimit(Some(_)) => {
                                    format!("Changed {subject}'s age limit.")
                                }
                                PolicyEdit::HideUnrated(true) => {
                                    format!("{subject} no longer sees titles with no rating.")
                                }
                                PolicyEdit::HideUnrated(false) => {
                                    format!("{subject} sees titles with no rating again.")
                                }
                            })),
                            // The reload below fetches the rating list again.
                            Err((status, _))
                                if crate::views::admin::is_stale_rating_refusal(&edit, status) =>
                            {
                                status_signal.set(None);
                                policy_alert_signal.set(Some((subject.clone(), seq)));
                            }
                            Err((_, e)) => status_signal.set(Some(match &edit {
                                PolicyEdit::Admin(_) => {
                                    format!("Couldn't change {subject}'s admin rights: {e}")
                                }
                                PolicyEdit::AgeLimit(_) | PolicyEdit::HideUnrated(_) => {
                                    format!("Couldn't change {subject}'s age limit: {e}")
                                }
                            })),
                        }
                    }
                    AdminAction::ResetUserPassword {
                        user_id,
                        new_password,
                    } => match reset_user_password(&base, &token, &user_id, &new_password).await {
                        Ok(()) => {
                            status_signal.set(Some(format!("Set a new password for {subject}.")))
                        }
                        Err(e) => status_signal
                            .set(Some(format!("Couldn't set {subject}'s password: {e}"))),
                    },
                    AdminAction::CreateApiKey { app_name } => {
                        match create_api_key(&base, &token, &app_name).await {
                            Ok(secret) => {
                                new_secret_signal.set(Some(secret));
                                status_signal.set(Some(format!("Issued a key for {app_name}.")));
                            }
                            Err(e) => status_signal.set(Some(format!("Couldn't issue a key: {e}"))),
                        }
                    }
                    AdminAction::RevokeApiKey { key_id } => {
                        match revoke_api_key(&base, &token, &key_id).await {
                            Ok(()) => {
                                new_secret_signal.set(None);
                                status_signal.set(Some(format!("Revoked the key for {subject}.")));
                            }
                            Err(e) => status_signal
                                .set(Some(format!("Couldn't revoke the key for {subject}: {e}"))),
                        }
                    }
                    AdminAction::RecheckDamaged { media_id } => {
                        errors_signal.write().retain(|(id, _)| *id != media_id);
                        match recheck_damaged_file(&base, &token, &media_id).await {
                            Ok(()) => queued_signal.write().push(media_id),
                            Err(e) => errors_signal.write().push((media_id, e)),
                        }
                    }
                    AdminAction::ClearLyricsFlags { item_id } => {
                        lyrics_errors_signal
                            .write()
                            .retain(|(id, _)| *id != item_id);
                        match clear_lyrics_flags(&base, &token, &item_id).await {
                            Ok(()) => {
                                crate::native::log_info(&format!(
                                    "pharos: cleared the lyrics flags on song {item_id}"
                                ));
                            }
                            Err(e) => {
                                crate::native::log_warn(&format!(
                                    "pharos: clearing the lyrics flags on song {item_id} failed: {e}"
                                ));
                                lyrics_errors_signal.write().push((item_id, e));
                            }
                        }
                    }
                    AdminAction::DeepCheck { media_id } => {
                        deep_errors_signal.write().retain(|(id, _)| *id != media_id);
                        match request_deep_check(&base, &token, &media_id).await {
                            Ok(()) => deep_queued_signal.write().push(media_id),
                            Err(e) => deep_errors_signal.write().push((media_id, e)),
                        }
                    }
                    AdminAction::SetDeviceAudioDeny { device_id, codecs } => {
                        match set_device_audio_deny(&base, &token, &device_id, &codecs).await {
                            Ok(()) => {
                                let seq = *device_save_seq_signal.peek() + 1;
                                device_save_seq_signal.set(seq);
                                device_deny_saved_signal
                                    .write()
                                    .insert(device_id.clone(), (seq, codecs));
                                status_signal
                                    .set(Some(format!("Saved the sound formats for {subject}.")));
                            }
                            Err(e) => status_signal.set(Some(format!(
                                "Couldn't save the sound formats for {subject}: {e}"
                            ))),
                        }
                        device_saving_signal.write().remove(&device_id);
                    }
                    AdminAction::IdentitySearch {
                        series_key,
                        name,
                        year,
                    } => {
                        identity_search_signal.set(IdentitySearchState {
                            series_key: series_key.clone(),
                            loading: true,
                            ..IdentitySearchState::default()
                        });
                        let found = search_shows(&base, &token, &name, year).await;
                        identity_search_signal.set(match found {
                            Ok(hits) => IdentitySearchState {
                                series_key,
                                loading: false,
                                hits,
                                error: None,
                            },
                            Err(e) => IdentitySearchState {
                                series_key,
                                loading: false,
                                hits: Vec::new(),
                                error: Some(e),
                            },
                        });
                    }
                    AdminAction::IdentityPick {
                        series_key,
                        provider,
                        id,
                    } => match pick_show(&base, &token, &series_key, &provider, &id).await {
                        Ok(done) => {
                            identity_prompt_signal.set(None);
                            identity_search_signal.set(IdentitySearchState::default());
                            status_signal.set(Some(fix_summary(&done)));
                        }
                        Err(e) => status_signal.set(Some(format!("Couldn't pick that show: {e}"))),
                    },
                    AdminAction::IdentityConfirm { series_key } => {
                        match confirm_show(&base, &token, &series_key).await {
                            Ok(done) => status_signal.set(Some(fix_summary(&done))),
                            Err(e) => {
                                status_signal.set(Some(format!("Couldn't confirm the match: {e}")))
                            }
                        }
                    }
                    AdminAction::IdentityMove {
                        folder,
                        paths,
                        target_key,
                        target_name,
                        target_year,
                    } => {
                        let new_group = target_name.is_some();
                        let body = crate::client::move_body(
                            &folder,
                            &paths,
                            target_key.as_deref(),
                            target_name.as_deref(),
                            target_year,
                        );
                        match move_files(&base, &token, body).await {
                            Ok(done) => {
                                let mut line = fix_summary(&done);
                                if new_group {
                                    // Its episodes wait until a show is picked.
                                    line = format!("{line} {PICK_PROMPT}.");
                                    identity_prompt_signal.set(Some(PickPrompt {
                                        folder,
                                        year: target_year,
                                    }));
                                }
                                status_signal.set(Some(line));
                            }
                            Err(e) => {
                                status_signal.set(Some(format!("Couldn't move the files: {e}")))
                            }
                        }
                    }
                    AdminAction::IdentityKeepTogether { folder } => {
                        match keep_folder_together(&base, &token, &folder).await {
                            Ok(done) => {
                                identity_prompt_signal.set(None);
                                status_signal.set(Some(fix_summary(&done)));
                            }
                            Err(e) => status_signal
                                .set(Some(format!("Couldn't keep the folder together: {e}"))),
                        }
                    }
                    AdminAction::IdentityRemove { id } => {
                        match remove_hand_fix(&base, &token, id).await {
                            Ok(done) => status_signal.set(Some(fix_summary(&done))),
                            Err(e) => {
                                status_signal.set(Some(format!("Couldn't remove the fix: {e}")))
                            }
                        }
                    }
                    AdminAction::IdentityRebuild { ids } => {
                        match rebuild_episodes(&base, &token, &ids).await {
                            Ok(done) => status_signal.set(Some(fix_summary(&done))),
                            Err(e) => status_signal
                                .set(Some(format!("Couldn't rebuild the episodes: {e}"))),
                        }
                    }
                    AdminAction::SaveBranding(cfg) => {
                        match save_branding(&base, &token, &cfg).await {
                            Ok(()) => status_signal.set(Some("Saved.".into())),
                            Err(e) => status_signal.set(Some(format!("Couldn't save: {e}"))),
                        }
                    }
                    AdminAction::SelectTab(_)
                    | AdminAction::DeepSearch { .. }
                    | AdminAction::MetadataSearch { .. }
                    | AdminAction::MetadataOpen { .. }
                    | AdminAction::MetadataSave { .. }
                    | AdminAction::IdentityUnfocus
                    | AdminAction::DismissStatus => {
                        unreachable!("handled above")
                    }
                }
                let n = *reload_signal.read();
                reload_signal.set(n.wrapping_add(1));
            });
        }
    };

    // The open tab's listing has not answered yet. Duplicates and Damaged
    // files say so themselves.
    let loading = match *active_tab.read() {
        AdminTab::Users => users_resource.read_unchecked().is_none(),
        AdminTab::Libraries => libraries_resource.read_unchecked().is_none(),
        AdminTab::Devices => devices_resource.read_unchecked().is_none(),
        AdminTab::Activity => activity_resource.read_unchecked().is_none(),
        AdminTab::ScheduledTasks => scheduled_tasks_resource.read_unchecked().is_none(),
        AdminTab::Plugins => plugins_resource.read_unchecked().is_none(),
        AdminTab::Logs => logs_resource.read_unchecked().is_none(),
        AdminTab::ApiKeys => api_keys_resource.read_unchecked().is_none(),
        AdminTab::Branding => branding_resource.read_unchecked().is_none(),
        AdminTab::Duplicates
        | AdminTab::Integrity
        | AdminTab::LyricsFlags
        | AdminTab::ShowIdentity
        | AdminTab::Metadata => false,
    };
    // A listing that failed says why on the open tab, not as an empty list.
    let tab_error = match *active_tab.read() {
        AdminTab::Users => users_resource
            .read_unchecked()
            .as_ref()
            .and_then(|(_, r)| r.as_ref().err().cloned()),
        AdminTab::Libraries => libraries_resource
            .read_unchecked()
            .as_ref()
            .and_then(|r| r.as_ref().err().cloned()),
        AdminTab::Devices => devices_resource
            .read_unchecked()
            .as_ref()
            .and_then(|(_, r)| r.as_ref().err().cloned()),
        AdminTab::Activity => activity_resource
            .read_unchecked()
            .as_ref()
            .and_then(|r| r.as_ref().err().cloned()),
        AdminTab::ScheduledTasks => scheduled_tasks_resource
            .read_unchecked()
            .as_ref()
            .and_then(|r| r.as_ref().err().cloned()),
        AdminTab::Plugins => plugins_resource
            .read_unchecked()
            .as_ref()
            .and_then(|r| r.as_ref().err().cloned()),
        AdminTab::Logs => logs_resource
            .read_unchecked()
            .as_ref()
            .and_then(|r| r.as_ref().err().cloned()),
        AdminTab::ApiKeys => api_keys_resource
            .read_unchecked()
            .as_ref()
            .and_then(|r| r.as_ref().err().cloned()),
        AdminTab::Branding => branding_resource
            .read_unchecked()
            .as_ref()
            .and_then(|r| r.as_ref().err().cloned()),
        AdminTab::Duplicates
        | AdminTab::Integrity
        | AdminTab::LyricsFlags
        | AdminTab::ShowIdentity
        | AdminTab::Metadata => None,
    };
    let fetch_err = tab_error
        .map(|e| {
            format!(
                "Couldn't load {}: {e}",
                active_tab.read().label().to_lowercase()
            )
        })
        .or_else(|| {
            // The age-limit picker needs the rating list; without it the
            // picker offers only "No limit", so say why (B1590 review).
            (*active_tab.read() == AdminTab::Users)
                .then(|| {
                    ratings_resource
                        .read_unchecked()
                        .as_ref()
                        .and_then(|(_, r)| r.as_ref().err().cloned())
                })
                .flatten()
                .map(|e| crate::views::admin::rating_list_error(&e))
        });
    let users: Vec<AdminUser> = match users_resource.read_unchecked().as_ref() {
        Some((_, Ok(v))) => v.clone(),
        _ => Vec::new(),
    };
    let policy_saving_now = crate::views::admin::policy_saves_pending(
        &policy_saving.read(),
        users_resource
            .read_unchecked()
            .as_ref()
            .map(|(started_at, _)| *started_at),
    );
    let rating_choices: Vec<RatingChoice> = match ratings_resource.read_unchecked().as_ref() {
        Some((_, Ok(v))) => v.clone(),
        _ => Vec::new(),
    };
    let policy_alert_now = policy_alert.read().as_ref().map(|(subject, refused_at)| {
        let ratings = ratings_resource.read_unchecked();
        crate::views::admin::stale_rating_message(
            subject,
            *refused_at,
            ratings.as_ref().map(|(started_at, answer)| {
                (
                    *started_at,
                    answer.as_ref().map(|_| ()).map_err(String::as_str),
                )
            }),
        )
    });
    let libraries: Vec<LibraryFolder> = match libraries_resource.read_unchecked().as_ref() {
        Some(Ok(v)) => v.clone(),
        _ => Vec::new(),
    };
    let devices: Vec<DeviceEntry> = match devices_resource.read_unchecked().as_ref() {
        Some((started_at, Ok(v))) => crate::views::admin::with_saved_audio_deny(
            v.clone(),
            &device_deny_saved.read(),
            *started_at,
        ),
        _ => Vec::new(),
    };
    let activity: Vec<ActivityEntry> = match activity_resource.read_unchecked().as_ref() {
        Some(Ok(v)) => v.clone(),
        _ => Vec::new(),
    };
    let scheduled_tasks: Vec<ScheduledTask> =
        match scheduled_tasks_resource.read_unchecked().as_ref() {
            Some(Ok(v)) => v.clone(),
            _ => Vec::new(),
        };
    let duplicates = duplicates_resource.read_unchecked().clone().flatten();
    let integrity = integrity_resource.read_unchecked().clone().flatten();
    let lyrics_flags = lyrics_flags_resource.read_unchecked().clone().flatten();
    let lyrics_flag_errors = lyrics_flag_errors.read().clone();
    let series_identity = identity_resource.read_unchecked().clone().flatten();
    let identity_focus = match (
        focus.read().is_some(),
        focus_resource.read_unchecked().as_ref(),
    ) {
        (false, _) => IdentityFocus::None,
        (true, Some(Some(Ok(show)))) => IdentityFocus::Show(show.clone()),
        (true, Some(Some(Err(e)))) => IdentityFocus::Failed(e.clone()),
        (true, _) => IdentityFocus::Loading,
    };
    let identity_search_now = identity_search.read().clone();
    let identity_prompt_now = identity_prompt.read().clone();
    let integrity_queued = integrity_queued.read().clone();
    let integrity_errors = integrity_errors.read().clone();
    let deep_queued = deep_queued.read().clone();
    let deep_errors = deep_errors.read().clone();
    let deep_search = deep_search.read().clone();
    let metadata_search = metadata_search.read().clone();
    let metadata = metadata.read().clone();
    let plugins: Vec<PluginEntry> = match plugins_resource.read_unchecked().as_ref() {
        Some(Ok(v)) => v.clone(),
        _ => Vec::new(),
    };
    let logs: Vec<LogEntry> = match logs_resource.read_unchecked().as_ref() {
        Some(Ok(v)) => v.clone(),
        _ => Vec::new(),
    };
    let api_keys: Vec<ApiKey> = match api_keys_resource.read_unchecked().as_ref() {
        Some(Ok(v)) => v.clone(),
        _ => Vec::new(),
    };
    let branding: BrandingConfig = match branding_resource.read_unchecked().as_ref() {
        Some(Ok(v)) => v.clone(),
        _ => BrandingConfig::default(),
    };
    // What an action just did outranks a load error, so its result always
    // shows.
    let combined_status = status
        .read()
        .clone()
        .or_else(|| fetch_err.filter(|_| !*fetch_err_hidden.read()));
    let tab_now = *active_tab.read();
    // Only the native app follows the server's events; elsewhere no bar shows.
    let scan = try_use_context::<super::scan_progress::ScanWatch>()
        .map(|w| w.0.read().clone())
        .unwrap_or_default();
    let new_secret_now = new_api_key_secret.read().clone();

    rsx! {
        AdminView {
            users: users,
            rating_choices: rating_choices,
            current_user_id: current_user_id,
            status: combined_status,
            policy_alert: policy_alert_now,
            on_action: action_handler,
            active_tab: tab_now,
            loading: loading,
            libraries: libraries,
            devices: devices,
            activity: activity,
            scheduled_tasks: scheduled_tasks,
            plugins: plugins,
            logs: logs,
            api_keys: api_keys,
            new_api_key_secret: new_secret_now,
            branding: branding,
            duplicates: duplicates,
            integrity: integrity,
            lyrics_flags: lyrics_flags,
            lyrics_flag_errors: lyrics_flag_errors,
            series_identity: series_identity,
            identity_focus: identity_focus,
            identity_search: identity_search_now,
            identity_prompt: identity_prompt_now,
            integrity_queued: integrity_queued,
            integrity_errors: integrity_errors,
            deep_queued: deep_queued,
            deep_errors: deep_errors,
            deep_search: deep_search,
            device_saving: device_saving.read().clone(),
            policy_saving: policy_saving_now,
            metadata_search: metadata_search,
            metadata: metadata,
            scan: scan,
        }
    }
}

#[component]
fn LibraryPane(
    items_resource: Resource<Result<Vec<LibraryItem>, String>>,
    on_select: EventHandler<String>,
) -> Element {
    let value = items_resource.read_unchecked();
    match value.as_ref() {
        None => rsx! { p { class: "pharos-loading", "Loading library…" } },
        Some(Err(e)) => rsx! { p { class: "pharos-error", role: "alert", "Library error: {e}" } },
        Some(Ok(items)) => {
            rsx! {
                LibraryView {
                    items: items.clone(),
                    on_play: move |id: String| on_select.call(id),
                }
            }
        }
    }
}

#[component]
fn PlayerPane(
    item_id: String,
    kind: ItemKind,
    access_token: String,
    server_base: String,
    chapters: Vec<ItemChapter>,
    run_time_ticks: u64,
    on_back: EventHandler<()>,
) -> Element {
    use crate::views::QualityOption;
    let mut max_bitrate = use_signal::<Option<u32>>(|| None);
    let mut audio_index = use_signal::<Option<u32>>(|| None);
    let mut subtitle_index = use_signal::<Option<i32>>(|| None);
    // Stable per-instance PlaySessionId — server uses it as the key
    // for `/Sessions/Playing/Progress` updates so multiple players
    // (eg. swap-quality reload) don't trample one another. Generated
    // once when the pane mounts; cleared automatically on unmount.
    let play_session_id = use_signal(generate_play_session_id);
    // Throttle progress POSTs: only fire once per 5 s wall-clock.
    let last_progress_ts = use_signal::<f64>(|| 0.0);
    let media_dom_id = format!("pharos-media-{item_id}");

    let item_for_url = item_id.clone();
    let server_for_url = server_base.clone();
    let access_token_for_progress = access_token.clone();
    let server_base_for_progress = server_base.clone();
    let kind_for_url = kind;
    let current_bitrate = *max_bitrate.read();
    let current_audio = *audio_index.read();
    let current_subtitle = *subtitle_index.read();
    let needs_override =
        current_bitrate.is_some() || current_audio.is_some() || current_subtitle.is_some();
    let src_override: Option<String> = if needs_override {
        // No token in the URL: the sign-in cookie authenticates it (B1150).
        let mut qs = Vec::new();
        if let Some(b) = current_bitrate {
            qs.push(format!("MaxStreamingBitrate={b}"));
        }
        if let Some(a) = current_audio {
            qs.push(format!("AudioStreamIndex={a}"));
        }
        if let Some(s) = current_subtitle {
            // i32 lets us encode -1 = off (Jellyfin convention).
            qs.push(format!("SubtitleStreamIndex={s}"));
        }
        Some(format!(
            "{}?{}",
            super::player::default_src(&server_for_url, &item_for_url, kind_for_url),
            qs.join("&")
        ))
    } else {
        None
    };

    let quality_options = vec![
        QualityOption {
            label: "Auto".into(),
            max_bitrate: 0,
        },
        QualityOption {
            label: "1080p · 8 Mbps".into(),
            max_bitrate: 8_000_000,
        },
        QualityOption {
            label: "720p · 4 Mbps".into(),
            max_bitrate: 4_000_000,
        },
        QualityOption {
            label: "480p · 2 Mbps".into(),
            max_bitrate: 2_000_000,
        },
        QualityOption {
            label: "Audio-only · 320 Kbps".into(),
            max_bitrate: 320_000,
        },
    ];

    rsx! {
        div {
            class: "pharos-player-pane",
            button {
                class: "pharos-back",
                onclick: move |_| on_back.call(()),
                "← Back"
            }
            PlayerView {
                item_id: item_id,
                kind: kind,
                server_base: server_base,
                src_override: src_override,
                quality_options: quality_options,
                current_max_bitrate: current_bitrate,
                chapters: chapters,
                run_time_ticks: run_time_ticks,
                on_event: {
                    let access_token = access_token_for_progress.clone();
                    let server_base = server_base_for_progress.clone();
                    let mut last_progress_ts = last_progress_ts;
                    move |ev: crate::views::PlaybackEvent| match ev {
                        crate::views::PlaybackEvent::QualityChanged { max_bitrate: b } => {
                            // 0 = Auto = drop the override.
                            max_bitrate.set(if b == 0 { None } else { Some(b) });
                        }
                        crate::views::PlaybackEvent::ChapterSelected { position_seconds } => {
                            seek_media(&media_dom_id, position_seconds);
                        }
                        crate::views::PlaybackEvent::AudioTrackSelected { index } => {
                            audio_index.set(Some(index));
                        }
                        crate::views::PlaybackEvent::SubtitleTrackSelected { index } => {
                            subtitle_index.set(match index {
                                Some(i) => Some(i as i32),
                                None => Some(-1),
                            });
                        }
                        crate::views::PlaybackEvent::Started { item_id } => {
                            let base = server_base.clone();
                            let token = access_token.clone();
                            let ps_id = play_session_id.read().clone();
                            spawn(async move {
                                let _ = post_playing(&base, &token, &item_id, &ps_id, 0).await;
                            });
                        }
                        crate::views::PlaybackEvent::Progress {
                            item_id,
                            position_seconds,
                            paused,
                        } => {
                            let now = now_perf_ms();
                            let last = *last_progress_ts.read();
                            if now - last < 5_000.0 {
                                return;
                            }
                            last_progress_ts.set(now);
                            let base = server_base.clone();
                            let token = access_token.clone();
                            let ps_id = play_session_id.read().clone();
                            let ticks =
                                (position_seconds * 10_000_000.0).max(0.0) as u64;
                            spawn(async move {
                                let _ = post_playing_progress(
                                    &base, &token, &item_id, &ps_id, ticks, paused,
                                )
                                .await;
                            });
                        }
                        crate::views::PlaybackEvent::Stopped {
                            item_id,
                            position_seconds,
                        } => {
                            let base = server_base.clone();
                            let token = access_token.clone();
                            let ps_id = play_session_id.read().clone();
                            let ticks =
                                (position_seconds * 10_000_000.0).max(0.0) as u64;
                            spawn(async move {
                                let _ = post_playing_stopped(
                                    &base, &token, &item_id, &ps_id, ticks,
                                )
                                .await;
                            });
                        }
                        _ => {}
                    }
                },
            }
        }
    }
}

/// Per-PlayerPane PlaySessionId — server uses it to key
/// `/Sessions/Playing/Progress` updates. UUID v4 via the `web_sys`
/// crypto API on web; on host (tests) a sequential nonce.
#[cfg(feature = "web")]
fn generate_play_session_id() -> String {
    let mut buf = [0u8; 16];
    if let Some(crypto) = web_sys::window().and_then(|w| w.crypto().ok()) {
        let _ = crypto.get_random_values_with_u8_array(&mut buf);
    }
    // Format as 32-char hex without dashes — matches `Uuid::simple`.
    let mut s = String::with_capacity(32);
    for b in buf {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(not(feature = "web"))]
fn generate_play_session_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    format!("play-{n:032x}")
}

/// Monotonic ms-resolution clock for throttling. `performance.now()`
/// on web; `Instant::now` on host.
#[cfg(feature = "web")]
fn now_perf_ms() -> f64 {
    web_sys::window()
        .and_then(|w| w.performance())
        .map(|p| p.now())
        .unwrap_or(0.0)
}

#[cfg(not(feature = "web"))]
fn now_perf_ms() -> f64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_secs_f64() * 1000.0
}

#[cfg(feature = "web")]
async fn post_playing(
    base: &str,
    token: &str,
    item_id: &str,
    play_session_id: &str,
    position_ticks: u64,
) -> Result<(), String> {
    crate::client::web::post_session_playing(base, token, item_id, play_session_id, position_ticks)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn post_playing(
    _base: &str,
    _token: &str,
    _item_id: &str,
    _play_session_id: &str,
    _position_ticks: u64,
) -> Result<(), String> {
    Err("post_session_playing is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn post_playing_progress(
    base: &str,
    token: &str,
    item_id: &str,
    play_session_id: &str,
    position_ticks: u64,
    is_paused: bool,
) -> Result<(), String> {
    crate::client::web::post_session_playing_progress(
        base,
        token,
        item_id,
        play_session_id,
        position_ticks,
        is_paused,
    )
    .await
    .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn post_playing_progress(
    _base: &str,
    _token: &str,
    _item_id: &str,
    _play_session_id: &str,
    _position_ticks: u64,
    _is_paused: bool,
) -> Result<(), String> {
    Err("post_session_playing_progress is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn post_playing_stopped(
    base: &str,
    token: &str,
    item_id: &str,
    play_session_id: &str,
    position_ticks: u64,
) -> Result<(), String> {
    crate::client::web::post_session_playing_stopped(
        base,
        token,
        item_id,
        play_session_id,
        position_ticks,
    )
    .await
    .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn post_playing_stopped(
    _base: &str,
    _token: &str,
    _item_id: &str,
    _play_session_id: &str,
    _position_ticks: u64,
) -> Result<(), String> {
    Err("post_session_playing_stopped is only wired in the web build".into())
}

/// Seek the `<video>` / `<audio>` whose DOM id matches `media_dom_id`.
/// Web-only — host build no-ops.
#[cfg(feature = "web")]
fn seek_media(media_dom_id: &str, position_seconds: f64) {
    use wasm_bindgen::JsCast;
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let Some(el) = doc.get_element_by_id(media_dom_id) else {
        return;
    };
    if let Ok(media) = el.dyn_into::<web_sys::HtmlMediaElement>() {
        media.set_current_time(position_seconds);
    }
}

#[cfg(not(feature = "web"))]
fn seek_media(_media_dom_id: &str, _position_seconds: f64) {}

#[component]
fn RemotePane(access_token: String, server_base: String) -> Element {
    let reload = use_signal(|| 0u32);
    let status = use_signal::<Option<String>>(|| None);
    let sessions_resource = {
        let base = server_base.clone();
        let token = access_token.clone();
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.clone();
            async move { fetch_sessions(&base, &token).await }
        })
    };

    let action_handler = {
        let access_token = access_token.clone();
        let server_base = server_base.clone();
        let mut reload_signal = reload;
        let mut status_signal = status;
        move |action: RemoteAction| {
            let token = access_token.clone();
            let base = server_base.clone();
            if matches!(action, RemoteAction::Refresh) {
                let n = *reload_signal.read();
                reload_signal.set(n.wrapping_add(1));
                return;
            }
            spawn(async move {
                let result = match action {
                    RemoteAction::PlayState {
                        session_id,
                        command,
                        arg,
                    } => send_playstate(&base, &token, &session_id, &command, arg).await,
                    RemoteAction::General {
                        session_id,
                        command,
                        arg,
                    } => send_general(&base, &token, &session_id, &command, arg).await,
                    RemoteAction::Refresh => unreachable!("handled above"),
                };
                match result {
                    Ok(()) => status_signal.set(None),
                    Err(e) => status_signal.set(Some(format!("Command failed: {e}"))),
                }
            });
        }
    };

    let value = sessions_resource.read_unchecked();
    let (sessions, fetch_err) = match value.as_ref() {
        None => (Vec::<RemoteSession>::new(), Some("loading…".to_string())),
        Some(Ok(v)) => (v.clone(), None),
        Some(Err(e)) => (Vec::new(), Some(e.clone())),
    };
    // Every line but "loading…" is a failure: a load or a command refused.
    let failed =
        matches!(value.as_ref(), Some(Err(_))) || (fetch_err.is_none() && status.read().is_some());
    let combined_status = fetch_err.or_else(|| status.read().clone());

    rsx! {
        RemoteControlView {
            sessions: sessions,
            self_session_id: None,
            status: combined_status,
            failed,
            on_action: action_handler,
        }
    }
}

#[component]
fn PrefsPane(
    access_token: String,
    server_base: String,
    current_user_id: String,
    active_tab: PrefsTab,
    on_select_tab: EventHandler<PrefsTab>,
) -> Element {
    let reload = use_signal(|| 0u32);
    let status = use_signal::<Option<String>>(|| None);
    // The last save was refused: its line is an alert, not a status.
    let save_failed = use_signal(|| false);
    let config_resource = {
        let base = server_base.clone();
        let token = access_token.clone();
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.clone();
            async move { fetch_user_configuration(&base, &token).await }
        })
    };
    let cultures_resource = {
        let base = server_base.clone();
        let token = access_token.clone();
        use_resource(move || {
            let base = base.clone();
            let token = token.clone();
            async move { fetch_cultures(&base, &token).await }
        })
    };

    let action_handler = {
        let access_token = access_token.clone();
        let server_base = server_base.clone();
        let user_id_for_handler = current_user_id.clone();
        let mut reload_signal = reload;
        let mut status_signal = status;
        let mut save_failed = save_failed;
        let on_select_tab = on_select_tab;
        move |action: PrefsAction| match action {
            PrefsAction::SelectTab(t) => on_select_tab.call(t),
            PrefsAction::Save(cfg) => {
                let token = access_token.clone();
                let base = server_base.clone();
                let user_id = user_id_for_handler.clone();
                spawn(async move {
                    match save_user_configuration(&base, &token, &user_id, &cfg).await {
                        Ok(()) => {
                            save_failed.set(false);
                            status_signal.set(Some("Saved.".into()));
                            let n = *reload_signal.read();
                            reload_signal.set(n.wrapping_add(1));
                        }
                        Err(e) => {
                            save_failed.set(true);
                            status_signal.set(Some(format!("Save failed: {e}")));
                        }
                    }
                });
            }
        }
    };

    let value = config_resource.read_unchecked();
    let (config, fetch_err) = match value.as_ref() {
        None => (UserConfiguration::default(), Some("loading…".to_string())),
        Some(Ok(c)) => (c.clone(), None),
        Some(Err(e)) => (UserConfiguration::default(), Some(e.clone())),
    };
    let cultures: Vec<LocalizationCulture> = match cultures_resource.read_unchecked().as_ref() {
        Some(Ok(v)) => v.clone(),
        _ => Vec::new(),
    };
    let failed = matches!(value.as_ref(), Some(Err(_))) || (fetch_err.is_none() && save_failed());
    let combined_status = fetch_err.or_else(|| status.read().clone());

    rsx! {
        PrefsView {
            config: config,
            active_tab: active_tab,
            status: combined_status,
            failed,
            cultures: cultures,
            on_action: action_handler,
        }
    }
}

#[component]
fn LivePlayerPane(channel_id: String, server_base: String, on_back: EventHandler<()>) -> Element {
    let src = format!("{server_base}/LiveTv/Channels/{channel_id}/Stream");
    rsx! {
        div {
            class: "pharos-player-pane pharos-livetv-player",
            button {
                class: "pharos-back",
                onclick: move |_| on_back.call(()),
                "← Back"
            }
            PlayerView {
                item_id: channel_id.clone(),
                kind: ItemKind::Movie,
                server_base: server_base,
                src_override: Some(src),
                on_event: move |_| {},
            }
        }
    }
}

#[component]
fn LiveTvPane(access_token: String, server_base: String, on_tune: EventHandler<String>) -> Element {
    let reload = use_signal(|| 0u32);
    let channels_resource = {
        let base = server_base.clone();
        let token = access_token.clone();
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.clone();
            async move { fetch_live_channels(&base, &token).await }
        })
    };
    let programs_resource = {
        let base = server_base.clone();
        let token = access_token.clone();
        let reload_signal = reload;
        use_resource(move || {
            let _bust = reload_signal.read();
            let base = base.clone();
            let token = token.clone();
            async move { fetch_live_programs(&base, &token, 6).await }
        })
    };

    // `/livetv/channels/{id}/images/primary` is a public 302 to the
    // upstream M3U logo — no api_key needed (matches `<img>` semantics
    // where headers cannot be injected).
    let logo_url_template = Some(format!(
        "{server_base}/LiveTv/Channels/{{id}}/Images/Primary"
    ));

    let action_handler = {
        let mut reload_signal = reload;
        let on_tune = on_tune;
        move |action: LiveTvAction| match action {
            LiveTvAction::Tune { channel_id } => on_tune.call(channel_id),
            LiveTvAction::Refresh => {
                let n = *reload_signal.read();
                reload_signal.set(n.wrapping_add(1));
            }
        }
    };

    let ch_value = channels_resource.read_unchecked();
    let prog_value = programs_resource.read_unchecked();
    let (channels, ch_status) = match ch_value.as_ref() {
        None => (Vec::<LiveChannel>::new(), LiveTvStatus::Loading),
        Some(Err(e)) => (Vec::new(), LiveTvStatus::Error(e.clone())),
        Some(Ok(v)) if v.is_empty() => (Vec::new(), LiveTvStatus::Empty),
        Some(Ok(v)) => (v.clone(), LiveTvStatus::Idle),
    };
    let programs: Vec<LiveProgram> = match prog_value.as_ref() {
        Some(Ok(v)) => v.clone(),
        _ => Vec::new(),
    };

    rsx! {
        LiveTvView {
            channels: channels,
            programs: programs,
            status: ch_status,
            logo_url_template: logo_url_template,
            on_action: action_handler,
        }
    }
}

/// Manages the localStorage-backed server list + Select/Add/Forget
/// actions. T59 phase 2. On Add we fire `/System/Info/Public` against
/// the typed URL to mint a `SavedServer` entry (server_id, name).
/// Switching servers updates `pharos.active_server_url` then reloads
/// the page so every cached fetch / `use_resource` drops cleanly.
#[component]
fn QuickConnectGuestPane(user: Signal<Option<LoggedInUser>>, on_done: EventHandler<()>) -> Element {
    let pending = use_signal::<Option<QuickConnectInitiate>>(|| None);
    let status = use_signal::<QuickConnectGuestStatus>(|| QuickConnectGuestStatus::Idle);
    let cancel_signal = use_signal(|| false);

    // Auto-poll loop: once pending is Some, hit /Connect every 2 s
    // until either Authenticated:true (issue token, set user) or
    // expired (404).
    {
        let mut status_for_poll = status;
        let mut cancel_signal = cancel_signal;
        let mut user_signal = user;
        let on_done_for_poll = on_done;
        let mut pending_for_poll = pending;
        use_effect(move || {
            let secret = pending.read().as_ref().map(|p| p.secret.clone());
            let Some(secret) = secret else { return };
            spawn(async move {
                loop {
                    if *cancel_signal.read() {
                        cancel_signal.set(false);
                        return;
                    }
                    let base = server_base_from_window();
                    match poll_quick_connect(&base, &secret).await {
                        Ok(poll) if poll.authenticated => {
                            if let Some(tok) = poll.access_token {
                                let active_user = build_user_from_token(&base, &tok).await;
                                if let Some(u) = active_user {
                                    user_signal.set(Some(u));
                                    on_done_for_poll.call(());
                                }
                            }
                            return;
                        }
                        Ok(_) => {
                            status_for_poll.set(QuickConnectGuestStatus::Pending);
                        }
                        Err(e) => {
                            status_for_poll.set(QuickConnectGuestStatus::Error(e));
                            pending_for_poll.set(None);
                            return;
                        }
                    }
                    sleep_ms(2_000).await;
                }
            });
        });
    }

    let action_handler = {
        let mut pending = pending;
        let mut status = status;
        let mut cancel_signal = cancel_signal;
        let on_done = on_done;
        move |action: QuickConnectGuestAction| match action {
            QuickConnectGuestAction::Initiate => {
                let base = server_base_from_window();
                cancel_signal.set(true);
                spawn(async move {
                    let device_id = generate_play_session_id();
                    match initiate_quick_connect(&base, &device_id).await {
                        Ok(p) => {
                            pending.set(Some(p));
                            status.set(QuickConnectGuestStatus::Pending);
                        }
                        Err(e) => status.set(QuickConnectGuestStatus::Error(e)),
                    }
                });
            }
            QuickConnectGuestAction::Cancel => {
                cancel_signal.set(true);
                pending.set(None);
                on_done.call(());
            }
        }
    };

    let pending_now = pending.read().clone();
    let status_now = status.read().clone();
    rsx! {
        QuickConnectGuestView {
            pending: pending_now,
            status: status_now,
            on_action: action_handler,
        }
    }
}

#[component]
fn QuickConnectAuthorizePane(
    access_token: String,
    server_base: String,
    on_done: EventHandler<()>,
) -> Element {
    let status = use_signal::<Option<String>>(|| None);
    // The last authorize was refused: its line is an alert, not a status.
    let failed = use_signal(|| false);
    let action_handler = {
        let access_token = access_token.clone();
        let server_base = server_base.clone();
        let mut status_signal = status;
        let mut failed_signal = failed;
        let on_done = on_done;
        move |action: QuickConnectAuthorizeAction| match action {
            QuickConnectAuthorizeAction::Submit { code } => {
                let token = access_token.clone();
                let base = server_base.clone();
                let on_done = on_done;
                spawn(async move {
                    match authorize_quick_connect(&base, &token, &code).await {
                        Ok(()) => {
                            failed_signal.set(false);
                            status_signal.set(Some(format!("Authorized {code}")));
                            on_done.call(());
                        }
                        Err(e) => {
                            failed_signal.set(true);
                            status_signal.set(Some(format!("Authorize failed: {e}")));
                        }
                    }
                });
            }
        }
    };
    let status_now = status.read().clone();
    rsx! {
        QuickConnectAuthorizeView {
            status: status_now,
            failed: failed(),
            on_action: action_handler,
        }
    }
}

#[component]
fn ServerPickerPane(on_done: EventHandler<()>) -> Element {
    let saved = use_signal::<Vec<SavedServer>>(load_saved_servers);
    let status = use_signal::<Option<String>>(|| None);

    let action_handler = {
        let mut saved_sig = saved;
        let mut status_sig = status;
        let on_done = on_done;
        move |action: ServerPickerAction| match action {
            ServerPickerAction::Select(entry) => {
                set_active_server_url(&entry.base_url);
                // Persist last-used ordering: move picked entry to front.
                let mut list = saved_sig.read().clone();
                list.retain(|s| s.server_id != entry.server_id);
                list.insert(0, entry.clone());
                save_servers(&list);
                saved_sig.set(list);
                on_done.call(());
                reload_app();
            }
            ServerPickerAction::Forget(server_id) => {
                let mut list = saved_sig.read().clone();
                let forgetting_active = list
                    .iter()
                    .any(|s| s.server_id == server_id && s.base_url == server_base_from_window());
                list.retain(|s| s.server_id != server_id);
                save_servers(&list);
                saved_sig.set(list);
                if forgetting_active {
                    clear_active_server_url();
                }
                status_sig.set(Some(format!("Forgot {server_id}")));
            }
            ServerPickerAction::Add(url) => {
                let trimmed = url.trim().trim_end_matches('/').to_string();
                if trimmed.is_empty() {
                    status_sig.set(Some("URL must not be empty".into()));
                    return;
                }
                spawn(async move {
                    match fetch_server_identity(&trimmed).await {
                        Ok(entry) => {
                            let mut list = saved_sig.read().clone();
                            // Dedup by server_id; replace existing.
                            list.retain(|s| s.server_id != entry.server_id);
                            list.insert(0, entry.clone());
                            save_servers(&list);
                            saved_sig.set(list);
                            status_sig.set(Some(format!("Added {}", entry.name)));
                        }
                        Err(e) => {
                            status_sig.set(Some(format!("Couldn't reach {trimmed}: {e}")));
                        }
                    }
                });
            }
        }
    };

    let default_url = active_server_label();
    let saved_now = saved.read().clone();
    let status_now = status.read().clone();
    rsx! {
        ServerPickerView {
            saved: saved_now,
            default_url: default_url,
            status: status_now,
            on_action: action_handler,
        }
    }
}

/// Fetch `/System/Info/Public` for a candidate base URL. Returns a
/// `SavedServer` populated with the upstream server's `Id` + `ServerName`.
/// Used by `ServerPickerPane::Add` to validate the URL before saving.
#[cfg(feature = "web")]
async fn fetch_server_identity(base_url: &str) -> Result<SavedServer, String> {
    use gloo_net::http::Request;
    let resp = Request::get(&format!("{base_url}/System/Info/Public"))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.ok() {
        return Err(format!("status {}", resp.status()));
    }
    let bytes = resp.binary().await.map_err(|e| e.to_string())?;
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct PublicSystemInfo {
        #[serde(default)]
        id: String,
        #[serde(default)]
        server_name: String,
    }
    let parsed: PublicSystemInfo = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let name = if parsed.server_name.is_empty() {
        base_url.to_string()
    } else {
        parsed.server_name
    };
    Ok(SavedServer {
        server_id: parsed.id,
        base_url: base_url.to_string(),
        name,
        last_user_name: String::new(),
    })
}

#[cfg(not(feature = "web"))]
async fn fetch_server_identity(_base_url: &str) -> Result<SavedServer, String> {
    Err("fetch_server_identity is only wired in the web build".into())
}

/// Resolve the active server's base URL. Reads the
/// `pharos.active_server_url` localStorage key first (set by
/// `ServerPickerPane::Select` / `Add`); falls back to the page's
/// origin so the single-server bootstrap flow keeps working. Host
/// builds (no browser) always resolve to empty.
#[cfg(feature = "web")]
fn server_base_from_window() -> String {
    if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        if let Ok(Some(saved)) = storage.get_item("pharos.active_server_url") {
            if !saved.is_empty() {
                return saved;
            }
        }
    }
    web_sys::window()
        .and_then(|w| w.location().origin().ok())
        .unwrap_or_else(|| String::from(""))
}

#[cfg(not(feature = "web"))]
fn server_base_from_window() -> String {
    String::new()
}

#[cfg(feature = "web")]
fn set_active_server_url(url: &str) {
    let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) else {
        return;
    };
    let _ = storage.set_item("pharos.active_server_url", url);
}

#[cfg(not(feature = "web"))]
fn set_active_server_url(_url: &str) {}

#[cfg(feature = "web")]
fn clear_active_server_url() {
    let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) else {
        return;
    };
    let _ = storage.remove_item("pharos.active_server_url");
}

#[cfg(not(feature = "web"))]
fn clear_active_server_url() {}

/// Force a full page reload — the simplest way to drop every cached
/// fetch / `use_resource` after the active server changes. WASM-only;
/// host build is a no-op.
#[cfg(feature = "web")]
fn reload_app() {
    if let Some(loc) = web_sys::window().map(|w| w.location()) {
        let _ = loc.reload();
    }
}

#[cfg(not(feature = "web"))]
fn reload_app() {}

#[cfg(feature = "web")]
async fn login_via_client(attempt: &LoginAttempt) -> Result<LoggedInUser, String> {
    let base = server_base_from_window();
    crate::client::web::authenticate(&base, &attempt.username, &attempt.password)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn login_via_client(_attempt: &LoginAttempt) -> Result<LoggedInUser, String> {
    Err("login is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_library(base: &str, token: &str) -> Result<Vec<LibraryItem>, String> {
    crate::client::web::list_items(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_library(_base: &str, _token: &str) -> Result<Vec<LibraryItem>, String> {
    Err("library fetch is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_admin_users(base: &str, token: &str) -> Result<Vec<AdminUser>, String> {
    crate::client::web::admin_list_users(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_admin_users(_base: &str, _token: &str) -> Result<Vec<AdminUser>, String> {
    Err("admin user list is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn create_user(base: &str, token: &str, name: &str, password: &str) -> Result<(), String> {
    crate::client::web::admin_create_user(base, token, name, password)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn create_user(
    _base: &str,
    _token: &str,
    _name: &str,
    _password: &str,
) -> Result<(), String> {
    Err("create_user is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn delete_user(base: &str, token: &str, user_id: &str) -> Result<(), String> {
    crate::client::web::admin_delete_user(base, token, user_id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn delete_user(_base: &str, _token: &str, _user_id: &str) -> Result<(), String> {
    Err("delete_user is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn library_refresh(base: &str, token: &str) -> Result<(), String> {
    crate::client::web::admin_library_refresh(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn library_refresh(_base: &str, _token: &str) -> Result<(), String> {
    Err("library_refresh is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn library_scan(base: &str, token: &str, item_id: &str) -> Result<(), String> {
    crate::client::web::admin_scan_library(base, token, item_id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn library_scan(_base: &str, _token: &str, _item_id: &str) -> Result<(), String> {
    Err("library_scan is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_item_detail_via_client(
    base: &str,
    token: &str,
    id: &str,
) -> Result<ItemDetail, String> {
    crate::client::web::fetch_item_detail(base, token, id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_item_detail_via_client(
    _base: &str,
    _token: &str,
    _id: &str,
) -> Result<ItemDetail, String> {
    Err("item detail fetch is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn toggle_played(
    base: &str,
    token: &str,
    user_id: &str,
    item_id: &str,
    played: bool,
) -> Result<(), String> {
    crate::client::web::mark_played(base, token, user_id, item_id, played)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn toggle_played(
    _base: &str,
    _token: &str,
    _user_id: &str,
    _item_id: &str,
    _played: bool,
) -> Result<(), String> {
    Err("mark_played is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn toggle_favorite(
    base: &str,
    token: &str,
    user_id: &str,
    item_id: &str,
    favorite: bool,
) -> Result<(), String> {
    crate::client::web::mark_favorite(base, token, user_id, item_id, favorite)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn toggle_favorite(
    _base: &str,
    _token: &str,
    _user_id: &str,
    _item_id: &str,
    _favorite: bool,
) -> Result<(), String> {
    Err("mark_favorite is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_sessions(base: &str, token: &str) -> Result<Vec<RemoteSession>, String> {
    crate::client::web::list_sessions(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_sessions(_base: &str, _token: &str) -> Result<Vec<RemoteSession>, String> {
    Err("list_sessions is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn send_playstate(
    base: &str,
    token: &str,
    session_id: &str,
    command: &str,
    arg: serde_json::Value,
) -> Result<(), String> {
    crate::client::web::send_session_playstate(base, token, session_id, command, arg)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn send_playstate(
    _base: &str,
    _token: &str,
    _session_id: &str,
    _command: &str,
    _arg: serde_json::Value,
) -> Result<(), String> {
    Err("send_session_playstate is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn send_general(
    base: &str,
    token: &str,
    session_id: &str,
    command: &str,
    arg: serde_json::Value,
) -> Result<(), String> {
    crate::client::web::send_session_general(base, token, session_id, command, arg)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn send_general(
    _base: &str,
    _token: &str,
    _session_id: &str,
    _command: &str,
    _arg: serde_json::Value,
) -> Result<(), String> {
    Err("send_session_general is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_api_keys(base: &str, token: &str) -> Result<Vec<ApiKey>, String> {
    crate::client::web::list_api_keys(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_api_keys(_base: &str, _token: &str) -> Result<Vec<ApiKey>, String> {
    Err("list_api_keys is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn create_api_key(base: &str, token: &str, app_name: &str) -> Result<String, String> {
    crate::client::web::create_api_key(base, token, app_name)
        .await
        .map(|k| k.access_token)
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn create_api_key(_base: &str, _token: &str, _app_name: &str) -> Result<String, String> {
    Err("create_api_key is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn set_device_audio_deny(
    base: &str,
    token: &str,
    device_id: &str,
    codecs: &[String],
) -> Result<(), String> {
    crate::client::web::set_device_audio_deny(base, token, device_id, codecs)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn set_device_audio_deny(
    _base: &str,
    _token: &str,
    _device_id: &str,
    _codecs: &[String],
) -> Result<(), String> {
    Err("set_device_audio_deny is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn revoke_api_key(base: &str, token: &str, key_id: &str) -> Result<(), String> {
    crate::client::web::revoke_api_key(base, token, key_id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn revoke_api_key(_base: &str, _token: &str, _key_id: &str) -> Result<(), String> {
    Err("revoke_api_key is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_integrity_report(base: &str, token: &str) -> Result<IntegrityReport, String> {
    use crate::client::{web, ClientError};
    let describe = |e: ClientError| match e {
        ClientError::Status(503) => {
            "The integrity check isn't available on this server".to_string()
        }
        other => other.to_string(),
    };
    let ((status, files), deep_checks) = futures_util::future::join(
        futures_util::future::join(
            web::integrity_status(base, token),
            web::list_damaged_files(base, token),
        ),
        web::list_deep_checks(base, token),
    )
    .await;
    let status = status.map_err(describe)?;
    let files = files.map_err(describe)?;
    let deep_checks = deep_checks.map_err(|e| e.to_string());
    Ok(IntegrityReport {
        status,
        files,
        deep_checks,
    })
}

#[cfg(not(feature = "web"))]
async fn fetch_integrity_report(_base: &str, _token: &str) -> Result<IntegrityReport, String> {
    Err("integrity_status is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_lyrics_flags(base: &str, token: &str) -> Result<Vec<LyricsFlag>, String> {
    crate::client::web::lyrics_flags(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_lyrics_flags(_base: &str, _token: &str) -> Result<Vec<LyricsFlag>, String> {
    Err("lyrics_flags is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn clear_lyrics_flags(base: &str, token: &str, item_id: &str) -> Result<(), String> {
    crate::client::web::clear_lyrics_flags(base, token, item_id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn clear_lyrics_flags(_base: &str, _token: &str, _item_id: &str) -> Result<(), String> {
    Err("clear_lyrics_flags is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_series_identity(base: &str, token: &str) -> Result<SeriesIdentity, String> {
    crate::client::web::series_identity(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_series_identity(_base: &str, _token: &str) -> Result<SeriesIdentity, String> {
    Err("series_identity is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_show_identity(
    base: &str,
    token: &str,
    series_id: &str,
) -> Result<ShowDetail, String> {
    crate::client::web::show_identity(base, token, series_id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_show_identity(
    _base: &str,
    _token: &str,
    _series_id: &str,
) -> Result<ShowDetail, String> {
    Err("show_identity is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn rebuild_episodes(base: &str, token: &str, ids: &[u64]) -> Result<FixDone, String> {
    crate::client::web::rebuild_episodes(base, token, ids)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn rebuild_episodes(_base: &str, _token: &str, _ids: &[u64]) -> Result<FixDone, String> {
    Err("rebuild_episodes is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn search_shows(
    base: &str,
    token: &str,
    name: &str,
    year: Option<u32>,
) -> Result<Vec<ShowCandidate>, String> {
    crate::client::web::search_shows(base, token, name, year)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn search_shows(
    _base: &str,
    _token: &str,
    _name: &str,
    _year: Option<u32>,
) -> Result<Vec<ShowCandidate>, String> {
    Err("search_shows is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn pick_show(
    base: &str,
    token: &str,
    series_key: &str,
    provider: &str,
    id: &str,
) -> Result<FixDone, String> {
    crate::client::web::pick_show(base, token, series_key, provider, id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn pick_show(
    _base: &str,
    _token: &str,
    _series_key: &str,
    _provider: &str,
    _id: &str,
) -> Result<FixDone, String> {
    Err("pick_show is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn confirm_show(base: &str, token: &str, series_key: &str) -> Result<FixDone, String> {
    crate::client::web::confirm_show(base, token, series_key)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn confirm_show(_base: &str, _token: &str, _series_key: &str) -> Result<FixDone, String> {
    Err("confirm_show is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn move_files(base: &str, token: &str, body: String) -> Result<FixDone, String> {
    crate::client::web::move_files(base, token, body)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn move_files(_base: &str, _token: &str, _body: String) -> Result<FixDone, String> {
    Err("move_files is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn keep_folder_together(base: &str, token: &str, folder: &str) -> Result<FixDone, String> {
    crate::client::web::keep_folder_together(base, token, folder)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn keep_folder_together(_base: &str, _token: &str, _folder: &str) -> Result<FixDone, String> {
    Err("keep_folder_together is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn remove_hand_fix(base: &str, token: &str, id: i64) -> Result<FixDone, String> {
    crate::client::web::remove_hand_fix(base, token, id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn remove_hand_fix(_base: &str, _token: &str, _id: i64) -> Result<FixDone, String> {
    Err("remove_hand_fix is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn recheck_damaged_file(base: &str, token: &str, media_id: &str) -> Result<(), String> {
    crate::client::web::recheck_damaged_file(base, token, media_id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn recheck_damaged_file(_base: &str, _token: &str, _media_id: &str) -> Result<(), String> {
    Err("recheck_damaged_file is only wired in the web build".into())
}

/// How often the Damaged files tab re-loads while a deep check is in progress.
const DEEP_CHECK_POLL_MS: u32 = 5_000;

/// Wait for typing to pause before searching for a file to deep check.
const DEEP_SEARCH_DEBOUNCE_MS: u32 = 350;

#[cfg(feature = "web")]
async fn request_deep_check(base: &str, token: &str, media_id: &str) -> Result<(), String> {
    crate::client::web::request_deep_check(base, token, media_id)
        .await
        .map_err(|e| match e {
            // The server's refusal is already a plain reason; drop the "http:" prefix.
            crate::client::ClientError::Http(reason) => reason,
            other => other.to_string(),
        })
}

#[cfg(not(feature = "web"))]
async fn request_deep_check(_base: &str, _token: &str, _media_id: &str) -> Result<(), String> {
    Err("request_deep_check is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn set_user_policy(
    base: &str,
    token: &str,
    user_id: &str,
    edit: &PolicyEdit,
) -> Result<(), (Option<u16>, String)> {
    crate::client::web::admin_set_user_policy(base, token, user_id, edit)
        .await
        .map_err(|e| {
            let status = match &e {
                crate::client::ClientError::Status(s)
                | crate::client::ClientError::Rejected { status: s, .. } => Some(*s),
                _ => None,
            };
            (status, e.to_string())
        })
}

#[cfg(not(feature = "web"))]
async fn set_user_policy(
    _base: &str,
    _token: &str,
    _user_id: &str,
    _edit: &PolicyEdit,
) -> Result<(), (Option<u16>, String)> {
    Err((
        None,
        "admin_set_user_policy is only wired in the web build".into(),
    ))
}

#[cfg(feature = "web")]
async fn fetch_rating_choices(base: &str, token: &str) -> Result<Vec<RatingChoice>, String> {
    crate::client::web::admin_parental_ratings(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_rating_choices(_base: &str, _token: &str) -> Result<Vec<RatingChoice>, String> {
    Err("admin_parental_ratings is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn reset_user_password(
    base: &str,
    token: &str,
    user_id: &str,
    new_password: &str,
) -> Result<(), String> {
    crate::client::web::admin_reset_user_password(base, token, user_id, new_password)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn reset_user_password(
    _base: &str,
    _token: &str,
    _user_id: &str,
    _new_password: &str,
) -> Result<(), String> {
    Err("admin_reset_user_password is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_scheduled_tasks(base: &str, token: &str) -> Result<Vec<ScheduledTask>, String> {
    crate::client::web::list_scheduled_tasks(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_scheduled_tasks(_base: &str, _token: &str) -> Result<Vec<ScheduledTask>, String> {
    Err("list_scheduled_tasks is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_duplicate_films(base: &str, token: &str) -> Result<Vec<DuplicateFilm>, String> {
    crate::client::web::list_duplicate_films(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_duplicate_films(_base: &str, _token: &str) -> Result<Vec<DuplicateFilm>, String> {
    Err("list_duplicate_films is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_plugins(base: &str, token: &str) -> Result<Vec<PluginEntry>, String> {
    crate::client::web::list_plugins(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_plugins(_base: &str, _token: &str) -> Result<Vec<PluginEntry>, String> {
    Err("list_plugins is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_logs(base: &str, token: &str) -> Result<Vec<LogEntry>, String> {
    crate::client::web::list_logs(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_logs(_base: &str, _token: &str) -> Result<Vec<LogEntry>, String> {
    Err("list_logs is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_virtual_folders(base: &str, token: &str) -> Result<Vec<LibraryFolder>, String> {
    crate::client::web::list_virtual_folders(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_virtual_folders(_base: &str, _token: &str) -> Result<Vec<LibraryFolder>, String> {
    Err("list_virtual_folders is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_devices(base: &str, token: &str) -> Result<Vec<DeviceEntry>, String> {
    crate::client::web::list_devices(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_devices(_base: &str, _token: &str) -> Result<Vec<DeviceEntry>, String> {
    Err("list_devices is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_activity_entries(base: &str, token: &str) -> Result<Vec<ActivityEntry>, String> {
    crate::client::web::list_activity_entries(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_activity_entries(_base: &str, _token: &str) -> Result<Vec<ActivityEntry>, String> {
    Err("list_activity_entries is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_branding(base: &str, token: &str) -> Result<BrandingConfig, String> {
    crate::client::web::fetch_branding_config(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_branding(_base: &str, _token: &str) -> Result<BrandingConfig, String> {
    Err("fetch_branding_config is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn save_branding(base: &str, token: &str, cfg: &BrandingConfig) -> Result<(), String> {
    crate::client::web::save_branding_config(base, token, cfg)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn save_branding(_base: &str, _token: &str, _cfg: &BrandingConfig) -> Result<(), String> {
    Err("save_branding_config is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn initiate_quick_connect(
    base: &str,
    device_id: &str,
) -> Result<QuickConnectInitiate, String> {
    crate::client::web::quick_connect_initiate(base, device_id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn initiate_quick_connect(
    _base: &str,
    _device_id: &str,
) -> Result<QuickConnectInitiate, String> {
    Err("quick_connect_initiate is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn poll_quick_connect(
    base: &str,
    secret: &str,
) -> Result<crate::client::QuickConnectPoll, String> {
    crate::client::web::quick_connect_connect(base, secret)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn poll_quick_connect(
    _base: &str,
    _secret: &str,
) -> Result<crate::client::QuickConnectPoll, String> {
    Err("quick_connect_connect is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn authorize_quick_connect(base: &str, token: &str, code: &str) -> Result<(), String> {
    crate::client::web::quick_connect_authorize(base, token, code)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn authorize_quick_connect(_base: &str, _token: &str, _code: &str) -> Result<(), String> {
    Err("quick_connect_authorize is only wired in the web build".into())
}

/// Once QuickConnect resolves with a token, build a fully-fledged
/// LoggedInUser by fetching /Users/Me.
#[cfg(feature = "web")]
async fn build_user_from_token(base: &str, token: &str) -> Option<LoggedInUser> {
    use gloo_net::http::Request;
    let resp = Request::get(&format!("{base}/Users/Me"))
        .header("X-Emby-Token", token)
        .send()
        .await
        .ok()?;
    if !resp.ok() {
        return None;
    }
    let bytes = resp.binary().await.ok()?;
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Me {
        id: String,
        name: String,
        server_id: String,
        policy: Policy,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Policy {
        is_administrator: bool,
    }
    let me: Me = serde_json::from_slice(&bytes).ok()?;
    Some(LoggedInUser {
        id: me.id,
        name: me.name,
        server_id: me.server_id,
        access_token: token.to_string(),
        is_admin: me.policy.is_administrator,
    })
}

#[cfg(not(feature = "web"))]
async fn build_user_from_token(_base: &str, _token: &str) -> Option<LoggedInUser> {
    None
}

#[cfg(feature = "web")]
async fn sleep_ms(ms: u32) {
    let win = web_sys::window();
    let Some(win) = win else { return };
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms as i32);
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

#[cfg(not(feature = "web"))]
async fn sleep_ms(_ms: u32) {
    // Polling loop is WASM-only; host-side tests never enter this path.
}

#[cfg(feature = "web")]
async fn fetch_cultures(base: &str, token: &str) -> Result<Vec<LocalizationCulture>, String> {
    crate::client::web::list_cultures(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_cultures(_base: &str, _token: &str) -> Result<Vec<LocalizationCulture>, String> {
    Err("list_cultures is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_user_configuration(base: &str, token: &str) -> Result<UserConfiguration, String> {
    crate::client::web::fetch_user_configuration(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_user_configuration(_base: &str, _token: &str) -> Result<UserConfiguration, String> {
    Err("user_configuration fetch is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn save_user_configuration(
    base: &str,
    token: &str,
    user_id: &str,
    cfg: &UserConfiguration,
) -> Result<(), String> {
    crate::client::web::save_user_configuration(base, token, user_id, cfg)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn save_user_configuration(
    _base: &str,
    _token: &str,
    _user_id: &str,
    _cfg: &UserConfiguration,
) -> Result<(), String> {
    Err("save_user_configuration is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_live_channels(base: &str, token: &str) -> Result<Vec<LiveChannel>, String> {
    crate::client::web::live_channels(base, token)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_live_channels(_base: &str, _token: &str) -> Result<Vec<LiveChannel>, String> {
    Err("live_channels is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_live_programs(
    base: &str,
    token: &str,
    hours: u32,
) -> Result<Vec<LiveProgram>, String> {
    crate::client::web::live_programs(base, token, hours)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_live_programs(
    _base: &str,
    _token: &str,
    _hours: u32,
) -> Result<Vec<LiveProgram>, String> {
    Err("live_programs is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn fetch_item_metadata(base: &str, token: &str, id: &str) -> Result<ItemMetadata, String> {
    crate::client::web::fetch_item_metadata(base, token, id)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_item_metadata(_base: &str, _token: &str, _id: &str) -> Result<ItemMetadata, String> {
    Err("fetch_item_metadata is only wired in the web build".into())
}

#[cfg(feature = "web")]
async fn save_item_metadata(
    base: &str,
    token: &str,
    id: &str,
    fields: &[(String, serde_json::Value)],
    unlock: &[String],
) -> Result<ItemMetadata, MetadataSaveError> {
    crate::client::web::save_item_metadata(base, token, id, fields, unlock).await
}

#[cfg(not(feature = "web"))]
async fn save_item_metadata(
    _base: &str,
    _token: &str,
    _id: &str,
    _fields: &[(String, serde_json::Value)],
    _unlock: &[String],
) -> Result<ItemMetadata, MetadataSaveError> {
    Err(MetadataSaveError::Failed(
        "save_item_metadata is only wired in the web build".into(),
    ))
}

/// Runs a title search after the typing pauses, writing the hits into
/// `search`. `generation` identifies the newest keystroke so an older search
/// never lands over a newer one.
fn debounced_hit_search(
    base: String,
    token: String,
    term: String,
    mut search: Signal<DeepSearchState>,
    mut generation_signal: Signal<u32>,
) {
    let generation = generation_signal.peek().wrapping_add(1);
    generation_signal.set(generation);
    let current = search.peek().clone();
    if term.trim().is_empty() {
        search.set(DeepSearchState::default());
        return;
    }
    search.set(DeepSearchState {
        query: term.clone(),
        loading: true,
        ..current
    });
    spawn(async move {
        sleep_ms(DEEP_SEARCH_DEBOUNCE_MS).await;
        if !crate::views::admin::generation_current(generation, *generation_signal.peek()) {
            return;
        }
        let found = fetch_search_hints(&base, &token, &term).await;
        if !crate::views::admin::generation_current(generation, *generation_signal.peek()) {
            return;
        }
        search.set(match found {
            Ok(hits) => DeepSearchState {
                query: term,
                hits,
                loading: false,
                error: None,
            },
            Err(e) => DeepSearchState {
                query: term,
                hits: Vec::new(),
                loading: false,
                error: Some(e),
            },
        });
    });
}

#[cfg(feature = "web")]
async fn fetch_search_hints(
    base: &str,
    token: &str,
    term: &str,
) -> Result<Vec<SearchHint>, String> {
    crate::client::web::search_hints(base, token, term)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web"))]
async fn fetch_search_hints(
    _base: &str,
    _token: &str,
    _term: &str,
) -> Result<Vec<SearchHint>, String> {
    Err("search_hints is only wired in the web build".into())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn route_value_semantics() {
        let a = AppRoute::Player {
            item_id: "1".into(),
            kind: ItemKind::Movie,
            chapters: Vec::new(),
            run_time_ticks: 0,
        };
        let b = a.clone();
        assert_eq!(a, b);
        assert_ne!(a, AppRoute::Library);
    }

    #[test]
    fn server_base_on_host_is_empty() {
        // Without the `web` feature the base resolves to empty string;
        // the WASM build replaces this via `web_sys::window`.
        assert!(server_base_from_window().is_empty());
    }

    #[test]
    fn root_app_module_exports_present() {
        fn _f() -> Element {
            RootApp()
        }
        let _ = _f;
    }
}
