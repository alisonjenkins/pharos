//! The native app: routing and history, the connection lifecycle that
//! drives [`Machine`], and the screens that load data for the pure views.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use futures_util::FutureExt as _;
use futures_util::StreamExt as _;
use pharos_client::api::{
    Detail, Home, Item, ItemKind, ItemRef, NativeApi, NativeGrant, PersonPage, PharosApi as _,
    PlaybackGrant as _, StartTracks, TrackChoice, TrackPicks,
};
use pharos_client::{CallInfo, ClientError};

use super::account::AccountMenu;
use super::account_settings;
use super::activity;
use super::appearance::{
    not_saved, AppearanceView, ContrastRow, Edit, EditorView, Lasts, Notice, ThemeCard,
};
use super::approve_device;
use super::backdrop::{self, Backdrop};
use super::browse::{self, Neighbours};
use super::damage;
use super::diagnostics;
use super::favourites::{self, Favourites, FavouritesView};
use super::find::{self, Find, DEBOUNCE_MS, RESULT_LIMIT};
use super::group_app::{Together, VideoPlayer};
use super::group_session::{GroupPlayer, GroupView, Ui};
use super::listen::{ListenView, QueuePanel};
use super::machine::{Event, Machine, Phase, SignInReply};
use super::mixes::{self, ActiveMix, MixCtx};
use super::music_bridge::{self, Follow, MediaIo, Step};
use super::offline_library::{device_verdict, OfflineLibrary, Standing, LOST_GRACE_MS};
use super::offline_video::{self, Session};
use super::palette::{self, Row};
use super::person::PersonView;
use super::platform::{self, OpenError};
use super::playback::{
    crossfade_ms, device_class, fade_volume, format_tier_drop, max_bitrate_label,
    offered_subtitles, parse_crossfade, parse_max_bitrate, parse_tier_drop, parse_volume_setting,
    position_at, preview_set, resolve_engine, restart_styled, rust_subtitle_url, shown_font_urls,
    shown_generation, shown_timing_state, source_of_styled, start_ms, starting_tier,
    starting_tier_line, styled_subtitle_signals, styled_subtitle_url, styled_track_url,
    subtitle_switch, tier_drop_line, tier_drop_report, tier_spared_line, timing_needs_poll,
    timing_poll_delay_ms, up_next_at, up_next_pill, volume_setting, with_generation, DeviceClass,
    EffectsDetail, EffectsLevel, Engine, FailureKind, Fatal, FragmentEvent, LibraryTransition,
    MediaEvent, MediaState, OnFatal, OnFragment, Outgoing, OverlayEffect, PlaybackEngine,
    RendererFrames, ReportClock, SubtitleSize, SubtitleSwitch, Tier, TierDrop, TierVerdict, UpNext,
    UpNextStep, CROSSFADE_KEY, EFFECTS_DETAIL_KEY, EFFECTS_LEVEL_KEY, LIBRARY_TRANSITION_KEY,
    MAX_BITRATE_KEY, OVERLAY_EFFECT_KEY, SPEAKER_COLOURS_KEY, SUBTITLE_SIZE_KEY, TIER_DROP_KEY,
    VOLUME_KEY,
};
use super::playback_settings;
use super::ports::native_audio;
use super::preplay::{self, PlayPicks, TrackChoices};
use super::privacy;
use super::quality::{self, QualityView, Watch};
use super::queue::{
    video_kind, video_next_line, Queue, QueueAction, QueueCtx, Track, VideoQueueCtx,
    RESTART_AFTER_MS,
};
use super::report;
use super::resume::{Item as ResumeItem, ResumeProbe, ResumeReport};
use super::root_data;
use super::route::Route;
use super::seek_wait::SeekWait;
use super::seen::{self, MemberSeen};
use super::settings::{Section, SettingsLayout};
use super::show_tracks;
use super::source::Library;
use super::stage::{
    Handoff, QueueButton, QueueDock, Stage, StageAction, StageBar, StageClose, StageCtx, StageGrip,
    View, STAGE_ID,
};
use super::stereo::{self, ViewMode};
use super::subtitle_look::{self, SubtitleLook};
use super::subtitles::{
    cues_in_video, rows_kept_for, track_mode, FallbackReason, RustState, TrackMode,
};
use super::together::{
    can_watch_together, group_api, GroupClient as _, GroupError, GroupStart, GroupSummary, Groups,
};
use super::together_view::{self, InAGroup, InviteView, NotesView, TogetherView, INVITE_LINK_ID};
use super::track_follow;
use super::trail;
use super::turn::{self, EpisodeTurn, EPISODE_TURN_KEY};
use super::versions;
use super::views::{
    open_route, reveal_palette_row, Busy, ErrorNote, FirstLoad, FlashNote, GroupEndedNote, Hits,
    HomeView, LoadError, LoadFailure, Loading, MarkFavorite, MarkPlayed, Nav, PaletteView,
    PlayFailure, PlayFromStart, PlaybackFailure, RemoveResume, SearchBox, ServerAddressView, Shell,
    SignInView, StartFailure, StatusView, StoredMark, TitleView, PALETTE_INPUT,
};
use super::watch_view::{
    split_position, text_track_id, total_ms, Control, Controls, Skip, UpNextCard, VideoQueueView,
    WatchView, NEXT_ID, OUTGOING_ID, SEEK_ID, VIDEO_ID,
};
use super::whats_new::{self, Close, Gate, GateInputs, Pick, Unseen, WhatsNewBadge, WhatsNewView};
use crate::theme::editor::{Draft, EffectField};
use crate::theme::resolve::PaletteRole;
use crate::theme::signal::{self, Source};
use crate::theme::value::{Density, FontStack, Rgba};
use crate::theme::{self, contrast, css, device, doc, format, Catalogue, Theme, ThemeError};
use crate::views::RootApp;

/// The page root: one route per URL, kept in step with history.
#[component]
pub fn Root() -> Element {
    let boot = use_hook(boot_theme);
    let themes = Themes {
        catalogue: use_signal(|| boot.catalogue.clone()),
        active: use_signal(|| boot.active.clone()),
        applied: use_signal(|| boot.applied.clone()),
    };
    use_context_provider(|| themes);
    use_hook(move || Rc::new(watch_system_preferences(themes)));
    // A link the phone app was started with is the first page (FR-603).
    use_hook(|| {
        if let Some(path) = super::link_in::take("start") {
            platform::replace(&path);
        }
    });
    // A guest's link opens the app in guest mode (FR-902): the group's player
    // and nothing of the signed-in app. Decided once, as the page loads, so
    // the hooks below run on every render or on none.
    if use_hook(|| super::guest_page::is_guest_path(&platform::current_path())) {
        return rsx! { super::guest_page::GuestRoot {} };
    }
    let mut route = use_signal(|| Route::parse(&platform::current_path()));
    // What Home and title pages last showed, and where each page was left,
    // for Back to draw them at once (FR-206).
    let revisit = use_context_provider(super::revisit::Revisit::new);
    use_hook(|| {
        let mut back = revisit.back;
        Rc::new(platform::on_pop_state(move |path| {
            back.set(true);
            route.set(Route::parse(&path))
        }))
    });
    // One while it runs arrives as a new page, not a return.
    use_hook(|| {
        let mut back = revisit.back;
        Rc::new(platform::on_opened_link(move |path| {
            back.set(false);
            route.set(Route::parse(&path))
        }))
    });
    // The tab names the page, and the item on it once that has loaded.
    let names = use_signal(HashMap::<ItemRef, String>::new);
    use_context_provider(|| PageNames(names));
    // Page changes since the page loaded: the first page is not announced.
    let mut page_changes = use_signal(|| 0u32);
    let announcer = use_context_provider(|| {
        PageAnnouncer(
            Signal::new(String::new()),
            Signal::new(None),
            Signal::new(false),
        )
    });
    let mut announced = announcer.0;
    // The visit and name last said: a second page with the same name (one
    // Together group after the list) is a new visit, said again.
    let mut last_said = announcer.1;
    let signed_out = announcer.2;
    use_effect(move || {
        let at = route();
        let names = names.read();
        let name = at.item().and_then(|id| names.get(&id)).map(String::as_str);
        platform::set_title(&at.page_title(name));
        // FR-704: a page change names the new page in the live line, once
        // its name is known.
        let visit = page_changes();
        // Signed out, the sign-in form is what shows whatever the route says:
        // no page of the last session is named over it.
        if !super::page_focus::may_announce(visit, signed_out()) {
            if last_said.peek().is_some() {
                last_said.set(None);
            }
            if !announced.peek().is_empty() {
                announced.set(String::new());
            }
            return;
        }
        let Some(said) = super::page_focus::spoken(&at, name) else {
            // A page with no name to say (yet): the last page's, if still on
            // its way, must not land on this one.
            if last_said.peek().is_some() {
                last_said.set(None);
            }
            if !announced.peek().is_empty() {
                announced.set(String::new());
            }
            return;
        };
        let now = Some((visit, said.clone()));
        if *last_said.peek() == now {
            return;
        }
        last_said.set(now.clone());
        // Emptied first, then filled after a beat, so a screen reader hears
        // a change even when the words are the same; a later visit's words
        // replace these before they land.
        announced.set(String::new());
        spawn(async move {
            platform::sleep_ms(ANNOUNCE_AFTER_MS).await;
            if *last_said.peek() == now && !*signed_out.peek() {
                announced.set(said);
            }
        });
    });
    // FR-704: a page change moves the focus to the new page's heading, so a
    // keyboard or screen reader starts there and not at the top of the frame.
    // The page last focused for: a route set again to the same page (a
    // library's filter rides in its address) is no page change.
    let mut focused_for = use_signal(|| route.peek().clone());
    use_effect(move || {
        let at = route();
        if *focused_for.peek() == at {
            return;
        }
        focused_for.set(at.clone());
        page_changes.with_mut(|n| *n += 1);
        let decision =
            super::page_focus::on_page_change(&at, super::shell::current().remote_driven());
        if decision != super::page_focus::Decision::Move {
            // A watch for the last page's heading is not this page's.
            platform::stop_page_focus_watch();
            platform::info(&format!(
                "pharos: page focus route={} verdict={} reason={}",
                at.name(),
                decision.label(),
                decision.reason()
            ));
            return;
        }
        spawn(async move {
            // After the render that puts the new page in.
            platform::sleep_ms(0).await;
            // Another page change came first: that one's focus, not this.
            if *focused_for.peek() != at {
                platform::info(&format!(
                    "pharos: page focus route={} verdict=leave reason=superseded",
                    at.name()
                ));
                return;
            }
            // A page still loading has no heading yet: the platform keeps
            // watch and moves the focus when one is added (`waiting`).
            let landed = platform::focus_page_start(super::views::MAIN_ID);
            platform::info(&format!(
                "pharos: page focus route={} verdict={} reason={} landed={landed}",
                at.name(),
                decision.label(),
                decision.reason()
            ));
        });
    });
    // One player for the session (spec 020): the stage follows the route,
    // and a play while it is compact stays where the listener is.
    let mut stage = use_signal(Stage::restore);
    use_context_provider(|| StageCtx(stage));
    // An audiobook's minute sleep timer outlives the per-part player.
    use_context_provider(|| super::audiobook::SleepTimer(Signal::new(None)));
    // Playback with nobody watching (051 G2): the sleep timer and the count
    // of episodes played by themselves outlive each item's player, and the
    // account's next-episode switch is read once for all of them.
    use_context_provider(|| super::unattended::Sleep(Signal::new(None)));
    use_context_provider(|| super::unattended::Unattended(Signal::new(0)));
    use_context_provider(|| super::unattended::NextEpisodeAuto(Signal::new(None)));
    // The TV remote's Back at the first page closes the player still
    // floating there before it leaves the app.
    use_hook(move || {
        Rc::new(platform::on_back_at_root(move || {
            let Some(item) = stage.peek().item else {
                return false;
            };
            stage.write().close();
            platform::info(&format!(
                "pharos: stage view=closed item={item} reason=back_at_root"
            ));
            true
        }))
    });
    // The F key put the page in fullscreen; the player leaving the full
    // view (Back, the floating window, Close) takes it out again.
    let shown_full = use_memo(move || {
        let s = stage.read();
        s.item.is_some() && s.view == View::Full
    });
    let mut was_full = use_signal(|| false);
    use_effect(move || {
        let full = shown_full();
        if *was_full.peek() && !full {
            platform::exit_page_fullscreen();
        }
        was_full.set(full);
    });
    // Shift+P / Shift+N and the media keys skip tracks from anywhere in
    // the page, for whichever player is on show (B562).
    let skips = use_context_provider(TrackSkipCtx::default);
    use_hook(move || {
        Rc::new(platform::on_track_skip(move |skip, source| {
            // Out of the cell while it runs, so a redraw it causes can set
            // the next one.
            let owner = skips.0.borrow().owner;
            let Some(mut on_skip) = skips.0.borrow_mut().on_skip.take() else {
                platform::info(&format!(
                    "pharos: track skip dir={} source={source} to=none reason=no_player",
                    skip.label()
                ));
                return false;
            };
            let taken = on_skip(skip, source);
            // Back unless its player let go meanwhile.
            let mut target = skips.0.borrow_mut();
            if target.owner == owner {
                target.on_skip.get_or_insert(on_skip);
            }
            taken
        }))
    });
    use_effect(move || {
        let at = route();
        super::report::note(&format!("route {}", at.path()));
        let item = stage.peek().item;
        let Some((next, view)) = stage.peek().routed(&at) else {
            return;
        };
        if let Some(view) = view {
            let view = if next.item.is_some() {
                view.label()
            } else {
                "closed"
            };
            platform::info(&format!(
                "pharos: stage view={view} item={} reason=nav",
                item.map(|i| i.to_string()).unwrap_or_default()
            ));
        }
        stage.set(next);
    });
    use_context_provider(|| {
        Nav(EventHandler::new(move |to: Route| {
            if plays_in_place(stage, &to, true) {
                return;
            }
            if *route.peek() != to {
                turn_on_nav(&route.peek(), &to);
                let (mut places, mut back) = (revisit.places, revisit.back);
                if let Some(y) = platform::scroll_y() {
                    places.write().put(route.peek().path(), y);
                }
                back.set(false);
                platform::push(&to.path());
                route.set(to);
            }
        }))
    });
    use_context_provider(|| {
        Replace(EventHandler::new(move |to: Route| {
            if plays_in_place(stage, &to, false) {
                return;
            }
            turn_on_nav(&route.peek(), &to);
            platform::replace(&to.path());
            route.set(to);
        }))
    });
    let replace = use_context::<Replace>();
    let mut group_view = use_signal(GroupView::default);
    let group_error = use_signal(|| None::<String>);
    // The store's pushes arrive outside the Dioxus runtime; this task is how
    // they reach the screens.
    let group_ui = use_coroutine(move |mut rx: UnboundedReceiver<Ui>| async move {
        let keeper = super::group_app::GroupKeeper::default();
        while let Some(ui) = rx.next().await {
            match ui {
                Ui::View(view) => {
                    keeper.keep(&view);
                    group_view.set(view);
                }
                Ui::Navigate(item) => replace.0.call(Route::Watch(item)),
            }
        }
    });
    use_context_provider(|| Together::new(group_view, group_error, group_ui));
    let route = route();
    rsx! {
        if backdrop::runs_behind(&route) {
            Backdrop {}
        }
        NativeApp { route }
        p {
            id: super::page_focus::ANNOUNCER_ID,
            class: "pharos-visually-hidden",
            role: "status",
            "{announced}"
        }
    }
}

/// The live line that names a page after a page change (FR-704), the visit
/// and name it is about to say, and whether the session is signed out. The
/// first two are emptied at sign-out with the page names they may carry,
/// which also calls off a name still on its way; the third keeps a page of
/// the last session from being named over the sign-in form.
#[derive(Clone, Copy)]
struct PageAnnouncer(Signal<String>, Signal<Option<(u32, String)>>, Signal<bool>);

/// How long the emptied live line waits before the page's name goes in.
const ANNOUNCE_AFTER_MS: u32 = 100;

/// A play the compact player takes in place of a navigation to the watch
/// page (spec 020 FR-001): the page stays and the stage plays the item.
/// `asked` is a navigation someone made, not the queue or a group moving on:
/// such a play opens full once it mounts as a video (B1411).
/// A sign-in this app made itself succeeded: the account it learns next
/// may claim the downloads on the device (051 FR-803). Another tab's
/// sign-in, or a resume, never does.
fn note_sign_in_made_here(reply: &SignInReply) {
    if super::machine::sign_in_error(reply).is_none() {
        super::offline_video::note_fresh_sign_in();
    }
}

fn plays_in_place(mut stage: Signal<Stage>, to: &Route, asked: bool) -> bool {
    if !matches!(to, Route::Watch(_)) || !stage.peek().compact_shown() {
        return false;
    }
    let taken = stage.write().takes(to, asked);
    if taken {
        let s = stage.peek();
        platform::info(&format!(
            "pharos: stage view={} item={} reason=play",
            s.view.label(),
            s.item.map(|i| i.to_string()).unwrap_or_default()
        ));
    }
    taken
}

/// How often to ask again for word times the aligner is
/// still working out (B499). An ask is a cache read on the server, and every
/// second between the answer being ready and the next ask is a second of
/// guessed fill (B937). The asks go on for as long as the server says the
/// words are pending: a song can wait behind others in the aligner's queue
/// and then take minutes, and giving up after a fixed count left the fill a
/// guess for the whole song (B1163). Leaving the song drops the task and
/// stops the asks. Each answer can carry more lines already timed
/// (ADR-0121), so a shorter wait shows each one sooner (B1326).
const ALIGN_ASK_MS: u32 = 2_000;

const PREFERS_DARK: &str = "(prefers-color-scheme: dark)";
const PREFERS_MORE_CONTRAST: &str = "(prefers-contrast: more)";
const IMPORT_ACCEPT: &str = ".toml,application/toml";
const THEME_MIME: &str = "application/toml";
/// The colour shown for a role when neither the draft nor its base resolves.
const UNRESOLVED: Rgba = Rgba {
    r: 0,
    g: 0,
    b: 0,
    a: 255,
};

/// The theme state every screen shares: the named themes, the choice (a
/// name or `auto`) and the name applied now.
#[derive(Clone, Copy)]
pub struct Themes {
    catalogue: Signal<Catalogue>,
    active: Signal<String>,
    applied: Signal<String>,
}

impl Themes {
    /// The theme applied now, resolved from the catalogue; reading it
    /// subscribes the caller to theme changes.
    pub fn applied_theme(&self) -> Option<Theme> {
        let name = self.applied.read();
        self.catalogue.read().resolve(&name).ok().map(|r| r.theme)
    }

    /// Apply the active choice and record the name applied. `auto` resolves
    /// against the system's preferences at this moment.
    fn apply_active(mut self) {
        let active = self.active.peek().clone();
        let (dark, more) = prefers();
        let catalogue = self.catalogue.peek();
        match theme::device::startup(&catalogue, Ok(Some(active)), dark, more) {
            Ok(startup) => {
                log_lines(&startup.lines);
                apply_theme(&startup.theme);
                self.applied.set(startup.theme.name);
            }
            Err(e) => warn_unavailable(&e),
        }
    }

    /// Make `name` the choice, apply it and store the choice. A failed
    /// store is logged; [`Self::choose_kept`] also hands it back.
    fn choose(self, name: String) {
        let _logged = self.choose_kept(name);
    }

    /// [`Self::choose`], answering why the device would not keep the choice
    /// when it would not: the choice still applies to this page.
    fn choose_kept(mut self, name: String) -> Result<(), String> {
        self.active.set(name);
        self.apply_active();
        self.store_active()
    }

    fn store_active(self) -> Result<(), String> {
        kept_setting(device::ACTIVE_KEY, &self.active.peek())
    }

    fn store_custom(self) {
        let json = device::custom_json(&self.catalogue.peek());
        store_setting(device::CUSTOM_KEY, &json);
    }

    /// The catalogue entry `name` changed: re-apply it when it is the active
    /// choice, and store the custom themes.
    fn catalogue_changed(self, name: &str) {
        if *self.active.peek() == name {
            self.apply_active();
        }
        self.store_custom();
    }

    /// The system's preferences changed: re-resolve when `auto` is chosen.
    fn follow_system(self) {
        if *self.active.peek() == device::AUTO {
            self.apply_active();
        }
    }
}

/// The device's catalogue and choices at start-up.
#[derive(Clone)]
struct Boot {
    catalogue: Catalogue,
    active: String,
    applied: String,
}

/// Load the custom themes, then apply the device's stored choice before the
/// first native paint, logging which theme and, on a fallback, why.
fn boot_theme() -> Boot {
    let device = this_device();
    platform::info(&format!(
        "pharos: device class={} shell={}",
        device.label(),
        super::shell::current().label()
    ));
    platform::apply_device(device);
    platform::apply_subtitle_size(stored_subtitle_size());
    platform::apply_subtitle_look(stored_subtitle_look());
    platform::apply_library_transition(stored_library_transition());
    platform::apply_overlay_effect(stored_overlay_effect());
    let mut catalogue = theme::shipped();
    log_lines(&device::load_custom(
        &mut catalogue,
        platform::stored_theme(device::CUSTOM_KEY),
    ));
    let stored = platform::stored_theme(device::ACTIVE_KEY);
    let auto = matches!(&stored, Ok(Some(name)) if name == device::AUTO);
    let (dark, more) = prefers();
    match device::startup(&catalogue, stored, dark, more) {
        Ok(startup) => {
            log_lines(&startup.lines);
            apply_theme(&startup.theme);
            let active = if auto {
                device::AUTO.to_owned()
            } else {
                startup.theme.name.clone()
            };
            Boot {
                catalogue,
                active,
                applied: startup.theme.name,
            }
        }
        Err(e) => {
            warn_unavailable(&e);
            Boot {
                catalogue,
                active: theme::DEFAULT.to_owned(),
                applied: theme::DEFAULT.to_owned(),
            }
        }
    }
}

/// Keep the two system-preference listeners for the page's life; a change
/// re-resolves `auto`.
fn watch_system_preferences(themes: Themes) -> [platform::MediaWatch; 2] {
    [
        platform::on_media_change(PREFERS_DARK, move || themes.follow_system()),
        platform::on_media_change(PREFERS_MORE_CONTRAST, move || themes.follow_system()),
    ]
}

fn prefers() -> (bool, bool) {
    (
        platform::prefers(PREFERS_DARK),
        platform::prefers(PREFERS_MORE_CONTRAST),
    )
}

/// Set the page's tokens in one style write. A failure is logged and the
/// page keeps the tokens it had.
fn apply_theme(theme: &Theme) {
    if let Err(e) = platform::apply_tokens(&css::declarations(theme)) {
        platform::warn(&format!(
            "pharos: theme apply failed name={} error={e}",
            theme.name
        ));
    }
}

fn warn_unavailable(e: &ThemeError) {
    platform::warn(&format!(
        "pharos: theme unavailable reason={} keeping=pharos.css",
        e.label()
    ));
}

fn log_lines(lines: &[device::Line]) {
    for line in lines {
        match line {
            device::Line::Info(l) => platform::info(l),
            device::Line::Warn(l) => {
                platform::warn(l);
                if l.starts_with("pharos: theme fallback") {
                    platform::report_event(pharos_client::api::ClientEvent {
                        kind: pharos_client::api::ClientEventKind::ThemeFallback,
                        level: pharos_client::api::ClientLevel::Warn,
                        route: String::new(),
                        fields: vec![("line", l.clone())],
                    });
                }
            }
        }
    }
}

/// The integrity scan's damaged spans, when they describe the file playing:
/// only the primary file is scanned, so another version has none (B1160).
fn scanned_spans(p: &Playing) -> Vec<pharos_client::api::DamageSpan> {
    let primary = p.version.is_empty()
        || p.detail
            .versions
            .iter()
            .any(|v| v.primary && v.id == p.version);
    match (&p.detail.damage, primary) {
        (Some(d), true) => d.ranges.clone(),
        _ => Vec::new(),
    }
}

/// The spans this device skipped in a file before (B1160).
fn stored_skips(item: ItemRef, version: &str) -> Vec<pharos_client::api::DamageSpan> {
    let key = damage::skipped_key(item, version);
    match platform::stored_theme(&key) {
        Ok(stored) => stored
            .as_deref()
            .map_or_else(Vec::new, damage::parse_skipped),
        Err(e) => {
            platform::warn(&signal::storage_failed(&key, &e));
            Vec::new()
        }
    }
}

fn remember_skip(item: ItemRef, version: &str, from_ms: u64, to_ms: u64) {
    let spans = damage::remember_skip(&stored_skips(item, version), from_ms, to_ms);
    store_setting(
        &damage::skipped_key(item, version),
        &damage::format_skipped(&spans),
    );
}

/// The tab's queue from before a reload, if one was read back; it is held
/// until the signed-in user is known. A record that cannot be read is logged
/// with its reason and dropped.
fn restore_queue() -> Option<Queue> {
    let text = match platform::session_get(super::queue::QUEUE_KEY) {
        Ok(Some(text)) => text,
        Ok(None) => return None,
        Err(e) => {
            platform::warn(&format!(
                "pharos: queue restore failed reason=unreadable error={e}"
            ));
            return None;
        }
    };
    match Queue::restore(&text) {
        Ok(queue) => {
            platform::info(&format!(
                "pharos: queue restored upcoming={} shuffled={}",
                queue.upcoming().len(),
                queue.shuffled()
            ));
            Some(queue)
        }
        Err(e) => {
            let reason = match e {
                super::queue::RestoreError::Unbound => "unbound",
                _ => "invalid",
            };
            platform::warn(&format!(
                "pharos: queue restore failed reason={reason} error={e}"
            ));
            None
        }
    }
}

/// Ties the queue to the signed-in user once known; a queue another user
/// left (its stored copy not cleared at their sign-out) is dropped.
fn claim_queue(mut queue: Signal<Queue>, mut held: Signal<Option<Queue>>, user: &str) {
    if let Some(saved) = held.write().take() {
        if queue.write().adopt(saved, user) {
            platform::info(&format!(
                "pharos: queue adopted upcoming={}",
                queue.peek().upcoming().len()
            ));
        } else {
            platform::info("pharos: queue dropped reason=another-user-or-replaced");
        }
        return;
    }
    if queue.peek().owner() == Some(user) {
        return;
    }
    if queue.write().claim(user) {
        platform::info("pharos: queue dropped reason=another-user");
    }
}

/// Keeps the queue for the tab. A failure is logged once per reason, as the
/// queue changes with every song.
fn store_queue(text: &str) {
    thread_local! {
        static LAST_ERROR: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    }
    let result = platform::session_set(super::queue::QUEUE_KEY, text);
    LAST_ERROR.with_borrow_mut(|last| match result {
        Ok(()) => *last = None,
        Err(e) if last.as_deref() != Some(e.as_str()) => {
            platform::warn(&format!("pharos: queue not stored error={e}"));
            *last = Some(e);
        }
        Err(_) => {}
    });
}

/// Stores one device setting, logging a failure.
fn store_setting(key: &str, value: &str) {
    let _logged = kept_setting(key, value);
}

/// [`store_setting`], handing a failure back to say so to the viewer.
fn kept_setting(key: &str, value: &str) -> Result<(), String> {
    platform::store_theme(key, value)
        .inspect_err(|e| platform::warn(&signal::storage_failed(key, e)))
}

thread_local! {
    /// The viewer's playback speed this session (T038-305), which a new
    /// player starts at.
    static LAST_SPEED: Cell<f64> = const { Cell::new(1.0) };
}

thread_local! {
    /// The viewer's last volume and mute this page load, so a player keeps it
    /// even where `localStorage` cannot be written.
    static LAST_VOLUME: Cell<Option<(f64, bool)>> = const { Cell::new(None) };
}

/// The viewer's last volume and mute: this page load's, else the stored one.
fn last_volume() -> Option<(f64, bool, &'static str)> {
    if let Some((volume, muted)) = LAST_VOLUME.get() {
        return Some((volume, muted, "page"));
    }
    let stored = match platform::stored_theme(VOLUME_KEY) {
        Ok(stored) => stored?,
        Err(e) => {
            platform::warn(&format!("pharos: volume storage read failed error={e}"));
            return None;
        }
    };
    match parse_volume_setting(&stored) {
        Some((volume, muted)) => Some((volume, muted, "storage")),
        None => {
            platform::warn(&format!(
                "pharos: volume not restored reason=unreadable stored={stored:?}"
            ));
            None
        }
    }
}

/// Set the new media element to `last`, the viewer's last volume.
fn restore_volume(media_id: &str, last: Option<(f64, bool, &'static str)>) {
    let last = if platform::owns_volume() {
        last
    } else {
        Some((1.0, false, "device"))
    };
    if let Some((volume, muted, from)) = last {
        platform::set_volume(media_id, volume, muted);
        platform::info(&format!(
            "pharos: volume restored volume={volume:.3} muted={muted} from={from} media={media_id}"
        ));
    }
}

fn remember_volume(volume: f64, muted: bool) {
    LAST_VOLUME.set(Some((volume, muted)));
    if let Err(e) = platform::store_theme(VOLUME_KEY, &volume_setting(volume, muted)) {
        platform::warn(&format!("pharos: volume storage write failed error={e}"));
    }
}

/// The capabilities to negotiate `kind` with: what the browser decodes, and
/// for video the maximum bitrate the viewer chose (0, Auto, unless they set
/// one). The choice limits video only: a song above it still plays as stored.
fn negotiation_capabilities(kind: ItemKind, auto: u64) -> pharos_client::api::Capabilities {
    let chosen = stored_bitrate(MAX_BITRATE_KEY, parse_max_bitrate);
    // The Rust engine picks the quality itself: a cap auto quality settled on
    // under hls.js would otherwise hold the server's ladder down for good.
    let auto = quality::auto_in_force(auto, hls_engine_adapts());
    let caps = with_max_bitrate(
        platform::capabilities(),
        kind,
        quality::effective_cap(chosen, auto),
    );
    platform::info(&format!(
        "pharos: playback max_bitrate={} chosen={} auto={} kind={kind:?}",
        max_bitrate_label(caps.max_bitrate),
        max_bitrate_label(chosen),
        max_bitrate_label(auto)
    ));
    caps
}

/// The bitrate stored under `key`, read by `parse`; 0 when none. The warn
/// text names the key's last segment (`max_bitrate`, `auto_rung`).
fn stored_bitrate(key: &str, parse: impl Fn(&str) -> u64) -> u64 {
    match platform::stored_theme(key) {
        Ok(stored) => stored.as_deref().map_or(0, parse),
        Err(e) => {
            let name = key.rsplit('.').next().unwrap_or(key);
            platform::warn(&format!("pharos: {name} storage read failed error={e}"));
            0
        }
    }
}

fn store_bitrate(key: &str, bps: u64) {
    store_bitrate_value(key, &bps.to_string());
}

/// Remember `bps` as the cap auto quality settled on, stamped with now so it
/// lapses (B1487).
fn store_rung(bps: u64) {
    store_bitrate_value(
        quality::AUTO_RUNG_KEY,
        &quality::format_rung(bps, now_ms_u64()),
    );
}

fn store_bitrate_value(key: &str, value: &str) {
    if let Err(e) = platform::store_theme(key, value) {
        let name = key.rsplit('.').next().unwrap_or(key);
        platform::warn(&format!("pharos: {name} storage write failed error={e}"));
    }
}

thread_local! {
    /// The subtitle size chosen on this page load. It outranks storage, so a
    /// choice the browser refused to keep still shows and applies until a
    /// reload.
    static SESSION_SUBTITLE_SIZE: Cell<Option<SubtitleSize>> = const { Cell::new(None) };
}

/// The viewer's subtitle size: this page load's choice, else the stored one,
/// else Medium.
fn stored_subtitle_size() -> SubtitleSize {
    if let Some(size) = SESSION_SUBTITLE_SIZE.with(Cell::get) {
        return size;
    }
    match platform::stored_theme(SUBTITLE_SIZE_KEY) {
        Ok(stored) => stored
            .as_deref()
            .map_or(SubtitleSize::Medium, SubtitleSize::parse),
        Err(e) => {
            platform::warn(&format!(
                "pharos: subtitle_size storage read failed error={e}"
            ));
            SubtitleSize::Medium
        }
    }
}

/// Keep `size` for this page load and try to save it on the device. The
/// write's error comes back so the page can say the choice was not kept.
/// Keeps `size` for this device and draws subtitles at it now, lifting the
/// cues on screen. The size applies even when it could not be kept.
fn set_subtitle_size(size: SubtitleSize) -> Result<(), String> {
    let kept = store_subtitle_size(size);
    platform::apply_subtitle_size(size);
    platform::relift_cues(VIDEO_ID);
    platform::info(&format!("pharos: subtitle_size set={}", size.as_str()));
    kept
}

thread_local! {
    /// The subtitle look chosen on this page load; like the size, it
    /// outranks storage so a choice the browser refused still applies.
    static SESSION_SUBTITLE_LOOK: Cell<Option<SubtitleLook>> = const { Cell::new(None) };
}

/// The viewer's subtitle colour, background and height (051 FR-301): this
/// page load's choice, else the stored ones, else white on a shade at the
/// normal height. Each part is kept under its own key, like the size.
fn stored_subtitle_look() -> SubtitleLook {
    if let Some(look) = SESSION_SUBTITLE_LOOK.with(Cell::get) {
        return look;
    }
    let read = |key: &str| match platform::stored_theme(key) {
        Ok(stored) => stored.unwrap_or_default(),
        Err(e) => {
            platform::warn(&format!(
                "pharos: subtitle_look storage read failed key={key} error={e}"
            ));
            String::new()
        }
    };
    SubtitleLook {
        colour: subtitle_look::Colour::parse(&read(subtitle_look::COLOUR_KEY)),
        background: subtitle_look::Background::parse(&read(subtitle_look::BACKGROUND_KEY)),
        height: subtitle_look::Height::parse(&read(subtitle_look::HEIGHT_KEY)),
    }
}

/// The subtitle look every screen shows: the Playback page and the player
/// read and write this one value, so a choice made on one is the other's
/// at once (CR 5048248065: the player kept its own copy from mount and a
/// pick there saved the stale parts back).
static SUBTITLE_LOOK: GlobalSignal<SubtitleLook> = Signal::global(stored_subtitle_look);

/// Keeps `look` for this device and draws subtitles with it now, relifting
/// the cues on screen for a new height. It applies even when it could not
/// be kept; the first write error comes back so the page can say so.
fn set_subtitle_look(look: SubtitleLook) -> Result<(), String> {
    SESSION_SUBTITLE_LOOK.with(|s| s.set(Some(look)));
    *SUBTITLE_LOOK.write() = look;
    let mut kept = Ok(());
    for (key, value) in [
        (subtitle_look::COLOUR_KEY, look.colour.as_str()),
        (subtitle_look::BACKGROUND_KEY, look.background.as_str()),
        (subtitle_look::HEIGHT_KEY, look.height.as_str()),
    ] {
        if let Err(e) = platform::store_theme(key, value) {
            platform::warn(&format!(
                "pharos: subtitle_look storage write failed key={key} error={e}"
            ));
            if kept.is_ok() {
                kept = Err(e);
            }
        }
    }
    platform::apply_subtitle_look(look);
    platform::relift_cues(VIDEO_ID);
    platform::info(&look.line());
    kept
}

/// How this device shows a packed 3D version (V922: kept on the device
/// alone); one eye when nothing is kept.
fn stored_view_mode() -> ViewMode {
    match platform::stored_theme(stereo::VIEW_MODE_KEY) {
        Ok(stored) => stored.as_deref().map_or(ViewMode::OneEye, ViewMode::parse),
        Err(e) => {
            platform::warn(&format!(
                "pharos: stereo view storage read failed error={e}"
            ));
            ViewMode::OneEye
        }
    }
}

/// Keeps `mode` on this device. It applies for this player even when the
/// browser refused to keep it.
fn store_view_mode(mode: ViewMode) {
    platform::info(&format!("pharos: stereo view set={}", mode.as_str()));
    if let Err(e) = platform::store_theme(stereo::VIEW_MODE_KEY, mode.as_str()) {
        platform::warn(&format!("pharos: stereo view not kept error={e}"));
    }
}

fn store_subtitle_size(size: SubtitleSize) -> Result<(), String> {
    SESSION_SUBTITLE_SIZE.with(|s| s.set(Some(size)));
    platform::store_theme(SUBTITLE_SIZE_KEY, size.as_str()).inspect_err(|e| {
        platform::warn(&format!(
            "pharos: subtitle_size storage write failed error={e}"
        ));
    })
}

thread_local! {
    /// The library transition chosen on this page load; it outranks storage
    /// as [`SESSION_SUBTITLE_SIZE`] does.
    static SESSION_LIBRARY_TRANSITION: Cell<Option<LibraryTransition>> = const { Cell::new(None) };
}

/// The viewer's library card transition: this page load's choice, else the
/// stored one, else Fade.
fn stored_library_transition() -> LibraryTransition {
    if let Some(fx) = SESSION_LIBRARY_TRANSITION.with(Cell::get) {
        return fx;
    }
    match platform::stored_theme(LIBRARY_TRANSITION_KEY) {
        Ok(stored) => stored
            .as_deref()
            .map_or(LibraryTransition::default(), LibraryTransition::parse),
        Err(e) => {
            platform::warn(&format!(
                "pharos: library_transition storage read failed error={e}"
            ));
            LibraryTransition::default()
        }
    }
}

/// Keep `fx` for this page load and try to save it on the device. The
/// write's error comes back so the page can say the choice was not kept.
fn store_library_transition(fx: LibraryTransition) -> Result<(), String> {
    SESSION_LIBRARY_TRANSITION.with(|s| s.set(Some(fx)));
    platform::store_theme(LIBRARY_TRANSITION_KEY, fx.as_str()).inspect_err(|e| {
        platform::warn(&format!(
            "pharos: library_transition storage write failed error={e}"
        ));
    })
}

thread_local! {
    /// The controls effect chosen on this page load; it outranks storage as
    /// [`SESSION_SUBTITLE_SIZE`] does.
    static SESSION_OVERLAY_EFFECT: Cell<Option<OverlayEffect>> = const { Cell::new(None) };
}

/// The viewer's controls effect: this page load's choice, else the stored
/// one, else Fade.
fn stored_overlay_effect() -> OverlayEffect {
    if let Some(fx) = SESSION_OVERLAY_EFFECT.with(Cell::get) {
        return fx;
    }
    match platform::stored_theme(OVERLAY_EFFECT_KEY) {
        Ok(stored) => stored
            .as_deref()
            .map_or(OverlayEffect::default(), OverlayEffect::parse),
        Err(e) => {
            platform::warn(&format!(
                "pharos: overlay_effect storage read failed error={e}"
            ));
            OverlayEffect::default()
        }
    }
}

/// Keep `fx` for this page load and try to save it on the device. The
/// write's error comes back so the page can say the choice was not kept.
fn store_overlay_effect(fx: OverlayEffect) -> Result<(), String> {
    SESSION_OVERLAY_EFFECT.with(|s| s.set(Some(fx)));
    platform::store_theme(OVERLAY_EFFECT_KEY, fx.as_str()).inspect_err(|e| {
        platform::warn(&format!(
            "pharos: overlay_effect storage write failed error={e}"
        ));
    })
}

thread_local! {
    /// The subtitle effects level chosen on this page load; it outranks
    /// storage as [`SESSION_SUBTITLE_SIZE`] does.
    static SESSION_EFFECTS_LEVEL: Cell<Option<EffectsLevel>> = const { Cell::new(None) };
}

/// The viewer's subtitle effects level: this page load's choice, else the
/// stored one, else Subtle.
fn stored_effects_level() -> EffectsLevel {
    if let Some(level) = SESSION_EFFECTS_LEVEL.with(Cell::get) {
        return level;
    }
    match platform::stored_theme(EFFECTS_LEVEL_KEY) {
        Ok(stored) => stored
            .as_deref()
            .map_or(EffectsLevel::default(), EffectsLevel::parse),
        Err(e) => {
            platform::warn(&format!(
                "pharos: effects_level storage read failed error={e}"
            ));
            EffectsLevel::default()
        }
    }
}

/// Keep `level` for this page load and try to save it on the device. The
/// write's error comes back so the page can say the choice was not kept.
fn store_effects_level(level: EffectsLevel) -> Result<(), String> {
    SESSION_EFFECTS_LEVEL.with(|s| s.set(Some(level)));
    platform::store_theme(EFFECTS_LEVEL_KEY, level.as_str()).inspect_err(|e| {
        platform::warn(&format!(
            "pharos: effects_level storage write failed error={e}"
        ));
    })
}

thread_local! {
    /// The speaker colours switch set on this page load; it outranks storage
    /// as [`SESSION_EFFECTS_LEVEL`] does.
    static SESSION_SPEAKER_COLOURS: Cell<Option<bool>> = const { Cell::new(None) };
}

/// The viewer's speaker colours switch: this page load's choice, else the
/// stored one, else off.
fn stored_speaker_colours() -> bool {
    if let Some(on) = SESSION_SPEAKER_COLOURS.with(Cell::get) {
        return on;
    }
    match platform::stored_theme(SPEAKER_COLOURS_KEY) {
        Ok(stored) => stored.as_deref() == Some("on"),
        Err(e) => {
            platform::warn(&format!(
                "pharos: speaker_colours storage read failed error={e}"
            ));
            false
        }
    }
}

/// Keep `on` for this page load and try to save it on the device. The
/// write's error comes back so the page can say the choice was not kept.
fn store_speaker_colours(on: bool) -> Result<(), String> {
    SESSION_SPEAKER_COLOURS.with(|s| s.set(Some(on)));
    platform::store_theme(SPEAKER_COLOURS_KEY, if on { "on" } else { "off" }).inspect_err(|e| {
        platform::warn(&format!(
            "pharos: speaker_colours storage write failed error={e}"
        ));
    })
}

thread_local! {
    /// The effects detail chosen on this page load; it outranks storage as
    /// [`SESSION_EFFECTS_LEVEL`] does.
    static SESSION_EFFECTS_DETAIL: Cell<Option<EffectsDetail>> = const { Cell::new(None) };
}

/// The viewer's effects detail: this page load's choice, else the stored
/// one, else Auto.
fn stored_effects_detail() -> EffectsDetail {
    if let Some(detail) = SESSION_EFFECTS_DETAIL.with(Cell::get) {
        return detail;
    }
    match platform::stored_theme(EFFECTS_DETAIL_KEY) {
        Ok(stored) => stored
            .as_deref()
            .map_or(EffectsDetail::default(), EffectsDetail::parse),
        Err(e) => {
            platform::warn(&format!(
                "pharos: effects_detail storage read failed error={e}"
            ));
            EffectsDetail::default()
        }
    }
}

/// Keep `detail` for this page load and try to save it on the device. The
/// write's error comes back so the page can say the choice was not kept.
fn store_effects_detail(detail: EffectsDetail) -> Result<(), String> {
    SESSION_EFFECTS_DETAIL.with(|s| s.set(Some(detail)));
    platform::store_theme(EFFECTS_DETAIL_KEY, detail.as_str()).inspect_err(|e| {
        platform::warn(&format!(
            "pharos: effects_detail storage write failed error={e}"
        ));
    })
}

thread_local! {
    /// The tier this device dropped to on this page load; it outranks storage
    /// as [`SESSION_EFFECTS_LEVEL`] does.
    static SESSION_TIER_DROP: Cell<Option<Tier>> = const { Cell::new(None) };
}

/// The tier this device last dropped to (spec 028 FR-019): this page load's
/// drop, else the stored one, else none.
fn stored_tier_drop() -> Option<Tier> {
    if let Some(tier) = SESSION_TIER_DROP.with(Cell::get) {
        return Some(tier);
    }
    match platform::stored_theme(TIER_DROP_KEY) {
        Ok(stored) => stored
            .as_deref()
            .and_then(|v| parse_tier_drop(v, now_ms_u64())),
        Err(e) => {
            platform::warn(&format!("pharos: tier_drop storage read failed error={e}"));
            None
        }
    }
}

/// Keep `tier` as this device's cap for this page load and try to save it
/// with the time. A cap never rises: the lower of `tier` and the one already
/// held is kept.
fn store_tier_drop(tier: Tier) -> Result<(), String> {
    let keep = stored_tier_drop().map_or(tier, |held| held.min(tier));
    SESSION_TIER_DROP.with(|s| s.set(Some(keep)));
    platform::store_theme(TIER_DROP_KEY, &format_tier_drop(keep, now_ms_u64())).inspect_err(|e| {
        platform::warn(&format!("pharos: tier_drop storage write failed error={e}"));
    })
}

/// Forget this device's tier cap, so the next styled track starts at its own
/// tier again; the frame-drop watch sets a new cap if it still cannot keep
/// up (B1214).
fn clear_tier_drop() -> Result<(), String> {
    SESSION_TIER_DROP.with(|s| s.set(None));
    platform::store_theme(TIER_DROP_KEY, "").inspect_err(|e| {
        platform::warn(&format!("pharos: tier_drop storage clear failed error={e}"));
    })
}

/// The media query for a viewer who asked for less motion.
const REDUCED_MOTION: &str = "(prefers-reduced-motion: reduce)";

/// `(max-width)` below which a coarse-pointer device counts as a phone.
const NARROW_SCREEN: &str = "(max-width: 600px)";

/// What kind of screen this page runs on: a TV gets the ten-foot layout
/// and starts styled subtitles at the TV tier.
pub(crate) fn this_device() -> DeviceClass {
    device_class(
        &platform::user_agent(),
        platform::prefers("(pointer: coarse)"),
        platform::prefers(NARROW_SCREEN),
        super::shell::current(),
    )
}

/// The tier a styled subtitle track is first fetched at on this device, and
/// the log line saying why.
fn current_starting_tier() -> Tier {
    let device = this_device();
    let reduced_motion = platform::prefers(REDUCED_MOTION);
    let remembered = stored_tier_drop();
    let detail = stored_effects_detail();
    let tier = starting_tier(device, reduced_motion, remembered, detail);
    platform::info(&starting_tier_line(
        tier,
        device,
        reduced_motion,
        remembered,
        detail,
    ));
    tier
}

/// How often the player reads the video's dropped frames while a generated
/// styled track shows; one second is a fine-enough grain for a 10 s window.
const QUALITY_SAMPLE_MS: u32 = 1_000;
/// Samples in a row without renderer counters before warning: the TV page
/// posts them at most once a second, so the first sample after ready can
/// come before any message has carried them.
const UNCOUNTED_WARN_SAMPLES: u32 = 3;

/// Feed the video's frame counters, and the renderer's own when it counts
/// them, to `watch`; a drop is remembered for the device, logged and
/// reported, and the new tier comes back. A window whose dropped frames were
/// the video's own is logged and keeps the tier (B667).
fn on_quality_sample(
    watch: &mut TierDrop,
    renderer: &str,
    now_ms: u64,
    (dropped_total, presented_total): (u64, u64),
    renderer_frames: Option<RendererFrames>,
    counting: bool,
) -> Option<Tier> {
    let drop = match watch.judge(
        now_ms,
        dropped_total,
        presented_total,
        renderer_frames,
        counting,
    ) {
        TierVerdict::Hold => return None,
        TierVerdict::Spared(spared) => {
            platform::info(&tier_spared_line(&spared));
            return None;
        }
        TierVerdict::Drop(drop) => drop,
    };
    platform::info(&tier_drop_line(&drop));
    platform::report_event(tier_drop_report(renderer, &drop));
    // A failed write is already warned about; the drop holds for this load.
    let _ = store_tier_drop(drop.to);
    Some(drop.to)
}

/// `caps` with the bitrate to negotiate `kind` with, from the viewer's
/// `chosen` limit.
fn with_max_bitrate(
    mut caps: pharos_client::api::Capabilities,
    kind: ItemKind,
    chosen: u64,
) -> pharos_client::api::Capabilities {
    caps.max_bitrate = video_max_bitrate(kind, chosen);
    caps
}

/// The viewer's maximum-quality choice applies to video, never to audio.
fn video_max_bitrate(kind: ItemKind, chosen: u64) -> u64 {
    if kind == ItemKind::Audio {
        0
    } else {
        chosen
    }
}

thread_local! {
    /// The crossfade length this page load, in seconds, once read or set.
    static CROSSFADE_S: Cell<Option<u32>> = const { Cell::new(None) };
}

/// The listener's crossfade length in seconds; 0 (off) unless they chose one.
pub(super) fn crossfade_seconds() -> u32 {
    if let Some(seconds) = CROSSFADE_S.get() {
        return seconds;
    }
    let seconds = match platform::stored_theme(CROSSFADE_KEY) {
        Ok(stored) => stored.as_deref().map_or(0, parse_crossfade),
        Err(e) => {
            platform::warn(&format!("pharos: crossfade storage read failed error={e}"));
            0
        }
    };
    CROSSFADE_S.set(Some(seconds));
    seconds
}

/// Whether an HLS stream on this device plays through an engine that adapts
/// its own quality.
fn hls_engine_adapts() -> bool {
    resolve_engine(
        true,
        platform::plays_hls(),
        platform::has_mse(),
        platform::hls_engine_used,
    )
    .engine
    .adapts_quality()
}

thread_local! {
    /// The episode turn choice this page load, once read or set.
    static EPISODE_TURN: Cell<Option<EpisodeTurn>> = const { Cell::new(None) };
}

/// The viewer's episode turn choice; [`EpisodeTurn::Turn`] unless they chose Off.
fn stored_episode_turn() -> EpisodeTurn {
    if let Some(choice) = EPISODE_TURN.get() {
        return choice;
    }
    let choice = match platform::stored_theme(EPISODE_TURN_KEY) {
        Ok(stored) => stored
            .as_deref()
            .map_or_else(EpisodeTurn::default, EpisodeTurn::parse),
        Err(e) => {
            platform::warn(&format!(
                "pharos: episode_turn storage read failed error={e}"
            ));
            EpisodeTurn::default()
        }
    };
    EPISODE_TURN.set(Some(choice));
    choice
}

fn store_episode_turn(choice: EpisodeTurn) -> Result<(), String> {
    EPISODE_TURN.set(Some(choice));
    platform::info(&format!("pharos: episode_turn set={}", choice.as_str()));
    platform::store_theme(EPISODE_TURN_KEY, choice.as_str()).inspect_err(|e| {
        platform::warn(&format!(
            "pharos: episode_turn storage write failed error={e}"
        ));
    })
}

/// A navigation to the watch page: turn from the episode on screen, or get
/// ready to turn onto the one being opened once it is known to be a video.
fn turn_on_nav(from: &Route, to: &Route) {
    let direction = turn::take_direction();
    let Route::Watch(next) = to else {
        return;
    };
    if !turn::wanted(stored_episode_turn(), platform::prefers(REDUCED_MOTION)) {
        return;
    }
    let item = next.to_string();
    match from {
        Route::Watch(now) if now != next => {
            platform::turn_begin(&item, direction);
        }
        Route::Watch(_) => {}
        _ => platform::turn_expect(&item, direction),
    }
}

thread_local! {
    /// Whether group reactions show, once read or set this page load.
    static REACTIONS_SHOWN: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Whether this device shows and sends group reactions (FR-907). Read from
/// storage once per page load: the watch page asks on every draw.
pub(super) fn reactions_shown() -> bool {
    if let Some(shown) = REACTIONS_SHOWN.get() {
        return shown;
    }
    let shown = match platform::stored_theme(super::playback::REACTIONS_KEY) {
        Ok(stored) => super::playback::reactions_shown_from(stored.as_deref()),
        Err(e) => {
            platform::warn(&format!("pharos: reactions storage read failed error={e}"));
            true
        }
    };
    REACTIONS_SHOWN.set(Some(shown));
    shown
}

/// Turn group reactions on or off on this device, kept in local storage.
fn set_reactions_shown(on: bool) -> Result<(), String> {
    REACTIONS_SHOWN.set(Some(on));
    let value = if on { "on" } else { "off" };
    platform::info(&format!("pharos: reactions set={value}"));
    platform::store_theme(super::playback::REACTIONS_KEY, value).map_err(|e| e.to_string())
}

pub(super) fn set_crossfade_seconds(seconds: u32) {
    CROSSFADE_S.set(Some(seconds));
    platform::info(&format!("pharos: crossfade set seconds={seconds}"));
    if let Err(e) = platform::store_theme(CROSSFADE_KEY, &seconds.to_string()) {
        platform::warn(&format!("pharos: crossfade storage write failed error={e}"));
    }
}

/// How often a fade steps the volume; a hidden tab's timers may run slower,
/// which only makes the steps coarser.
const FADE_STEP_MS: u32 = 50;

/// Ramp the media element `id`'s volume from `from` to `to` over `fade_ms`,
/// unless `cancel` is set first. Dropped with the player that spawned it.
async fn fade(id: &'static str, from: f64, to: f64, fade_ms: u64, cancel: Rc<Cell<bool>>) {
    let start = platform::now_ms();
    #[allow(clippy::cast_precision_loss)]
    let fade_ms = fade_ms as f64;
    loop {
        if cancel.get() {
            return;
        }
        let elapsed = platform::now_ms() - start;
        let muted = platform::media_state(id).muted;
        platform::set_volume(id, fade_volume(from, to, elapsed, fade_ms), muted);
        if elapsed >= fade_ms {
            return;
        }
        platform::sleep_ms(FADE_STEP_MS).await;
    }
}

/// How often a resume in flight reads the analyser (B563).
const RESUME_STEP_MS: u32 = 10;

/// A resume in flight, a count of resumes so a superseded watch stops, and
/// when the song was last paused.
#[derive(Default)]
struct ResumeState {
    count: u64,
    probe: Option<ResumeProbe>,
    /// `now_ms` of the pause the song is in; `None` while it plays.
    paused_at: Option<f64>,
}

type ResumeSlot = Rc<RefCell<ResumeState>>;

/// Log and send `report`, with the wake of the tap on [`VIDEO_ID`] as it
/// stands now (B735).
fn report_resume(report: ResumeReport) {
    let report = report.with_wake(platform::tap_wake(VIDEO_ID));
    platform::info(&report.line());
    platform::report_event(report.event());
}

/// Start timing a resume of `item` on the media element `id`, before
/// `play()` so its `playing` cannot come first. Returns the resume's number.
fn start_resume(id: &str, item: ResumeItem, slot: &ResumeSlot) -> u64 {
    let (n, superseded) = {
        let mut slot = slot.borrow_mut();
        let superseded = slot.probe.as_mut().and_then(ResumeProbe::superseded);
        slot.count = slot.count.wrapping_add(1);
        slot.probe = Some(ResumeProbe::start(
            platform::now_ms(),
            platform::resume_context(id),
            item,
            slot.paused_at,
        ));
        (slot.count, superseded)
    };
    if let Some(report) = superseded {
        report_resume(report);
    }
    n
}

/// Keep the paused song's output warm, then rest it (B734, V683): a tap's
/// running `AudioContext` holds the output stream open through the pause,
/// so the sound server leaves the device awake for the resume. A pause still
/// unbroken after [`super::resume::REST_AFTER_PAUSE_MS`] suspends the
/// context; the play that ends it wakes the context first.
async fn rest_after_pause(slot: ResumeSlot, paused_at: f64) {
    let state = platform::resume_context(VIDEO_ID)
        .audio
        .map_or_else(|| "untapped".to_owned(), |a| a.context_state);
    platform::info(&format!(
        "pharos: audio output warm reason=paused context_state={state} rest_after_ms={}",
        super::resume::REST_AFTER_PAUSE_MS
    ));
    // Lossless: the constant is a whole number of ms well inside u32.
    platform::sleep_ms(super::resume::REST_AFTER_PAUSE_MS as u32).await;
    if slot.borrow().paused_at != Some(paused_at)
        || !super::resume::rests(paused_at, platform::now_ms())
    {
        return;
    }
    match platform::rest_tap(VIDEO_ID) {
        Some(state) => platform::info(&format!(
            "pharos: audio output rest reason=paused_too_long state_before={state}"
        )),
        None => platform::info("pharos: audio output rest reason=untapped state_before=none"),
    }
}

/// Measure resume number `resume` of the media element `id` until it
/// sounds, is paused again, or times out (V473).
async fn watch_resume(id: &'static str, slot: ResumeSlot, resume: u64) {
    loop {
        platform::sleep_ms(RESUME_STEP_MS).await;
        let report = {
            let mut slot = slot.borrow_mut();
            if slot.count != resume {
                return;
            }
            let Some(probe) = slot.probe.as_mut() else {
                return;
            };
            if probe.done() {
                return;
            }
            probe.frame(platform::now_ms(), platform::tap_peak(id))
        };
        if let Some(report) = report {
            report_resume(report);
            return;
        }
    }
}

fn source_label(name: &str) -> Source {
    if theme::is_shipped(name) {
        Source::Shipped
    } else {
        Source::Local
    }
}

fn unknown_theme(name: &str) {
    platform::warn(&signal::fallback(
        name,
        source_label(name),
        &ThemeError::UnknownTheme {
            name: name.to_owned(),
        },
        "-",
    ));
}

fn bad_field(path: &str, value: &str) -> ThemeError {
    ThemeError::BadValue {
        path: path.to_owned(),
        value: value.to_owned(),
        expected: "a value the editor offers".to_owned(),
    }
}

fn notify(notice: Signal<Option<Notice>>, text: String, error: bool) {
    show(notice, Notice { text, error });
}

fn show(mut notice: Signal<Option<Notice>>, line: Notice) {
    notice.set(Some(line));
}

/// Store `source` as a custom theme. The outcome's lines are logged; the
/// saved name, or the reason for refusing, comes back.
fn save_theme(mut themes: Themes, source: String, from: Source) -> Result<String, String> {
    let outcome = {
        let mut catalogue = themes.catalogue.write();
        device::save(&mut catalogue, source, from)
    };
    match outcome {
        Ok(saved) => {
            log_lines(&saved.lines);
            Ok(saved.name)
        }
        Err(refusal) => {
            log_lines(&refusal.lines);
            Err(refusal.reason)
        }
    }
}

fn import(themes: Themes, notice: Signal<Option<Notice>>, source: String) {
    match save_theme(themes, source, Source::Import) {
        Ok(name) => {
            themes.catalogue_changed(&name);
            notify(notice, format!("Imported {name}"), false);
        }
        Err(reason) => notify(notice, reason, true),
    }
}

fn import_file(themes: Themes, notice: Signal<Option<Notice>>) {
    spawn(async move {
        match platform::pick_file(IMPORT_ACCEPT, doc::MAX_BYTES).await {
            Ok(Some(text)) => import(themes, notice, text),
            Ok(None) => {}
            Err(e) => {
                platform::warn(&signal::fallback("-", Source::Import, &e, "-"));
                notify(notice, e.to_string(), true);
            }
        }
    });
}

fn export(themes: Themes, notice: Signal<Option<Notice>>, name: &str) {
    let source = themes.catalogue.peek().get_source(name).map(str::to_owned);
    let Some(source) = source else {
        unknown_theme(name);
        return;
    };
    let filename = format!("{}.pharos-theme.toml", theme::slug(name));
    match platform::download(&filename, THEME_MIME, &source) {
        Ok(()) => platform::info(&signal::exported(name, source.len())),
        Err(e) => {
            platform::warn(&signal::fallback(name, source_label(name), &e, "-"));
            notify(notice, e.to_string(), true);
        }
    }
}

fn delete(
    mut themes: Themes,
    mut editing: Signal<Option<Editing>>,
    notice: Signal<Option<Notice>>,
    name: &str,
) {
    if theme::is_shipped(name) {
        platform::warn(&signal::fallback(
            name,
            Source::Shipped,
            &ThemeError::BadValue {
                path: "meta.name".to_owned(),
                value: name.to_owned(),
                expected: "a custom theme".to_owned(),
            },
            "-",
        ));
        return;
    }
    if !themes.catalogue.write().remove(name) {
        unknown_theme(name);
        return;
    }
    platform::info(&signal::deleted(name));
    let editing_it = editing
        .peek()
        .as_ref()
        .is_some_and(|state| state.base == name || state.draft.name() == Some(name));
    if editing_it {
        editing.set(None);
    }
    if *themes.active.peek() == name {
        themes.choose(theme::DEFAULT.to_owned());
    } else if editing_it {
        themes.apply_active();
    }
    themes.store_custom();
    notify(notice, format!("Deleted {name}"), false);
}

fn customise(
    themes: Themes,
    mut editing: Signal<Option<Editing>>,
    mut notice: Signal<Option<Notice>>,
    base: String,
) {
    let name = fresh_name(&themes.catalogue.peek(), &base);
    let draft = Draft::new(&name, &base);
    apply_preview(themes, &draft);
    editing.set(Some(Editing { draft, base }));
    notice.set(None);
}

fn edit_custom(
    themes: Themes,
    mut editing: Signal<Option<Editing>>,
    mut notice: Signal<Option<Notice>>,
    name: &str,
) {
    let source = themes.catalogue.peek().get_source(name).map(str::to_owned);
    let Some(source) = source else {
        unknown_theme(name);
        return;
    };
    match Draft::from_source(&source) {
        Ok(draft) => {
            let base = format::read(&source)
                .ok()
                .and_then(|(doc, _)| doc.extends().map(str::to_owned))
                .unwrap_or_else(|| theme::DEFAULT.to_owned());
            apply_preview(themes, &draft);
            editing.set(Some(Editing { draft, base }));
            notice.set(None);
        }
        Err(e) => {
            platform::warn(&signal::fallback(name, source_label(name), &e, "-"));
            notify(notice, e.to_string(), true);
        }
    }
}

/// Save the draft as a custom theme and make it the choice. A refusal keeps
/// the editor open with its reason.
fn save_editor(
    themes: Themes,
    mut editing: Signal<Option<Editing>>,
    notice: Signal<Option<Notice>>,
) {
    let Some(state) = editing.peek().clone() else {
        return;
    };
    let source = match state.draft.source() {
        Ok(source) => source,
        Err(e) => {
            platform::warn(&signal::fallback(
                state.draft.name().unwrap_or("-"),
                Source::Editor,
                &e,
                "-",
            ));
            notify(notice, e.to_string(), true);
            return;
        }
    };
    match save_theme(themes, source, Source::Editor) {
        Ok(name) => {
            editing.set(None);
            themes.choose(name.clone());
            themes.store_custom();
            notify(notice, format!("Saved {name}"), false);
        }
        Err(reason) => notify(notice, reason, true),
    }
}

/// Apply one editor change to the draft, then preview it live. A change the
/// editor could not have sent is logged and dropped.
fn edit_draft(themes: Themes, mut editing: Signal<Option<Editing>>, edit: Edit) {
    let Some(mut state) = editing.peek().clone() else {
        return;
    };
    match apply_edit(&mut state.draft, edit) {
        Ok(()) => {
            apply_preview(themes, &state.draft);
            editing.set(Some(state));
        }
        Err(e) => platform::warn(&signal::fallback(
            state.draft.name().unwrap_or("-"),
            Source::Editor,
            &e,
            "-",
        )),
    }
}

fn apply_edit(draft: &mut Draft, edit: Edit) -> Result<(), ThemeError> {
    match edit {
        Edit::Name(name) => draft.set_name(&name),
        Edit::Colour(role, hex) => {
            let parsed = PaletteRole::parse(&role).ok_or_else(|| bad_field("palette", &role))?;
            draft.set_colour(parsed, &hex);
        }
        Edit::Density(label) => {
            let density =
                Density::parse(&label).ok_or_else(|| bad_field("shape.density", &label))?;
            draft.set_density(density);
        }
        Edit::UiFont(label) => {
            let font = FontStack::parse(&label).ok_or_else(|| bad_field("type.ui", &label))?;
            draft.set_ui_font(font);
        }
        Edit::Effect(label, value) => {
            let field = effect_field(&label).ok_or_else(|| bad_field("effects", &label))?;
            draft.set_effect(field, value);
        }
    }
    Ok(())
}

fn effect_field(label: &str) -> Option<EffectField> {
    match label {
        "blur" => Some(EffectField::Blur),
        "vignette" => Some(EffectField::Vignette),
        "grain" => Some(EffectField::Grain),
        "glow" => Some(EffectField::Glow),
        _ => None,
    }
}

/// Show the draft's resolved tokens without saving them. A draft that does
/// not resolve keeps the tokens already applied, and logs why.
fn apply_preview(themes: Themes, draft: &Draft) {
    match draft.preview(&themes.catalogue.peek()) {
        Ok(resolved) => apply_theme(&resolved.theme),
        Err(e) => platform::warn(&signal::fallback(
            draft.name().unwrap_or("-"),
            Source::Editor,
            &e,
            &themes.applied.peek(),
        )),
    }
}

fn cancel(
    themes: Themes,
    mut editing: Signal<Option<Editing>>,
    mut notice: Signal<Option<Notice>>,
) {
    editing.set(None);
    notice.set(None);
    themes.apply_active();
}

/// `My <base>`, or the first `My <base> <n>` no custom theme already uses.
fn fresh_name(catalogue: &Catalogue, base: &str) -> String {
    let first = format!("My {base}");
    if catalogue.get_source(&first).is_none() {
        return first;
    }
    (2..)
        .map(|n| format!("My {base} {n}"))
        .find(|name| catalogue.get_source(name).is_none())
        .unwrap_or(first)
}

/// The theme cards for the catalogue. A theme that does not resolve gets no
/// card; its fallback line is logged instead.
fn theme_cards(catalogue: &Catalogue) -> Vec<ThemeCard> {
    let mut cards = Vec::new();
    for name in catalogue.names() {
        match catalogue.resolve(name) {
            Ok(resolved) => cards.push(card(name, &resolved.theme)),
            Err(e) => platform::warn(&signal::fallback(name, source_label(name), &e, "-")),
        }
    }
    cards
}

fn card(name: &str, theme: &Theme) -> ThemeCard {
    let p = &theme.palette;
    ThemeCard {
        name: name.to_owned(),
        shipped: theme::is_shipped(name),
        active: false,
        swatches: [p.bg, p.surface, p.accent, p.fg]
            .iter()
            .map(Rgba::to_css)
            .collect(),
    }
}

/// `#rrggbb`, the only form an `<input type=color>` accepts.
fn hex6(colour: Rgba) -> String {
    format!("#{:02x}{:02x}{:02x}", colour.r, colour.g, colour.b)
}

/// The raw text the draft holds for `role`, if it sets one.
fn raw_colour(draft: &Draft, role: PaletteRole) -> Option<String> {
    let source = draft.source().ok()?;
    let (mut doc, _) = format::read(&source).ok()?;
    doc.palette.as_mut()?.slot(role).clone()
}

fn contrast_rows(theme: &Theme) -> Vec<ContrastRow> {
    contrast::check(theme)
        .into_iter()
        .map(|r| ContrastRow {
            pair: r.pair.to_string(),
            ratio: r.ratio,
            min: r.min,
            pass: r.pass,
            decorative: r.decorative,
        })
        .collect()
}

fn effects_of(theme: &Theme) -> Vec<(String, f64)> {
    let e = &theme.effects;
    vec![
        ("blur".to_owned(), f64::from(e.blur_px)),
        ("vignette".to_owned(), e.vignette),
        ("grain".to_owned(), e.grain),
        ("glow".to_owned(), e.glow),
    ]
}

/// The editor's view of a draft. Each colour is the draft's resolved colour;
/// a role whose draft value is not a colour shows the base theme's. The
/// preview's error is shown, and its contrast table left empty.
fn editor_view(state: &Editing, catalogue: &Catalogue) -> EditorView {
    let base = catalogue.resolve(&state.base).ok().map(|r| r.theme);
    let preview = state.draft.preview(catalogue);
    let colours = PaletteRole::ALL
        .iter()
        .map(|&role| {
            let colour = match &preview {
                Ok(resolved) => resolved.theme.palette.get(role),
                Err(_) => raw_colour(&state.draft, role)
                    .and_then(|raw| Rgba::parse(&raw))
                    .or_else(|| base.as_ref().map(|t| t.palette.get(role)))
                    .unwrap_or(UNRESOLVED),
            };
            (role.label().to_owned(), hex6(colour))
        })
        .collect();
    let shown: Option<&Theme> = match &preview {
        Ok(resolved) => Some(&resolved.theme),
        Err(_) => base.as_ref(),
    };
    EditorView {
        name: state.draft.name().unwrap_or_default().to_owned(),
        base: state.base.clone(),
        colours,
        density: shown
            .map(|t| t.density.label().to_owned())
            .unwrap_or_default(),
        ui_font: shown.map(|t| t.ui.label().to_owned()).unwrap_or_default(),
        effects: shown.map(effects_of).unwrap_or_default(),
        contrast: preview
            .as_ref()
            .map(|resolved| contrast_rows(&resolved.theme))
            .unwrap_or_default(),
        error: preview.as_ref().err().map(ToString::to_string),
    }
}

/// An edit in progress: the draft and the theme it extends.
#[derive(Clone)]
struct Editing {
    draft: Draft,
    base: String,
}

/// The names of the items pages have loaded, for the tab title. By id, as
/// the screen and the compact player beside it each load their own.
#[derive(Clone, Copy)]
struct PageNames(Signal<HashMap<ItemRef, String>>);

fn use_page_name(id: ItemRef, name: Option<String>) {
    let PageNames(mut names) = use_context::<PageNames>();
    use_effect(use_reactive!(|(id, name)| {
        if let Some(name) = name {
            if names.peek().get(&id) != Some(&name) {
                names.write().insert(id, name);
            }
        }
    }));
}

/// Navigation that replaces the current history entry, for redirects.
#[derive(Clone, Copy)]
struct Replace(EventHandler<Route>);

/// Who answers a page-wide track skip (B562): the player on show. A player
/// takes it over with its own `owner` number, so a song handing over cannot
/// clear what the next song set when it unmounts.
#[derive(Clone, Default)]
struct TrackSkipCtx(Rc<RefCell<SkipTarget>>);

type OnSkip = Box<dyn FnMut(Skip, &'static str) -> bool>;

#[derive(Default)]
struct SkipTarget {
    /// The last owner number handed out.
    issued: u64,
    /// The player answering skips; 0 for none.
    owner: u64,
    on_skip: Option<OnSkip>,
}

/// Let go of the track skips, if player `owner` still holds them.
fn release_track_skips(skips: &TrackSkipCtx, owner: u64) {
    let mut target = skips.0.borrow_mut();
    if target.owner == owner {
        target.owner = 0;
        target.on_skip = None;
        drop(target);
        platform::offer_track_skips(false, false);
    }
}

/// The item Play from start was pressed on: its next negotiation starts at
/// 0 s, whatever position the server saved, and clears it.
#[derive(Clone, Copy)]
struct StartOver(Signal<Option<ItemRef>>);

/// Who is signed in, as the account menu shows them; a screen that changes
/// the avatar restarts it. Read through its methods, which show an answer
/// only while the session it was asked on is still the published one.
pub(super) type AccountMe = ScopedMe<NativeApi, pharos_client::api::Me>;

/// A `me` resource read against the published session: the screens' only
/// way to its answer ([`current_answer`]).
pub(crate) struct ScopedMe<A: 'static, M: 'static>(
    Resource<Stamped<M>>,
    Signal<Option<Session<A>>>,
);

impl<A, M> Clone for ScopedMe<A, M> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<A, M> Copy for ScopedMe<A, M> {}

impl<A, M: Clone> ScopedMe<A, M> {
    /// The answer of `me` (from [`use_me`]), scoped to `session`.
    pub(crate) fn new(me: Resource<Stamped<M>>, session: Signal<Option<Session<A>>>) -> Self {
        Self(me, session)
    }

    /// `None` while no answer is current (none yet, or the one held was
    /// asked on a session since replaced); `Some(None)` when it failed.
    /// Subscribes to the answer and the session.
    pub(crate) fn answer(&self) -> Option<Option<M>> {
        current_answer(
            self.0.read().as_ref(),
            self.1.read().as_ref().map(Session::id),
        )
    }

    /// The signed-in user, when a current answer names one.
    pub(crate) fn me(&self) -> Option<M> {
        self.answer().flatten()
    }

    /// [`Self::me`] without subscribing.
    pub(crate) fn peek_me(&self) -> Option<M> {
        current_answer(
            self.0.peek().as_ref(),
            self.1.peek().as_ref().map(Session::id),
        )
        .flatten()
    }

    /// Asks again.
    pub(crate) fn restart(&mut self) {
        self.0.restart();
    }
}

/// A `me` answer with the session it was asked on (`None`: nothing was
/// asked, as with no ready session). `me` is `None` when the ask failed or
/// its answer was stale.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Stamped<M> {
    pub(crate) session: Option<u64>,
    pub(crate) me: Option<M>,
}

/// The answer the screens may use. Dioxus keeps a finished value through a
/// restart, so after a reconnect the answer held can be the previous
/// session's: it is hidden once another session is published, and kept
/// while none is (an outage keeps the last name) or while its own session
/// is. `None` while nothing current is held.
pub(crate) fn current_answer<M: Clone>(
    held: Option<&Stamped<M>>,
    published: Option<u64>,
) -> Option<Option<M>> {
    let held = held?;
    match (held.session, published) {
        (Some(asked), Some(now)) if asked != now => {
            platform::info(&format!(
                "pharos: account me verdict=hidden reason=session_replaced asked_on={asked} published={now}"
            ));
            None
        }
        _ => Some(held.me.clone()),
    }
}

/// What screens share: the signed-in API (none until resumed) and the
/// machine, so a `revoked` answer can send the app to sign-in.
#[derive(Clone, Copy)]
pub(super) struct Ctx {
    pub(super) api: Signal<Option<NativeApi>>,
    /// What this device holds, while the server cannot be reached (spec
    /// 049); `None` while online.
    pub(super) offline: Signal<Option<Rc<OfflineLibrary>>>,
    pub(super) machine: Signal<Machine>,
    /// Counts stored watched marks; a screen that shows them reads it, so a
    /// mark reloads it.
    pub(super) marks: Signal<u32>,
}

impl Ctx {
    /// The library the screens read (spec 049): the device's while offline,
    /// else the server's. Reading it subscribes the caller to both.
    pub(super) fn library(&self) -> Option<Library> {
        if let Some(lib) = self.offline.read().clone() {
            return Some(Library::Device(lib));
        }
        self.api.read().clone().map(Library::Server)
    }

    /// [`Self::library`] without subscribing, for a handler.
    pub(super) fn peek_library(&self) -> Option<Library> {
        if let Some(lib) = self.offline.peek().clone() {
            return Some(Library::Device(lib));
        }
        self.api.peek().clone().map(Library::Server)
    }
}

/// How long a [`Flash`] line stays up.
const FLASH_MS: u32 = 7000;

/// A line over the screen for an action that has no screen of its own to
/// report on, such as a watched mark or a saved mix that failed (B824).
/// Provided by the app root; the newest line replaces the last and clears
/// itself.
#[derive(Clone, Copy)]
pub(super) struct Flash {
    line: Signal<Option<Notice>>,
    generation: Signal<u32>,
    /// What the line's Undo puts back, while it shows one (051 FR-401).
    undo: Signal<Option<UndoResume>>,
}

/// How long a line with an Undo stays up (051 FR-401).
const UNDO_MS: u32 = 5000;

/// A title taken off Continue watching or listening, and what the server
/// says the Remove cleared: what the flash line's Undo sends back. The
/// server takes it only while that Remove is still the latest thing to
/// happen to the title, so an Undo never writes over newer progress.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct UndoResume {
    pub(super) id: ItemRef,
    pub(super) removal: pharos_client::api::ResumeRemoval,
    pub(super) name: String,
    pub(super) rail: &'static str,
    /// The signed-in session that removed it ([`Machine::session`]): an
    /// Undo is sent only from that same session, never on behalf of whoever
    /// signs in after. A reconnect starts a new session too, so it also
    /// takes the Undo away: the safe side.
    pub(super) session: u32,
}

impl Flash {
    fn new() -> Self {
        Self {
            line: Signal::new(None),
            generation: Signal::new(0),
            undo: Signal::new(None),
        }
    }

    pub(super) fn say(self, text: String, error: bool) {
        self.show(Notice { text, error }, None, FLASH_MS);
    }

    /// A line with an Undo that puts `undo` back, up for [`UNDO_MS`].
    pub(super) fn offer_undo(self, text: String, undo: UndoResume) {
        platform::info(&format!(
            "pharos: flash undo offered item={} rail={} position_ms={}",
            undo.id, undo.rail, undo.removal.position_ms
        ));
        self.show(Notice { text, error: false }, Some(undo), UNDO_MS);
    }

    /// Takes the line down at once (its Undo was pressed).
    fn clear(mut self) {
        let this = self.generation.peek().wrapping_add(1);
        self.generation.set(this);
        self.line.set(None);
        self.undo.set(None);
    }

    fn show(mut self, line: Notice, undo: Option<UndoResume>, ms: u32) {
        let this = self.generation.peek().wrapping_add(1);
        self.generation.set(this);
        self.line.set(Some(line));
        self.undo.set(undo);
        // Not the caller's scope: a menu that said it has closed by now,
        // and its tasks with it.
        spawn_forever(async move {
            platform::sleep_ms(ms).await;
            if self.generation.try_peek().is_ok_and(|g| *g == this) {
                self.line.set(None);
                self.undo.set(None);
            }
        });
    }
}

/// Sets where `id` resumes for the signed-in user: what Remove from
/// Continue watching (0, no removal) and its Undo (the cleared position and
/// the removal it reverses) send.
type SendResume = Rc<
    dyn Fn(
        ItemRef,
        u64,
        Option<pharos_client::api::ResumeRemoval>,
        CallInfo,
    ) -> Option<
        std::pin::Pin<
            Box<
                dyn std::future::Future<
                    Output = Result<pharos_client::api::ResumeSet, ClientError>,
                >,
            >,
        >,
    >,
>;

fn send_resume(api: Signal<Option<NativeApi>>) -> SendResume {
    Rc::new(move |id, position_ms, undo, call| {
        let api = api.peek().clone()?;
        Some(Box::pin(async move {
            api.set_resume_position(&call, id, position_ms, undo).await
        }))
    })
}

/// Takes a title off Continue watching or listening (051 FR-401): the
/// server clears its resume position, the rails reload, and the flash line
/// offers an Undo with the position it had. A refusal says so.
fn remove_resume_handler(
    send: SendResume,
    machine: Signal<Machine>,
    flash: Flash,
    mut marks: Signal<u32>,
) -> EventHandler<super::views::ResumeRemoval> {
    EventHandler::new(move |r: super::views::ResumeRemoval| {
        let Some(sent) = send(r.id, 0, None, call("tile_menu", "remove_resume")) else {
            return;
        };
        let session = machine.peek().session();
        // The menu or title page that asked may be gone before the answer
        // (the rail reloads around it); a scoped task would die with it.
        spawn_forever(async move {
            let result = sent.await;
            let settled = settle_session(machine, session, result);
            marks += 1;
            // The line names the title: one answered after the account that
            // asked was signed out is not shown to whoever is signed in now,
            // nor written while signed out (the session id stays the same
            // until the next sign-in resumes).
            if !still_signed_in(&machine.peek(), session) {
                let now = machine.peek().session();
                platform::info(&format!(
                    "pharos: resume remove verdict=notice_dropped reason=other_session item={} removed_in={session} current={now} ok={}",
                    r.id,
                    settled.is_ok()
                ));
                return;
            }
            match settled {
                Ok(set) => {
                    platform::info(&format!(
                        "pharos: resume remove verdict=removed item={} kind={:?} rail={} shown_ms={} before_ms={}",
                        r.id, r.kind, r.rail, r.position_ms, set.removal.position_ms
                    ));
                    let line = removed_line(&r.name, r.rail);
                    // Already off the rail (another device removed it, or
                    // it finished): nothing to put back.
                    if set.removal.position_ms == 0 {
                        flash.say(line, false);
                        return;
                    }
                    flash.offer_undo(
                        line,
                        UndoResume {
                            id: r.id,
                            removal: set.removal,
                            name: r.name,
                            rail: r.rail,
                            session,
                        },
                    );
                }
                Err(e) => {
                    platform::warn(&format!(
                        "pharos: resume remove verdict=failed item={} rail={} error={e}",
                        r.id, r.rail
                    ));
                    flash.say(format!("Couldn't remove {}: {e}", r.name), true);
                }
            }
        });
    })
}

/// The Undo on the flash line: puts the title's old position back, so it
/// returns to its place on the rail.
fn undo_resume_handler(
    send: SendResume,
    machine: Signal<Machine>,
    flash: Flash,
    mut marks: Signal<u32>,
) -> EventHandler<UndoResume> {
    EventHandler::new(move |u: UndoResume| {
        flash.clear();
        let session = machine.peek().session();
        if session != u.session {
            platform::info(&format!(
                "pharos: resume remove verdict=undo_refused reason=other_session item={} removed_in={} current={session}",
                u.id, u.session
            ));
            return;
        }
        let Some(sent) = send(
            u.id,
            u.removal.position_ms,
            Some(u.removal),
            call("flash", "undo_remove_resume"),
        ) else {
            return;
        };
        // The flash line that held the Undo is cleared above, so a task
        // scoped to it would never run.
        spawn_forever(async move {
            let result = sent.await;
            // Played or removed again since: the newer place stands.
            let moved_on = matches!(
                &result,
                Err(ClientError::Api {
                    kind: "notPermitted",
                    ..
                })
            );
            let settled = settle_session(machine, session, result);
            marks += 1;
            match settled {
                Ok(_) => platform::info(&format!(
                    "pharos: resume remove verdict=undone item={} rail={} position_ms={}",
                    u.id, u.rail, u.removal.position_ms
                )),
                Err(_) if moved_on => {
                    platform::info(&format!(
                        "pharos: resume remove verdict=undo_refused reason=moved_on item={} rail={}",
                        u.id, u.rail
                    ));
                    if still_signed_in(&machine.peek(), session) {
                        flash.say(
                            format!(
                                "{} was played or removed again since, so it stays as it is.",
                                u.name
                            ),
                            true,
                        );
                    }
                }
                Err(e) => {
                    platform::warn(&format!(
                        "pharos: resume remove verdict=undo_failed item={} rail={} error={e}",
                        u.id, u.rail
                    ));
                    if still_signed_in(&machine.peek(), session) {
                        flash.say(format!("Couldn't put back {}: {e}", u.name), true);
                    }
                }
            }
        });
    })
}

/// Whether the session a call was sent in is still the one signed in: the
/// same session, and not signed out since. A reconnect keeps both.
fn still_signed_in(machine: &Machine, session: u32) -> bool {
    machine.session() == session && machine.had_session()
}

/// What the flash line says once a title is off its rail.
pub(super) fn removed_line(name: &str, rail: &str) -> String {
    let from = match rail {
        "continue_listening" => "Continue listening",
        _ => "Continue watching",
    };
    format!("Removed {name} from {from}.")
}

/// Which of an item's marks a [`mark_handler`] stores.
#[derive(Clone, Copy)]
enum Mark {
    Played,
    Favorite,
}

impl Mark {
    fn label(self) -> &'static str {
        match self {
            Mark::Played => "played",
            Mark::Favorite => "favorite",
        }
    }
}

/// Stores one kind of mark for `(item, on, name)`, one per item at a time
/// (a second click before the reload would record a second play), says in
/// the flash line when the server refuses, and reloads the screen either
/// way: a season that failed part way through has some episodes marked, and
/// the screen shows what is stored.
fn mark_handler(
    mark: Mark,
    api: Signal<Option<NativeApi>>,
    machine: Signal<Machine>,
    flash: Flash,
    marks: Signal<u32>,
    stored: Signal<Option<(ItemRef, bool)>>,
) -> EventHandler<(ItemRef, bool, String)> {
    let send: SendMark = Rc::new(move |mark, id, on| {
        let api = api.peek().clone()?;
        Some(Box::pin(async move {
            let call = call("mark", mark.label());
            match mark {
                Mark::Played => api.set_played(&call, id, on).await,
                Mark::Favorite => api.set_favorite(&call, id, on).await,
            }
        }))
    });
    mark_handler_with(mark, send, machine, flash, marks, stored)
}

/// What a mark handler sends for a mark on an item: the call's future,
/// or None with no API to send it on.
type SendMark = Rc<
    dyn Fn(
        Mark,
        ItemRef,
        bool,
    ) -> Option<
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, ClientError>>>>,
    >,
>;

/// [`mark_handler`] with the call it sends given, so a test drives the
/// real handler with a call it completes when it chooses.
fn mark_handler_with(
    mark: Mark,
    send: SendMark,
    machine: Signal<Machine>,
    flash: Flash,
    mut marks: Signal<u32>,
    mut stored: Signal<Option<(ItemRef, bool)>>,
) -> EventHandler<(ItemRef, bool, String)> {
    let marking = Rc::new(RefCell::new(std::collections::HashSet::<ItemRef>::new()));
    EventHandler::new(move |(id, on, name): (ItemRef, bool, String)| {
        let Some(sent) = send(mark, id, on) else {
            return;
        };
        let what = mark.label();
        if !marking.borrow_mut().insert(id) {
            platform::info(&format!(
                "pharos: mark {id} {what}={on} skipped: one in flight"
            ));
            return;
        }
        let marking = Rc::clone(&marking);
        // The session the mark is sent in: a refusal ends only that one,
        // never a session signed in while the call was out.
        let session = machine.peek().session();
        spawn(async move {
            let result = sent.await;
            match settle_session(machine, session, result) {
                Ok(now) => {
                    // Kept only for the session that sent it: a mark that
                    // lands after a sign-out or another sign-in is not this
                    // session's to show.
                    if matches!(mark, Mark::Played) && mark_is_current(&machine.peek(), session, id)
                    {
                        stored.set(Some((id, now)));
                    }
                }
                Err(e) => {
                    platform::warn(&format!("pharos: marking {id} {what}={on} failed: {e}"));
                    let line = match mark {
                        Mark::Played => super::views::mark_failure_line(&name, on, &e),
                        Mark::Favorite => super::views::favorite_failure_line(&name, on, &e),
                    };
                    flash.say(line, true);
                }
            }
            marking.borrow_mut().remove(&id);
            marks += 1;
        });
    })
}

/// The app's session machine. Whenever a session ends, whoever caused it,
/// the previous user's offline identity goes with it (the machine runs the
/// hook). The one place it is built, so a test of the hook tests the app's.
fn app_machine() -> Machine {
    Machine::new().with_session_end(offline_video::session_ended)
}

/// Applies a sign-out's answer to the machine: true when it signed out.
/// The machine's session-end hook has then parked the user's downloads and
/// forgotten them; nothing here runs it again (a second run, with no user
/// left, would park every user's downloads). `sent_at` is
/// [`Machine::sign_ins`] when the sign-out was sent: a reply a newer
/// sign-in overtook is ignored before it changes the phase, runs the hook
/// or lets the caller delete kept books.
/// Whether a server change may go on after its sign-out answered `reply`
/// (CodeRabbit 5079662467): only once this device forgot the sign-in. A
/// `NotSaved` sign-out leaves the token file, and a restart on the same
/// address would sign the account back in.
pub(crate) fn server_change_may_go(reply: &super::machine::SignOutReply) -> bool {
    !matches!(reply, super::machine::SignOutReply::NotSaved(_))
}

fn sign_out_answered(
    machine: &mut Machine,
    reply: super::machine::SignOutReply,
    sent_at: u32,
) -> bool {
    if !machine.sign_out_reply_is_current(sent_at) {
        platform::info(&format!(
            "pharos: sign-out reply verdict=ignored reason=newer_sign_in sent_at={sent_at} sign_ins={} reply={reply:?}",
            machine.sign_ins()
        ));
        return false;
    }
    platform::info(&format!(
        "pharos: sign-out reply verdict=applied sent_at={sent_at} reply={reply:?}"
    ));
    machine.apply(Event::SignOutAnswered(reply));
    matches!(machine.phase(), Phase::SignIn { .. })
}

/// What a `me` fetch returns, built by the caller (the app's retried call,
/// or a test's hand-completed one).
pub(crate) type MeFetch<A, M> =
    Rc<dyn Fn(A) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<M>>>>>;

/// The signed-in user's `me`, as the app asks it: again whenever the
/// screens come up or go (a session ending clears the name; a reconnect
/// keeps the screens, and the name, until the new session resumes), through
/// [`offline_video::me_request`], and remembered only under the identity
/// generation it was asked at, paired only with the token of the session it
/// was sent on. `fetch` sends the request, `id` names the answer's user and
/// `on_me` runs with each answer.
pub(crate) fn use_me<A: Clone + 'static, M: Clone + 'static>(
    machine: Signal<Machine>,
    session: Signal<Option<Session<A>>>,
    fetch: MeFetch<A, M>,
    id: fn(&M) -> &str,
    on_me: Rc<dyn Fn(&M)>,
) -> Resource<Stamped<M>> {
    // A memo, so other machine changes do not ask again.
    let screens = use_memo(move || machine.read().shows_screens());
    use_resource(move || {
        let _ = screens();
        // The session (its API and its token, one value) and the identity
        // generation are taken together, here, before the request's future
        // is built: a session that ends after this point signs the user
        // out, and the answer must not undo that. Sent only to a ready
        // session's API.
        let ready = matches!(machine.peek().phase(), Phase::Ready);
        let ask = offline_video::me_request(ready, session.read().clone());
        let (fetch, on_me) = (fetch.clone(), on_me.clone());
        async move {
            let Some(ask) = ask else {
                return Stamped {
                    session: None,
                    me: None,
                };
            };
            let session = Some(ask.session);
            let Some(me) = fetch(ask.api.clone()).await else {
                return Stamped { session, me: None };
            };
            // A stale answer (its session ended after it was asked) names a
            // user who is no longer current: nothing runs for it.
            if !ask.answered(id(&me)) {
                platform::info("pharos: video user me verdict=stale_answer_dropped");
                return Stamped { session, me: None };
            }
            on_me(&me);
            // Places played offline wait for a known user: the kick when the
            // session came found none, so send them now (spec 051 FR-102).
            super::offline_progress::kick();
            Stamped {
                session,
                me: Some(me),
            }
        }
    })
}

/// What the device effect remembers when the device's library could not be
/// read: not a verdict, so the same standing is decided again later.
const WAITING_FOR_DEVICE: &str = "waiting_for_device";

/// Whether the standing's `reason` is the one already decided: a wait for
/// the device's library is never "decided".
fn device_reason_unchanged(remembered: &str, reason: &str) -> bool {
    remembered != WAITING_FOR_DEVICE && remembered == reason
}

/// Whether the device effect has nothing to do: its standing is the one
/// already decided, and (when the device's library is the one shown) no
/// video store has been published since it read it. A store published later
/// lists more videos, so the shown library is read again.
fn device_effect_skips(remembered: &str, reason: &str, device: bool, store_changed: bool) -> bool {
    device_reason_unchanged(remembered, reason) && !(device && store_changed)
}

#[component]
fn NativeApp(route: Route) -> Element {
    super::kept_video_view::use_video_store_watch();
    let mut machine = use_signal(app_machine);
    // The player shows a lost connection itself; the shell under it is out
    // of sight (spec 038 FR-503).
    let connection_lost = use_memo(move || machine.read().reconnecting());
    use_context_provider(|| ConnectionLost(connection_lost));
    let mut api = use_signal(|| None::<NativeApi>);
    // The session `api` came from, with the token it was resumed with: set
    // and cleared with `api`, read only by `use_me`.
    let mut session = use_signal(|| None::<Session<NativeApi>>);
    // Playback with nobody watching keeps account state at the root (051
    // G2): the sign-in screen showing means that account's session ended,
    // and its switch, count and sleep timer go with it.
    {
        let auto = try_use_context::<super::unattended::NextEpisodeAuto>();
        let count = try_use_context::<super::unattended::Unattended>();
        let sleep = try_use_context::<super::unattended::Sleep>();
        let at_sign_in = use_memo(move || matches!(machine.read().phase(), Phase::SignIn { .. }));
        use_effect(move || {
            if at_sign_in() {
                super::unattended::account_ended(auto, count, sleep);
            }
        });
    }
    let mut task = use_signal(|| None::<dioxus::core::Task>);
    let mut started = use_signal(|| None::<u32>);
    // A connection attempt that has not answered in a while (a tunnel, where
    // the browser still says it is online) lets kept books open meanwhile.
    let mut slow_connect = use_signal(|| false);
    // A page loaded before a deploy reconnects to the newer server, which may
    // send values this build cannot read: it asks to be reloaded.
    // The newer server's schema, when it is newer than this build's.
    let outdated = use_signal(|| None::<u32>);
    // Dismissed for the rest of this run; a restart shows it again.
    let mut update_dismissed = use_signal(|| false);
    let marks = use_signal(|| 0u32);
    // Bumped by a library change the server pushes; marks by a user data one.
    let library_rev = use_signal(|| 0u32);
    use_context_provider(|| super::live::LibraryRev(library_rev));
    let scan = use_signal(crate::views::scan_progress::ScanView::default);
    use_context_provider(|| crate::views::scan_progress::ScanWatch(scan));
    super::live::use_live_updates(api, marks, library_rev, scan);
    // Places played from a download are sent when the server is reached,
    // and the rails fetch again once it answers (spec 051 FR-102, FR-104).
    use_hook(move || {
        super::offline_progress::install(
            move || api.peek().clone(),
            move || {
                let mut marks = marks;
                let next = marks.peek().wrapping_add(1);
                marks.set(next);
            },
        );
    });
    use_effect(move || {
        if api.read().is_some() {
            super::offline_progress::kick();
        }
    });
    let flash = use_hook(Flash::new);
    use_context_provider(|| flash);
    let mut offline = use_signal(|| None::<Rc<OfflineLibrary>>);
    let offline_shown = use_memo(move || offline.read().is_some());
    use_context_provider(|| super::views::OfflineShown(offline_shown));
    use_context_provider(|| Ctx {
        api,
        offline,
        machine,
        marks,
    });
    // ADR 0148: one download at a time, tried again by itself.
    super::download_driver::use_download_driver();
    // Spec 049: a dropped connection that lasts past the grace, so a blip
    // does not swap the page for the device's library.
    let mut lost_long = use_signal(|| false);
    let mut lost_generation = use_signal(|| 0u32);
    use_effect(move || {
        let lost = connection_lost();
        let generation = lost_generation.peek().wrapping_add(1);
        lost_generation.set(generation);
        if !lost {
            if *lost_long.peek() {
                lost_long.set(false);
            }
            return;
        }
        spawn(async move {
            platform::sleep_ms(LOST_GRACE_MS).await;
            if *lost_generation.peek() == generation && connection_lost() {
                lost_long.set(true);
            }
        });
    });
    // Something kept since sign-in (a download started, a book kept) gets
    // its notes within a few minutes, so it shows in full offline even if
    // the connection drops before the next sign-in. A pass with every kept
    // item noted makes no call.
    use_hook(move || {
        spawn_forever(async move {
            loop {
                platform::sleep_ms(NOTES_EVERY_MS).await;
                let up = {
                    let m = machine.peek();
                    matches!(m.phase(), Phase::Ready) && !m.reconnecting()
                };
                let (true, Some(api), Some(user)) =
                    (up, api.peek().clone(), offline_video::last_user())
                else {
                    continue;
                };
                let began = platform::now_ms();
                // A call on a socket that closed under it can hang rather
                // than fail; a pass that outlasts its deadline is dropped,
                // saving nothing, so the next tick runs.
                let pass = super::offline_device::fill_notes(&api, &user, platform::unix_ms());
                let Some(filled) = within(pass, NOTES_PASS_MS).await else {
                    platform::warn(&format!(
                        "pharos: offline notes timed_out=true ms={:.0}",
                        platform::now_ms() - began
                    ));
                    continue;
                };
                if filled.noted > 0 || filled.failed > 0 || filled.partial > 0 {
                    platform::info(&filled.log_line(platform::now_ms() - began));
                }
                // Posters a pass could not store (a 503) are asked again
                // on a later pass, even with no note changed.
                if !filled.signed_out
                    && (filled.noted > 0
                        || filled.pruned > 0
                        || !super::offline_device::art_settled())
                {
                    super::offline_device::sync_art(&user).await;
                }
            }
        })
    });
    // Whether the screens read the device's library, decided on every
    // change of connection; the "Back online" line shows for a moment after.
    let mut back_online = use_signal(|| false);
    let mut device_reason = use_signal(|| "connecting");
    let store_seen = use_hook(|| Rc::new(Cell::new(false)));
    use_effect(move || {
        // A video store published after the device library was found
        // missing (it lists the stores' videos) asks again.
        let store_now = super::kept_video_view::shown_video_store().is_some();
        let store_changed = store_seen.replace(store_now) != store_now;
        let standing = {
            let m = machine.read();
            Standing {
                connecting_or_ready: matches!(m.phase(), Phase::Connecting | Phase::Ready),
                connected: matches!(m.phase(), Phase::Ready),
                reconnecting: m.reconnecting(),
                lost_long: lost_long(),
                waiting: m.waiting().is_some(),
                slow_connect: slow_connect(),
                no_network: platform_offline(),
            }
        };
        let (device, reason) = device_verdict(standing);
        if device_effect_skips(*device_reason.peek(), reason, device, store_changed) {
            return;
        }
        if store_changed && device && device_reason_unchanged(*device_reason.peek(), reason) {
            platform::info(&format!(
                "pharos: offline library action=reread reason={reason} trigger=video_store_published"
            ));
        }
        device_reason.set(reason);
        let was_device = offline.peek().is_some();
        if device {
            match super::offline_device::device_library() {
                Some(lib) => {
                    platform::info(&format!(
                        "pharos: offline library verdict=device reason={reason} items={}",
                        lib.len()
                    ));
                    super::offline_device::library_switched();
                    offline.set(Some(Rc::new(lib)));
                }
                None => {
                    // Not remembered as decided: the same standing must
                    // look again once a store is published.
                    device_reason.set(WAITING_FOR_DEVICE);
                    platform::info(&format!(
                        "pharos: offline library verdict=waiting reason={reason} items=0 retry=on_store_published"
                    ));
                }
            }
            return;
        }
        platform::info(&format!(
            "pharos: offline library verdict=server reason={reason} was_device={was_device}"
        ));
        if was_device {
            super::offline_device::library_switched();
            offline.set(None);
            if reason == "connected" {
                // Places played meanwhile go to the server (FR-102).
                super::offline_progress::kick();
                back_online.set(true);
                spawn(async move {
                    platform::sleep_ms(BACK_ONLINE_MS).await;
                    back_online.set(false);
                });
            }
        }
    });
    // While the device's library is shown, each page change reads the
    // device again: a position saved by the player, or a download that
    // finished, shows on the next page without waiting for the connection
    // to change.
    let shown_at = route.clone();
    use_effect(use_reactive!(|(shown_at,)| {
        let _ = shown_at;
        let Some(old) = offline.peek().clone() else {
            return;
        };
        if let Some(lib) =
            super::offline_device::refreshed(&old, super::offline_device::device_library())
        {
            platform::info(&format!(
                "pharos: offline library verdict=device reason=device_changed items={}",
                lib.len()
            ));
            super::offline_device::library_switched();
            offline.set(Some(Rc::new(lib)));
        }
    }));
    // One manage token per connection, reused each time Manage opens (B920).
    let mut held_manage = use_signal(|| None);
    use_context_provider(|| super::manage::HeldManageToken(held_manage));
    let manage_tab = use_signal(|| None::<crate::views::AdminTab>);
    use_context_provider(|| super::manage::ManageTab(manage_tab));
    let manage_focus = use_signal(|| None::<String>);
    use_context_provider(|| super::manage::ManageFocus(manage_focus));
    let mut flagged_list = use_signal(|| None);
    let mut flagged_asked = use_signal(|| false);
    use_context_provider(|| super::manage::FlaggedShows {
        list: flagged_list,
        asked: flagged_asked,
    });
    use_effect(move || {
        let _ = api.read();
        held_manage.set(None);
        flagged_list.set(None);
        flagged_asked.set(false);
    });
    // A reloaded tab joins the group it was in again (B665): the server kept
    // its seat for the socket-loss grace, and the group's item brings the
    // tab to what the group plays. Read before this page publishes a view.
    let kept_group = use_hook(|| Rc::new(RefCell::new(super::group_app::kept_before_load())));
    let together = use_context::<Together>();
    let together_again = together.clone();
    // Whether this device is in a group, for the bar's Together link (B1361).
    let shell_group_view = together.view;
    use_effect(move || {
        let Some(api) = api.read().clone() else {
            return;
        };
        let kept = kept_group.borrow_mut().take();
        let Some(id) = super::group_app::group_to_rejoin(kept, together.view.peek().active) else {
            return;
        };
        platform::info(&format!("pharos: group rejoin reason=reload group={id}"));
        let session = together.session(&api);
        let mut note = together.note;
        let started = platform::unix_ms();
        spawn_forever(async move {
            use super::group_session::{rejoin_event, RejoinOutcome};
            let joined = session.join(&id).await;
            let waited = platform::unix_ms().saturating_sub(started);
            let (outcome, cause) = match &joined {
                Ok(_) => (RejoinOutcome::Rejoined, None),
                Err(e) if e.is_superseded() => (RejoinOutcome::Superseded, None),
                Err(e) => (RejoinOutcome::Failed, Some(e.0.as_str())),
            };
            platform::report_event(rejoin_event("reload", &id, outcome, 1, waited, cause));
            if outcome != RejoinOutcome::Failed {
                return;
            }
            if let Err(e) = joined {
                platform::warn(&format!(
                    "pharos: group rejoin failed group={id} error={}",
                    e.0
                ));
                note.set(Some(super::group_app::rejoin_failure(&e.0)));
            }
        });
    });
    // Each later API is a new connection: a group membership on the old one
    // is joined again over it.
    let resumed_once = use_hook(|| Rc::new(Cell::new(false)));
    use_effect(move || {
        let Some(api) = api.read().clone() else {
            return;
        };
        if resumed_once.replace(true) {
            together_again.reconnected(&api);
        }
    });
    // Reading saved offline is sent from wherever the user is (spec 036).
    #[cfg(all(feature = "web", target_arch = "wasm32"))]
    super::reader_web::use_pending_flush(api);
    // The play queue lives as long as the app, across pages and songs, and
    // is kept for the tab so a reload keeps it (FR-704).
    // A queue read back is held until the signed-in user is known, so no
    // song of another user's queue shows meanwhile (B1288); the stored copy
    // is not overwritten while it is held.
    let held = use_signal(restore_queue);
    let queue = use_signal(Queue::default);
    use_context_provider(|| QueueCtx(queue));
    use_effect(move || {
        if held.read().is_none() {
            store_queue(&queue.read().save());
        }
    });
    // Films, episodes and music videos queue apart from songs (V853).
    use_context_provider(|| VideoQueueCtx(Signal::new(Queue::default()), Signal::new(false)));
    // The mix that is on keeps the queue topped up (spec 024, B441).
    let mix = use_signal(|| None::<ActiveMix>);
    use_context_provider(|| MixCtx(mix));
    // Bumped when a saved mix is stored, so every list of them reloads.
    use_context_provider(|| mixes::SavedRev(Signal::new(0)));
    // Whether the queue is docked beside the compact player (B900).
    use_context_provider(|| QueueDock(Signal::new(super::listen::dock_shown())));
    mixes::use_top_up(api, queue, mix);
    let stored = use_context_provider(|| StoredMark(Signal::new(None))).0;
    use_context_provider(|| {
        MarkPlayed(mark_handler(
            Mark::Played,
            api,
            machine,
            flash,
            marks,
            stored,
        ))
    });
    use_context_provider(|| {
        MarkFavorite(mark_handler(
            Mark::Favorite,
            api,
            machine,
            flash,
            marks,
            stored,
        ))
    });
    // 051 FR-401: Remove from Continue watching, and the flash line's Undo.
    let resume_send = use_hook(|| send_resume(api));
    let remove_send = resume_send.clone();
    use_context_provider(|| {
        RemoveResume(remove_resume_handler(remove_send, machine, flash, marks))
    });
    let undo_resume = use_hook(|| undo_resume_handler(resume_send, machine, flash, marks));
    // 051 FR-404: the Add to playlist dialog, drawn here so an add outlives
    // the menu or row that asked for it.
    let playlist_pick = use_context_provider(|| super::playlists::PlaylistPick(Signal::new(None)));
    use_context_provider(|| super::playlists::PlaylistRev(Signal::new(0)));
    let search = Search {
        text: use_signal(String::new),
        find: use_signal(Find::default),
        hits: use_signal(|| Hits::Idle),
    };
    use_context_provider(|| search);
    // A switch between the server's library and the device's asks the term
    // again, and outdates a search in flight: the last answer listed what
    // the other library holds.
    let mut searched_in = use_signal(|| None::<Option<usize>>);
    use_effect(move || {
        let source = offline.read().as_ref().map(|lib| Rc::as_ptr(lib) as usize);
        let was = *searched_in.peek();
        searched_in.set(Some(source));
        if was.is_none() || was == Some(source) {
            return;
        }
        let text = search.text.peek().clone();
        if !text.trim().is_empty() {
            let ctx = Ctx {
                api,
                offline,
                machine,
                marks,
            };
            search.edit(ctx, text);
        }
    });
    let mut palette = Palette(use_signal(|| false));
    use_context_provider(|| palette);
    let mut report_open = ReportOpen(use_signal(|| false));
    use_context_provider(|| report_open);
    super::keys::provide_key_mode();
    let whats_new_state = use_whats_new_state();
    use_context_provider(|| whats_new_state);
    use_hook(move || {
        Rc::new(platform::on_key(move |key, ctrl, meta| {
            // Signed out there is no palette to open: leave the key alone
            // rather than open one that pops up right after sign-in.
            let signed_in = api.peek().is_some();
            if report::is_shortcut(key, ctrl, meta) && signed_in {
                report::note("key ctrl+shift+d: report a problem");
                report::opened_from(report::From::Shortcut);
                report_open.0.set(true);
                return true;
            }
            let toggle = palette::is_toggle(key, ctrl, meta) && signed_in;
            if toggle {
                report::note("key ctrl+k: palette");
                let opening = !*palette.0.peek();
                if opening {
                    search.clear();
                }
                palette.0.set(opening);
            }
            toggle
        }))
    });
    let nav = use_context::<Nav>();
    let mut start_over = use_signal(|| None::<ItemRef>);
    use_context_provider(|| StartOver(start_over));
    let StageCtx(mut start_stage) = use_context::<StageCtx>();
    let play_picks = use_signal(|| None);
    use_context_provider(|| PlayPicks(play_picks));
    use_context_provider(|| {
        PlayFromStart(EventHandler::new(move |id: ItemRef| {
            start_over.set(Some(id));
            start_stage.write().start_over(id);
            nav.0.call(Route::Watch(id));
        }))
    });
    // Signing out forgets the names pages loaded, so the tab title of a
    // signed-out page never shows the last user's item to the next one.
    let PageNames(mut names) = use_context::<PageNames>();
    let announcer = use_context::<PageAnnouncer>();
    let mut revisit = try_use_context::<super::revisit::Revisit>();
    use_effect(move || {
        let signing_in = matches!(machine.read().phase(), Phase::SignIn { .. });
        if *announcer.2.peek() != signing_in {
            let mut quiet = announcer.2;
            quiet.set(signing_in);
        }
        if signing_in {
            // Every road to sign-in, a revoked session or a refused resume
            // included: the next user's report must not carry this trail.
            report::forget();
            // Nor may Back draw them the last user's Home or titles.
            if let Some(revisit) = revisit.as_mut() {
                revisit.forget();
            }
            // Nor the flash line, which can name the last user's title
            // (Removed … from Continue watching) and hold its Undo.
            if flash.line.peek().is_some() || flash.undo.peek().is_some() {
                flash.clear();
            }
            if !names.peek().is_empty() {
                names.write().clear();
            }
            // Nor the live line, which can hold the last page's item name.
            if !announcer.0.peek().is_empty() {
                let mut line = announcer.0;
                line.set(String::new());
            }
            // And a name still on its way to it.
            if announcer.1.peek().is_some() {
                let mut pending = announcer.1;
                pending.set(None);
            }
            // The queue, kept for the tab (B1281), is not the next user's,
            // nor is one still held from before a reload.
            let mut queue = queue;
            if *queue.peek() != Queue::default() {
                queue.set(Queue::default());
            }
            let mut held = held;
            if held.peek().is_some() {
                held.set(None);
            }
        }
    });
    // Signing out ends the session, and the player with it; signing in
    // again on the watch route, which never changed, plays its item.
    let StageCtx(mut stage) = use_context::<StageCtx>();
    let at = route.clone();
    use_effect(use_reactive!(|(at,)| match machine.read().phase() {
        Phase::SignIn { .. } if stage.peek().item.is_some() => stage.write().close(),
        Phase::Ready => {
            let mut next = stage.peek().clone();
            if let Some(view) = next.resume(&at) {
                platform::info(&format!(
                    "pharos: stage view={} item={} reason=signin",
                    view.label(),
                    next.item.map(|i| i.to_string()).unwrap_or_default()
                ));
                stage.set(next);
            }
        }
        _ => {}
    }));
    // The library buttons, read again for each signed-in API; a reconnect
    // keeps the last list until the new one arrives.
    let mut libraries = use_signal(Vec::<Item>::new);
    let mut libraries_failed = use_signal(|| false);
    let mut libraries_asked = use_signal(|| 0u32);
    use_effect(move || {
        let _ = library_rev();
        let Some(api) = read_library(offline, api) else {
            return;
        };
        // Only the answer for the library still shown is kept: a server
        // reply that fails after the device's library took over is not
        // a failure of the list shown.
        let asked_at = libraries_asked.peek().wrapping_add(1);
        libraries_asked.set(asked_at);
        spawn(async move {
            let info = call("shell", "libraries");
            let asked = retry_once("libraries", || api.views(&info)).await;
            if *libraries_asked.peek() != asked_at {
                return;
            }
            match asked {
                Ok(page) => {
                    libraries.set(page.items);
                    libraries_failed.set(false);
                }
                // The last list, if any, stays; with none the bar says so.
                Err(_) => libraries_failed.set(true),
            }
        });
    });
    // The player hides the shell, so a watch page needs no trail.
    let shown = match route {
        Route::Browse(id) | Route::Title(id) => Some(id),
        _ => None,
    };
    let trail = use_resource(use_reactive!(|(shown,)| {
        let api = read_library(offline, api);
        async move {
            let (Some(api), Some(id)) = (api, shown) else {
                return Vec::new();
            };
            let info = call("shell", "trail");
            retry_once("trail", || trail::load(&api, &info, id))
                .await
                .unwrap_or_default()
        }
    }));

    use_effect(move || {
        let (phase, epoch, delay) = {
            let m = machine.read();
            (m.phase().clone(), m.epoch(), m.delay_ms())
        };
        match phase {
            Phase::Connecting if *started.peek() != Some(epoch) => {
                started.set(Some(epoch));
                start_attempt_timer(machine, epoch, slow_connect);
                if let Some(old) = task.write().take() {
                    old.cancel();
                }
                // A reconnect keeps the old API until the new one resumes,
                // so the screens keep what they loaded.
                task.set(Some(spawn(connect(
                    machine, api, session, outdated, epoch, delay,
                ))));
            }
            Phase::Connecting => {}
            Phase::Ready => {
                if *slow_connect.peek() {
                    slow_connect.set(false);
                }
            }
            _ => {
                if let Some(old) = task.write().take() {
                    old.cancel();
                }
                if session.peek().is_some() {
                    session.set(None);
                }
                if api.peek().is_some() {
                    api.set(None);
                    platform::forget_opt_in();
                    search.clear();
                    browse::forget_indexes();
                }
            }
        }
    });

    // Who is signed in, for the account menu; asked again on each resume.
    // A failed ask leaves the menu without a name rather than blocking it.
    // Asked again when the screens come up or go (a session ending clears
    // the name); a reconnect keeps the screens, and the name, until the new
    // API resumes. A memo, so other machine changes do not ask again.
    let me = use_me(
        machine,
        session,
        Rc::new(|api| {
            Box::pin(async move {
                let info = call("shell", "me");
                match retry_once("me", || api.me(&info)).await {
                    Ok(me) => {
                        let (api, user) = (api.clone(), me.id.clone());
                        spawn(async move {
                            let began = platform::now_ms();
                            let filled =
                                super::offline_device::fill_notes(&api, &user, platform::unix_ms())
                                    .await;
                            if filled.kept > 0 {
                                platform::info(&filled.log_line(platform::now_ms() - began));
                            }
                            if !filled.signed_out {
                                super::offline_device::sync_art(&user).await;
                            }
                        });
                        Some(me)
                    }
                    Err(e) => {
                        platform::warn(&format!("account: me failed: {e}"));
                        None
                    }
                }
            })
        }),
        |me| me.id.as_str(),
        Rc::new(move |me| {
            reconcile_kept_books(&me.id);
            claim_queue(queue, held, &me.id);
        }),
    );

    let account = AccountMe::new(me, session);
    use_context_provider(|| account);

    // Ready and reconnecting render through this one node, so a dropped
    // socket does not remount the screen (and its playing video).
    // With the native API off there is no session to ask for a manage
    // token, so Manage is the older app with its own sign-in.
    if route == Route::Manage && matches!(machine.read().phase(), Phase::NotEnabled) {
        return rsx! { RootApp {} };
    }
    let device_shown = offline.read().is_some();
    if machine.read().shows_screens() || device_shown {
        let notice = {
            let m = machine.read();
            if m.reconnecting() {
                None
            } else {
                m.notice().map(str::to_owned)
            }
        };
        let reconnecting = machine.read().reconnecting();
        let me = account.me();
        // The update notice waits while the full player is up: it sat over
        // the picture for the whole film, and nothing in it is urgent there.
        let on_player = {
            let stage = stage.read();
            stage.item.is_some() && stage.view == View::Full
        };
        return rsx! {
            Shell {
                in_group: shell_group_view.read().active,
                libraries: libraries(),
                libraries_failed: libraries_failed(),
                trail: trail.read().clone().unwrap_or_default(),
                account: rsx! {
                    WhatsNewButton {}
                    AccountMenu {
                        me,
                        kept_books: move |()| kept_book_count(),
                        on_sign_out: move |_| {
                            if machine.peek().signing_out() {
                                return;
                            }
                            let sent_at = machine.peek().sign_ins();
                            machine.write().apply(Event::SignOutSubmitted);
                            report::forget();
                            spawn(async move {
                                let reply = platform::sign_out().await;
                                let out = sign_out_answered(&mut machine.write(), reply, sent_at);
                                // Signed out: no kept book stays on the device.
                                // The queue is emptied by the sign-in effect.
                                if out {
                                    forget_kept_books("sign-out").await;
                                    offline_video::forget_user();
                                    super::offline_device::forget_catalogue();
                                    super::offline_device::forget_art().await;
                                }
                            });
                        },
                    }
                },
                search: rsx! { TopSearch {} },
                if let Some(server) = outdated().filter(|_| !on_player && !update_dismissed()) {
                    if platform::can_reload() {
                        p { class: "pharos-error", role: "alert",
                            "Pharos has been updated. Reload to keep using it. "
                            button { class: "pharos-button", onclick: move |_| platform::reload(), "Reload" }
                            " "
                            button { class: "pharos-button", onclick: move |_| update_dismissed.set(true), "Dismiss" }
                        }
                    } else {
                        // An installed app has nothing to reload: the
                        // update is a new build.
                        p { class: "pharos-error", role: "alert",
                            {app_outdated_line(pharos_client::SCHEMA_VERSION, server)}
                            " "
                            button { class: "pharos-button", onclick: move |_| update_dismissed.set(true), "Dismiss" }
                        }
                    }
                }
                if device_shown {
                    OfflineNote { reconnecting: !matches!(machine.read().phase(), Phase::Ready) }
                } else if reconnecting {
                    p { class: "pharos-error pharos-connection-shell", role: "alert", {CONNECTION_LOST} }
                } else if back_online() {
                    p { class: "pharos-offline-note pharos-offline-note--back", role: "status",
                        span { class: "pharos-offline-dot" }
                        strong { "Back online." }
                        " Your full library is filling back in."
                    }
                }
                if let Some(message) = notice {
                    ErrorNote { message }
                }
                if let Some(line) = flash.line.read().clone() {
                    FlashNote {
                        text: line.text,
                        error: line.error,
                        // Offered only to the session that removed it: a
                        // sign-out, sign-in or reconnect takes it away.
                        undo: flash
                            .undo
                            .read()
                            .as_ref()
                            .is_some_and(|u| u.session == machine.read().session()),
                        on_undo: move |_| {
                            // Taken out first: an `if let` on the peek would
                            // hold its borrow while the handler clears it.
                            let undo = flash.undo.peek().clone();
                            if let Some(u) = undo {
                                undo_resume.call(u);
                            }
                        },
                    }
                }
                Screen { route: route.clone() }
                StageView {}
                super::keys::KeyLayer { route: route.clone(), on_palette: move |_| {
                    search.clear();
                    palette.0.set(true);
                } }
                WhatsNew { route }
                if (palette.0)() {
                    PaletteScreen {}
                }
                if (report_open.0)() {
                    ReportScreen {}
                }
                if let Some(request) = (playlist_pick.0)() {
                    super::playlists::PlaylistPicker { key: "{request.items.len()}-{request.name}", request }
                }
            }
        };
    }
    let phase = machine.read().phase().clone();
    // Only the phone and TV apps choose their server (FR-901).
    let chooses_server = platform::current_server().is_some();
    match phase {
        Phase::Connecting | Phase::Ready => {
            let m = machine.read();
            // Cut off with something on the device, the shell above shows
            // it (spec 049) once the verdict has run, right after this.
            match m.waiting() {
                Some(why) => rsx! {
                    StatusView {
                        title: "Waiting for the server…",
                        detail: format!("{why} Trying again in {} s.", m.delay_ms().div_ceil(1000)),
                        action: None,
                        after: chooses_server.then(|| rsx! { ServerChangeOffer {} }),
                    }
                },
                None => rsx! {
                    StatusView {
                        title: "Connecting…",
                        detail: "Opening a connection to the server.",
                        action: None,
                    }
                },
            }
        }
        Phase::NotEnabled => rsx! {
            StatusView {
                title: "This interface is not enabled",
                detail: "The server has the native API turned off \
                         ([server.native_api].enabled). The existing screens are under Manage.",
                action: Some(("Open Manage".to_string(), EventHandler::new(move |_| nav.0.call(Route::Manage)))),
            }
        },
        Phase::Unreachable { detail } => rsx! {
            StatusView {
                title: "Cannot connect",
                detail,
                action: Some(("Try again".to_string(), EventHandler::new(move |_| machine.write().apply(Event::Retry)))),
                after: chooses_server.then(|| rsx! { ServerChangeOffer {} }),
            }
        },
        Phase::ServerAddress { error } => rsx! {
            ServerAddressView {
                error,
                current: platform::current_server().unwrap_or_default(),
                on_submit: move |raw: String| {
                    let chosen = super::tv_page::usable_server(&raw)
                        .map_err(str::to_owned)
                        .and_then(|server| platform::set_server(Some(&server)));
                    if let Err(e) = &chosen {
                        platform::info(&format!("pharos: server address refused reason={e}"));
                    }
                    machine.write().apply(Event::ServerChosen(chosen));
                },
                // Keeping the server the app has: stored as chosen, which
                // also ends a change's request for this screen.
                on_cancel: platform::current_server().is_some().then(|| {
                    EventHandler::new(move |_| {
                        let kept = platform::set_server(platform::current_server().as_deref());
                        machine.write().apply(Event::ServerChosen(kept));
                    })
                }),
            }
        },
        Phase::SignIn { error, busy } => rsx! {
            SignInView {
                error,
                busy,
                on_submit: move |(name, password): (String, String)| {
                    machine.write().apply(Event::SignInSubmitted);
                    spawn(async move {
                        let reply = platform::sign_in(&name, &password).await;
                        note_sign_in_made_here(&reply);
                        machine.write().apply(Event::SignInAnswered(reply));
                    });
                },
                after: (platform::offers_quick_connect() || chooses_server).then(|| rsx! {
                    if platform::offers_quick_connect() {
                        QuickConnectSignIn {
                            on_signed_in: move |reply: SignInReply| {
                                note_sign_in_made_here(&reply);
                                machine.write().apply(Event::SignInAnswered(reply));
                            },
                        }
                    }
                    if chooses_server {
                        ServerChangeOffer {}
                    }
                }),
            }
        },
    }
}

/// A Quick Connect code to approve from a signed-in device (Settings,
/// Approve a device), for a remote that makes typing a password slow. It
/// mints a code on mounting, replaces one that expires, and signs in once
/// the code is approved; leaving the page stops it.
#[component]
fn QuickConnectSignIn(on_signed_in: EventHandler<SignInReply>) -> Element {
    let mut code = use_signal(|| None::<String>);
    let _sign_in = use_future(move || async move {
        let reply = platform::quick_connect(move |minted| code.set(Some(minted))).await;
        on_signed_in.call(reply);
    });
    rsx! {
        section { class: "pharos-login pharos-quick-connect", aria_label: "Quick Connect",
            h2 { "Or use Quick Connect" }
            match code() {
                Some(code) => rsx! {
                    p { class: "pharos-quick-connect-code", aria_live: "polite", "{code}" }
                    p { class: "pharos-muted",
                        "On a signed-in device, open Settings, then Approve a device, and enter this code."
                    }
                },
                None => rsx! { p { class: "pharos-muted", "Getting a code…" } },
            }
        }
    }
}

/// Applies attempt `epoch`'s resume when the machine still accepts it, and
/// says whether it did and the server's schema when that is newer than this
/// build's. A superseded attempt notes nothing.
fn accept_resume(m: &mut Machine, epoch: u32, schema: Option<u32>) -> (bool, Option<u32>) {
    let accepted = m.accepts_resume(epoch);
    if accepted {
        m.apply(Event::Resumed { epoch });
    }
    let newer = schema.filter(|&v| accepted && pharos_client::is_outdated_by(v));
    (accepted, newer)
}

/// One connection attempt: wait out the backoff, open and resume, then
/// report the socket's close.
async fn connect(
    mut machine: Signal<Machine>,
    mut api: Signal<Option<NativeApi>>,
    mut session: Signal<Option<Session<NativeApi>>>,
    mut outdated: Signal<Option<u32>>,
    epoch: u32,
    delay_ms: u32,
) {
    platform::sleep_ms(delay_ms).await;
    // FR-901: nothing to open until a server is chosen.
    if platform::needs_server() {
        platform::info("pharos: connect verdict=no_server reason=build_names_none_and_none_stored");
        machine.write().apply(Event::NoServer { epoch });
        return;
    }
    let event = match platform::open(&call("connect", "resume")).await {
        Ok(mut open) => {
            // Published only while the machine still accepts this attempt:
            // a sign-out (or any screen) that won while it was in flight
            // keeps it, and its session, out. Decided and applied in one
            // step, before any other event can land.
            let (accepted, newer) = accept_resume(&mut machine.write(), epoch, open.server_schema);
            if let Some(server) = newer {
                platform::warn(&format!(
                    "pharos: server schema {server} is newer than this page's {}",
                    pharos_client::SCHEMA_VERSION
                ));
                outdated.set(Some(server));
            }
            if !accepted {
                let m = machine.peek();
                platform::info(&format!(
                    "pharos: resume publish verdict=dropped reason=attempt_no_longer_accepted epoch={epoch} current={} phase={:?}",
                    m.epoch(),
                    m.phase()
                ));
                return;
            }
            // The session this replaces has ended: a `me` asked on it must
            // not install its user once this one is up.
            offline_video::session_replaced(&open.session);
            api.set(Some(open.session.api().clone()));
            session.set(Some(open.session.clone()));
            platform::install_telemetry(open.session.api());
            let reason = platform::closed(&mut open.conn).await;
            Event::Closed { epoch, reason }
        }
        Err(OpenError::NotOpened(probe)) => Event::NotOpened { epoch, probe },
        Err(OpenError::NotSignedIn) => {
            let _cleaned = forget_user_on_refused_resume(&machine.peek(), epoch);
            Event::ResumeRefused { epoch }
        }
        // Signed out here all the same; the sign-in screen warns that the
        // account may come back after a restart.
        Err(OpenError::NotSignedInTokenKept) => {
            let _cleaned = forget_user_on_refused_resume(&machine.peek(), epoch);
            Event::ResumeRefusedTokenKept { epoch }
        }
        Err(OpenError::Resume(error)) => Event::ResumeFailed { epoch, error },
    };
    machine.write().apply(event);
}

/// The server knows no session for this device: nobody is signed in from
/// here on, so the proxy and the kept-video list stop serving the previous
/// user. An answer for an attempt that has since been replaced, or ended by
/// a sign-out while it was out, says nothing about the current state and is
/// left alone. A refusal of a session that was
/// Ready ends it through the machine's session-end hook, which does this
/// same cleanup with the user still known: doing it here as well would run
/// the hook with nobody signed in, and park every user's downloads.
/// Returns whether it cleaned up.
fn forget_user_on_refused_resume(machine: &Machine, epoch: u32) -> bool {
    let (verdict, reason) = if machine.epoch() != epoch {
        ("skipped", "stale_attempt")
    } else if *machine.phase() != Phase::Connecting {
        // A sign-out (or any screen) ended the attempt while it was out:
        // nobody is signed in from it, and that sign-out cleaned up.
        ("skipped", "attempt_ended")
    } else if machine.had_session() {
        ("skipped", "session_end_hook_cleans_up")
    } else {
        ("cleaned", "first_resume_refused")
    };
    platform::info(&format!(
        "pharos: resume refused cleanup verdict={verdict} reason={reason} epoch={epoch} current={} phase={:?}",
        machine.epoch(),
        machine.phase()
    ));
    let clean = verdict == "cleaned";
    if clean {
        offline_video::forget_user();
    }
    clean
}

pub(super) fn call(route: &str, action: &str) -> CallInfo {
    CallInfo {
        ui_route: route.into(),
        ui_action: action.into(),
        client_version: env!("CARGO_PKG_VERSION").into(),
        device: "web".into(),
        ..CallInfo::default()
    }
}

/// A finished load: the value, or the message to show. A `revoked` answer
/// also sends the app to sign-in.
/// As [`settle`], for a play: the failure keeps its kind and trace id for
/// the panel's hint and details line (038 FR-403/404).
fn settle_start<T>(
    mut machine: Signal<Machine>,
    result: Result<T, ClientError>,
) -> Result<T, StartFailure> {
    result.map_err(|e| {
        if e.needs_sign_in() {
            machine.write().apply(Event::NeedsSignIn);
        }
        StartFailure::from_client(&e)
    })
}

/// Whether a mark sent in session `sent_in` still belongs to a session
/// signed in now: one is (`had_session`, which a sign-out clears and an
/// outage keeps), and it is the one the mark was sent in. Logs the skip
/// when it does not.
fn mark_is_current(machine: &Machine, sent_in: u32, id: ItemRef) -> bool {
    let current = machine.session();
    let reason = if !machine.had_session() {
        "no_session"
    } else if current != sent_in {
        "stale_session"
    } else {
        return true;
    };
    platform::info(&format!(
        "pharos: mark {id} stored verdict=skipped reason={reason} sent_in={sent_in} current={current}"
    ));
    false
}

/// As [`settle`], for a call sent in `session`: a refusal ends only that
/// session ([`Event::SessionNeedsSignIn`]), and says so when it is stale.
fn settle_session<T>(
    mut machine: Signal<Machine>,
    session: u32,
    result: Result<T, ClientError>,
) -> Result<T, String> {
    result.map_err(|e| {
        if e.needs_sign_in() {
            let now = machine.peek().session();
            if now != session {
                platform::info(&format!(
                    "pharos: sign-in refusal verdict=ignored reason=stale_session sent_in={session} current={now}"
                ));
            }
            machine.write().apply(Event::SessionNeedsSignIn { session });
        }
        e.to_string()
    })
}

fn settle<T>(mut machine: Signal<Machine>, result: Result<T, ClientError>) -> Result<T, String> {
    result.map_err(|e| {
        if e.needs_sign_in() {
            machine.write().apply(Event::NeedsSignIn);
        }
        e.to_string()
    })
}

#[component]
fn Screen(route: Route) -> Element {
    match route {
        Route::Home => rsx! { HomeScreen {} },
        Route::Browse(id) => rsx! { BrowseScreen { id } },
        // Remounted per title so the version pick is read for each one.
        Route::Title(id) => remount_on(&id.to_string(), rsx! { TitleScreen { id } }),
        Route::Person(id) => rsx! { PersonScreen { id } },
        Route::Favourites => rsx! { FavouritesScreen {} },
        // The stage beside the screen draws the player (spec 020).
        Route::Watch(_) => rsx! {},
        Route::Read(id) => remount_on(&id.to_string(), reader_screen(id)),
        Route::SignIn => rsx! { Redirect { to: Route::Home } },
        Route::Manage => rsx! { super::manage::ManageScreen {} },
        Route::Appearance => {
            rsx! { SettingsLayout { current: Section::Appearance, AppearanceScreen {} } }
        }
        Route::Account => rsx! {
            SettingsLayout { current: Section::Account,
                AccountScreen {}
                ReaderPasswordsScreen {}
                if platform::current_server().is_some() {
                    ServerSettings {}
                }
            }
        },
        Route::ApproveDevice => {
            rsx! {
                SettingsLayout { current: Section::Devices,
                    ApproveDeviceScreen {}
                    MyDevicesScreen {}
                }
            }
        }
        Route::Playback => {
            rsx! { SettingsLayout { current: Section::Playback, PlaybackScreen {} } }
        }
        Route::Privacy => rsx! { SettingsLayout { current: Section::Privacy, PrivacyScreen {} } },
        Route::Downloads => {
            rsx! { SettingsLayout { current: Section::Downloads, DownloadsPage {} } }
        }
        Route::Moved { from, to } => {
            platform::info(&format!("pharos: route moved from={from} to={}", to.path()));
            rsx! { Redirect { to: *to } }
        }
        Route::Find => rsx! { FindScreen {} },
        Route::Together => rsx! { TogetherScreen {} },
        Route::TogetherGroup(id) => rsx! { InviteScreen { id } },
        Route::Playlist(id) => rsx! { super::playlists::PlaylistScreen { id } },
        // Guest mode is chosen as the page loads (`Root`); reached from inside
        // a signed-in app, the guest page has nothing for a member.
        Route::Guest => rsx! { Redirect { to: Route::Together } },
        Route::NotFound(path) => rsx! { NotFoundView { path } },
    }
}

/// Deletes every kept book and its record (spec 036 FR-005).
#[cfg(all(feature = "web", target_arch = "wasm32"))]
async fn forget_kept_books(why: &str) {
    super::kept_web::clear_all(why).await;
}

#[cfg(not(all(feature = "web", target_arch = "wasm32")))]
async fn forget_kept_books(_why: &str) {}

/// How many books are kept on this device, for Sign out's warning; `None`
/// when the record cannot be read.
#[cfg(all(feature = "web", target_arch = "wasm32"))]
fn kept_book_count() -> Option<usize> {
    super::kept_web::count()
}

#[cfg(not(all(feature = "web", target_arch = "wasm32")))]
fn kept_book_count() -> Option<usize> {
    Some(0)
}

/// Drops kept books that another user kept, once the signed-in user is known.
#[cfg(all(feature = "web", target_arch = "wasm32"))]
fn reconcile_kept_books(user: &str) {
    super::kept_web::reconcile(user);
}

#[cfg(not(all(feature = "web", target_arch = "wasm32")))]
fn reconcile_kept_books(_user: &str) {}

/// Settings, Downloads (spec 051 FR-702): what is downloaded to this
/// device, a part per kind. Videos and music show where their store is (the
/// phone app); books on every build.
#[component]
fn DownloadsPage() -> Element {
    rsx! {
        section { class: "pharos-settings-page pharos-downloads-page", aria_labelledby: "downloads-page-title",
            h2 { id: "downloads-page-title", "Downloads" }
            super::kept_video_view::VideoDownloads {}
            super::offline_view::DownloadsScreen {}
            super::offline_view::OfflineMusicSettings {}
            {on_this_device()}
        }
    }
}

/// Settings, Downloads, its books: the books downloaded to this device. The
/// cache is the browser's, so the other builds say so.
#[cfg(all(feature = "web", target_arch = "wasm32"))]
fn on_this_device() -> Element {
    rsx! { super::kept_web::OnThisDevice {} }
}

#[cfg(not(all(feature = "web", target_arch = "wasm32")))]
fn on_this_device() -> Element {
    rsx! {
        section { class: "pharos-downloads", aria_labelledby: "books-downloads-title",
            h3 { id: "books-downloads-title", "Books" }
            p { class: "pharos-setting-help", "Downloading books works in the browser app." }
        }
    }
}

/// [`Ctx::library`] for the app root, which holds the two signals.
fn read_library(
    offline: Signal<Option<Rc<OfflineLibrary>>>,
    api: Signal<Option<NativeApi>>,
) -> Option<Library> {
    if let Some(lib) = offline.read().clone() {
        return Some(Library::Device(lib));
    }
    api.read().clone().map(Library::Server)
}

/// How long the first connection may take before kept books open without it.
/// Short, because a phone in a tunnel reports itself online.
const SLOW_CONNECT_MS: u32 = 3_000;

/// Starts attempt `epoch`'s slow-connect timer: it fires only while that
/// attempt is still connecting.
fn start_attempt_timer(machine: Signal<Machine>, epoch: u32, slow_connect: Signal<bool>) {
    start_slow_connect(
        SLOW_CONNECT_MS,
        move || {
            let m = machine.peek();
            m.epoch() == epoch && *m.phase() == Phase::Connecting
        },
        || kept_any() || !offline_video::ready_for_last_user().is_empty(),
        slow_connect,
    );
}

/// Starts one connection attempt's slow-connect timer. Nothing is decided
/// when the attempt starts: a store published after that (the phone
/// registers its video store from two places) still counts. When the timer
/// fires on an attempt still connecting, the screen is cut off, and the
/// render decides what shows: `offline_start` reads the stores, subscribed
/// to a later publish, so the offline list appears whenever there is one.
/// `kept` is read then only for the log.
fn start_slow_connect(
    ms: u32,
    still_connecting: impl Fn() -> bool + 'static,
    kept: impl Fn() -> bool + 'static,
    mut slow: Signal<bool>,
) {
    spawn(async move {
        platform::sleep_ms(ms).await;
        if !still_connecting() {
            return;
        }
        let kept = kept();
        platform::info(&format!(
            "pharos: connect slow verdict={} kept={kept} after_ms={ms}",
            if kept {
                "offline_lists"
            } else {
                "lists_on_publish"
            }
        ));
        slow.set(true);
    });
}

/// Whether anything is kept on this device (a browser's book, a phone's
/// download): one read, made only when a connection attempt starts.
#[cfg(all(feature = "web", target_arch = "wasm32"))]
fn kept_any() -> bool {
    super::kept_web::read().is_some()
}

#[cfg(not(all(feature = "web", target_arch = "wasm32")))]
fn kept_any() -> bool {
    super::offline_start::any_downloaded()
}

#[cfg(all(feature = "web", target_arch = "wasm32"))]
fn platform_offline() -> bool {
    super::kept_web::is_offline()
}

#[cfg(not(all(feature = "web", target_arch = "wasm32")))]
fn platform_offline() -> bool {
    false
}

/// The reader draws with `quire-web`, which only the browser build has.
#[cfg(all(feature = "web", target_arch = "wasm32"))]
fn reader_screen(id: ItemRef) -> Element {
    rsx! { super::reader_web::ReaderScreen { id } }
}

#[cfg(not(all(feature = "web", target_arch = "wasm32")))]
fn reader_screen(_id: ItemRef) -> Element {
    rsx! { ErrorNote { message: "Books open in the browser app." } }
}

/// Where a player sits on the stage.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Slot {
    /// The item playing. `play` is its [`Stage::play`]; `waiting` while the
    /// song before it still shows, until this one's playback is negotiated.
    Current { play: u32, waiting: bool },
    /// The song handing over to it.
    Outgoing(Handoff),
    /// The song after the playing one, mounted ahead so it loads paused and
    /// starts the moment the playing one ends (ADR 0161). `play` is the
    /// [`Stage::play`] it takes then.
    Next { play: u32 },
}

impl Slot {
    /// The [`Stage::play`] this slot's player is, or will be once it starts.
    fn play(self) -> Option<u32> {
        match self {
            Slot::Current { play, .. } | Slot::Next { play } => Some(play),
            Slot::Outgoing(_) => None,
        }
    }

    fn class(self) -> &'static str {
        match self {
            Slot::Current { waiting: false, .. } => "pharos-stage-slot",
            Slot::Current { waiting: true, .. } => "pharos-stage-slot is-waiting",
            Slot::Outgoing(Handoff { ready: false, .. }) => "pharos-stage-slot is-outgoing",
            Slot::Outgoing(Handoff { ready: true, .. }) => {
                "pharos-stage-slot is-outgoing is-retired"
            }
            // Out of sight like a song still waiting on its playback.
            Slot::Next { .. } => "pharos-stage-slot is-waiting is-next",
        }
    }

    /// Out of sight, or shown but no longer the listener's to drive.
    fn hidden(self) -> bool {
        !matches!(self, Slot::Current { waiting: false, .. })
    }

    fn media_id(self) -> &'static str {
        match self {
            Slot::Current { .. } => VIDEO_ID,
            Slot::Outgoing(_) => OUTGOING_ID,
            Slot::Next { .. } => NEXT_ID,
        }
    }

    /// Negotiates its playback again on a new connection. A song handing over
    /// is going: a new grant for it would supersede the playing item's
    /// session on the same device (B1536). The song mounted ahead is coming:
    /// it negotiates as the playing one does.
    fn negotiates_on_reconnect(self) -> bool {
        !matches!(self, Slot::Outgoing(_))
    }

    /// The song mounted ahead of the playing one's end (ADR 0161).
    fn is_next(self) -> bool {
        matches!(self, Slot::Next { .. })
    }
}

type OnMedia = Box<dyn FnMut(MediaEvent)>;

/// The sleep timer's end (051 FR-204): the sound fades out over
/// [`SLEEP_FADE_MS`](super::unattended::SLEEP_FADE_MS), playback pauses, and
/// the volume goes back to where it was for the next play. A pause is
/// reported like the viewer's own, so the position is saved. In a group the
/// group pauses, as the viewer's Pause would.
/// Puts the level a sleep fade started from back when the fade ends, also
/// when it is dropped unfinished.
struct FadeRestore {
    io: CopyValue<MediaIo>,
    volume: f64,
    muted: bool,
    /// The fade reached its pause. Dropped before that (the player was
    /// replaced mid-fade, as Up next playing on does), the stop is owed to
    /// whatever plays next.
    paused: bool,
}

impl Drop for FadeRestore {
    fn drop(&mut self) {
        if !self.paused {
            super::unattended::owe_stop();
        }
        // The player's MediaIo may already be gone with it.
        if let Ok(io) = self.io.try_read() {
            io.set_volume(VIDEO_ID, self.volume, self.muted);
            platform::info(&format!(
                "pharos: sleep timer volume restored volume={} muted={}",
                self.volume, self.muted
            ));
        } else {
            platform::info(&format!(
                "pharos: sleep timer volume restore skipped volume={} muted={} reason=player_gone",
                self.volume, self.muted
            ));
        }
    }
}

async fn fade_and_pause(io: CopyValue<MediaIo>, group: Option<Rc<super::group_app::AppSession>>) {
    use super::unattended::{fade_volume, SLEEP_FADE_MS, SLEEP_FADE_STEPS};
    let state = io.read().state(VIDEO_ID);
    if state.paused {
        // Paused here is not paused in the group: a group Play may already
        // be scheduled to start this player, so the group still hears the
        // stop (no fade: nothing is sounding).
        if group.is_some_and(|g| g.pause_group()) {
            platform::info(
                "pharos: sleep timer paused by=group faded=false reason=already_paused_here",
            );
        } else {
            platform::info("pharos: sleep timer pause skipped reason=already_paused");
        }
        return;
    }
    // The level comes back however the fade ends: paused, or cut off when
    // the player unmounts mid-fade (the task is cancelled), so the next
    // song is not left quiet.
    let mut restore = FadeRestore {
        io,
        volume: state.volume,
        muted: state.muted,
        paused: false,
    };
    if !state.muted {
        for step in 1..=SLEEP_FADE_STEPS {
            io.read()
                .set_volume(VIDEO_ID, fade_volume(state.volume, step), false);
            platform::sleep_ms(SLEEP_FADE_MS / SLEEP_FADE_STEPS).await;
        }
    }
    // An explicit pause: someone may have paused during the fade, and a
    // toggle would then resume the group.
    let by = match group {
        Some(g) if g.pause_group() => "group",
        _ => {
            io.read().pause(VIDEO_ID);
            "local"
        }
    };
    restore.paused = true;
    platform::info(&format!(
        "pharos: sleep timer paused by={by} position_ms={} faded={}",
        io.read().position_ms(VIDEO_ID),
        !state.muted
    ));
}

/// "Still watching?" answered Stop, or not answered at all (051 FR-203):
/// the player stops as the Stop key does. It pauses, reports where it
/// stopped (`stop`), leaves the full player and closes the stage, so the
/// server's playback and its transcode end.
fn stop_unwatched(
    io: CopyValue<MediaIo>,
    mut stage: Signal<Stage>,
    nav: Nav,
    stop: impl FnOnce(),
    item: ItemRef,
    reason: &'static str,
) {
    io.read().pause(VIDEO_ID);
    stop();
    if stage.peek().view == View::Full {
        leave_player(nav);
    }
    stage.write().close();
    platform::info(&format!(
        "pharos: stage view=closed item={item} reason={reason}"
    ));
}

/// The `reason` a queue move held for an audiobook's sleep timer logs.
const SLEEP_TIMER_HOLD: &str = "sleep_timer";

/// Why a queued song's end does not move the queue on, if it does not: it
/// already handed over under a crossfade, or an audiobook's sleep timer
/// stops at its end (which this disarms, the timer having fired).
fn ended_holds(handed_off: bool, book_stop: &super::audiobook::StopAtEnd) -> Option<&'static str> {
    if handed_off {
        return Some("handed_off");
    }
    if book_stop.armed() {
        book_stop.arm(false);
        return Some(SLEEP_TIMER_HOLD);
    }
    None
}

/// What [`gapless_ahead`] decides on, from the playing song's handler.
struct GaplessAhead<'a, F: FnOnce() -> Option<ItemRef>> {
    playing_id: ItemRef,
    context: super::gapless::Context,
    state: MediaState,
    /// The song the queue plays after this one, asked only near the end.
    next: F,
    /// The refusal last told, so each is logged once per song.
    told: &'a Cell<Option<super::gapless::Refusal>>,
    stage: Signal<Stage>,
}

/// Mount the next song ahead of the playing one's end, or let a mounted one
/// go (ADR 0161, V1544). Called on every clock tick, so it only reads the
/// stage unless something changes.
fn gapless_ahead<F: FnOnce() -> Option<ItemRef>>(a: GaplessAhead<'_, F>) {
    use super::gapless::{refusal, window, Refusal, Window};
    let GaplessAhead {
        playing_id,
        context,
        state,
        next,
        told,
        mut stage,
    } = a;
    let drop = |mut stage: Signal<Stage>, reason: &str| {
        if stage.peek().next.is_none() {
            return;
        }
        if let Some(next) = stage.write().drop_next() {
            platform::info(&format!(
                "pharos: gapless dropped item={playing_id} next={next} reason={reason}"
            ));
        }
    };
    if let Some(why) = refusal(context) {
        if why != Refusal::NotQueuedSong && told.replace(Some(why)) != Some(why) {
            platform::info(&format!(
                "pharos: gapless skipped item={playing_id} reason={}",
                why.label()
            ));
        }
        drop(stage, why.label());
        return;
    }
    match window(state.position_ms, state.duration_ms) {
        Window::Unknown | Window::Near => {}
        Window::Far => drop(stage, "seek_back"),
        Window::Ahead => {
            let to = match next() {
                Some(to) if to != playing_id => to,
                // The end of the queue, or the same song again: it plays
                // out and `Ended` decides, as before.
                _ => return drop(stage, "no_next"),
            };
            let mounted = stage.peek().next.map(|n| n.id);
            if mounted == Some(to) {
                return;
            }
            if stage.write().prepare(playing_id, to) {
                platform::info(&format!(
                    "pharos: gapless prepare item={playing_id} next={to} at_ms={} duration_ms={} replaced={}",
                    state.position_ms,
                    state.duration_ms,
                    mounted.map_or_else(|| "none".to_owned(), |m| m.to_string())
                ));
            }
        }
    }
}

/// The playing song ended and the queue plays `to`: start the song mounted
/// ahead at once when it is `to` and its playback is negotiated, with the
/// ended song's volume. Says how the hand-over went for the gap report.
fn gapless_start(
    playing_id: ItemRef,
    to: ItemRef,
    mut stage: Signal<Stage>,
    ended: MediaState,
) -> super::song_gap::Path {
    use super::song_gap::Path;
    let next = stage.peek().next;
    match next {
        Some(n) if n.id == to && n.negotiated => {
            platform::set_volume(NEXT_ID, ended.volume, ended.muted);
            platform::play(NEXT_ID);
            platform::info(&format!(
                "pharos: gapless start item={playing_id} next={to} verdict=started"
            ));
            Path::Gapless
        }
        // Still negotiating: it keeps its player and starts once it is the
        // playing one.
        Some(n) if n.id == to => {
            platform::info(&format!(
                "pharos: gapless start item={playing_id} next={to} verdict=not_ready"
            ));
            Path::Cut
        }
        Some(n) => {
            if let Some(dropped) = stage.write().drop_next() {
                platform::info(&format!(
                    "pharos: gapless dropped item={playing_id} next={dropped} reason=queue_changed now={to} was={}",
                    n.id
                ));
            }
            Path::Cut
        }
        None => Path::Cut,
    }
}

/// The player's media handler, for `timeupdate`s that arrive outside
/// Dioxus events (`platform::on_time_update`).
#[derive(Default)]
struct Ticks {
    on_media: RefCell<Option<OnMedia>>,
    media_id: Cell<&'static str>,
}

/// The one player (spec 020): full on the watch route, else a floating
/// window or a mini bar. It sits beside the routed screen, so a route change
/// restyles it rather than unmounting it and its stream.
#[component]
fn StageView() -> Element {
    let StageCtx(stage) = use_context::<StageCtx>();
    use_stage_root_data(stage);
    let s = stage.read();
    let (Some(id), Some(key)) = (s.item, s.key()) else {
        // Songs can wait in the queue with nothing playing (B1540).
        return rsx! { super::stage::IdleQueueBar {} };
    };
    // The playing item first, so a lookup by element id that both players
    // share (the visualiser's canvas) finds its own.
    let outgoing = s.outgoing();
    let mut slots = vec![(
        key,
        id,
        Slot::Current {
            play: s.play,
            waiting: outgoing.as_ref().is_some_and(|(h, _)| !h.ready),
        },
    )];
    if let Some((handoff, key)) = outgoing {
        slots.push((key, handoff.from, Slot::Outgoing(handoff)));
    }
    if let Some((next, key)) = s.upcoming() {
        slots.push((key, next.id, Slot::Next { play: next.play }));
    }
    let class = format!(
        "pharos-stage is-{}{}",
        s.view.label(),
        if s.video { " is-video" } else { "" }
    );
    let mut style = format!(
        "--pharos-stage-x: {:.4}; --pharos-stage-y: {:.4};",
        s.spot.x, s.spot.y
    );
    if let Some(w) = s.width {
        style.push_str(&format!(" --pharos-stage-user-w: {w:.0}px;"));
    }
    let floating = s.view == View::Floating;
    rsx! {
        div { id: STAGE_ID, class, style,
            // Another item (the next episode) mounts a new playback rather
            // than re-rendering this one's; a song handing over keeps its own.
            for (key, id, slot) in slots {
                div {
                    key: "{key}",
                    class: slot.class(),
                    "inert": slot.hidden().then_some("true"),
                    WatchScreen { id, slot }
                }
            }
            if super::stage::grip_shown(floating) {
                StageGrip {}
            }
        }
    }
}

/// The stage's view on `<html>`, for the page around it: the waiting-queue
/// bar is a mini bar too, and nothing docked clears it (FR-601).
fn use_stage_root_data(stage: Signal<Stage>) {
    let queue = try_use_context::<QueueCtx>();
    let together = try_use_context::<Together>();
    let nav = try_use_context::<Nav>().is_some();
    use_effect(move || {
        let s = stage.read();
        let view = if s.item.is_some() && s.key().is_some() {
            Some(s.view.label())
        } else {
            let in_group = together.as_ref().is_some_and(|t| t.view.read().active);
            let upcoming = queue.map_or(0, |QueueCtx(q)| q.read().upcoming().len());
            (nav && super::stage::idle_queue_shown(s.item, in_group, upcoming)).then_some("mini")
        };
        root_data::set(root_data::STAGE, view);
    });
    use_drop(|| root_data::set(root_data::STAGE, None));
}

/// The one search the top bar's box and the palette share, so a term typed
/// in the bar is still there, with its matches, in the palette.
#[derive(Clone, Copy)]
struct Search {
    text: Signal<String>,
    find: Signal<Find>,
    hits: Signal<Hits>,
}

impl Search {
    /// Each edit starts a debounced search, and only the reply to the newest
    /// edit is kept. The previous term's matches are dropped at once, so a
    /// pick during the debounce cannot open a match for other text.
    fn edit(mut self, ctx: Ctx, value: String) {
        let generation = self.find.write().edit(&value);
        self.text.set(value);
        let Some(generation) = generation else {
            self.hits.set(Hits::Idle);
            return;
        };
        // Not "no matches" until the reply says so (B826).
        self.hits.set(Hits::Searching);
        spawn(async move {
            platform::sleep_ms(DEBOUNCE_MS).await;
            if !self.find.peek().is_current(generation) {
                return;
            }
            let Some(api) = ctx.peek_library() else {
                self.hits.set(Hits::Idle);
                return;
            };
            let term = self.find.peek().term().to_owned();
            let reply = api
                .search(&call("find", "search"), &term, RESULT_LIMIT)
                .await;
            if !self.find.peek().is_current(generation) {
                return;
            }
            match settle(ctx.machine, reply) {
                Ok(page) => self.hits.set(Hits::Found(page)),
                Err(message) => self.hits.set(Hits::Failed(message)),
            }
        });
    }

    /// Forgets the term and its matches, and outdates any search in flight:
    /// a session's results must not reach whoever signs in next.
    fn clear(mut self) {
        let _ = self.find.write().edit("");
        self.text.set(String::new());
        self.hits.set(Hits::Idle);
    }
}

/// Whether the Ctrl+K / Cmd+K palette is open.
#[derive(Clone, Copy)]
struct Palette(Signal<bool>);

/// Whether the "Report a problem" sheet is open (016 US5).
#[derive(Clone, Copy)]
struct ReportOpen(Signal<bool>);

/// The sheet over the page. What it will send is captured and rendered once,
/// when it opens, and Send posts those very bytes.
#[component]
fn ReportScreen() -> Element {
    let ctx = use_context::<Ctx>();
    let mut open = use_context::<ReportOpen>().0;
    let preview = use_hook(|| report::render(&report::ReportContext::capture()));
    let mut note = use_signal(String::new);
    let mut sending = use_signal(|| false);
    let mut result = use_signal(|| None::<Result<String, String>>);
    rsx! {
        report::ReportView {
            open: true,
            note: note(),
            preview: preview.clone(),
            sending: sending(),
            result: result(),
            on_note: move |text: String| note.set(text),
            on_send: move |_| {
                if *sending.peek() {
                    return;
                }
                let Some(api) = ctx.api.peek().clone() else {
                    result.set(Some(Err("not signed in".to_owned())));
                    return;
                };
                sending.set(true);
                let bytes = preview.clone().into_bytes();
                let text = note.peek().clone();
                spawn(async move {
                    let size = bytes.len();
                    let sent = api
                        .report_problem(&call("telemetry", "report"), &text, &bytes)
                        .await;
                    let outcome = settle(ctx.machine, sent);
                    match &outcome {
                        Ok(id) => platform::info(&format!("pharos: report sent id={id} bytes={size}")),
                        Err(e) => platform::warn(&format!("pharos: report failed bytes={size} error={e}")),
                    }
                    sending.set(false);
                    result.set(Some(outcome));
                });
            },
            on_close: move |_| open.set(false),
            on_copy: move |id: String| {
                spawn(async move {
                    if !platform::copy_text(&id).await {
                        platform::warn(&format!("pharos: report id {id} not copied: clipboard refused"));
                    }
                });
            },
        }
    }
}

/// The search page at `/find?q=` (FR-207). It shares the top bar's search,
/// takes its term from the URL on arrival, and keeps the URL in step as the
/// term changes, so Back from a match returns to these results.
#[component]
fn FindScreen() -> Element {
    let ctx = use_context::<Ctx>();
    let search = use_context::<Search>();
    use_hook(move || {
        let term = find::term_of(&platform::current_search());
        // The URL is the page's state: no term starts it empty, rather than
        // writing the last search back into the URL. Back to the same term
        // keeps the matches it already has.
        if term.trim().is_empty() {
            if !search.text.peek().is_empty() {
                search.clear();
            }
        } else if search.find.peek().term() != term.trim() {
            search.edit(ctx, term);
        }
    });
    use_effect(|| platform::focus_by_id(super::views::FIND_INPUT));
    use_effect(move || {
        let query = find::find_query(&(search.text)());
        let here = Route::parse(&platform::current_path()) == Route::Find;
        if here && platform::current_search() != query {
            platform::replace(&format!("{}{query}", Route::Find.path()));
        }
    });
    rsx! {
        super::views::FindView {
            text: (search.text)(),
            hits: (search.hits)(),
            on_input: move |value| search.edit(ctx, value),
        }
    }
}

/// Opens the search page on `term` (FR-207).
fn open_find(nav: Nav, term: &str) {
    nav.0.call(Route::Find);
    platform::replace(&format!("{}{}", Route::Find.path(), find::find_query(term)));
}

/// The palette over the page: places to go and what to resume from the home
/// reply, then the shared search's matches once something is typed.
#[component]
fn PaletteScreen() -> Element {
    let ctx = use_context::<Ctx>();
    let search = use_context::<Search>();
    let nav = use_context::<Nav>();
    let mut palette = use_context::<Palette>();
    let mut active = use_signal(|| Some(0_usize));
    let mut home = use_signal(Home::default);
    // Read again when the library changes (the server's or the device's):
    // the last one's rows could open what this one cannot, so they go at
    // once.
    let mut home_asked = use_signal(|| 0u32);
    use_effect(move || {
        let library = ctx.library();
        let asked_at = home_asked.peek().wrapping_add(1);
        home_asked.set(asked_at);
        home.set(Home::default());
        let Some(api) = library else {
            return;
        };
        spawn(async move {
            let reply = settle(ctx.machine, api.home(&call("palette", "home")).await);
            if *home_asked.peek() != asked_at {
                return;
            }
            match reply {
                Ok(reply) => home.set(reply),
                // Places and search still work without it.
                Err(message) => platform::warn(&format!("palette: home failed: {message}")),
            }
        });
    });
    // Selected, so typing replaces a term the palette opens on.
    use_effect(|| platform::select_field(PALETTE_INPUT));
    let kept = move || {
        platform::stored_theme(palette::SEARCHES_KEY)
            .unwrap_or_else(|e| {
                platform::warn(&format!("palette: past searches unreadable: {e}"));
                None
            })
            .unwrap_or_default()
    };
    let searches = use_signal(move || palette::searches(&kept()));
    // A match opened from a term keeps the term, as a past search to pick.
    let remember = move || {
        let term = search.text.peek().trim().to_owned();
        let matched = matches!(&*search.hits.peek(), Hits::Found(page) if !page.items.is_empty());
        if term.is_empty() || !matched {
            return;
        }
        if let Err(e) =
            platform::store_theme(palette::SEARCHES_KEY, &palette::remember(&kept(), &term))
        {
            platform::warn(&format!("palette: search not kept: {e}"));
        }
    };
    let account = try_use_context::<AccountMe>();
    let admin = move || account.is_some_and(|me| me.me().is_some_and(|m| m.is_admin));
    let rows = use_memo(move || {
        let home = home.read();
        let libraries: Vec<_> = home.rails.iter().map(|rail| rail.library.clone()).collect();
        let recent: Vec<_> = home.resume.iter().chain(&home.listening).cloned().collect();
        let hits = search.hits.read();
        let page = match &*hits {
            Hits::Found(page) => Some(page),
            _ => None,
        };
        palette::rows(
            &searches.read(),
            &palette::places(&libraries, admin()),
            &recent,
            &search.text.read(),
            page,
        )
    });
    // Results arrive after the highlight was set: keep it on a row that
    // exists, so Enter opens what is highlighted.
    use_effect(move || {
        let len = rows.read().len();
        let now = *active.peek();
        let kept = match now {
            _ if len == 0 => None,
            Some(at) if at < len => Some(at),
            _ => Some(0),
        };
        if kept != now {
            active.set(kept);
        }
    });
    // The arrows can walk past the list's bottom edge; keep the pick in sight.
    use_effect(move || {
        if let Some(at) = active() {
            reveal_palette_row(at);
        }
    });
    let failed = match &*search.hits.read() {
        Hits::Failed(message) => Some(message.clone()),
        _ => None,
    };
    let mut close = move || palette.0.set(false);
    let mut report_open = use_context::<ReportOpen>().0;
    let mut run_command = move |command: palette::Command| {
        report::note(&format!("palette: {}", command.label()));
        close();
        match command {
            palette::Command::ReportProblem => {
                report::opened_from(report::From::Palette);
                report_open.set(true);
            }
        }
    };
    let on_key = move |evt: KeyboardEvent| match evt.key() {
        // A TV moves the real focus onto the results instead: OK on the
        // input opens the remote's keyboard, never picks (B1331).
        Key::Named(NamedKey::ArrowDown) | Key::Named(NamedKey::ArrowUp) if !tv_search_button() => {
            evt.prevent_default();
            let down = evt.key() == Key::Named(NamedKey::ArrowDown);
            let next = find::step(*active.peek(), rows.peek().len(), down);
            active.set(next);
        }
        Key::Named(NamedKey::Enter) => {
            evt.prevent_default();
            let picked = active.peek().and_then(|at| rows.peek().get(at).cloned());
            match picked {
                Some(Row::Search(term)) => {
                    active.set(Some(0));
                    search.edit(ctx, term);
                }
                Some(Row::Command(command)) => run_command(command),
                Some(row) => {
                    if let Some(route) = row.route() {
                        remember();
                        close();
                        nav.0.call(route);
                    }
                }
                None => {}
            }
        }
        // Closes rather than letting the search input clear itself.
        Key::Named(NamedKey::Escape) => {
            evt.prevent_default();
            close();
        }
        _ => {}
    };
    rsx! {
        PaletteView {
            text: (search.text)(),
            rows: rows(),
            active: active(),
            failed,
            searching: matches!(&*search.hits.read(), Hits::Searching),
            on_input: move |value| {
                active.set(Some(0));
                search.edit(ctx, value);
            },
            on_key,
            on_pick: move |_| {
                remember();
                close();
            },
            on_close: move |_| close(),
            on_command: run_command,
        }
    }
}

/// What an installed app (the TV's) says when the server is newer than
/// it: both versions, and how to update (FR-610). There is nothing to
/// reload: the update is a new build.
fn app_outdated_line(app: u32, server: u32) -> String {
    format!(
        "The Pharos server has been updated (version {server}); this app is version {app}. \
         Some things may not work until you install the latest Pharos TV app."
    )
}

/// Whether the top bar offers a Search button in place of the search box:
/// on the Android TV app (FR-602).
fn tv_search_button() -> bool {
    super::shell::current().remote_driven()
}

/// The top bar's search box: the shared search's first matches in a list
/// under it, walked with the arrow keys. Enter opens the match the arrows
/// are on, or the palette with all of them.
#[component]
fn TopSearch() -> Element {
    let ctx = use_context::<Ctx>();
    let search = use_context::<Search>();
    let nav = use_context::<Nav>();
    let mut palette = use_context::<Palette>();
    let mut open = use_signal(|| false);
    let mut active = use_signal(|| None::<usize>);
    let suggestions = move || match &*search.hits.peek() {
        Hits::Found(page) => page
            .items
            .iter()
            .take(find::SUGGEST_LIMIT)
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    // A TV has no keyboard to type into the box from and no Ctrl+K: the bar
    // holds a Search button that opens the palette, its input focused, where
    // the remote's keyboard comes up (FR-602).
    if tv_search_button() {
        return rsx! {
            button {
                class: "pharos-search-open",
                r#type: "button",
                onclick: move |_| {
                    platform::info("pharos: palette opened via=banner");
                    palette.0.set(true);
                },
                "Search"
            }
        };
    }
    let on_key = move |evt: KeyboardEvent| match evt.key() {
        Key::Named(NamedKey::ArrowDown) | Key::Named(NamedKey::ArrowUp) => {
            evt.prevent_default();
            open.set(true);
            let down = evt.key() == Key::Named(NamedKey::ArrowDown);
            let next = find::step(*active.peek(), suggestions().len(), down);
            active.set(next);
        }
        Key::Named(NamedKey::Enter) => {
            evt.prevent_default();
            let picked = active
                .peek()
                .and_then(|at| suggestions().into_iter().nth(at));
            open.set(false);
            active.set(None);
            match picked {
                Some(item) => nav.0.call(open_route(&item)),
                None if !search.text.peek().trim().is_empty() => {
                    open_find(nav, &search.text.peek());
                }
                None => {}
            }
        }
        // A search input clears itself on Escape; the first press only
        // closes the list, and a second, with the list shut, clears.
        Key::Named(NamedKey::Escape) if *open.peek() => {
            evt.prevent_default();
            open.set(false);
            active.set(None);
        }
        _ => {}
    };
    rsx! {
        SearchBox {
            text: (search.text)(),
            hits: (search.hits)(),
            open: open(),
            active: active(),
            on_input: move |value| {
                open.set(true);
                active.set(None);
                search.edit(ctx, value);
            },
            hint: format!("Search ({})", platform::palette_keys()),
            on_key,
            on_open: move |_| open.set(true),
            on_close: move |_| {
                open.set(false);
                active.set(None);
            },
            on_all: move |_| {
                open.set(false);
                open_find(nav, &search.text.peek());
            },
        }
    }
}

/// The group client for the signed-in session, `None` while signed out.
fn group_client(ctx: Ctx) -> Option<Groups> {
    ctx.api.peek().as_ref().map(group_api)
}

/// The groups running now, or why they cannot be listed.
async fn list_groups(api: Option<Groups>) -> Result<Vec<GroupSummary>, GroupError> {
    match api {
        Some(api) => api.list().await,
        None => Err(GroupError("Sign in to watch together".into())),
    }
}

/// Join `id` and go to what the group is watching. A group that has not
/// said yet takes us there when it does (the store navigates on its item).
fn join_group(ctx: Ctx, together: Together, nav: Nav, id: String) {
    let Some(api) = ctx.api.peek().clone() else {
        return;
    };
    let session = together.session(&api);
    let mut error = together.error;
    error.set(None);
    // The server's Item navigates away before the join answers; the join must
    // outlive the page that started it, or the membership never begins.
    spawn_forever(async move {
        match session.join(&id).await {
            Ok(group) => {
                if let Some(item) = group.item {
                    nav.0.call(Route::Watch(item));
                }
            }
            Err(e) => error.set(Some(e.0)),
        }
    });
}

/// Leave the group this device is in, from outside the player (B1361). The
/// leave outlives the page, like a join.
fn leave_group(together: Together) {
    // Not filtered on `active`: mid-rejoin the session is briefly inactive
    // while the page still shows the group, and `leave` is what cancels that
    // rejoin. A click there must not be dropped.
    let Some(session) = together.current() else {
        platform::info("pharos: group leave skipped from=together cause=no_session");
        return;
    };
    let mut error = together.error;
    error.set(None);
    platform::info("pharos: group leave from=together");
    // The session logs a refused leave itself; the device is out of the
    // group either way, and the server's own prune finishes the job.
    spawn_forever(async move { session.leave().await });
}

/// The Together page: the groups running now.
#[component]
fn TogetherScreen() -> Element {
    let nav = use_context::<Nav>();
    let ctx = use_context::<Ctx>();
    let together = use_context::<Together>();
    // A failure shown here is not news to the next screen.
    use_drop({
        let mut error = together.error;
        move || error.set(None)
    });
    // The client is read per request, so Try again after a reconnect asks
    // over the new connection.
    let mut groups = use_resource(move || list_groups(group_client(ctx)));
    super::live::use_group_list_updates(ctx.api, groups);
    // What each group is watching, looked up once the list is in.
    let watching = use_resource(move || {
        let listed = groups.read().clone();
        let native = ctx.api.peek().clone();
        async move {
            let (Some(Ok(listed)), Some(native)) = (listed, native) else {
                return Vec::new();
            };
            group_titles(&native, &listed).await
        }
    });
    // The group this device is in, so the page can offer Leave group (B1361).
    let current = {
        let view = (together.view)();
        view.id.clone().filter(|_| view.active)
    };
    // While the list loads or fails, the way out of the group still shows.
    let leave_now = current.is_some().then(|| {
        let together = together.clone();
        rsx! { InAGroup { on_leave: move |()| leave_group(together.clone()) } }
    });
    let state = groups.read();
    match state.as_ref() {
        None => rsx! {
            {leave_now}
            Loading {}
        },
        Some(Err(e)) => {
            platform::warn(&format!("pharos: together list failed error={}", e.0));
            rsx! {
                {leave_now}
                LoadFailure {
                    error: LoadError {
                        headline: "We couldn't list the groups watching together.".to_owned(),
                        raw: e.0.clone(),
                        trace_id: None,
                    },
                    on_retry: move |()| groups.restart(),
                }
            }
        }
        Some(Ok(listed)) => rsx! {
            if let Some(message) = together.error.read().clone() {
                ErrorNote { message }
            }
            TogetherView {
                groups: listed.clone(),
                on_join: {
                    let together = together.clone();
                    move |id: String| join_group(ctx, together.clone(), nav, id)
                },
                watching: watching.read().clone().unwrap_or_default(),
                current: current.clone(),
                on_leave: move |()| leave_group(together.clone()),
            }
        },
    }
}

/// Each listed group's item as the viewer reads it ("Show · S1 · E2"), by
/// group id. A lookup that fails leaves that group's title out.
async fn group_titles(api: &NativeApi, groups: &[GroupSummary]) -> Vec<(String, String)> {
    let mut titles = Vec::new();
    for group in groups {
        let Some(item) = group.item else {
            continue;
        };
        match api.detail(&call("together", "list"), item).await {
            Ok(detail) => {
                let (title, line) = super::views::watch_heading(&detail.item);
                let text = match line {
                    Some(line) => format!("{title} · {line}"),
                    None => title,
                };
                titles.push((group.id.clone(), text));
            }
            Err(e) => platform::warn(&format!(
                "pharos: together title lookup failed group={} error={e}",
                group.id
            )),
        }
    }
    titles
}

/// An invite link: join the group if it still runs.
#[component]
fn InviteScreen(id: String) -> Element {
    let nav = use_context::<Nav>();
    let ctx = use_context::<Ctx>();
    let together = use_context::<Together>();
    // A failure shown here is not news to the next screen.
    use_drop({
        let mut error = together.error;
        move || error.set(None)
    });
    let api = use_hook(move || group_client(ctx));
    let groups = use_resource({
        let api = api.clone();
        move || list_groups(api.clone())
    });
    let state = groups.read();
    match state.as_ref() {
        None => rsx! { Loading {} },
        Some(Err(e)) => rsx! { ErrorNote { message: e.0.clone() } },
        Some(Ok(groups)) => {
            let group: Option<GroupSummary> = groups.iter().find(|g| g.id == id).cloned();
            rsx! {
                if let Some(message) = together.error.read().clone() {
                    ErrorNote { message }
                }
                InviteView {
                    group,
                    on_join: move |id: String| join_group(ctx, together.clone(), nav, id),
                    on_start_new: move |_| nav.0.call(Route::Together),
                }
            }
        }
    }
}

/// Replace the current route once mounted (signed in at `/signin`).
#[component]
fn Redirect(to: Route) -> Element {
    let replace = use_context::<Replace>();
    use_effect(move || replace.0.call(to.clone()));
    rsx! { Loading {} }
}

/// FR-901 (V1611) — the phone's and TV's server, and the way to change it:
/// after asking, the viewer is signed out, this device's downloads are
/// marked for removal and the app closes; it opens on the address screen.
#[component]
fn ServerSettings() -> Element {
    let ctx = use_context::<Ctx>();
    let mut asking = use_signal(|| false);
    let mut failed = use_signal(|| None::<String>);
    let server = platform::current_server().unwrap_or_default();
    let change = move |_| {
        let mut machine = ctx.machine;
        if machine.peek().signing_out() {
            return;
        }
        let sent_at = machine.peek().sign_ins();
        machine.write().apply(Event::SignOutSubmitted);
        report::forget();
        spawn(async move {
            let reply = platform::sign_out().await;
            let may_go = server_change_may_go(&reply);
            let out = sign_out_answered(&mut machine.write(), reply, sent_at);
            if !out {
                platform::warn("pharos: server change verdict=stopped reason=sign_out_failed");
                failed.set(Some(
                    "Could not sign out, so the server was not changed.".into(),
                ));
                return;
            }
            // Signed out, so this screen is gone: what follows is said on
            // the sign-in screen.
            if !may_go {
                platform::warn("pharos: server change verdict=stopped reason=sign_in_kept");
                machine.write().tell_sign_in(
                    "The server was not changed, because this device still holds the sign-in."
                        .into(),
                );
                return;
            }
            forget_kept_books("server-change").await;
            offline_video::forget_user();
            super::offline_device::forget_catalogue();
            // Returns only when it could not mark the change.
            if let Err(e) = platform::change_server() {
                platform::warn(&format!("pharos: server change verdict=stopped reason={e}"));
                machine
                    .write()
                    .tell_sign_in(format!("The server was not changed: {e}"));
            }
        });
    };
    rsx! {
        section { class: "pharos-settings-section", aria_label: "Server",
            h3 { "Server" }
            p { class: "pharos-muted", "{server}" }
            if asking() {
                p { role: "alert",
                    "Changing server signs you out and removes everything downloaded from {server} on this device. Pharos then closes; open it again to enter the new address."
                }
                div { class: "pharos-actions",
                    button { class: "pharos-button pharos-button-danger", onclick: change, "Change server" }
                    button { class: "pharos-button pharos-button-quiet", onclick: move |_| asking.set(false), "Keep this server" }
                }
            } else {
                button { class: "pharos-button", onclick: move |_| asking.set(true), "Change server…" }
            }
            if let Some(e) = failed() {
                p { class: "pharos-error", role: "alert", "{e}" }
            }
        }
    }
}

/// FR-901 — Change server before any session: on the waiting, cannot-connect
/// and sign-in screens, so a mistyped address (one that answers, or one that
/// never does) is put right without clearing the app's data (CodeRabbit
/// 5080808551). After asking, as in Settings: this device's sign-in and
/// downloads go, and the app closes to open on the address screen.
#[component]
fn ServerChangeOffer() -> Element {
    let ctx = use_context::<Ctx>();
    let mut asking = use_signal(|| false);
    let mut busy = use_signal(|| false);
    let server = platform::current_server().unwrap_or_default();
    let change = move |_| {
        if *busy.peek() {
            return;
        }
        busy.set(true);
        let mut machine = ctx.machine;
        spawn(async move {
            // Returns only when the change could not be made.
            let failed = change_server_before_session().await;
            platform::warn(&format!(
                "pharos: server change verdict=stopped where=before_session reason={failed}"
            ));
            busy.set(false);
            asking.set(false);
            machine.write().server_change_failed(failed);
        });
    };
    rsx! {
        section { class: "pharos-server-change", aria_label: "Server",
            if asking() {
                p { role: "alert",
                    "Changing server removes this device's sign-in and everything downloaded from {server}. Pharos then closes; open it again to enter the new address."
                }
                div { class: "pharos-actions",
                    button { class: "pharos-button pharos-button-danger", disabled: busy(), onclick: change, "Change server" }
                    button { class: "pharos-button pharos-button-quiet", onclick: move |_| asking.set(false), "Keep this server" }
                }
            } else {
                button { class: "pharos-button pharos-button-quiet", onclick: move |_| asking.set(true), "Change server…" }
            }
        }
    }
}

/// The server change with no session to sign out of: the device token goes
/// first (it must not reach the next server), then the downloads, then the
/// change is marked and the app closes. Returns why, when it could not.
async fn change_server_before_session() -> String {
    let reply = platform::sign_out().await;
    if !server_change_may_go(&reply) {
        return "this device still holds the sign-in".into();
    }
    report::forget();
    forget_kept_books("server-change").await;
    offline_video::forget_user();
    super::offline_device::forget_catalogue();
    match platform::change_server() {
        Ok(()) => "the app did not close".into(),
        Err(e) => e,
    }
}

/// The Account page: the change-password form over the native session.
#[component]
fn AccountScreen() -> Element {
    let ctx = use_context::<Ctx>();
    let held = use_held_languages(ctx);
    let mut account = use_context::<AccountMe>();
    let mut busy = use_signal(|| false);
    let mut outcome = use_signal(|| None::<account_settings::Outcome>);
    let mut avatar_busy = use_signal(|| false);
    let mut avatar_outcome = use_signal(|| None::<account_settings::Outcome>);
    let mut description_language = use_signal(String::new);
    // Set once the viewer picks a language, so the mount read, if it answers
    // later, does not put the stored (older) value back on screen.
    let mut description_language_picked = use_signal(|| false);
    // Saves run one at a time, so quick picks can't land out of order.
    let mut description_language_saves = use_signal(|| None::<account_settings::SerialPref>);
    let mut description_language_failed = use_signal(|| None::<String>);
    let me = account.me();
    let report = move |e: &ClientError, what: &str| {
        if e.needs_sign_in() {
            let mut machine = ctx.machine;
            machine.write().apply(Event::NeedsSignIn);
        }
        platform::warn(&format!("account: {what} failed: {e}"));
    };
    super::load_once::use_load_once(ctx.api, move |api| async move {
        let key = account_settings::DESCRIPTION_LANGUAGE_PREF;
        match api
            .pref(&call("account", "description_language_read"), key)
            .await
        {
            Ok(_) if *description_language_picked.peek() => {}
            Ok(value) => description_language.set(
                value
                    .map(|v| String::from_utf8_lossy(&v).into_owned())
                    .unwrap_or_default(),
            ),
            Err(e) => {
                report(&e, "read description language");
                return false;
            }
        }
        true
    });
    rsx! {
        account_settings::AccountView {
            me,
            held_languages: account_settings::held_description_languages(&held.read()),
            busy: busy(),
            outcome: outcome(),
            avatar_busy: avatar_busy(),
            avatar_outcome: avatar_outcome(),
            on_change_password: move |(current, new): (String, String)| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                if *busy.peek() {
                    return;
                }
                busy.set(true);
                outcome.set(None);
                spawn(async move {
                    let result = api
                        .change_password(&call("account", "change_password"), &current, &new)
                        .await;
                    if let Err(e) = &result {
                        report(e, "change password");
                    }
                    outcome.set(Some(result.map_err(|e| account_settings::refusal_message(&e))));
                    busy.set(false);
                });
            },
            on_pick_avatar: move |_| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                if *avatar_busy.peek() {
                    return;
                }
                // Busy from the dialog on, so a second click opens no second picker.
                avatar_busy.set(true);
                avatar_outcome.set(None);
                spawn(async move {
                    let picture = match platform::pick_picture(account_settings::MAX_AVATAR_BYTES).await {
                        Ok(Some(picture)) => picture,
                        Ok(None) => {
                            avatar_busy.set(false);
                            return;
                        }
                        Err(e) => {
                            platform::warn(&format!("account: picture not read: {e}"));
                            avatar_outcome.set(Some(Err(format!("Could not use that picture: {e}"))));
                            avatar_busy.set(false);
                            return;
                        }
                    };
                    let result = api.set_avatar(&call("account", "set_avatar"), &picture).await;
                    match &result {
                        Ok(_) => account.restart(),
                        Err(e) => report(e, "set avatar"),
                    }
                    avatar_outcome.set(Some(
                        result.map(|_| ()).map_err(|e| account_settings::avatar_refusal_message(&e)),
                    ));
                    avatar_busy.set(false);
                });
            },
            on_remove_avatar: move |_| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                if *avatar_busy.peek() {
                    return;
                }
                avatar_busy.set(true);
                avatar_outcome.set(None);
                spawn(async move {
                    let result = api.remove_avatar(&call("account", "remove_avatar")).await;
                    match &result {
                        Ok(()) => account.restart(),
                        Err(e) => report(e, "remove avatar"),
                    }
                    avatar_outcome.set(result.err().map(|e| Err(account_settings::avatar_refusal_message(&e))));
                    avatar_busy.set(false);
                });
            },
            description_language: description_language(),
            description_language_failed: description_language_failed(),
            on_description_language: move |value: String| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                description_language_picked.set(true);
                let before = description_language.peek().clone();
                description_language.set(value.clone());
                let Some(mut next) = description_language_saves
                    .write()
                    .get_or_insert_with(|| account_settings::SerialPref::new(before))
                    .pick(value)
                else {
                    return;
                };
                spawn(async move {
                    let key = account_settings::DESCRIPTION_LANGUAGE_PREF;
                    loop {
                        let ok = match api.set_pref(&call("account", "description_language_set"), key, next.as_bytes()).await {
                            Ok(()) => {
                                platform::info(&format!("account: description language set value={next}"));
                                description_language_failed.set(None);
                                true
                            }
                            Err(e) => {
                                report(&e, "set description language");
                                description_language_failed.set(Some(e.to_string()));
                                false
                            }
                        };
                        let mut saves = description_language_saves.write();
                        let Some(saves) = saves.as_mut() else { return };
                        match saves.finished(next, ok) {
                            Some(queued) => next = queued,
                            None => {
                                // Settled: show what the server holds.
                                let saved = saves.saved().to_string();
                                if *description_language.peek() != saved {
                                    description_language.set(saved);
                                }
                                return;
                            }
                        }
                    }
                });
            },
        }
    }
}

/// The Approve a device page: authorizes a Quick Connect code over the native session.
#[component]
fn ApproveDeviceScreen() -> Element {
    let ctx = use_context::<Ctx>();
    let mut busy = use_signal(|| false);
    let mut outcome = use_signal(|| None::<Result<(), String>>);
    let report = move |e: &ClientError, what: &str| {
        if e.needs_sign_in() {
            let mut machine = ctx.machine;
            machine.write().apply(Event::NeedsSignIn);
        }
        platform::warn(&format!("approve_device: {what} failed: {e}"));
    };
    rsx! {
        approve_device::ApproveDeviceView {
            busy: busy(),
            outcome: outcome(),
            on_approve: move |code: String| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                if *busy.peek() {
                    return;
                }
                busy.set(true);
                outcome.set(None);
                spawn(async move {
                    let result = api
                        .quick_connect_authorize(&call("approve_device", "quick_connect_authorize"), &code)
                        .await;
                    if let Err(e) = &result {
                        report(e, "quick connect authorize");
                    }
                    outcome.set(Some(result.map_err(|e| approve_device::refusal_message(&e))));
                    busy.set(false);
                });
            },
        }
    }
}

/// Settings → Devices, "Your devices": loads the user's devices and saves a
/// device's sound formats on each toggle, one save per device at a time.
#[component]
fn MyDevicesScreen() -> Element {
    use super::my_devices::{only_current, with_saved, without, MyDevicesState, MyDevicesView};
    let ctx = use_context::<Ctx>();
    let mut state = use_signal(|| MyDevicesState::Loading);
    let mut saving = use_signal(std::collections::BTreeSet::<String>::new);
    let mut problem = use_signal(|| None::<String>);
    let mut notice = use_signal(|| None::<String>);
    let mut signing_out = use_signal(|| false);
    // Counts connections. A call on a closed socket can hang instead of
    // failing, so a new connection drops every save still in flight: its
    // device can be changed again, and a late answer from the old one is
    // ignored.
    let mut connection = use_signal(|| 0u64);
    // Counts changes to the list. A reload's answer is dropped when the
    // list changed after it was asked (a later sign-out or save), so an
    // older snapshot never brings back a device just signed out.
    let mut listing = use_signal(|| 0u64);
    let report = move |e: &ClientError, what: &str| {
        if e.needs_sign_in() {
            let mut machine = ctx.machine;
            machine.write().apply(Event::NeedsSignIn);
        }
        platform::warn(&format!("my_devices: {what} failed: {e}"));
    };
    // Loads again on a new connection, which may be another account.
    use_effect(move || {
        let api = ctx.api.read().clone();
        *connection.write() += 1;
        // A sign-out asked on the old connection may never answer; its
        // answer is ignored anyway, so the buttons come back.
        signing_out.set(false);
        let dropped = std::mem::take(&mut *saving.write());
        if !dropped.is_empty() {
            platform::warn(&format!(
                "my_devices: connection changed with {} save(s) in flight; dropped: {dropped:?}",
                dropped.len()
            ));
            problem.set(Some(
                "The connection dropped before the sound formats saved. Try again.".to_owned(),
            ));
        }
        let Some(api) = api else {
            return;
        };
        // The old list's toggles would save on the new connection and then
        // be overwritten by this load's older snapshot; hide them meanwhile.
        state.set(MyDevicesState::Loading);
        *listing.write() += 1;
        let loaded_on = *connection.peek();
        spawn(async move {
            let result = api.my_devices(&call("my_devices", "my_devices")).await;
            if *connection.peek() != loaded_on {
                platform::warn(
                    "my_devices: device list answered after the connection changed; ignored",
                );
                return;
            }
            match result {
                Ok(devices) => state.set(MyDevicesState::Loaded(devices)),
                Err(e) => {
                    report(&e, "my devices");
                    state.set(MyDevicesState::Failed(format!(
                        "Couldn't load your devices: {e}"
                    )));
                }
            }
        });
    });
    // Reloads the list after a sign-out, so it shows what the server holds.
    let reload = move || {
        let Some(api) = ctx.api.peek().clone() else {
            return;
        };
        let loaded_on = *connection.peek();
        let asked_at = *listing.peek();
        spawn(async move {
            let result = api.my_devices(&call("my_devices", "my_devices")).await;
            if *connection.peek() != loaded_on || *listing.peek() != asked_at {
                platform::info("my_devices: reload answered after the list changed; ignored");
                return;
            }
            match result {
                Ok(devices) => state.set(MyDevicesState::Loaded(devices)),
                Err(e) => report(&e, "my devices"),
            }
        });
    };
    rsx! {
        MyDevicesView {
            state: state(),
            saving: saving(),
            problem: problem(),
            now_ms: platform::wall_clock_ms() as i64,
            signing_out: signing_out(),
            notice: notice(),
            on_sign_out: move |device_id: String| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                if *signing_out.peek() {
                    return;
                }
                signing_out.set(true);
                problem.set(None);
                notice.set(None);
                let started_on = *connection.peek();
                let name = match &*state.peek() {
                    MyDevicesState::Loaded(d) => d
                        .iter()
                        .find(|d| d.id == device_id)
                        .map(|d| d.name.clone())
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                spawn(async move {
                    let result = api
                        .sign_out_device(&call("my_devices", "sign_out_device"), &device_id)
                        .await;
                    // A new connection cleared the flag already, and may
                    // have a sign-out of its own in flight.
                    if *connection.peek() != started_on {
                        platform::warn("my_devices: sign-out answered after the connection changed; ignored");
                        return;
                    }
                    signing_out.set(false);
                    match result {
                        // Already gone is what was asked for.
                        Ok(()) | Err(ClientError::Api { kind: "notFound", .. }) => {
                            platform::info(&format!("my_devices: signed out device={device_id}"));
                            let current = state.peek().clone();
                            if let MyDevicesState::Loaded(devices) = current {
                                state.set(MyDevicesState::Loaded(without(devices, &device_id)));
                                *listing.write() += 1;
                            }
                            notice.set(Some(format!("Signed out {name}.")));
                        }
                        Err(e) => {
                            report(&e, "sign out device");
                            problem.set(Some(format!("Couldn't sign out {name}: {e}")));
                            reload();
                        }
                    }
                });
            },
            on_sign_out_others: move |()| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                if *signing_out.peek() {
                    return;
                }
                signing_out.set(true);
                problem.set(None);
                notice.set(None);
                let started_on = *connection.peek();
                spawn(async move {
                    let result = api
                        .sign_out_other_devices(&call("my_devices", "sign_out_other_devices"))
                        .await;
                    if *connection.peek() != started_on {
                        platform::warn("my_devices: sign-out of the others answered after the connection changed; ignored");
                        return;
                    }
                    signing_out.set(false);
                    match result {
                        Ok(n) => {
                            platform::info(&format!("my_devices: signed out other devices count={n}"));
                            // The others are gone whatever a reload says
                            // or whether it answers.
                            let current = state.peek().clone();
                            if let MyDevicesState::Loaded(devices) = current {
                                state.set(MyDevicesState::Loaded(only_current(devices)));
                                *listing.write() += 1;
                            }
                            notice.set(Some(match n {
                                1 => "Signed out 1 other device.".to_owned(),
                                n => format!("Signed out {n} other devices."),
                            }));
                        }
                        Err(e) => {
                            report(&e, "sign out other devices");
                            problem.set(Some(format!("Couldn't sign out the other devices: {e}")));
                        }
                    }
                    reload();
                });
            },
            on_change: move |(device_id, codecs): (String, Vec<String>)| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                if !saving.write().insert(device_id.clone()) {
                    return;
                }
                problem.set(None);
                let started_on = *connection.peek();
                spawn(async move {
                    let result = api
                        .set_device_converted_audio(
                            &call("my_devices", "set_device_converted_audio"),
                            &device_id,
                            &codecs,
                        )
                        .await;
                    if *connection.peek() != started_on {
                        platform::warn(&format!(
                            "my_devices: save for {device_id} answered after the connection changed; ignored"
                        ));
                        return;
                    }
                    match result {
                        Ok(()) => {
                            let current = state.peek().clone();
                            if let MyDevicesState::Loaded(devices) = current {
                                state.set(MyDevicesState::Loaded(with_saved(devices, &device_id, codecs)));
                                *listing.write() += 1;
                            }
                        }
                        Err(e) => {
                            report(&e, "set device converted audio");
                            problem.set(Some(format!("Couldn't save the sound formats: {e}")));
                        }
                    }
                    saving.write().remove(&device_id);
                });
            },
        }
    }
}

/// Settings → Account, "E-readers" (045): loads the user's e-reader
/// passwords, makes one and shows it once, and revokes one. One call at a
/// time; a new connection loads the list again and drops a password still
/// shown, which belongs to the session that made it.
#[component]
fn ReaderPasswordsScreen() -> Element {
    use super::reader_passwords::{
        opds_url, ReaderPasswordsState, ReaderPasswordsView, ShownPassword,
    };
    let ctx = use_context::<Ctx>();
    let account = use_context::<AccountMe>();
    let mut state = use_signal(|| ReaderPasswordsState::Loading);
    let mut busy = use_signal(|| false);
    let mut shown = use_signal(|| None::<ShownPassword>);
    let mut copied = use_signal(|| None::<bool>);
    let mut problem = use_signal(|| None::<String>);
    let mut opds_path = use_signal(|| "/opds/".to_owned());
    let mut connection = use_signal(|| 0u64);
    let username = account.me().map(|me| me.name);
    let report = move |e: &ClientError, what: &str| {
        if e.needs_sign_in() {
            let mut machine = ctx.machine;
            machine.write().apply(Event::NeedsSignIn);
        }
        platform::warn(&format!("reader_passwords: {what} failed: {e}"));
    };
    let load = move |api: NativeApi| {
        let loaded_on = *connection.peek();
        spawn(async move {
            let result = api
                .reader_passwords(&call("reader_passwords", "reader_passwords"))
                .await;
            if *connection.peek() != loaded_on {
                return;
            }
            match result {
                Ok(list) => state.set(ReaderPasswordsState::Loaded(list)),
                Err(e) => {
                    report(&e, "list");
                    state.set(ReaderPasswordsState::Failed(format!(
                        "Couldn't load your e-reader passwords: {e}"
                    )));
                }
            }
        });
    };
    use_effect(move || {
        let api = ctx.api.read().clone();
        *connection.write() += 1;
        busy.set(false);
        shown.set(None);
        copied.set(None);
        let Some(api) = api else {
            return;
        };
        state.set(ReaderPasswordsState::Loading);
        load(api);
    });
    rsx! {
        ReaderPasswordsView {
            state: state(),
            busy: busy(),
            shown: shown(),
            copied: copied(),
            problem: problem(),
            opds_url: opds_url(&platform::page_origin(), &opds_path()),
            username,
            on_create: move |label: String| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                if *busy.peek() {
                    return;
                }
                busy.set(true);
                problem.set(None);
                copied.set(None);
                let started_on = *connection.peek();
                spawn(async move {
                    let result = api
                        .create_reader_password(&call("reader_passwords", "create_reader_password"), &label)
                        .await;
                    if *connection.peek() != started_on {
                        return;
                    }
                    match result {
                        Ok(created) => {
                            opds_path.set(created.opds_path.clone());
                            shown.set(Some(ShownPassword {
                                label: created.listed.label.clone(),
                                password: created.password,
                            }));
                            load(api);
                        }
                        Err(e) => {
                            report(&e, "create");
                            problem.set(Some(super::reader_passwords::create_problem(&e)));
                        }
                    }
                    busy.set(false);
                });
            },
            on_copy: move |password: String| {
                spawn(async move {
                    let ok = platform::copy_text(&password).await;
                    if !ok {
                        platform::select_field("reader-password-secret");
                    }
                    copied.set(Some(ok));
                });
            },
            on_done: move |()| {
                shown.set(None);
                copied.set(None);
            },
            on_revoke: move |id: String| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                if *busy.peek() {
                    return;
                }
                busy.set(true);
                problem.set(None);
                let started_on = *connection.peek();
                spawn(async move {
                    let result = api
                        .revoke_reader_password(&call("reader_passwords", "revoke_reader_password"), &id)
                        .await;
                    if *connection.peek() != started_on {
                        return;
                    }
                    if let Err(e) = &result {
                        report(e, "revoke");
                        problem.set(Some(format!("Couldn't revoke the password: {e}")));
                    }
                    load(api);
                    busy.set(false);
                });
            },
        }
    }
}

/// The Appearance page: the theme gallery, imports, and the editor, mapped
/// onto the shared theme state.
#[component]
fn AppearanceScreen() -> Element {
    let themes = use_context::<Themes>();
    let mut editing = use_signal(|| None::<Editing>);
    let notice = use_signal(|| None::<Notice>);
    let mut library_transition = use_signal(stored_library_transition);
    let mut overlay_effect = use_signal(stored_overlay_effect);
    let mut effects_level = use_signal(stored_effects_level);
    let mut speaker_colours = use_signal(stored_speaker_colours);
    let mut effects_detail = use_signal(stored_effects_detail);
    let cards = use_memo(move || theme_cards(&themes.catalogue.read()));
    // Leaving the page mid-edit must put the active theme back.
    use_drop(move || {
        if editing.peek().is_some() {
            themes.apply_active();
        }
    });

    let applied = themes.applied.read().clone();
    let mut list: Vec<ThemeCard> = cards.read().clone();
    for card in list.iter_mut() {
        card.active = card.name == applied;
    }
    let auto = *themes.active.read() == device::AUTO;
    let editor = editing
        .read()
        .as_ref()
        .map(|state| editor_view(state, &themes.catalogue.read()));
    let notice_now = notice.read().clone();
    let library_transition_now = *library_transition.read();
    let overlay_effect_now = *overlay_effect.read();
    let effects_level_now = *effects_level.read();
    let speaker_colours_now = *speaker_colours.read();
    let effects_detail_now = *effects_detail.read();

    rsx! {
        AppearanceView {
            themes: list,
            auto,
            editor,
            notice: notice_now,
            library_transition: library_transition_now,
            on_library_transition: move |fx: LibraryTransition| {
                if let Err(e) = store_library_transition(fx) {
                    show(notice, not_saved("the library transition", &e, Lasts::UntilReload));
                }
                platform::apply_library_transition(fx);
                library_transition.set(fx);
                platform::info(&format!("pharos: library_transition set={}", fx.as_str()));
            },
            overlay_effect: overlay_effect_now,
            on_overlay_effect: move |fx: OverlayEffect| {
                if let Err(e) = store_overlay_effect(fx) {
                    show(notice, not_saved("the controls effect", &e, Lasts::UntilReload));
                }
                platform::apply_overlay_effect(fx);
                overlay_effect.set(fx);
                platform::info(&format!("pharos: overlay_effect set={}", fx.as_str()));
            },
            effects_level: effects_level_now,
            on_effects_level: move |level: EffectsLevel| {
                if let Err(e) = store_effects_level(level) {
                    show(notice, not_saved("the subtitle effects", &e, Lasts::UntilReload));
                }
                effects_level.set(level);
                platform::info(&format!("pharos: effects_level set={}", level.as_str()));
            },
            speaker_colours: speaker_colours_now,
            on_speaker_colours: move |on: bool| {
                if let Err(e) = store_speaker_colours(on) {
                    show(notice, not_saved("the speaker colours", &e, Lasts::UntilReload));
                }
                speaker_colours.set(on);
                platform::info(&format!("pharos: speaker_colours set={on}"));
            },
            effects_detail: effects_detail_now,
            on_effects_detail: move |detail: EffectsDetail| {
                if let Err(e) = store_effects_detail(detail) {
                    show(notice, not_saved("the effects detail", &e, Lasts::UntilReload));
                }
                // Asking for more is a fresh try: an old drop's cap would
                // hold Rich at the tier that dropped.
                let cleared = detail == EffectsDetail::Rich
                    && stored_tier_drop().is_some()
                    && clear_tier_drop().is_ok();
                effects_detail.set(detail);
                platform::info(&format!(
                    "pharos: effects_detail set={} tier_cap_cleared={cleared}",
                    detail.as_str()
                ));
            },
            on_pick: move |name: String| {
                editing.set(None);
                themes.choose(name.clone());
                notify(notice, format!("Applied {name}"), false);
            },
            on_auto: move |()| {
                editing.set(None);
                themes.choose(device::AUTO.to_owned());
                notify(notice, "Following the system".to_owned(), false);
            },
            on_customise: move |base: String| customise(themes, editing, notice, base),
            on_edit_custom: move |name: String| edit_custom(themes, editing, notice, &name),
            on_delete: move |name: String| delete(themes, editing, notice, &name),
            on_export: move |name: String| export(themes, notice, &name),
            on_import_file: move |()| import_file(themes, notice),
            on_import_paste: move |text: String| import(themes, notice, text),
            on_edit: move |edit: Edit| edit_draft(themes, editing, edit),
            on_save: move |()| save_editor(themes, editing, notice),
            on_cancel: move |()| cancel(themes, editing, notice),
        }
    }
}

/// One account pref the Playback page edits: the value on screen and the
/// saves that put it on the server.
#[derive(Clone, Copy)]
struct AccountPref {
    value: Signal<String>,
    /// Set once the viewer picks, so the mount read, if it answers later,
    /// does not put the stored (older) value back on screen.
    picked: Signal<bool>,
    /// Saves run one at a time, so quick picks can't land out of order.
    saves: Signal<Option<account_settings::SerialPref>>,
}

/// Read `key` once into a new [`AccountPref`].
fn use_account_pref(
    ctx: Ctx,
    notice: Signal<Option<Notice>>,
    key: &'static str,
    what: &'static str,
) -> AccountPref {
    let mut pref = AccountPref {
        value: use_signal(String::new),
        picked: use_signal(|| false),
        saves: use_signal(|| None),
    };
    super::load_once::use_load_once(ctx.api, move |api| async move {
        match api.pref(&call("playback", what), key).await {
            Ok(_) if *pref.picked.peek() => {}
            Ok(value) => pref.value.set(
                value
                    .map(|v| String::from_utf8_lossy(&v).into_owned())
                    .unwrap_or_default(),
            ),
            Err(e) => {
                if e.needs_sign_in() {
                    let mut machine = ctx.machine;
                    machine.write().apply(Event::NeedsSignIn);
                }
                platform::warn(&format!("playback: read {what} failed: {e}"));
                notify(
                    notice,
                    format!("Could not load your {what} setting: {e}"),
                    true,
                );
                return false;
            }
        }
        true
    });
    pref
}

impl AccountPref {
    /// The viewer picked `value`: show it, save it, and on a failed save put
    /// back what the server holds and say so.
    fn pick(
        mut self,
        ctx: Ctx,
        notice: Signal<Option<Notice>>,
        key: &'static str,
        what: &'static str,
        value: String,
    ) {
        let Some(api) = ctx.api.peek().clone() else {
            return;
        };
        self.picked.set(true);
        let before = self.value.peek().clone();
        self.value.set(value.clone());
        let Some(mut next) = self
            .saves
            .write()
            .get_or_insert_with(|| account_settings::SerialPref::new(before))
            .pick(value)
        else {
            return;
        };
        spawn(async move {
            let mut failed = None;
            loop {
                let ok = match api
                    .set_pref(&call("playback", what), key, next.as_bytes())
                    .await
                {
                    Ok(()) => {
                        platform::info(&format!("playback: {what} set value={next}"));
                        true
                    }
                    Err(e) => {
                        if e.needs_sign_in() {
                            let mut machine = ctx.machine;
                            machine.write().apply(Event::NeedsSignIn);
                        }
                        platform::warn(&format!("playback: set {what} failed: {e}"));
                        failed = Some(account_settings::refusal_message(&e));
                        false
                    }
                };
                let mut saves = self.saves.write();
                let Some(saves) = saves.as_mut() else { return };
                match saves.finished(next, ok) {
                    Some(queued) => next = queued,
                    None => {
                        let saved = saves.saved().to_string();
                        if *self.value.peek() != saved {
                            self.value.set(saved);
                        }
                        if let Some(reason) = failed {
                            notify(
                                notice,
                                format!("Could not save your {what} setting: {reason}"),
                                true,
                            );
                        }
                        return;
                    }
                }
            }
        });
    }
}

/// The languages the library holds, for the language selects (051
/// FR-405): empty until they load. A failure keeps the fixed lists, says so
/// in the log and is tried again on the next connection, as is a page opened
/// offline.
fn use_held_languages(ctx: Ctx) -> Signal<pharos_client::api::LibraryLanguages> {
    let mut held = use_signal(pharos_client::api::LibraryLanguages::default);
    super::load_once::use_load_once(ctx.api, move |api| async move {
        match api
            .library_languages(&call("settings", "library_languages"))
            .await
        {
            Ok(langs) => {
                platform::info(&format!(
                    "pharos: library languages verdict=loaded audio={} subtitle={} description={}",
                    langs.audio.len(),
                    langs.subtitle.len(),
                    langs.description.len()
                ));
                held.set(langs);
                true
            }
            Err(e) => {
                platform::warn(&format!(
                    "pharos: library languages verdict=failed error={e}; offering the fixed lists"
                ));
                false
            }
        }
    });
    held
}

/// The Playback page: this device's quality ceiling, subtitle size and
/// crossfade, each kept in local storage.
#[component]
fn PlaybackScreen() -> Element {
    let ctx = use_context::<Ctx>();
    let held = use_held_languages(ctx);
    let notice = use_signal(|| None::<Notice>);
    let audio_language = use_account_pref(
        ctx,
        notice,
        playback_settings::AUDIO_LANGUAGE_PREF,
        "audio language",
    );
    let subtitle_language = use_account_pref(
        ctx,
        notice,
        playback_settings::SUBTITLE_LANGUAGE_PREF,
        "subtitle language",
    );
    let subtitle_mode = use_account_pref(
        ctx,
        notice,
        playback_settings::SUBTITLE_MODE_PREF,
        "subtitle mode",
    );
    let next_episode = use_account_pref(
        ctx,
        notice,
        super::unattended::NEXT_EPISODE_PREF,
        "next episode",
    );
    // The players read the switch from the app's copy: keep it in step with
    // what this page shows (051 FR-201).
    let next_auto = try_use_context::<super::unattended::NextEpisodeAuto>();
    use_effect(move || {
        let stored = next_episode.value.read().clone();
        // Empty until read (or unset, which is on): the app's copy stands.
        if stored.is_empty() {
            return;
        }
        if let Some(mut auto) = next_auto.map(|n| n.0) {
            let on = super::unattended::plays_next_by_itself(&stored);
            if *auto.peek() != Some(on) {
                auto.set(Some(on));
            }
        }
    });
    let mut max_quality = use_signal(|| stored_bitrate(MAX_BITRATE_KEY, parse_max_bitrate));
    let mut subtitle_size = use_signal(stored_subtitle_size);
    let mut crossfade = use_signal(crossfade_seconds);
    let mut episode_turn = use_signal(stored_episode_turn);
    let mut reactions = use_signal(reactions_shown);
    rsx! {
        playback_settings::PlaybackView {
            reactions: reactions(),
            on_reactions: move |on: bool| {
                if let Err(e) = set_reactions_shown(on) {
                    show(notice, not_saved("the reactions setting", &e, Lasts::UntilReload));
                }
                reactions.set(on);
            },
            notice: notice.read().clone(),
            held: held.read().clone(),
            audio_language: audio_language.value.read().clone(),
            on_audio_language: move |value: String| {
                audio_language.pick(ctx, notice, playback_settings::AUDIO_LANGUAGE_PREF, "audio language", value)
            },
            subtitle_language: subtitle_language.value.read().clone(),
            on_subtitle_language: move |value: String| {
                subtitle_language.pick(ctx, notice, playback_settings::SUBTITLE_LANGUAGE_PREF, "subtitle language", value)
            },
            subtitle_mode: subtitle_mode.value.read().clone(),
            on_subtitle_mode: move |value: String| {
                subtitle_mode.pick(ctx, notice, playback_settings::SUBTITLE_MODE_PREF, "subtitle mode", value)
            },
            next_episode: next_episode.value.read().clone(),
            on_next_episode: move |value: String| {
                next_episode.pick(ctx, notice, super::unattended::NEXT_EPISODE_PREF, "next episode", value)
            },
            episode_turn: episode_turn(),
            on_episode_turn: move |choice: EpisodeTurn| {
                if let Err(e) = store_episode_turn(choice) {
                    show(notice, not_saved("the episode transition", &e, Lasts::UntilReload));
                }
                episode_turn.set(choice);
            },
            max_quality: max_quality(),
            on_max_quality: move |bps: u64| {
                store_bitrate(MAX_BITRATE_KEY, bps);
                max_quality.set(bps);
                platform::info(&format!("pharos: max_bitrate set={}", max_bitrate_label(bps)));
            },
            subtitle_size: subtitle_size(),
            on_subtitle_size: move |size: SubtitleSize| {
                if let Err(e) = set_subtitle_size(size) {
                    show(notice, not_saved("the subtitle size", &e, Lasts::UntilReload));
                }
                subtitle_size.set(size);
            },
            subtitle_look: SUBTITLE_LOOK(),
            on_subtitle_look: move |look: SubtitleLook| {
                if let Err(e) = set_subtitle_look(look) {
                    show(notice, not_saved("the subtitle look", &e, Lasts::UntilReload));
                }
            },
            crossfade_s: crossfade(),
            on_crossfade: move |seconds| {
                set_crossfade_seconds(seconds);
                crossfade.set(seconds);
            },
        }
    }
}

/// The Privacy page: the account's diagnostics opt-in, saved on the server.
#[component]
fn PrivacyScreen() -> Element {
    let ctx = use_context::<Ctx>();
    let notice = use_signal(|| None::<Notice>);
    let mut diagnostics = use_signal(platform::opted_in);
    // Bumped when a save fails: the box is keyed on it, so the browser's
    // flipped checkbox is rebuilt from the server value.
    let mut diagnostics_gen = use_signal(|| 0_u32);
    // The box shows the server's choice, not whatever was cached at sign-in.
    use_future(move || async move {
        let api = ctx.api.peek().clone();
        if let Some(api) = api {
            if let Ok(on) = platform::load_opted_in(&api).await {
                diagnostics.set(on);
            }
        }
    });
    let mut report_open = use_context::<ReportOpen>();
    let mut reports = use_signal(Vec::new);
    let mut reload = use_signal(|| 0_u32);
    // Read again after the sheet closes: a report just sent is in the list.
    use_resource(move || async move {
        let _ = reload();
        if (report_open.0)() {
            return;
        }
        let Some(api) = ctx.api.peek().clone() else {
            return;
        };
        let listed = api
            .list_reports(&call("telemetry", "list_reports"), false)
            .await;
        // A server keeping no reports, or one older than schema 35, is a
        // normal state: an empty list, not an alert. `unavailable` also
        // covers a store that failed to read, so it leaves a warning.
        let older = listed
            .as_ref()
            .err()
            .is_some_and(ClientError::is_unimplemented);
        let unavailable = matches!(
            &listed,
            Err(ClientError::Api {
                kind: "unavailable",
                ..
            })
        );
        match settle(ctx.machine, listed) {
            Ok(rows) => reports.set(rows),
            Err(e) if older || unavailable => {
                if unavailable {
                    platform::warn(&format!("pharos: report list unavailable: {e}"));
                }
                reports.set(Vec::new());
            }
            Err(e) => notify(
                notice,
                format!("Could not load your problem reports: {e}"),
                true,
            ),
        }
    });
    rsx! {
        privacy::PrivacyView {
            reports: reports.read().clone(),
            on_report: move |()| {
                report::note("settings: report a problem");
                report::opened_from(report::From::Privacy);
                report_open.0.set(true);
            },
            on_delete_report: move |id: String| {
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                spawn(async move {
                    let deleted = api.delete_report(&call("telemetry", "delete_report"), &id).await;
                    if let Err(e) = settle(ctx.machine, deleted) {
                        notify(notice, format!("Could not delete report {id}: {e}"), true);
                    }
                    reload.with_mut(|n| *n = n.wrapping_add(1));
                });
            },
            notice: notice.read().clone(),
            diagnostics: diagnostics(),
            diagnostics_key: diagnostics_gen(),
            on_diagnostics: move |on: bool| {
                let api = ctx.api.peek().clone();
                let server_before = *diagnostics.peek();
                spawn(async move {
                    let saved = match api {
                        Some(api) => platform::set_opted_in(&api, on).await.map(|()| on),
                        None => Err("not signed in".to_owned()),
                    };
                    if let Err(e) = &saved {
                        notify(
                            notice,
                            format!("Could not save the diagnostics choice: {e}"),
                            true,
                        );
                        diagnostics_gen.with_mut(|g| *g = g.wrapping_add(1));
                    }
                    diagnostics.set(diagnostics::shown_after_save(saved, server_before));
                });
            },
        }
    }
}

/// What's new (spec 027), shared by the top bar's badge and the dialog.
#[derive(Clone, Copy)]
struct WhatsNewState {
    /// `None` until read for this sign-in; then the newest id seen, if any.
    seen: Signal<Option<Option<u32>>>,
    open: Signal<bool>,
    /// Closed with Done on this page: the badge goes.
    done: Signal<bool>,
    /// Turned off on this device.
    off: bool,
}

fn use_whats_new_state() -> WhatsNewState {
    let seen = use_signal(|| None);
    let open = use_signal(|| false);
    let done = use_signal(|| false);
    let off = use_hook(|| {
        platform::stored_theme(whats_new::DEVICE_KEY)
            .ok()
            .flatten()
            .is_some_and(|v| v.trim() == whats_new::OFF)
    });
    WhatsNewState {
        seen,
        open,
        done,
        off,
    }
}

/// The top bar's what's-new button: shown while something is unseen and
/// the dialog did not splash, or was put off with Remind me later.
#[component]
fn WhatsNewButton() -> Element {
    let mut state = use_context::<WhatsNewState>();
    let seen = *state.seen.read();
    if !whats_new::badge(seen, state.off, *state.done.read()) {
        return rsx! {};
    }
    let unseen = Unseen::since(seen.flatten());
    rsx! {
        WhatsNewBadge {
            flow: unseen.flow,
            count: unseen.count(),
            on_open: move |()| {
                platform::info("pharos: whats_new opened from=badge");
                state.open.set(true);
            },
        }
    }
}

/// The what's-new dialog (spec 027): reads the newest entry this viewer has
/// been shown once per sign-in. Right after the page loads or the viewer
/// signs in it opens by itself, unless something plays or the watch page is
/// open; then, and after Remind me later, the badge opens it (V495).
#[component]
fn WhatsNew(route: Route) -> Element {
    let ctx = use_context::<Ctx>();
    let StageCtx(stage) = use_context::<StageCtx>();
    let state = use_context::<WhatsNewState>();
    let WhatsNewState {
        mut seen,
        mut open,
        mut done,
        off,
    } = state;
    let mut asked = use_signal(|| false);
    let mut splash_decided = use_signal(|| false);
    let mut page = use_signal(|| 0_usize);
    let mut replay = use_signal(|| 0_u32);
    // Why the last pick could not be kept on this device (FR-213).
    let mut not_kept = use_signal(|| None::<String>);
    let mut library_transition = use_signal(stored_library_transition);
    let mut subtitle_size = use_signal(stored_subtitle_size);
    let mut overlay_effect = use_signal(stored_overlay_effect);
    let themes = use_context::<Themes>();
    // Mounted afresh for each sign-in: the last user's state goes.
    use_hook(move || {
        seen.set(None);
        open.set(false);
        done.set(false);
    });
    use_effect(move || {
        let Some(api) = ctx.api.read().clone() else {
            return;
        };
        if off || *asked.peek() {
            return;
        }
        asked.set(true);
        spawn(async move {
            match api
                .pref(&call("whats_new", "seen_read"), whats_new::SEEN_PREF)
                .await
            {
                Ok(stored) => seen.set(Some(whats_new::parse_seen(stored.as_deref()))),
                Err(e) => {
                    // Unknown is not "never seen": a failed read shows nothing
                    // rather than the whole list on every flaky connect.
                    platform::warn(&format!("pharos: whats_new seen read failed error={e}"));
                    seen.set(Some(Some(whats_new::current())));
                }
            }
        });
    });
    let watch_route = matches!(route, Route::Watch(_));
    use_effect(move || {
        let loaded = *seen.read();
        if *splash_decided.peek() || (loaded.is_none() && !off) {
            return;
        }
        splash_decided.set(true);
        let verdict = whats_new::gate(GateInputs {
            seen: loaded,
            off,
            playing: stage.peek().item.is_some(),
            watch_route,
        });
        let seen_label = loaded
            .flatten()
            .map_or("none".to_owned(), |s| s.to_string());
        let flow = Unseen::since(loaded.flatten()).flow;
        platform::info(&format!(
            "pharos: whats_new splash={} flow={} seen={seen_label} current={}",
            verdict.label(),
            flow.label(),
            whats_new::current()
        ));
        if verdict == Gate::Open {
            open.set(true);
        }
    });
    let shown = *open.read() && !off;
    use_effect(use_reactive!(|(shown,)| {
        if shown {
            page.set(0);
            not_kept.set(None);
            platform::focus_by_id(whats_new::FIRST_BUTTON_ID);
        }
    }));
    if !shown {
        return rsx! {};
    }
    let unseen = Unseen::since(seen.read().flatten());
    let applied = themes.applied.read().clone();
    let mut cards = theme_cards(&themes.catalogue.read());
    for card in cards.iter_mut() {
        card.active = card.name == applied;
    }
    let choices = whats_new::Choices {
        themes: cards,
        theme_auto: *themes.active.read() == device::AUTO,
        subtitle_size: subtitle_size(),
        library_transition: library_transition(),
        overlay_effect: overlay_effect(),
    };
    rsx! {
        WhatsNewView {
            unseen,
            choices,
            page: page(),
            replay: replay(),
            not_kept: not_kept(),
            on_page: move |to: usize| {
                // A failure belongs to the setting that made it, not the next.
                not_kept.set(None);
                page.set(to);
                platform::focus_by_id(whats_new::FIRST_BUTTON_ID);
            },
            on_pick: move |pick: Pick| {
                match pick {
                    Pick::Theme(name) => {
                        platform::info(&format!("pharos: theme set={name} from=whats_new"));
                        not_kept.set(themes.choose_kept(name).err());
                    }
                    Pick::ThemeAuto => {
                        platform::info("pharos: theme set=auto from=whats_new");
                        not_kept.set(themes.choose_kept(device::AUTO.to_owned()).err());
                    }
                    Pick::SubtitleSize(size) => {
                        if let Err(e) = store_subtitle_size(size) {
                            platform::warn(&format!(
                                "pharos: whats_new subtitle_size not kept error={e}"
                            ));
                            not_kept.set(Some(e.to_string()));
                        } else {
                            not_kept.set(None);
                        }
                        platform::apply_subtitle_size(size);
                        subtitle_size.set(size);
                        platform::info(&format!(
                            "pharos: subtitle_size set={} from=whats_new",
                            size.as_str()
                        ));
                    }
                    Pick::LibraryTransition(fx) => {
                        if let Err(e) = store_library_transition(fx) {
                            platform::warn(&format!(
                                "pharos: whats_new library_transition not kept error={e}"
                            ));
                            not_kept.set(Some(e.to_string()));
                        } else {
                            not_kept.set(None);
                        }
                        platform::apply_library_transition(fx);
                        library_transition.set(fx);
                        platform::info(&format!(
                            "pharos: library_transition set={} from=whats_new",
                            fx.as_str()
                        ));
                    }
                    Pick::OverlayEffect(fx) => {
                        if let Err(e) = store_overlay_effect(fx) {
                            platform::warn(&format!(
                                "pharos: whats_new overlay_effect not kept error={e}"
                            ));
                            not_kept.set(Some(e.to_string()));
                        } else {
                            not_kept.set(None);
                        }
                        platform::apply_overlay_effect(fx);
                        overlay_effect.set(fx);
                        platform::info(&format!(
                            "pharos: overlay_effect set={} from=whats_new",
                            fx.as_str()
                        ));
                    }
                }
                replay.with_mut(|r| *r = r.wrapping_add(1));
            },
            on_close: move |how: Close| {
                open.set(false);
                let current = whats_new::current();
                platform::info(&format!(
                    "pharos: whats_new closed how={} current={current}",
                    match how {
                        Close::Later => "later",
                        Close::Done => "done",
                    }
                ));
                if how == Close::Later {
                    return;
                }
                done.set(true);
                let Some(api) = ctx.api.peek().clone() else {
                    return;
                };
                spawn(async move {
                    let value = current.to_string();
                    let result = api
                        .set_pref(
                            &call("whats_new", "seen_write"),
                            whats_new::SEEN_PREF,
                            value.as_bytes(),
                        )
                        .await;
                    if let Err(e) = result {
                        platform::warn(&format!(
                            "pharos: whats_new seen write failed seen={current} error={e}"
                        ));
                    }
                });
            },
        }
    }
}

/// Sends the listener's flag on song `id`'s lyrics (051 FR-303), showing it
/// as sending, then sent or failed. A second flag of a song already flagged
/// is not sent: the server would keep only the first. What plays does not
/// change (FR-304). The server counts it as `pharos_lyrics_flag_total`; the
/// outcome is logged here too, success and failure alike.
fn flag_lyrics(
    ctx: Ctx,
    mut state: Signal<Option<(ItemRef, super::lyrics::FlagState)>>,
    id: ItemRef,
    reason: pharos_client::api::LyricsFlagReason,
) {
    use super::lyrics::{flag_label, FlagState};
    let label = flag_label(reason);
    let already = state.peek().as_ref().is_some_and(|(for_id, s)| {
        *for_id == id && matches!(s, FlagState::Sending | FlagState::Sent(_))
    });
    if already {
        platform::info(&format!(
            "pharos: lyrics flag item={id} reason={label} outcome=skipped already=true"
        ));
        return;
    }
    let Some(api) = ctx.api.peek().clone() else {
        state.set(Some((id, FlagState::Failed("not signed in".to_owned()))));
        platform::warn(&format!(
            "pharos: lyrics flag item={id} reason={label} outcome=failed error=not signed in"
        ));
        return;
    };
    report::note(&format!("lyrics: flag {label}"));
    state.set(Some((id, FlagState::Sending)));
    spawn(async move {
        let sent = api
            .flag_lyrics(&call("library", "flag_lyrics"), id, reason)
            .await;
        let next = match settle(ctx.machine, sent) {
            Ok(()) => {
                platform::info(&format!(
                    "pharos: lyrics flag item={id} reason={label} outcome=sent"
                ));
                FlagState::Sent(reason)
            }
            Err(e) => {
                platform::warn(&format!(
                    "pharos: lyrics flag item={id} reason={label} outcome=failed error={e}"
                ));
                FlagState::Failed(e)
            }
        };
        // The listener may have moved to another song meanwhile; the state
        // is keyed to this one, so it shows only here.
        state.set(Some((id, next)));
    });
}

/// Opens "Report a problem" from a playback failure panel, the failure
/// noted first so the report says what the viewer saw and quotes its trace
/// id (038 FR-403/404).
fn report_failure(failure: &PlayFailure) {
    report::note(&failure.crumb());
    if let Some(trace) = &failure.trace_id {
        report::trace(trace);
    }
    platform::info(&format!(
        "pharos: report opened from=failure_panel kind={}",
        failure.kind.label()
    ));
    report::opened_from(report::From::FailurePanel);
    if let Some(ReportOpen(mut open)) = try_consume_context::<ReportOpen>() {
        open.set(true);
    }
}

/// A path the app has no page for, with the two ways on (FR-210, A23).
#[component]
fn NotFoundView(path: String) -> Element {
    rsx! {
        section { class: "pharos-not-found",
            ErrorNote { message: format!("Nothing at {path}.") }
            nav { class: "pharos-not-found-links", aria_label: "Go to",
                super::views::Link { to: Route::Home, class: "pharos-button", "Home" }
                super::views::Link { to: Route::Find, class: "pharos-button pharos-button-secondary", "Search" }
            }
        }
    }
}

/// How long the shell waits before asking a failed call once more.
const SHELL_RETRY_MS: u32 = 1_000;

/// `ask`, and once more after [`SHELL_RETRY_MS`] if it fails (FR-210, A15):
/// one dropped reply should not leave the shell without its libraries,
/// trail or name. Each failure is logged with its cause.
async fn retry_once<T, E: std::fmt::Display, F: std::future::Future<Output = Result<T, E>>>(
    what: &str,
    mut ask: impl FnMut() -> F,
) -> Result<T, E> {
    let first = ask().await;
    let Err(e) = first else {
        return first;
    };
    platform::info(&format!("pharos: shell {what} failed, asking again: {e}"));
    platform::sleep_ms(SHELL_RETRY_MS).await;
    let again = ask().await;
    if let Err(e) = &again {
        platform::warn(&format!(
            "pharos: shell {what} unavailable after a retry: {e}"
        ));
    }
    again
}

/// Back one page, or home when there is none to go back to.
fn leave_player(nav: Nav) {
    if !platform::go_back() {
        nav.0.call(Route::Home);
    }
}

/// Renders a load's state: loading, its error, or `view` of its value.
fn loaded<T, E: std::fmt::Display>(
    state: Option<&Result<T, E>>,
    view: impl FnOnce(&T) -> Element,
) -> Element {
    match state {
        None => rsx! { Loading {} },
        Some(Err(message)) => rsx! { ErrorNote { message: message.to_string() } },
        Some(Ok(value)) => view(value),
    }
}

/// As [`settle`], for a screen load that offers "Try again": the failure
/// keeps its kind and trace id for the plain sentence and details (B823).
fn settle_load<T>(
    mut machine: Signal<Machine>,
    result: Result<T, ClientError>,
) -> Result<T, LoadError> {
    result.map_err(|e| {
        if e.needs_sign_in() {
            machine.write().apply(Event::NeedsSignIn);
        }
        LoadError::from_client(&e)
    })
}

/// As [`loaded`], with a failure that offers "Try again" through `retry`.
fn loaded_or_retry<T>(
    state: Option<&Result<T, LoadError>>,
    retry: EventHandler<()>,
    view: impl FnOnce(&T) -> Element,
) -> Element {
    match state {
        None => rsx! { Loading {} },
        Some(Err(error)) => rsx! { LoadFailure { error: error.clone(), on_retry: retry } },
        Some(Ok(value)) => view(value),
    }
}

#[component]
fn HomeScreen() -> Element {
    let ctx = use_context::<Ctx>();
    let library = try_use_context::<super::live::LibraryRev>();
    let mut home = use_resource(move || {
        let api = ctx.library();
        // Continue Watching and Next Up follow watched marks; the rails
        // follow the library.
        let _ = (ctx.marks)();
        let _ = library.map(|l| (l.0)());
        async move {
            let api = api?;
            Some(settle_load(
                ctx.machine,
                api.home(&call("home", "load")).await,
            ))
        }
    });
    // The last Home shown stands in while this one loads, and a return by
    // Back goes to where it was left (FR-206).
    let revisit = try_use_context::<super::revisit::Revisit>();
    use_effect(move || {
        if let (Some(Some(Ok(loaded))), Some(revisit)) = (&*home.read(), revisit) {
            let mut kept = revisit.home;
            kept.set(Some(loaded.clone()));
        }
    });
    let state = home.read();
    let fresh = state.as_ref().and_then(Option::as_ref);
    let stand_in = match fresh {
        None => revisit.and_then(|r| r.home.peek().clone()).map(Ok),
        Some(_) => None,
    };
    // Placed once content is up: a failure panel would spend the return.
    use_place_on_return(
        Route::Home,
        matches!(fresh.or(stand_in.as_ref()), Some(Ok(_))),
    );
    loaded_or_retry(
        fresh.or(stand_in.as_ref()),
        EventHandler::new(move |()| home.restart()),
        |home: &Home| rsx! { HomeView { home: home.clone() } },
    )
}

/// Once the page at `route` has content (`shown`), scrolls it to where the
/// viewer left it, if they came back to it by Back or Forward (FR-206).
fn use_place_on_return(route: Route, shown: bool) {
    let revisit = try_use_context::<super::revisit::Revisit>();
    // The page last placed: a title screen stays mounted from one title to
    // the next (B555), and each arrival is placed once.
    let mut placed = use_signal(|| None::<String>);
    let path = route.path();
    use_effect(use_reactive!(|(shown, path)| {
        if !shown || placed.peek().as_deref() == Some(path.as_str()) {
            return;
        }
        placed.set(Some(path.clone()));
        if let Some(y) = revisit.and_then(|r| r.place_for(&path)) {
            platform::info(&format!("pharos: revisit place path={path} y={y}"));
            platform::scroll_to_y(y);
        }
    }));
}

#[component]
fn BrowseScreen(id: ItemRef) -> Element {
    let ctx = use_context::<Ctx>();
    let library = try_use_context::<super::live::LibraryRev>();
    // The screen stays mounted when a tile or season tab opens another
    // parent, so the load follows `id` instead of running once.
    let mut listing = use_resource(use_reactive!(|(id,)| {
        let api = ctx.library();
        // Which library this load reads: the shown listing remounts when a
        // load from another source lands, not when the switch starts (the
        // old listing stays up meanwhile, and a grid mounted from it must
        // not outlive it).
        let source = super::offline_device::library_generation();
        let _ = (ctx.marks)();
        let _ = library.map(|l| (l.0)());
        async move {
            let api = api?;
            let asked = platform::now_ms();
            let result = browse::load(&api, &call("browse", "load"), id, |line| {
                platform::warn(&line)
            })
            .await;
            platform::info(&format!(
                "pharos: browse load ok={} ms={:.0}",
                result.is_ok(),
                platform::now_ms() - asked
            ));
            Some((id, source, api, settle_load(ctx.machine, result)))
        }
    }));
    let state = listing.read();
    // The last parent's listing shows until this one's loads, under its name.
    let name = state
        .as_ref()
        .and_then(Option::as_ref)
        .filter(|(asked, ..)| *asked == id)
        .and_then(|(.., r)| r.as_ref().ok())
        .map(|browse| browse.name(id));
    use_page_name(id, name);
    // The last parent's listing stays up while the next loads (so a tile
    // tap never blanks the page), dimmed and marked busy (B822).
    let busy = state
        .as_ref()
        .and_then(Option::as_ref)
        .is_some_and(|(asked, ..)| *asked != id);
    // Keyed by what it shows (`Browse::mount_key`), so another parent's
    // listing mounts afresh once it lands, while a reload of this one or a
    // season tab keeps its place and the last one stays mounted under the
    // busy cue (B1324).
    let shown = state
        .as_ref()
        .and_then(Option::as_ref)
        .map(|(asked, generation, library, _)| {
            (
                *asked,
                browse::ShownLibrary {
                    generation: *generation,
                    library: library.clone(),
                },
            )
        });
    rsx! {
        Busy { busy,
            {loaded_or_retry(
                state.as_ref().and_then(Option::as_ref).map(|(.., result)| result),
                EventHandler::new(move |()| listing.restart()),
                |browse: &browse::Browse| {
                    let Some((asked, from)) = shown.as_ref() else {
                        return rsx! { SeenBrowse { browse: browse.clone() } };
                    };
                    remount_on(
                        &format!("{} {}", from.generation, browse.mount_key(*asked)),
                        rsx! {
                            browse::ReadFrom { shown: from.clone(),
                                SeenBrowse { browse: browse.clone() }
                            }
                        },
                    )
                },
            )}
        }
    }
}

/// What the members of the group we are in have seen of `ids`, fetched
/// through the group session. It is fetched again when the group's roster
/// changes (a member joined or left) and when `ids` do (another item). Empty
/// outside a group, and when the answer fails: the screens simply show no
/// marks.
const SEEN_REFRESH_MS: u32 = 30_000;

fn use_group_seen(ids: Vec<ItemRef>) -> Vec<MemberSeen> {
    let together = use_context::<Together>();
    let view = (together.view)();
    let roster: Vec<String> = view.members.iter().map(|m| m.id.clone()).collect();
    let (active, item_changes) = (view.active, view.item_changes);
    // Another member's progress moves without the roster changing: fetch
    // again when the group moves to another item, and every 30 s while the
    // group is active. Not on every update: buffering flips every 2 s.
    let mut tick = use_signal(|| 0u32);
    use_future(move || async move {
        loop {
            platform::sleep_ms(SEEN_REFRESH_MS).await;
            if *tick.peek() == u32::MAX {
                break;
            }
            tick += 1;
        }
    });
    let tick = tick();
    let shown = ids.clone();
    let found = use_resource(use_reactive!(|(
        ids,
        roster,
        active,
        item_changes,
        tick,
    )| {
        let session = together.current();
        async move {
            let _ = (roster, item_changes, tick);
            let (true, Some(session), false) = (active, session, ids.is_empty()) else {
                return (ids, Vec::new());
            };
            let seen = session.seen(ids.clone()).await.unwrap_or_else(|e| {
                platform::warn(&format!("pharos: group seen failed: {}", e.0));
                Vec::new()
            });
            (ids, seen)
        }
    }));
    // The last answer stands while a refresh for the same items runs, but
    // not for other items: a show page kept mounted across a season tab
    // (B1324) would mark the new season's episodes unseen until it lands.
    let seen = match &*found.read() {
        Some((asked, seen)) if *asked == shown => seen.clone(),
        _ => Vec::new(),
    };
    seen
}

/// A show page with the group's marks on it.
#[component]
fn SeenBrowse(browse: browse::Browse) -> Element {
    let ids = match &browse {
        browse::Browse::Show(show) => browse::seen_ids(show),
        _ => Vec::new(),
    };
    let seen = use_group_seen(ids);
    rsx! { browse::BrowseLayout { browse, seen } }
}

/// A film or episode page with the group's marks on it.
#[component]
fn SeenTitle(
    detail: Detail,
    on_watch_together: EventHandler<(ItemRef, u64)>,
    tracks: Option<Element>,
    version: String,
    on_version: EventHandler<String>,
) -> Element {
    let seen = use_group_seen(vec![detail.item.id]);
    let in_group = (use_context::<Together>().view)().active;
    let PlayFromStart(on_play_from_start) = use_context::<PlayFromStart>();
    let detail_for_keep = detail.clone();
    let version_for_keep = version.clone();
    let offline = use_context::<Ctx>().offline.read().is_some();
    rsx! {
        TitleView {
            detail,
            on_watch_together,
            on_play_from_start,
            seen,
            in_group,
            tracks,
            version,
            on_version,
            keep: keep_control(&detail_for_keep, &version_for_keep),
            offline,
        }
    }
}

/// What a title page keeps on the device: a video's Download control where a
/// video store is registered, else a readable book's Keep offline.
fn keep_control(detail: &Detail, version: &str) -> Option<Element> {
    let video = matches!(detail.item.kind, ItemKind::Movie | ItemKind::Episode);
    if video && super::kept_video_view::shown_video_store().is_some() {
        return Some(rsx! {
            super::kept_video_view::VideoKeep { detail: detail.clone(), version: version.to_owned() }
        });
    }
    book_keep_control(detail)
}

/// Keep offline for a readable book. The cache is the browser's, so the
/// other builds have none.
#[cfg(all(feature = "web", target_arch = "wasm32"))]
fn book_keep_control(detail: &Detail) -> Option<Element> {
    let format = detail.book.as_ref()?.format;
    Some(rsx! {
        super::kept_web::KeepButton {
            id: detail.item.id,
            title: super::views::display_name(&detail.item),
            format,
            place: detail
                .read_position
                .as_ref()
                .map(|p| (p.locator.clone(), p.fraction)),
        }
    })
}

#[cfg(not(all(feature = "web", target_arch = "wasm32")))]
fn book_keep_control(_detail: &Detail) -> Option<Element> {
    None
}

#[component]
fn TitleScreen(id: ItemRef) -> Element {
    let ctx = use_context::<Ctx>();
    let nav = use_context::<Nav>();
    let together = use_context::<Together>();
    // A failure shown here is not news to the next screen.
    use_drop({
        let mut error = together.error;
        move || error.set(None)
    });
    // The screen stays mounted when one title page opens another (a search
    // hit, a neighbour), so the load follows `id` instead of running once
    // (B555). The resource keeps its last value while a new id loads, so
    // each result carries the id it was asked for and a stale one shows as
    // loading, never as the previous title's controls.
    let mut detail = use_resource(use_reactive!(|(id,)| {
        let api = ctx.library();
        let _ = (ctx.marks)();
        async move {
            let api = api?;
            Some((
                id,
                settle_load(ctx.machine, api.detail(&call("title", "load"), id).await),
            ))
        }
    }));
    // The tracks playback would start on, for the pickers to show, asked
    // only once the title has a choice to offer (a book or a one-track song
    // has none). Without them the pickers start on each list's first entry
    // and still hand on only what the viewer changes.
    let start = use_resource(move || {
        let api = ctx.api.read().clone();
        let offered = detail
            .read()
            .as_ref()
            .and_then(Option::as_ref)
            .filter(|(asked, _)| *asked == id)
            .and_then(|(_, r)| r.as_ref().ok())
            .map(|d| {
                (
                    d.item.kind,
                    d.item.kind.playable()
                        && (d.audio_tracks.len() > 1 || !d.subtitle_tracks.is_empty()),
                )
            });
        async move {
            let api = api?;
            let (kind, true) = offered? else {
                return None;
            };
            let asked = api
                .start_tracks(
                    &call("title", "tracks"),
                    id,
                    &negotiation_capabilities(kind, 0),
                )
                .await;
            let tracks = asked.unwrap_or_else(|e| {
                platform::warn(&format!("pharos: start tracks unavailable: {e}"));
                StartTracks::default()
            });
            Some((id, tracks))
        }
    });
    // Picks made on an earlier visit are not this visit's.
    let mut pending = use_context::<PlayPicks>().0;
    use_effect(use_reactive!(|(id,)| {
        let _ = id;
        pending.set(None);
    }));
    // Start a group on this title where the viewer chose, then watch it as
    // its member.
    let group_error = together.error;
    let on_watch_together = move |(id, from_ms): (ItemRef, u64)| {
        let Some(api) = ctx.api.peek().clone() else {
            return;
        };
        let session = together.session(&api);
        let mut group_error = group_error;
        group_error.set(None);
        // In a group, the title's together buttons move that group here
        // (014 US10) rather than leave it for a new one; its item update
        // brings this member to the player.
        if session.play_for_group(id, from_ms) {
            return;
        }
        platform::info(&format!("pharos: group create item={id} from_ms={from_ms}"));
        spawn_forever(async move {
            match session.create(id, from_ms, GroupStart::Title).await {
                Ok(_) => nav.0.call(Route::Watch(id)),
                Err(e) => group_error.set(Some(e.0)),
            }
        });
    };
    let mut picked = use_signal(|| stored_version(id));
    // The title as last shown stands in while it reloads, and a return by
    // Back goes to where it was left (FR-206).
    let revisit = try_use_context::<super::revisit::Revisit>();
    use_effect(move || {
        if let (Some(Some((asked, Ok(loaded)))), Some(revisit)) = (&*detail.read(), revisit) {
            let mut kept = revisit.titles;
            kept.write().put(*asked, loaded.clone());
        }
    });
    let state = detail.read();
    let fresh = state
        .as_ref()
        .and_then(Option::as_ref)
        .filter(|(asked, _)| *asked == id)
        .map(|(_, result)| result);
    let stand_in = match fresh {
        None => revisit
            .and_then(|r| r.titles.peek().get(&id).cloned())
            .map(Ok),
        Some(_) => None,
    };
    let shown = fresh.or(stand_in.as_ref());
    use_place_on_return(Route::Title(id), matches!(shown, Some(Ok(_))));
    let name = shown
        .and_then(|r| r.as_ref().ok())
        .map(|d| super::views::page_name(&d.item));
    use_page_name(id, name);
    rsx! {
        if let Some(message) = group_error.read().clone() {
            ErrorNote { message }
        }
        {loaded_or_retry(
            shown,
            EventHandler::new(move |()| detail.restart()),
            |detail: &Detail| {
                let version = versions::chosen_version(&detail.versions, picked().as_deref()).to_owned();
                let tracks = start
                    .read()
                    .as_ref()
                    .copied()
                    .flatten()
                    .filter(|(asked, _)| *asked == id)
                    // The pickers list the primary's tracks; another
                    // version's indexes name other streams, so it starts on
                    // the user's language rules instead.
                    .filter(|_| version.is_empty())
                    .map(|(_, start)| {
                        // A choice made on another episode of the show
                        // applies here.
                        let series = show_tracks::show_of(detail);
                        let start = series.map_or(start, |s| {
                            let (audio, subtitle) = show_tracks::shown(
                                &show_tracks::load(s),
                                detail,
                                (start.audio, start.subtitle),
                            );
                            StartTracks { audio, subtitle }
                        });
                        rsx! {
                            TrackChoices {
                                key: "{id}",
                                id,
                                audio: detail.audio_tracks.clone(),
                                subtitles: detail.subtitle_tracks.clone(),
                                start,
                                series: series.map(str::to_owned),
                            }
                        }
                    });
                rsx! {
                    SeenTitle {
                        detail: detail.clone(),
                        on_watch_together: on_watch_together.clone(),
                        tracks,
                        version,
                        on_version: move |v: String| {
                            store_setting(&versions::version_key(id), &v);
                            // Picks name the last file's streams; another starts afresh.
                            pending.set(None);
                            picked.set(Some(v));
                        },
                    }
                }
            },
        )}
    }
}

/// Someone in a cast, and what they appear in. Follows `id` like
/// [`TitleScreen`], since one person's page can stay mounted as another opens.
#[component]
fn PersonScreen(id: ItemRef) -> Element {
    let ctx = use_context::<Ctx>();
    let mut page = use_resource(use_reactive!(|(id,)| {
        let api = ctx.api.read().clone();
        let _ = (ctx.marks)();
        async move {
            let api = api?;
            Some((
                id,
                settle_load(ctx.machine, api.person(&call("person", "load"), id).await),
            ))
        }
    }));
    let state = page.read();
    let shown = state
        .as_ref()
        .and_then(Option::as_ref)
        .filter(|(asked, _)| *asked == id)
        .map(|(_, result)| result);
    use_page_name(
        id,
        shown.and_then(|r| r.as_ref().ok()).map(|p| p.name.clone()),
    );
    rsx! {
        {loaded_or_retry(
            shown,
            EventHandler::new(move |()| page.restart()),
            |page: &PersonPage| rsx! { PersonView { page: page.clone() } },
        )}
    }
}

/// The viewer's favourites, one query per kind, sent together (B1083). A
/// mark anywhere reloads it.
#[component]
fn FavouritesScreen() -> Element {
    let ctx = use_context::<Ctx>();
    let mut page = use_resource(move || {
        let api = ctx.api.read().clone();
        let _ = (ctx.marks)();
        async move {
            let api = api?;
            let call = call("favourites", "load");
            let loads = favourites::KINDS.map(|(kind, _)| {
                let (api, call) = (&api, &call);
                async move {
                    api.favorites(call, kind, 0, favourites::PER_KIND)
                        .await
                        .map(|page| (kind, page))
                }
            });
            let loaded = async {
                let mut pages = futures_util::future::join_all(loads)
                    .await
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>()?;
                // A show or album marked a favourite fills the first page
                // of episodes or songs with its own, which fold into its
                // tile (B1084, B1085).
                let folds = favourites::Folds::of(&pages);
                for (kind, rail) in pages
                    .iter_mut()
                    .filter(|(kind, _)| favourites::folds(*kind))
                {
                    for _ in 0..favourites::MAX_EPISODE_TOP_UPS {
                        if !folds.wants_more(rail) {
                            break;
                        }
                        let start = rail.items.len() as u32;
                        let next = api
                            .favorites(&call, *kind, start, favourites::PER_KIND)
                            .await?;
                        if next.items.is_empty() {
                            break;
                        }
                        rail.items.extend(next.items);
                    }
                }
                Ok(pages)
            };
            Some(settle_load(ctx.machine, loaded.await).map(Favourites::new))
        }
    });
    let state = page.read();
    rsx! {
        {loaded_or_retry(
            state.as_ref().and_then(Option::as_ref),
            EventHandler::new(move |()| page.restart()),
            |favourites: &Favourites| rsx! { FavouritesView { favourites: favourites.clone() } },
        )}
    }
}

/// The version last picked for `title` on this device, if any.
fn stored_version(title: ItemRef) -> Option<String> {
    platform::stored_theme(&versions::version_key(title))
        .map_err(|e| platform::warn(&format!("pharos: version choice unreadable: {e}")))
        .ok()
        .flatten()
}

/// The downloaded copy of `id` to play instead of asking the server, with
/// the user it belongs to. Logs the verdict whenever a store is registered.
fn downloaded_copy(
    id: ItemRef,
    wanted: Option<&str>,
    signed_in: Option<String>,
) -> Option<(
    super::kept_video::KeptVideo,
    String,
    std::sync::Arc<dyn super::kept_video::VideoStore>,
)> {
    let store = super::ports::video_store()?;
    // Only the authorized offline owner selects a copy: an account result
    // still held from a replaced session (fenced) decides nothing.
    let Some(user) = offline_video::last_user() else {
        platform::info(&format!(
            "pharos: playback copy item={id} downloaded=false reason=no_authorized_user account={}",
            signed_in.is_some()
        ));
        return None;
    };
    let videos = store.videos(&user);
    let copy = offline_video::ready_copy(&videos, &id.to_string(), wanted);
    platform::info(&format!(
        "pharos: playback copy item={id} downloaded={} videos={} wanted_version={wanted:?}",
        copy.is_some(),
        videos.len()
    ));
    copy.map(|c| (c, user, store))
}

/// Whether a mounted downloaded copy, played for `owner`, must stop once a
/// session is replaced: its owner is not the authorized offline user any
/// more (`authorized`, [`offline_video::last_user`]).
fn offline_owner_lost(owner: &str, authorized: Option<&str>) -> bool {
    authorized != Some(owner)
}

/// A reconnect's verdict on a mounted downloaded copy played for `owner`:
/// true when the player must go ([`offline_owner_lost`]). The position it
/// carried (`last_ms`) is the old owner's then, and is dropped, so the
/// start decided again for whoever is authorized resumes from their own
/// saved position. A same-owner reconnect keeps it.
fn offline_reconnect_stops(
    id: ItemRef,
    owner: &str,
    authorized: Option<&str>,
    last_ms: &Cell<u64>,
    keep: impl FnOnce(u64),
) -> bool {
    if !offline_owner_lost(owner, authorized) {
        platform::info(&format!(
            "pharos: playback offline item={id} verdict=kept reason=same_owner_authorized"
        ));
        return false;
    }
    let carried = last_ms.replace(0);
    // The place belongs to the owner who reached it: it goes to their own
    // saved position, not to whoever is authorized now, and not nowhere.
    let kept = carried > 0;
    if kept {
        keep(carried);
    }
    platform::info(&format!(
        "pharos: playback offline item={id} verdict=stopped reason=owner_not_authorized authorized_user={} carried_ms={carried} carried={}",
        authorized.is_some(),
        if kept { "saved_for_departed_owner" } else { "none" }
    ));
    true
}

/// What the watch screen may show of a negotiation's `state`: a downloaded
/// copy only while the owner it was negotiated for is still the authorized
/// offline user; otherwise nothing, the pending state. A restarted
/// negotiation keeps its last value until the new one completes, so without
/// this A's player would stay mounted while B's start is pending. `seen`
/// keeps the last verdict, which is logged when it changes.
fn shown_playback<'a>(
    id: ItemRef,
    state: Option<&'a Result<PlayingRef, StartFailure>>,
    seen: &Cell<Option<bool>>,
) -> Option<&'a Result<PlayingRef, StartFailure>> {
    let Some(Ok(p)) = state else {
        return state;
    };
    let Some(save) = &p.0.offline else {
        return state;
    };
    let authorized = offline_video::last_user();
    let lost = offline_owner_lost(&save.user, authorized.as_deref());
    if seen.replace(Some(lost)) != Some(lost) {
        if lost {
            platform::info(&format!(
                "pharos: playback offline render item={id} verdict=hidden reason=owner_not_authorized authorized_user={}",
                authorized.is_some()
            ));
        } else {
            platform::info(&format!(
                "pharos: playback offline render item={id} verdict=shown reason=owner_authorized"
            ));
        }
    }
    state.filter(|_| !lost)
}

/// The watch screen's negotiation as it may be shown: [`shown_playback`]
/// over `playing`, for the caller to render the player from. It subscribes
/// to the resource's state as well as its value: a restart keeps the value,
/// so only the state re-renders the screen for the gate while it is held.
fn use_gated_playback(
    id: ItemRef,
    playing: Resource<Option<Result<PlayingRef, StartFailure>>>,
) -> Option<Result<PlayingRef, StartFailure>> {
    let seen = use_hook(|| Rc::new(Cell::new(None::<bool>)));
    let _ = playing.state().cloned();
    let state = playing.read();
    shown_playback(id, state.as_ref().and_then(Option::as_ref), &seen).cloned()
}

/// The start a watch link's `?t=` asks for (FR-107), when `applies` (the
/// first start of this page: no renegotiation, group start or start over)
/// and the page is this item's watch page. Records the hold that keeps the
/// saved place from being overwritten in `link_state`, and logs the start.
fn linked_start(
    id: ItemRef,
    applies: bool,
    runtime_ms: u64,
    saved_ms: u64,
    link_state: &RefCell<Option<Rc<super::watch_link::LinkHold>>>,
) -> Option<u64> {
    let at = (applies && Route::parse(&platform::current_path()) == Route::Watch(id))
        .then(|| super::watch_link::start_from_query(&platform::current_search(), runtime_ms))
        .flatten()?;
    let hold = super::watch_link::LinkHold::new(at, runtime_ms);
    platform::info(&format!(
        "pharos: playback link start item={id} t_ms={at} hold_until_ms={} saved_ms={saved_ms}",
        hold.until_ms
    ));
    link_state.replace(Some(Rc::new(hold)));
    Some(at)
}

/// Where a downloaded copy's player starts: carried on from `resume_ms`
/// (0: not yet played), asked to start over, or at a watch link's start.
struct OfflineStart {
    resume_ms: u64,
    from_start: bool,
    linked: Option<u64>,
    link_hold: Option<Rc<super::watch_link::LinkHold>>,
}

/// A playback of a downloaded copy: the stored master playlist as it was
/// negotiated, the stored position, and no call to the server. A watch
/// link's start (`linked`) wins over the stored position, and its hold
/// keeps that position until playback runs past the minimum.
fn offline_playing(
    copy: super::kept_video::KeptVideo,
    user: String,
    store: std::sync::Arc<dyn super::kept_video::VideoStore>,
    OfflineStart {
        resume_ms,
        from_start,
        linked,
        link_hold,
    }: OfflineStart,
    grant_gen: u32,
    session: String,
) -> Result<PlayingRef, StartFailure> {
    let fail = |reason: String| {
        platform::warn(&format!(
            "pharos: playback offline failed item={} url={} reason={reason}",
            copy.item, copy.master_url
        ));
        StartFailure::new(FailureKind::Unplayable, reason)
    };
    let Some(detail) = offline_video::offline_detail(&copy) else {
        return Err(fail(format!(
            "The download names no playable item ({:?}).",
            copy.item
        )));
    };
    // B1476: a browser's own HLS player may fetch around the service
    // worker (Chrome's reports `maybe` and could not parse the stored
    // stream), so where MSE exists the page's engine fetches it, through the
    // worker that holds the download.
    let native_hls = platform::plays_hls() && !platform::has_mse();
    let verdict = resolve_engine(
        true,
        native_hls,
        platform::has_mse(),
        platform::hls_engine_used,
    );
    let engine = verdict.engine;
    if engine == Engine::Unsupported {
        return Err(fail(
            "This download needs HLS, which this browser cannot play.".to_owned(),
        ));
    }
    if engine.reports_fragments() {
        platform::info(&verdict.line());
    }
    let start_ms = match (resume_ms, from_start, linked) {
        (0, true, _) => 0,
        (0, false, Some(at)) => at,
        (0, false, None) => offline_video::resume_ms(copy.position_ms, copy.runtime_ms),
        (here, _, _) => here,
    };
    platform::info(&format!(
        "pharos: playback offline item={} engine={engine:?} start_ms={start_ms} quality_bps={} url={}",
        copy.item, copy.quality_bps, copy.master_url
    ));
    platform::turn_open(&copy.item);
    let tracks = (&detail.audio_tracks[..], &detail.subtitle_tracks[..]);
    let track_map = track_follow::TrackMap::new(tracks, tracks);
    Ok(PlayingRef(Rc::new(Playing {
        title: copy.title.clone(),
        kind: detail.item.kind,
        image: None,
        url: copy.master_url.clone(),
        start_ms,
        from_start: start_ms == 0 && from_start,
        engine,
        session,
        // Try again keys a downloaded copy by its session.
        renegotiation: 0,
        grant: RefCell::new(None),
        grant_gen: Cell::new(grant_gen),
        session_suspect: Cell::new(false),
        link_hold,
        track_map,
        audio: copy.audio,
        subtitle: None,
        asked_audio: None,
        method: offline_video::OFFLINE_METHOD.to_owned(),
        asked_subtitle: TrackChoice::default(),
        version: copy.version.clone(),
        offline: Some(OfflineSave { store, user }),
        owner_gone: Cell::new(false),
        end_sent: Cell::new(false),
        detail,
    })))
}
/// What the player's media handler sends for one media event.
enum MediaSend {
    /// Nothing: no report due, kept on the device, held, or no grant.
    Nothing,
    /// The stop the media's end owes, as a finish.
    Finish { grant: NativeGrant, at: u64 },
    /// A progress report.
    Report {
        grant: NativeGrant,
        at: u64,
        paused: bool,
    },
}

/// The player's media handler past its page work: `event` goes to the
/// report clock at `now`, and what the clock owes goes where `p` sends it
/// from `at_ms`, the last place played. `Ended` stops the clock and
/// answers [`Outgoing::Stop`], sent through [`Playing::end_route`].
fn media_send(
    p: &Playing,
    clock: &RefCell<ReportClock>,
    now: f64,
    event: MediaEvent,
    at_ms: u64,
) -> MediaSend {
    let Some(send) = clock.borrow_mut().on(now, event) else {
        return MediaSend::Nothing;
    };
    let Outgoing::Report { paused } = send else {
        // `on(Ended)` stopped the clock: the stop it owes goes here.
        return match p.end_route(at_ms) {
            Some(grant) => MediaSend::Finish { grant, at: at_ms },
            None => MediaSend::Nothing,
        };
    };
    if p.save_offline(at_ms) || p.link_held(at_ms) {
        return MediaSend::Nothing;
    }
    match p.grant.borrow().clone() {
        Some(grant) => MediaSend::Report {
            grant,
            at: at_ms,
            paused,
        },
        None => MediaSend::Nothing,
    }
}

/// A negotiated playback, ready for the player.
struct Playing {
    title: String,
    kind: ItemKind,
    image: Option<String>,
    url: String,
    start_ms: u64,
    /// Asked to play from the start (start over, or Previous): the host
    /// restarts a song it is already on rather than leaving it.
    from_start: bool,
    engine: Engine,
    /// The server's play session; a new one remounts the player.
    session: String,
    /// The player's renegotiations before this one. A recovery the server
    /// answers with the same session is still a new stream, so it
    /// remounts the player too.
    renegotiation: u32,
    /// Reports and the stop go through this. It dies with the connection,
    /// so a reconnect swaps in a fresh one under the same player.
    /// `None` for a downloaded copy, which has no session on the server.
    grant: RefCell<Option<NativeGrant>>,
    /// Set once a reconnect has retired this copy's owner: its position was
    /// kept for them then, and the player's own stop (which carries the
    /// reset zero) must not save over it.
    owner_gone: Cell<bool>,
    /// The finish went out: the stop the media's end owes ([`Self::end_route`])
    /// or Up next's ([`Self::advance_route`]), whichever came first. The
    /// other then sends nothing, so one end counts one play.
    end_sent: Cell<bool>,
    /// Set for a downloaded copy: the position is kept on the device.
    offline: Option<OfflineSave>,
    /// The API generation `grant` was negotiated on.
    grant_gen: Cell<u32>,
    /// A renewal was not adopted, so `session` may have ended. A fragment
    /// that loads proves nothing: a released session still serves segments
    /// until its grace runs out. Cleared by a renewal that adopts the
    /// session, or spent by the failure it renegotiates.
    session_suspect: Cell<bool>,
    /// Opened by a link with a start time (FR-107): no progress goes to the
    /// server until playback has run past the minimum resume point, so the
    /// link does not overwrite the saved position.
    link_hold: Option<Rc<super::watch_link::LinkHold>>,
    detail: Detail,
    /// The version playing, so a renewed grant stays on that file (empty: the primary).
    version: String,
    /// Its streams against the primary's, which the group's picks name.
    track_map: track_follow::TrackMap,
    /// The tracks the server started this playback on.
    audio: Option<u32>,
    subtitle: Option<u32>,
    /// The audio stream this playback was asked for. The server may play
    /// another, so `audio` alone cannot tell a request was already made.
    asked_audio: Option<u32>,
    /// How the server plays it: "direct_play", "direct_stream" or "transcode".
    method: String,
    /// The subtitle this playback was asked for: `Default` left it to the
    /// server, `Off` asked for none.
    asked_subtitle: TrackChoice,
}

/// Where a downloaded copy's position is kept.
struct OfflineSave {
    store: std::sync::Arc<dyn super::kept_video::VideoStore>,
    user: String,
}

impl Playing {
    /// Whether progress at `at_ms` is held back because the player opened on
    /// a watch link's start time and has not yet run past the minimum resume
    /// point (FR-107). Logs the release once; a finish is never held.
    fn link_held(&self, at_ms: u64) -> bool {
        use super::watch_link::HoldState;
        let Some(hold) = self.link_hold.as_ref() else {
            return false;
        };
        match hold.check(at_ms) {
            HoldState::Holding => true,
            HoldState::Released => {
                platform::info(&format!(
                    "pharos: playback link released item={} at_ms={at_ms} t_ms={} hold_until_ms={}",
                    self.detail.item.id, hold.start_ms, hold.until_ms
                ));
                false
            }
            HoldState::Open => false,
        }
    }

    /// Where a stop at `at_ms` goes: kept on the device for a downloaded
    /// copy, nowhere while a link's hold holds, else the grant to send it
    /// with (`None`: no grant).
    fn stop_route(&self, at_ms: u64) -> Option<NativeGrant> {
        if self.stop_offline(at_ms) || self.link_held(at_ms) {
            return None;
        }
        self.grant.borrow().clone()
    }

    /// Where the stop the media's `Ended` owes goes, once per playback (the
    /// report clock has already stopped): a downloaded copy records the
    /// finish on the device (place reset, a finished record queued), a
    /// streamed one sends a stop with the grant. `None` when nothing is
    /// sent: a copy, no grant, or the finish already went.
    fn end_route(&self, at_ms: u64) -> Option<NativeGrant> {
        if self.end_sent.replace(true) || self.finish_offline() {
            return None;
        }
        self.link_finished(at_ms);
        self.grant.borrow().clone()
    }

    /// Up next's finish when it moves on: as [`Self::end_route`], so an
    /// end that already sent its stop sends none again.
    fn advance_route(&self) -> Option<NativeGrant> {
        if self.end_sent.replace(true) || self.finish_offline() {
            return None;
        }
        self.grant.borrow().clone()
    }

    /// The media played to its end: a link's hold lets the stop that
    /// follows through (a finish is never held, FR-107). Logs the release.
    fn link_finished(&self, at_ms: u64) {
        if let Some(hold) = self.link_hold.as_ref() {
            if hold.finish() {
                platform::info(&format!(
                    "pharos: playback link released item={} at_ms={at_ms} t_ms={} hold_until_ms={} reason=ended",
                    self.detail.item.id, hold.start_ms, hold.until_ms
                ));
            }
        }
    }

    /// Keep `at_ms` on the device when this is a downloaded copy; false when
    /// the server's grant reports it instead.
    fn save_offline(&self, at_ms: u64) -> bool {
        self.save_offline_as(at_ms, false, false)
    }

    /// [`Self::save_offline`] for a stop: also sent at once when the server
    /// is there (spec 051 FR-102).
    fn stop_offline(&self, at_ms: u64) -> bool {
        self.save_offline_as(at_ms, false, true)
    }

    /// [`Self::save_offline`] for the end: the device keeps the copy's
    /// place at the start, and the server is told it was watched.
    fn finish_offline(&self) -> bool {
        self.save_offline_as(0, true, true)
    }

    fn save_offline_as(&self, at_ms: u64, finished: bool, settled: bool) -> bool {
        let Some(save) = &self.offline else {
            return false;
        };
        if self.owner_gone.get() {
            platform::info(&format!(
                "pharos: playback offline item={} verdict=save_skipped reason=owner_gone at_ms={at_ms}",
                self.detail.item.id
            ));
            return true;
        }
        // Opened by a watch link: the saved place stands until playback has
        // run past the minimum, as a streamed copy's reports wait (FR-107).
        if !finished && self.link_held(at_ms) {
            return true;
        }
        let item = self.detail.item.id.to_string();
        save.store.save_position(&save.user, &item, at_ms);
        super::offline_progress::record(&save.user, &item, at_ms, finished, settled);
        true
    }

    /// Keeps the place the departed owner reached. Written past the
    /// `owner_gone` guard, which it then closes for the player's own stop.
    fn save_for_departed_owner(&self, at_ms: u64) {
        let Some(save) = &self.offline else {
            return;
        };
        let item = self.detail.item.id.to_string();
        save.store.save_position(&save.user, &item, at_ms);
        // Sent when they are signed in again, never as the new owner.
        super::offline_progress::record(&save.user, &item, at_ms, false, true);
    }

    /// Whether the player takes no more media events or lifecycle changes:
    /// it is handing over (`retiring`), or a reconnect retired its owner
    /// ([`Self::retire_if_owner_lost`]), after which a `timeupdate` must not
    /// set the carried position again.
    fn is_retired(&self, retiring: bool) -> bool {
        retiring || self.owner_gone.get()
    }

    /// After a reconnect: when this downloaded copy's owner is no longer
    /// the authorized one, keeps their place, retires the player from
    /// saving anything more (its own stop carries the reset zero) and says
    /// so.
    fn retire_if_owner_lost(
        &self,
        id: ItemRef,
        authorized: Option<&str>,
        last_ms: &Cell<u64>,
    ) -> bool {
        let Some(save) = &self.offline else {
            return false;
        };
        let stops = offline_reconnect_stops(id, &save.user, authorized, last_ms, |ms| {
            // Opened by a watch link and not yet past the hold: the place
            // the departed owner had saved stands, as the player's own
            // saves would have left it (FR-107).
            if self.link_held(ms) {
                platform::info(&format!(
                    "pharos: playback offline item={id} verdict=save_skipped reason=link_held at_ms={ms}"
                ));
            } else {
                self.save_for_departed_owner(ms);
            }
        });
        if stops {
            self.owner_gone.set(true);
        }
        stops
    }

    /// Mounts the player afresh: a new session, or a renegotiation.
    fn mount_key(&self) -> String {
        player_key(&self.session, self.renegotiation)
    }

    /// The tracks this playback was negotiated with, for negotiating it again.
    fn asked(&self) -> TrackPicks {
        TrackPicks {
            audio: self
                .asked_audio
                .map_or(TrackChoice::Default, TrackChoice::Index),
            subtitle: self.asked_subtitle,
        }
    }

    /// Whether the stream has its subtitle drawn in by the server.
    fn burned(&self) -> bool {
        self.subtitle.is_some_and(|i| {
            self.detail
                .subtitle_tracks
                .iter()
                .any(|t| t.index == i && t.vtt_url.is_none() && t.images_url.is_none())
        })
    }
}

/// The player's mount key: its play session, and the renegotiations
/// before it.
fn player_key(session: &str, renegotiation: u32) -> String {
    format!("{session}#{renegotiation}")
}

/// The playback props, compared by identity: a new negotiation is a new
/// player.
#[derive(Clone)]
struct PlayingRef(Rc<Playing>);

impl PartialEq for PlayingRef {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[component]
fn WatchScreen(id: ItemRef, slot: Slot) -> Element {
    let ctx = use_context::<Ctx>();
    // With no server, a song cached on the phone plays on its own player
    // (spec 049): the device's library lists it, and no grant can be asked
    // for. Decided once, as the screen mounts per item.
    // An album Shuffle's order is the app queue's, which goes on after it.
    let song_queue = try_use_context::<QueueCtx>();
    let cached_song = use_hook(|| {
        let offline = ctx.offline.peek().is_some() || ctx.api.peek().is_none();
        offline
            .then(|| {
                let (shuffled, upcoming) = song_queue.map_or((false, Vec::new()), |q| {
                    let q = q.0.peek();
                    let upcoming = q.upcoming().iter().map(|e| e.id.to_string()).collect();
                    (q.shuffled(), upcoming)
                });
                super::offline_start::cached_song(&id.to_string(), shuffled, &upcoming)
            })
            .flatten()
    });
    if let Some((ids, at)) = cached_song {
        return rsx! {
            super::offline_start::OfflineSong { id: id.to_string(), ids, at }
        };
    }
    let replace = use_context::<Replace>();
    let together = use_context::<Together>();
    let group_view = together.view;
    let StageCtx(mut ctx_stage) = use_context::<StageCtx>();
    // The song a queue hands over to mounts its player (B1543).
    use_hook(|| super::song_gap::mounted(id, platform::now_ms()));
    // A song that follows one handing over fades in as that one fades out.
    // Taken by the first player mounted, so a renegotiated one starts as is.
    let fade_in = use_hook(|| {
        FadeIn(Rc::new(Cell::new(
            ctx_stage.peek().outgoing().map_or(0, |(h, _)| h.fade_ms),
        )))
    });
    // Where the player was, so a renegotiation after a reconnect or a track
    // change carries on from there rather than from the stored position.
    let last_ms = use_hook(|| Rc::new(Cell::new(0u64)));
    let was_paused = use_hook(|| Rc::new(Cell::new(false)));
    // A line over the picture while a renegotiation replaces the player; it
    // lives here because the player is remounted under it (B816).
    let notice = use_signal(|| None::<String>);
    let notice_gen = use_hook(|| Rc::new(Cell::new(0u32)));
    let notify: Rc<dyn Fn(String)> = {
        let notice_gen = Rc::clone(&notice_gen);
        Rc::new(move |line: String| {
            let mut notice = notice;
            let this = notice_gen.get().wrapping_add(1);
            notice_gen.set(this);
            notice.set(Some(line));
            let notice_gen = Rc::clone(&notice_gen);
            spawn(async move {
                platform::sleep_ms(NOTICE_MS).await;
                if notice_gen.get() == this {
                    notice.set(None);
                }
            });
        })
    };
    // The tracks asked for, first those the title page handed on; changing
    // them negotiates a new playback.
    let mut pending = use_context::<PlayPicks>().0;
    let mut picks = use_signal(|| preplay::picks_for(id, *pending.peek()));
    // A version picked in the player; until then the device's stored pick.
    let mut version_pick = use_signal(|| None::<String>);
    // Set by a version switch: `picks` then name the primary's streams, for
    // the next negotiation to map onto the new file.
    let picks_in_primary = use_hook(|| Rc::new(Cell::new(false)));
    // The version whose runtime gap was last told, so a renegotiation on the
    // same file does not tell it again.
    let gap_told = use_hook(|| Rc::new(RefCell::new(None::<String>)));
    use_effect(move || pending.set(None));
    // What the connection has shown about this video, kept across the
    // reloads its own decisions cause; the cap it asks for rides the next
    // negotiation.
    let watch = use_hook(|| {
        let ceiling = stored_bitrate(MAX_BITRATE_KEY, parse_max_bitrate);
        let rung = stored_bitrate(quality::AUTO_RUNG_KEY, |s| {
            quality::parse_rung(s, now_ms_u64())
        });
        let w = Watch::new(ceiling, rung, now_ms_u64());
        QualityWatch(Rc::new(RefCell::new(w)))
    });
    let mut auto_cap = use_signal(|| watch.0.borrow().cap());
    // The manual maximum as the Playback page keeps it, mirrored for the
    // player's quality control.
    let mut manual_cap = use_signal(|| stored_bitrate(MAX_BITRATE_KEY, parse_max_bitrate));
    let resume_from = Rc::clone(&last_ms);
    // The hold a watch link's start put on progress; it outlives a
    // renegotiation, which would otherwise report from the link's position.
    let link_state = use_hook(|| Rc::new(RefCell::new(None::<Rc<super::watch_link::LinkHold>>)));
    // The episodes either side follow the item, not the playback, so a track
    // change that renegotiates does not look them up again.
    let near = use_resource(move || {
        let api = ctx.api.read().clone();
        async move {
            let api = api?;
            let info = call("watch", "neighbours");
            let result = async {
                let episode = api.detail(&info, id).await?.item;
                // An episode's neighbours are in its series, a track's on its album.
                match episode.kind {
                    ItemKind::Episode => {
                        Ok((browse::neighbours(&api, &info, &episode).await?, None))
                    }
                    ItemKind::Audio => {
                        let (near, rest) =
                            browse::neighbours_and_rest(&api, &info, &episode).await?;
                        Ok((near, Some(rest)))
                    }
                    _ => Ok((Neighbours::default(), None)),
                }
            }
            .await;
            result
                .map_err(|e: ClientError| {
                    platform::warn(&format!("pharos: episode neighbours unavailable: {e}"))
                })
                .ok()
        }
    });
    // A queued video that starts leaves the video queue (V853), unless a
    // group brought it here; the screen mounts once per play.
    let video_queue = try_use_context::<VideoQueueCtx>();
    use_effect(move || {
        let Some(VideoQueueCtx(mut q, _)) = video_queue else {
            return;
        };
        // Past here this play takes nothing more from the video queue. A
        // song mounted ahead is not that play yet: its number may go to
        // another item if it is dropped (CR #1618).
        if let Slot::Current { play, .. } = slot {
            ctx_stage.write().video_queue_heard(play);
        }
        if group_view.peek().drives(id) {
            return;
        }
        if q.write().take(id) {
            platform::info(&format!(
                "pharos: video queue started item={id} upcoming={}",
                q.peek().upcoming().len()
            ));
        }
    });
    // A song that starts takes itself out of the queue, or seeds it with the
    // rest of its album (B435/V375); once per song, as the screen remounts
    // per item.
    let queue = try_use_context::<QueueCtx>();
    // The queue's start count when this screen mounted, kept for its life: a
    // player that remounts later still knows the queue has taken the song in.
    let mounted_at = use_hook(|| queue.map_or(0, |QueueCtx(q)| q.peek().starts()));
    let start_over = try_use_context::<StartOver>();
    // The item this screen was asked to start over, kept past the press so a
    // renegotiation before the player reports a position still starts at zero.
    let started_over = use_hook(|| Rc::new(Cell::new(None::<ItemRef>)));
    let mix_ctx = try_use_context::<MixCtx>();
    let mut seeded = use_signal(|| false);
    // Whether this is the song mounted ahead of the playing one's end, kept
    // as a signal so what waits for it to start runs as it does.
    let mut ahead = use_signal(|| slot.is_next());
    let is_ahead = slot.is_next();
    use_effect(use_reactive!(|(is_ahead,)| {
        if *ahead.peek() != is_ahead {
            ahead.set(is_ahead);
        }
    }));
    use_effect(move || {
        // A song mounted ahead joins the queue as it starts, not before:
        // the playing song's end still asks the queue what follows it.
        if ahead() {
            return;
        }
        let read = near.read();
        // Still loading.
        let Some(looked_up) = read.as_ref() else {
            return;
        };
        if *seeded.peek() {
            return;
        }
        seeded.set(true);
        let Some(QueueCtx(mut queue)) = queue else {
            return;
        };
        let rest = match looked_up {
            Some((_, Some(rest))) => Some(rest.as_slice()),
            // Not a song.
            Some((_, None)) => return,
            // The album could not be read; a song played from the queue
            // still leaves it.
            None if queue.peek().expects(id) => None,
            None => return,
        };
        // While a mix is on it decides what follows, not the song's album.
        let mixing = mix_ctx.is_some_and(|m| m.0.peek().is_some());
        let rest = mixes::album_rest(mixing, rest);
        queue.write().started(id, rest, seed());
        if let Some(play) = slot.play() {
            ctx_stage.write().queue_heard(play);
        }
        let q = queue.peek();
        platform::info(&format!(
            "pharos: queue started item={id} album_rest={} upcoming={} shuffled={}",
            rest.map_or_else(|| "unread".to_owned(), |r| r.len().to_string()),
            q.upcoming().len(),
            q.shuffled()
        ));
    });
    // A reconnect replaces the API but must not renegotiate: that would mount
    // a new player mid-song. Only gaining or losing the API does.
    let connected = use_memo(move || ctx.api.read().is_some());
    // Counts the APIs seen, so a grant can tell whether its socket is the
    // current one.
    let api_count = use_hook(|| Rc::new(Cell::new(0u32)));
    let api_gen = use_memo(move || {
        ctx.api.read();
        api_count.set(api_count.get().wrapping_add(1));
        api_count.get()
    });
    // The API generation the latest negotiation started on.
    let negotiated_gen = use_hook(|| Rc::new(Cell::new(0u32)));
    // Bumped each time a renewal answers, adopted, resumed or not, so a
    // failure the player showed before it answered is looked at again.
    let mut renewal_marks = use_signal(|| 0u32);
    let negotiated_at = Rc::clone(&negotiated_gen);
    let gap_notify = Rc::clone(&notify);
    let carry_flag = Rc::clone(&picks_in_primary);
    let account = try_use_context::<AccountMe>();
    let offline_key = use_hook(|| Rc::new(Cell::new((0u32, false))));
    let retry_key = Rc::clone(&offline_key);
    let renegotiations = use_hook(|| Rc::new(Cell::new(0u32)));
    let renegotiated = Rc::clone(&renegotiations);
    // Hooks keep the slot they first saw; a song becomes Outgoing later.
    let slot_now = use_hook(|| Rc::new(Cell::new(slot)));
    slot_now.set(slot);
    let play_slot = Rc::clone(&slot_now);
    // What the playback last settled on, which a song handing over keeps.
    let settled = use_hook(|| Rc::new(RefCell::new(None)));
    let kept_play = Rc::clone(&settled);
    let mut playing = use_resource(move || {
        connected();
        let api = ctx.api.peek().clone();
        let grant_gen = *api_gen.peek();
        // A song handing over never negotiates again: its grant would
        // supersede the playing item's session on the device (B1536).
        let keep = (!play_slot.get().negotiates_on_reconnect()).then(|| {
            platform::info(&format!(
                "pharos: playback negotiation skipped item={id} slot=outgoing api_gen={grant_gen}"
            ));
            kept_play.borrow().clone()
        });
        if keep.is_none() {
            negotiated_at.set(grant_gen);
        }
        let resume_from = Rc::clone(&resume_from);
        let link_state = Rc::clone(&link_state);
        let notify = Rc::clone(&gap_notify);
        let picks_in_primary = Rc::clone(&carry_flag);
        let gap_told = Rc::clone(&gap_told);
        let started_over = Rc::clone(&started_over);
        let asked = picks();
        let picked_here = version_pick();
        let auto = auto_cap();
        let renegotiation = renegotiated.get();
        // A song Previous went back to starts over (B464/V406), as does an
        // item Play from start was pressed on (B500). The press is spent only
        // by a negotiation that runs, so a load before sign-in keeps it; this
        // screen then remembers it until the player has a position.
        let previous = queue.is_some_and(|QueueCtx(q)| q.peek().plays_from_start(id));
        let pressed = api.is_some()
            && keep.is_none()
            && start_over.is_some_and(|StartOver(mut asked)| {
                let hit = *asked.peek() == Some(id);
                if hit {
                    asked.set(None);
                    started_over.set(Some(id));
                }
                hit
            });
        let pressed = pressed || started_over.get() == Some(id);
        let from_start = previous || pressed;
        let reason = if pressed { "start_over" } else { "previous" };
        let together = together.clone();
        // A downloaded copy plays whatever the connection is: a weak signal
        // never breaks it. `peek`: the account loading must not restart it.
        let wanted = picked_here.clone().or_else(|| stored_version(id));
        let signed_in = account.and_then(|a| a.peek_me()).map(|me| me.id);
        // With no connection the downloaded copy is all there is, so a
        // preferred version that is another file does not hide it.
        // The device's library shown (the session lost, though its API is
        // kept for the reconnect) counts as no connection too.
        let reachable = api.is_some() && ctx.offline.peek().is_none();
        let wanted = wanted.filter(|_| reachable);
        let downloaded = downloaded_copy(id, wanted.as_deref(), signed_in);
        let offline_key = Rc::clone(&offline_key);
        let (late_slot, late_kept) = (Rc::clone(&play_slot), Rc::clone(&kept_play));
        let handing_over = move || !late_slot.get().negotiates_on_reconnect();
        async move {
            if let Some(kept) = keep {
                return kept;
            }
            if let Some((copy, user, store)) = downloaded {
                let resume = resume_from.get();
                // A watch link's `?t=` applies to a downloaded copy too,
                // with the same hold on its saved place.
                let grouped = together.current().and_then(|s| s.start_for(id)).is_some();
                let linked = linked_start(
                    id,
                    resume == 0 && !grouped && !from_start,
                    copy.runtime_ms,
                    copy.position_ms,
                    &link_state,
                );
                let start = OfflineStart {
                    resume_ms: resume,
                    from_start,
                    linked,
                    link_hold: link_state.borrow().clone(),
                };
                // Stable across a reconnect's re-render, fresh after a
                // failure so Try again mounts a new player.
                let (n, failed) = offline_key.get();
                let n = if failed { n.wrapping_add(1) } else { n };
                let session = format!("{}-{n}", offline_video::OFFLINE_SESSION);
                let started = offline_playing(copy, user, store, start, grant_gen, session);
                offline_key.set((n, started.is_err()));
                return Some(started);
            }
            let api = api?;
            // A play outside the full view is the stage's (spec 020 FR-010).
            let info = call("watch", play_action(ctx_stage.peek().view));
            let result = async {
                // The primary first, to learn which versions the title has.
                let primary = api.detail(&info, id).await?;
                if matches!(primary.item.kind, ItemKind::Episode | ItemKind::Movie) {
                    platform::turn_open(&id.to_string());
                } else {
                    platform::turn_cancel(&id.to_string(), "not-video");
                }
                let stored = picked_here.or_else(|| stored_version(id));
                let version =
                    versions::chosen_version(&primary.versions, stored.as_deref()).to_owned();
                if primary.versions.len() > 1 {
                    platform::info(&format!(
                        "pharos: version chosen={version:?} stored={stored:?} of {}",
                        primary.versions.len()
                    ));
                }
                // The chosen file's tracks and fonts are its own, so its detail
                // is fetched once more; the primary's stands when it plays.
                let primary_tracks = (
                    primary.audio_tracks.clone(),
                    primary.subtitle_tracks.clone(),
                );
                let detail = if version.is_empty() {
                    primary
                } else {
                    api.detail_version(&info, id, &version).await?
                };
                let track_map = track_follow::TrackMap::new(
                    (&detail.audio_tracks, &detail.subtitle_tracks),
                    (&primary_tracks.0, &primary_tracks.1),
                );
                let asked = if picks_in_primary.replace(false) {
                    let own = track_map.choices_to_own(asked);
                    platform::info(&format!(
                        "pharos: version tracks carried item={id} version={version:?} primary={asked:?} own={own:?}"
                    ));
                    own
                } else {
                    asked
                };
                // Every start of an episode comes through here: from its
                // title page, the next-episode button, up next and the
                // episode turn alike.
                let asked = show_tracks::show_of(&detail).map_or(asked, |series| {
                    // The group names the primary's streams (ADR-0089).
                    let followed = together.current().and_then(|s| {
                        let audio = track_map.primary_indexes(activity::TrackKind::Audio);
                        let subtitles = track_map.primary_indexes(activity::TrackKind::Subtitles);
                        s.tracks_followed(&audio, &subtitles)
                            .map(|picks| track_map.picks_to_own(picks))
                    });
                    show_tracks::start_picks(
                        followed.as_ref(),
                        &show_tracks::load(series),
                        &detail,
                        asked,
                    )
                });
                // The song may have turned Outgoing while the details loaded.
                if handing_over() {
                    return Ok(None);
                }
                let caps = negotiation_capabilities(detail.item.kind, auto);
                let (decision, grant) = api.play(&info, id, &version, &caps, asked).await?;
                if handing_over() {
                    return Ok(None);
                }
                Ok::<_, ClientError>(Some((detail, version, decision, grant, asked, track_map)))
            }
            .await;
            let result = match result {
                Ok(Some(started)) => Ok(started),
                Err(e) if !handing_over() => Err(e),
                dropped => {
                    // A failure still signs out a revoked session.
                    let outcome = settle_start(ctx.machine, dropped).map_or_else(
                        |e| format!("failed reason={:?}", e.reason),
                        |_| "ok".to_owned(),
                    );
                    platform::info(&format!(
                        "pharos: playback negotiation dropped item={id} slot=outgoing api_gen={grant_gen} outcome={outcome}"
                    ));
                    return late_kept.borrow().clone();
                }
            };
            Some(
                settle_start(ctx.machine, result).and_then(|(detail, version, decision, grant, asked, track_map)| {
                    let verdict = resolve_engine(
                        decision.is_hls(),
                        platform::plays_hls(),
                        platform::has_mse(),
                        platform::hls_engine_used,
                    );
                    let engine = verdict.engine;
                    if engine.reports_fragments() {
                        platform::info(&verdict.line());
                        platform::report_event(verdict.report());
                    }
                    platform::info(&format!(
                        "pharos: playback method={} engine={engine:?} block={} downgrade={} audio={:?} subtitle={:?} url={}",
                        decision.method,
                        decision.direct_play_block,
                        decision.downgrade,
                        decision.audio,
                        decision.subtitle,
                        decision.stream_url
                    ));
                    if engine == Engine::Unsupported {
                        return Err(StartFailure::new(
                            FailureKind::Unplayable,
                            "This title needs HLS, which this browser cannot play.",
                        ));
                    }
                    // In a group playing this item, the player starts where
                    // the group is: this member's own resume point would land
                    // after the group's catch-up seek and carry it away (B664).
                    let group_start = together.current().and_then(|s| s.start_for(id));
                    if let Some(gap_ms) = versions::runtime_gap_ms(&detail.versions, &version) {
                        let ms = |id: &str| {
                            detail.versions.iter().find(|v| v.id == id).map_or(0, |v| v.duration_ms)
                        };
                        let primary = detail.versions.iter().find(|v| v.primary).map_or("", |v| v.id.as_str());
                        platform::info(&format!(
                            "pharos: version runtime_gap item={id} version={version:?} primary_ms={} version_ms={} gap_ms={gap_ms} grouped={}",
                            ms(primary),
                            ms(&version),
                            group_start.is_some()
                        ));
                        let told = gap_told.borrow().as_deref() == Some(version.as_str());
                        if group_start.is_some() && !told {
                            gap_told.replace(Some(version.clone()));
                            notify(versions::runtime_gap_notice(gap_ms));
                        }
                    }
                    // A watch link's `?t=` applies to the page it was opened
                    // on, once: never to a renegotiation (the position is
                    // known then) nor to an item other than the URL's.
                    let linked = linked_start(
                        id,
                        resume_from.get() == 0 && group_start.is_none() && !from_start,
                        detail.item.runtime_ms,
                        detail.item.position_ms,
                        &link_state,
                    );
                    let link_hold = link_state.borrow().clone();
                    let start_ms = match (resume_from.get(), group_start) {
                        (0, Some(at)) => {
                            platform::info(&format!(
                                "pharos: playback group_start item={id} position_ms={at} saved_ms={}",
                                detail.item.position_ms
                            ));
                            at
                        }
                        (0, None) if from_start => {
                            platform::info(&format!(
                                "pharos: playback from_start item={id} reason={reason} saved_ms={}",
                                detail.item.position_ms
                            ));
                            0
                        }
                        (0, None) if linked.is_some() => linked.unwrap_or_default(),
                        (0, None) => start_ms(detail.item.position_ms, detail.item.played),
                        (here, _) => here,
                    };
                    Ok(PlayingRef(Rc::new(Playing {
                        title: super::views::display_name(&detail.item),
                        kind: detail.item.kind,
                        image: detail.item.image.clone(),
                        url: decision.stream_url,
                        start_ms,
                        from_start: start_ms == 0 && from_start,
                        engine,
                        session: decision.play_session,
                        renegotiation,
                        grant: RefCell::new(Some(grant)),
                        offline: None,
                        grant_gen: Cell::new(grant_gen),
                        session_suspect: Cell::new(false),
                        link_hold,
                        detail,
                        version,
                        track_map,
                        audio: decision.audio,
                        subtitle: decision.subtitle,
                        asked_audio: match asked.audio {
                            TrackChoice::Index(i) => Some(i),
                            _ => None,
                        },
                        method: decision.method,
                        asked_subtitle: asked.subtitle,
                        owner_gone: Cell::new(false),
                        end_sent: Cell::new(false),
                    })))
                }),
            )
        }
    });
    use_effect(move || {
        if let Some(out) = playing.read().clone() {
            settled.replace(out);
        }
    });
    // What plays after this video: the video queue's first, unless a group
    // decides what plays (V853).
    let video_next = use_memo(move || {
        let video = matches!(
            playing.read().as_ref(),
            Some(Some(Ok(p))) if video_kind(p.0.kind)
        );
        let grouped = group_view.read().drives(id);
        video_queue
            .filter(|_| video && !grouped)
            .and_then(|VideoQueueCtx(q, _)| q.read().next_besides(id))
    });
    // The decision, whenever its inputs change (V853).
    use_effect(move || {
        let video = matches!(
            playing.read().as_ref(),
            Some(Some(Ok(p))) if video_kind(p.0.kind)
        );
        let episode = near
            .read()
            .as_ref()
            .and_then(|n| n.as_ref())
            .and_then(|(n, _)| n.next);
        if video {
            platform::info(&video_next_line(
                id,
                video_next(),
                episode,
                group_view.read().drives(id),
            ));
        }
    });
    // The next video's name and still, for the "Up next" card: the queued
    // video, else the next episode. A song's next track would cost a detail
    // call for nothing.
    let upcoming = use_resource(move || {
        let api = ctx.api.read().clone();
        let episode = matches!(
            playing.read().as_ref(),
            Some(Some(Ok(p))) if p.0.kind == ItemKind::Episode
        );
        let next = video_next().or_else(|| {
            near.read()
                .as_ref()
                .and_then(|n| n.as_ref())
                .and_then(|(n, _)| n.next)
                .filter(|_| episode)
        });
        async move {
            let (api, next) = (api?, next?);
            api.detail(&call("watch", "up next"), next)
                .await
                .map(|d| d.item)
                .map_err(|e| platform::warn(&format!("pharos: up next unavailable: {e}")))
                .ok()
        }
    });
    // When the grant is from an older API (a reconnect, even one during the
    // first negotiation), the stream keeps going and only the grant is
    // negotiated again. A renewal the server did not adopt has a new play
    // session: the stream's own may have ended with the grace, so its next
    // network failure renegotiates instead of failing (B1482). The renewal
    // names the stream's session so a server that lost its grant in a
    // rollout keeps it rather than listing a second one (B1490).
    let owner_last_ms = Rc::clone(&last_ms);
    let renew_slot = Rc::clone(&slot_now);
    use_effect(move || {
        let gen = api_gen();
        if !renew_slot.get().negotiates_on_reconnect() {
            platform::info(&format!(
                "pharos: playback grant renewal skipped item={id} slot=outgoing api_gen={gen}"
            ));
            return;
        }
        let current = playing.read().clone();
        let p = match current {
            Some(Some(Ok(p))) => p,
            // A first negotiation that failed, or is still waiting, on a
            // socket that has since been replaced starts again on the new
            // one, once per connection.
            None | Some(Some(Err(_))) => {
                if negotiated_gen.get() != gen {
                    playing.restart();
                }
                return;
            }
            Some(None) => return,
        };
        if p.0.grant_gen.replace(gen) == gen {
            return;
        }
        // A downloaded copy has no grant to renew, but the reconnect may
        // have replaced its owner's session: it plays on only while its
        // owner is still the authorized offline user (`session_replaced`
        // ran before the new API was set). Otherwise the player goes, and
        // the start is decided again for whoever is authorized now.
        if p.0.offline.is_some() {
            let authorized = offline_video::last_user();
            if p.0
                .retire_if_owner_lost(id, authorized.as_deref(), &owner_last_ms)
            {
                playing.restart();
            }
            return;
        }
        let Some(api) = ctx.api.peek().clone() else {
            return;
        };
        let asked = p.0.asked();
        let kind = p.0.kind;
        let attempt_slot = Rc::clone(&renew_slot);
        spawn(async move {
            // The song can become Outgoing while a retry waits (B1536).
            let still_playing = move || attempt_slot.get().negotiates_on_reconnect();
            let info = call("watch", "renew");
            let mut wait_ms = RENEW_FIRST_WAIT_MS;
            for attempt in 1..=RENEW_ATTEMPTS {
                // A newer reconnect has taken over.
                if *api_gen.peek() != gen || !still_playing() {
                    return;
                }
                match api
                    .renew(
                        &info,
                        id,
                        &p.0.version,
                        &negotiation_capabilities(kind, *auto_cap.peek()),
                        asked,
                        &p.0.session,
                    )
                    .await
                {
                    Ok((decision, grant)) if *api_gen.peek() == gen && still_playing() => {
                        *p.0.grant.borrow_mut() = Some(grant);
                        // The play session id is a stream credential (B256).
                        let adopted = decision.play_session == p.0.session;
                        p.0.session_suspect.set(!adopted);
                        // A failure shown while the renewal was out is retried
                        // on the renewed grant even when it kept the session:
                        // a rollout fails the stream, then resumes it (B1490).
                        renewal_marks += 1;
                        platform::info(&format!(
                            "pharos: playback grant renewed after reconnect method={} attempt={attempt} adopted={adopted}",
                            decision.method
                        ));
                        return;
                    }
                    Ok(_) => return,
                    Err(_) if *api_gen.peek() != gen || !still_playing() => return,
                    Err(e) if attempt == RENEW_ATTEMPTS => {
                        // No grant holds the stream's session now: it ends with the grace.
                        p.0.session_suspect.set(true);
                        renewal_marks += 1;
                        platform::warn(&format!(
                            "pharos: playback grant renewal failed, reports stop attempts={attempt}: {e}"
                        ));
                    }
                    Err(e) => {
                        platform::warn(&format!(
                            "pharos: playback grant renewal retry attempt={attempt}: {e}"
                        ));
                        platform::sleep_ms(wait_ms).await;
                        wait_ms *= 2;
                    }
                }
            }
        });
    });
    // Once this playback is settled (or has failed), the song handing over
    // to it can go: the screen shows this one from here on.
    use_effect(move || {
        if !playing.read().as_ref().is_some_and(Option::is_some) {
            return;
        }
        // A song mounted ahead is ready to start the moment the playing one
        // ends (ADR 0161). The hook keeps the slot it mounted as.
        if let Slot::Next { play } = slot {
            ctx_stage.write().next_negotiated(play);
            return;
        }
        let Slot::Current { play, .. } = slot else {
            return;
        };
        // Only a negotiation that worked: a failed one retried later would
        // put the wait on the wrong phase.
        if matches!(playing.peek().as_ref(), Some(Some(Ok(_)))) {
            super::song_gap::granted(id, platform::now_ms());
        }
        if ctx_stage.peek().outgoing().is_some() {
            ctx_stage.write().ready(play);
        }
    });
    // The turn onto this item (V790) follows its load, and stops for an
    // error, a small player or a page left.
    use_effect(move || match playing.read().as_ref() {
        Some(Some(Ok(p))) => {
            platform::turn_ready(&id.to_string(), p.0.image.as_deref(), &p.0.title);
        }
        Some(Some(Err(_))) => platform::turn_cancel(&id.to_string(), "playback-error"),
        _ => {}
    });
    use_effect(move || {
        if ctx_stage.read().view != View::Full {
            platform::turn_cancel(&id.to_string(), "not-full");
        }
    });
    use_drop(move || platform::turn_cancel(&id.to_string(), "left"));
    // The owner gate reads an identity no signal carries: a new API
    // re-renders it, as a restart does through the gate's own subscription.
    api_gen();
    let gated = use_gated_playback(id, playing);
    let shown = gated.as_ref();
    // The song handing over is not the page's.
    let name = shown
        .and_then(|r| r.as_ref().ok())
        .filter(|_| matches!(slot, Slot::Current { .. }))
        .map(|p| super::views::page_name(&p.0.detail.item));
    use_page_name(id, name);
    // The stage bar, and its Close, comes with a loaded player; a compact
    // window still loading or failed needs a way out of its own.
    let stranded = ctx_stage.read().view != View::Full && !matches!(shown, Some(Ok(_)));
    // A negotiation that failed in the full view has no player and no shell
    // to leave by, so it gets the failure panel (B806).
    let start_failure = match shown {
        Some(Err(reason)) if ctx_stage.read().view == View::Full => Some(reason.clone()),
        _ => None,
    };
    let nav = use_context::<Nav>();
    use_effect(move || {
        if let Some(Some(Err(reason))) = &*playing.read() {
            platform::warn(&format!(
                "pharos: playback failure shown item={id} kind=negotiate view={} failure={} trace={} reason={reason}",
                ctx_stage.peek().view.label(),
                reason.kind.label(),
                reason.trace_id.as_deref().unwrap_or("none"),
            ));
        }
    });
    // The full view's first load has no player chrome yet, so it carries its
    // own way out (038 FR-408, V1220).
    let first_load = ctx_stage.read().view == View::Full && shown.is_none();
    let body = match start_failure {
        None if first_load => rsx! {
            FirstLoad { on_back: move |()| leave_player(nav) }
        },
        Some(reason) => rsx! {
            PlaybackFailure {
                failure: PlayFailure::start(reason.clone()),
                on_retry: move |()| playing.restart(),
                on_back: move |()| leave_player(nav),
                on_report: move |()| report_failure(&PlayFailure::start(reason.clone())),
            }
        },
        None => loaded(shown, |p: &PlayingRef| {
            remount_on(
                &p.0.mount_key(),
                rsx! {
                    Player {
                        playing: p.clone(),
                        mounted_at,
                        last_ms: LastMs(Rc::clone(&last_ms)),
                        near: {
                            let mut n = near.read().as_ref().and_then(|n| n.as_ref()).map(|n| n.0).unwrap_or_default();
                            n.next = video_next().or(n.next);
                            n
                        },
                        upcoming: upcoming.read().clone().flatten(),
                        on_renegotiate: {
                            let offline_key = Rc::clone(&retry_key);
                            let renegotiations = Rc::clone(&renegotiations);
                            move |next| {
                                renegotiations.set(renegotiations.get().wrapping_add(1));
                                // Try again on a downloaded copy mounts a new
                                // player: the failed one keeps its error.
                                let offline = matches!(
                                    playing.peek().as_ref(),
                                    Some(Some(Ok(p))) if p.0.session.starts_with(offline_video::OFFLINE_SESSION)
                                );
                                picks.set(next);
                                if offline {
                                    let (n, _) = offline_key.get();
                                    offline_key.set((n, true));
                                    playing.restart();
                                }
                            }
                        },
                        on_version: {
                            let (last_ms, notify) = (Rc::clone(&last_ms), Rc::clone(&notify));
                            let picks_in_primary = Rc::clone(&picks_in_primary);
                            move |to: String| {
                                let (from, carried) = match playing.peek().as_ref() {
                                    Some(Some(Ok(p))) => {
                                        (p.0.version.clone(), p.0.track_map.choices_to_primary(p.0.asked()))
                                    }
                                    _ => {
                                        platform::warn(&format!(
                                            "pharos: version switch dropped item={id} to={to:?} reason=no playback"
                                        ));
                                        return;
                                    }
                                };
                                if to == from {
                                    return;
                                }
                                platform::info(&format!(
                                    "pharos: version switch item={id} from={from:?} to={to:?} at_ms={} grouped={}",
                                    last_ms.get(),
                                    group_view.peek().drives(id)
                                ));
                                store_setting(&versions::version_key(id), &to);
                                notify("Switching version…".to_owned());
                                // The last file's indexes name other streams in this one.
                                picks_in_primary.set(true);
                                picks.set(carried);
                                version_pick.set(Some(to));
                            }
                        },
                        on_notice: {
                            let notify = Rc::clone(&notify);
                            move |line: String| notify(line)
                        },
                        notice: notice(),
                        manual_cap: manual_cap(),
                        auto_cap: quality::auto_in_force(auto_cap(), hls_engine_adapts()),
                        renewal_marks,
                        on_quality_pick: {
                            let (watch, notify) = (watch.clone(), Rc::clone(&notify));
                            move |pick: Option<u64>| {
                                let now = now_ms_u64();
                                match pick {
                                    Some(bps) => {
                                        if bps == *manual_cap.peek() {
                                            return;
                                        }
                                        store_bitrate(MAX_BITRATE_KEY, bps);
                                        let kept = {
                                            let mut w = watch.0.borrow_mut();
                                            w.set_ceiling(bps, now);
                                            w.cap()
                                        };
                                        store_rung(kept);
                                        platform::info(&format!(
                                            "pharos: max_bitrate set={} from=player auto={}",
                                            max_bitrate_label(bps),
                                            max_bitrate_label(kept)
                                        ));
                                        notify(quality_choice_notice(bps));
                                        manual_cap.set(bps);
                                        auto_cap.set(kept);
                                    }
                                    None => {
                                        watch.0.borrow_mut().clear_cap(now);
                                        store_rung(0);
                                        platform::info("pharos: auto quality reset from=player");
                                        notify("Resetting Auto quality…".to_owned());
                                        auto_cap.set(0);
                                    }
                                }
                            }
                        },
                        was_paused: WasPaused(Rc::clone(&was_paused)),
                        // In place of this episode, as the next-episode button does.
                        on_advance: move |next| replace.0.call(Route::Watch(next)),
                        watch: watch.clone(),
                        on_quality: {
                            let notify = Rc::clone(&notify);
                            move |cap| {
                                let before = *auto_cap.peek();
                                if before != cap {
                                    notify(quality_notice(before, cap));
                                }
                                store_rung(cap);
                                auto_cap.set(cap);
                            }
                        },
                        slot,
                        fade_in: fade_in.clone(),
                    }
                },
            )
        }),
    };
    rsx! {
        {body}
        if stranded {
            StageClose { item: id }
        }
    }
}

/// Mounts `body` afresh whenever `key` changes, dropping its hooks. Dioxus
/// compares keys only between siblings of a list, so a lone keyed node keeps
/// its old hooks and the new props never reach them; a one-item list does.
pub(super) fn remount_on(key: &str, body: Element) -> Element {
    rsx! {
        for key in std::iter::once(key) {
            Fragment { key: "{key}", {body.clone()} }
        }
    }
}

/// Tries at renewing a playback grant after a reconnect, the first retry
/// after [`RENEW_FIRST_WAIT_MS`] and each later one twice as long (1, 2, 4 s):
/// enough to ride out a server that is still starting.
const RENEW_ATTEMPTS: u32 = 4;
const RENEW_FIRST_WAIT_MS: u32 = 1000;

/// How long the screen's first player fades in from silence, in ms, as the
/// song before fades out; taken (left 0) by the player that uses it.
#[derive(Clone)]
struct FadeIn(Rc<Cell<u64>>);

impl PartialEq for FadeIn {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// The connection history of the video on screen, shared with its player.
#[derive(Clone)]
struct QualityWatch(Rc<RefCell<Watch>>);

impl PartialEq for QualityWatch {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// The player's last known position, shared with its screen.
#[derive(Clone)]
struct LastMs(Rc<Cell<u64>>);

impl PartialEq for LastMs {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// Whether the viewer had paused the player, shared with its screen so a
/// renegotiation that remounts the player does not start a paused video
/// (B816).
#[derive(Clone)]
struct WasPaused(Rc<Cell<bool>>);

impl PartialEq for WasPaused {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// Whether a freshly mounted video starts by itself: not in a group, whose
/// play it waits for, and not when the viewer had paused the one it replaces.
fn autoplay_after(grouped: bool, was_paused: bool) -> bool {
    !grouped && !was_paused
}

/// How long a "Switching audio…" style notice stays up.
const NOTICE_MS: u32 = 4000;

/// The line shown while a quality pick renegotiates the playback.
fn quality_choice_notice(manual: u64) -> String {
    if manual == 0 {
        "Quality: Auto".to_owned()
    } else {
        format!("Quality: up to {} Mbps", manual / 1_000_000)
    }
}

/// The line shown while a track change renegotiates the playback.
fn track_notice(audio: bool) -> String {
    if audio {
        "Switching audio…"
    } else {
        "Switching subtitles…"
    }
    .to_owned()
}

/// A network or server failure on a stream whose session may have ended over a
/// reconnect negotiates a new one, where the viewer would otherwise be shown
/// the failure.
fn renegotiates_quietly(kind: FailureKind, session_suspect: bool) -> bool {
    // The Rust engine names an HTTP refusal (the ended session's 401) a
    // server failure; hls.js names it a network one.
    session_suspect && matches!(kind, FailureKind::Network | FailureKind::Server)
}

/// A failure already on screen when a renewal answers is one
/// [`renegotiates_quietly`] would cure on a suspect session; once the grant
/// is renewed it is retried whether or not the session was kept, since the
/// server the stream failed on is back (B1482, B1490).
fn renewal_retries_shown(shown: Option<&PlayFailure>) -> bool {
    shown.is_some_and(|f| renegotiates_quietly(f.kind, true))
}

/// The line shown while the quality step renegotiates from `from` to `to` bps.
/// A cap of 0 is no cap: the stream goes back to its source rate.
fn quality_notice(from: u64, to: u64) -> String {
    match (from, to) {
        (_, 0) => "Raising quality to the original".to_owned(),
        (0, to) => format!("Lowering quality to {} Mbps", to / 1_000_000),
        (from, to) => {
            let verb = if to < from { "Lowering" } else { "Raising" };
            format!("{verb} quality to {} Mbps", to / 1_000_000)
        }
    }
}

/// The `ui_action` of a play RPC made in `view`.
fn play_action(view: View) -> &'static str {
    match view {
        View::Full => "play",
        View::Floating => "stage_floating",
        View::Mini => "stage_mini",
    }
}

/// A Leave on its way to the server, awaitable by more than one caller.
type LeaveInFlight =
    futures_util::future::Shared<futures_util::future::LocalBoxFuture<'static, ()>>;

/// Whether the connection to the server is down and being reopened.
#[derive(Clone, Copy)]
pub struct ConnectionLost(pub Memo<bool>);

const CONNECTION_LOST: &str = "Connection lost. Reconnecting…";

/// How often, while online, what was kept since gets its notes (spec 049).
const NOTES_EVERY_MS: u32 = 5 * 60 * 1000;

/// The longest one notes pass may take: a few detail calls, each well
/// under a second on a working connection.
const NOTES_PASS_MS: u32 = 60 * 1000;

/// `fut`'s output, or `None` once `ms` pass first.
async fn within<F: std::future::Future>(fut: F, ms: u32) -> Option<F::Output> {
    let timer = platform::sleep_ms(ms);
    futures_util::pin_mut!(fut);
    futures_util::pin_mut!(timer);
    match futures_util::future::select(fut, timer).await {
        futures_util::future::Either::Left((out, _)) => Some(out),
        futures_util::future::Either::Right(_) => None,
    }
}

/// How long "Back online" stays up after the device's library gives way
/// to the server's (spec 049).
const BACK_ONLINE_MS: u32 = 4_000;

/// The line over the screens while they show what is on this device (spec
/// 049): it says so, and that the app keeps trying.
#[component]
fn OfflineNote(reconnecting: bool) -> Element {
    rsx! {
        p { class: "pharos-offline-note", role: "status",
            span { class: "pharos-offline-dot" }
            strong { "You're offline." }
            " Showing what's on this device."
            if reconnecting {
                span { class: "pharos-offline-note-more", "Reconnecting…" }
            }
        }
    }
}

/// How far past a note's deadline its redraw is timed, so the redraw finds it
/// expired even when the browser fires the timer a little early.
const TIMER_SLACK_MS: u64 = 50;

/// Whether `text` still shows, `for_ms` after it first did. Redraws once
/// when its time is up.
fn use_timed_note(text: Option<&str>, for_ms: u64) -> bool {
    let timer = use_hook(|| Rc::new(RefCell::new(activity::NoteTimer::default())));
    let expired = use_signal(|| 0u32);
    let _ = expired();
    let shown = timer.borrow_mut().show(text, now_ms_u64(), for_ms);
    if shown.arm {
        let mut expired = expired;
        spawn(async move {
            // Past the deadline: a timer can fire before the wall clock agrees.
            platform::sleep_ms(
                u32::try_from(for_ms.saturating_add(TIMER_SLACK_MS)).unwrap_or(u32::MAX),
            )
            .await;
            expired += 1;
        });
    }
    shown.visible
}

/// The pill naming who the group waits on, then "ready" for a moment.
fn use_wait_pill(waiting: &[String], in_group: bool) -> Option<activity::WaitPill> {
    let tracker = use_hook(|| Rc::new(RefCell::new(activity::WaitTracker::default())));
    let expired = use_signal(|| 0u32);
    let _ = expired();
    if !in_group {
        *tracker.borrow_mut() = activity::WaitTracker::default();
        return None;
    }
    let (pill, arm) = tracker.borrow_mut().pill(waiting, now_ms_u64());
    if arm {
        let mut expired = expired;
        spawn(async move {
            platform::sleep_ms(
                u32::try_from(activity::READY_MS.saturating_add(TIMER_SLACK_MS))
                    .unwrap_or(u32::MAX),
            )
            .await;
            expired += 1;
        });
    }
    pill
}

/// The wall clock in unix milliseconds, as the activity log stamps its lines.
fn now_ms_u64() -> u64 {
    u64::try_from(platform::unix_ms()).unwrap_or(0)
}

/// The songs the queue has lined up, for the host's engine.
fn upcoming_ids(queue: Signal<Queue>) -> Vec<ItemRef> {
    queue.peek().upcoming().iter().map(|e| e.id).collect()
}

/// The songs the host plays after `playing`. Until the queue has started a
/// song since `mounted_at`, its head may be `playing` itself; after that, a
/// copy of it is a repeat the listener queued. Reads `queue`, so an effect
/// using it follows the queue.
fn host_upcoming(queue: Signal<Queue>, playing: ItemRef, mounted_at: u64) -> Vec<ItemRef> {
    let q = queue.read();
    let ids: Vec<ItemRef> = q.upcoming().iter().map(|e| e.id).collect();
    if q.starts() > mounted_at {
        music_bridge::after(playing, &ids)
    } else {
        music_bridge::after_unstarted(playing, &ids)
    }
}

/// A shuffle seed: a play order needs no more randomness than the clock.
fn seed() -> u64 {
    platform::now_ms().to_bits()
}

fn choice(index: Option<u32>) -> TrackChoice {
    index.map_or(TrackChoice::Off, TrackChoice::Index)
}

/// The tracks a progress report names. A track the viewer asked for is
/// named as it plays, so the next play starts on it; a track left to the
/// server stays `Default`, so the server's language rules keep deciding. An
/// in-place subtitle switch is what plays now, so it wins over the ask.
fn reported_tracks(
    asked_audio: Option<u32>,
    audio: Option<u32>,
    asked_subtitle: TrackChoice,
    subtitle: Option<u32>,
    switched: Option<TrackChoice>,
) -> TrackPicks {
    let audio = match (asked_audio, audio) {
        (Some(_), Some(playing)) => TrackChoice::Index(playing),
        _ => TrackChoice::Default,
    };
    let asked = match (asked_subtitle, subtitle) {
        (TrackChoice::Off, _) => TrackChoice::Off,
        (TrackChoice::Index(_), Some(playing)) => TrackChoice::Index(playing),
        _ => TrackChoice::Default,
    };
    TrackPicks {
        audio,
        subtitle: switched.unwrap_or(asked),
    }
}

/// The link that joins group `id`: the invite route on this server.
fn invite_url(origin: &str, id: &str) -> String {
    format!("{origin}{}", Route::TogetherGroup(id.to_owned()).path())
}

/// How long after the group changes entry this player waits for events from
/// the old end before its Up next starts over without a seek (B1027).
const UP_NEXT_RESET_SETTLE_MS: f64 = 2_000.0;

/// Attaches the engine, draws the controls and reports progress: on play,
/// pause and seek, every 10 s while playing, and one stop when the video
/// ends, the player unmounts or the page is hidden. A track change the
/// `<video>` cannot make itself asks the screen for a new playback.
/// How often the player reads the buffered range between media events.
const BUFFER_POLL_MS: u32 = 1_000;
/// Whether it does: a browser or the TV's WebView has a range to read.
const BUFFER_POLLS: bool = cfg!(any(target_arch = "wasm32", target_os = "android"));

#[component]
fn Player(
    playing: PlayingRef,
    /// The queue's start count when the watch screen mounted.
    mounted_at: u64,
    last_ms: LastMs,
    near: Neighbours,
    upcoming: Option<Item>,
    on_renegotiate: EventHandler<TrackPicks>,
    /// The viewer picked another version in the player (spec 034 US3).
    on_version: EventHandler<String>,
    /// A line to show while the renegotiation replaces this player.
    on_notice: EventHandler<String>,
    /// The line the screen is showing over the picture, if any.
    notice: Option<String>,
    /// The viewer's manual maximum and the cap Auto settled on, in bps (0 is
    /// none), for the quality control.
    manual_cap: u64,
    auto_cap: u64,
    /// The viewer picked a maximum (`Some`, 0 is Auto) or reset Auto (`None`)
    /// in the player.
    on_quality_pick: EventHandler<Option<u64>>,
    was_paused: WasPaused,
    /// Plays the next episode once this one is finished: Up next, or the
    /// video ending.
    on_advance: EventHandler<ItemRef>,
    watch: QualityWatch,
    on_quality: EventHandler<u64>,
    /// Bumped each time a renewal of this playback's grant answers.
    renewal_marks: Signal<u32>,
    slot: Slot,
    fade_in: FadeIn,
) -> Element {
    let ctx = use_context::<Ctx>();
    let p = playing.0;
    // Handing over: the song is done with, so nothing it does is reported
    // or acted on any more.
    let retiring = use_hook(|| Rc::new(Cell::new(false)));
    // The automatic quality has decided; one decision per video, whichever
    // path (fragment or media event) reaches it first.
    let decided = use_hook(|| Rc::new(Cell::new(false)));
    // The crossfade into the next song has begun (or there is none to make).
    let crossfading = use_hook(|| Rc::new(Cell::new(false)));
    // Why this song does not hand over gaplessly, once told (ADR 0161).
    let gapless_told = use_hook(|| Rc::new(Cell::new(None::<super::gapless::Refusal>)));
    // This song has handed the stage to the next under a crossfade: it plays
    // out until the next is ready, but its end no longer moves the queue.
    let handed_off = use_hook(|| Rc::new(Cell::new(false)));
    // An audiobook's sleep timer pauses at this file's end: the queue holds.
    let book_stop = use_hook(super::audiobook::StopAtEnd::default);
    let fade_in_cancel = use_hook(|| Rc::new(Cell::new(false)));
    let resume: ResumeSlot = use_hook(ResumeSlot::default);
    let fade_in_ms = use_hook(|| fade_in.0.take());
    let clock = use_hook(|| Rc::new(RefCell::new(ReportClock::new())));
    let engine = use_hook(|| Rc::new(RefCell::new(None::<Box<dyn PlaybackEngine>>)));
    let nav = use_context::<Nav>();
    let replace = use_context::<Replace>();
    let together = use_context::<Together>();
    let group_view = together.view;
    let group = (together.view)();
    // Music plays in the host's engine where one is registered, unless a
    // group drives it: the group's play, pause and seek act on an element.
    let io = use_hook(|| {
        CopyValue::new(MediaIo::new(
            p.kind == ItemKind::Audio && !group.drives(p.detail.item.id),
            native_audio(),
        ))
    });
    let host = io.read().music().cloned();
    let watch_seen = use_group_seen(vec![p.detail.item.id]);
    // The session is read when used: a join can make it after this mounted.
    let session = {
        let together = together.clone();
        move || together.current()
    };
    // A group start from this player is on its way; a second click waits.
    let starting = use_hook(|| Rc::new(Cell::new(false)));
    // The group whose invite panel is open: it opens by itself once a group
    // started from here is up, and a group left or replaced closes it.
    let invite_for = use_signal(|| None::<String>);
    // What the last invite copy did, for the invite panel.
    let invite_note = use_signal(|| None::<String>);
    // The invite panel's guest half and the strip's Remove guest (FR-902).
    let invite_open = group.active && group.id.is_some() && *invite_for.read() == group.id;
    let (guests, on_guest) =
        super::guest_invite::use_guest_invites(together.clone(), &group, invite_open);
    let invite = group
        .id
        .as_ref()
        .filter(|_| group.active)
        .map(|id| invite_url(&platform::link_origin(), id));
    // Bumped when the toast's time is up, so the page draws without it.
    let toast_expired = use_signal(|| 0u32);
    let _ = toast_expired();
    let timed_toast = use_hook(|| Rc::new(Cell::new(None::<u64>)));
    use_effect(move || {
        let view = (together.view)();
        if let Some(at) = view.log.toast_to_time(timed_toast.get(), now_ms_u64()) {
            timed_toast.set(Some(at));
            let mut expired = toast_expired;
            spawn(async move {
                platform::sleep_ms(u32::try_from(activity::TOAST_MS).unwrap_or(u32::MAX)).await;
                expired += 1;
            });
        }
    });
    // A group that ended or could not be rejoined is news for a moment, then
    // out of the picture's way (FR-501).
    let group_status = group.ended.clone().or_else(|| together.note.read().clone());
    let status_shown = use_timed_note(group_status.as_deref(), activity::NOTE_MS);
    let wait_pill = use_wait_pill(&group.waiting, group.active);
    let connection_lost =
        try_use_context::<ConnectionLost>().is_some_and(|ConnectionLost(lost)| lost());
    // The group just left, while Leave can be undone (FR-505).
    let left_group = use_signal(|| None::<String>);
    // The leave in flight, which an Undo waits out so the old leave cannot
    // land after the new join and end it.
    let leaving = use_hook(|| Rc::new(RefCell::new(None::<LeaveInFlight>)));
    // A new membership ends the chance to undo the last leave.
    use_effect(move || {
        let mut left_group = left_group;
        if (together.view)().active && left_group.peek().is_some() {
            left_group.set(None);
        }
    });
    let undo_shown = use_timed_note(
        left_group.read().as_deref().filter(|_| !group.active),
        activity::UNDO_LEAVE_MS,
    );
    // Taken at mount: the video this one replaces was paused, or not.
    let start_paused = use_hook(|| was_paused.0.get());
    let mut sub_size = use_signal(stored_subtitle_size);
    let mut view_mode = use_signal(stored_view_mode);
    let vr = use_resource(platform::vr_supported);
    let mut failed = use_signal(|| None::<PlayFailure>);
    // A seek still waiting on its first frame, and a clock that ticks once a
    // second while one does, for the card that says so (B1196).
    let mut seek_wait = use_signal(|| None::<SeekWait>);
    let mut seek_tick = use_signal(|| 0u64);
    use_future(move || async move {
        loop {
            platform::sleep_ms(1_000).await;
            if seek_wait.peek().is_some() {
                seek_tick.set(now_ms_u64());
            }
        }
    });
    // Where the media broke, for the skip past it to remember (B1160).
    let broke_at = use_hook(|| Rc::new(Cell::new(0u64)));
    let saved_volume = use_hook(last_volume);
    let mut media = use_signal(|| MediaState::at_volume(saved_volume.map(|(v, m, _)| (v, m))));
    // The position changes every tick and the rest of the state seldom. The
    // player reads `media_rest` and hands `position` to the leaves that show
    // it, so a tick does not rebuild the player (B815).
    let mut position = use_signal(|| 0u64);
    let mut buffered = use_signal(|| 0u64);
    // The download runs on between media events, and a paused video has
    // none: read the buffered range once a second too, so the seek bar shows
    // it filling (B1386). Only the bar reads the signal, and only a change
    // sets it. The host's `sleep_ms` does not wait, so it never loops there.
    use_future(move || async move {
        if !BUFFER_POLLS || io.read().music().is_some() {
            return;
        }
        loop {
            platform::sleep_ms(BUFFER_POLL_MS).await;
            let to = io.read().buffered_to_ms(VIDEO_ID);
            if *buffered.peek() != to {
                buffered.set(to);
            }
        }
    });
    // The viewer's playback speed (T038-305), 1.0 being normal. It lasts
    // the session, so the next episode plays at the speed the viewer chose.
    let mut speed = use_signal(|| LAST_SPEED.with(Cell::get));
    // The viewer's subtitle delay in ms (T038-305). A new player starts
    // at none, as a delay fits one file.
    let mut subtitle_delay = use_signal(|| {
        platform::set_subtitle_delay(VIDEO_ID, 0);
        0i64
    });
    let media_rest = use_memo(move || split_position(media()).0);
    // What a wait under the spinner is for (038 FR-401): whether this video
    // has played yet, and, once a wait passes `wait::HINT_AFTER_MS`, the
    // server's word on whether it is queued for an encoder (FR-402).
    let started = use_signal(|| false);
    let mut queue_hint = use_signal(|| None::<pharos_client::api::QueueHint>);
    // Read when present: the stage can mount before the signed-in shell has
    // provided it.
    let account = try_use_context::<AccountMe>();
    let wait_logged = use_hook(|| Rc::new(RefCell::new(String::new())));
    // The first `canplay` has checked that autoplay started (038 FR-407),
    // and whether the browser refused it and waits for a tap.
    let autoplay_checked = use_hook(|| Rc::new(Cell::new(false)));
    let mut autoplay_refused = use_signal(|| false);
    // How "Up next" was last shown, for its decision line.
    let up_next_mode = use_hook(|| Rc::new(Cell::new(None::<&'static str>)));
    let crop_rows_kept = use_hook(|| Rc::new(Cell::new(None::<Option<&'static str>>)));
    // Its own loop: a queue hint the server is slow to answer must not keep
    // Tap to start hidden (038 FR-407).
    use_future(move || async move {
        loop {
            platform::sleep_ms(1_000).await;
            let refused = platform::autoplay_blocked() && media.peek().paused;
            if *autoplay_refused.peek() != refused {
                autoplay_refused.set(refused);
            }
        }
    });
    use_future({
        let p = Rc::clone(&p);
        move || {
            let p = Rc::clone(&p);
            async move {
                // When this wait began, when the server was last asked, and
                // whether it cannot answer (an older server) for this wait.
                let (mut since, mut asked_at, mut gave_up) = (None::<u64>, 0u64, false);
                loop {
                    platform::sleep_ms(1_000).await;
                    let now = now_ms_u64();
                    if !(media.peek().loading && failed.peek().is_none()) {
                        (since, gave_up) = (None, false);
                        if queue_hint.peek().is_some() {
                            queue_hint.set(None);
                        }
                        continue;
                    }
                    let began = *since.get_or_insert(now);
                    if gave_up
                        || now.saturating_sub(began) < super::wait::HINT_AFTER_MS
                        || now.saturating_sub(asked_at) < super::wait::HINT_EVERY_MS
                    {
                        continue;
                    }
                    asked_at = now;
                    let Some(grant) = p.grant.borrow().clone() else {
                        continue;
                    };
                    match grant.queue_hint(&call("watch", "queue hint")).await {
                        // Set only on a change: each set rebuilds the player.
                        Ok(hint) if media.peek().loading => {
                            if *queue_hint.peek() != Some(hint) {
                                queue_hint.set(Some(hint));
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            gave_up = true;
                            platform::warn(&format!(
                                "pharos: queue hint failed item={} waited_ms={} reason={e}",
                                p.detail.item.id,
                                now.saturating_sub(began)
                            ));
                        }
                    }
                }
            }
        }
    });
    let mut hover_ms = use_signal(|| None::<u64>);
    // The subtitle on screen: the server's pick, then the viewer's.
    let mut subtitle = use_signal(|| p.subtitle);
    // The subtitle the viewer switched to in place, which reports carry so
    // the next playback starts on it.
    let switched = use_hook(|| Rc::new(Cell::new(None::<TrackChoice>)));
    // The Appearance page is another route, so the level cannot change while
    // this player is mounted: it is read once, at mount.
    let effects = use_signal(stored_effects_level);
    let speakers = use_signal(stored_speaker_colours);
    // The generated styled track needs Effects on: with it Off, the viewer
    // moves to the plain track it is made from, else to no subtitle.
    use_effect({
        let (p, switched) = (Rc::clone(&p), Rc::clone(&switched));
        move || {
            if effects() != EffectsLevel::Off {
                return;
            }
            let tracks = &p.detail.subtitle_tracks;
            // Read, not peeked: a pick made later (a group-watch switch skips
            // the picker's filter) is moved off the styled track too.
            let Some(shown) = subtitle() else {
                return;
            };
            if !tracks
                .iter()
                .any(|t| t.index == shown && t.styled_url.is_some())
            {
                return;
            }
            let to = source_of_styled(tracks, shown);
            switched.set(Some(choice(to)));
            subtitle.set(to);
        }
    });
    let mut up_next = use_signal(UpNext::default);
    let mut up_next_step = use_signal(|| UpNextStep::Hidden);
    // Playback with nobody watching (051 G2, ADR 0168). Read when present:
    // the root provides them, a test harness may not.
    let unattended = try_use_context::<super::unattended::Unattended>();
    let sleep_timer = try_use_context::<super::unattended::Sleep>();
    let next_auto = try_use_context::<super::unattended::NextEpisodeAuto>();
    // The card stays up past where it would have played on: waiting for a
    // press (the switch is off) or asking "Still watching?".
    let mut up_next_hold = use_signal(|| None::<super::unattended::UpNextMode>);
    // "Still watching?" was asked on this episode, so it is counted once.
    let still_asked = use_hook(|| Rc::new(Cell::new(false)));
    // The card shows the question now, over the credits, before any hold:
    // an input then is an answer too, and the card waits (ADR 0168).
    let mut asking_shown = use_signal(|| false);
    // The account's switch, read once for the app.
    use_hook(move || {
        let Some(mut auto) = next_auto.map(|n| n.0) else {
            return;
        };
        if auto.peek().is_some() {
            return;
        }
        let Some(api) = ctx.api.peek().clone() else {
            return;
        };
        let machine = ctx.machine;
        let asked_in = machine.peek().session();
        spawn(async move {
            match api
                .pref(
                    &call("playback", "next_episode_read"),
                    super::unattended::NEXT_EPISODE_PREF,
                )
                .await
            {
                Ok(value) => {
                    let stored = value
                        .map(|v| String::from_utf8_lossy(&v).into_owned())
                        .unwrap_or_default();
                    let on = super::unattended::plays_next_by_itself(&stored);
                    // Another account's answer, if the session changed
                    // while it was asked: dropped, not kept for this one.
                    let now = machine.peek().session();
                    if now != asked_in {
                        platform::info(&format!(
                            "pharos: up next: switch read on={on} verdict=stale_dropped sent_in={asked_in} current={now}"
                        ));
                        return;
                    }
                    platform::info(&format!("pharos: up next: switch read on={on}"));
                    auto.set(Some(on));
                }
                // Unknown stays on, the default; the next player asks again.
                Err(e) => platform::warn(&format!("pharos: up next: switch not read error={e}")),
            }
        });
    });
    // The group's queue entry the countdown belongs to: a group moving to
    // another entry of the same item keeps this player, not its Cancel.
    let up_next_entry = use_hook(|| Rc::new(RefCell::new(String::new())));
    // A new entry's countdown starts over only once the player has left the
    // old end, so events from there cannot move the group on (B1027). Holds
    // when the group changed entry.
    let up_next_reset = use_hook(|| Rc::new(Cell::new(None::<f64>)));
    let advanced = use_hook(|| Rc::new(Cell::new(false)));
    // An ASS subtitle drawn from its script (ADR-0057), and the pick it is
    // for; its WebVTT stays on screen until the renderer is ready.
    let styled = use_hook(|| Rc::new(RefCell::new(None::<platform::StyledSubtitles>)));
    let styled_for = use_hook(|| Rc::new(Cell::new(0_u64)));
    // The script URL the renderer was last started for: a re-run that
    // resolves to the same script (the effect runs again once playback
    // starts) keeps the renderer instead of fetching the script a second
    // time. Cleared when the renderer fails, so the next run retries.
    let styled_url_for = use_hook(|| Rc::new(RefCell::new(None::<String>)));
    let mut styled_ready = use_signal(|| false);
    // A plain text subtitle drawn by the Rust renderer (spec 026), and the
    // pick it is for; its `<track>` stays loaded but hidden, and shows if the
    // renderer fails.
    let rust = use_hook(|| Rc::new(RefCell::new(None::<platform::RustSubtitles>)));
    let rust_for = use_hook(|| Rc::new(Cell::new(0_u64)));
    let mut rust_state = use_signal(|| RustState::Off);
    let StageCtx(stage) = use_context::<StageCtx>();
    // The view alone, so a drag (which moves the spot) does not redraw the
    // player.
    let view = use_memo(move || stage.read().view)();
    let own_queue = use_signal(Queue::default);
    let mut queue = try_use_context::<QueueCtx>().map_or(own_queue, |q| q.0);
    let video_queue = try_use_context::<VideoQueueCtx>();
    let audio = p.kind == ItemKind::Audio;
    // Whether Back from the full view stops this play on the TV.
    let current = matches!(slot, Slot::Current { .. });
    let playing_id = p.detail.item.id;
    use_effect(move || {
        let mut stage = stage;
        if !current {
            return;
        }
        let lift = {
            let s = stage.peek();
            s.video == audio || s.lift
        };
        if lift && stage.write().mounted(!audio) {
            platform::info(&format!(
                "pharos: stage view=full item={playing_id} reason=video_started"
            ));
            nav.0.call(Route::Watch(playing_id));
        }
    });
    // A player that gives up must show why, not sit under the turn (V790).
    use_effect(move || {
        if failed.read().is_some() {
            platform::turn_cancel(&playing_id.to_string(), "player-failed");
        }
    });
    // A song's next comes from the queue, unless a group decides what plays.
    // A session is kept after its group ends, so ask the group, not it.
    let grouped = group.drives(playing_id);
    let queued = audio && !grouped;
    let next = if queued {
        queue.read().next_after(playing_id, near.next)
    } else {
        near.next
    };
    // Play `to` after this song. The same song again (queued twice) is the
    // same route, which mounts nothing new, so it plays again in place.
    let go = move |to: ItemRef| {
        if queued && to == playing_id {
            // A copy, so `go` is `Fn` and every handler can hold it.
            let mut queue = queue;
            queue.write().started(to, None, seed());
            platform::info(&format!("pharos: queue replay item={to}"));
            match io.read().music() {
                Some(m) => m.restart(playing_id, &upcoming_ids(queue)),
                None => {
                    io.read().seek_ms(VIDEO_ID, 0);
                    io.read().play(VIDEO_ID);
                }
            }
        } else if queued
            && io
                .read()
                .music()
                .is_some_and(|m| m.next_if(to) || m.previous_if(to))
        {
            // The host's snapshot moves the stage on, as it does when the
            // song ends or the car asks for the next one.
            platform::info(&format!("pharos: host skip item={playing_id} to={to}"));
        } else {
            if queued {
                // A copy, so `go` stays `Fn`. A cut: the song stops once the
                // next is ready, and shows until then.
                let mut stage = stage;
                stage.write().hand_off(playing_id, 0);
            }
            replace.0.call(Route::Watch(to));
        }
    };

    // The host reported it is on `to` already: follow it without asking it to
    // skip, which would move it a song further.
    let host_moved = move |to: ItemRef| {
        if queued && to == playing_id {
            let mut queue = queue;
            queue.write().started(to, None, seed());
            platform::info(&format!("pharos: queue replay item={to} host_moved=true"));
        } else {
            if queued {
                let mut stage = stage;
                stage.write().hand_off(playing_id, 0);
            }
            replace.0.call(Route::Watch(to));
        }
    };

    let lyrics = use_resource({
        let (id, kind) = (p.detail.item.id, p.kind);
        move || {
            let api = ctx.api.read().clone();
            async move {
                if kind != ItemKind::Audio {
                    return Ok(None);
                }
                // No connection is no lookup, so not "no lyrics" either (V423).
                let Some(api) = api else {
                    platform::warn("pharos: lyrics unavailable: no native api");
                    return Err(());
                };
                // A failed lookup is not "no lyrics": the chip says which.
                // Karaoke asks for word times (B499, ADR-0066), as the
                // listener left it when the song started.
                let want_words = super::listen::karaoke_on();
                match api.lyrics(&call("watch", "lyrics"), id, want_words).await {
                    Ok(lyrics) => {
                        platform::info(&format!(
                            "pharos: lyrics lines={} synced={}",
                            lyrics.lines.len(),
                            lyrics.synced
                        ));
                        Ok(Some(lyrics))
                    }
                    Err(e) => {
                        platform::warn(&format!("pharos: lyrics unavailable: {e}"));
                        Err(())
                    }
                }
            }
        }
    });

    // Word times the aligner was still working out (B499) arrive on a later
    // ask; the lyrics shown meanwhile keep their estimate. Kept with the
    // song they are for, so they never outlive it on screen.
    let mut aligned = use_signal(|| None::<(ItemRef, pharos_client::api::Lyrics)>);
    // Where flagging a song's lyrics stands, for the song it was for
    // (051 FR-303).
    let lyrics_flag = use_signal(|| None::<(ItemRef, super::lyrics::FlagState)>);
    // When the server expects them by, set on each answer that says so.
    let mut words_eta_at = use_signal(|| None::<(ItemRef, f64)>);
    // The one word-times poll; a refreshed lookup (a reconnect) replaces it,
    // so a late answer to the old one never overwrites the newer deadline.
    let mut align_poll = use_signal(|| None::<dioxus::core::Task>);
    use_effect({
        let id = p.detail.item.id;
        move || {
            let pending = match &*lyrics.read() {
                Some(Ok(Some(l))) if l.words_pending => Some(l.words_eta_ms),
                _ => None,
            };
            if let Some(old) = align_poll.write().take() {
                old.cancel();
            }
            let Some(first_eta) = pending else {
                return;
            };
            words_eta_at
                .set(super::lyrics::eta_deadline(first_eta, platform::now_ms()).map(|at| (id, at)));
            let Some(api) = ctx.api.peek().clone() else {
                return;
            };
            align_poll.set(Some(spawn(async move {
                loop {
                    platform::sleep_ms(ALIGN_ASK_MS).await;
                    match api.lyrics(&call("watch", "lyrics"), id, true).await {
                        Ok(next) if next.words_pending => {
                            words_eta_at.set(
                                super::lyrics::eta_deadline(next.words_eta_ms, platform::now_ms())
                                    .map(|at| (id, at)),
                            );
                            // The lines timed so far replace their guesses
                            // now; the rest stay guessed until a later answer.
                            // Another lyric (a repick, B1479) replaces the
                            // one shown at once, timed or not.
                            let shown = aligned
                                .peek()
                                .clone()
                                .filter(|(at, _)| *at == id)
                                .map(|(_, l)| l)
                                .or_else(|| lyrics.peek().clone().and_then(Result::ok).flatten());
                            if super::lyrics::pending_replaces(shown.as_ref(), &next) {
                                aligned.set(Some((id, next)));
                            }
                        }
                        // The aligner failed or found no words: the guessed
                        // fill stays, and lines a failed job had already
                        // timed and its "Timing the words" banner go.
                        Ok(next) if next.lines.iter().all(|l| l.words.is_empty()) => {
                            platform::info("pharos: lyrics word times not found");
                            words_eta_at.set(None);
                            aligned.set(Some((id, next)));
                            return;
                        }
                        Ok(next) => {
                            platform::info("pharos: lyrics word times arrived");
                            aligned.set(Some((id, next)));
                            return;
                        }
                        Err(e) => {
                            platform::warn(&format!("pharos: lyrics word times unavailable: {e}"));
                            return;
                        }
                    }
                }
            })));
        }
    });
    // Karaoke times the queue's next song while this one plays, so it starts
    // with its word times rather than waiting on the aligner (B1415). Asking
    // for its lyrics with words queues the job; the answer is not kept.
    let asked_ahead = use_hook(|| Rc::new(Cell::new(None::<ItemRef>)));
    use_effect({
        let id = p.detail.item.id;
        move || {
            // Only the playing slot looks ahead: a preloaded next player
            // would otherwise ask for the song after it.
            if !audio || !current {
                return;
            }
            let settled = match &*lyrics.read() {
                None => false,
                Some(Ok(Some(l))) if l.words_pending => aligned
                    .read()
                    .as_ref()
                    .is_some_and(|(at, a)| *at == id && !a.words_pending),
                Some(_) => true,
            };
            // The same next song playback moves to when this one ends.
            let next = if queued {
                queue.read().next_after(id, near.next)
            } else {
                near.next
            };
            let Some(ahead) = super::lyrics::align_ahead(
                super::listen::karaoke_on(),
                id,
                settled,
                next,
                asked_ahead.get(),
            ) else {
                return;
            };
            let Some(api) = ctx.api.peek().clone() else {
                return;
            };
            asked_ahead.set(Some(ahead));
            spawn(async move {
                match api
                    .lyrics(&call("watch", "lyrics ahead"), ahead, true)
                    .await
                {
                    Ok(l) => platform::info(&format!(
                        "pharos: karaoke align ahead item={ahead} lines={} pending={}",
                        l.lines.len(),
                        l.words_pending
                    )),
                    Err(e) => platform::warn(&format!(
                        "pharos: karaoke align ahead item={ahead} failed: {e}"
                    )),
                }
            });
        }
    });

    // Sends the stop the clock owes: its caller has already moved the clock
    // to stopped, so this never asks it again (the media's `Ended` stops the
    // clock itself, and asking again sent nothing at the end).
    let send_stop = {
        let p = Rc::clone(&p);
        move |at: u64| {
            let Some(grant) = p.stop_route(at) else {
                return;
            };
            platform::spawn_detached(async move {
                match grant.stop(&call("watch", "stop"), at).await {
                    Ok(()) => {}
                    // A reload or reconnect closed the playback's connection
                    // first; the server ends a playback whose connection drops.
                    Err(e) if e.is_disconnected() => platform::info(&format!(
                        "pharos: playback stop skipped reason=disconnected detail={e}"
                    )),
                    Err(e) => platform::warn(&format!("pharos: playback stop failed: {e}")),
                }
            });
        }
    };
    let stop = {
        let (clock, last_ms) = (Rc::clone(&clock), Rc::clone(&last_ms.0));
        move || {
            if !clock.borrow_mut().stop() {
                return;
            }
            send_stop(last_ms.get());
        }
    };
    use_hook({
        let stop = stop.clone();
        move || Rc::new(platform::on_page_hide(stop))
    });
    // "Still watching?" stops as the Stop key does (051 FR-203).
    let (stop_answered, stop_waited) = (stop.clone(), stop.clone());
    // A tab that goes hidden reports where it is, since closing it often
    // fires no pagehide; a page restored from the back/forward cache reports
    // again (B809).
    use_hook({
        let (p, clock, last_ms, switched) = (
            Rc::clone(&p),
            Rc::clone(&clock),
            Rc::clone(&last_ms.0),
            Rc::clone(&switched),
        );
        let retiring = Rc::clone(&retiring);
        let restored_clock = Rc::clone(&clock);
        move || {
            Rc::new(platform::on_page_lifecycle(
                move || {
                    if p.is_retired(retiring.get()) {
                        return;
                    }
                    let here = io.read().position_ms(VIDEO_ID);
                    if here > 0 {
                        last_ms.set(here);
                    }
                    let Some(Outgoing::Report { paused }) =
                        clock.borrow_mut().on_hidden(platform::now_ms())
                    else {
                        return;
                    };
                    let at = last_ms.get();
                    if p.stop_offline(at) {
                        return;
                    }
                    if p.link_held(at) {
                        return;
                    }
                    let Some(grant) = p.grant.borrow().clone() else {
                        return;
                    };
                    let tracks = TrackPicks {
                        audio: TrackChoice::Default,
                        subtitle: switched.get().unwrap_or_default(),
                    };
                    platform::info(&format!(
                        "pharos: progress report reason=hidden item={playing_id} at_ms={at} paused={paused}"
                    ));
                    platform::spawn_detached(async move {
                        if let Err(e) = grant
                            .report(&call("watch", "report"), at, paused, tracks)
                            .await
                        {
                            platform::warn(&format!(
                                "pharos: progress report failed reason=hidden: {e}"
                            ));
                        }
                    });
                },
                move || {
                    let was_stopped = restored_clock.borrow_mut().restore();
                    platform::info(&format!(
                        "pharos: progress reports restored reason=pageshow item={playing_id} was_stopped={was_stopped}"
                    ));
                },
            ))
        }
    });
    let retire_stop = stop.clone();
    // The group's track picks arrive from outside the Dioxus runtime; this
    // task switches the player's tracks.
    let group_tracks = use_coroutine({
        let (p, switched) = (Rc::clone(&p), Rc::clone(&switched));
        move |mut rx: UnboundedReceiver<track_follow::TrackPicks>| {
            let (p, switched) = (Rc::clone(&p), Rc::clone(&switched));
            async move {
                while let Some(picks) = rx.next().await {
                    let audio =
                        track_follow::audio_to_renegotiate(picks.audio, p.audio, p.asked_audio);
                    let to = picks.subtitle.filter(|s| *subtitle.peek() != *s);
                    let burn = to.is_some_and(|to| {
                        let track =
                            to.and_then(|i| p.detail.subtitle_tracks.iter().find(|t| t.index == i));
                        subtitle_switch(p.burned(), track) == SubtitleSwitch::Renegotiate
                    });
                    let verdict = if audio.is_some() || burn {
                        "renegotiate"
                    } else if to.is_some() {
                        "in_place"
                    } else {
                        "none"
                    };
                    platform::info(&format!(
                        "pharos: group tracks player verdict={verdict} audio_pick={:?} playing={:?} asked={:?} subtitle_to={to:?} burn={burn}",
                        picks.audio, p.audio, p.asked_audio
                    ));
                    if audio.is_some() || burn {
                        on_notice.call(track_notice(audio.is_some()));
                        on_renegotiate.call(TrackPicks {
                            audio: audio
                                .or(p.audio)
                                .map_or(TrackChoice::Default, TrackChoice::Index),
                            subtitle: choice(to.unwrap_or(*subtitle.peek())),
                        });
                    } else if let Some(to) = to {
                        switched.set(Some(choice(to)));
                        subtitle.set(to);
                    }
                }
            }
        }
    });
    // The group drives this video while it is on the stage.
    let group_video: Rc<dyn GroupPlayer> = use_hook({
        let together = together.clone();
        let item = p.detail.item.id;
        let (audio, subtitles) = (
            p.detail.audio_tracks.clone(),
            p.detail.subtitle_tracks.clone(),
        );
        let (map, version) = (p.track_map.clone(), p.version.clone());
        move || {
            let video: Rc<dyn GroupPlayer> = Rc::new(VideoPlayer {
                id: VIDEO_ID,
                audio,
                subtitles,
                map,
                version,
                tracks: group_tracks,
            });
            together.attach(item, Rc::clone(&video));
            video
        }
    });
    use_drop({
        let together = together.clone();
        move || together.detach(&group_video)
    });
    use_drop({
        let (engine, stop) = (Rc::clone(&engine), stop.clone());
        let (styled, styled_for) = (Rc::clone(&styled), Rc::clone(&styled_for));
        let (rust, rust_for) = (Rc::clone(&rust), Rc::clone(&rust_for));
        let host = host.clone();
        move || {
            // The stage closed: the song ends, as an element's would on
            // unmounting. A song replaced by another keeps the host playing.
            if let Some(m) = &host {
                if stage.try_peek().map_or(true, |s| s.item.is_none()) {
                    m.stop();
                }
            }
            // A renderer still loading must not attach once the player is gone.
            styled_for.set(styled_for.get().wrapping_add(1));
            styled.borrow_mut().take();
            rust_for.set(rust_for.get().wrapping_add(1));
            rust.borrow_mut().take();
            engine.borrow_mut().take();
            stop();
        }
    });
    // Auto quality judges video played by an MSE engine, the only kind that
    // sees the downloads; a change reloads at the position, as a track change does.
    let auto = p.engine.reports_fragments() && p.kind != ItemKind::Audio;
    use_hook(|| {
        if auto {
            watch.0.borrow_mut().restarted(now_ms_u64());
        }
    });
    let cap_changes = use_coroutine(move |mut rx: UnboundedReceiver<u64>| async move {
        while let Some(cap) = rx.next().await {
            on_quality.call(cap);
        }
    });
    let assess: Rc<dyn Fn()> = {
        let (watch, retiring, decided) = (watch.clone(), Rc::clone(&retiring), Rc::clone(&decided));
        Rc::new(move || {
            if !auto || retiring.get() || decided.get() {
                return;
            }
            let Some(c) = watch.0.borrow_mut().evaluate(now_ms_u64()) else {
                return;
            };
            decided.set(true);
            platform::info(&format!(
                "pharos: quality auto from={} to={} reason={} estimate_bps={}",
                c.from_bps,
                c.to_bps,
                c.reason.label(),
                c.estimate_bps
            ));
            cap_changes.send(c.cap);
        })
    };
    // The engines call back from browser events, outside the Dioxus runtime.
    let fatal = use_outside_channel({
        let stop = stop.clone();
        let (p, last_ms, broke_at) = (Rc::clone(&p), Rc::clone(&last_ms.0), Rc::clone(&broke_at));
        move |mut reasons: UnboundedReceiver<Fatal>| {
            let stop = stop.clone();
            let (p, last_ms, broke_at) = (Rc::clone(&p), Rc::clone(&last_ms), Rc::clone(&broke_at));
            async move {
                while let Some(fatal) = reasons.next().await {
                    stop();
                    let kind = fatal.kind;
                    let reason = fatal.reason;
                    // Only a failure the renegotiate can cure spends the mark.
                    if renegotiates_quietly(kind, p.session_suspect.get()) {
                        p.session_suspect.set(false);
                        platform::warn(&format!(
                            "pharos: playback stream session gone after reconnect, renegotiating item={playing_id} at_ms={} reason={reason}",
                            last_ms.get()
                        ));
                        on_renegotiate.call(TrackPicks {
                            audio: p.audio.map_or(TrackChoice::Default, TrackChoice::Index),
                            subtitle: choice(*subtitle.peek()),
                        });
                        continue;
                    }
                    // Music keeps its own screen, and a group plays one
                    // timeline for all: neither is offered a skip.
                    let skippable = kind == FailureKind::Damaged
                        && p.kind != ItemKind::Audio
                        && !group_view.peek().drives(playing_id);
                    // Where the element stopped; a failure before the first
                    // position tick has not reached `last_ms` yet, and one
                    // before the start seek is at the start.
                    let at = [io.read().position_ms(VIDEO_ID), last_ms.get(), p.start_ms]
                        .into_iter()
                        .find(|&ms| ms > 0)
                        .unwrap_or(0);
                    broke_at.set(at);
                    let skip = skippable
                        .then(|| {
                            damage::skip_target(
                                at,
                                p.detail.item.runtime_ms,
                                &scanned_spans(&p),
                                &stored_skips(playing_id, &p.version),
                            )
                        })
                        .flatten();
                    platform::warn(&format!(
                        "pharos: playback failure shown item={playing_id} kind=stream media={} failure={} at_ms={at} skip_to_ms={} source={} reason={reason}",
                        kind == FailureKind::Damaged,
                        kind.label(),
                        skip.map_or(0, |(to, _)| to),
                        skip.map_or("none", |(_, s)| s.label()),
                    ));
                    // Music and groups are offered no skip, but a damaged
                    // file is still named as one (038 FR-403).
                    failed.set(Some(match kind {
                        FailureKind::Damaged => {
                            PlayFailure::damaged(reason, skip.map(|(to, _)| to))
                        }
                        kind => PlayFailure::stream(kind, reason),
                    }));
                }
            }
        }
    });
    // A failure shown before the renewal answered gets the renegotiation it
    // would have had (B1482), also when the renewal kept the session (B1490).
    use_effect({
        let (p, last_ms) = (Rc::clone(&p), Rc::clone(&last_ms.0));
        move || {
            renewal_marks.read();
            if !renewal_retries_shown(failed.peek().as_ref()) {
                return;
            }
            p.session_suspect.set(false);
            failed.set(None);
            platform::warn(&format!(
                "pharos: playback stream session gone after reconnect, renegotiating shown failure item={playing_id} at_ms={}",
                last_ms.get()
            ));
            on_renegotiate.call(TrackPicks {
                audio: p.audio.map_or(TrackChoice::Default, TrackChoice::Index),
                subtitle: choice(*subtitle.peek()),
            });
        }
    });
    // Before the stream attaches, so autoplay never starts at full volume.
    use_effect(move || {
        if let Some(music) = io.read().music() {
            if let Some((volume, muted, _)) = saved_volume.filter(|_| platform::owns_volume()) {
                music.set_volume(volume, muted);
            }
        } else {
            // A song mounted ahead sets its own element, not the playing one's.
            restore_volume(slot.media_id(), saved_volume);
        }
    });
    use_effect({
        let cancel = Rc::clone(&fade_in_cancel);
        move || {
            if fade_in_ms == 0 {
                return;
            }
            let to = io.read().state(VIDEO_ID).volume;
            platform::info(&format!(
                "pharos: crossfade in item={playing_id} fade_ms={fade_in_ms} volume={to:.3}"
            ));
            platform::set_volume(VIDEO_ID, 0.0, io.read().state(VIDEO_ID).muted);
            spawn(fade(VIDEO_ID, 0.0, to, fade_in_ms, Rc::clone(&cancel)));
        }
    });
    let restarted = use_hook(|| Rc::new(Cell::new(false)));
    // The element this slot plays in now: a song mounted ahead attaches to
    // its own, never the playing song's, and keeps the playing id once it
    // takes over (ADR 0161). Read when the effect runs, not when it was made.
    let media_now = use_hook(|| Rc::new(Cell::new(slot.media_id())));
    media_now.set(slot.media_id());
    use_effect({
        let media_now = Rc::clone(&media_now);
        let (p, engine) = (Rc::clone(&p), Rc::clone(&engine));
        let (watch, assess) = (watch.clone(), Rc::clone(&assess));
        let (retiring, decided) = (Rc::clone(&retiring), Rc::clone(&decided));
        let restarted = Rc::clone(&restarted);
        move || {
            let (p, engine) = (Rc::clone(&p), Rc::clone(&engine));
            let (watch, assess) = (watch.clone(), Rc::clone(&assess));
            let (retiring, decided) = (Rc::clone(&retiring), Rc::clone(&decided));
            if let Some(music) = io.read().music().cloned() {
                // The host plays it; there is no stream to attach.
                if current {
                    let upcoming = host_upcoming(queue, playing_id, mounted_at);
                    // Start over reaches the host once: `begin` leaves a host
                    // that is already on the song where it is.
                    let began = if p.from_start && !restarted.replace(true) {
                        music.restart(playing_id, &upcoming);
                        true
                    } else {
                        music.begin(playing_id, &upcoming)
                    };
                    if began {
                        platform::info(&format!(
                            "pharos: host play item={playing_id} queued={} from_start={}",
                            music.sent().len(),
                            p.from_start
                        ));
                    }
                }
                return;
            }
            // A video starting ends the music the host is playing.
            if !audio {
                if let Some(port) = native_audio() {
                    port.stop();
                }
            }
            let media_now = Rc::clone(&media_now);
            spawn(async move {
                let on_fatal: OnFatal = Rc::new(move |reason: Fatal| {
                    let line = format!("pharos: playback fatal after the player closed item={playing_id} reason={}", reason.reason);
                    if !fatal.send(reason) {
                        platform::info(&line);
                    }
                });
                let adapts = p.engine.adapts_quality();
                let on_fragment: OnFragment = {
                    let (watch, assess) = (watch.clone(), Rc::clone(&assess));
                    Rc::new(move |load| {
                        // Handing over, or already decided: no more downloads
                        // count. An engine that adapts itself needs no help.
                        if adapts || retiring.get() || decided.get() {
                            return;
                        }
                        match load {
                            FragmentEvent::Loaded(load) => {
                                watch.0.borrow_mut().fragment(
                                    load.bytes,
                                    load.load_ms,
                                    load.media_ms,
                                );
                            }
                            FragmentEvent::Failed => watch.0.borrow_mut().load_failed(),
                            FragmentEvent::TimedOut => watch.0.borrow_mut().load_timed_out(),
                        }
                        assess();
                    })
                };

                let attached = match platform::engine(p.engine).await {
                    // The element is named after the wait: a song mounted
                    // ahead may have been promoted while the engine loaded.
                    Ok(mut e) => e
                        .attach(media_now.get(), &p.url, p.start_ms, on_fatal, on_fragment)
                        .map(|()| e),
                    Err(e) => Err(e),
                };
                match attached {
                    Ok(e) => *engine.borrow_mut() = Some(e),
                    Err(e) => {
                        platform::warn(&format!(
                            "pharos: playback failure shown item={playing_id} kind=start reason={e}"
                        ));
                        // The engine would not attach to this browser.
                        failed.set(Some(PlayFailure::start(StartFailure::new(
                            FailureKind::Unplayable,
                            e,
                        ))));
                    }
                }
            });
        }
    });
    // A burned subtitle is in the picture, not a text track.
    let burned = p.burned();
    // The renderer calls back from worker events, outside the Dioxus runtime.
    let styled_events = use_outside_channel({
        let (styled, styled_for, styled_url_for) = (
            Rc::clone(&styled),
            Rc::clone(&styled_for),
            Rc::clone(&styled_url_for),
        );
        move |mut events: UnboundedReceiver<(u64, Result<(), String>)>| {
            let (styled, styled_for, styled_url_for) = (
                Rc::clone(&styled),
                Rc::clone(&styled_for),
                Rc::clone(&styled_url_for),
            );
            async move {
                while let Some((pick, result)) = events.next().await {
                    if pick != styled_for.get() {
                        continue;
                    }
                    let (line, event) = styled_subtitle_signals(&result);
                    platform::report_event(event);
                    match result {
                        Ok(()) => {
                            platform::info(&line);
                            styled_ready.set(true);
                        }
                        Err(_) => {
                            platform::warn(&line);
                            styled.borrow_mut().take();
                            styled_url_for.replace(None);
                            styled_ready.set(false);
                        }
                    }
                }
            }
        }
    });
    // The tier the generated styled track is fetched at: the device's, then
    // lower when the video drops frames (T028-21).
    let mut tier = use_signal(current_starting_tier);
    let tier_watch = use_hook(|| Rc::new(RefCell::new(TierDrop::new(*tier.peek()))));
    // Reduced motion lowers the starting tier; a change reloads the script
    // at the new one.
    use_hook({
        let tier_watch = Rc::clone(&tier_watch);
        move || {
            Rc::new(platform::on_media_change(REDUCED_MOTION, move || {
                let now = current_starting_tier();
                if *tier.peek() != now {
                    *tier_watch.borrow_mut() = TierDrop::new(now);
                    tier.set(now);
                }
            }))
        }
    });
    // Each text subtitle's subtitle-check state (spec 040 FR-030): a video
    // opened before its check finished lists its tracks as `Checking`, and
    // the player asks until none is, then draws the corrected track in place
    // (FR-031). The shown track's generation rides on its URLs (FR-034), so a
    // changed generation reloads it with no restart of playback.
    let mut timing = use_signal({
        let p = Rc::clone(&p);
        move || {
            p.detail
                .subtitle_tracks
                .iter()
                .map(|t| (t.index, t.timing.clone()))
                .collect::<Vec<_>>()
        }
    });
    let shown_gen = use_memo(move || {
        if burned {
            String::new()
        } else {
            shown_generation(&timing.read(), subtitle())
        }
    });
    let timing_state = use_memo(move || {
        if burned {
            pharos_client::api::TimingState::Unchecked
        } else {
            shown_timing_state(&timing.read(), subtitle())
        }
    });
    use_future({
        let p = Rc::clone(&p);
        move || {
            let p = Rc::clone(&p);
            async move {
                let (id, kind) = (p.detail.item.id, p.kind);
                if !video_kind(kind) || !timing_needs_poll(&timing.peek()) {
                    return;
                }
                let mut waited = 0_u64;
                while timing_needs_poll(&timing.peek()) {
                    let delay = timing_poll_delay_ms(waited);
                    platform::sleep_ms(delay).await;
                    waited += u64::from(delay);
                    // The client is read per ask: a reconnect replaces it
                    // while this player stays mounted.
                    let Some(api) = ctx.api.peek().clone() else {
                        continue;
                    };
                    let latest = match api
                        .subtitle_timing(&call("watch", "subtitle timing"), id)
                        .await
                    {
                        Ok(latest) => latest,
                        Err(e) => {
                            platform::warn(&format!("pharos: subtitle timing poll failed: {e}"));
                            continue;
                        }
                    };
                    let mut next = timing.peek().clone();
                    for (index, now) in latest {
                        let before = next.iter().position(|(i, _)| *i == index);
                        let was = before.map(|at| next[at].1.clone());
                        if was.as_ref() == Some(&now) {
                            continue;
                        }
                        platform::info(&format!(
                            "pharos: subtitle timing track={index} state={:?} generation={}",
                            now.state, now.generation
                        ));
                        if now.state == pharos_client::api::TimingState::Retimed
                            && was.as_ref().map(|w| &w.generation) != Some(&now.generation)
                        {
                            platform::info(&format!(
                                "pharos: subtitle retimed track={index} generation={}",
                                now.generation
                            ));
                        }
                        match before {
                            Some(at) => next[at].1 = now,
                            None => next.push((index, now)),
                        }
                    }
                    timing.set(next);
                }
            }
        }
    });
    use_effect({
        let (p, styled, styled_for, styled_url_for) = (
            Rc::clone(&p),
            Rc::clone(&styled),
            Rc::clone(&styled_for),
            Rc::clone(&styled_url_for),
        );
        move || {
            let shown = if burned { None } else { subtitle() };
            // Read before any return, so a tier drop, a level change or a
            // size change reloads the script in place.
            let (tier_now, level_now, size_now) = (tier(), effects(), sub_size());
            let speakers_now = speakers();
            let generation = shown_gen();
            let track = shown.and_then(|i| p.detail.subtitle_tracks.iter().find(|t| t.index == i));
            let generated = track
                .and_then(|t| styled_track_url(t, tier_now, level_now, size_now, speakers_now));
            // A generated track at Off draws as the plain track beside it,
            // never from its source's raw script.
            let script = generated.clone().or_else(|| {
                track
                    .filter(|t| t.styled_url.is_none())
                    .and_then(styled_subtitle_url)
            });
            let script = script.map(|u| with_generation(&u, &generation));
            let generated = generated.map(|u| with_generation(&u, &generation));
            if !restart_styled(styled_url_for.borrow().as_deref(), script.as_deref()) {
                return;
            }
            styled_url_for.replace(script.clone());
            let pick = styled_for.get().wrapping_add(1);
            styled_for.set(pick);
            styled.borrow_mut().take();
            styled_ready.set(false);
            let Some(url) = script else {
                return;
            };
            if generated.is_some() {
                platform::info(&format!(
                    "pharos: subtitle styled url={url} tier={} effects={}",
                    tier_now.label(),
                    level_now.as_str()
                ));
            }
            let fonts = shown_font_urls(
                &p.detail.fonts,
                &p.detail.subtitle_tracks,
                shown.unwrap_or_default(),
            );
            let (styled, styled_for) = (Rc::clone(&styled), Rc::clone(&styled_for));
            spawn(async move {
                // Built before the video knows its size, the renderer never
                // draws; and a pick replaced while waiting fetches nothing.
                platform::video_metadata(VIDEO_ID).await;
                if styled_for.get() != pick {
                    return;
                }
                let report: Rc<dyn Fn(Result<(), String>)> = Rc::new(move |result| {
                    if !styled_events.send((pick, result)) {
                        platform::info(&format!(
                            "pharos: styled subtitles answer after the player closed pick={pick}"
                        ));
                    }
                });
                match platform::styled_subtitles(VIDEO_ID, &url, &fonts, Rc::clone(&report)).await {
                    Ok(s) if styled_for.get() == pick => *styled.borrow_mut() = Some(s),
                    Ok(_) => {}
                    Err(e) => report(Err(e)),
                }
            });
        }
    });
    let sampling = use_hook(|| Rc::new(Cell::new(0_u64)));
    use_drop({
        let sampling = Rc::clone(&sampling);
        move || sampling.set(sampling.get().wrapping_add(1))
    });
    use_effect({
        let (p, tier_watch, sampling, styled) = (
            Rc::clone(&p),
            Rc::clone(&tier_watch),
            Rc::clone(&sampling),
            Rc::clone(&styled),
        );
        move || {
            let run = sampling.get().wrapping_add(1);
            sampling.set(run);
            let generated = !burned
                && subtitle()
                    .and_then(|i| p.detail.subtitle_tracks.iter().find(|t| t.index == i))
                    .is_some_and(|t| t.styled_url.is_some());
            if !(generated && styled_ready()) {
                return;
            }
            let (tier_watch, sampling, styled) = (
                Rc::clone(&tier_watch),
                Rc::clone(&sampling),
                Rc::clone(&styled),
            );
            spawn(async move {
                let mut uncounted_samples = 0_u32;
                while sampling.get() == run {
                    platform::sleep_ms(QUALITY_SAMPLE_MS).await;
                    if sampling.get() != run {
                        break;
                    }
                    let Some((dropped, presented)) = platform::video_quality(VIDEO_ID) else {
                        break;
                    };
                    let counting = platform::page_visible() && {
                        let m = media.peek();
                        !m.paused && !m.loading
                    };
                    let (live, frames) = styled
                        .borrow()
                        .as_ref()
                        .map_or((false, None), |s| (true, s.frames()));
                    uncounted_samples = if live && frames.is_none() {
                        uncounted_samples.saturating_add(1)
                    } else {
                        0
                    };
                    if uncounted_samples == UNCOUNTED_WARN_SAMPLES {
                        // Without the counters every video drop is charged to
                        // the effects again (B667), so say so once.
                        platform::warn(
                            "pharos: subtitle renderer frames uncounted renderer=jassub",
                        );
                    }
                    let lower = on_quality_sample(
                        &mut tier_watch.borrow_mut(),
                        "jassub",
                        now_ms_u64(),
                        (dropped, presented),
                        frames,
                        counting,
                    );
                    if let Some(lower) = lower {
                        tier.set(lower);
                        break;
                    }
                }
            });
        }
    });
    // The Rust renderer calls back outside the Dioxus runtime too.
    let rust_events = use_outside_channel({
        let (rust, rust_for) = (Rc::clone(&rust), Rc::clone(&rust_for));
        move |mut events: UnboundedReceiver<(u64, FallbackReason)>| {
            let (rust, rust_for) = (Rc::clone(&rust), Rc::clone(&rust_for));
            async move {
                while let Some((pick, _reason)) = events.next().await {
                    if pick == rust_for.get() {
                        rust.borrow_mut().take();
                        rust_state.set(RustState::Failed);
                    }
                }
            }
        }
    });
    use_effect({
        let (p, rust, rust_for) = (Rc::clone(&p), Rc::clone(&rust), Rc::clone(&rust_for));
        move || {
            let shown = if burned { None } else { subtitle() };
            let generation = shown_gen();
            let pick = rust_for.get().wrapping_add(1);
            rust_for.set(pick);
            rust.borrow_mut().take();
            let url = shown
                .and_then(|i| p.detail.subtitle_tracks.iter().find(|t| t.index == i))
                .and_then(rust_subtitle_url)
                .map(|u| with_generation(&u, &generation));
            let Some(url) = url else {
                rust_state.set(RustState::Off);
                return;
            };
            rust_state.set(RustState::Starting);
            let (rust, rust_for) = (Rc::clone(&rust), Rc::clone(&rust_for));
            spawn(async move {
                let report: Rc<dyn Fn(FallbackReason)> = Rc::new(move |reason| {
                    if !rust_events.send((pick, reason)) {
                        platform::info(&format!(
                            "pharos: rust subtitles fallback after the player closed pick={pick}"
                        ));
                    }
                });
                let started = platform::rust_subtitles(VIDEO_ID, &url, report).await;
                if rust_for.get() != pick {
                    return;
                }
                match started {
                    Ok(s) => {
                        *rust.borrow_mut() = Some(s);
                        rust_state.set(RustState::Active);
                    }
                    Err(_) => rust_state.set(RustState::Failed),
                }
            });
        }
    });
    use_effect(move || {
        let shown = if burned || styled_ready() {
            None
        } else {
            subtitle()
        };
        let id = shown.map(text_track_id);
        match (id, track_mode(rust_state())) {
            (Some(id), TrackMode::Hidden) => platform::hide_text_track(VIDEO_ID, &id),
            (id, _) => platform::show_text_track(VIDEO_ID, id.as_deref()),
        }
    });

    // Finishing this episode for the next: every road to the next episode
    // that counts as watching this one to its end comes through here.
    let advance = {
        let (p, clock, advanced) = (Rc::clone(&p), Rc::clone(&clock), Rc::clone(&advanced));
        let session = session.clone();
        move |next: ItemRef| {
            if advanced.replace(true) {
                return;
            }
            clock.borrow_mut().stop();
            // A stop at the end is how the server marks an item watched,
            // once, whether or not an earlier stop (page hide) went first.
            let at = total_ms(&media.peek(), p.detail.item.runtime_ms);
            if let Some(grant) = p.advance_route() {
                platform::spawn_detached(async move {
                    if let Err(e) = grant.stop(&call("watch", "finish"), at).await {
                        platform::warn(&format!("pharos: marking watched failed: {e}"));
                    }
                });
            }
            // In a group the group moves on, and its item brings every
            // member there; two members' up next moving it at once move it
            // once (014 US9).
            if session().is_some_and(|s| s.move_to(next, 0)) {
                return;
            }
            on_advance.call(next);
        }
    };
    // Only an episode moves on by itself.
    // The next episode often arrives after the player mounts, and the media
    // handlers can outlive the render that made them, so they read it here.
    let up_next_to = use_hook(|| Rc::new(Cell::new(None::<ItemRef>)));
    // In a group, moving on moves the group (`advance`).
    // A film's next is only ever a queued video (V853).
    up_next_to.set(near.next.filter(|_| video_kind(p.kind)));

    let on_media = {
        let (advance, up_next_to) = (advance.clone(), Rc::clone(&up_next_to));
        let (up_next_entry, up_next_reset) = (Rc::clone(&up_next_entry), Rc::clone(&up_next_reset));
        let (p, clock, last_ms, switched) = (
            Rc::clone(&p),
            Rc::clone(&clock),
            Rc::clone(&last_ms.0),
            Rc::clone(&switched),
        );
        let session = session.clone();
        let (retiring, crossfading) = (Rc::clone(&retiring), Rc::clone(&crossfading));
        let gapless_told = Rc::clone(&gapless_told);
        let handed_off = Rc::clone(&handed_off);
        let book_stop = book_stop.clone();
        let (watch, assess) = (watch.clone(), Rc::clone(&assess));
        let resume = Rc::clone(&resume);
        let music = p.kind == ItemKind::Audio;
        let was_paused = was_paused.clone();
        // A song mounted ahead waits, paused, for the playing one to end.
        let autoplays = autoplay_after(grouped, start_paused) && !slot.is_next();
        let autoplay_checked = Rc::clone(&autoplay_checked);
        let media_now = Rc::clone(&media_now);
        let mounted_ahead = slot.is_next();
        move |event: MediaEvent| {
            if p.is_retired(retiring.get()) {
                return;
            }
            // An "End of this song" timer belongs to the song it was set
            // on: another one playing drops it (051 FR-204).
            if event == MediaEvent::Playing && !mounted_ahead {
                if let Some(timer) = sleep_timer {
                    timer.moved_to(playing_id);
                }
                // A sleep fade cut off when the last player went (Up next
                // played on mid-fade): this one stops instead.
                if super::unattended::take_owed_stop() {
                    platform::info(&format!(
                        "pharos: sleep timer stop carried item={playing_id} reason=player_replaced_mid_fade"
                    ));
                    spawn(fade_and_pause(io, session().filter(|s| s.drives())));
                }
            }
            // The `autoplay` attribute fails silently when the browser
            // refuses it; a `play()` of our own at the first `canplay` reads
            // the refusal, so the player can say "Tap to start" (038 FR-407).
            if matches!(event, MediaEvent::CanPlay)
                && autoplays
                && !*started.peek()
                && !autoplay_checked.replace(true)
                && io.read().state(VIDEO_ID).paused
            {
                io.read().play(VIDEO_ID);
            }
            let resumed = match event {
                MediaEvent::Playing => {
                    if !*started.peek() {
                        let mut started = started;
                        started.set(true);
                    }
                    // Not only the first: a queued repeat of this song
                    // replays in place. A probe ends once, so later plays
                    // report nothing.
                    if let Some(gap) = super::song_gap::playing(playing_id, platform::now_ms()) {
                        platform::info(&gap.line());
                        platform::report_event(gap.event());
                    }
                    was_paused.0.set(false);
                    let now = platform::now_ms();
                    let mut slot = resume.borrow_mut();
                    slot.paused_at = None;
                    slot.probe.as_mut().and_then(|p| p.playing(now))
                }
                MediaEvent::Pause => {
                    was_paused.0.set(true);
                    let now = platform::now_ms();
                    let mut slot = resume.borrow_mut();
                    // Each pause restarts the clock: a play that never reached
                    // `playing` (refused, or stalled) did not end the pause
                    // the listener sees, but the newer pause is what they
                    // last did. An earlier rest timer sees the newer start
                    // and stands down.
                    slot.paused_at = Some(now);
                    // Only a song is tapped; a video has no context to rest.
                    if music && io.read().music().is_none() {
                        spawn(rest_after_pause(Rc::clone(&resume), now));
                    }
                    slot.probe.as_mut().and_then(ResumeProbe::paused)
                }
                _ => None,
            };
            if let Some(report) = resumed {
                report_resume(report);
            }
            match event {
                MediaEvent::Waiting => {
                    watch.0.borrow_mut().stalled(now_ms_u64());
                    assess();
                }
                MediaEvent::Seeked => watch.0.borrow_mut().seeked(),
                _ => {}
            }
            // Whatever the seek waited on is over once the element lands,
            // plays or ends; a wait left standing would put its card over a
            // later, unrelated stall (B1196).
            if matches!(
                event,
                MediaEvent::Seeked | MediaEvent::Playing | MediaEvent::Ended
            ) {
                if let Some(w) = seek_wait.take() {
                    let waited = now_ms_u64().saturating_sub(w.started_ms);
                    if waited >= super::seek_wait::SHOW_AFTER_MS {
                        platform::info(&format!(
                            "pharos: seek wait: over event={event:?} to={} from={} waited_ms={waited}",
                            w.to_ms, w.from_ms
                        ));
                    }
                }
            }
            if let Some(session) = session() {
                session.on_media(event);
            }
            // Near the end, the next song mounts ahead, negotiated and loaded
            // paused, to start the moment this one ends (ADR 0161, V1544).
            if matches!(event, MediaEvent::TimeUpdate | MediaEvent::Seeked)
                && matches!(slot, Slot::Current { waiting: false, .. })
            {
                gapless_ahead(GaplessAhead {
                    playing_id,
                    context: super::gapless::Context {
                        queued_song: queued,
                        crossfade: crossfade_seconds() > 0,
                        grouped,
                        host: io.read().music().is_some(),
                        sleep_timer: book_stop.armed(),
                    },
                    state: io.read().state(VIDEO_ID),
                    next: || queue.peek().advance(playing_id, near.next).0,
                    told: &gapless_told,
                    stage,
                });
            }
            // Near the end, with a crossfade chosen, the next song starts
            // under this one as it fades.
            // The host's engine has one stream, so a song there cuts over.
            if event == MediaEvent::TimeUpdate
                && queued
                && !crossfading.get()
                && io.read().music().is_none()
            {
                let state = io.read().state(VIDEO_ID);
                let fade = crossfade_ms(crossfade_seconds(), state.duration_ms);
                if let (false, Some(fade)) = (state.paused, fade) {
                    if state.position_ms.saturating_add(fade) >= state.duration_ms {
                        crossfading.set(true);
                        let (to, line) = queue.peek().advance(playing_id, near.next);
                        let to = match to {
                            Some(_) if book_stop.armed() => {
                                platform::info(&format!(
                                    "pharos: crossfade skipped item={playing_id} reason={SLEEP_TIMER_HOLD}"
                                ));
                                None
                            }
                            to => to,
                        };
                        match to {
                            Some(to) if to != playing_id => {
                                platform::info(&format!(
                                    "pharos: crossfade start item={playing_id} next={to} fade_ms={fade} at_ms={}",
                                    state.position_ms
                                ));
                                platform::info(&line);
                                handed_off.set(true);
                                let mut stage = stage;
                                stage.write().hand_off(playing_id, fade);
                                replace.0.call(Route::Watch(to));
                                return;
                            }
                            // The same song again, or the end of the queue:
                            // it plays out and `Ended` decides.
                            Some(same) => platform::info(&format!(
                                "pharos: crossfade skipped item={playing_id} reason=same_song next={same}"
                            )),
                            None if book_stop.armed() => {}
                            None => platform::info(&format!(
                                "pharos: crossfade skipped item={playing_id} reason=no_next"
                            )),
                        }
                    }
                }
            }
            // A song that ends plays what is next; in a group the group
            // decides what plays.
            let held = (event == MediaEvent::Ended && queued)
                .then(|| ended_holds(handed_off.get(), &book_stop))
                .flatten();
            if let Some(reason) = held {
                platform::info(&format!(
                    "pharos: queue advance skipped item={playing_id} reason={reason}"
                ));
                if reason == SLEEP_TIMER_HOLD {
                    if let Some(timer) = sleep_timer {
                        // A copy, not the signal's read guard: `fired`
                        // writes the same signal.
                        if let Some(set) = timer.ending_with(playing_id) {
                            timer.fired(set, playing_id, io.read().position_ms(VIDEO_ID));
                        }
                    }
                }
                // Nothing moves on: a song mounted ahead goes.
                let mut stage = stage;
                let mounted = stage.peek().next.is_some();
                let dropped = if mounted {
                    stage.write().drop_next()
                } else {
                    None
                };
                if let Some(next) = dropped {
                    platform::info(&format!(
                        "pharos: gapless dropped item={playing_id} next={next} reason={reason}"
                    ));
                }
            } else if event == MediaEvent::Ended && queued {
                let (to, line) = queue.peek().advance(playing_id, near.next);
                platform::info(&line);
                if let Some(to) = to {
                    // Timed to the next song's `playing` (B1543); a song on
                    // the phone's own player is handed over there.
                    if music && io.read().music().is_none() {
                        // The song mounted ahead starts here, before the
                        // stage moves on, so no render stands in its way.
                        let path = gapless_start(playing_id, to, stage, io.read().state(VIDEO_ID));
                        super::song_gap::ended(
                            playing_id,
                            to,
                            path,
                            platform::now_ms(),
                            platform::info,
                        );
                    }
                    go(to);
                } else {
                    // Nothing follows after all: let a mounted song go.
                    let mut stage = stage;
                    let dropped = stage.write().drop_next();
                    if let Some(next) = dropped {
                        platform::info(&format!(
                            "pharos: gapless dropped item={playing_id} next={next} reason=no_next"
                        ));
                    }
                }
            }
            let state = io.read().state(VIDEO_ID);
            media.set(state);
            if *position.peek() != state.position_ms {
                position.set(state.position_ms);
            }
            let to = io.read().buffered_to_ms(VIDEO_ID);
            if *buffered.peek() != to {
                buffered.set(to);
            }
            // A new source or element starts at its default rate; the
            // viewer's speed carries over, except in a group, whose drift
            // correction owns the rate.
            let want = *speed.peek();
            if event == MediaEvent::Playing
                && !music
                && want != 1.0
                && !session().is_some_and(|s| s.drives())
                && platform::speed(VIDEO_ID) != want
            {
                platform::set_speed(VIDEO_ID, want);
            }
            if event == MediaEvent::Ended && up_next_to.get().is_none() && !music {
                if let Some(timer) = sleep_timer {
                    // A copy, not the signal's read guard: `fired` writes
                    // the same signal.
                    if let Some(set) = timer.ending_with(playing_id) {
                        timer.fired(set, playing_id, state.position_ms);
                    }
                }
            }
            if let Some(next) = up_next_to.get() {
                let total = total_ms(&state, p.detail.item.runtime_ms);
                let from = up_next_at(&p.detail.segments, total);
                // Leaving the group (no entry) keeps this player's Cancel.
                let entry = session().map(|s| s.playlist_item_id()).unwrap_or_default();
                let was = if entry.is_empty() {
                    String::new()
                } else {
                    up_next_entry.replace(entry.clone())
                };
                let now = platform::now_ms();
                if !was.is_empty() && was != entry {
                    up_next_reset.set(Some(now));
                }
                // The group lands on the new entry with a seek; one that
                // starts inside the card window lands there too. A player
                // already where the entry starts gets no seek: events queued
                // at the old end are long gone after a moment.
                let before_end = from.is_none_or(|f| state.position_ms < f.at_ms);
                let waited = up_next_reset.get().map(|since| now - since);
                let settled = waited.is_some_and(|ms| ms >= UP_NEXT_RESET_SETTLE_MS);
                if waited.is_some() && (before_end || event == MediaEvent::Seeked || settled) {
                    up_next_reset.set(None);
                    platform::info(&format!(
                        "pharos: up next: reset reason=group_entry entry={entry} at={}ms on={event:?} waited={:.0}ms",
                        state.position_ms,
                        waited.unwrap_or_default()
                    ));
                    up_next.set(UpNext::default());
                }
                // Another member cancelled it: this episode plays to its end
                // here too, rather than this player moving the group on.
                if !up_next.peek().is_cancelled() && session().is_some_and(|s| s.next_held()) {
                    platform::info(&format!(
                        "pharos: up next: cancelled reason=group at={}ms of={total}ms from={from:?}",
                        state.position_ms
                    ));
                    up_next.write().cancel();
                }
                // Still at the old entry's end: the group has already moved
                // on, so no countdown or end from there may move it again.
                if up_next_reset.get().is_none() {
                    use super::unattended::{asks, report, Outcome, UpNextMode};
                    let step = up_next.write().step(state.position_ms, from, total);
                    // A group moves on as it always has; the switch and the
                    // question are one viewer's (051 FR-201, FR-202).
                    let in_group = session().is_some_and(|s| s.drives());
                    let count = unattended.map_or(0, |u| u.count());
                    let auto = in_group || next_auto.is_none_or(|n| n.on());
                    // Only asked while the switch is on: with it off nothing
                    // plays on by itself (ADR 0168).
                    let asking = auto && asks(count, in_group);
                    let mode = UpNextMode::of(auto, asking);
                    let held = *up_next_hold.peek();
                    let shown = *asking_shown.peek();
                    if step == UpNextStep::Hidden && held.is_some() {
                        up_next_hold.set(None);
                    }
                    // Someone pressed something while it asked, held or
                    // still over the credits: that is the answer. The card
                    // then waits for their choice rather than play on.
                    if (held == Some(UpNextMode::Asking) || (held.is_none() && shown)) && !asking {
                        report(Outcome::Answered, playing_id, count, "answer=input");
                        up_next_hold.set(Some(UpNextMode::Waiting));
                    }
                    let shows = asking && matches!(step, UpNextStep::Counting { .. });
                    if shown != shows {
                        asking_shown.set(shows);
                    }
                    if asking
                        && matches!(step, UpNextStep::Counting { .. })
                        && !still_asked.replace(true)
                    {
                        report(
                            Outcome::Asked,
                            playing_id,
                            count,
                            &format!("at_ms={}", state.position_ms),
                        );
                    }
                    let sleeps_here = sleep_timer.and_then(|t| t.ending_with(playing_id));
                    let moves = up_next.peek().moves_on(step, event);
                    if let Some(why) = moves {
                        if let (Some(set), Some(timer)) = (sleeps_here, sleep_timer) {
                            // "End of this episode": it stops here and
                            // nothing plays on (051 FR-204).
                            timer.fired(set, playing_id, state.position_ms);
                            up_next.write().cancel();
                            up_next_step.set(UpNextStep::Hidden);
                            spawn(fade_and_pause(io, session().filter(|s| s.drives())));
                            return;
                        }
                        let hold_now = *up_next_hold.peek();
                        match hold_now {
                            Some(_) => {}
                            None if mode == UpNextMode::Counting => {
                                let count = unattended.map_or(0, |u| u.advanced());
                                report(
                                    Outcome::Played,
                                    playing_id,
                                    count,
                                    &format!("reason={why}"),
                                );
                                platform::info(&format!(
                                    "pharos: up next: playing {next} ({why}) at={}ms of={total}ms from={from:?}",
                                    state.position_ms
                                ));
                                advance(next);
                                return;
                            }
                            None => {
                                let outcome = if mode == UpNextMode::Asking {
                                    Outcome::Asked
                                } else {
                                    Outcome::Waited
                                };
                                platform::info(&format!(
                                    "pharos: up next: held mode={} reason={why} at={}ms of={total}ms",
                                    mode.label(),
                                    state.position_ms
                                ));
                                // A question is counted once, when it first
                                // shows: usually over the credits, before this.
                                if outcome == Outcome::Waited || !still_asked.replace(true) {
                                    report(outcome, playing_id, count, &format!("reason={why}"));
                                }
                                up_next_hold.set(Some(mode));
                            }
                        }
                    }
                    if *up_next_step.peek() != step {
                        up_next_step.set(step);
                    }
                }
            }
            if event == MediaEvent::Changed && !burned {
                // Text tracks load with the metadata; show the picked one,
                // unless its script is drawn instead.
                let shown: Option<u32> = if *styled_ready.peek() {
                    None
                } else {
                    *subtitle.peek()
                };
                let id = shown.map(text_track_id);
                // This slot's own element: a song mounted ahead must not
                // touch the playing song's tracks or position.
                let media_id = media_now.get();
                match (id, track_mode(*rust_state.peek())) {
                    (Some(id), TrackMode::Hidden) => platform::hide_text_track(media_id, &id),
                    (id, _) => platform::show_text_track(media_id, id.as_deref()),
                }
            }
            let at = io.read().position_ms(media_now.get());
            if at > 0 {
                last_ms.set(at);
            }
            let (grant, at, paused) =
                match media_send(&p, &clock, platform::now_ms(), event, last_ms.get()) {
                    MediaSend::Nothing => return,
                    MediaSend::Finish { grant, at } => {
                        platform::spawn_detached(async move {
                            if let Err(e) = grant.stop(&call("watch", "finish"), at).await {
                                platform::warn(&format!("pharos: marking watched failed: {e}"));
                            }
                        });
                        return;
                    }
                    MediaSend::Report { grant, at, paused } => (grant, at, paused),
                };
            let tracks = reported_tracks(
                p.asked_audio,
                p.audio,
                p.asked_subtitle,
                p.subtitle,
                switched.get(),
            );
            spawn(async move {
                let result = grant
                    .report(&call("watch", "report"), at, paused, tracks)
                    .await;
                if let Err(e) = settle(ctx.machine, result) {
                    platform::warn(&format!("pharos: progress report failed: {e}"));
                }
            });
        }
    };
    // On the TV `timeupdate` comes through the page bridge, at most once a
    // second, instead of as a Dioxus event: each Dioxus event holds the
    // WebView until Rust answers, about 40 ms four times a second.
    let ticks = use_hook(|| Rc::new(Ticks::default()));
    *ticks.on_media.borrow_mut() = Some(Box::new(on_media.clone()));
    ticks.media_id.set(slot.media_id());
    use_hook({
        let ticks = Rc::clone(&ticks);
        move || {
            Rc::new(platform::on_time_update(move |id| {
                if id == ticks.media_id.get() {
                    if let Some(on_media) = ticks.on_media.borrow_mut().as_mut() {
                        on_media(MediaEvent::TimeUpdate);
                    }
                }
            }))
        }
    });

    // The host's engine plays the song and tells the player what it does;
    // the player's own handlers do the rest, as they do for an element's
    // events. A song handing over stops following it, since the host is on
    // the next one by then.
    let following = use_hook(|| Rc::new(Cell::new(true)));
    following.set(current);
    // A song mounted ahead that has become the playing one starts, if the
    // end of the song before did not start it already: its playback was
    // still negotiating then, or the listener skipped to it (ADR 0161).
    let was_next = use_hook(|| Rc::new(Cell::new(slot.is_next())));
    if was_next.get() && !slot.is_next() {
        was_next.set(false);
        spawn(async move {
            // After the render that hands this element the playing id, so
            // the ended song's element is gone and never replayed.
            platform::sleep_ms(0).await;
            let state = io.peek().state(VIDEO_ID);
            let start = state.paused && state.position_ms == 0;
            platform::info(&format!(
                "pharos: gapless promoted item={playing_id} paused={} at_ms={} start={start}",
                state.paused, state.position_ms
            ));
            if start {
                // Mounted ahead with the volume of that moment; the listener
                // may have changed it since (a natural end copies it over).
                restore_volume(VIDEO_ID, last_volume());
                io.peek().play(VIDEO_ID);
            }
        });
    }
    use_future({
        let (ticks, following) = (Rc::clone(&ticks), Rc::clone(&following));
        move || {
            let (ticks, following) = (Rc::clone(&ticks), Rc::clone(&following));
            async move {
                let Some(music) = io.read().music().cloned() else {
                    return;
                };
                let mut rx = music.receiver();
                let mut follow = Follow::after(&rx.borrow());
                loop {
                    let snapshot = rx.borrow_and_update().clone();
                    if following.get() {
                        for step in follow.step(playing_id, &snapshot) {
                            match step {
                                Step::Event(event) => {
                                    if let Some(on_media) = ticks.on_media.borrow_mut().as_mut() {
                                        on_media(event);
                                    }
                                }
                                Step::Moved(to) => {
                                    platform::info(&format!(
                                        "pharos: host moved item={playing_id} to={to}"
                                    ));
                                    host_moved(to);
                                }
                                Step::Failed(reason) => {
                                    platform::info(&format!(
                                        "pharos: host play verdict=failed reason={reason} item={playing_id}"
                                    ));
                                    fatal.send(Fatal {
                                        reason,
                                        kind: FailureKind::Unplayable,
                                    });
                                }
                            }
                        }
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    // The host plays what it was last given: when the queue changes under it
    // (a song moved, removed, shuffled, or the album's rest read in), it is
    // given the new one.
    use_effect({
        let following = Rc::clone(&following);
        move || {
            let upcoming = host_upcoming(queue, playing_id, mounted_at);
            if !following.get() {
                return;
            }
            let Some(music) = io.read().music().cloned() else {
                return;
            };
            if music_bridge::needs_resync(&music.snapshot(), playing_id, &upcoming) {
                platform::info(&format!(
                    "pharos: host queue resync item={playing_id} upcoming={}",
                    upcoming.len()
                ));
                music.resync(playing_id, &upcoming);
            }
        }
    });

    let on_control = {
        let p = Rc::clone(&p);
        let session = session.clone();
        let watch = watch.clone();
        let (retiring, fade_in_cancel) = (Rc::clone(&retiring), Rc::clone(&fade_in_cancel));
        let (together, starting) = (together.clone(), Rc::clone(&starting));
        let invite_link = invite.clone();
        let group_id = group.id.clone().filter(|_| group.active);
        let (advance, up_next_to) = (advance.clone(), Rc::clone(&up_next_to));
        let resume = Rc::clone(&resume);
        move |control: Control| {
            if retiring.get() {
                return;
            }
            // Every control is the viewer's: someone is there (051 FR-202).
            // A hover is the pointer moving over the seek bar, not a press,
            // and does not count (ADR 0168).
            let pressed = !matches!(control, Control::Hover(..));
            let unattended_before = unattended.map_or(0, |u| u.count());
            if let (Some(u), true) = (unattended, pressed) {
                u.input("control");
            }
            // Any other control while it asks answers it (ADR 0168), also
            // while the question shows before the hold.
            let held = *up_next_hold.peek();
            let shown = *asking_shown.peek();
            if pressed
                && (held == Some(super::unattended::UpNextMode::Asking)
                    || (held.is_none() && shown))
                && !matches!(control, Control::KeepWatching | Control::StopWatching)
            {
                super::unattended::report(
                    super::unattended::Outcome::Answered,
                    playing_id,
                    unattended_before,
                    "answer=input",
                );
                up_next_hold.set(Some(super::unattended::UpNextMode::Waiting));
            }
            // A menu pick as the primary's stream, which the group names
            // (ADR-0089); one the primary lacks stays on this player.
            let to_group = |kind: activity::TrackKind, own: u32| {
                let mapped = p.track_map.to_primary(kind, own);
                if mapped.is_none() {
                    platform::info(&format!(
                        "pharos: group tracks unmapped kind={kind:?} index={own} version={:?} dir=send",
                        p.version
                    ));
                }
                mapped
            };
            // In a group the viewer's play, pause and seek are the group's.
            let mut seek = |ms: u64| {
                watch.0.borrow_mut().seeking(now_ms_u64());
                if !session().is_some_and(|s| s.seek(ms)) {
                    // A group's seek is the group's to wait on; this one is
                    // the viewer's, with a way back if it is slow (B1196).
                    let earlier = *seek_wait.peek();
                    let at = *position.peek();
                    seek_wait.set(Some(SeekWait::begin(earlier, at, ms, now_ms_u64())));
                    io.read().seek_ms(VIDEO_ID, ms);
                }
            };
            let state = *media.peek();
            let total = match state.duration_ms {
                0 => p.detail.item.runtime_ms,
                d => d,
            };
            match control {
                Control::TogglePlay => {
                    // A group's play waits on the group, and a first play
                    // on a load; neither is a resume of a paused song.
                    let state = io.read().state(VIDEO_ID);
                    let in_group = session().is_some_and(|s| s.drives());
                    let resuming = (state.paused
                        && state.position_ms > 0
                        && !in_group
                        && io.read().music().is_none())
                    .then(|| {
                        let item = match p.kind {
                            ItemKind::Audio => ResumeItem::Music,
                            _ => ResumeItem::Video,
                        };
                        start_resume(VIDEO_ID, item, &resume)
                    });
                    // Read before the group acts: the browser's own flag
                    // lifts on pointerdown, before this click arrives.
                    let refused = *autoplay_refused.peek();
                    if !session().is_some_and(|s| s.toggle_play()) {
                        match io.read().music() {
                            Some(m) => m.toggle(playing_id, &upcoming_ids(queue)),
                            None => platform::toggle_play(VIDEO_ID),
                        }
                    } else if refused {
                        // The group's unpause lands after this gesture ends,
                        // and some browsers (WebKit) only let a play() made
                        // inside the gesture through; start the local player
                        // now (038 FR-407, V1223).
                        io.read().play(VIDEO_ID);
                    }
                    if let Some(n) = resuming {
                        spawn(watch_resume(VIDEO_ID, Rc::clone(&resume), n));
                    }
                }
                // An unknown length (0) clamps nothing rather than everything.
                Control::Seek(ms) if total > 0 => seek(ms.min(total)),
                Control::Seek(ms) => seek(ms),
                Control::Hover(x) => hover_ms
                    .set(x.and_then(|x| position_at(x, platform::element_width(SEEK_ID), total))),
                // Without a volume control the device's own volume rules, and
                // the host's engine has no volume of its own.
                Control::Volume { .. } if !platform::owns_volume() => {}
                Control::Volume { volume, muted } => {
                    fade_in_cancel.set(true);
                    if let Some(music) = io.read().music() {
                        music.set_volume(volume, muted);
                    } else {
                        platform::set_volume(VIDEO_ID, volume, muted);
                    }
                    remember_volume(volume, muted);
                }
                Control::Fullscreen => platform::toggle_fullscreen(),
                Control::SubtitleSize(size) => {
                    if let Err(e) = set_subtitle_size(size) {
                        platform::warn(&format!("pharos: subtitle_size not kept error={e}"));
                    }
                    sub_size.set(size);
                }
                Control::FlagLyrics(reason) => {
                    flag_lyrics(ctx, lyrics_flag, p.detail.item.id, reason);
                }
                Control::SubtitleLook(look) => {
                    if let Err(e) = set_subtitle_look(look) {
                        platform::warn(&format!("pharos: subtitle_look not kept error={e}"));
                    }
                }
                Control::ViewMode(mode) => {
                    store_view_mode(mode);
                    view_mode.set(mode);
                }
                Control::Quality(bps) => on_quality_pick.call(Some(bps)),
                Control::SubtitleDelay(ms) => {
                    platform::info(&format!(
                        "pharos: subtitle delay from={} ms to={ms} ms",
                        *subtitle_delay.peek()
                    ));
                    subtitle_delay.set(ms);
                    platform::set_subtitle_delay(VIDEO_ID, ms);
                }
                Control::Speed(rate) => {
                    if session().is_some_and(|s| s.drives()) {
                        platform::info(&format!(
                            "pharos: speed unchanged to={rate} reason=in_group"
                        ));
                    } else {
                        platform::info(&format!("pharos: speed from={} to={rate}", *speed.peek()));
                        speed.set(rate);
                        LAST_SPEED.with(|s| s.set(rate));
                        platform::set_speed(VIDEO_ID, rate);
                    }
                }
                Control::Version(i) => {
                    if let Some(v) = p.detail.versions.get(i) {
                        on_version.call(v.id.clone());
                    }
                }
                Control::ResetAutoQuality => on_quality_pick.call(None),
                Control::PictureInPicture => platform::toggle_pip(VIDEO_ID),
                // The next-episode button while the card counts is Play now.
                Control::Play(id)
                    if Some(id) == up_next_to.get()
                        && matches!(*up_next_step.peek(), UpNextStep::Counting { .. }) =>
                {
                    platform::info(&format!("pharos: up next: playing {id} (next button)"));
                    advance(id);
                }
                // In place of this episode, so Back leaves the show rather than
                // replaying every episode watched. On the group's player it
                // moves the group, whose item brings this member too (014 US9).
                Control::Play(id) => {
                    if !session().is_some_and(|s| s.move_to(id, 0)) {
                        if near.previous == Some(id) {
                            turn::going_back();
                        }
                        go(id);
                    }
                }
                Control::PlayNext => {
                    if let Some(next) = up_next_to.get() {
                        platform::info(&format!("pharos: up next: playing {next} (play now)"));
                        advance(next);
                    }
                }
                Control::ReturnFromSeek(ms) => {
                    platform::info(&format!("pharos: seek wait: going back to={ms}"));
                    seek_wait.set(None);
                    watch.0.borrow_mut().seeking(now_ms_u64());
                    io.read().seek_ms(VIDEO_ID, ms);
                }
                Control::KeepWatching => {
                    use super::unattended::{report, Outcome};
                    report(
                        Outcome::Answered,
                        playing_id,
                        unattended_before,
                        "answer=keep",
                    );
                    up_next_hold.set(None);
                    if let Some(next) = up_next_to.get() {
                        platform::info(&format!("pharos: up next: playing {next} (keep watching)"));
                        advance(next);
                    }
                }
                Control::StopWatching => {
                    use super::unattended::{report, Outcome};
                    report(
                        Outcome::Answered,
                        playing_id,
                        unattended_before,
                        "answer=stop",
                    );
                    up_next_hold.set(None);
                    stop_unwatched(
                        io,
                        stage,
                        nav,
                        stop_answered.clone(),
                        playing_id,
                        "still_watching_stop",
                    );
                }
                Control::Sleep(choice) => {
                    if let Some(timer) = sleep_timer {
                        timer.choose(choice, playing_id, "player");
                    }
                }
                Control::CancelNext => {
                    let shared = session().is_some_and(|s| s.hold_next());
                    platform::info(&format!(
                        "pharos: up next: cancelled reason=viewer shared={shared}"
                    ));
                    up_next.write().cancel();
                    up_next_step.set(UpNextStep::Hidden);
                }
                // Start a group on what plays, where it is now: the video on
                // the stage is the session's from the start, so it plays on.
                Control::StartTogether => {
                    let Some(api) = ctx.api.peek().clone() else {
                        return;
                    };
                    if starting.replace(true) {
                        return;
                    }
                    let id = p.detail.item.id;
                    let session = together.session(&api);
                    let from_ms = io.read().position_ms(VIDEO_ID);
                    let mut group_error = together.error;
                    group_error.set(None);
                    platform::info(&format!(
                        "pharos: group create item={id} from_ms={from_ms} reason=player"
                    ));
                    let starting = Rc::clone(&starting);
                    let (mut invite_for, mut note) = (invite_for, invite_note);
                    spawn_forever(async move {
                        match session.create(id, from_ms, GroupStart::Player).await {
                            Ok(made) => {
                                note.set(None);
                                invite_for.set(Some(made.id));
                            }
                            Err(e) => {
                                platform::warn(&format!(
                                    "pharos: group create failed item={id} reason=player error={}",
                                    e.0
                                ));
                                group_error.set(Some(e.0));
                            }
                        }
                        starting.set(false);
                    });
                }
                Control::ShowQueue(open) => {
                    let Some(VideoQueueCtx(q, mut shown)) = video_queue else {
                        return;
                    };
                    shown.set(open);
                    platform::info(&format!(
                        "pharos: video queue shown={open} upcoming={}",
                        q.peek().upcoming().len()
                    ));
                }
                Control::Queue(action) => {
                    let Some(VideoQueueCtx(mut q, _)) = video_queue else {
                        return;
                    };
                    let play = match action {
                        QueueAction::Play(key) => q
                            .peek()
                            .upcoming()
                            .iter()
                            .find(|e| e.key == key)
                            .map(|e| e.id),
                        _ => None,
                    };
                    q.write().apply(action, seed());
                    platform::info(&format!(
                        "pharos: video queue action={} upcoming={}",
                        action.label(),
                        q.peek().upcoming().len()
                    ));
                    if let Some(id) = play {
                        go(id);
                    }
                }
                Control::React(reaction) => {
                    let sent = session().is_some_and(|s| s.react(reaction));
                    platform::info(&format!(
                        "pharos: group reaction sent={sent} reaction={}",
                        super::together::reaction_label(reaction)
                    ));
                }
                Control::ShowInvite(open) => {
                    let (mut invite_for, mut note) = (invite_for, invite_note);
                    note.set(None);
                    // Every close drops the guest link, and a mint still on
                    // its way with it (CodeRabbit 5079662552).
                    if !open {
                        on_guest.call(together_view::GuestAction::Dismiss);
                    }
                    invite_for.set(if open { group_id.clone() } else { None });
                }
                Control::CopyLinkAt(at) => {
                    let url =
                        super::watch_link::link(&platform::link_origin(), p.detail.item.id, at);
                    spawn(async move {
                        let copied = platform::copy_text(&url).await;
                        platform::info(&format!(
                            "pharos: link copy scope=player at_ms={at} copied={copied}"
                        ));
                        on_notice.call(
                            if copied {
                                "Link copied"
                            } else {
                                "Could not copy the link"
                            }
                            .to_owned(),
                        );
                    });
                }
                Control::SendInvite => {
                    let Some(url) = invite_link.clone() else {
                        return;
                    };
                    let mut note = invite_note;
                    spawn(async move {
                        // First, before any other wait: the share sheet needs
                        // the click's activation.
                        let shared = if platform::can_share() {
                            Some(platform::share_link(&url).await)
                        } else {
                            None
                        };
                        let copied = match &shared {
                            Some(s) if !s.falls_back() => None,
                            _ => Some(platform::copy_text(&url).await),
                        };
                        platform::info(&together_view::invite_send_log(shared.as_ref(), copied));
                        if copied == Some(false) {
                            platform::select_field(INVITE_LINK_ID);
                        }
                        note.set(
                            together_view::invite_note(shared.as_ref(), copied).map(str::to_owned),
                        );
                    });
                }
                // History first, so a song from a mix or the queue goes back
                // to what played; the album's previous track when there is none.
                Control::Previous => {
                    if queued && queue.peek().stepping_back() {
                        platform::info("pharos: previous ignored reason=stepping_back");
                        return;
                    }
                    let (to, reason) = if state.position_ms > RESTART_AFTER_MS {
                        (None, "past_start")
                    } else if let Some(to) = queued
                        .then(|| {
                            let mut queue = queue;
                            let back = queue.write().back(Track::from(&p.detail.item));
                            back
                        })
                        .flatten()
                    {
                        (Some(to), "history")
                    } else if let Some(to) = near.previous {
                        (Some(to), "album")
                    } else {
                        (None, "nothing_before")
                    };
                    platform::info(&format!(
                        "pharos: previous at_ms={} to={} reason={reason}",
                        state.position_ms,
                        to.map_or_else(|| "restart".to_owned(), |id| id.to_string())
                    ));
                    match to {
                        Some(id) => {
                            turn::going_back();
                            go(id);
                        }
                        None => seek(0),
                    }
                }
                // Leaving the watch page shrinks the player (spec 020).
                Control::Back => leave_player(nav),
                Control::Shrink => {
                    // A copy, so the handler stays `Fn`.
                    let mut stage = stage;
                    let compact = stage.peek().compact;
                    stage.write().show(compact);
                    platform::info(&format!(
                        "pharos: stage view={} item={playing_id} reason=button",
                        compact.label()
                    ));
                    if !platform::go_back() {
                        nav.0.call(Route::Home);
                    }
                }
                Control::Audio(index) => {
                    if let Some(series) = show_tracks::show_of(&p.detail) {
                        let tracks = &p.detail.audio_tracks;
                        show_tracks::keep(series, |s| show_tracks::chose_audio(s, tracks, index));
                    }
                    let Some(index) = track_follow::audio_pick_here(p.audio, index, |index| {
                        to_group(activity::TrackKind::Audio, index)
                            .is_some_and(|i| session().is_some_and(|s| s.pick_audio(i)))
                    }) else {
                        return;
                    };
                    on_notice.call(track_notice(true));
                    on_renegotiate.call(TrackPicks {
                        audio: TrackChoice::Index(index),
                        subtitle: choice(*subtitle.peek()),
                    });
                }
                Control::Subtitle(to) => {
                    if let Some(series) = show_tracks::show_of(&p.detail) {
                        let tracks = &p.detail.subtitle_tracks;
                        show_tracks::keep(series, |s| show_tracks::chose_subtitle(s, tracks, to));
                    }
                    let here = track_follow::subtitle_pick_here(*subtitle.peek(), to, |to| {
                        let to = match to {
                            None => Some(None),
                            Some(i) => to_group(activity::TrackKind::Subtitles, i).map(Some),
                        };
                        to.is_some_and(|to| session().is_some_and(|s| s.pick_subtitle(to)))
                    });
                    if !here {
                        return;
                    }
                    let track =
                        to.and_then(|i| p.detail.subtitle_tracks.iter().find(|t| t.index == i));
                    match subtitle_switch(p.burned(), track) {
                        SubtitleSwitch::InPlace => {
                            switched.set(Some(choice(to)));
                            subtitle.set(to);
                        }
                        SubtitleSwitch::Renegotiate => {
                            on_notice.call(track_notice(false));
                            on_renegotiate.call(TrackPicks {
                                audio: p.audio.map_or(TrackChoice::Default, TrackChoice::Index),
                                subtitle: choice(to),
                            });
                        }
                    }
                }
            }
        }
    };

    // "Still watching?" unanswered for STILL_WATCHING_WAIT_MS from where Up
    // next would have played on: stop (051 FR-203). Each hold is its own
    // wait, so an answer and a new question do not share one.
    let still_wait = use_hook(|| Rc::new(Cell::new(0_u32)));
    use_effect({
        let (still_wait, stop) = (Rc::clone(&still_wait), stop_waited);
        move || {
            use super::unattended::{report, Outcome, UpNextMode, STILL_WATCHING_WAIT_MS};
            let run = still_wait.get().wrapping_add(1);
            still_wait.set(run);
            if up_next_hold() != Some(UpNextMode::Asking) {
                return;
            }
            let (still_wait, stop) = (Rc::clone(&still_wait), stop.clone());
            spawn(async move {
                platform::sleep_ms(STILL_WATCHING_WAIT_MS).await;
                let count = unattended.map_or(0, |u| u.count());
                // A key or press on the player since (it resets the count
                // without a media event) is an answer too.
                if still_wait.get() != run
                    || *up_next_hold.peek() != Some(UpNextMode::Asking)
                    || !super::unattended::asks(count, false)
                {
                    return;
                }
                report(
                    Outcome::TimedOut,
                    playing_id,
                    count,
                    &format!("waited_ms={STILL_WATCHING_WAIT_MS}"),
                );
                up_next_hold.set(None);
                stop_unwatched(io, stage, nav, stop, playing_id, "still_watching_timeout");
            });
        }
    });
    // A minute sleep timer, waited out by the player on show; the next
    // episode's or song's player takes the rest of the wait over (051
    // FR-204). One that ran out with nothing playing is dropped, not fired.
    use_effect({
        let together = together.clone();
        move || {
            let Some(timer) = sleep_timer else {
                return;
            };
            let Some(set) = timer.0() else {
                return;
            };
            if !current {
                return;
            }
            let Some(left) = set.left_ms(platform::wall_clock_ms()) else {
                return;
            };
            if left == 0 {
                platform::info(&format!(
                    "pharos: ui_action sleep_timer lapsed={} item={playing_id}",
                    set.token()
                ));
                let mut slot = timer.0;
                slot.set(None);
                return;
            }
            let together = together.clone();
            spawn(async move {
                platform::sleep_ms(u32::try_from(left).unwrap_or(u32::MAX)).await;
                if *timer.0.peek() != Some(set) {
                    return;
                }
                timer.fired(set, playing_id, io.read().position_ms(VIDEO_ID));
                let group = together.current().filter(|s| s.drives());
                fade_and_pause(io, group).await;
            });
        }
    });
    // "End of this song" holds the queue at this song's end as an
    // audiobook's timer does; armed here only while it is this song's.
    let sleep_armed = use_hook(|| Rc::new(Cell::new(false)));
    use_effect({
        let (book_stop, sleep_armed) = (book_stop.clone(), Rc::clone(&sleep_armed));
        move || {
            let ends = sleep_timer
                .and_then(|t| t.0())
                .is_some_and(|set| set.ends_with(playing_id));
            if !audio || !current {
                return;
            }
            if ends {
                book_stop.arm(true);
            } else if sleep_armed.get() {
                book_stop.arm(false);
            }
            sleep_armed.set(ends);
        }
    });

    // The player on show answers track skips from anywhere in the page
    // (B562): a song's previous goes through `Control::Previous` like its
    // button, an episode's to the one before, and next is what the button
    // plays.
    let skips = use_context::<TrackSkipCtx>();
    let skip_owner = use_hook(|| {
        let mut target = skips.0.borrow_mut();
        target.issued += 1;
        target.issued
    });
    if !slot.hidden() {
        let previous = near.previous;
        let mut on_control = on_control.clone();
        let on_skip = move |skip: Skip, source: &'static str| {
            let control = match skip {
                Skip::Previous if audio => Some(Control::Previous),
                Skip::Previous => previous.map(Control::Play),
                Skip::Next => next.map(Control::Play),
            };
            let to = match control {
                Some(Control::Play(id)) => id.to_string(),
                Some(_) => "song_previous".to_owned(),
                None => "none".to_owned(),
            };
            platform::info(&format!(
                "pharos: track skip dir={} source={source} item={playing_id} to={to}",
                skip.label()
            ));
            control.map(&mut on_control).is_some()
        };
        {
            let mut target = skips.0.borrow_mut();
            target.owner = skip_owner;
            target.on_skip = Some(Box::new(on_skip));
        }
        platform::offer_track_skips(audio || previous.is_some(), next.is_some());
    } else {
        // Handing over or waiting: this player no longer answers.
        release_track_skips(&skips, skip_owner);
    }
    use_drop({
        let skips = skips.clone();
        move || release_track_skips(&skips, skip_owner)
    });
    let me = account.and_then(|a| a.me().map(|m| (m.id, m.name)));
    let members_waiting: Vec<String> = match me {
        Some((id, name)) if group.drives(playing_id) => group
            .members
            .iter()
            .filter(|m| m.buffering && m.id != id && m.name != name)
            .map(|m| m.name.clone())
            .collect(),
        _ => Vec::new(),
    };
    // The group can pause a ready player while another member loads; that
    // is a wait too, and says whom it is for (038 FR-401). Only while paused:
    // a member catching up behind a player that still plays is not a wait.
    let rest = media_rest();
    let waiting =
        (rest.loading || (rest.paused && !members_waiting.is_empty())) && failed().is_none();
    let wait_caption = if waiting {
        let facts = super::wait::WaitFacts {
            started: started(),
            seeking_to: seek_wait().map(|w| w.to_ms),
            hint: queue_hint(),
            members_waiting: &members_waiting,
        };
        let cause = super::wait::cause(&facts);
        let caption = cause.caption();
        // The decision line, once per caption a wait shows.
        if *wait_logged.borrow() != caption {
            platform::info(&super::wait::line(&playing_id.to_string(), &cause, &facts));
            caption.clone_into(&mut wait_logged.borrow_mut());
        }
        caption
    } else {
        wait_logged.borrow_mut().clear();
        String::new()
    };
    let controls = Controls {
        media: MediaState {
            loading: waiting,
            ..media_rest()
        },
        wait_caption,
        tap_to_start: autoplay_refused(),
        runtime_ms: p.detail.item.runtime_ms,
        chapters: p.detail.chapters.clone(),
        segments: p.detail.segments.clone(),
        damage: p.detail.damage.clone(),
        preview: preview_set(&p.detail.trickplay).cloned(),
        hover_ms: hover_ms(),
        audio: p.detail.audio_tracks.clone(),
        // A retimed track's URL carries its generation, so the browser's own
        // `<track>` (drawn if the Rust renderer fails) fetches it again too.
        subtitles: offered_subtitles(&p.detail.subtitle_tracks, effects())
            .into_iter()
            .map(|mut t| {
                let generation = shown_generation(&timing.read(), Some(t.index));
                t.vtt_url = t.vtt_url.map(|u| with_generation(&u, &generation));
                t
            })
            .collect(),
        audio_pick: p.audio,
        subtitle_pick: subtitle(),
        subtitle_timing: timing_state(),
        previous: near.previous,
        next,
        seek_card: seek_wait()
            .filter(|_| media_rest().loading && failed().is_none())
            .and_then(|w| {
                let unindexed = p
                    .detail
                    .damage
                    .as_ref()
                    .is_some_and(|d| d.verdict == "unindexed");
                w.card(seek_tick(), unindexed)
            }),
        up_next: match (
            match (up_next_step(), up_next_hold()) {
                // Held past where it would have played on: the card stays,
                // with nothing left to count.
                (UpNextStep::Go, Some(_)) => UpNextStep::Counting {
                    left_ms: 0,
                    of_ms: 1,
                    due_ms: 0,
                },
                (step, _) => step,
            },
            upcoming.as_ref(),
        ) {
            (
                UpNextStep::Counting {
                    left_ms,
                    of_ms,
                    due_ms,
                },
                next,
            ) => {
                // Only the card's own item: a group's next is not the queue's.
                let next = next.filter(|n| Some(n.id) == up_next_to.get());
                let mut card = UpNextCard::of(next, left_ms, of_ms);
                card.due_ms = due_ms;
                card.paused = media_rest().paused;
                if next.is_none() && p.kind != ItemKind::Episode {
                    "Next".clone_into(&mut card.name);
                }
                let credits = up_next_at(
                    &p.detail.segments,
                    total_ms(&media_rest(), p.detail.item.runtime_ms),
                )
                .is_some_and(|from| from.credits);
                card.pill = up_next_pill(credits, left_ms);
                // Read, not peeked: an input that resets the count turns a
                // question back into a countdown at once (051 FR-202).
                let count = unattended.map_or(0, |u| (u.0)());
                let in_group = session().is_some_and(|s| s.drives());
                let auto = in_group || next_auto.is_none_or(|n| (n.0)().unwrap_or(true));
                let asks_now = auto && super::unattended::asks(count, in_group);
                card.mode = match up_next_hold() {
                    // Answered by a press on the player: it waits for them.
                    Some(super::unattended::UpNextMode::Asking) if !asks_now => {
                        super::unattended::UpNextMode::Waiting
                    }
                    Some(held) => held,
                    // Shown asking over the credits and answered by a press:
                    // it waits too, rather than count down again.
                    None if asking_shown() && !asks_now => super::unattended::UpNextMode::Waiting,
                    None => super::unattended::UpNextMode::of(auto, asks_now),
                };
                // The decision line, once per way it is shown (038 FR-405/406).
                let mode = match (view, card.pill) {
                    (View::Full, true) => "pill",
                    (View::Full, false) => "card",
                    _ => "line",
                };
                if up_next_mode.get() != Some(mode) {
                    up_next_mode.set(Some(mode));
                    platform::info(&format!(
                        "pharos: up next: shown item={playing_id} mode={mode} credits={credits} left_ms={left_ms} of_ms={of_ms}"
                    ));
                }
                Some(card)
            }
            _ => {
                up_next_mode.set(None);
                None
            }
        },
        live_position: Some(position),
        live_buffered: Some(buffered),
        subtitle_size: sub_size(),
        subtitle_look: SUBTITLE_LOOK(),
        packing: versions::playing_stereo(&p.detail.versions, &p.version),
        // A burned subtitle or the browser's own cues may sit in a letterbox
        // bar, so those stay (V977, B1215).
        picture: versions::playing_picture(&p.detail.versions, &p.version)
            .map(|crop| {
                let text_picked = subtitle().is_some_and(|i| {
                    p.detail
                        .subtitle_tracks
                        .iter()
                        .any(|t| t.index == i && t.vtt_url.is_some() && t.images_url.is_none())
                });
                let cues = cues_in_video(text_picked, styled_ready(), rust_state());
                let kept = rows_kept_for(p.burned(), cues);
                if crop_rows_kept.get() != Some(kept) {
                    crop_rows_kept.set(Some(kept));
                    platform::info(&format!(
                        "pharos: picture crop item={playing_id} rows_kept={}",
                        kept.unwrap_or("no")
                    ));
                }
                if kept.is_some() {
                    crop.keeping_rows()
                } else {
                    crop
                }
            })
            .filter(|crop| crop.crops()),
        view_mode: view_mode(),
        vr: vr().unwrap_or(false),
        versions: p
            .detail
            .versions
            .iter()
            .map(|v| (v.id.clone(), versions::version_label(v)))
            .collect(),
        version: p.version.clone(),
        speed: speed(),
        subtitle_delay_ms: subtitle_delay(),
        // An "End of this episode" set on another item is not this one's.
        sleep: sleep_timer
            .and_then(|t| t.0())
            .filter(|set| !set.stale_on(playing_id)),
        sleep_word: super::unattended::item_word(p.kind == ItemKind::Episode, audio),
        quality: QualityView {
            manual: manual_cap,
            auto: auto_cap,
            method: p.method.clone(),
        },
    };
    let on_leave = {
        let session = session.clone();
        let id = group.id.clone().filter(|_| group.active);
        let mut left_group = left_group;
        let leaving = Rc::clone(&leaving);
        move |()| {
            if let Some(session) = session() {
                left_group.set(id.clone());
                let left = async move { session.leave().await }.boxed_local().shared();
                *leaving.borrow_mut() = Some(left.clone());
                spawn(left);
            }
        }
    };
    let on_undo_leave = {
        let together = together.clone();
        let mut left_group = left_group;
        let leaving = Rc::clone(&leaving);
        move |()| {
            let Some(id) = left_group.take() else {
                return;
            };
            let Some(api) = ctx.api.peek().clone() else {
                return;
            };
            let session = together.session(&api);
            let mut note = together.note;
            note.set(None);
            platform::info(&format!("pharos: group leave undo group={id}"));
            let left = leaving.borrow_mut().take();
            spawn_forever(async move {
                if let Some(left) = left {
                    left.await;
                }
                match session.join(&id).await {
                    Ok(_) => platform::info(&format!(
                        "pharos: group leave undone group={id} outcome=rejoined"
                    )),
                    Err(e) => {
                        platform::warn(&format!(
                            "pharos: group leave undo failed group={id} error={}",
                            e.0
                        ));
                        note.set(Some(super::group_app::rejoin_failure(&e.0)));
                    }
                }
            });
        }
    };
    let notes = NotesView {
        connection: connection_lost.then(|| CONNECTION_LOST.to_owned()),
        wait: wait_pill,
        status: group_status.filter(|_| status_shown),
        undo: undo_shown,
    };
    let on_own_tracks = {
        let session = session.clone();
        move |own: bool| {
            if let Some(session) = session() {
                session.follow_tracks(!own);
            }
        }
    };
    let compact = view != View::Full;
    // The queue docked beside the compact player (B900/V852), shared by the
    // stage's players so a song handing over keeps it open.
    let own_dock = use_signal(|| false);
    let mut dock = try_use_context::<QueueDock>().map_or(own_dock, |d| d.0);
    // Exactly one slot is in sight: the playing one, or the outgoing one
    // while the next is negotiated. Only it docks a queue.
    let in_sight = matches!(
        slot,
        Slot::Current { waiting: false, .. } | Slot::Outgoing(Handoff { ready: false, .. })
    );
    // Which side the floating window is on, so the dock takes the other.
    let window_right = use_memo(move || stage.read().spot.x > 0.5)();
    // And which half, so the dock keeps to the same edge (the top holds the
    // page's navigation).
    let window_low = use_memo(move || stage.read().spot.y > 0.5)();
    let on_queue = EventHandler::new(move |action: QueueAction| {
        // In a group the group picks the song.
        if matches!(action, QueueAction::Play(_)) && !queued {
            platform::info("pharos: queue action=play refused reason=group");
            return;
        }
        let play = match action {
            QueueAction::Play(key) => queue
                .peek()
                .upcoming()
                .iter()
                .find(|e| e.key == key)
                .map(|e| e.id),
            _ => None,
        };
        queue.write().apply(action, seed());
        platform::info(&format!(
            "pharos: queue action={} upcoming={}",
            action.label(),
            queue.peek().upcoming().len()
        ));
        if let Some(id) = play {
            go(id);
        }
    });
    let on_action = {
        let mut on_control = on_control.clone();
        move |action: StageAction| {
            let mut stage = stage;
            match action {
                StageAction::Player(control) => on_control(control),
                StageAction::Show(View::Full) => {
                    stage.write().show(View::Full);
                    platform::info(&format!(
                        "pharos: stage view=full item={playing_id} reason=button"
                    ));
                    nav.0.call(Route::Watch(playing_id));
                }
                StageAction::Show(to) => {
                    stage.write().show(to);
                    platform::info(&format!(
                        "pharos: stage view={} item={playing_id} reason=button",
                        to.label()
                    ));
                }
                StageAction::Close => {
                    stage.write().close();
                    platform::info(&format!(
                        "pharos: stage view=closed item={playing_id} reason=close"
                    ));
                }
                StageAction::Place(to) => stage.write().place(to),
                StageAction::Keep => stage.peek().keep_spot(),
                StageAction::Queue => {
                    let open = !*dock.peek();
                    dock.set(open);
                    super::listen::store_dock(open);
                    platform::info(&super::stage::dock_line(
                        open,
                        view,
                        queue.peek().upcoming().len(),
                    ));
                }
            }
        }
    };
    // Handing over: report this song done and stop it, at once on a cut or
    // as it fades out under the next. A fade waits for the next song's
    // playback to be negotiated, so the two overlap and the old one plays on
    // at full volume meanwhile. Once, as the slot changes.
    if let Slot::Outgoing(handoff) = slot {
        if (handoff.fade_ms == 0 || handoff.ready) && !retiring.replace(true) {
            fade_in_cancel.set(true);
            let (stop, last_ms) = (retire_stop, Rc::clone(&last_ms.0));
            let mut stage = stage;
            let runtime_ms = p.detail.item.runtime_ms;
            spawn(async move {
                let state = io.read().state(OUTGOING_ID);
                if handoff.fade_ms > 0 {
                    // It plays out under the next song, so it counts as heard.
                    last_ms.set(match state.duration_ms {
                        0 => runtime_ms,
                        d => d,
                    });
                }
                stop();
                if handoff.fade_ms == 0 {
                    io.read().pause(OUTGOING_ID);
                    return;
                }
                let never = Rc::new(Cell::new(false));
                fade(OUTGOING_ID, state.volume, 0.0, handoff.fade_ms, never).await;
                io.read().pause(OUTGOING_ID);
                platform::info(&format!(
                    "pharos: crossfade out item={playing_id} fade_ms={}",
                    handoff.fade_ms
                ));
                stage.write().faded(handoff.from_play);
            });
        }
    }
    let retry_audio = p.audio;
    let heading = super::views::watch_heading(&p.detail.item);
    rsx! {
        if compact {
            StageBar {
                view,
                title: p.title.clone(),
                image: p.image.clone(),
                media: media_rest(),
                live_position: Some(position),
                runtime_ms: p.detail.item.runtime_ms,
                pip: p.kind != ItemKind::Audio && platform::pip_supported(),
                previous: near.previous,
                next,
                error: failed().map(|f| f.line()).or_else(|| group.ended.clone()),
                on_action,
                queue: audio.then(|| QueueButton {
                    count: queue.read().upcoming().len(),
                    open: dock(),
                }),
                // Only a countdown has seconds to show; a card that waits or
                // asks stays on the full player.
                up_next_in: controls
                    .up_next
                    .as_ref()
                    .filter(|card| card.mode == super::unattended::UpNextMode::Counting)
                    .map(|card| card.seconds),
            }
            // Only the slot in sight: a song handing over shows one queue.
            if audio && dock() && in_sight {
                div {
                    class: "pharos-queue-dock",
                    "data-view": view.label(),
                    "data-side": if view == View::Floating && window_right { "left" } else { "right" },
                    "data-edge": if view == View::Floating && window_low { "bottom" } else { "top" },
                    QueuePanel {
                        queue: queue.read().upcoming().to_vec(),
                        shuffled: queue.read().shuffled(),
                        on_queue,
                        playing: queued.then_some(playing_id),
                        audiobook: p.detail.item.audiobook,
                        // The panel's arrows stay inside it, so Escape (the
                        // TV's Back) is the way out (B1508).
                        on_escape: move |()| {
                            dock.set(false);
                            super::listen::store_dock(false);
                            platform::info(&super::stage::dock_line(
                                false,
                                view,
                                queue.peek().upcoming().len(),
                            ));
                            platform::focus_by_id(super::stage::STAGE_QUEUE_ID);
                        },
                    }
                }
            }
        } else {
            if let Some(failure) = failed() {
                PlaybackFailure {
                    failure: failure.clone(),
                    on_report: move |()| report_failure(&failure),
                    on_retry: {
                        let last_ms = Rc::clone(&last_ms.0);
                        move |()| {
                            platform::info(&format!(
                                "pharos: playback retry item={playing_id} at_ms={}",
                                last_ms.get()
                            ));
                            on_renegotiate.call(TrackPicks {
                                audio: retry_audio.map_or(TrackChoice::Default, TrackChoice::Index),
                                subtitle: choice(*subtitle.peek()),
                            });
                        }
                    },
                    on_back: move |()| leave_player(nav),
                    // The renegotiation carries on from where `last_ms` says,
                    // as Try again does; the element that broke cannot seek.
                    on_skip: {
                        let (last_ms, broke_at) = (Rc::clone(&last_ms.0), Rc::clone(&broke_at));
                        let was_paused = was_paused.clone();
                        let version = p.version.clone();
                        move |to_ms: u64| {
                            let from_ms = broke_at.get();
                            // The viewer asked to carry on: the next player
                            // plays, whatever the broken one was left at.
                            was_paused.0.set(false);
                            remember_skip(playing_id, &version, from_ms, to_ms);
                            platform::info(&format!(
                                "pharos: playback skip item={playing_id} from_ms={from_ms} to_ms={to_ms}"
                            ));
                            last_ms.set(to_ms);
                            on_renegotiate.call(TrackPicks {
                                audio: retry_audio.map_or(TrackChoice::Default, TrackChoice::Index),
                                subtitle: choice(*subtitle.peek()),
                            });
                        }
                    },
                }
            }
            // A video's player stacks this with its other group notes.
            if p.kind == ItemKind::Audio {
                if let Some(line) = notes.connection.clone() {
                    p { class: "pharos-status-note pharos-connection-lost", role: "status",
                        root_data::RootFlag { name: root_data::PLAYER_LOST }
                        "{line}"
                    }
                }
                if let Some(message) = notes.status.clone() {
                    GroupEndedNote { message }
                }
            }
            if let Some(message) = together.error.read().clone() {
                ErrorNote { message }
            }
        }
        if p.kind == ItemKind::Audio {
            ListenView {
                // A retired song's screen is hidden; it draws no visualiser.
                // A song mounted ahead draws nothing: the shared canvas is
                // the playing song's until it is promoted (ADR 0161).
                compact: compact
                    || slot.is_next()
                    || matches!(slot, Slot::Outgoing(Handoff { ready: true, .. })),
                in_sight,
                media_id: slot.media_id(),
                on_host: io.read().music().is_some(),
                title: p.title.clone(),
                image: p.image.clone(),
                artists: p.detail.artists.clone(),
                album: p.detail.album.clone(),
                track: p.detail.item.episode,
                year: p.detail.item.year,
                genres: p.detail.genres.clone(),
                runtime_ms: p.detail.item.runtime_ms,
                media: media_rest(),
                live_position: Some(position),
                previous: near.previous,
                next,
                lyrics: aligned()
                    .filter(|(for_id, _)| *for_id == p.detail.item.id)
                    .map(|(_, l)| l)
                    .or_else(|| lyrics.read().clone().and_then(Result::ok).flatten()),
                lyrics_flag: Some(
                    lyrics_flag
                        .read()
                        .as_ref()
                        .filter(|(for_id, _)| *for_id == p.detail.item.id)
                        .map(|(_, state)| state.clone())
                        .unwrap_or_default(),
                ),
                lyrics_loading: lyrics.read().is_none(),
                lyrics_failed: matches!(*lyrics.read(), Some(Err(()))),
                words_eta_at: words_eta_at()
                    .filter(|(for_id, _)| *for_id == p.detail.item.id)
                    .map(|(_, at)| at),
                playing: queued.then_some(playing_id),
                queue: queue.read().upcoming().to_vec(),
                shuffled: queue.read().shuffled(),
                on_queue,
                on_media,
                on_control,
                audiobook: p.detail.item.audiobook.then(|| super::audiobook::Audiobook {
                    chapters: p.detail.chapters.clone(),
                    book: p.detail.item.parent,
                    playing: p.detail.item.id,
                    stop_at_end: book_stop.clone(),
                }),
            }
        } else {
            WatchView {
                compact,
                reactions: reactions_shown(),
                title: heading.0,
                title_detail: heading.1,
                controls,
                on_media,
                on_control,
                item_id: p.detail.item.id,
                members: if group.active { group.members.clone() } else { Vec::new() },
                own_tracks: group.own_tracks,
                on_own_tracks,
                activity: group.log.lines(),
                toast: group.log.toast(now_ms_u64()).map(str::to_owned).or(notice),
                notes,
                on_undo_leave,
                own_track_members: group
                    .members
                    .iter()
                    .filter(|m| m.own_tracks)
                    .map(|m| m.id.clone())
                    .collect::<Vec<_>>(),
                seen: seen::rows(&watch_seen, p.detail.item.id),
                on_leave,
                autoplay: autoplay_after(grouped, start_paused) && !slot.is_next(),
                can_start_together: can_watch_together(p.kind) && !compact,
                can_copy_link: p.offline.is_none()
                    && p.kind != ItemKind::Audio
                    && !compact
                    && platform::can_copy_links(),
                invite,
                invite_open,
                invite_note: invite_note(),
                invite_share: platform::can_share(),
                guests: guests.filter(|_| group.active),
                on_guest,
                queue: video_queue.filter(|_| !grouped).map(|VideoQueueCtx(q, shown)| {
                    let q = q.read();
                    VideoQueueView {
                        entries: q.upcoming().to_vec(),
                        shuffled: q.shuffled(),
                        open: shown() && !compact,
                    }
                }),
            }
        }
    }
}

/// A way into a component for callbacks that run outside the Dioxus
/// runtime: the page's subtitle renderers and the playback engine. A
/// `Coroutine`'s `send` unwraps its sender, so one of those callbacks firing
/// after the player is gone (Up Next's Play now stops the styled renderer,
/// whose answer lands 0.6 s later) panicked on the main thread and left the
/// TV's window up with nothing behind it (B1541). This `send` says `false`
/// instead, for the caller to log.
pub(crate) struct OutsideSender<T: 'static> {
    coroutine: Coroutine<T>,
    // Owned by the same component as the coroutine, so it goes with it.
    alive: CopyValue<()>,
}

impl<T> Clone for OutsideSender<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for OutsideSender<T> {}

impl<T> OutsideSender<T> {
    /// Hands `msg` to the component; `false` once it has unmounted.
    pub(crate) fn send(&self, msg: T) -> bool {
        if self.alive.try_read().is_err() {
            return false;
        }
        self.coroutine.send(msg);
        true
    }
}

/// [`use_coroutine`] for [`OutsideSender`]s.
pub(crate) fn use_outside_channel<T, G, F>(init: G) -> OutsideSender<T>
where
    T: 'static,
    G: FnMut(UnboundedReceiver<T>) -> F + 'static,
    F: std::future::Future<Output = ()> + 'static,
{
    let coroutine = use_coroutine(init);
    let alive = use_hook(|| CopyValue::new(()));
    OutsideSender { coroutine, alive }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    /// CodeRabbit 5079662467: a sign-out that kept the token file stops a
    /// server change; every other answer that reached the sign-in screen
    /// lets it go on. Disarm check (run once, went red): with
    /// `server_change_may_go` answering true, `NotSaved` went on.
    #[test]
    fn a_sign_out_that_kept_the_token_stops_a_server_change() {
        use super::super::machine::SignOutReply;
        assert!(!super::server_change_may_go(&SignOutReply::NotSaved(
            "disk".into()
        )));
        assert!(super::server_change_may_go(&SignOutReply::Status(204)));
        assert!(super::server_change_may_go(&SignOutReply::NotDurable(
            "sync".into()
        )));
    }

    // B1536: a song left handing over renegotiated on every reconnect and
    // took the device's play session from the episode playing.
    #[test]
    fn only_the_playing_slot_negotiates_on_reconnect() {
        use super::{Handoff, ItemRef, Slot};
        assert!(Slot::Current {
            play: 2,
            waiting: false
        }
        .negotiates_on_reconnect());
        assert!(Slot::Current {
            play: 2,
            waiting: true
        }
        .negotiates_on_reconnect());
        for ready in [false, true] {
            let handoff = Handoff {
                from: ItemRef::Real(7),
                from_play: 1,
                fade_ms: 0,
                ready,
            };
            assert!(!Slot::Outgoing(handoff).negotiates_on_reconnect());
        }
        // The song mounted ahead is coming, not going (ADR 0161).
        assert!(Slot::Next { play: 3 }.negotiates_on_reconnect());
        assert!(Slot::Next { play: 3 }.hidden());
    }

    /// CR review 6018104500 (app.rs:2166): a standing whose device library
    /// could not be read is not remembered as decided, so a store published
    /// afterwards decides it again; a decided one still is.
    #[test]
    fn a_waiting_device_standing_is_decided_again() {
        assert!(super::device_reason_unchanged("no_network", "no_network"));
        assert!(!super::device_reason_unchanged(
            "no_network",
            "slow_connect"
        ));
        assert!(!super::device_reason_unchanged(
            super::WAITING_FOR_DEVICE,
            "no_network"
        ));
    }

    /// CR 4666431568: a store published after the device library was read
    /// reads it again under the same standing; a server standing, or no
    /// publication, still skips.
    #[test]
    fn a_published_store_rereads_the_device_library_under_the_same_standing() {
        assert!(super::device_effect_skips(
            "no_network",
            "no_network",
            true,
            false
        ));
        assert!(!super::device_effect_skips(
            "no_network",
            "no_network",
            true,
            true
        ));
        assert!(super::device_effect_skips(
            "connected",
            "connected",
            false,
            true
        ));
        assert!(!super::device_effect_skips(
            "no_network",
            "slow_connect",
            true,
            false
        ));
    }

    /// CR 4640611420: A's revoked socket shows sign-in before A's sign-out
    /// reply lands. If B has started signing in since, or is Ready, A's
    /// late reply is ignored: it neither changes the phase nor runs the
    /// session-end hook, and reports no sign-out (so no kept book is
    /// deleted). With no newer sign-in, the reply is taken as before.
    #[test]
    fn a_sign_out_reply_overtaken_by_a_newer_sign_in_is_ignored() {
        use super::super::machine::{SignInReply, SignOutReply};
        thread_local! {
            static ENDED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        }
        fn hook() -> Option<String> {
            ENDED.with(|n| n.set(n.get() + 1));
            None
        }
        let ended = || ENDED.with(std::cell::Cell::get);
        let a_signed_out = || {
            let mut m = Machine::new().with_session_end(hook);
            m.apply(Event::Resumed { epoch: 0 });
            let sent_at = m.sign_ins();
            m.apply(Event::SignOutSubmitted);
            m.apply(Event::Closed {
                epoch: 0,
                reason: "revoked".into(),
            });
            (m, sent_at)
        };
        // B is Ready before A's reply.
        let (mut m, sent_at) = a_signed_out();
        let after_a = ended();
        m.apply(Event::SignInSubmitted);
        m.apply(Event::SignInAnswered(SignInReply::Status {
            status: 204,
            retry_after: None,
        }));
        let epoch = m.epoch();
        m.apply(Event::Resumed { epoch });
        assert_eq!(m.phase(), &Phase::Ready);
        assert!(
            !sign_out_answered(&mut m, SignOutReply::Status(204), sent_at),
            "A's late reply signed B out"
        );
        assert_eq!(m.phase(), &Phase::Ready, "A's late reply ended B's session");
        assert_eq!(ended(), after_a, "the session-end hook ran for B");
        // B is still signing in: A's reply reports no sign-out either.
        let (mut m, sent_at) = a_signed_out();
        m.apply(Event::SignInSubmitted);
        assert!(!sign_out_answered(
            &mut m,
            SignOutReply::Status(204),
            sent_at
        ));
        // The control: nobody signed in since, so A's reply is taken.
        let (mut m, sent_at) = a_signed_out();
        assert!(sign_out_answered(
            &mut m,
            SignOutReply::Status(204),
            sent_at
        ));
    }

    /// A sign-out from Ready parks the signed-out user's downloads once,
    /// through the machine's session-end hook, and never every user's.
    #[test]
    fn a_sign_out_from_ready_parks_only_its_users_downloads() {
        use super::super::kept_video::{KeepVideoRefusal, KeepVideoRequest, KeptVideo, VideoStore};
        use super::super::machine::SignOutReply;
        use super::super::ports::{use_test_video_slot, Slot};
        #[derive(Default)]
        struct Parks(std::sync::Mutex<Vec<String>>);
        impl VideoStore for Parks {
            fn videos(&self, _: &str) -> Vec<KeptVideo> {
                Vec::new()
            }
            fn start(&self, _: KeepVideoRequest) -> Result<(), KeepVideoRefusal> {
                Ok(())
            }
            fn remove(&self, _: &str, _: &str) {}
            fn save_position(&self, _: &str, _: &str, _: u64) {}
            fn cap_bytes(&self) -> u64 {
                0
            }
            fn used_bytes(&self, _: &str) -> u64 {
                0
            }
            fn free_bytes(&self) -> u64 {
                0
            }
            fn park_runs(&self, owner: Option<&str>) {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("park {}", owner.unwrap_or("all")));
            }
        }
        let slot: &'static Slot<dyn VideoStore> = Box::leak(Box::new(Slot::new()));
        let parks = std::sync::Arc::new(Parks::default());
        let _ = slot.set(parks.clone());
        use_test_video_slot(Some(slot));
        offline_video::remember_user("A");
        let mut m = app_machine();
        m.apply(Event::Resumed { epoch: 0 });
        let sent_at = m.sign_ins();
        m.apply(Event::SignOutSubmitted);
        let out = sign_out_answered(&mut m, SignOutReply::Status(204), sent_at);
        use_test_video_slot(None);
        assert!(out);
        assert_eq!(*parks.0.lock().unwrap(), ["park A"], "parked more than A's");
    }

    /// A replaced session's account result still naming A selects none of
    /// A's downloads while the identity is fenced: only the authorized
    /// offline owner picks a copy to play.
    #[test]
    fn a_fenced_users_account_result_selects_no_downloaded_copy() {
        use super::super::kept_video::{
            KeepVideoRefusal, KeepVideoRequest, KeptState, KeptVideo, VideoStore,
        };
        use super::super::ports::{use_test_video_slot, Slot};
        static SLOT: Slot<dyn VideoStore> = Slot::new();
        struct AsOnly;
        impl VideoStore for AsOnly {
            fn videos(&self, user: &str) -> Vec<KeptVideo> {
                if user != "A" {
                    return Vec::new();
                }
                let mut v = offline_video::tests::video("7", "", KeptState::Ready);
                v.user = user.into();
                vec![v]
            }
            fn start(&self, _: KeepVideoRequest) -> Result<(), KeepVideoRefusal> {
                Ok(())
            }
            fn remove(&self, _: &str, _: &str) {}
            fn save_position(&self, _: &str, _: &str, _: u64) {}
            fn cap_bytes(&self) -> u64 {
                0
            }
            fn used_bytes(&self, _: &str) -> u64 {
                0
            }
            fn free_bytes(&self) -> u64 {
                0
            }
        }
        let _ = SLOT.set(std::sync::Arc::new(AsOnly));
        use_test_video_slot(Some(&SLOT));
        let id: ItemRef = "7".parse().unwrap();
        offline_video::remember_user("A");
        assert!(downloaded_copy(id, None, Some("A".into())).is_some());
        // CR 4640611367: a player mounted for A plays on while A is the
        // authorized owner, and stops once the replacement fences A.
        let lost = || offline_owner_lost("A", offline_video::last_user().as_deref());
        assert!(!lost(), "A's own player was stopped");
        offline_video::session_replaced(&offline_video::Session::opened(
            (),
            Some("tokB".to_owned()),
        ));
        assert!(lost(), "A's mounted player outlived the replacement");
        let copy = downloaded_copy(id, None, Some("A".into()));
        use_test_video_slot(None);
        assert!(copy.is_none(), "a fenced user's copy was selected");
    }

    /// CR 4644634578: a reconnect that stops a downloaded copy because its
    /// owner is not authorized drops the position it carried, so the new
    /// owner's start resumes from their own saved one. A same-owner
    /// reconnect keeps it.
    #[test]
    fn an_owner_change_drops_the_carried_position() {
        let id: ItemRef = "7".parse().unwrap();
        let carried = std::cell::Cell::new(90_000u64);
        let saved = std::cell::RefCell::new(Vec::new());
        let keep = |ms| saved.borrow_mut().push(ms);
        assert!(!offline_reconnect_stops(id, "A", Some("A"), &carried, keep));
        assert!(saved.borrow().is_empty(), "a same-owner reconnect saved");
        assert_eq!(
            carried.get(),
            90_000,
            "a same-owner reconnect lost its place"
        );
        assert!(offline_reconnect_stops(id, "A", Some("B"), &carried, keep));
        assert_eq!(carried.get(), 0, "B's start carried on from A's position");
        assert_eq!(
            *saved.borrow(),
            vec![90_000],
            "A's place was lost on the owner change"
        );
        carried.set(5);
        assert!(offline_reconnect_stops(id, "A", None, &carried, keep));
        assert_eq!(carried.get(), 0, "a signed-out start carried A's position");
    }

    /// A downloaded copy's player as [`offline_playing`] builds it for
    /// `user`, whatever engine the host has.
    fn offline_player_for(user: &str) -> PlayingRef {
        use super::super::kept_video::{KeepVideoRefusal, KeepVideoRequest, KeptVideo, VideoStore};
        #[derive(Default)]
        struct NoStore;
        impl VideoStore for NoStore {
            fn videos(&self, _: &str) -> Vec<KeptVideo> {
                Vec::new()
            }
            fn start(&self, _: KeepVideoRequest) -> Result<(), KeepVideoRefusal> {
                Ok(())
            }
            fn remove(&self, _: &str, _: &str) {}
            fn save_position(&self, _: &str, _: &str, _: u64) {}
            fn cap_bytes(&self) -> u64 {
                0
            }
            fn used_bytes(&self, _: &str) -> u64 {
                0
            }
            fn free_bytes(&self) -> u64 {
                0
            }
        }
        offline_player_in(user, std::sync::Arc::new(NoStore), None)
    }

    /// As [`offline_player_for`], over `store`.
    fn offline_player_in(
        user: &str,
        store: std::sync::Arc<dyn super::super::kept_video::VideoStore>,
        link_hold: Option<Rc<super::super::watch_link::LinkHold>>,
    ) -> PlayingRef {
        offline_player_with(user, store, link_hold, None)
    }

    /// As [`offline_player_in`], with the copy's runtime set (0: unknown).
    fn offline_player_with(
        user: &str,
        store: std::sync::Arc<dyn super::super::kept_video::VideoStore>,
        link_hold: Option<Rc<super::super::watch_link::LinkHold>>,
        runtime_ms: Option<u64>,
    ) -> PlayingRef {
        use super::super::kept_video::KeptState;
        let mut copy = offline_video::tests::video("7", "", KeptState::Ready);
        copy.user = user.into();
        if let Some(runtime_ms) = runtime_ms {
            copy.runtime_ms = runtime_ms;
        }
        let detail = offline_video::offline_detail(&copy).unwrap();
        let tracks = (&detail.audio_tracks[..], &detail.subtitle_tracks[..]);
        let track_map = track_follow::TrackMap::new(tracks, tracks);
        PlayingRef(Rc::new(Playing {
            title: copy.title.clone(),
            kind: detail.item.kind,
            image: None,
            url: copy.master_url.clone(),
            start_ms: 0,
            from_start: false,
            engine: Engine::RustHls,
            session: format!("{}-0", offline_video::OFFLINE_SESSION),
            grant: RefCell::new(None),
            grant_gen: Cell::new(1),
            track_map,
            audio: copy.audio,
            subtitle: None,
            asked_audio: None,
            method: offline_video::OFFLINE_METHOD.to_owned(),
            asked_subtitle: TrackChoice::default(),
            version: String::new(),
            offline: Some(OfflineSave {
                store,
                user: user.into(),
            }),
            owner_gone: Cell::new(false),
            end_sent: Cell::new(false),
            renegotiation: 0,
            session_suspect: Cell::new(false),
            link_hold,
            detail,
        }))
    }

    /// CR (app.rs:6714): after a reconnect retired A's copy, the player's
    /// own stop must not save the reset zero over the place kept for A; a
    /// zero saved before the retirement (a finished video) still goes
    /// through.
    #[test]
    fn a_retired_players_stop_does_not_save_over_the_departed_owners_place() {
        #[derive(Default)]
        struct Recording(std::sync::Mutex<Vec<(String, u64)>>);
        impl super::super::kept_video::VideoStore for Recording {
            fn videos(&self, _: &str) -> Vec<super::super::kept_video::KeptVideo> {
                Vec::new()
            }
            fn start(
                &self,
                _: super::super::kept_video::KeepVideoRequest,
            ) -> Result<(), super::super::kept_video::KeepVideoRefusal> {
                Ok(())
            }
            fn remove(&self, _: &str, _: &str) {}
            fn save_position(&self, user: &str, _: &str, at: u64) {
                self.0.lock().unwrap().push((user.to_owned(), at));
            }
            fn cap_bytes(&self) -> u64 {
                0
            }
            fn used_bytes(&self, _: &str) -> u64 {
                0
            }
            fn free_bytes(&self) -> u64 {
                0
            }
        }
        let store = std::sync::Arc::new(Recording::default());
        let p = offline_player_in("A", store.clone(), None);
        // A finished video saves 0 legitimately, before any retirement.
        assert!(p.0.save_offline(0));
        let id: ItemRef = "7".parse().unwrap();
        let carried = Cell::new(90_000u64);
        assert!(!p.0.is_retired(false), "an active player was retired");
        assert!(p.0.retire_if_owner_lost(id, Some("B"), &carried));
        assert!(p.0.is_retired(false), "a retired player took time updates");
        // The player's stop, after the reset.
        assert!(p.0.save_offline(carried.get()));
        assert_eq!(
            *store.0.lock().unwrap(),
            vec![("A".to_owned(), 0), ("A".to_owned(), 90_000)],
            "the retired player's stop saved over A's place"
        );
    }

    /// CR #1620 (5065382080): a downloaded copy opened by a watch link, its
    /// owner fenced by a reconnect before the hold released, keeps the place
    /// they had saved: neither the device's position nor an offline record
    /// gets the link's start. After the release the departed owner's place
    /// is kept as before.
    /// Disarm check: with the `link_held` test removed from
    /// `retire_if_owner_lost`, the held position is saved for A.
    #[test]
    fn a_reconnect_before_a_links_hold_releases_keeps_the_saved_place() {
        #[derive(Default)]
        struct Recording(std::sync::Mutex<Vec<(String, u64)>>);
        impl super::super::kept_video::VideoStore for Recording {
            fn videos(&self, _: &str) -> Vec<super::super::kept_video::KeptVideo> {
                Vec::new()
            }
            fn start(
                &self,
                _: super::super::kept_video::KeepVideoRequest,
            ) -> Result<(), super::super::kept_video::KeepVideoRefusal> {
                Ok(())
            }
            fn remove(&self, _: &str, _: &str) {}
            fn save_position(&self, user: &str, _: &str, at: u64) {
                self.0.lock().unwrap().push((user.to_owned(), at));
            }
            fn cap_bytes(&self) -> u64 {
                0
            }
            fn used_bytes(&self, _: &str) -> u64 {
                0
            }
            fn free_bytes(&self) -> u64 {
                0
            }
        }
        let id: ItemRef = "7".parse().unwrap();
        // Linked at 5:00 into a 20-minute episode: held until 6:00.
        let hold = || {
            Some(Rc::new(super::super::watch_link::LinkHold::new(
                300_000, 1_200_000,
            )))
        };
        let store = std::sync::Arc::new(Recording::default());
        let p = offline_player_in("A", store.clone(), hold());
        let carried = Cell::new(320_000u64);
        assert!(p.0.retire_if_owner_lost(id, Some("B"), &carried));
        assert!(
            store.0.lock().unwrap().is_empty(),
            "the link's start was saved over A's place"
        );
        let store = std::sync::Arc::new(Recording::default());
        let p = offline_player_in("A", store.clone(), hold());
        let carried = Cell::new(400_000u64);
        assert!(p.0.retire_if_owner_lost(id, Some("B"), &carried));
        assert_eq!(*store.0.lock().unwrap(), vec![("A".to_owned(), 400_000)]);
    }

    /// CR #1620 (5065648855): the media's `Ended` stops the report clock
    /// itself, and the stop it owes then goes through `end_route`: the
    /// player's own `stop()` asked the clock again and sent nothing at the
    /// end (older than FR-107). A downloaded copy records a finish there,
    /// whatever its runtime: the place resets to the start and a finished
    /// record is queued (`finish_offline`), never the end position as an
    /// unfinished one. Once per playback: Up next moving on afterwards
    /// sends no second finish. A link's hold never holds it.
    #[test]
    fn a_stop_at_the_end_reaches_its_route_after_the_clock_stopped() {
        #[derive(Default)]
        struct Recording(std::sync::Mutex<Vec<u64>>);
        impl super::super::kept_video::VideoStore for Recording {
            fn videos(&self, _: &str) -> Vec<super::super::kept_video::KeptVideo> {
                Vec::new()
            }
            fn start(
                &self,
                _: super::super::kept_video::KeepVideoRequest,
            ) -> Result<(), super::super::kept_video::KeepVideoRefusal> {
                Ok(())
            }
            fn remove(&self, _: &str, _: &str) {}
            fn save_position(&self, _: &str, _: &str, at: u64) {
                self.0.lock().unwrap().push(at);
            }
            fn cap_bytes(&self) -> u64 {
                0
            }
            fn used_bytes(&self, _: &str) -> u64 {
                0
            }
            fn free_bytes(&self) -> u64 {
                0
            }
        }
        // Linked 30 s from the end of a 20-minute episode: held past it.
        let hold = || {
            Some(Rc::new(super::super::watch_link::LinkHold::new(
                1_170_000, 1_200_000,
            )))
        };
        // The queue of places for the server, as the device keeps it.
        let queued = || {
            let text = platform::stored_theme(super::super::offline_progress::KEY)
                .unwrap()
                .unwrap_or_default();
            pharos_client::offline_progress::PendingPlays::parse(&text)
                .0
                .for_user("A")
                .into_iter()
                .map(|q| (q.position_ms, q.finished))
                .collect::<Vec<_>>()
        };
        let store = std::sync::Arc::new(Recording::default());
        let p = offline_player_in("A", store.clone(), hold());
        let clock = RefCell::new(ReportClock::new());
        media_send(&p.0, &clock, 0.0, MediaEvent::Playing, 1_170_000);
        // Closed short of the end: held, nothing kept over the saved place.
        assert!(p.0.stop_route(1_190_000).is_none());
        assert!(store.0.lock().unwrap().is_empty());
        assert!(queued().is_empty());
        // Played to the end, through the player's own media handler.
        assert!(matches!(
            media_send(&p.0, &clock, 1.0, MediaEvent::Ended, 1_200_000),
            MediaSend::Nothing
        ));
        assert!(!clock.borrow_mut().stop(), "the end stopped the clock");
        assert_eq!(*store.0.lock().unwrap(), vec![0], "the place resets");
        assert_eq!(queued(), vec![(0, true)], "a finish is queued");
        // Once: a second end, or Up next moving on, records nothing more.
        assert!(p.0.end_route(1_200_000).is_none());
        assert!(p.0.advance_route().is_none());
        assert_eq!(*store.0.lock().unwrap(), vec![0]);
        assert_eq!(queued(), vec![(0, true)]);
        // A copy whose runtime is unknown finishes the same way.
        platform::store_theme(super::super::offline_progress::KEY, "").unwrap();
        let store = std::sync::Arc::new(Recording::default());
        let p = offline_player_with("A", store.clone(), None, Some(0));
        assert_eq!(p.0.detail.item.runtime_ms, 0);
        let clock = RefCell::new(ReportClock::new());
        clock.borrow_mut().on(0.0, MediaEvent::Playing);
        assert!(matches!(
            media_send(&p.0, &clock, 1.0, MediaEvent::Ended, 3_000),
            MediaSend::Nothing
        ));
        assert_eq!(*store.0.lock().unwrap(), vec![0]);
        assert_eq!(queued(), vec![(0, true)]);
    }

    /// Mounts A's downloaded copy behind a negotiation as the watch screen
    /// holds it, then reconnects: `replaced` runs (the session swap), and
    /// the negotiation restarts and stays pending, as a slow server start
    /// for the new owner does. The screen's [`use_gated_playback`] decides
    /// what shows. Returns what renders while it is pending.
    fn render_during_a_pending_renegotiation(replaced: impl FnOnce()) -> String {
        type Negotiated = Option<Result<PlayingRef, StartFailure>>;
        thread_local! {
            static RUNS: Cell<u32> = const { Cell::new(0) };
            static HANDLE: RefCell<Option<Resource<Negotiated>>> = const { RefCell::new(None) };
        }
        fn root() -> Element {
            let playing = use_resource(|| {
                let run = RUNS.with(|r| r.replace(r.get() + 1));
                async move {
                    if run == 0 {
                        Some(Ok(offline_player_for("A")))
                    } else {
                        std::future::pending::<Negotiated>().await
                    }
                }
            });
            HANDLE.with(|h| h.replace(Some(playing)));
            let id: ItemRef = "7".parse().unwrap();
            // The screen's own gate; the player is this marker.
            match use_gated_playback(id, playing) {
                Some(Ok(p)) => rsx! { div { "player {p.0.session}" } },
                Some(Err(_)) => rsx! { div { "failed" } },
                None => rsx! { div { "pending" } },
            }
        }
        RUNS.with(|r| r.set(0));
        offline_video::remember_user("A");
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let settle = |dom: &mut VirtualDom, want: &'static str| {
                let html = dioxus_ssr::render(dom);
                (html.contains(want), html)
            };
            let start = std::time::Instant::now();
            loop {
                let (done, html) = settle(&mut dom, "player");
                if done {
                    break;
                }
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(3),
                    "A's player never mounted: {html}"
                );
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(50), dom.wait_for_work())
                        .await;
                dom.render_immediate_to_vec();
            }
            platform::take_info_lines();
            replaced();
            let mut playing = HANDLE.with(|h| h.borrow().unwrap());
            dom.in_runtime(|| playing.restart());
            for _ in 0..5 {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(50), dom.wait_for_work())
                        .await;
                dom.render_immediate_to_vec();
            }
            assert!(RUNS.with(Cell::get) >= 2, "the negotiation did not restart");
            dioxus_ssr::render(&dom)
        })
    }

    /// CR 4640611367: a reconnect that fences A restarts the negotiation,
    /// whose last value (A's player) stays until the new one completes.
    /// While B's start is pending, A's player is not rendered.
    #[test]
    fn a_fenced_owners_player_unmounts_while_the_next_start_is_pending() {
        let html = render_during_a_pending_renegotiation(|| {
            offline_video::session_replaced(&offline_video::Session::opened(
                (),
                Some("tokB".to_owned()),
            ));
        });
        let lines = platform::take_info_lines();
        offline_video::forget_user();
        assert!(
            !html.contains("player"),
            "A's player stayed mounted: {html}"
        );
        assert!(html.contains("pending"), "{html}");
        assert!(
            lines.iter().any(|l| l.starts_with(
                "pharos: playback offline render item=7 verdict=hidden reason=owner_not_authorized"
            )),
            "{lines:?}"
        );
    }

    /// A reconnect that keeps A authorized leaves A's player mounted while
    /// the restarted negotiation is pending.
    #[test]
    fn a_same_owner_reconnect_keeps_the_player_mounted() {
        offline_video::tests::use_pref_seam();
        let html = render_during_a_pending_renegotiation(|| {
            // The new session's token is the one A is paired with.
            offline_video::session_replaced(&offline_video::tests::seam_session());
            assert_eq!(offline_video::last_user().as_deref(), Some("A"));
        });
        let lines = platform::take_info_lines();
        offline_video::forget_user();
        assert!(html.contains("player offline-0"), "A's player went: {html}");
        assert!(
            !lines.iter().any(|l| l.contains("verdict=hidden")),
            "{lines:?}"
        );
    }

    /// CR 4642574422: Dioxus keeps A's finished `me` through the restart a
    /// reconnect causes. Once B's session is published, A's answer is not
    /// shown (no name, no admin links) while B's `me` is pending; B's
    /// answer shows when it comes.
    #[test]
    fn a_replaced_sessions_me_is_not_shown_while_the_next_is_pending() {
        use super::super::machine::{Event, Machine};
        use offline_video::Session;
        type Answers = Vec<tokio::sync::oneshot::Receiver<String>>;
        thread_local! {
            static ANSWERS: RefCell<Answers> = const { RefCell::new(Vec::new()) };
            static SESSION: RefCell<Option<Signal<Option<Session<()>>>>> =
                const { RefCell::new(None) };
        }
        fn root() -> Element {
            let machine = use_signal(|| {
                let mut m = Machine::new();
                m.apply(Event::Resumed { epoch: 0 });
                m
            });
            let session = use_signal(|| Some(offline_video::tests::seam_session()));
            SESSION.with(|s| s.replace(Some(session)));
            let me = use_me(
                machine,
                session,
                Rc::new(|()| {
                    Box::pin(async {
                        let rx = ANSWERS.with(|a| {
                            let mut a = a.borrow_mut();
                            (!a.is_empty()).then(|| a.remove(0))
                        })?;
                        rx.await.ok()
                    })
                }),
                String::as_str,
                Rc::new(|_: &String| {}),
            );
            match ScopedMe::new(me, session).me() {
                Some(user) => rsx! { div { "me {user}" } },
                None => rsx! { div { "no me" } },
            }
        }
        /// Renders until `want` shows or `ms` pass. Each check follows a
        /// render, so a change made before the call is on screen.
        async fn drive(dom: &mut VirtualDom, want: &str, ms: u64) -> String {
            let start = std::time::Instant::now();
            loop {
                dom.render_immediate_to_vec();
                let html = dioxus_ssr::render(dom);
                if html.contains(want) || start.elapsed() > std::time::Duration::from_millis(ms) {
                    return html;
                }
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(50), dom.wait_for_work())
                        .await;
                dom.render_immediate_to_vec();
            }
        }
        offline_video::tests::use_pref_seam();
        let (tx_a, rx_a) = tokio::sync::oneshot::channel::<String>();
        let (tx_b, rx_b) = tokio::sync::oneshot::channel::<String>();
        ANSWERS.with(|a| a.replace(vec![rx_a, rx_b]));
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (during, after, lines) = rt.block_on(async {
            tx_a.send("A".to_owned()).unwrap();
            let html = drive(&mut dom, "me A", 2000).await;
            assert!(html.contains("me A"), "A's answer never showed: {html}");
            platform::take_info_lines();
            let mut session = SESSION.with(|s| s.borrow().unwrap());
            dom.in_runtime(|| session.set(Some(offline_video::tests::seam_session())));
            dom.mark_dirty(ScopeId::APP);
            // A's name, if it shows, shows at once.
            let during = drive(&mut dom, "me A", 300).await;
            let lines = platform::take_info_lines();
            tx_b.send("B".to_owned()).unwrap();
            let after = drive(&mut dom, "me B", 2000).await;
            (during, after, lines)
        });
        offline_video::forget_user();
        assert!(
            during.contains("no me"),
            "A's answer showed for B's session: {during}"
        );
        assert!(
            lines.iter().any(|l| l
                .starts_with("pharos: account me verdict=hidden reason=session_replaced")),
            "{lines:?}"
        );
        assert!(after.contains("me B"), "B's answer never showed: {after}");
    }

    /// The slow-connect timer decides when it fires, not when the attempt
    /// starts: downloads that appear in between (a store published after
    /// the attempt began) still cut the screen off to the offline lists.
    #[test]
    fn a_store_published_after_the_attempt_started_still_gets_the_slow_connect() {
        thread_local! {
            static KEPT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
            static SLOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
            /// Every answer the timer's `kept` read got.
            static SEEN: std::cell::RefCell<Vec<bool>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        KEPT.with(|k| k.set(false));
        SLOW.with(|s| s.set(false));
        SEEN.with(|s| s.borrow_mut().clear());
        fn root() -> Element {
            let slow = use_signal(|| false);
            use_hook(|| {
                start_slow_connect(
                    10,
                    // Runs once the sleep is over (the host's sleep is
                    // instant): the store lands while the timer waited.
                    || {
                        KEPT.with(|k| k.set(true));
                        true
                    },
                    || {
                        let kept = KEPT.with(std::cell::Cell::get);
                        SEEN.with(|s| s.borrow_mut().push(kept));
                        kept
                    },
                    slow,
                )
            });
            SLOW.with(|s| s.set(slow()));
            rsx! {}
        }
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for _ in 0..5 {
                if SLOW.with(std::cell::Cell::get) {
                    break;
                }
                let woke =
                    tokio::time::timeout(std::time::Duration::from_secs(2), dom.wait_for_work())
                        .await;
                assert!(woke.is_ok(), "no timer ran for the attempt");
                dom.render_immediate_to_vec();
            }
        });
        assert!(
            SLOW.with(std::cell::Cell::get),
            "the slow connect never came"
        );
        assert_eq!(
            SEEN.with(|s| s.borrow().clone()),
            vec![true],
            "kept was not read when the timer fired"
        );
    }

    use super::*;

    /// B1541 / V1508: a callback from outside the runtime that reaches a
    /// player already gone is told so, where a `Coroutine` send panicked
    /// (the TV's UI thread died after Up Next's Play now).
    #[test]
    fn an_outside_send_after_the_player_closed_returns_false() {
        thread_local! {
            static SHOWN: Cell<bool> = const { Cell::new(true) };
            static SENDER: Cell<Option<OutsideSender<u32>>> = const { Cell::new(None) };
            static GOT: Cell<u32> = const { Cell::new(0) };
        }
        #[component]
        fn Player() -> Element {
            let sender = use_outside_channel(|mut rx: UnboundedReceiver<u32>| async move {
                while let Some(n) = rx.next().await {
                    GOT.with(|g| g.set(n));
                }
            });
            SENDER.with(|s| s.set(Some(sender)));
            rsx! { div { "player" } }
        }
        fn root() -> Element {
            let shown = SHOWN.with(Cell::get);
            rsx! { if shown { Player {} } }
        }
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let sender = SENDER.with(Cell::get).unwrap();
        assert!(sender.send(1), "a mounted player takes the message");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(50), dom.wait_for_work())
                .await;
        });
        dom.render_immediate_to_vec();
        assert_eq!(GOT.with(Cell::get), 1);
        SHOWN.with(|s| s.set(false));
        dom.mark_dirty(ScopeId::APP);
        dom.render_immediate_to_vec();
        assert!(!dioxus_ssr::render(&dom).contains("player"));
        assert!(
            !sender.send(2),
            "a closed player's send says so, not panics"
        );
    }

    /// A refused resume ends the cached user, so a later sign-in as someone
    /// else is never served the first user's downloads; a refusal for a
    /// replaced attempt changes nothing.
    #[test]
    fn a_refused_resume_forgets_the_user_but_a_stale_one_does_not() {
        offline_video::remember_user("alice");
        let mut m = Machine::new();
        m.apply(Event::Retry);
        let stale = m.epoch().wrapping_sub(1);
        forget_user_on_refused_resume(&m, stale);
        assert_eq!(offline_video::last_user().as_deref(), Some("alice"));
        forget_user_on_refused_resume(&m, m.epoch());
        assert_eq!(offline_video::last_user(), None, "the previous user stayed");
        offline_video::remember_user("bob");
        assert_eq!(offline_video::last_user().as_deref(), Some("bob"));
    }

    /// A refused reconnect of a session that was Ready cleans up once,
    /// through the session-end hook, while its user is still known: the
    /// connect's own cleanup is skipped, so the hook never runs with nobody
    /// signed in (which parks every user's downloads).
    #[test]
    fn a_refused_reconnect_after_ready_cleans_up_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ENDED: AtomicUsize = AtomicUsize::new(0);
        fn count_end() -> Option<String> {
            ENDED.fetch_add(1, Ordering::SeqCst);
            None
        }
        offline_video::remember_user("alice");
        let mut m = Machine::new().with_session_end(count_end);
        m.apply(Event::Resumed { epoch: 0 });
        m.apply(Event::Closed {
            epoch: 0,
            reason: "idle_timeout".into(),
        });
        let epoch = m.epoch();
        let before = ENDED.load(Ordering::SeqCst);
        assert!(
            !forget_user_on_refused_resume(&m, epoch),
            "the connect cleaned up a session the hook ends"
        );
        assert_eq!(offline_video::last_user().as_deref(), Some("alice"));
        m.apply(Event::ResumeRefused { epoch });
        assert_eq!(ENDED.load(Ordering::SeqCst), before + 1);
    }

    /// A sign-out that ended a pending reconnect ends its attempt: the
    /// attempt's refusal then runs no cleanup (nobody is signed in to clean
    /// up for) and leaves the sign-in screen's warning in place.
    #[test]
    fn a_refusal_after_a_sign_out_ended_the_reconnect_changes_nothing() {
        let sign_in_error = |m: &Machine| match m.phase() {
            Phase::SignIn { error, .. } => error.clone(),
            other => panic!("not on sign-in: {other:?}"),
        };
        offline_video::remember_user("alice");
        let mut m = Machine::new();
        m.apply(Event::Resumed { epoch: 0 });
        m.apply(Event::Closed {
            epoch: 0,
            reason: "idle_timeout".into(),
        });
        let epoch = m.epoch();
        m.apply(Event::SignOutAnswered(
            super::super::machine::SignOutReply::NotSaved("disk full".into()),
        ));
        let warning = sign_in_error(&m);
        assert!(warning.is_some());
        offline_video::remember_user("bob");
        assert!(
            !forget_user_on_refused_resume(&m, epoch),
            "an ended attempt's refusal cleaned up"
        );
        assert_eq!(offline_video::last_user().as_deref(), Some("bob"));
        m.apply(Event::ResumeRefused { epoch });
        assert_eq!(
            sign_in_error(&m),
            warning,
            "the refusal cleared the warning"
        );
    }

    /// However a session ends, through the machine, the previous user is
    /// forgotten: a rejected request (as every load and play reports it), a
    /// revoked socket; one that finds no ready session changes nothing.
    #[test]
    fn a_session_that_ends_forgets_the_user_whoever_ended_it() {
        let machine = app_machine;
        let ready = |mut m: Machine| {
            m.apply(Event::Resumed { epoch: 0 });
            m
        };
        for end in [
            Event::NeedsSignIn,
            Event::Closed {
                epoch: 0,
                reason: "revoked".into(),
            },
        ] {
            offline_video::remember_user("alice");
            let mut m = ready(machine());
            m.apply(end.clone());
            assert!(matches!(m.phase(), Phase::SignIn { .. }), "{end:?}");
            assert_eq!(offline_video::last_user(), None, "{end:?} kept the user");
            assert!(offline_video::ready_for_last_user().is_empty());
        }
        // No ready session: the event changes nothing, the user stays.
        offline_video::remember_user("alice");
        let mut m = machine();
        m.apply(Event::NeedsSignIn);
        assert_eq!(offline_video::last_user().as_deref(), Some("alice"));
    }

    /// CR 4638660937: a played mark that lands after the session it was
    /// sent in ended is not stored for the session signed in now.
    #[test]
    fn a_mark_from_an_ended_session_is_not_stored() {
        let id: ItemRef = "1".parse().unwrap();
        let mut m = app_machine();
        m.apply(Event::Resumed { epoch: 0 });
        let sent_in = m.session();
        assert!(mark_is_current(&m, sent_in, id));
        assert!(
            !mark_is_current(&m, sent_in.wrapping_sub(1), id),
            "a stale mark was stored"
        );
        // CR 4644634657: a sign-out keeps the session counter; the mark
        // sent before it is not stored once no session is signed in.
        m.apply(Event::NeedsSignIn);
        assert_eq!(m.session(), sent_in);
        platform::take_info_lines();
        assert!(
            !mark_is_current(&m, sent_in, id),
            "a mark was stored after its session ended"
        );
        assert!(platform::take_info_lines()
            .iter()
            .any(|l| l.contains("verdict=skipped reason=no_session")));
        offline_video::forget_user();
    }

    /// CR 4646041689: a played mark whose call completes after a sign-out,
    /// through the real mark handler, stores nothing.
    #[test]
    fn a_mark_completed_after_sign_out_is_not_stored_by_the_handler() {
        assert_eq!(mark_through_the_handler(true), None);
    }

    /// CR 4646041689: the control. One that completes while its session is
    /// signed in is stored.
    #[test]
    fn a_mark_completed_in_its_session_is_stored_by_the_handler() {
        let id: ItemRef = "1".parse().unwrap();
        assert_eq!(mark_through_the_handler(false), Some((id, true)));
    }

    /// Drives the real mark handler for a played mark on item 1, its call
    /// completed by the test once the session is signed out (or not), and
    /// returns what it stored.
    fn mark_through_the_handler(signed_out: bool) -> Option<(ItemRef, bool)> {
        type Stored = Signal<Option<(ItemRef, bool)>>;
        type Parts = (
            EventHandler<(ItemRef, bool, String)>,
            Signal<Machine>,
            Stored,
            Signal<u32>,
        );
        thread_local! {
            static ANSWER: RefCell<Option<tokio::sync::oneshot::Receiver<bool>>> = const { RefCell::new(None) };
            static PARTS: RefCell<Option<Parts>> = const { RefCell::new(None) };
        }
        fn root() -> Element {
            let machine = use_signal(|| {
                let mut m = app_machine();
                m.apply(Event::Resumed { epoch: 0 });
                m
            });
            let stored: Stored = use_signal(|| None);
            let marks = use_signal(|| 0u32);
            let flash = use_hook(Flash::new);
            let handler = use_hook(|| {
                let send: SendMark = Rc::new(|_, _, _| {
                    let answer = ANSWER.with(|a| a.borrow_mut().take())?;
                    Some(Box::pin(async move { Ok(answer.await.unwrap_or(false)) }))
                });
                mark_handler_with(Mark::Played, send, machine, flash, marks, stored)
            });
            PARTS.with(|p| p.replace(Some((handler, machine, stored, marks))));
            rsx! { div {} }
        }
        let id: ItemRef = "1".parse().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        {
            offline_video::remember_user("alice");
            let (tx, rx) = tokio::sync::oneshot::channel();
            ANSWER.with(|a| a.replace(Some(rx)));
            let mut dom = VirtualDom::new(root);
            dom.rebuild_in_place();
            let (handler, mut machine, stored, marks) =
                PARTS.with(|p| p.borrow_mut().take()).unwrap();
            let sent_in = dom.in_runtime(|| machine.peek().session());
            dom.in_runtime(|| handler.call((id, true, "Item".to_owned())));
            if signed_out {
                // The user's sign-out, as the app applies it.
                dom.in_runtime(|| {
                    let mut m = machine.write();
                    m.apply(Event::SignOutSubmitted);
                    m.apply(Event::SignOutAnswered(
                        super::super::machine::SignOutReply::Status(204),
                    ));
                });
                let m = dom.in_runtime(|| machine.peek().clone());
                assert!(matches!(m.phase(), Phase::SignIn { .. }), "not signed out");
                assert_eq!(m.session(), sent_in, "the sign-out moved the session");
            }
            tx.send(true).unwrap();
            // The handler has run to its end once `marks` moves: only then
            // does `stored` say what it did.
            rt.block_on(async {
                for _ in 0..200 {
                    if dom.in_runtime(|| *marks.peek()) > 0 {
                        break;
                    }
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(20),
                        dom.wait_for_work(),
                    )
                    .await;
                    dom.render_immediate_to_vec();
                }
            });
            assert_eq!(
                dom.in_runtime(|| *marks.peek()),
                1,
                "the mark never completed"
            );
            let now = dom.in_runtime(|| *stored.peek());
            offline_video::forget_user();
            now
        }
    }

    /// 051 FR-401, V1582: Remove sends 0 and the flash line offers an Undo
    /// carrying the old position; the Undo sends that position back and
    /// takes the line down. Disarm check: with `offer_undo` swapped for
    /// `say`, no Undo is held and the second half fails.
    #[test]
    fn remove_from_continue_watching_offers_an_undo_that_sends_the_old_place() {
        use pharos_client::api::ResumeRemoval;
        #[allow(non_upper_case_globals)]
        const ServerCleared: ResumeRemoval = ResumeRemoval {
            position_ms: 1_500_000,
            last_played_at: 77,
            played: false,
            play_count: 0,
        };
        type Parts = (
            EventHandler<super::super::views::ResumeRemoval>,
            EventHandler<UndoResume>,
            Flash,
            Signal<u32>,
            Signal<Machine>,
        );
        type Sent = Vec<(ItemRef, u64, Option<ResumeRemoval>, String)>;
        thread_local! {
            static SENT: RefCell<Sent> = const { RefCell::new(Vec::new()) };
            static PARTS: RefCell<Option<Parts>> = const { RefCell::new(None) };
        }
        fn root() -> Element {
            let machine = use_signal(|| {
                let mut m = app_machine();
                m.apply(Event::Resumed { epoch: 0 });
                m
            });
            let marks = use_signal(|| 0u32);
            let flash = use_hook(Flash::new);
            let send: SendResume = use_hook(|| {
                Rc::new(|id, position_ms, undo, call: CallInfo| {
                    SENT.with(|s| {
                        s.borrow_mut()
                            .push((id, position_ms, undo, call.ui_action.clone()))
                    });
                    // The server had moved on from what the rail showed:
                    // the Undo puts back what it cleared, not the tile's.
                    let removal = match undo {
                        None => ServerCleared,
                        Some(_) => ResumeRemoval {
                            position_ms: 0,
                            last_played_at: 77,
                            played: false,
                            play_count: 0,
                        },
                    };
                    Some(Box::pin(async move {
                        Ok(pharos_client::api::ResumeSet {
                            position_ms,
                            removal,
                        })
                    }) as _)
                })
            });
            let remove = use_hook(|| remove_resume_handler(send.clone(), machine, flash, marks));
            let undo = use_hook(|| undo_resume_handler(send.clone(), machine, flash, marks));
            PARTS.with(|p| p.replace(Some((remove, undo, flash, marks, machine))));
            rsx! { div {} }
        }
        let id: ItemRef = "7".parse().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let (remove, undo, flash, marks, machine) = PARTS.with(|p| p.borrow_mut().take()).unwrap();
        let session = dom.in_runtime(|| machine.peek().session());
        let settle = |dom: &mut VirtualDom, want: u32| {
            rt.block_on(async {
                for _ in 0..200 {
                    if dom.in_runtime(|| *marks.peek()) >= want {
                        break;
                    }
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(20),
                        dom.wait_for_work(),
                    )
                    .await;
                    dom.render_immediate_to_vec();
                }
            });
        };
        dom.in_runtime(|| {
            remove.call(super::super::views::ResumeRemoval {
                id,
                kind: ItemKind::Movie,
                name: "Film A".into(),
                position_ms: 1_200_000,
                rail: "continue_watching",
            })
        });
        platform::take_info_lines();
        settle(&mut dom, 1);
        // The host's timers do not wait, so the line is down again by now:
        // its log line says what it offered.
        let lines = platform::take_info_lines();
        assert!(
            lines.iter().any(|l| l
                == "pharos: flash undo offered item=7 rail=continue_watching position_ms=1500000"),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("resume remove verdict=removed item=7")),
            "{lines:?}"
        );

        dom.in_runtime(|| {
            undo.call(UndoResume {
                id,
                removal: ServerCleared,
                name: "Film A".into(),
                rail: "continue_watching",
                session: session + 1,
            })
        });
        // An Undo from another session than the one that removed it sends
        // nothing.
        let lines = platform::take_info_lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("verdict=undo_refused reason=other_session item=7")),
            "{lines:?}"
        );
        assert_eq!(SENT.with(|s| s.borrow().len()), 1);
        dom.in_runtime(|| {
            undo.call(UndoResume {
                id,
                removal: ServerCleared,
                name: "Film A".into(),
                rail: "continue_watching",
                session,
            })
        });
        settle(&mut dom, 2);
        assert_eq!(dom.in_runtime(|| flash.undo.peek().clone()), None);
        assert_eq!(
            removed_line("Film A", "continue_watching"),
            "Removed Film A from Continue watching."
        );
        assert_eq!(
            SENT.with(|s| s.borrow().clone()),
            vec![
                (id, 0, None, "remove_resume".to_owned()),
                (
                    id,
                    1_500_000,
                    Some(ServerCleared),
                    "undo_remove_resume".to_owned()
                ),
            ]
        );
    }

    /// CR (#1600 review 3): a Remove or Undo answered while signed out, or
    /// in a later session, writes no flash line: the session id alone stays
    /// the same from a sign-out until the next sign-in resumes.
    /// Disarm check: with `still_signed_in` comparing the ids alone, the
    /// signed-out case answers true.
    #[test]
    fn a_reply_counts_only_in_the_session_still_signed_in() {
        let mut m = app_machine();
        m.apply(Event::Resumed { epoch: 0 });
        let session = m.session();
        assert!(still_signed_in(&m, session));
        assert!(!still_signed_in(&m, session + 1));
        m.apply(Event::SessionNeedsSignIn { session });
        assert_eq!(m.session(), session, "the id has not moved");
        assert!(!still_signed_in(&m, session), "signed out");
    }

    /// CR 4638660942: only an accepted resume notes a newer server's
    /// schema. An attempt a sign-out superseded leaves the notice alone.
    #[test]
    fn only_an_accepted_resume_notes_a_newer_schema() {
        let newer = pharos_client::SCHEMA_VERSION + 1;
        let mut m = Machine::new();
        let epoch = m.epoch();
        m.apply(Event::SignInSubmitted);
        m.apply(Event::ResumeRefused { epoch });
        assert_eq!(
            accept_resume(&mut m, epoch, Some(newer)),
            (false, None),
            "a rejected attempt set the notice"
        );
        let mut m = Machine::new();
        let epoch = m.epoch();
        assert_eq!(
            accept_resume(&mut m, epoch, Some(newer)),
            (true, Some(newer))
        );
        let mut m = Machine::new();
        let epoch = m.epoch();
        assert_eq!(
            accept_resume(&mut m, epoch, Some(pharos_client::SCHEMA_VERSION)),
            (true, None)
        );
    }

    #[test]
    fn the_apps_outdated_notice_names_both_versions_and_the_update() {
        let line = app_outdated_line(41, 43);
        assert!(line.contains("version 43"), "{line}");
        assert!(line.contains("this app is version 41"), "{line}");
        assert!(line.contains("install the latest Pharos TV app"), "{line}");
    }

    #[test]
    fn a_remount_keeps_a_paused_video_paused() {
        assert!(autoplay_after(false, false));
        assert!(!autoplay_after(false, true), "paused stays paused");
        assert!(!autoplay_after(true, false), "a group waits for its play");
        assert!(!autoplay_after(true, true));
    }

    #[test]
    fn a_quality_pick_names_the_new_limit() {
        assert_eq!(quality_choice_notice(0), "Quality: Auto");
        assert_eq!(quality_choice_notice(4_000_000), "Quality: up to 4 Mbps");
    }

    #[test]
    fn the_notices_name_what_is_changing() {
        assert_eq!(track_notice(true), "Switching audio…");
        assert_eq!(track_notice(false), "Switching subtitles…");
        assert_eq!(
            quality_notice(4_000_000, 2_000_000),
            "Lowering quality to 2 Mbps"
        );
        assert_eq!(
            quality_notice(2_000_000, 8_000_000),
            "Raising quality to 8 Mbps"
        );
    }

    /// Only a network failure after an unadopted renewal renegotiates without
    /// showing the failure (B1482).
    #[test]
    fn only_a_network_failure_on_a_suspect_session_renegotiates_quietly() {
        assert!(renegotiates_quietly(FailureKind::Network, true));
        assert!(renegotiates_quietly(FailureKind::Server, true));
        assert!(!renegotiates_quietly(FailureKind::Server, false));
        assert!(!renegotiates_quietly(FailureKind::Network, false));
        assert!(!renegotiates_quietly(FailureKind::Damaged, true));
    }

    /// A network or server failure shown before a renewal answered is
    /// renegotiated once it lands, whether the renewal kept the session or
    /// not; a damaged file and a healthy player are left alone (B1482, B1490).
    #[test]
    fn a_failure_shown_before_the_renewal_renegotiates_once_it_lands() {
        let network = PlayFailure::stream(FailureKind::Network, "HTTP 401");
        let server = PlayFailure::stream(FailureKind::Server, "HTTP 503");
        let damaged = PlayFailure::damaged("decode", None);
        assert!(renewal_retries_shown(Some(&network)));
        assert!(renewal_retries_shown(Some(&server)));
        assert!(!renewal_retries_shown(Some(&damaged)));
        assert!(!renewal_retries_shown(None));
    }

    /// Auto quality uses a cap of 0 for "no cap", in both directions (B1481).
    #[test]
    fn a_quality_notice_reads_a_zero_cap_as_no_cap() {
        assert_eq!(
            quality_notice(8_000_000, 0),
            "Raising quality to the original"
        );
        assert_eq!(quality_notice(0, 8_000_000), "Lowering quality to 8 Mbps");
    }

    /// An audio track the viewer did not ask for is left to the server's
    /// rules, so the report says nothing about it.
    #[test]
    fn an_audio_track_left_to_the_server_is_reported_as_default() {
        let picks = reported_tracks(None, Some(2), TrackChoice::Default, None, None);
        assert_eq!(picks.audio, TrackChoice::Default);
    }

    /// The audio the viewer asked for is named as it plays, so the next
    /// play starts on the same track.
    #[test]
    fn an_asked_audio_track_is_reported_as_it_plays() {
        let picks = reported_tracks(Some(3), Some(3), TrackChoice::Default, None, None);
        assert_eq!(picks.audio, TrackChoice::Index(3));
    }

    /// An asked audio the server did not start on has nothing to name, so
    /// the report leaves it to the server.
    #[test]
    fn an_asked_audio_the_server_did_not_start_is_default() {
        let picks = reported_tracks(Some(3), None, TrackChoice::Default, None, None);
        assert_eq!(picks.audio, TrackChoice::Default);
    }

    /// Subtitles asked off are reported off, so the next play stays off.
    #[test]
    fn subtitles_asked_off_are_reported_off() {
        let picks = reported_tracks(None, None, TrackChoice::Off, None, None);
        assert_eq!(picks.subtitle, TrackChoice::Off);
    }

    /// A subtitle asked for by index is named as it plays.
    #[test]
    fn an_asked_subtitle_is_reported_as_it_plays() {
        let picks = reported_tracks(None, None, TrackChoice::Index(4), Some(4), None);
        assert_eq!(picks.subtitle, TrackChoice::Index(4));
    }

    /// A subtitle the viewer did not ask for is left to the server, even
    /// when the server started on one.
    #[test]
    fn a_subtitle_left_to_the_server_is_reported_as_default() {
        let picks = reported_tracks(None, None, TrackChoice::Default, Some(2), None);
        assert_eq!(picks.subtitle, TrackChoice::Default);
    }

    /// A subtitle switched to in place is what plays now, so it beats the
    /// subtitle the playback was asked for, including switching off.
    #[test]
    fn an_in_place_switch_beats_the_asked_subtitle() {
        let switched = reported_tracks(
            None,
            None,
            TrackChoice::Index(4),
            Some(4),
            Some(TrackChoice::Index(7)),
        );
        assert_eq!(switched.subtitle, TrackChoice::Index(7));
        let off = reported_tracks(
            None,
            None,
            TrackChoice::Index(4),
            Some(4),
            Some(TrackChoice::Off),
        );
        assert_eq!(off.subtitle, TrackChoice::Off);
    }

    /// An invite link is the invite route on this server, the group id as
    /// the server minted it.
    #[test]
    fn an_invite_link_opens_the_groups_invite_page_here() {
        let url = invite_url("https://pharos.example", "0a1b-2c");
        assert_eq!(url, "https://pharos.example/ui/together/0a1b-2c");
        assert_eq!(
            Route::parse("/ui/together/0a1b-2c"),
            Route::TogetherGroup("0a1b-2c".into())
        );
    }

    /// The Android apps' page has no origin of its own, so their invite
    /// points at the server: a link someone else can open (B1579). The
    /// server is the stored one (V1609): a build may name none.
    #[test]
    fn an_invite_from_the_android_apps_is_a_whole_address() {
        let base = crate::native::tv_page::server_base(Some("https://pharos.example"));
        assert_eq!(base.as_deref(), Some("https://pharos.example"));
        let url = invite_url(base.as_deref().unwrap_or_default(), "g1");
        assert!(url.starts_with("https://"), "{url}");
        assert!(url.ends_with("/ui/together/g1"), "{url}");
    }

    #[test]
    fn a_chosen_overlay_effect_outlives_a_storage_that_keeps_nothing() {
        assert_eq!(stored_overlay_effect(), OverlayEffect::Fade);
        store_overlay_effect(OverlayEffect::Burn).unwrap();
        assert_eq!(stored_overlay_effect(), OverlayEffect::Burn);
    }

    /// A subtitle size picked on this page load is what the picker reads back,
    /// even when storage keeps nothing (the host stub stores nothing), so the
    /// picker never falls back to an older value while the new one applies.
    #[test]
    fn a_chosen_library_transition_outlives_a_storage_that_keeps_nothing() {
        assert_eq!(stored_library_transition(), LibraryTransition::Fade);
        store_library_transition(LibraryTransition::Warp).unwrap();
        assert_eq!(stored_library_transition(), LibraryTransition::Warp);
    }

    #[test]
    #[cfg(not(target_os = "android"))]
    fn the_host_starts_on_the_desktop_tier() {
        assert_eq!(current_starting_tier(), Tier::Desktop);
    }

    #[test]
    fn a_cleared_tier_cap_lets_the_device_start_at_its_own_tier_again() {
        store_tier_drop(Tier::Low).unwrap();
        assert_eq!(stored_tier_drop(), Some(Tier::Low));
        clear_tier_drop().unwrap();
        assert_eq!(stored_tier_drop(), None);
    }

    #[test]
    fn a_chosen_effects_detail_outlives_a_storage_that_keeps_nothing() {
        assert_eq!(stored_effects_detail(), EffectsDetail::Auto);
        store_effects_detail(EffectsDetail::Rich).unwrap();
        assert_eq!(stored_effects_detail(), EffectsDetail::Rich);
    }

    #[test]
    fn a_chosen_speaker_colours_switch_outlives_a_storage_that_keeps_nothing() {
        assert!(!stored_speaker_colours());
        store_speaker_colours(true).unwrap();
        assert!(stored_speaker_colours());
    }

    #[test]
    fn a_chosen_effects_level_outlives_a_storage_that_keeps_nothing() {
        assert_eq!(stored_effects_level(), EffectsLevel::Subtle);
        store_effects_level(EffectsLevel::Full).unwrap();
        assert_eq!(stored_effects_level(), EffectsLevel::Full);
    }

    #[test]
    fn a_chosen_subtitle_size_outlives_a_storage_that_keeps_nothing() {
        assert_eq!(stored_subtitle_size(), SubtitleSize::Medium);
        store_subtitle_size(SubtitleSize::Large).unwrap();
        assert_eq!(stored_subtitle_size(), SubtitleSize::Large);
    }

    /// CR 5048248065: a look chosen on one screen is the one every other
    /// screen shows, so a later pick there keeps it rather than saving back
    /// the look that screen mounted with.
    #[test]
    fn a_subtitle_look_chosen_anywhere_is_shown_everywhere() {
        use subtitle_look::{Background, Colour};
        #[component]
        fn Shows(name: &'static str) -> Element {
            let look = SUBTITLE_LOOK();
            rsx! { p { "{name}={look.colour.as_str()}/{look.background.as_str()}" } }
        }
        let mut dom = VirtualDom::new(|| {
            let mut step = use_signal(|| 0_u32);
            use_hook(move || {
                // The player picks yellow; later the Playback page picks a
                // solid box from what it shows.
                let _ = set_subtitle_look(SubtitleLook {
                    colour: Colour::Yellow,
                    ..SUBTITLE_LOOK()
                });
                let _ = set_subtitle_look(SubtitleLook {
                    background: Background::Solid,
                    ..SUBTITLE_LOOK()
                });
                step.set(1);
            });
            rsx! {
                Shows { name: "player" }
                Shows { name: "settings" }
            }
        });
        dom.rebuild_in_place();
        dom.render_immediate_to_vec();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("player=yellow/solid"), "{html}");
        assert!(html.contains("settings=yellow/solid"), "{html}");
    }

    /// The maximum-quality choice caps video and leaves a song as stored
    /// (B477/V420).
    #[test]
    fn the_maximum_quality_choice_limits_video_only() {
        assert_eq!(video_max_bitrate(ItemKind::Movie, 2_000_000), 2_000_000);
        assert_eq!(video_max_bitrate(ItemKind::Episode, 1_000_000), 1_000_000);
        assert_eq!(video_max_bitrate(ItemKind::Audio, 2_000_000), 0);
        assert_eq!(video_max_bitrate(ItemKind::Movie, 0), 0);
        let caps = |kind| with_max_bitrate(Default::default(), kind, 2_000_000).max_bitrate;
        assert_eq!(caps(ItemKind::Audio), 0);
        assert_eq!(caps(ItemKind::Movie), 2_000_000);
    }

    /// Counts the mounts of `remount_on`'s body as the key changes.
    fn mounts_across(keys: &[&str]) -> u32 {
        #[component]
        fn Probe(mounts: Rc<Cell<u32>>) -> Element {
            use_hook(|| mounts.set(mounts.get() + 1));
            rsx! {}
        }
        #[derive(Clone)]
        struct Props {
            key: Rc<RefCell<String>>,
            mounts: Rc<Cell<u32>>,
        }
        let props = Props {
            key: Rc::new(RefCell::new(keys[0].to_owned())),
            mounts: Rc::new(Cell::new(0)),
        };
        let mut dom = VirtualDom::new_with_props(
            |p: Props| {
                let key = p.key.borrow().clone();
                remount_on(&key, rsx! { Probe { mounts: Rc::clone(&p.mounts) } })
            },
            props.clone(),
        );
        dom.rebuild_in_place();
        for key in &keys[1..] {
            *props.key.borrow_mut() = (*key).to_owned();
            dom.mark_dirty(ScopeId::APP);
            dom.render_immediate(&mut dioxus::dioxus_core::NoOpMutations);
        }
        props.mounts.get()
    }

    /// ADR-0132: an audiobook's sleep timer set to end with the file holds
    /// the queue at its end, once; a crossfade's hand-over still holds it.
    #[test]
    fn a_sleep_timer_at_the_file_end_holds_the_queue_once() {
        let stop = super::super::audiobook::StopAtEnd::default();
        assert_eq!(ended_holds(false, &stop), None);
        assert_eq!(ended_holds(true, &stop), Some("handed_off"));
        stop.arm(true);
        assert_eq!(ended_holds(false, &stop), Some(SLEEP_TIMER_HOLD));
        assert!(!stop.armed(), "the timer has fired");
        assert_eq!(ended_holds(false, &stop), None);
    }

    #[test]
    fn a_new_play_session_mounts_a_new_player() {
        assert_eq!(mounts_across(&["a", "b", "c"]), 3);
    }

    #[test]
    fn the_same_play_session_keeps_its_player() {
        assert_eq!(mounts_across(&["a", "a"]), 1);
    }

    /// A recovery the server adopts hands back the session the failed
    /// player had; the player still mounts afresh. A grant-only renewal
    /// keeps it (V392).
    #[test]
    fn a_recovery_that_keeps_its_session_mounts_a_new_player() {
        let renewed = [player_key("a", 0), player_key("a", 0)];
        let renewed: Vec<_> = renewed.iter().map(String::as_str).collect();
        assert_eq!(mounts_across(&renewed), 1);
        let recovered = [player_key("a", 0), player_key("a", 1)];
        let recovered: Vec<_> = recovered.iter().map(String::as_str).collect();
        assert_eq!(mounts_across(&recovered), 2);
    }

    /// Spec 020 FR-001 (V400): the stage beside the screen draws the player,
    /// so the watch route itself draws nothing that a route change could
    /// unmount.
    #[test]
    fn the_watch_route_draws_no_player_of_its_own() {
        let mut dom = VirtualDom::new_with_props(
            Screen,
            ScreenProps {
                route: Route::Watch(ItemRef::Real(1)),
            },
        );
        dom.rebuild_in_place();
        assert_eq!(dioxus_ssr::render(&dom), "");
    }

    #[test]
    fn a_play_outside_the_full_view_is_named_for_the_stage() {
        assert_eq!(play_action(View::Full), "play");
        assert_eq!(play_action(View::Floating), "stage_floating");
        assert_eq!(play_action(View::Mini), "stage_mini");
    }

    #[test]
    fn the_app_starts_by_connecting() {
        let mut dom = VirtualDom::new(Root);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("Connecting…"), "{html}");
    }

    #[test]
    fn the_device_starts_on_the_default_theme_when_nothing_is_stored() {
        let boot = boot_theme();
        assert_eq!(boot.active, theme::DEFAULT);
        assert_eq!(boot.applied, theme::DEFAULT);
    }

    #[test]
    fn a_theme_that_does_not_resolve_gets_no_card() {
        let mut catalogue = theme::shipped();
        catalogue
            .insert("[meta]\nname = \"Broken\"\nschema = 1\nextends = \"Nowhere\"\n".to_owned())
            .unwrap();
        let cards = theme_cards(&catalogue);
        assert_eq!(cards.len(), 7);
        assert!(cards.iter().all(|c| c.name != "Broken"));
    }

    #[test]
    fn a_card_shows_the_resolved_bg_surface_accent_and_fg() {
        let catalogue = theme::shipped();
        let resolved = catalogue.resolve("Kali Dark").unwrap().theme;
        let card = theme_cards(&catalogue)
            .into_iter()
            .find(|c| c.name == "Kali Dark")
            .unwrap();
        let p = resolved.palette;
        assert_eq!(
            card.swatches,
            [p.bg, p.surface, p.accent, p.fg]
                .iter()
                .map(Rgba::to_css)
                .collect::<Vec<_>>()
        );
        assert!(card.shipped);
    }

    #[test]
    fn a_draft_colour_that_is_not_a_colour_shows_the_base_colour_and_the_error() {
        let catalogue = theme::shipped();
        let base = catalogue.resolve("Kali Dark").unwrap().theme;
        let mut draft = Draft::new("Mine", "Kali Dark");
        draft.set_colour(PaletteRole::Accent, "nope");
        let state = Editing {
            draft,
            base: "Kali Dark".into(),
        };
        let view = editor_view(&state, &catalogue);
        let accent = view
            .colours
            .iter()
            .find(|(role, _)| role == "accent")
            .unwrap();
        assert_eq!(accent.1, hex6(base.palette.accent));
        assert!(
            view.error
                .as_deref()
                .unwrap_or("")
                .contains("palette.accent"),
            "{view:?}"
        );
        assert!(view.contrast.is_empty());
    }

    #[test]
    fn a_valid_draft_colour_shows_its_resolved_hex() {
        let catalogue = theme::shipped();
        let mut draft = Draft::new("Mine", "Kali Dark");
        draft.set_colour(PaletteRole::Accent, "#FF00FF");
        let view = editor_view(
            &Editing {
                draft,
                base: "Kali Dark".into(),
            },
            &catalogue,
        );
        let accent = view
            .colours
            .iter()
            .find(|(role, _)| role == "accent")
            .unwrap();
        assert_eq!(accent.1, "#ff00ff");
        assert_eq!(view.error, None);
        assert!(!view.contrast.is_empty());
    }

    #[test]
    fn editor_changes_land_on_the_draft_and_unknown_fields_are_refused() {
        let mut draft = Draft::new("Mine", "Kali Dark");
        apply_edit(&mut draft, Edit::Colour("accent".into(), "#00ff00".into())).unwrap();
        apply_edit(&mut draft, Edit::Effect("blur".into(), 3.0)).unwrap();
        apply_edit(&mut draft, Edit::Density("compact".into())).unwrap();
        apply_edit(&mut draft, Edit::Name("Renamed".into())).unwrap();
        let resolved = draft.preview(&theme::shipped()).unwrap();
        assert_eq!(resolved.theme.palette.accent.g, 255);
        assert_eq!(resolved.theme.effects.blur_px, 3);
        assert_eq!(resolved.theme.name, "Renamed");
        assert!(apply_edit(&mut draft, Edit::Colour("glitter".into(), "#000000".into())).is_err());
        assert!(apply_edit(&mut draft, Edit::Effect("sparkle".into(), 1.0)).is_err());
    }

    #[test]
    fn a_new_custom_theme_takes_the_first_free_name() {
        let mut catalogue = theme::shipped();
        assert_eq!(fresh_name(&catalogue, "Kali Dark"), "My Kali Dark");
        catalogue
            .insert("[meta]\nname = \"My Kali Dark\"\nschema = 1\n".to_owned())
            .unwrap();
        assert_eq!(fresh_name(&catalogue, "Kali Dark"), "My Kali Dark 2");
    }

    #[test]
    fn a_save_over_the_size_limit_is_refused_with_its_reason() {
        let refusal = device::save(
            &mut theme::shipped(),
            "x".repeat(doc::MAX_BYTES + 1),
            Source::Import,
        )
        .unwrap_err();
        assert!(refusal.reason.contains("limit"), "{}", refusal.reason);
    }

    #[component]
    fn HarnessRoot() -> Element {
        let themes = Themes {
            catalogue: use_signal(theme::shipped),
            active: use_signal(|| theme::DEFAULT.to_owned()),
            applied: use_signal(|| theme::DEFAULT.to_owned()),
        };
        use_context_provider(|| themes);
        let ctx = Ctx {
            api: use_signal(|| None::<NativeApi>),
            offline: use_signal(|| None),
            machine: use_signal(Machine::new),
            marks: use_signal(|| 0),
        };
        use_context_provider(|| ctx);
        rsx! { AppearanceScreen {} }
    }

    /// FR-206: while Home loads, the Home last shown stands in; with none
    /// kept the page says it is loading.
    #[test]
    fn home_draws_the_last_home_shown_while_it_loads() {
        #[component]
        fn Harness(kept: bool) -> Element {
            use_context_provider(|| crate::native::views::Nav(EventHandler::new(|_: Route| {})));
            use_context_provider(|| Ctx {
                api: Signal::new(None::<NativeApi>),
                offline: Signal::new(None),
                machine: Signal::new(Machine::new()),
                marks: Signal::new(0),
            });
            let revisit = use_context_provider(super::super::revisit::Revisit::new);
            if kept {
                let film = pharos_client::api::Item {
                    id: ItemRef::Real(7),
                    kind: pharos_client::api::ItemKind::Movie,
                    name: "An Invented Film".to_owned(),
                    year: None,
                    runtime_ms: 600_000,
                    image: None,
                    played: false,
                    favorite: false,
                    position_ms: 60_000,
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
                };
                let mut home = revisit.home;
                home.set(Some(Home {
                    resume: vec![film],
                    ..Home::default()
                }));
            }
            rsx! { HomeScreen {} }
        }
        let html = |kept| {
            let mut dom = VirtualDom::new_with_props(Harness, HarnessProps { kept });
            dom.rebuild_in_place();
            dioxus_ssr::render(&dom)
        };
        let shown = html(true);
        assert!(shown.contains("An Invented Film"), "{shown}");
        let bare = html(false);
        assert!(!bare.contains("An Invented Film"), "{bare}");
    }

    #[test]
    fn the_appearance_screen_renders_seven_cards_with_the_applied_one_marked() {
        let mut dom = VirtualDom::new(HarnessRoot);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert_eq!(
            html.matches("class=\"pharos-theme-card\"").count(),
            7,
            "{html}"
        );
        let marked = html
            .split("<li")
            .find(|chunk| chunk.contains("aria-current=\"true\""))
            .unwrap_or("");
        assert!(marked.contains("data-theme=\"pharos-night\""), "{html}");
        assert!(html.contains("class=\"pharos-swatch\""), "{html}");
    }

    #[test]
    fn a_dropped_tier_outlives_a_storage_that_keeps_nothing() {
        assert_eq!(stored_tier_drop(), None);
        store_tier_drop(Tier::Tv).unwrap();
        assert_eq!(stored_tier_drop(), Some(Tier::Tv));
    }

    #[test]
    fn the_starting_tier_is_capped_at_the_dropped_one() {
        // The host is a Desktop device, so only the cap can make this Tv.
        store_tier_drop(Tier::Tv).unwrap();
        assert_eq!(current_starting_tier(), Tier::Tv);
    }

    #[test]
    fn a_later_drop_never_raises_the_stored_cap() {
        store_tier_drop(Tier::Low).unwrap();
        store_tier_drop(Tier::Tv).unwrap();
        assert_eq!(stored_tier_drop(), Some(Tier::Low));
    }

    #[test]
    fn a_bad_stream_drops_the_tier_once_and_remembers_it() {
        let mut watch = TierDrop::new(Tier::Desktop);
        let drops: Vec<Tier> = (0..=25u64)
            .filter_map(|sec| {
                on_quality_sample(
                    &mut watch,
                    "jassub",
                    sec * 1000,
                    (sec * 30, sec * 60),
                    None,
                    true,
                )
            })
            .collect();
        assert_eq!(drops, [Tier::Tv]);
        assert_eq!(stored_tier_drop(), Some(Tier::Tv));
    }

    #[test]
    fn a_hidden_page_never_drops_the_tier() {
        let mut watch = TierDrop::new(Tier::Desktop);
        for sec in 0..=60u64 {
            assert_eq!(
                on_quality_sample(
                    &mut watch,
                    "jassub",
                    sec * 1000,
                    (sec * 30, sec * 60),
                    None,
                    false
                ),
                None
            );
        }
        assert_eq!(stored_tier_drop(), None);
    }
}
