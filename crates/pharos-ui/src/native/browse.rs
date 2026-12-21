//! The browse screen's layouts (012 US2, US3, US5): what a library, series,
//! season, artist or album shows, chosen from its detail. A TV library is a
//! grid of series; a series or season is the show page, seasons as tabs over
//! an episode list; a music library offers its artists and albums; an artist
//! is a grid of albums; an album is its track list. Anything else, or a
//! parent whose detail cannot be read, is the plain grid of its children.

use std::collections::HashSet;

use dioxus::prelude::*;
use futures_util::future::{join, join3, try_join};
use futures_util::StreamExt as _;
use pharos_client::api::{
    ClientEvent, ClientEventKind, ClientLevel, Detail, Item, ItemKind, ItemRef, LibraryKind,
    ListIndex, Listing, Page, PharosApi, Unreadable, Watched,
};
use pharos_client::{CallInfo, ClientError};

use super::app::{call, remount_on, Ctx};
use super::art::Art;
use super::grid_window::{self, Window};
use super::group_app::Together;
use super::keymap::Mode;
use super::keys::{use_arrival_focus, use_key_mode};
use super::letters::{self, Wheel, LETTERS};
use super::listen::{Icon, ICON_PLAY, ICON_QUEUE_ADD, ICON_QUEUE_NEXT, ICON_SHUFFLE};
use super::machine::Event;
use super::mixes::{self, MixCtx, ICON_MIX};
use super::paging::{Chain, Pager, Trigger, SENTINEL_LEAD};
use super::platform;
use super::ports::{ContainerKind, ContainerRef};
use super::queue::{added_line, video_kind, QueueCtx, Track, VideoQueueCtx};
use super::route::Route;
use super::seen::{self, MemberSeen};
use super::stage::StageCtx;
use super::together_view::{InThisGroup, SeenDots};
use super::views::{
    display_name, episode_label, is_placeholder_episode_name, progress_percent, runtime,
    ArtPlaceholder, FavoriteToggle, Link, MarkPlayed, Nav, PosterTile, Ratings, StoredMark,
    WatchedToggle, MAIN_ACTION,
};
use pharos_client::mix::radio;

/// Most children one browse page lists.
pub const BROWSE_PAGE: u32 = 100;

/// Most tiles one step of a library's grid adds. On a TV each tile is
/// about a dozen elements and a poster load, and a step of 100 blocked the
/// Shield for 280-470 ms and put ~100 posters in flight at once (B1405), so
/// a TV steps by 48, a whole number of rows at 4, 6, 8 or 12 across.
pub const GRID_PAGE: u32 = grid_page(cfg!(target_os = "android"));

const fn grid_page(tv: bool) -> u32 {
    if tv {
        48
    } else {
        BROWSE_PAGE
    }
}

/// `SortBy` for a season's episodes or an album's tracks: season (disc),
/// then episode (track) number.
pub(super) const INDEX_ORDER: &str = "ParentIndexNumber,IndexNumber";

/// `SortBy` for an artist's albums: oldest first, then by name.
const ARTIST_ALBUM_ORDER: &str = "ProductionYear,SortName";

/// What a browse screen shows under a title that could not be fetched.
pub const BROWSE_TITLE_FALLBACK: &str = "Browse";

/// What `ui_action` a further page of a listing is fetched under.
pub const MORE_ACTION: &str = "more";

/// Most tiles one page holds when a jump to a letter reads ahead; the
/// server's own cap on a native page.
pub const JUMP_PAGE: u32 = 1000;

/// What a library's filter bar orders by (B312/V252).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Order {
    Name,
    /// Release date, then year for anything without one.
    Released,
    /// When the item reached the library; a series, its newest episode.
    Added,
}

impl Order {
    pub const ALL: [Order; 3] = [Order::Name, Order::Released, Order::Added];

    pub fn label(self) -> &'static str {
        match self {
            Order::Name => "Name",
            Order::Released => "Release date",
            Order::Added => "Date added",
        }
    }

    /// Its words on a Books library's grid, where a release is a
    /// publication.
    pub fn label_in(self, books: bool) -> &'static str {
        match (self, books) {
            (Order::Released, true) => "Published",
            _ => self.label(),
        }
    }

    /// The `<option>` value naming it.
    pub fn token(self) -> &'static str {
        match self {
            Order::Name => "name",
            Order::Released => "released",
            Order::Added => "added",
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|o| o.token() == token)
    }

    /// The `SortBy` it asks for; `None` keeps the listing's own name order.
    fn sort_by(self) -> Option<&'static str> {
        match self {
            Order::Name => None,
            Order::Released => Some("PremiereDate,ProductionYear,SortName"),
            Order::Added => Some("DateCreated,SortName"),
        }
    }

    /// The direction it starts in: A to Z, or newest first.
    pub fn starts_descending(self) -> bool {
        self != Order::Name
    }
}

/// What a library grid's rail jumps between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rail {
    /// First letters, `#` then A to Z, in name order (V252).
    Letters,
    /// Years, in the listing's own order, in a date order (B317/V256).
    Years,
}

/// How a library's filter bar narrows and orders its grid. The default is
/// the listing as the library opens: everything, by name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Narrow {
    pub order: Order,
    pub descending: bool,
    pub genre: Option<String>,
    /// Only items in this play state.
    pub watched: Option<Watched>,
    /// Only 3D (`Some(true)`) or only 2D (`Some(false)`) titles (V722).
    pub stereo: Option<bool>,
    /// Books no client can open (DRM): hidden unless asked for (B1420). Only
    /// a Books library offers it; elsewhere it changes nothing.
    pub unreadable: Unreadable,
}

impl Default for Narrow {
    fn default() -> Self {
        Self {
            order: Order::Name,
            descending: false,
            genre: None,
            watched: None,
            stereo: None,
            unreadable: Unreadable::Hide,
        }
    }
}

impl Narrow {
    /// `base` ordered and narrowed this way.
    pub fn apply(&self, base: &Listing) -> Listing {
        Listing {
            sort_by: self
                .order
                .sort_by()
                .map_or_else(|| base.sort_by.clone(), str::to_owned),
            descending: self.descending,
            genre: self.genre.clone(),
            watched: self.watched,
            stereo: self.stereo,
            // The base says whether the library has the facet: only a Books
            // library's listing is made to hide them (B1420).
            unreadable: if base.unreadable == Unreadable::Show {
                Unreadable::Show
            } else {
                self.unreadable
            },
            ..base.clone()
        }
    }

    /// Ordered `order`, in the direction it starts in.
    pub fn ordered(&self, order: Order) -> Self {
        Self {
            order,
            descending: order.starts_descending(),
            ..self.clone()
        }
    }

    /// What the grid's rail jumps between in this order.
    pub fn rail(&self) -> Rail {
        match self.order {
            Order::Name => Rail::Letters,
            Order::Released | Order::Added => Rail::Years,
        }
    }

    /// The URL query naming this choice, `?` included; empty for the
    /// default, so a library as it opens keeps its bare URL (B560).
    pub fn to_query(&self) -> String {
        let mut pairs = Vec::new();
        if self.order != Order::Name {
            pairs.push(format!("sort={}", self.order.token()));
        }
        if self.descending != self.order.starts_descending() {
            pairs.push(format!(
                "dir={}",
                if self.descending { "desc" } else { "asc" }
            ));
        }
        if let Some(genre) = &self.genre {
            pairs.push(format!("genre={}", encode_component(genre)));
        }
        if let Some(watched) = self.watched {
            pairs.push(format!("watched={}", watched_token(watched)));
        }
        match self.stereo {
            Some(true) => pairs.push("3d=3d".to_owned()),
            Some(false) => pairs.push("3d=2d".to_owned()),
            None => {}
        }
        match self.unreadable {
            Unreadable::Hide => {}
            Unreadable::Show => pairs.push("unreadable=show".to_owned()),
            Unreadable::Only => pairs.push("unreadable=only".to_owned()),
        }
        if pairs.is_empty() {
            String::new()
        } else {
            format!("?{}", pairs.join("&"))
        }
    }

    /// The choice a URL query names, `?` optional; a missing or unknown
    /// value keeps the default.
    pub fn from_query(query: &str) -> Self {
        let mut order = Order::Name;
        let mut descending = None;
        let mut genre = None;
        let mut watched = None;
        let mut stereo = None;
        let mut unreadable = Unreadable::Hide;
        for pair in query.trim_start_matches('?').split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = decode_component(value);
            match (key, value.as_str()) {
                ("sort", v) => order = Order::from_token(v).unwrap_or(Order::Name),
                ("dir", "asc") => descending = Some(false),
                ("dir", "desc") => descending = Some(true),
                ("genre", v) if !v.is_empty() => genre = Some(v.to_owned()),
                ("watched", v) => watched = watched_of(v),
                ("3d", "3d") => stereo = Some(true),
                ("3d", "2d") => stereo = Some(false),
                ("unreadable", "show") => unreadable = Unreadable::Show,
                ("unreadable", "only") => unreadable = Unreadable::Only,
                _ => {}
            }
        }
        Self {
            order,
            descending: descending.unwrap_or(order.starts_descending()),
            genre,
            watched,
            stereo,
            unreadable,
        }
    }
}

/// The URL and `<option>` value of a play state.
fn watched_token(watched: Watched) -> &'static str {
    match watched {
        Watched::Unwatched => "unwatched",
        Watched::Watched => "watched",
        Watched::InProgress => "in-progress",
    }
}

/// The play state a URL or `<option>` value names; `None` for any other.
fn watched_of(token: &str) -> Option<Watched> {
    [Watched::Unwatched, Watched::InProgress, Watched::Watched]
        .into_iter()
        .find(|w| watched_token(*w) == token)
}

/// `s` with everything but unreserved URL characters percent-encoded.
pub(crate) fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A query value decoded: `+` is a space, `%XX` a byte; a malformed escape
/// is kept as written.
pub(crate) fn decode_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        let hex = bytes
            .get(i + 1..i + 3)
            .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b, hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (b'+', _) => {
                out.push(b' ');
                i += 1;
            }
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A loaded browse screen.
#[derive(Debug, Clone, PartialEq)]
pub enum Browse {
    /// The parent's children as posters: a movie library, a TV library's
    /// series, a collection.
    Grid {
        title: String,
        page: Page,
        /// How to list the rest of `page`, when one paged listing backs it.
        more: Option<Listing>,
        /// A library's own grid, which gets the filter bar and letter rail.
        library: bool,
        /// A Movies library's grid, which offers to group its films into
        /// their box sets (B1086).
        sets: bool,
    },
    Show(Show),
    /// A mixed library: its series, then its other stored items, paged as
    /// one grid (B821).
    Mixed {
        title: String,
        page: Page,
        chain: Chain,
    },
    Music {
        title: String,
        /// The library, whose artists and albums the tabs page through.
        library: ItemRef,
        artists: Page,
        albums: Page,
    },
    /// A Books library: its books, its video courses as series (ADR-0126)
    /// and its audiobooks as albums (ADR-0132).
    Books {
        title: String,
        library: ItemRef,
        books: Page,
        courses: Page,
        audiobooks: Page,
    },
    Artist {
        detail: Detail,
        albums: Page,
    },
    Album {
        detail: Detail,
        tracks: Page,
    },
}

impl Browse {
    /// What the page is mounted per (B1324): the parent `asked` for, so
    /// another parent's page of the same kind starts afresh; a show's
    /// series, so a season tab keeps the page, its scroll and its focus.
    pub fn mount_key(&self, asked: ItemRef) -> String {
        match self {
            Browse::Show(Show {
                series: Some(series),
                ..
            }) => format!("series {}", series.item.id),
            _ => asked.to_string(),
        }
    }

    /// The parent this page lists, for the tab title. `asked` is the item
    /// the route names: a season route reads "<season> · <show>", so each
    /// season's tab has its own title, while the series route (whose shown
    /// season is only the default) reads the show alone.
    pub fn name(&self, asked: ItemRef) -> String {
        match self {
            Browse::Grid { title, .. }
            | Browse::Mixed { title, .. }
            | Browse::Music { title, .. }
            | Browse::Books { title, .. } => title.clone(),
            Browse::Show(show) => match show
                .seasons
                .iter()
                .find(|season| season.id == asked && show.selected == Some(asked))
            {
                Some(season) => format!("{} · {}", season.name, show.title),
                None => show.title.clone(),
            },
            Browse::Artist { detail, .. } | Browse::Album { detail, .. } => {
                detail.item.name.clone()
            }
        }
    }
}

/// A series page: its detail when it could be read, its seasons, the season
/// shown and that season's episodes.
#[derive(Debug, Clone, PartialEq)]
pub struct Show {
    pub title: String,
    pub series: Option<Detail>,
    pub seasons: Vec<Item>,
    pub selected: Option<ItemRef>,
    pub episodes: Page,
    /// The server's watched state for the shown season as a whole, read
    /// from its detail when `episodes` is only part of it: a page cannot say
    /// whether a longer season is all watched.
    pub season_played: Option<bool>,
    /// Why the page opened on `selected`: its `data-season-pick`, read by
    /// SSR and browser tests and by a look at the live page.
    pub pick: SeasonPick,
    /// The viewer's next episode when the page could place it: the one the
    /// hero's Play starts while its season is shown (FR-201).
    pub next_up: Option<ItemRef>,
}

/// The verdict of choosing the season a series page opens on, with its
/// reason. [`SeasonPick::label`] is the page's `data-season-pick` value, so
/// the labels are a contract: stable, few, and distinct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeasonPick {
    /// A season's own route: the viewer asked for it.
    Asked,
    /// The first season numbered above 0.
    FirstRegular,
    /// No season is numbered above 0, so the first.
    First,
    /// The series has no seasons; its episodes are listed directly.
    NoSeasons,
    /// The season of the episode after the last one played.
    NextUp,
    /// The season of the episode being watched.
    Resume,
    /// The season of the last episode played, which is not on the page read,
    /// so the next one could not be placed.
    Unplaced,
    /// Every episode after the last one played is watched: its season.
    Finished,
    /// The later seasons read were all watched and more remain unread: the
    /// last played episode's season.
    WalkLimit,
}

impl SeasonPick {
    pub const ALL: [Self; 9] = [
        Self::Asked,
        Self::FirstRegular,
        Self::First,
        Self::NoSeasons,
        Self::NextUp,
        Self::Resume,
        Self::Unplaced,
        Self::Finished,
        Self::WalkLimit,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Asked => "asked",
            Self::FirstRegular => "first-regular",
            Self::First => "first",
            Self::NoSeasons => "no-seasons",
            Self::NextUp => "next-up",
            Self::Resume => "resume",
            Self::Unplaced => "unplaced",
            Self::Finished => "finished",
            Self::WalkLimit => "walk-limit",
        }
    }
}

/// How a parent's children are fetched and laid out, decided from its
/// detail alone so the choice is testable without a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// Stored children, by name.
    Grid,
    /// A TV library: its series, by name.
    SeriesGrid,
    /// A library of mixed kinds: its series, if it has any, ahead of its
    /// other stored items; episodes appear only inside their series.
    MixedLibrary,
    MusicLibrary,
    /// A Books library: its books, and its courses on a tab of their own.
    BooksLibrary,
    /// A series: its seasons, the first regular one shown.
    Series,
    /// A season: its series' page with this season shown.
    Season {
        series: Option<ItemRef>,
    },
    Artist,
    Album,
}

pub fn plan(detail: Option<&Detail>) -> Plan {
    let Some(item) = detail.map(|d| &d.item) else {
        return Plan::Grid;
    };
    match (item.kind, item.library_kind) {
        (ItemKind::Library, Some(LibraryKind::TvShows)) => Plan::SeriesGrid,
        (ItemKind::Library, Some(LibraryKind::Music)) => Plan::MusicLibrary,
        (ItemKind::Library, Some(LibraryKind::Books)) => Plan::BooksLibrary,
        (ItemKind::Library, Some(LibraryKind::Mixed)) => Plan::MixedLibrary,
        (ItemKind::Series, _) => Plan::Series,
        (ItemKind::Season, _) => Plan::Season {
            series: item.parent,
        },
        (ItemKind::Artist, _) => Plan::Artist,
        (ItemKind::Album, _) => Plan::Album,
        _ => Plan::Grid,
    }
}

/// A mixed library's first page: its series, then its stored items, as one
/// listing of `series.total + stored.total` places ([`Chain`]). The stored
/// items join only when every series is already on the page; otherwise the
/// series continue first, and the stored items follow them.
pub fn mixed_first(series: &Page, stored: Page) -> Page {
    let total = series.total.saturating_add(stored.total);
    let whole_head = series.items.len() >= series.total as usize;
    let mut items = series.items.clone();
    if whole_head {
        items.extend(stored.items);
    }
    Page {
        total: total.max(u32::try_from(items.len()).unwrap_or(u32::MAX)),
        items,
        start: 0,
    }
}

/// The season a series page opens on: the first numbered above 0, so
/// specials (season 0) do not hide the show's start; else the first.
pub fn default_season(seasons: &[Item]) -> (Option<ItemRef>, SeasonPick) {
    if let Some(s) = seasons.iter().find(|s| s.episode.is_some_and(|n| n > 0)) {
        return (Some(s.id), SeasonPick::FirstRegular);
    }
    match seasons.first() {
        Some(s) => (Some(s.id), SeasonPick::First),
        None => (None, SeasonPick::NoSeasons),
    }
}

/// How many later seasons a series page reads looking for the next unwatched
/// episode once the last played one's season is done.
pub const SEASON_WALK: usize = 2;

/// How many of the most recently played episodes a series page reads to find
/// the newest one the viewer has started.
pub const LAST_PLAYED_PEEK: u32 = 4;

/// The listing whose first item is the viewer's most recently played episode
/// of `series`, a part-watched one included; ties (a season marked watched at
/// once) go to the latest in airing order.
pub fn last_played(series: ItemRef) -> Listing {
    Listing {
        descending: true,
        ..Listing::of(series, None, "DatePlayed,ParentIndexNumber,IndexNumber")
    }
}

/// Whether the viewer has started `episode`: watched it or part of it. An
/// [`last_played`] peek with none started means nothing of the show is
/// watched.
fn started(episode: &Item) -> bool {
    episode.played || episode.position_ms > 0
}

/// Where the viewer's next episode is against one page of episodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// This one: the part-watched last, or the first unwatched after it.
    Here(ItemRef),
    /// The page is the whole list and everything after the last is watched.
    Past,
    /// The page cannot say: the last or what follows it is not on it.
    Unknown,
}

/// The viewer's next episode after `last` on `page` (FR-102's rule): `last`
/// itself while part-watched, else the first unwatched one after it.
pub fn after_last(last: &Item, page: &Page) -> After {
    // Off the page, even a part-watched last is not one Play can start.
    let Some(at) = page.items.iter().position(|e| e.id == last.id) else {
        return After::Unknown;
    };
    if !last.played && last.position_ms > 0 {
        return After::Here(last.id);
    }
    match page.items[at + 1..].iter().find(|e| !e.played) {
        Some(next) => After::Here(next.id),
        None if is_partial(page) => After::Unknown,
        None => After::Past,
    }
}

/// The pick and the next episode for a page that holds `last`.
fn placed(last: &Item, after: After) -> (SeasonPick, Option<ItemRef>) {
    match after {
        After::Here(next) if next == last.id => (SeasonPick::Resume, Some(next)),
        After::Here(next) => (SeasonPick::NextUp, Some(next)),
        After::Past => (SeasonPick::Finished, None),
        After::Unknown => (SeasonPick::Unplaced, None),
    }
}

/// Fetches `limit` items of `source` from `start`. Every failure is
/// logged through `warn` and reported through `report` as an `rpcFailed`
/// event, as a success is recorded (V237). `call` builds the `CallInfo`
/// from a route and action; this stamps it `browse` / `more`.
pub async fn fetch_more<A: PharosApi>(
    api: &A,
    call: impl Fn(&str, &str) -> CallInfo,
    source: &Listing,
    start: u32,
    limit: u32,
    warn: impl Fn(String),
    report: impl Fn(ClientEvent),
) -> Result<Page, ClientError> {
    let info = call("browse", MORE_ACTION);
    let result = api.query(&info, source, start, limit).await;
    if let Err(e) = &result {
        let outcome = match e {
            ClientError::Api { kind, .. } => kind,
            ClientError::Rpc(_) => "transport",
        };
        warn(format!(
            "pharos: browse {} more failed start={start} outcome={outcome}: {e}",
            source.parent
        ));
        report(ClientEvent {
            kind: ClientEventKind::RpcFailed,
            level: ClientLevel::Warn,
            route: "browse".to_owned(),
            fields: vec![
                ("interface", "library".to_owned()),
                ("method", "list".to_owned()),
                ("outcome", outcome.to_owned()),
                ("reason", e.to_string()),
            ],
        });
    }
    result
}

/// Loads the browse screen for `id`. The listing is the point of the screen,
/// so a detail that cannot be read is reported through `warn` and the plain
/// grid shown; only a failed listing fails the screen.
pub async fn load<A: PharosApi>(
    api: &A,
    info: &CallInfo,
    id: ItemRef,
    warn: impl Fn(String),
) -> Result<Browse, ClientError> {
    let detail = match api.detail(info, id).await {
        Ok(detail) => Some(detail),
        Err(e) => {
            warn(format!("pharos: browse {id}: title unavailable: {e}"));
            None
        }
    };
    let title = detail
        .as_ref()
        .map_or_else(|| BROWSE_TITLE_FALLBACK.to_owned(), |d| d.item.name.clone());
    let list = |parent, group, sort| api.list(info, parent, group, sort, 0, BROWSE_PAGE);
    let grid = |parent, group, sort| api.list(info, parent, group, sort, 0, GRID_PAGE);
    let paged = |more: Listing| async move { api.query(info, &more, 0, GRID_PAGE).await };
    let library = detail
        .as_ref()
        .is_some_and(|d| d.item.kind == ItemKind::Library);
    let books = library
        && detail
            .as_ref()
            .is_some_and(|d| d.item.library_kind == Some(LibraryKind::Books));
    let sets = library
        && detail
            .as_ref()
            .is_some_and(|d| d.item.library_kind == Some(LibraryKind::Movies));
    Ok(match (plan(detail.as_ref()), detail) {
        (Plan::SeriesGrid, _) => {
            let more = Listing::of(id, Some(ItemKind::Series), "SortName");
            Browse::Grid {
                title,
                page: paged(more.clone()).await?,
                more: Some(more),
                library,
                sets: false,
            }
        }
        (Plan::MixedLibrary, _) => {
            let (series, stored) = try_join(
                grid(id, Some(ItemKind::Series), "SortName"),
                grid(id, None, "SortName"),
            )
            .await?;
            let chain = Chain {
                head: Listing::of(id, Some(ItemKind::Series), "SortName"),
                head_total: series.total,
                tail: Listing::of(id, None, "SortName"),
                // With no series the stored items are all there is, and
                // their episodes show as themselves.
                hide: (series.total > 0).then_some(ItemKind::Episode),
            };
            Browse::Mixed {
                title,
                page: mixed_first(&series, stored),
                chain,
            }
        }
        (Plan::MusicLibrary, _) => {
            let (artists, albums) = try_join(
                grid(id, Some(ItemKind::Artist), "SortName"),
                grid(id, Some(ItemKind::Album), "SortName"),
            )
            .await?;
            Browse::Music {
                title,
                library: id,
                artists,
                albums,
            }
        }
        (Plan::BooksLibrary, _) => {
            // The books are the page; a course or audiobook listing that
            // fails leaves the library as it was before it had them.
            let (books, courses, audiobooks) = join3(
                paged(books_listing(id)),
                grid(id, Some(ItemKind::Series), "SortName"),
                grid(id, Some(ItemKind::Album), "SortName"),
            )
            .await;
            let courses = courses.unwrap_or_else(|e| {
                warn(format!("pharos: browse {id}: courses unavailable: {e}"));
                Page::default()
            });
            let audiobooks = audiobooks.unwrap_or_else(|e| {
                warn(format!("pharos: browse {id}: audiobooks unavailable: {e}"));
                Page::default()
            });
            Browse::Books {
                title,
                library: id,
                books: books?,
                courses,
                audiobooks,
            }
        }
        (Plan::Series, series) => {
            // The seasons and the viewer's last played episode do not depend
            // on each other: one round trip for both (FR-205).
            let (seasons, last) = join(
                list(id, Some(ItemKind::Season), ""),
                api.query(info, &last_played(id), 0, LAST_PLAYED_PEEK),
            )
            .await;
            let seasons = seasons?.items;
            let last = match last {
                // An episode marked unwatched keeps its play date, so the
                // newest started one is the viewer's place, not the top.
                Ok(page) => page.items.into_iter().find(started),
                Err(e) => {
                    warn(format!(
                        "pharos: browse {id}: last played episode unavailable: {e}"
                    ));
                    None
                }
            };
            // The next-up pick is an extra: a listing it needs that fails
            // leaves the page on its default season, never failing it.
            let found: Result<_, ClientError> = async {
                let Some(last) = &last else {
                    return Ok(None);
                };
                if seasons.is_empty() {
                    let episodes = list(id, None, INDEX_ORDER).await?;
                    let (pick, next) = placed(last, after_last(last, &episodes));
                    return Ok(Some((None, pick, episodes, next)));
                }
                let Some(at) = last
                    .parent
                    .and_then(|p| seasons.iter().position(|s| s.id == p))
                else {
                    return Ok(None);
                };
                let season = seasons[at].id;
                let episodes = list(season, None, INDEX_ORDER).await?;
                let after = after_last(last, &episodes);
                if after != After::Past {
                    let (pick, next) = placed(last, after);
                    return Ok(Some((Some(season), pick, episodes, next)));
                }
                // Its season is done: the next is the first unwatched
                // episode of a later regular season, at most SEASON_WALK
                // seasons on.
                let later: Vec<ItemRef> = seasons[at + 1..]
                    .iter()
                    .filter(|s| s.episode != Some(0))
                    .map(|s| s.id)
                    .collect();
                for &next_season in later.iter().take(SEASON_WALK) {
                    let page = list(next_season, None, INDEX_ORDER).await?;
                    if let Some(next) = page.items.iter().find(|e| !e.played) {
                        let next = next.id;
                        return Ok(Some((
                            Some(next_season),
                            SeasonPick::NextUp,
                            page,
                            Some(next),
                        )));
                    }
                    if is_partial(&page) {
                        return Ok(Some((Some(next_season), SeasonPick::Unplaced, page, None)));
                    }
                }
                let pick = if later.len() > SEASON_WALK {
                    SeasonPick::WalkLimit
                } else {
                    SeasonPick::Finished
                };
                Ok(Some((Some(season), pick, episodes, None)))
            }
            .await;
            let opened = found.unwrap_or_else(|e| {
                warn(format!(
                    "pharos: browse {id}: next episode unavailable, opening the default season: {e}"
                ));
                None
            });
            let (selected, pick, episodes, next_up) = match opened {
                Some(opened) => opened,
                None => {
                    let (selected, pick) = default_season(&seasons);
                    let episodes = match selected {
                        Some(season) => list(season, None, INDEX_ORDER).await?,
                        None => list(id, None, INDEX_ORDER).await?,
                    };
                    (selected, pick, episodes, None)
                }
            };
            let season_played = match selected {
                Some(season) if is_partial(&episodes) => match api.detail(info, season).await {
                    Ok(d) => Some(d.item.played),
                    Err(e) => {
                        warn(format!(
                            "pharos: browse {id}: season {season} watched state unavailable: {e}"
                        ));
                        None
                    }
                },
                _ => None,
            };
            Browse::Show(Show {
                title,
                series,
                seasons,
                selected,
                episodes,
                season_played,
                pick,
                next_up,
            })
        }
        (
            Plan::Season {
                series: Some(series_id),
            },
            season,
        ) => {
            // The series' detail, its seasons and this season's episodes do
            // not depend on each other: one round trip, not three.
            let (series, seasons, episodes) = join3(
                api.detail(info, series_id),
                list(series_id, Some(ItemKind::Season), ""),
                list(id, None, INDEX_ORDER),
            )
            .await;
            let season_played = season.as_ref().map(|s| s.item.played);
            let series = match series {
                Ok(series) => Some(series),
                Err(e) => {
                    warn(format!(
                        "pharos: browse {id}: series {series_id} unavailable: {e}"
                    ));
                    None
                }
            };
            let title = series.as_ref().map_or_else(
                || {
                    season
                        .and_then(|s| s.item.series_name)
                        .unwrap_or_else(|| title.clone())
                },
                |s| s.item.name.clone(),
            );
            Browse::Show(Show {
                title,
                series,
                seasons: seasons?.items,
                selected: Some(id),
                episodes: episodes?,
                season_played,
                pick: SeasonPick::Asked,
                next_up: None,
            })
        }
        (Plan::Artist, Some(detail)) => Browse::Artist {
            albums: list(id, Some(ItemKind::Album), ARTIST_ALBUM_ORDER).await?,
            detail,
        },
        // An audiobook's Play resumes on the part last begun, which can lie
        // past the first page, so its parts are read whole (V1403).
        (Plan::Album, Some(detail)) if detail.item.audiobook => {
            let items = list_all(api, info, id, None, INDEX_ORDER).await?;
            Browse::Album {
                tracks: Page {
                    total: u32::try_from(items.len()).unwrap_or(u32::MAX),
                    items,
                    start: 0,
                },
                detail,
            }
        }
        (Plan::Album, Some(detail)) => Browse::Album {
            tracks: list(id, None, INDEX_ORDER).await?,
            detail,
        },
        (Plan::Season { series: None }, _) => {
            let more = Listing::of(id, None, INDEX_ORDER);
            Browse::Grid {
                title,
                page: paged(more.clone()).await?,
                more: Some(more),
                library: false,
                sets: false,
            }
        }
        _ => {
            let mut more = Listing::of(id, None, "SortName");
            // The library opens as the device last chose, so its first page
            // is fetched once (B1086).
            more.collapse = sets && stored_collections();
            // A Books library hides the books no client can open until the
            // viewer asks for them (B1420).
            if books {
                more.unreadable = Unreadable::Hide;
            }
            Browse::Grid {
                title,
                page: paged(more.clone()).await?,
                more: Some(more),
                library,
                sets,
            }
        }
    })
}

#[component]
pub fn BrowseLayout(browse: Browse, #[props(default)] seen: Vec<MemberSeen>) -> Element {
    match browse {
        Browse::Grid {
            title,
            page,
            more,
            library,
            sets,
        } => rsx! { GridView { title, page, more, library, sets } },
        Browse::Show(show) => rsx! { ShowView { show, seen } },
        Browse::Mixed { title, page, chain } => rsx! { MixedView { title, page, chain } },
        Browse::Music {
            title,
            library,
            artists,
            albums,
        } => rsx! { MusicLibraryView { title, library, artists, albums } },
        Browse::Books {
            title,
            library,
            books,
            courses,
            audiobooks,
        } => rsx! { BooksLibraryView { title, library, books, courses, audiobooks } },
        Browse::Artist { detail, albums } => rsx! { ArtistView { detail, albums } },
        Browse::Album { detail, tracks } => rsx! { AlbumView { detail, tracks } },
    }
}

#[component]
pub fn GridView(
    title: String,
    page: Page,
    more: Option<Listing>,
    library: bool,
    /// Offer to group the films into their box sets (B1086).
    #[props(default)]
    sets: bool,
) -> Element {
    // A library's own grid has its tab lit in the bar above, which already
    // says where this is: its heading is for screen readers only, so the
    // posters start higher (B1313/V1284).
    let class = if library && more.is_some() {
        "pharos-browse pharos-browse-library"
    } else {
        "pharos-browse"
    };
    rsx! {
        section { class,
            h2 { "{title}" }
            match more {
                // The top bar swaps libraries without leaving this view, and
                // the grid's filters and listing belong to the one it opened
                // on, so a new library mounts a new grid (B490).
                Some(base) if library => on_source(
                    &base.parent.to_string(),
                    rsx! { LibraryGrid { first: page, base, sets } },
                ),
                Some(source) => on_source(
                    &source.parent.to_string(),
                    rsx! { PagedGrid { first: page, source, rail: None } },
                ),
                None => rsx! { PosterGrid { page } },
            }
        }
    }
}

/// A mixed library's grid: series, then the rest, paged as one (B821).
#[component]
pub fn MixedView(title: String, page: Page, chain: Chain) -> Element {
    rsx! {
        section { class: "pharos-browse",
            h2 { "{title}" }
            {on_source(
                &chain.head.parent.to_string(),
                rsx! { PagedGrid { first: page, source: chain.head.clone(), rail: None, chain: Some(chain) } },
            )}
        }
    }
}

/// The `sessionStorage` key of the last filter bar choice for `library`.
fn choice_key(library: ItemRef) -> String {
    format!("pharos.library.{library}.choice")
}

/// The `sessionStorage` key of where the viewer was in `library`'s grid
/// under the choice `query` names.
fn place_key(library: ItemRef, query: &str) -> String {
    format!("pharos.library.{library}.place{query}")
}

/// The choice a library opens on (B560): the one its URL names, so Back
/// and Forward bring it back; else the one last made for it in this tab, so
/// a breadcrumb or library button does too; else the default.
fn opening_choice(library: ItemRef) -> Narrow {
    let search = platform::current_search();
    if Route::parse(&platform::current_path()) == Route::Browse(library) && !search.is_empty() {
        return Narrow::from_query(&search);
    }
    match platform::session_get(&choice_key(library)) {
        Ok(Some(query)) => Narrow::from_query(&query),
        Ok(None) => Narrow::default(),
        Err(e) => {
            platform::warn(&format!("pharos: library {library} filters not read: {e}"));
            Narrow::default()
        }
    }
}

/// Where the viewer was in a grid: the first tile in view, and how far its
/// top sat below the top of the viewport.
fn read_place(key: &str) -> Option<(u32, f64)> {
    let saved = platform::session_get(key).ok().flatten()?;
    let (tile, top) = saved.split_once(' ')?;
    let top: f64 = top.parse().ok()?;
    top.is_finite().then_some((tile.parse().ok()?, top))
}

/// A library's grid under its filter bar (B312/V252): the bar's choice is
/// the listing, and a new choice starts the grid afresh from its first page.
/// The choice is kept in the URL and for the tab, and the grid comes back
/// where it was left while the choice it opened on stands (B560).
#[component]
fn LibraryGrid(first: Page, base: Listing, sets: bool) -> Element {
    let ctx = use_context::<Ctx>();
    let shown = try_use_context::<ShownLibrary>();
    // Whether the films are grouped into box sets; the first page was
    // fetched the way the device last chose (B1086).
    let opened_grouped = base.collapse;
    let grouped = use_signal(|| opened_grouped);
    let library = base.parent;
    // Only a Books library's listing is made to hide unopenable books.
    let books = base.unreadable != Unreadable::Show;
    let opened = use_hook(|| opening_choice(library));
    let narrow = use_signal(|| opened.clone());
    use_effect(move || {
        let query = narrow.read().to_query();
        if let Err(e) = platform::session_set(&choice_key(library), &query) {
            platform::warn(&format!("pharos: library {library} filters not kept: {e}"));
        }
        let path = format!("{}{query}", Route::Browse(library).path());
        let here = Route::parse(&platform::current_path()) == Route::Browse(library);
        if here && platform::current_search() != query {
            platform::replace(&path);
        }
    });
    // A new choice starts at the top, even if it later returns to the one
    // the grid opened on.
    let changed = use_hook(|| std::rc::Rc::new(std::cell::Cell::new(false)));
    if *narrow.read() != opened {
        changed.set(true);
    }
    let restore = !changed.get();
    let genres = use_signal(Vec::<String>::new);
    let opening = base.clone();
    // The library opened on its default listing; any other is fetched here.
    let listed = use_resource(move || {
        let listing = Listing {
            collapse: *grouped.read(),
            ..narrow.read().apply(&opening)
        };
        let place = place_key(library, &narrow.read().to_query());
        let first = first.clone();
        let fresh = *narrow.read() != Narrow::default() || *grouped.read() != opened_grouped;
        let shown = shown.clone();
        async move {
            if !fresh {
                return Ok((place, listing, first));
            }
            let Some(api) = reads_from(shown.as_ref(), Some(&ctx)) else {
                return Err("not signed in".to_owned());
            };
            fetch_more(
                &api,
                call,
                &listing,
                0,
                GRID_PAGE,
                |line| platform::warn(&line),
                platform::report_event,
            )
            .await
            .map(|page| (place, listing, page))
            .map_err(|e| e.to_string())
        }
    });
    let rail = narrow.read().rail();
    // A new choice keeps the old grid up while its first page loads; say
    // so, or the change looks ignored (FR-210, A19).
    let busy = listed.pending() && listed.read().is_some();
    rsx! {
        FilterBar { narrow, genres, grouped: sets.then_some(grouped), books }
        if busy {
            p { class: "pharos-muted pharos-filter-busy", role: "status", "Updating…" }
        }
        match &*listed.read() {
            None => rsx! { p { class: "pharos-muted", "Loading…" } },
            Some(Err(e)) => rsx! { p { class: "pharos-error", role: "alert", "Couldn't load this library: {e}" } },
            Some(Ok((place, listing, page))) => on_source(
                &format!("{listing:?}"),
                rsx! {
                    PagedGrid {
                        first: page.clone(),
                        source: listing.clone(),
                        rail: Some(rail),
                        genres,
                        place: place.clone(),
                        restore,
                    }
                },
            ),
        }
    }
}

/// The id of the bar's Filters button, where the focus starts and returns.
pub const FILTERS_BUTTON_ID: &str = "pharos-filters-open";
/// The id of the bar's Sort button.
pub const SORT_BUTTON_ID: &str = "pharos-sort-open";
/// The id of the sort and filter sheet.
const FILTER_SHEET_ID: &str = "pharos-filter-sheet";
/// The id of the pill the sheet opens on: the chosen order, or the chosen
/// play state.
const FILTER_SHEET_START: &str = "pharos-filter-start";

/// Material "swap vert" and "filter list" glyphs.
const ICON_SORT: &str = "M16 17.01V10h-2v7.01h-3L15 21l4-3.99h-3zM9 3 5 6.99h3V14h2V6.99h3L9 3z";
const ICON_FILTER: &str = "M10 18h4v-2h-4v2zM3 6v2h18V6H3zm3 7h12v-2H6v2z";

/// The words for a direction in `order`: A to Z, or newest first.
pub fn direction_label(order: Order, descending: bool) -> &'static str {
    match (order, descending) {
        (Order::Name, false) => "A to Z",
        (Order::Name, true) => "Z to A",
        (_, true) => "Newest first",
        (_, false) => "Oldest first",
    }
}

/// The words for a play state; a book is read, not watched.
fn watched_label(watched: Watched, books: bool) -> &'static str {
    match (watched, books) {
        (Watched::Unwatched, false) => "Unwatched",
        (Watched::InProgress, false) => "In progress",
        (Watched::Watched, false) => "Watched",
        (Watched::Unwatched, true) => "Unread",
        (Watched::InProgress, true) => "Reading",
        (Watched::Watched, true) => "Read",
    }
}

/// The words for a 3D choice.
fn stereo_label(stereo: Option<bool>) -> &'static str {
    match stereo {
        None => "2D and 3D",
        Some(true) => "3D only",
        Some(false) => "2D only",
    }
}

/// The words for a choice about books that cannot be opened.
fn unreadable_label(unreadable: Unreadable) -> &'static str {
    match unreadable {
        Unreadable::Hide => "Hide",
        Unreadable::Show => "Show",
        Unreadable::Only => "Only",
    }
}

/// One way a [`Narrow`] leaves things out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facet {
    Watched,
    Genre,
    Stereo,
    /// Books no client can open (B1420).
    Unreadable,
}

impl Facet {
    /// `narrow` with this facet back to everything.
    pub fn cleared(self, narrow: &Narrow) -> Narrow {
        let mut next = narrow.clone();
        match self {
            Facet::Watched => next.watched = None,
            Facet::Genre => next.genre = None,
            Facet::Stereo => next.stereo = None,
            Facet::Unreadable => next.unreadable = Unreadable::Hide,
        }
        next
    }
}

/// The filters `narrow` has on, each with the words its pill shows, in
/// the order the sheet lists them (B1311). The order is not one: it is
/// on the Sort pill. A Books library's pills use a book's words.
pub fn active_filters(narrow: &Narrow, books: bool) -> Vec<(Facet, String)> {
    let mut on = Vec::new();
    if let Some(watched) = narrow.watched {
        on.push((Facet::Watched, watched_label(watched, books).to_owned()));
    }
    if let Some(genre) = &narrow.genre {
        on.push((Facet::Genre, genre.clone()));
    }
    if narrow.stereo.is_some() {
        on.push((Facet::Stereo, stereo_label(narrow.stereo).to_owned()));
    }
    if narrow.unreadable != Unreadable::Hide {
        on.push((
            Facet::Unreadable,
            format!("Can't open: {}", unreadable_label(narrow.unreadable)),
        ));
    }
    on
}

/// Which group of the sheet takes the focus as it opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opened {
    Sort,
    Filters,
}

/// The focus goes back to the pill that opened the sort and filter sheet
/// as it closes. The browser's modal hold does this too; the TV's does
/// not (V1283).
fn use_focus_back(open: Signal<Option<Opened>>) {
    let mut was_open = use_signal(|| None::<Opened>);
    use_effect(move || {
        let now = *open.read();
        if let (None, Some(opener)) = (now, *was_open.peek()) {
            super::focus_after_render(
                match opener {
                    Opened::Sort => SORT_BUTTON_ID,
                    Opened::Filters => FILTERS_BUTTON_ID,
                }
                .to_owned(),
            );
        }
        was_open.set(now);
    });
}

/// A grid that has only an order, a music library's albums, as one Sort
/// pill on the row of its tabs (B1334/V1305). It opens the sort and filter
/// sheet with only the Sort by and Order groups, so no `<select>` is left
/// to open the system's picker on a TV remote.
#[component]
fn SortPill(narrow: Signal<Narrow>) -> Element {
    let now = narrow.read().clone();
    let direction = direction_label(now.order, now.descending);
    let mut open = use_signal(|| None::<Opened>);
    use_focus_back(open);
    let genres = use_signal(Vec::new);
    rsx! {
        button {
            id: SORT_BUTTON_ID,
            class: "pharos-chip pharos-filter-pill pharos-sort-pill",
            r#type: "button",
            aria_haspopup: "dialog",
            aria_expanded: "{open.read().is_some()}",
            aria_controls: FILTER_SHEET_ID,
            aria_label: "Sort: {now.order.label()}, {direction}",
            onclick: move |_| open.set(Some(Opened::Sort)),
            Icon { path: ICON_SORT }
            span { "{now.order.label()} · {direction}" }
        }
        if let Some(opened) = *open.read() {
            FilterSheet { narrow, genres, grouped: None, opened, open, sort_only: true }
        }
    }
}

/// A library grid's sort and filters as one row (B1311/V1282): a Sort
/// pill naming the order, a Filters pill counting what is on, a pill per
/// filter on that takes it off, and Reset. Either pill opens the one sheet
/// that holds every choice, the same on a phone, a desktop and a TV; only
/// where it sits changes with the screen.
#[component]
fn FilterBar(
    narrow: Signal<Narrow>,
    genres: Signal<Vec<String>>,
    /// Whether films are grouped into box sets, on a Movies library (B1086).
    #[props(default)]
    grouped: Option<Signal<bool>>,
    /// Whether to offer the choice about books that cannot be opened: a
    /// Books library (B1420).
    #[props(default)]
    books: bool,
) -> Element {
    let now = narrow.read().clone();
    let direction = direction_label(now.order, now.descending);
    let on = active_filters(&now, books);
    let count = on.len();
    let mut open = use_signal(|| None::<Opened>);
    use_focus_back(open);
    let mut narrow = narrow;
    let expanded = open.read().is_some();
    rsx! {
        div { class: "pharos-filters", role: "group", aria_label: "Sort and filter",
            button {
                id: SORT_BUTTON_ID,
                class: "pharos-chip pharos-filter-pill",
                r#type: "button",
                aria_haspopup: "dialog",
                aria_expanded: "{expanded}",
                aria_controls: FILTER_SHEET_ID,
                aria_label: "Sort: {now.order.label_in(books)}, {direction}",
                onclick: move |_| open.set(Some(Opened::Sort)),
                Icon { path: ICON_SORT }
                span { "{now.order.label_in(books)} · {direction}" }
            }
            button {
                id: FILTERS_BUTTON_ID,
                class: "pharos-chip pharos-filter-pill",
                "data-on": (count > 0).then_some("true"),
                r#type: "button",
                aria_haspopup: "dialog",
                aria_expanded: "{expanded}",
                aria_controls: FILTER_SHEET_ID,
                aria_label: if count == 0 { "Filters".to_owned() } else { format!("Filters, {count} on") },
                onclick: move |_| open.set(Some(Opened::Filters)),
                Icon { path: ICON_FILTER }
                span { "Filters" }
                if count > 0 {
                    span { class: "pharos-filter-count", aria_hidden: "true", "{count}" }
                }
            }
            for (facet, label) in on {
                button {
                    key: "{facet:?}",
                    class: "pharos-chip pharos-filter-pill pharos-filter-on",
                    r#type: "button",
                    aria_label: "Remove filter: {label}",
                    onclick: move |_| {
                        let next = facet.cleared(&narrow.read());
                        narrow.set(next);
                    },
                    span { "{label}" }
                    span { class: "pharos-filter-x", aria_hidden: "true", "✕" }
                }
            }
            if now != Narrow::default() {
                button {
                    class: "pharos-chip pharos-filter-pill pharos-filter-reset",
                    r#type: "button",
                    onclick: move |_| narrow.set(Narrow::default()),
                    "Reset filters"
                }
            }
        }
        if let Some(opened) = *open.read() {
            FilterSheet { narrow, genres, grouped, opened, open, books }
        }
    }
}

/// Every sort and filter choice as a row of pills (B1311/V1282): a bottom
/// sheet on a phone, a panel at the right on a wider screen or a TV. Pills,
/// not `<select>`s, so a D-pad walks them like any other control, and the
/// dialog is modal so it never walks out to the grid behind (V1283). A
/// choice applies at once; Done, Escape, the remote's Back or a tap
/// outside closes it and gives the focus back to the pill that opened it.
#[component]
fn FilterSheet(
    narrow: Signal<Narrow>,
    genres: Signal<Vec<String>>,
    grouped: Option<Signal<bool>>,
    opened: Opened,
    open: Signal<Option<Opened>>,
    /// Only the Sort by and Order groups, for a grid with no filters: a
    /// music library's albums (B1334).
    #[props(default)]
    sort_only: bool,
    /// Offer the choice about books that cannot be opened (B1420).
    #[props(default)]
    books: bool,
) -> Element {
    super::views::use_modal_hold(".pharos-filter-sheet-root");
    let mut open = open;
    let mut narrow = narrow;
    // The remote's Back closes the sheet and stays on the page.
    use_hook(move || {
        std::rc::Rc::new(platform::on_back(move || {
            let shown = open.peek().is_some();
            if shown {
                open.set(None);
            }
            shown
        }))
    });
    let now = narrow.read().clone();
    let genre = now.genre.clone().unwrap_or_default();
    let mut offered = genres.read().clone();
    // A chosen genre stays offered while the list reloads.
    if !genre.is_empty() && !offered.contains(&genre) {
        offered.insert(0, genre.clone());
    }
    let directions = [false, true].map(|d| (d, direction_label(now.order, d)));
    let watched: [(Option<Watched>, &str); 4] = [
        (None, "All"),
        (
            Some(Watched::Unwatched),
            watched_label(Watched::Unwatched, books),
        ),
        (
            Some(Watched::InProgress),
            watched_label(Watched::InProgress, books),
        ),
        (
            Some(Watched::Watched),
            watched_label(Watched::Watched, books),
        ),
    ];
    let stereo = [None, Some(true), Some(false)];
    let played_title = if books { "Read" } else { "Watched" };
    // The chosen pill of the group the sheet opened on takes the focus once
    // the sheet is in the page, so a remote starts on what is chosen.
    use_hook(|| super::focus_after_render(FILTER_SHEET_START.to_owned()));
    rsx! {
        div { class: "pharos-filter-sheet-root",
            div { class: "pharos-sheet-scrim", onclick: move |_| open.set(None) }
            div {
                id: FILTER_SHEET_ID,
                class: "pharos-sheet",
                role: "dialog",
                "aria-modal": "true",
                // A click on the sheet's text focuses the sheet, not the
                // page behind it, so Escape still reaches it.
                tabindex: "-1",
                aria_labelledby: "pharos-filter-sheet-title",
                onkeydown: move |evt: KeyboardEvent| {
                    if evt.key() == Key::Named(NamedKey::Escape) {
                        evt.prevent_default();
                        evt.stop_propagation();
                        open.set(None);
                    }
                },
                div { class: "pharos-sheet-head",
                    h2 { id: "pharos-filter-sheet-title", if sort_only { "Sort" } else { "Sort and filter" } }
                }
                div { class: "pharos-sheet-body",
                    SheetGroup { title: "Sort by",
                        for order in Order::ALL {
                            button {
                                key: "{order.token()}",
                                class: "pharos-chip",
                                r#type: "button",
                                aria_pressed: "{order == now.order}",
                                id: (opened == Opened::Sort && order == now.order).then_some(FILTER_SHEET_START),
                                onclick: move |_| {
                                    if narrow.read().order != order {
                                        let next = narrow.read().ordered(order);
                                        narrow.set(next);
                                    }
                                },
                                "{order.label_in(books)}"
                            }
                        }
                    }
                    SheetGroup { title: "Order",
                        for (descending, label) in directions {
                            button {
                                key: "{descending}",
                                class: "pharos-chip",
                                r#type: "button",
                                aria_pressed: "{descending == now.descending}",
                                onclick: move |_| narrow.with_mut(|n| n.descending = descending),
                                "{label}"
                            }
                        }
                    }
                    if !sort_only {
                        SheetGroup { title: played_title,
                            for (state, label) in watched {
                                button {
                                    key: "{label}",
                                    class: "pharos-chip",
                                    r#type: "button",
                                    aria_pressed: "{state == now.watched}",
                                    id: (opened == Opened::Filters && state == now.watched).then_some(FILTER_SHEET_START),
                                    onclick: move |_| narrow.with_mut(|n| n.watched = state),
                                    "{label}"
                                }
                            }
                        }
                        SheetGroup { title: "Genre",
                            button {
                                class: "pharos-chip",
                                r#type: "button",
                                aria_pressed: "{genre.is_empty()}",
                                onclick: move |_| narrow.with_mut(|n| n.genre = None),
                                "All genres"
                            }
                            for g in offered {
                                button {
                                    key: "{g}",
                                    class: "pharos-chip",
                                    r#type: "button",
                                    aria_pressed: "{g == genre}",
                                    onclick: {
                                        let g = g.clone();
                                        move |_| {
                                            let g = g.clone();
                                            narrow.with_mut(|n| n.genre = Some(g));
                                        }
                                    },
                                    "{g}"
                                }
                            }
                        }
                        // A book has no 3D version to filter on.
                        if !books {
                            SheetGroup { title: "3D",
                                for choice in stereo {
                                    button {
                                        key: "{choice:?}",
                                        class: "pharos-chip",
                                        r#type: "button",
                                        aria_pressed: "{choice == now.stereo}",
                                        onclick: move |_| narrow.with_mut(|n| n.stereo = choice),
                                        "{stereo_label(choice)}"
                                    }
                                }
                            }
                        }
                        if books {
                            SheetGroup { title: "Can't open",
                                for choice in [Unreadable::Hide, Unreadable::Show, Unreadable::Only] {
                                    button {
                                        key: "{unreadable_label(choice)}",
                                        class: "pharos-chip",
                                        r#type: "button",
                                        aria_pressed: "{choice == now.unreadable}",
                                        onclick: move |_| narrow.with_mut(|n| n.unreadable = choice),
                                        "{unreadable_label(choice)}"
                                    }
                                }
                            }
                        }
                        if let Some(mut grouped) = grouped {
                            SheetGroup { title: "Collections",
                                for (on, label) in [(true, "Grouped"), (false, "Each film")] {
                                    button {
                                        key: "{on}",
                                        class: "pharos-chip",
                                        r#type: "button",
                                        aria_pressed: "{on == *grouped.read()}",
                                        onclick: move |_| {
                                            keep_collections(on);
                                            grouped.set(on);
                                        },
                                        "{label}"
                                    }
                                }
                            }
                        }
                    }
                }
                div { class: "pharos-sheet-foot",
                    button {
                        class: "pharos-button pharos-button-secondary",
                        r#type: "button",
                        disabled: now == Narrow::default(),
                        onclick: move |_| narrow.set(Narrow::default()),
                        "Reset all"
                    }
                    button {
                        class: "pharos-button",
                        r#type: "button",
                        onclick: move |_| open.set(None),
                        "Done"
                    }
                }
            }
        }
    }
}

/// One labelled row of pills in the sort and filter sheet.
#[component]
fn SheetGroup(title: &'static str, children: Element) -> Element {
    rsx! {
        div { class: "pharos-sheet-group", role: "group", aria_label: title,
            h3 { aria_hidden: "true", "{title}" }
            div { class: "pharos-sheet-pills", {children} }
        }
    }
}

/// The device key of whether a Movies library groups its films into their
/// box sets (B1086).
pub const COLLECTIONS_KEY: &str = "pharos.library.collections";

/// Whether a Movies library groups its films into box sets, from what the
/// device keeps under [`COLLECTIONS_KEY`]: on unless turned off.
pub fn collections_on(kept: Option<&str>) -> bool {
    kept != Some("off")
}

/// [`collections_on`] for this device; a failed read keeps the default.
fn stored_collections() -> bool {
    match platform::stored_theme(COLLECTIONS_KEY) {
        Ok(kept) => collections_on(kept.as_deref()),
        Err(e) => {
            platform::warn(&format!("pharos: collections choice not read: {e}"));
            collections_on(None)
        }
    }
}

/// Keeps the device's choice to group films into box sets.
fn keep_collections(on: bool) {
    if let Err(e) = platform::store_theme(COLLECTIONS_KEY, if on { "on" } else { "off" }) {
        platform::warn(&format!("pharos: collections choice not kept: {e}"));
    }
}

/// The `id` of the tile the scroll sentinel watches.
const SENTINEL_ID: &str = "pharos-more-sentinel";

/// The `id` of the marker after the last tile. A jump to the bottom (End,
/// a fling) passes the lead tile without it ever being in view, so the
/// observer watches this too.
const END_ID: &str = "pharos-more-end";

/// What a grid asks its pager for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    /// The next page, as the viewer nears the end or presses the button.
    Next(Trigger),
    /// Every page through the tile at this offset, for a jump to a letter.
    Through(u32),
}

/// A grid that loads the rest of its listing as the viewer nears the end
/// (V237): an observer on a tile `SENTINEL_LEAD` before the last, and on
/// the end of the list, asks for the next page, and a button does the same by
/// hand and retries a failure (V237; B294 was the dead end this replaces).
/// A library's grid also jumps by section, letters in name order (V252) and
/// years in a date order (B317/V256): the rail on the right goes straight to
/// one, and Shift+wheel steps to the next or previous, reading ahead through
/// the pages in between. Given a `place`, a `sessionStorage` key, it keeps
/// there where the viewer is and, to `restore`, opens there again (B560).
#[component]
fn PagedGrid(
    first: Page,
    source: Listing,
    rail: Option<Rail>,
    genres: Option<Signal<Vec<String>>>,
    place: Option<String>,
    #[props(default)] restore: bool,
    #[props(default)] square: Option<bool>,
    #[props(default)] chain: Option<Chain>,
) -> Element {
    let ctx = use_context::<Ctx>();
    let shown = try_use_context::<ShownLibrary>();
    let indexed_from = shown.clone();
    let mut pager = use_signal(|| Pager::new(first.clone()));
    // The observer and the button fire outside any one render, so both send
    // here; `Pager::begin` is what keeps a second request out while one is
    // in flight.
    let paged = source.clone();
    let chained = chain.clone();
    let requests = use_coroutine(move |mut rx: UnboundedReceiver<Ask>| {
        let paged = paged.clone();
        let chained = chained.clone();
        let shown = shown.clone();
        async move {
            while let Some(ask) = rx.next().await {
                let claimed = match ask {
                    Ask::Next(trigger) => pager.write().begin(trigger).map(|s| (s, GRID_PAGE)),
                    Ask::Through(target) => {
                        pager.write().begin_through(target, GRID_PAGE, JUMP_PAGE)
                    }
                };
                let Some((start, limit)) = claimed else {
                    continue;
                };
                let Some(api) = reads_from(shown.as_ref(), Some(&ctx)) else {
                    pager.write().fail(NOT_SIGNED_IN);
                    continue;
                };
                // One listing, or the part of a chain this position is in.
                let (source, start, limit, chain) = match &chained {
                    Some(c) => {
                        let (part, start, limit) = c.step(start, limit);
                        (
                            c.listing(part).clone(),
                            start,
                            limit,
                            Some((c.clone(), part)),
                        )
                    }
                    None => (paged.clone(), start, limit, None),
                };
                spawn(async move {
                    let asked = platform::now_ms();
                    let result = fetch_more(
                        &api,
                        call,
                        &source,
                        start,
                        limit,
                        |line| platform::warn(&line),
                        platform::report_event,
                    )
                    .await;
                    platform::info(&format!(
                        "pharos: grid page start={start} limit={limit} ok={} ms={:.0}",
                        result.is_ok(),
                        platform::now_ms() - asked
                    ));
                    match result {
                        Ok(page) => match chain {
                            Some((c, part)) => {
                                let whole = c.whole(part, page.total, pager.peek().total());
                                pager.write().land_as(page, whole);
                            }
                            None => pager.write().land(page),
                        },
                        Err(e) => {
                            if e.needs_sign_in() {
                                let mut machine = ctx.machine;
                                machine.write().apply(Event::NeedsSignIn);
                            }
                            pager.write().fail(e.to_string());
                        }
                    }
                });
            }
        }
    });
    // The grid keeps its loaded pages through a screen reload, so a mark
    // stored from one of its tiles is shown on that tile here (V1160).
    // The mark standing when the grid mounts is older than its pages, which
    // already show it or something newer, so only later ones apply.
    let stored = try_use_context::<StoredMark>();
    let mounted = use_hook(|| std::rc::Rc::new(std::cell::Cell::new(false)));
    use_effect(move || {
        let last = stored.and_then(|s| *s.0.read());
        if !mounted.replace(true) {
            return;
        }
        if let Some((id, played)) = last {
            if pager.peek().items().iter().any(|i| i.id == id) {
                pager.write().mark(id, played);
            }
        }
    });
    // An "In progress" grid offers each tile's watched mark (B1200/V1160).
    let mark = source.watched == Some(Watched::InProgress);
    let mut watch = use_signal(|| None::<platform::SentinelWatch>);
    // Runs once the tiles are in the page, and again after every change to
    // the pager so the observer is re-armed on the tile that is now
    // `SENTINEL_LEAD` from the end (it reports a tile already in view).
    use_effect(move || {
        let armed = pager.read().sentinel().is_some();
        platform::lead_lazy_art();
        watch.set(if armed {
            platform::watch_sentinel(&[SENTINEL_ID, END_ID], move || {
                requests.send(Ask::Next(Trigger::Scroll))
            })
        } else {
            None
        });
    });

    // Where each section starts, and the genres for the filter bar: kept
    // from the last time this listing was open, until the library changes,
    // so coming back to the grid does not wait on it again (B1417).
    let indexed = source.clone();
    let revision = try_use_context::<super::live::LibraryRev>();
    let index = use_resource(move || {
        let listing = indexed.clone();
        // A watched mark can change what a watched filter's listing holds.
        // The device's library and the server's index the same listing
        // differently; a switch between them fetches the index afresh.
        // Under a shown listing, its library's, which a switch does not
        // change until the listing is replaced.
        let device = match indexed_from.as_ref() {
            Some(shown) => matches!(shown.library, super::source::Library::Device(_))
                .then_some(shown.generation),
            None => ctx
                .offline
                .read()
                .is_some()
                .then(super::offline_device::library_generation),
        };
        let key = index_key(
            &listing,
            revision.map_or(0, |r| (r.0)()),
            (ctx.marks)(),
            device,
        );
        let indexed_from = indexed_from.clone();
        async move {
            if let Some(kept) = kept_index(&key) {
                return Some(kept);
            }
            let api = reads_from(indexed_from.as_ref(), Some(&ctx))?;
            match api.index(&call("browse", "index"), &listing).await {
                Ok(index) => {
                    keep_index(key, index.clone());
                    Some(index)
                }
                Err(e) => {
                    platform::warn(&format!(
                        "pharos: browse {} index failed: {e}",
                        listing.parent
                    ));
                    None
                }
            }
        }
    });
    use_effect(move || {
        if let (Some(Some(index)), Some(mut genres)) = (&*index.read(), genres) {
            if *genres.peek() != index.genres {
                genres.set(index.genres.clone());
            }
        }
    });
    let starts = use_memo(move || match &*index.read() {
        Some(Some(ListIndex { letters, .. })) => letters.clone(),
        _ => Vec::new(),
    });

    // A jump: the tile to bring to the top, once its page is in, and the
    // tile last jumped to, which Shift+wheel steps on from while in view.
    // Coming back to the grid is a jump to where the viewer was, its tile
    // set back as far below the top as it was (`land`).
    // A kept grid with nowhere to come back to opens at the top, not
    // wherever the page it replaced was scrolled to.
    let opened = use_hook(platform::now_ms);
    let saved = use_hook(|| {
        let saved = place.as_deref().filter(|_| restore).and_then(read_place);
        if place.is_some() && saved.is_none() {
            platform::scroll_to_top();
        }
        saved
    });
    let arrive_from = saved.map_or(0, |(tile, _)| usize::try_from(tile).unwrap_or(usize::MAX));
    let mut jump = use_signal(|| saved.map(|(tile, _)| tile));
    let mut land = use_signal(|| saved.map(|(_, top)| top));
    let mut cursor = use_signal(|| None::<u32>);
    // On a TV only the rows near the screen are in the page (B1406/V1376):
    // where the grid stands, as the page last said, and the tile it is being
    // moved to, kept in the page until the page reports a later placement
    // than the one current when the move began.
    let mut view = use_signal(|| None::<grid_window::GridView>);
    let mut anchor = use_signal(|| saved.map(|(tile, _)| (tile, platform::grid_seq())));
    use_hook(move || {
        std::rc::Rc::new(platform::on_grid_view(move |seen| {
            if anchor.peek().is_some_and(|(_, seq)| seen.seq > seq) {
                anchor.set(None);
            }
            if *view.peek() != Some(seen) {
                view.set(Some(seen));
            }
        }))
    });
    let windowed = platform::WINDOWED_GRID;
    let measured = use_memo(move || view.read().is_some());
    let counted = chain.clone();
    let window = use_memo(move || {
        let state = pager.read();
        let count = match &counted {
            Some(c) => c.shown(state.items()).len(),
            None => state.items().len(),
        };
        match (windowed, *view.read()) {
            (false, _) => Window::all(count),
            (true, None) => Window::first(count),
            (true, Some(seen)) => {
                let at = anchor.read().and_then(|(t, _)| usize::try_from(t).ok());
                grid_window::window(&seen, count, at)
            }
        }
    });
    // The page measures the grid once it is in, and again whenever the
    // tiles kept change, so a move settles on the rows it lands among.
    use_effect(move || {
        let _ = window();
        if windowed {
            platform::measure_grid();
        }
    });
    // The tile `SENTINEL_LEAD` from the end may not be in the page to be
    // seen: the next page loads once it is among the tiles kept, counted
    // among those shown, which a chain thins.
    let thinned = chain.clone();
    use_effect(move || {
        let kept = window();
        // A jump past the loaded tiles keeps none, and loads its own pages
        // (`Ask::Through`) in bigger steps.
        if !windowed || !measured() || kept.from >= kept.to || jump.peek().is_some() {
            return;
        }
        let state = pager.read();
        let shown = match &thinned {
            Some(c) => c.shown(state.items()).len(),
            None => state.items().len(),
        };
        // A held arrow crosses rows faster than a page loads, so the TV asks
        // further ahead than the browser's sentinel (B1418).
        let sentinel = state
            .has_more()
            .then(|| shown.saturating_sub(WINDOWED_LEAD));
        if sentinel.is_some_and(|s| kept.to > s) {
            requests.send(Ask::Next(Trigger::Scroll));
        }
    });
    use_effect(move || {
        let Some(target) = jump() else {
            return;
        };
        // A TV keeps the tile's row in the page once it knows where its rows
        // fall.
        if windowed && !measured() {
            return;
        }
        // The rail takes room from the grid when it appears, which moves
        // the rows; a place to come back to waits for it.
        if rail.is_some() && land.peek().is_some() && index.read().is_none() {
            return;
        }
        let state = pager.read();
        let loaded = u32::try_from(state.items().len()).unwrap_or(u32::MAX);
        if target < loaded {
            let kept = land.take();
            if kept.is_some() {
                // How long a grid coming back took to put its place back,
                // from mounting (B1417).
                platform::info(&format!(
                    "pharos: grid restore asked tile={target} loaded={loaded} ms={:.0}",
                    platform::now_ms() - opened
                ));
            }
            let placed = match kept {
                Some(top) => platform::scroll_tile_to(target, top),
                None => platform::scroll_to_tile(target),
            };
            // The warp's pull was measured before the page scrolled the
            // arriving tiles into view.
            if placed && kept.is_some() {
                platform::stage_arrival(true);
            }
            if !placed {
                // A kept place that cannot be reached opens at the top (V470).
                if kept.is_some() {
                    platform::scroll_to_top();
                }
                platform::warn(&format!(
                    "pharos: grid tile {target} not in the page to scroll to ms={:.0}",
                    platform::now_ms() - opened
                ));
            }
            jump.set(None);
        } else if state.failed() || !state.has_more() {
            if land.take().is_some() {
                platform::info(&format!(
                    "pharos: grid restore abandoned tile={target} loaded={loaded} failed={} ms={:.0}",
                    state.failed(),
                    platform::now_ms() - opened
                ));
                platform::scroll_to_top();
            }
            anchor.set(None);
            jump.set(None);
        } else if !state.in_flight() {
            requests.send(Ask::Through(target));
        }
    });
    // Not while a jump is under way: its pages are still landing. `try_peek`:
    // this also runs as the grid is torn down, when the signal may be gone.
    let keep_place = move |key: &str| {
        if jump.try_peek().map_or(true, |j| j.is_some()) {
            return;
        }
        let Some(at) = platform::first_visible_tile() else {
            return;
        };
        let Some(top) = platform::tile_top(at) else {
            return;
        };
        if let Err(e) = platform::session_set(key, &format!("{at} {top}")) {
            platform::warn(&format!("pharos: grid place not kept: {e}"));
        }
    };
    // Kept once scrolling settles, or on a click inside the settle delay
    // (following a tile's link), never as the grid goes: by then the next
    // view has moved the page (V470).
    use_hook(move || {
        place.map(|key| std::rc::Rc::new(platform::on_scroll_settled(move || keep_place(&key))))
    });
    let mut go = move |target: u32| {
        land.set(None);
        cursor.set(Some(target));
        anchor.set(Some((target, platform::grid_seq())));
        jump.set(Some(target));
    };
    let mut wheel = use_signal(Wheel::default);
    use_hook(move || {
        rail.is_some().then(|| {
            std::rc::Rc::new(platform::on_shift_wheel(move |turn| {
                let steps = wheel.write().feed(turn);
                if steps == 0 {
                    return;
                }
                let here = cursor
                    .peek()
                    .filter(|&c| platform::tile_in_view(c))
                    .or_else(platform::first_visible_tile)
                    .unwrap_or(0);
                let starts = starts.peek();
                let mut at = here;
                for _ in 0..steps.unsigned_abs() {
                    match letters::step(&starts, at, steps > 0) {
                        Some(next) => at = next,
                        None => break,
                    }
                }
                if at != here {
                    go(at);
                }
            }))
        })
    });

    let state = pager.read();
    let shown: Vec<Item> = match &chain {
        Some(c) => c.shown(state.items()).into_iter().cloned().collect(),
        None => state.items().to_vec(),
    };
    // The sentinel is a place among the tiles shown, which a chain thins.
    let sentinel = state
        .has_more()
        .then(|| shown.len().saturating_sub(SENTINEL_LEAD));
    let page = Page {
        items: shown,
        total: state.total(),
        start: 0,
    };
    let label = if state.in_flight() {
        "Loading…"
    } else if state.failed() {
        "Try again"
    } else {
        "Show more"
    };
    let starts = starts.read().clone();
    let current = cursor()
        .and_then(|at| letters::letter_at(&starts, at))
        .map(str::to_owned);
    // Every letter, the ones the listing lacks greyed out; or the years the
    // listing holds, every few when there are many.
    let buttons: Vec<(String, Option<u32>)> = match rail {
        _ if starts.is_empty() => Vec::new(),
        None => Vec::new(),
        Some(Rail::Letters) => LETTERS
            .iter()
            .map(|l| {
                let label = l.to_string();
                let start = letters::start_of(&starts, &label);
                (label, start)
            })
            .collect(),
        Some(Rail::Years) => letters::shown(&starts)
            .into_iter()
            .map(|(label, start)| (label, Some(start)))
            .collect(),
    };
    // A thinned rail of years marks the shown year at or before the one in
    // view.
    let marked = current.as_deref().and_then(|c| {
        let at = letters::start_of(&starts, c)?;
        buttons
            .iter()
            .filter(|(_, s)| s.is_some_and(|s| s <= at))
            .max_by_key(|(_, s)| *s)
            .map(|(l, _)| l.clone())
    });
    let years = rail == Some(Rail::Years);
    rsx! {
        if !buttons.is_empty() {
            nav {
                class: if years { "pharos-letters pharos-years" } else { "pharos-letters" },
                aria_label: if years { "Jump to year" } else { "Jump to letter" },
                super::root_data::RootFlag { name: super::root_data::LETTERS }
                if years {
                    super::root_data::RootFlag { name: super::root_data::YEARS }
                }
                for (label, start) in buttons {
                    button {
                        key: "{label}",
                        class: "pharos-letter",
                        r#type: "button",
                        disabled: start.is_none(),
                        "aria-current": if marked.as_deref() == Some(label.as_str()) { "true" },
                        aria_label: if label == "#" {
                            if years { "No date" } else { "Numbers and symbols" }
                        },
                        onclick: move |_| {
                            if let Some(start) = start {
                                go(start);
                            }
                        },
                        "{label}"
                    }
                }
            }
        }
        PosterList { page, square, sentinel, arrive_from, mark, window: window() }
        if state.has_more() {
            div { id: END_ID, aria_hidden: "true" }
            p { class: "pharos-muted", "Showing {state.items().len()} of {state.total()}." }
            button {
                class: "pharos-button",
                r#type: "button",
                disabled: state.in_flight(),
                onclick: move |_| requests.send(Ask::Next(Trigger::Button)),
                "{label}"
            }
            PageFailure { reason: state.failure().map(str::to_owned) }
        }
    }
}

/// A page's failure while paging, when there is no connection to the
/// server to ask.
const NOT_SIGNED_IN: &str = "not signed in";

/// Why the next page did not load, beside its "Try again" (FR-210, A20).
#[component]
fn PageFailure(reason: Option<String>) -> Element {
    rsx! {
        if let Some(reason) = reason {
            p { class: "pharos-error pharos-page-failure", role: "alert",
                "Couldn't load more: {reason}"
            }
        }
    }
}

/// Posters for a page, with the empty and "more than shown" notes.
#[component]
fn PosterGrid(page: Page, square: Option<bool>) -> Element {
    rsx! {
        PosterList { page: page.clone(), square }
        MoreNote { page }
    }
}

/// How many tiles play the library transition (V476), from the first one
/// in view: more than a TV or desktop screen shows at once, so no tile in
/// view sits still while the ones before it arrive, and later pages land
/// without one.
const ARRIVING_TILES: usize = 60;

/// How many tiles before the one a grid reopens at also arrive (B579): a
/// place near the end of a library cannot be scrolled to the top of the
/// screen, so up to a screen of tiles above it stays in view.
const ARRIVING_LEAD: usize = 30;

/// The class and stagger of the tile at `at` in a grid that opens with the
/// tile at `from` at the top of the screen: the [`ARRIVING_LEAD`] tiles
/// before it and the [`ARRIVING_TILES`] from it carry `pharos-arrive`, and a
/// scattered place for the rain (`--fx-r`, 0 to 10); the rest carry none.
/// Each one's place in the wave comes from where it sits on screen
/// (web.rs `stage_arrival`, B578).
fn arrival(at: usize, from: usize, album: bool) -> (Option<&'static str>, Option<String>) {
    let album_class = album.then_some("pharos-album-tile");
    let first = from.saturating_sub(ARRIVING_LEAD);
    if at < first || at >= from + ARRIVING_TILES {
        return (album_class, None);
    }
    let class = if album {
        "pharos-album-tile pharos-arrive"
    } else {
        "pharos-arrive"
    };
    (Some(class), Some(format!("--fx-r: {}", (at * 7) % 11)))
}

/// The row and column on screen of each arriving tile, given each one's
/// top and height in page px in grid order and the page px at the top of
/// the viewport: the wave runs corner to corner by row plus column (B578)
/// and the flip turns row by row (V492), whatever the grid's width. Rows
/// count from the first that reaches into view, so a grid reopened part way
/// down starts its wave on screen (B579); rows above it are all row 0.
pub fn arrival_cells(tiles: &[(f64, f64)], view_top: f64) -> Vec<(usize, usize)> {
    // A tile starts a new row once its top is clearly below the row's.
    const SAME_ROW_PX: f64 = 1.0;
    let mut cells = Vec::with_capacity(tiles.len());
    let (mut row, mut col) = (0_usize, 0_usize);
    let mut row_top = tiles.first().map(|(top, _)| *top).unwrap_or_default();
    let mut first_in_view = None;
    for (at, (top, height)) in tiles.iter().enumerate() {
        if at > 0 && *top > row_top + SAME_ROW_PX {
            row += 1;
            col = 0;
            row_top = *top;
        } else if at > 0 {
            col += 1;
        }
        if first_in_view.is_none() && top + height > view_top {
            first_in_view = Some(row);
        }
        cells.push((row, col));
    }
    let skip = first_in_view.unwrap_or_default();
    cells
        .into_iter()
        .map(|(row, col)| (row.saturating_sub(skip), col))
        .collect()
}

/// How far the warp carries an arriving tile (V492): the offset in CSS px
/// from the tile's centre to the viewport's, which it flies out from, and
/// its distance from there as a share of the viewport's half diagonal (0 at
/// the middle, 1 at a corner, at most 2 below the fold), which orders the
/// ripple. `tile` is its left, top, width and height in viewport px.
pub fn arrival_pull(tile: (f64, f64, f64, f64), view: (f64, f64)) -> (f64, f64, f64) {
    const FARTHEST: f64 = 2.0;
    let (left, top, width, height) = tile;
    let (half_w, half_h) = (view.0 / 2.0, view.1 / 2.0);
    let dx = half_w - (left + width / 2.0);
    let dy = half_h - (top + height / 2.0);
    let corner = half_w.hypot(half_h);
    let share = if corner > 0.0 {
        (dx.hypot(dy) / corner).min(FARTHEST)
    } else {
        0.0
    };
    (dx, dy, share)
}

/// How many tiles past those kept a TV grid asks for its next page (B1418):
/// two pages, about two seconds of a held arrow at 9 across. Pages past
/// the screen add no tiles to the page, so loading them early is cheap.
const WINDOWED_LEAD: usize = 2 * GRID_PAGE as usize;

/// How many listings' indexes are kept (B1417): a few libraries and the
/// orders and filters last used in them.
const KEPT_INDEXES: usize = 8;

/// Each listing's index as last fetched, most recent last.
static INDEXES: std::sync::Mutex<Vec<(String, ListIndex)>> = std::sync::Mutex::new(Vec::new());

/// The library the shown listing was read from, and the source switch it
/// belongs to (spec 049). The browse screen provides it with each listing
/// it shows and remounts it when a load from the other library lands; until
/// then the grids under it page, index and play through it, so a page from
/// one library is never followed by pages from the other.
#[derive(Clone)]
pub struct ShownLibrary {
    pub generation: u32,
    pub library: super::source::Library,
}

impl PartialEq for ShownLibrary {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
    }
}

/// Provides [`ShownLibrary`] to the listing under it.
#[component]
pub fn ReadFrom(shown: ShownLibrary, children: Element) -> Element {
    use_context_provider(|| shown.clone());
    children
}

/// Where a grid's later reads go: the shown listing's library while it is
/// the device's; the server as it is now (its current sign-in) while the
/// shown listing is the server's; the selected library outside a listing.
fn reads_from(shown: Option<&ShownLibrary>, ctx: Option<&Ctx>) -> Option<super::source::Library> {
    use super::source::Library;
    let now = ctx.and_then(Ctx::peek_library);
    match (shown.map(|s| &s.library), now) {
        (None, now) => now,
        (Some(Library::Device(device)), _) => Some(Library::Device(device.clone())),
        (Some(Library::Server(_)), Some(now @ Library::Server(_))) => Some(now),
        // Offline with the server's listing still up: its reads fail as
        // offline, not as another library's pages.
        (Some(Library::Server(old)), Some(Library::Device(_))) => {
            Some(Library::Server(old.clone()))
        }
        (Some(Library::Server(_)), None) => None,
    }
}

/// [`remount_on`] keyed also to which library the screens read: a switch
/// between the server's and the device's (or a new snapshot of the device)
/// mounts a new grid, so no pager keeps the other library's pages or
/// offsets, and the old one's replies land on nothing. The browse screen
/// also remounts its whole listing when a load from the other library lands,
/// so a grid mounted from the old listing during the switch is replaced too.
fn on_source(key: &str, body: Element) -> Element {
    remount_on(
        &format!("{} {key}", super::offline_device::library_generation()),
        body,
    )
}

/// Bumped as the account signs out, so an index fetched for one account,
/// even one still in flight, is never kept for the next.
static INDEX_ACCOUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The key a listing's index is kept under: the account, the library
/// revision and the watched marks it was fetched at, which library answered
/// (the server's, or the device's snapshot by its generation), and the
/// listing, so a change to any fetches it again.
fn index_key(listing: &Listing, revision: u32, marks: u32, device: Option<u32>) -> String {
    let account = INDEX_ACCOUNT.load(std::sync::atomic::Ordering::Relaxed);
    let from = device.map_or_else(|| "server".to_owned(), |g| format!("device{g}"));
    format!("{account} {from} {revision} {marks} {listing:?}")
}

/// Drops every kept index: the account signed out (B1417).
pub fn forget_indexes() {
    INDEX_ACCOUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    INDEXES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn kept_index(key: &str) -> Option<ListIndex> {
    let mut kept = INDEXES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reuse_newest(&mut kept, key)
}

/// The value under `key`, made the newest, so the least recently used goes
/// first.
fn reuse_newest<V: Clone>(kept: &mut Vec<(String, V)>, key: &str) -> Option<V> {
    let at = kept.iter().position(|(k, _)| k == key)?;
    let entry = kept.remove(at);
    let value = entry.1.clone();
    kept.push(entry);
    Some(value)
}

fn keep_index(key: String, index: ListIndex) {
    let mut kept = INDEXES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    keep_newest(&mut kept, key, index, KEPT_INDEXES);
}

/// Puts `value` under `key` as the newest of at most `most` entries.
fn keep_newest<V>(kept: &mut Vec<(String, V)>, key: String, value: V, most: usize) {
    kept.retain(|(k, _)| *k != key);
    kept.push((key, value));
    let over = kept.len().saturating_sub(most);
    kept.drain(..over);
}

/// The keys of a windowed grid's spacers, apart from any tile's id.
const SPACER_BEFORE: &str = "pharos-grid-before";
const SPACER_AFTER: &str = "pharos-grid-after";

/// The tiles of a page; the one at `sentinel` carries [`SENTINEL_ID`].
#[component]
fn PosterList(
    page: Page,
    square: Option<bool>,
    sentinel: Option<usize>,
    #[props(default)] arrive_from: usize,
    /// Each tile gets a button that marks it watched, or unwatched again.
    #[props(default)]
    mark: bool,
    /// The tiles kept in the page, the rest held open by spacers (B1406);
    /// every tile when `None`.
    #[props(default)]
    window: Option<Window>,
) -> Element {
    // Each tile that arrives is placed in the wave by where it sits on
    // screen, once it is in the page.
    let count = page.items.len();
    use_effect(use_reactive!(|count| {
        let _ = count;
        platform::stage_arrival(false);
    }));
    let class = match square {
        Some(true) => "pharos-grid pharos-grid-square",
        _ => "pharos-grid",
    };
    let kept = window.unwrap_or(Window::all(count));
    let (from, to) = (kept.from.min(count), kept.to.min(count));
    let tiles = page
        .items
        .iter()
        .enumerate()
        .skip(from)
        .take(to.saturating_sub(from))
        .map(|(at, item)| {
            let arrive = arrival(at, arrive_from, item.kind == ItemKind::Album);
            (at, item, arrive)
        });
    rsx! {
        if page.items.is_empty() {
            p { class: "pharos-empty", if mark { "Nothing in progress here." } else { "Nothing in here yet." } }
        }
        ul { class,
            if kept.before > 0.0 {
                li {
                    key: "{SPACER_BEFORE}",
                    class: "pharos-grid-spacer",
                    aria_hidden: "true",
                    style: "height: {kept.before}px",
                }
            }
            for (at , item , (tile_class , stagger)) in tiles {
                li {
                    key: "{item.id}",
                    id: if sentinel == Some(at) { SENTINEL_ID },
                    "data-at": "{at}",
                    class: tile_class,
                    style: stagger,
                    "data-key-row": (item.kind == ItemKind::Album || mark).then_some("true"),
                    PosterTile { item: item.clone() }
                    if mark {
                        div { class: "pharos-tile-mark",
                            WatchedToggle {
                                id: item.id,
                                played: item.played,
                                what: (item.kind == ItemKind::Series).then(|| "show".to_owned()),
                                name: display_name(item),
                            }
                        }
                    }
                    if item.kind == ItemKind::Album {
                        QueueButtons {
                            name: item.name.clone(),
                            tracks: Vec::new(),
                            album: item.id,
                            kind: QueueTarget::AlbumCard,
                        }
                    }
                }
            }
            if kept.after > 0.0 {
                li {
                    key: "{SPACER_AFTER}",
                    class: "pharos-grid-spacer",
                    aria_hidden: "true",
                    style: "height: {kept.after}px",
                }
            }
        }
    }
}

#[component]
fn MoreNote(page: Page) -> Element {
    rsx! {
        if page.total as usize > page.items.len() {
            p { class: "pharos-muted", "Showing {page.items.len()} of {page.total}." }
        }
    }
}

/// A hero for a series, artist or album: art, name, facts and overview, and
/// for a series its watched mark.
#[component]
fn Hero(
    title: String,
    detail: Option<Detail>,
    facts: Vec<String>,
    square: bool,
    #[props(default)] mark: bool,
    /// Offers the favourite mark alone, as an album or artist does (B1085).
    #[props(default)]
    favourite: bool,
    /// For a series, the episode its Play or Resume starts.
    #[props(default)]
    next: Option<Item>,
    /// An album's own buttons, first in the row of actions; the favourite
    /// mark then shows as a star alone (B1347/V1318).
    #[props(default)]
    lead: Option<Element>,
) -> Element {
    let art_class = if square {
        "pharos-hero-art pharos-hero-art-square"
    } else {
        "pharos-hero-art"
    };
    let image = detail.as_ref().and_then(|d| d.item.image.clone());
    let album = detail
        .as_ref()
        .is_some_and(|d| d.item.kind == ItemKind::Album);
    let facts = facts.join(" · ");
    rsx! {
        header { class: "pharos-hero",
            div { class: art_class,
                match image {
                    // Asked for at the size it is drawn, as every other
                    // poster is (FR-212): the full-size original cost a
                    // title page several times the bytes.
                    Some(src) => rsx! { Art { src, sizes: HERO_SIZES, lazy: false } },
                    None if album => rsx! { ArtPlaceholder { kind: ItemKind::Album, name: title.clone() } },
                    None => rsx! {},
                }
            }
            div { class: "pharos-hero-body",
                h2 { "{title}" }
                if !facts.is_empty() {
                    p { class: "pharos-muted", "{facts}" }
                }
                if let Some(d) = detail.as_ref() {
                    Ratings { kind: d.item.kind, imdb: d.item.imdb_rating, critic: d.item.critic_rating, tile: false }
                }
                if next.is_some() || lead.is_some() || ((mark || favourite) && detail.is_some()) {
                    div { class: "pharos-actions",
                        {lead.clone()}
                        if let Some(ep) = next.as_ref() {
                            Link {
                                to: Route::Watch(ep.id),
                                class: "pharos-button",
                                id: MAIN_ACTION,
                                key_action: "play",
                                Icon { path: ICON_PLAY }
                                {next_label(ep)}
                            }
                        }
                        // B1354/V1325: a show's marks are round icon pills
                        // beside its Resume, in the narrow side column.
                        if let Some(d) = detail.as_ref().filter(|_| mark) {
                            WatchedToggle {
                                id: d.item.id,
                                played: d.item.played,
                                what: "show",
                                name: d.item.name.clone(),
                                icon: true,
                            }
                        }
                        if let Some(d) = detail.as_ref().filter(|_| mark || favourite) {
                            FavoriteToggle {
                                id: d.item.id,
                                favorite: d.item.favorite,
                                name: d.item.name.clone(),
                                icon: mark || lead.is_some(),
                            }
                        }
                    }
                }
                if let Some(d) = detail.as_ref().filter(|d| !d.overview.is_empty()) {
                    p { class: "pharos-overview", "{d.overview}" }
                }
                if let Some(d) = detail.as_ref().filter(|d| !d.genres.is_empty()) {
                    p { class: "pharos-muted", "{d.genres.join(\", \")}" }
                }
            }
        }
    }
}

/// The show page: the series hero, its seasons as tabs (links, so the
/// season shown is in the URL), and the season's episodes.
#[component]
pub fn ShowView(show: Show, #[props(default)] seen: Vec<MemberSeen>) -> Element {
    // A show opens at its top, not wherever the grid it came from was
    // scrolled to (B599); a season tab keeps the series, and the scroll.
    let series = show.series.as_ref().map(|d| d.item.id);
    use_effect(use_reactive!(|series| {
        let _ = series;
        platform::scroll_to_top();
    }));
    use_key_mode(Mode::Detail);
    use_arrival_focus(series, MAIN_ACTION);
    let in_group = in_this_group(&show, &seen);
    let facts: Vec<String> = [
        show.series
            .as_ref()
            .and_then(|d| d.item.year)
            .map(|y| y.to_string()),
        match show.seasons.len() {
            0 => None,
            1 => Some("1 season".to_owned()),
            n => Some(format!("{n} seasons")),
        },
    ]
    .into_iter()
    .flatten()
    .collect();
    let marked_season = show.selected.filter(|_| !show.episodes.items.is_empty());
    rsx! {
        // B1354/V1325: the album page's two columns. The show's art, name,
        // Resume and marks keep a side column; the seasons and their
        // episodes start at the top beside it, so the remote lands on a list
        // instead of a poster.
        section { class: "pharos-show", "data-season-pick": show.pick.label(),
            div { class: "pharos-show-side",
                Hero {
                    title: show.title.clone(),
                    detail: show.series.clone(),
                    facts,
                    square: false,
                    mark: true,
                    next: play_target(&show).cloned(),
                }
                if let Some(series) = series {
                    super::check_match::CheckMatchBadge { series }
                }
            }
            div { class: "pharos-show-main",
                if show.seasons.len() > 1 || marked_season.is_some() {
                    div { class: "pharos-season-bar",
                        if show.seasons.len() > 1 {
                            nav { class: "pharos-tabs", aria_label: "Seasons", "data-key-tabs": "seasons",
                                for season in show.seasons.iter() {
                                    Link {
                                        key: "{season.id}",
                                        to: Route::Browse(season.id),
                                        current: Some(season.id) == show.selected,
                                        class: if Some(season.id) == show.selected { "pharos-tab pharos-tab-active" } else { "pharos-tab" },
                                        "{season.name}"
                                    }
                                }
                            }
                        } else if show.seasons.len() == 1 {
                            h3 { class: "pharos-section-title", "{show.seasons[0].name}" }
                        }
                        if let Some(season) = marked_season {
                            WatchedToggle {
                                id: season,
                                played: all_played(&show.episodes, show.season_played),
                                what: "season",
                                name: show
                                    .seasons
                                    .iter()
                                    .find(|s| s.id == season)
                                    .map_or_else(String::new, |s| s.name.clone()),
                                icon: true,
                            }
                        }
                    }
                } else if show.seasons.len() == 1 {
                    h3 { class: "pharos-section-title", "{show.seasons[0].name}" }
                }
                InThisGroup { rows: in_group }
                {on_source(
                    &show.selected.map_or_else(String::new, |s| s.to_string()),
                    rsx! { EpisodeList { page: show.episodes.clone(), seen, source: episode_source(&show) } },
                )}
            }
        }
        if let Some(series) = show.series.as_ref() {
            super::views::ExtrasRail { extras: series.extras.clone() }
        }
    }
}

/// How to list the rest of a show page's episodes: the shown season's, or the
/// series' own when it has no seasons.
fn episode_source(show: &Show) -> Option<Listing> {
    let parent = show
        .selected
        .or_else(|| show.series.as_ref().map(|d| d.item.id))?;
    Some(Listing::of(parent, None, INDEX_ORDER))
}

/// The episode a show page's Play starts, from the season shown: the one
/// part-watched, else the first unwatched, else the first.
pub fn next_episode(episodes: &[Item]) -> Option<&Item> {
    episodes
        .iter()
        .find(|e| progress_percent(e).is_some())
        .or_else(|| episodes.iter().find(|e| !e.played))
        .or(episodes.first())
}

/// The width a title page's hero art is drawn at: 12rem, 10rem on a phone
/// (`.pharos-hero-art`).
pub const HERO_SIZES: &str = "(max-width: 40rem) 10rem, 12rem";

/// The episode the show page's Play starts: the viewer's next episode when
/// the season shown holds it, else [`next_episode`] of the season shown.
pub fn play_target(show: &Show) -> Option<&Item> {
    show.next_up
        .and_then(|next| show.episodes.items.iter().find(|e| e.id == next))
        .or_else(|| next_episode(&show.episodes.items))
}

/// The show page's Play, naming the episode: "Resume S2 · E3".
fn next_label(episode: &Item) -> String {
    let verb = if progress_percent(episode).is_some() {
        "Resume"
    } else {
        "Play"
    };
    match episode_label(episode) {
        Some(label) => format!("{verb} {label}"),
        None => verb.to_owned(),
    }
}

/// The ids the show page asks the group about: the series, the season shown
/// and the season's episodes.
pub fn seen_ids(show: &Show) -> Vec<ItemRef> {
    show.series
        .iter()
        .map(|d| d.item.id)
        .chain(show.selected)
        .chain(show.episodes.items.iter().map(|e| e.id))
        .collect()
}

/// The marks the show page's "In this group" shows: the series' episode
/// counts, and the shown season's when there is one besides.
fn in_this_group(show: &Show, seen: &[MemberSeen]) -> Vec<(String, Vec<seen::SeenRow>)> {
    if seen.is_empty() {
        return Vec::new();
    }
    let series = show.series.as_ref().map(|d| d.item.id);
    match (series, show.selected) {
        (Some(series), Some(season)) if series != season => vec![
            ("Series".to_owned(), seen::rows(seen, series)),
            ("This season".to_owned(), seen::rows(seen, season)),
        ],
        (Some(id), _) | (None, Some(id)) => vec![(String::new(), seen::rows(seen, id))],
        (None, None) => Vec::new(),
    }
}

/// Whether `page` holds fewer episodes than the season has.
fn is_partial(page: &Page) -> bool {
    page.items.len() < page.total as usize
}

/// Whether every episode of a season is watched. A whole season on `page`
/// answers for itself; a longer one takes the server's `aggregate` for the
/// season, and reads as unwatched without one, which still offers to mark
/// it.
fn all_played(page: &Page, aggregate: Option<bool>) -> bool {
    if is_partial(page) {
        return aggregate.unwrap_or(false);
    }
    !page.items.is_empty() && page.items.iter().all(|e| e.played)
}

/// A season's episodes as rows: still, number and name, runtime, watched
/// state and progress. The row opens the episode; Play starts it. Given the
/// `source` listing, a season longer than one page offers "Show more" for the
/// rest (B821) and keeps what it loaded when a watched mark reloads the
/// screen.
#[component]
pub fn EpisodeList(
    page: Page,
    #[props(default)] seen: Vec<MemberSeen>,
    #[props(default)] source: Option<Listing>,
) -> Element {
    let ctx = try_use_context::<Ctx>();
    let shown = try_use_context::<ShownLibrary>();
    let mut pager = use_signal(|| Pager::new(page.clone()));
    // The fetch of a range of the listing, as `PagedGrid` makes it; `None`
    // when there is nothing to ask or no one to ask.
    let read = {
        let source = source.clone();
        move |start: u32, limit: u32| {
            let (ctx, source) = (ctx?, source.clone()?);
            let api = reads_from(shown.as_ref(), Some(&ctx))?;
            Some(async move {
                let result = fetch_more(
                    &api,
                    call,
                    &source,
                    start,
                    limit,
                    |line| platform::warn(&line),
                    platform::report_event,
                )
                .await;
                if let Err(e) = &result {
                    if e.needs_sign_in() {
                        let mut machine = ctx.machine;
                        machine.write().apply(Event::NeedsSignIn);
                    }
                }
                result
            })
        }
    };
    // A reloaded screen brings a fresh first page: swap it in, and read the
    // pages loaded after it again so their marks are fresh too.
    let reloaded = page.clone();
    let reread = read.clone();
    use_effect(use_reactive!(|reloaded| {
        let same = {
            let state = pager.peek();
            state.total() == reloaded.total && state.items().starts_with(&reloaded.items)
        };
        if same {
            return;
        }
        let Some((start, count)) = pager.write().refresh_head(reloaded) else {
            return;
        };
        match reread(start, count) {
            Some(fetch) => {
                spawn(async move {
                    match fetch.await {
                        Ok(tail) => pager.write().land_tail(start, tail),
                        Err(e) => pager.write().fail(e.to_string()),
                    }
                });
            }
            None => pager.write().fail(NOT_SIGNED_IN),
        }
    }));
    let mut more = move |trigger: Trigger| {
        let Some(start) = pager.write().begin(trigger) else {
            return;
        };
        match read(start, BROWSE_PAGE) {
            Some(fetch) => {
                spawn(async move {
                    match fetch.await {
                        Ok(next) => pager.write().land(next),
                        Err(e) => pager.write().fail(e.to_string()),
                    }
                });
            }
            None => pager.write().fail(NOT_SIGNED_IN),
        }
    };
    let state = pager.read();
    let paged = source.is_some() && state.has_more();
    let label = if state.in_flight() {
        "Loading…"
    } else if state.failed() {
        "Try again"
    } else {
        "Show more"
    };
    rsx! {
        if state.items().is_empty() {
            p { class: "pharos-empty", "No episodes yet." }
        }
        ol { class: "pharos-episodes", "data-keys-list": "episodes",
            for ep in state.items().iter() {
                li {
                    key: "{ep.id}",
                    "data-key-row": "episode",
                    EpisodeRow { episode: ep.clone(), seen: seen::rows(&seen, ep.id) }
                }
            }
        }
        if paged {
            p { class: "pharos-muted", "Showing {state.items().len()} of {state.total()}." }
            button {
                class: "pharos-button",
                r#type: "button",
                disabled: state.in_flight(),
                onclick: move |_| more(Trigger::Button),
                "{label}"
            }
            PageFailure { reason: state.failure().map(str::to_owned) }
        } else if source.is_none() {
            MoreNote { page: Page { items: state.items().to_vec(), total: state.total(), start: 0 } }
        }
    }
}

#[component]
fn EpisodeRow(episode: Item, #[props(default)] seen: Vec<seen::SeenRow>) -> Element {
    let progress = progress_percent(&episode);
    let label = match episode.episode {
        Some(n) if !is_placeholder_episode_name(&episode) => format!("{n}. {}", episode.name),
        _ => display_name(&episode),
    };
    let length = runtime(episode.runtime_ms);
    // Below 40rem the two queue buttons fold behind one "more" control
    // (FR-202); it is drawn only when they are.
    let mut more = use_signal(|| false);
    let queue_offered = video_queue_offered();
    let more_label = format!("More for {label}");
    rsx! {
        div { class: if more() { "pharos-episode is-more-open" } else { "pharos-episode" },
            Link { to: Route::Title(episode.id), class: "pharos-episode-link",
                div { class: "pharos-episode-still",
                    if let Some(src) = &episode.image {
                        Art { src: src.clone(), sizes: "11rem" }
                    }
                    if let Some(p) = progress {
                        div { class: "pharos-progress", style: "width: {p}%" }
                    }
                }
                div { class: "pharos-episode-text",
                    span { class: "pharos-episode-name", "{label}" }
                    span { class: "pharos-muted",
                        if let Some(l) = length { "{l}" }
                        if episode.played { " · Watched" }
                    }
                    if episode.damaged {
                        span { class: "pharos-episode-damaged", title: "The file is damaged", "Damaged" }
                    }
                    SeenDots { rows: seen }
                }
            }
            EpisodeMark { id: episode.id, label: label.clone(), played: episode.played }
            if queue_offered {
                button {
                    r#type: "button",
                    class: "pharos-episode-more",
                    title: "{more_label}",
                    aria_label: "{more_label}",
                    aria_expanded: more(),
                    onclick: move |_| more.toggle(),
                    svg { view_box: "0 0 24 24", "aria-hidden": "true",
                        circle { cx: "5", cy: "12", r: "2" }
                        circle { cx: "12", cy: "12", r: "2" }
                        circle { cx: "19", cy: "12", r: "2" }
                    }
                }
            }
            QueueButtons {
                name: label.clone(),
                tracks: vec![episode.clone()],
                album: None,
                kind: QueueTarget::EpisodeRow,
            }
            super::check_match::RematchEpisode { id: episode.id }
            // B1355/V1326: a round play pill, shown with the row's queue
            // buttons on the focused or hovered row only.
            Link {
                to: Route::Watch(episode.id),
                class: "pharos-button pharos-button-secondary is-icon pharos-episode-play",
                key_action: "play",
                label: format!("{} {label}", if progress.is_some() { "Resume" } else { "Play" }),
                Icon { path: ICON_PLAY }
                span { class: "pharos-button-label", if progress.is_some() { "Resume" } else { "Play" } }
            }
        }
    }
}

/// A round tick on an episode row that marks it watched, or unwatched once
/// it is.
#[component]
fn EpisodeMark(id: ItemRef, label: String, played: bool) -> Element {
    let mark = use_context::<MarkPlayed>();
    let what = if played {
        format!("Mark {label} unwatched")
    } else {
        format!("Mark {label} watched")
    };
    rsx! {
        button {
            r#type: "button",
            class: if played { "pharos-episode-mark is-watched" } else { "pharos-episode-mark" },
            title: "{what}",
            "aria-label": "{what}",
            "data-key-action": "watched",
            onclick: move |_| mark.0.call((id, !played, label.clone())),
            svg { view_box: "0 0 24 24", "aria-hidden": "true",
                path { d: "M5 12.5l4.5 4.5L19 7.5" }
            }
        }
    }
}

/// Which list a music library shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MusicTab {
    Artists,
    Albums,
    /// The mixes the listener can start (B901/V850).
    Playlists,
}

impl MusicTab {
    pub const ALL: [Self; 3] = [Self::Artists, Self::Albums, Self::Playlists];

    /// Its `tab=` value in the URL.
    pub fn token(self) -> &'static str {
        match self {
            Self::Artists => "artists",
            Self::Albums => "albums",
            Self::Playlists => "playlists",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Artists => "Artists",
            Self::Albums => "Albums",
            Self::Playlists => "Playlists",
        }
    }

    /// The tab button's `id`, which an arrow key focuses.
    fn id(self) -> &'static str {
        match self {
            Self::Artists => "pharos-music-tab-artists",
            Self::Albums => "pharos-music-tab-albums",
            Self::Playlists => "pharos-music-tab-playlists",
        }
    }

    /// The tab an arrow key, Home or End moves to from this one, wrapping
    /// at either end; `None` for any other key.
    pub fn stepped(self, key: &Key) -> Option<Self> {
        let at = Self::ALL.iter().position(|t| *t == self)?;
        let last = Self::ALL.len() - 1;
        let to = match key {
            Key::Named(NamedKey::ArrowRight) => (at + 1) % Self::ALL.len(),
            Key::Named(NamedKey::ArrowLeft) => at.checked_sub(1).unwrap_or(last),
            Key::Named(NamedKey::Home) => 0,
            Key::Named(NamedKey::End) => last,
            _ => return None,
        };
        Self::ALL.get(to).copied()
    }
}

/// A music library's URL query, `?` included: the tab, and on Albums its
/// order (FR-203, FR-204). Empty for Artists, the tab it opens on.
pub fn music_query(tab: MusicTab, albums: &Narrow) -> String {
    match tab {
        MusicTab::Artists => String::new(),
        MusicTab::Playlists => "?tab=playlists".to_owned(),
        MusicTab::Albums => {
            let order = Narrow {
                order: albums.order,
                descending: albums.descending,
                ..Narrow::default()
            }
            .to_query();
            match order.strip_prefix('?') {
                Some(rest) => format!("?tab=albums&{rest}"),
                None => "?tab=albums".to_owned(),
            }
        }
    }
}

/// The tab and album order a music library's URL query names; anything
/// missing or unknown keeps the default.
pub fn music_choice(query: &str) -> (MusicTab, Narrow) {
    let tab = query
        .trim_start_matches('?')
        .split('&')
        .find_map(|pair| pair.strip_prefix("tab="))
        .and_then(|t| MusicTab::ALL.into_iter().find(|tab| tab.token() == t))
        .unwrap_or(MusicTab::Artists);
    let named = Narrow::from_query(query);
    let order = Narrow {
        order: named.order,
        descending: named.descending,
        ..Narrow::default()
    };
    (tab, order)
}

/// A music library: its artists, its albums or its playlists, switched by
/// tabs that take the arrow keys. The tab and the albums' order are kept in
/// the URL, so Back returns to them (FR-204); both grids jump by letter, or
/// by year in a date order, as a film or TV library's does (FR-203).
#[component]
pub fn MusicLibraryView(title: String, library: ItemRef, artists: Page, albums: Page) -> Element {
    let opened = use_hook(|| {
        if Route::parse(&platform::current_path()) == Route::Browse(library) {
            music_choice(&platform::current_search())
        } else {
            (MusicTab::Artists, Narrow::default())
        }
    });
    let mut tab = use_signal(|| opened.0);
    let order = use_signal(|| opened.1.clone());
    use_effect(move || {
        let query = music_query(tab(), &order.read());
        let here = Route::parse(&platform::current_path()) == Route::Browse(library);
        if here && platform::current_search() != query {
            platform::replace(&format!("{}{query}", Route::Browse(library).path()));
        }
    });
    // The library's tab is lit in the bar above, so its name is for screen
    // readers only, and the Albums order sits on the row of the tabs: the
    // covers start a row and a heading higher (B1334/V1305).
    rsx! {
        section { class: "pharos-browse pharos-browse-library pharos-music",
            h2 { "{title}" }
            div { class: "pharos-music-bar",
                div {
                    class: "pharos-tabs",
                    role: "tablist",
                    aria_label: "Music",
                    "data-key-tabs": "music",
                    onkeydown: move |e: KeyboardEvent| {
                        if let Some(next) = tab().stepped(&e.key()) {
                            e.prevent_default();
                            tab.set(next);
                            platform::focus_by_id(next.id());
                        }
                    },
                    for t in MusicTab::ALL {
                        button {
                            key: "{t.token()}",
                            r#type: "button",
                            role: "tab",
                            id: t.id(),
                            class: if tab() == t { "pharos-tab pharos-tab-active" } else { "pharos-tab" },
                            aria_selected: tab() == t,
                            // One stop in the tab order; the arrows move along.
                            tabindex: if tab() == t { "0" } else { "-1" },
                            onclick: move |_| tab.set(t),
                            "{t.label()}"
                        }
                    }
                }
                if tab() == MusicTab::Albums {
                    SortPill { narrow: order }
                }
            }
            // Each tab pages through its own listing (B821); switching tabs
            // mounts the other grid, which starts from the page loaded.
            match tab() {
                MusicTab::Artists => on_source(
                    "artists",
                    rsx! {
                        PagedGrid {
                            first: artists.clone(),
                            source: Listing::of(library, Some(ItemKind::Artist), "SortName"),
                            rail: Some(Rail::Letters),
                            square: Some(true),
                        }
                    },
                ),
                MusicTab::Playlists => rsx! {
                    super::playlists::PlaylistShelf {}
                    mixes::MixShelf {}
                },
                MusicTab::Albums => on_source(
                    "albums",
                    rsx! { MusicAlbums { library, first: albums.clone(), order } },
                ),
            }
        }
    }
}

/// Which list a Books library shows (ADR-0126).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BooksTab {
    Books,
    /// Its video courses, each opening on the show page.
    Courses,
    /// Its audiobooks, each opening on its album page (ADR-0132).
    Audiobooks,
}

impl BooksTab {
    pub const ALL: [Self; 3] = [Self::Books, Self::Courses, Self::Audiobooks];

    /// The tabs a Books library shows: Books, then Courses and Audiobooks
    /// once it has any.
    pub fn shown(courses: u32, audiobooks: u32) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|t| match t {
                Self::Books => true,
                Self::Courses => courses > 0,
                Self::Audiobooks => audiobooks > 0,
            })
            .collect()
    }

    /// The tab shown when this one is chosen: itself while `tabs` offers
    /// it, else Books, as a list can empty while its tab is open.
    pub fn within(self, tabs: &[Self]) -> Self {
        if tabs.contains(&self) {
            self
        } else {
            Self::Books
        }
    }

    /// Its `tab=` value in the URL.
    pub fn token(self) -> &'static str {
        match self {
            Self::Books => "books",
            Self::Courses => "courses",
            Self::Audiobooks => "audiobooks",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Books => "Books",
            Self::Courses => "Courses",
            Self::Audiobooks => "Audiobooks",
        }
    }

    /// The tab button's `id`, which an arrow key focuses.
    fn id(self) -> &'static str {
        match self {
            Self::Books => "pharos-books-tab-books",
            Self::Courses => "pharos-books-tab-courses",
            Self::Audiobooks => "pharos-books-tab-audiobooks",
        }
    }

    /// The tab of `tabs` an arrow key, Home or End moves to from this one,
    /// wrapping at either end; `None` for any other key, or a tab not shown.
    pub fn stepped(self, tabs: &[Self], key: &Key) -> Option<Self> {
        let at = tabs.iter().position(|t| *t == self)?;
        let last = tabs.len().checked_sub(1)?;
        let to = match key {
            Key::Named(NamedKey::ArrowRight) => (at + 1) % tabs.len(),
            Key::Named(NamedKey::ArrowLeft) => at.checked_sub(1).unwrap_or(last),
            Key::Named(NamedKey::Home) => 0,
            Key::Named(NamedKey::End) => last,
            _ => return None,
        };
        tabs.get(to).copied()
    }
}

/// A Books library's URL query for `tab`, `?` included: empty for Books,
/// whose grid keeps its own filter choice there.
pub fn books_query(tab: BooksTab) -> String {
    match tab {
        BooksTab::Books => String::new(),
        tab => format!("?tab={}", tab.token()),
    }
}

/// The query a Books library's URL takes on switching to `next`, set before
/// the tab's grid mounts: for Books, the book grid's own last choice
/// (`saved`, as [`LibraryGrid`] keeps it), so it reopens on its filters
/// rather than reading another tab's query as the default choice.
pub fn books_tab_query(next: BooksTab, saved: Option<&str>) -> String {
    match next {
        BooksTab::Books => saved
            .filter(|q| books_choice(q) == BooksTab::Books)
            .unwrap_or_default()
            .to_owned(),
        tab => books_query(tab),
    }
}

/// Show tab `next` of Books library `library`, its URL first (see
/// [`books_tab_query`]).
fn switch_books_tab(library: ItemRef, mut tab: Signal<BooksTab>, next: BooksTab) {
    if Route::parse(&platform::current_path()) == Route::Browse(library) {
        let saved = match platform::session_get(&choice_key(library)) {
            Ok(saved) => saved,
            Err(e) => {
                platform::warn(&format!("pharos: library {library} filters not read: {e}"));
                None
            }
        };
        platform::replace(&format!(
            "{}{}",
            Route::Browse(library).path(),
            books_tab_query(next, saved.as_deref())
        ));
    }
    tab.set(next);
}

/// The tab a Books library's URL query names; anything missing or unknown
/// is Books.
pub fn books_choice(query: &str) -> BooksTab {
    query
        .trim_start_matches('?')
        .split('&')
        .find_map(|pair| pair.strip_prefix("tab="))
        .and_then(|t| BooksTab::ALL.into_iter().find(|tab| tab.token() == t))
        .unwrap_or(BooksTab::Books)
}

/// A Books library's book grid: by name, without the books no client can
/// open until the viewer asks for them (B1420).
fn books_listing(library: ItemRef) -> Listing {
    let mut listing = Listing::of(library, None, "SortName");
    listing.unreadable = Unreadable::Hide;
    listing
}

/// A Books library: its books' grid, unchanged, and once it has any
/// courses, a Courses tab of their series tiles (B1424), and once it has
/// any audiobooks, an Audiobooks tab of their covers (ADR-0132). The tab is
/// kept in the URL, so Back returns to it.
#[component]
pub fn BooksLibraryView(
    title: String,
    library: ItemRef,
    books: Page,
    courses: Page,
    audiobooks: Page,
) -> Element {
    if courses.total == 0 && audiobooks.total == 0 {
        return rsx! {
            GridView {
                title,
                page: books,
                more: Some(books_listing(library)),
                library: true,
                sets: false,
            }
        };
    }
    rsx! { BooksTabs { title, library, books, courses, audiobooks } }
}

#[component]
fn BooksTabs(
    title: String,
    library: ItemRef,
    books: Page,
    courses: Page,
    audiobooks: Page,
) -> Element {
    let tabs = BooksTab::shown(courses.total, audiobooks.total);
    let opened = use_hook(|| {
        if Route::parse(&platform::current_path()) == Route::Browse(library) {
            books_choice(&platform::current_search())
        } else {
            BooksTab::Books
        }
    });
    let tab = use_signal(|| opened);
    let current = tab().within(&tabs);
    use_effect(move || {
        let tab = tab();
        let here = Route::parse(&platform::current_path()) == Route::Browse(library);
        let search = platform::current_search();
        // The Books grid writes its own filter choice; only a stale tab is
        // taken off for it.
        let stale = match tab {
            BooksTab::Books => books_choice(&search) != BooksTab::Books,
            _ => search != books_query(tab),
        };
        if here && stale {
            platform::replace(&format!(
                "{}{}",
                Route::Browse(library).path(),
                books_query(tab)
            ));
        }
    });
    rsx! {
        section { class: "pharos-browse pharos-browse-library pharos-books",
            h2 { "{title}" }
            div { class: "pharos-books-bar",
                div {
                    class: "pharos-tabs",
                    role: "tablist",
                    aria_label: "{title}",
                    "data-key-tabs": "books",
                    onkeydown: move |e: KeyboardEvent| {
                        if let Some(next) = current.stepped(&tabs, &e.key()) {
                            e.prevent_default();
                            switch_books_tab(library, tab, next);
                            platform::focus_by_id(next.id());
                        }
                    },
                    for t in BooksTab::shown(courses.total, audiobooks.total) {
                        button {
                            key: "{t.token()}",
                            r#type: "button",
                            role: "tab",
                            id: t.id(),
                            class: if current == t { "pharos-tab pharos-tab-active" } else { "pharos-tab" },
                            aria_selected: current == t,
                            tabindex: if current == t { "0" } else { "-1" },
                            onclick: move |_| switch_books_tab(library, tab, t),
                            "{t.label()}"
                        }
                    }
                }
            }
            match current {
                BooksTab::Books => on_source(
                    &format!("books {library}"),
                    rsx! {
                        LibraryGrid {
                            first: books.clone(),
                            base: books_listing(library),
                            sets: false,
                        }
                    },
                ),
                BooksTab::Courses => on_source(
                    &format!("courses {library}"),
                    rsx! {
                        PagedGrid {
                            first: courses.clone(),
                            source: Listing::of(library, Some(ItemKind::Series), "SortName"),
                            rail: Some(Rail::Letters),
                        }
                    },
                ),
                BooksTab::Audiobooks => on_source(
                    &format!("audiobooks {library}"),
                    rsx! {
                        PagedGrid {
                            first: audiobooks.clone(),
                            source: Listing::of(library, Some(ItemKind::Album), "SortName"),
                            rail: Some(Rail::Letters),
                            square: Some(true),
                        }
                    },
                ),
            }
        }
    }
}

/// A music library's albums in the order chosen on the tab row's Sort
/// pill.
/// The albums by name were fetched with the page; any other order is
/// fetched here, and a new order starts the grid afresh.
#[component]
fn MusicAlbums(library: ItemRef, first: Page, order: Signal<Narrow>) -> Element {
    let ctx = use_context::<Ctx>();
    let shown = try_use_context::<ShownLibrary>();
    let base = Listing::of(library, Some(ItemKind::Album), "SortName");
    let listed = use_resource(move || {
        let listing = order.read().apply(&base);
        let fresh = *order.read() != Narrow::default();
        let first = first.clone();
        let shown = shown.clone();
        async move {
            if !fresh {
                return Ok((listing, first));
            }
            let Some(api) = reads_from(shown.as_ref(), Some(&ctx)) else {
                return Err("not signed in".to_owned());
            };
            fetch_more(
                &api,
                call,
                &listing,
                0,
                GRID_PAGE,
                |line| platform::warn(&line),
                platform::report_event,
            )
            .await
            .map(|page| (listing, page))
            .map_err(|e| e.to_string())
        }
    });
    let rail = order.read().rail();
    // A new order keeps the last grid up while it loads: say so (FR-210).
    let busy = listed.pending() && listed.read().is_some();
    rsx! {
        if busy {
            p { class: "pharos-muted pharos-filter-busy", role: "status", "Updating…" }
        }
        match &*listed.read() {
            None => rsx! { p { class: "pharos-muted", "Loading…" } },
            Some(Err(e)) => rsx! { p { class: "pharos-error", role: "alert", "Couldn't load the albums: {e}" } },
            Some(Ok((listing, page))) => on_source(
                &format!("{listing:?}"),
                rsx! {
                    PagedGrid {
                        first: page.clone(),
                        source: listing.clone(),
                        rail: Some(rail),
                        square: Some(true),
                    }
                },
            ),
        }
    }
}

/// An artist: hero, then the albums as square covers.
#[component]
pub fn ArtistView(detail: Detail, albums: Page) -> Element {
    let facts = match albums.total {
        0 => Vec::new(),
        1 => vec!["1 album".to_owned()],
        n => vec![format!("{n} albums")],
    };
    rsx! {
        section { class: "pharos-artist",
            Hero {
                title: detail.item.name.clone(),
                detail: Some(detail.clone()),
                facts,
                square: true,
                favourite: true,
            }
            {on_source(
                &detail.item.id.to_string(),
                rsx! {
                    PagedGrid {
                        first: albums,
                        source: Listing::of(
                            detail.item.id,
                            Some(ItemKind::Album),
                            ARTIST_ALBUM_ORDER,
                        ),
                        rail: None,
                        square: Some(true),
                    }
                },
            )}
        }
    }
}

/// An album: cover and facts, then its tracks, grouped by disc when it has
/// more than one.
#[component]
pub fn AlbumView(detail: Detail, tracks: Page) -> Element {
    let total_ms: u64 = tracks.items.iter().map(|t| t.runtime_ms).sum();
    let audiobook = detail.item.audiobook;
    let part = if audiobook { "part" } else { "track" };
    let facts: Vec<String> = [
        detail.item.year.map(|y| y.to_string()),
        Some(match tracks.total {
            1 => format!("1 {part}"),
            n => format!("{n} {part}s"),
        }),
        runtime(total_ms),
    ]
    .into_iter()
    .flatten()
    .collect();
    let first_track = tracks.items.first().map(|t| t.id);
    // Opened from the keyboard, Enter plays the first track (spec 029).
    super::keys::use_arrival_focus(detail.item.id, FIRST_TRACK_ID);
    let discs = discs(&tracks.items);
    let multi = discs.len() > 1;
    let complete = tracks.items.len() >= tracks.total as usize;
    // Read once here, not per row, so a queue change redraws the list once.
    let queued: HashSet<ItemRef> = try_use_context::<QueueCtx>()
        .map(|q| q.0.read().upcoming().iter().map(|e| e.id).collect())
        .unwrap_or_default();
    // A long album lists past one page; its buttons fetch it whole.
    let whole = if complete {
        tracks.items.clone()
    } else {
        Vec::new()
    };
    // Play opens the first song: an album folder can also hold a clip. An
    // audiobook opens where the listener left it (V1403).
    let first_song = if audiobook {
        super::audiobook::resume_track(&tracks.items).map(|t| t.id)
    } else {
        tracks
            .items
            .iter()
            .find(|t| t.kind == ItemKind::Audio)
            .map(|t| t.id)
    };
    let resumes = audiobook && tracks.items.iter().any(|t| t.position_ms > 0 || t.played);
    let lead = (!tracks.items.is_empty()).then(|| {
        rsx! {
            if let Some(first) = first_song {
                AlbumPlay {
                    album: detail.item.id,
                    name: detail.item.name.clone(),
                    first,
                    tracks: whole.clone(),
                    resume: resumes,
                }
            }
            QueueButtons {
                name: detail.item.name.clone(),
                tracks: whole.clone(),
                album: detail.item.id,
                kind: QueueTarget::AlbumPage,
            }
            super::offline_view::KeepForOffline {
                container: ContainerRef {
                    kind: ContainerKind::Album,
                    id: detail.item.id.to_string(),
                },
                title: detail.item.name.clone(),
                subtitle: detail.item.artist.clone(),
            }
        }
    });
    // B1347/V1318: the cover, facts and every album button in a column
    // beside the list, so the tracks start at the top of the page.
    rsx! {
        section { class: "pharos-album",
            div { class: "pharos-album-side",
                Hero {
                    title: detail.item.name.clone(),
                    detail: Some(detail.clone()),
                    facts,
                    square: true,
                    favourite: true,
                    lead,
                }
            }
            div { class: "pharos-album-tracks",
            if tracks.items.is_empty() {
                p { class: "pharos-empty", "No tracks yet." }
            }
            for (disc, rows) in discs {
                div { key: "{disc}", class: "pharos-disc",
                    if multi {
                        h3 { class: "pharos-section-title", "Disc {disc}" }
                    }
                    ol { class: "pharos-tracks", "data-keys-list": "true",
                        for track in rows {
                            li { key: "{track.id}",
                                TrackRow {
                                    queued: queued.contains(&track.id),
                                    first: Some(track.id) == first_track,
                                    track,
                                }
                            }
                        }
                    }
                }
            }
            MoreNote { page: tracks }
            }
        }
    }
}

/// An album's Play and Shuffle (B1349/V1320). Play opens its first song,
/// which queues the rest of the album after it as any song does, so it
/// stops a running mix first (a mix keeps the album's rest out, V382). Shuffle
/// turns the queue's shuffle on, queues the album in a random order (the
/// whole album, fetched when the page holds only part of it) and plays the
/// first of them.
#[component]
fn AlbumPlay(
    album: ItemRef,
    name: String,
    first: ItemRef,
    tracks: Vec<Item>,
    /// An audiobook already begun: Play says Resume (ADR-0132).
    #[props(default)]
    resume: bool,
) -> Element {
    let queue = try_use_context::<QueueCtx>().map(|q| q.0);
    let mix = try_use_context::<MixCtx>();
    let nav = try_use_context::<Nav>();
    let ctx = try_use_context::<Ctx>();
    let shown = try_use_context::<ShownLibrary>();
    // A group picks what plays, so no shuffling the queue under it.
    let in_group = try_use_context::<Together>()
        .as_ref()
        .is_some_and(|t| t.view.read().active);
    let mut note = use_signal(|| None::<String>);
    // One shuffle at a time: a second press while a long album loads would
    // otherwise reshuffle the queue and switch the song when it lands.
    let mut busy = use_signal(|| false);
    // Bumped by every Play and Shuffle: a shuffle whose album lands after a
    // later press leaves the queue to that press.
    let mut pressed = use_signal(|| 0u64);
    let shuffle_label = format!("Shuffle {name}");
    let shuffle = move |_| {
        let (Some(mut queue), Some(nav)) = (queue, nav) else {
            return;
        };
        if *busy.peek() {
            return;
        }
        busy.set(true);
        let ticket = *pressed.peek() + 1;
        pressed.set(ticket);
        let mix_at = mix_generation(mix);
        let (tracks, name) = (tracks.clone(), name.clone());
        let shown = shown.clone();
        spawn(async move {
            let found = if tracks.is_empty() {
                match reads_from(shown.as_ref(), ctx.as_ref()) {
                    Some(api) => list_all(
                        &api,
                        &call("queue", "album_shuffle"),
                        album,
                        None,
                        INDEX_ORDER,
                    )
                    .await
                    .map_err(|e| e.to_string()),
                    None => Err("not signed in".to_owned()),
                }
            } else {
                Ok(tracks)
            };
            if let Some(reason) =
                shuffle_overtaken(ticket, *pressed.peek(), mix_at, mix_generation(mix))
            {
                platform::info(&format!(
                    "pharos: album shuffle dropped album={album:?} reason={reason}"
                ));
                // A later press owns `busy` now; only a mix leaves it ours.
                if *pressed.peek() == ticket {
                    busy.set(false);
                }
                return;
            }
            match found {
                Ok(items) => {
                    let songs: Vec<Track> = items
                        .iter()
                        .filter(|i| i.kind == ItemKind::Audio)
                        .map(Track::from)
                        .collect();
                    let count = songs.len();
                    // The album replaces a running mix, whose songs would
                    // otherwise stay ahead of it and keep coming.
                    if let (false, Some(MixCtx(mut mix))) = (songs.is_empty(), mix) {
                        mixes::stop(&mut queue.write(), &mut mix.write());
                    }
                    let start = queue.write().shuffle_album(songs, shuffle_seed());
                    platform::info(&format!(
                        "pharos: album shuffle album={album:?} count={count} started={}",
                        start.is_some()
                    ));
                    match start {
                        Some(id) => nav.0.call(Route::Watch(id)),
                        None => note.set(Some(format!("{name} has no songs to shuffle."))),
                    }
                }
                Err(e) => {
                    platform::warn(&format!(
                        "pharos: album shuffle failed album={album:?} error={e}"
                    ));
                    note.set(Some(format!("Could not shuffle {name}.")));
                }
            }
            busy.set(false);
        });
    };
    let play_href = Route::Watch(first).path();
    let play = move |evt: MouseEvent| {
        let Some(nav) = nav else {
            return;
        };
        if !evt.modifiers().is_empty() {
            return;
        }
        evt.prevent_default();
        pressed += 1;
        // Play overtakes a Shuffle still loading, so Shuffle works again.
        busy.set(false);
        if let (Some(mut queue), Some(MixCtx(mut mix))) = (queue, mix) {
            if mix.peek().is_some() {
                mixes::stop(&mut queue.write(), &mut mix.write());
            }
        }
        nav.0.call(Route::Watch(first));
    };
    rsx! {
        a {
            href: "{play_href}",
            class: "pharos-button pharos-album-play",
            "data-key-action": "play",
            onclick: play,
            Icon { path: ICON_PLAY }
            span { if resume { "Resume" } else { "Play" } }
        }
        if queue.is_some() && nav.is_some() && !in_group {
            button {
                r#type: "button",
                class: "pharos-button pharos-button-secondary pharos-album-shuffle",
                "data-key-action": "shuffle",
                aria_label: "{shuffle_label}",
                aria_busy: if busy() { "true" } else { "false" },
                title: "{shuffle_label}",
                onclick: shuffle,
                Icon { path: ICON_SHUFFLE }
                span { "Shuffle" }
            }
        }
        if let Some(text) = note() {
            span { class: "pharos-queue-note", role: "status", "{text}" }
        }
    }
}

/// Why a Shuffle whose album has landed must leave the queue alone: a
/// Play or Shuffle pressed after it, or a mix started since it was pressed
/// (a mix running then is one it replaces). `None` when it may go on.
fn shuffle_overtaken(
    ticket: u64,
    pressed: u64,
    mix_at: Option<u64>,
    mix_now: Option<u64>,
) -> Option<&'static str> {
    if pressed != ticket {
        Some("later press")
    } else if mix_now.is_some() && mix_now != mix_at {
        Some("mix started")
    } else {
        None
    }
}

/// The running mix's generation: a new one marks a mix started since.
fn mix_generation(mix: Option<MixCtx>) -> Option<u64> {
    mix.and_then(|MixCtx(m)| m.peek().as_ref().map(|m| m.generation))
}

/// A shuffle seed: a play order needs no more randomness than the clock.
fn shuffle_seed() -> u64 {
    platform::now_ms().to_bits()
}

/// The album page's first track, focused when the page opens.
const FIRST_TRACK_ID: &str = "pharos-first-track";

/// `tracks` split by disc, in the order given; a track with no disc number
/// is on disc 1.
pub fn discs(tracks: &[Item]) -> Vec<(u32, Vec<Item>)> {
    let mut out: Vec<(u32, Vec<Item>)> = Vec::new();
    for t in tracks {
        let disc = t.season.unwrap_or(1);
        match out.last_mut() {
            Some((d, rows)) if *d == disc => rows.push(t.clone()),
            _ => out.push((disc, vec![t.clone()])),
        }
    }
    out
}

/// "3:07"; nothing for a track with no length.
pub fn track_length(ms: u64) -> Option<String> {
    let secs = ms / 1000;
    (secs > 0).then(|| format!("{}:{:02}", secs / 60, secs % 60))
}

#[component]
fn TrackRow(track: Item, queued: bool, #[props(default)] first: bool) -> Element {
    let length = track_length(track.runtime_ms);
    rsx! {
        div {
            class: "pharos-track-item",
            id: first.then_some(FIRST_TRACK_ID),
            "data-key-row": "true",
            TrackLink { track: track.clone(), length, queued }
            QueueButtons { name: track.name.clone(), tracks: vec![track], kind: QueueTarget::Song }
        }
    }
}

#[component]
fn TrackLink(track: Item, length: Option<String>, queued: bool) -> Element {
    rsx! {
        Link { to: Route::Watch(track.id), class: "pharos-track",
            span { class: "pharos-track-number",
                if let Some(n) = track.episode { "{n}" }
            }
            span { class: "pharos-track-name",
                "{track.name}"
                if queued {
                    span { class: "pharos-track-queued pharos-muted", "In queue" }
                }
            }
            span { class: "pharos-track-length pharos-muted",
                if let Some(l) = length { "{l}" }
            }
        }
    }
}

/// Where queued songs go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// "Play next": the front of the queue.
    Next,
    /// "Add to queue": the end.
    End,
}

impl Place {
    pub fn label(self) -> &'static str {
        match self {
            Place::Next => "next",
            Place::End => "end",
        }
    }
}

/// What a pair of queue buttons queues, and so how they look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueTarget {
    /// One song, on its row: icons only.
    Song,
    /// An album's songs, on its library card: icons over the cover.
    AlbumCard,
    /// An album's songs, on its own page: labelled buttons.
    AlbumPage,
    /// A film or an episode on its own page, for the video queue (V853):
    /// labelled buttons.
    VideoPage,
    /// An episode on its show's list, for the video queue: icons only.
    EpisodeRow,
}

impl QueueTarget {
    pub fn label(self) -> &'static str {
        match self {
            QueueTarget::Song => "song",
            QueueTarget::AlbumCard => "album_card",
            QueueTarget::AlbumPage => "album_page",
            QueueTarget::VideoPage => "video_page",
            QueueTarget::EpisodeRow => "episode_row",
        }
    }

    /// B1344/V1315: on a page, the queue buttons are secondary family
    /// buttons like Shuffle and Mark watched beside them; in a row they stay
    /// bare icons.
    pub fn button_class(self) -> &'static str {
        match self {
            // Round icon pills beside Play and Shuffle (B1347/V1318), and in
            // a title page's one row of actions (B1353/V1324); the words
            // stay for screen readers and the tooltip.
            QueueTarget::AlbumPage | QueueTarget::VideoPage => {
                "pharos-queue-button pharos-button pharos-button-secondary is-icon"
            }
            QueueTarget::Song | QueueTarget::AlbumCard | QueueTarget::EpisodeRow => {
                "pharos-queue-button"
            }
        }
    }

    /// Whether it queues on the video queue rather than the music one.
    pub fn video(self) -> bool {
        matches!(self, QueueTarget::VideoPage | QueueTarget::EpisodeRow)
    }

    /// The note when nothing it named could be queued.
    fn nothing(self, name: &str) -> String {
        if self.video() {
            format!("{name} cannot be queued.")
        } else {
            format!("{name} has no songs to queue.")
        }
    }
}

/// Whether [`QueueButtons`] draws a video row's buttons: the app's video
/// queue is there and no group is picking what plays (V853).
fn video_queue_offered() -> bool {
    let in_group = try_use_context::<Together>()
        .as_ref()
        .is_some_and(|t| t.view.read().active);
    try_use_context::<VideoQueueCtx>().is_some() && !in_group
}

/// Whether an add to the music queue starts it (B1540/V1541): a
/// Shift-click with nothing playing starts the queue's first song. A plain
/// click, a video queue, a group (which picks what plays) and a playing item
/// leave the songs to wait, where the idle queue bar shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleStart {
    Start(ItemRef),
    NotAsked,
    Video,
    Group,
    Playing,
    /// A page rendered without the app's player.
    NoPlayer,
    Empty,
}

impl IdleStart {
    /// The `verdict` its log line carries.
    pub fn label(self) -> &'static str {
        match self {
            IdleStart::Start(_) => "start",
            IdleStart::NotAsked => "not_asked",
            IdleStart::Video => "video",
            IdleStart::Group => "group",
            IdleStart::Playing => "playing",
            IdleStart::NoPlayer => "no_player",
            IdleStart::Empty => "empty",
        }
    }
}

/// See [`IdleStart`]. `asked` is a Shift-click; `player` is what the
/// app's player has on it, `None` for a page rendered without one; `next` is
/// the queue's first song after the add.
pub fn idle_start(
    asked: bool,
    video: bool,
    in_group: bool,
    player: Option<Option<ItemRef>>,
    next: Option<ItemRef>,
) -> IdleStart {
    match (asked, video, in_group, player) {
        (false, ..) => IdleStart::NotAsked,
        (_, true, _, _) => IdleStart::Video,
        (_, _, true, _) => IdleStart::Group,
        (_, _, _, None) => IdleStart::NoPlayer,
        (_, _, _, Some(Some(_))) => IdleStart::Playing,
        (_, _, _, Some(None)) => next.map_or(IdleStart::Empty, IdleStart::Start),
    }
}

/// The queue buttons' tooltip line for the Shift-click (B1540).
const SHIFT_HINT: &str = ". Shift-click to start playing";

/// How long the "Added" note stays.
const QUEUED_NOTE_MS: u32 = 2_500;

/// "Play next" and "Add to queue" (B436/V376). `tracks` are queued as
/// given; when there are none, `album`'s songs are fetched first. Without
/// the app's queue (a page rendered on its own) they draw nothing.
#[component]
pub fn QueueButtons(
    name: String,
    tracks: Vec<Item>,
    album: Option<ItemRef>,
    kind: QueueTarget,
) -> Element {
    let mut note = use_signal(|| None::<String>);
    // Counts notes, so a note's timer clears only its own note.
    let mut shown = use_signal(|| 0u64);
    let (next_label, end_label) = (
        format!("Play {name} next"),
        format!("Add {name} to the queue"),
    );
    let queue = if kind.video() {
        try_use_context::<VideoQueueCtx>().map(|VideoQueueCtx(q, _)| q)
    } else {
        try_use_context::<QueueCtx>().map(|q| q.0)
    };
    let ctx = try_use_context::<Ctx>();
    let listed_from = try_use_context::<ShownLibrary>();
    // With nothing playing, an add starts the queue (B1540/V1541).
    let stage = try_use_context::<StageCtx>();
    let nav = try_use_context::<Nav>();
    let together = try_use_context::<Together>();
    // A song row can also start a mix like it, playing at once (spec 024).
    // No mix in a SyncPlay group, where the group picks the songs.
    let in_group = try_use_context::<Together>()
        .as_ref()
        .is_some_and(|t| t.view.read().active);
    let mix = try_use_context::<MixCtx>().filter(|_| !in_group);
    let mix_song = (kind == QueueTarget::Song)
        .then(|| tracks.first().map(|t| t.id))
        .flatten()
        .filter(|_| mix.is_some());
    let mix_label = format!("Start a mix like {name}");
    // 051 FR-404: Add to playlist beside the queue buttons, for a song, an
    // album on its page, and a film or episode on its page.
    let pick = try_use_context::<super::playlists::PlaylistPick>();
    let listed: Vec<ItemRef> = match (kind, album) {
        (QueueTarget::AlbumPage, Some(album)) => vec![album],
        (QueueTarget::Song | QueueTarget::AlbumPage | QueueTarget::VideoPage, _) => {
            tracks.iter().map(|t| t.id).collect()
        }
        _ => Vec::new(),
    };
    let playlist_label = format!("Add {name} to a playlist");
    let playlist_from = match kind {
        QueueTarget::Song => "song",
        QueueTarget::AlbumPage => "album",
        _ => "title",
    };
    let playlist_name = name.clone();
    // In a group the group picks what plays, and the player ignores the
    // video queue, so nothing offers to fill it (V853).
    let Some(mut queue) = queue.filter(|_| !(kind.video() && in_group)) else {
        return rsx! {};
    };
    // A row's buttons answer `a` and `A` only from that row: with the focus
    // elsewhere on a show's page, they would queue its first episode.
    let row_only = kind == QueueTarget::EpisodeRow;
    // `start`: a Shift-click, which also starts the queue when nothing
    // plays (B1540/V1541).
    let put = move |place: Place, start: bool| {
        let (tracks, name) = (tracks.clone(), name.clone());
        let listed_from = listed_from.clone();
        let together = together.clone();
        spawn(async move {
            let found = match (
                tracks.is_empty(),
                album,
                reads_from(listed_from.as_ref(), ctx.as_ref()),
            ) {
                (false, _, _) | (true, None, _) => Ok(tracks),
                (true, Some(album), Some(api)) => {
                    list_all(&api, &call("queue", "album"), album, None, INDEX_ORDER)
                        .await
                        .map_err(|e| e.to_string())
                }
                (true, Some(_), None) => Err("not signed in".to_owned()),
            };
            let target = kind.label();
            let place_label = place.label();
            match found {
                Ok(items) => {
                    let songs: Vec<Track> = if kind.video() {
                        items
                            .iter()
                            .filter(|i| video_kind(i.kind))
                            .map(Track::video)
                            .collect()
                    } else {
                        items
                            .iter()
                            .filter(|i| i.kind == ItemKind::Audio)
                            .map(Track::from)
                            .collect()
                    };
                    let count = songs.len();
                    platform::info(&added_line(place_label, target, count));
                    // Whether the added songs come first, so a started queue
                    // begins with them.
                    let leads = place == Place::Next || queue.peek().upcoming().is_empty();
                    match place {
                        Place::Next => queue.write().play_next(songs),
                        Place::End => queue.write().add(songs),
                    }
                    let in_group = together.as_ref().is_some_and(|t| t.view.peek().active);
                    let player = stage
                        .filter(|_| nav.is_some())
                        .map(|StageCtx(s)| s.peek().item);
                    let verdict =
                        idle_start(start, kind.video(), in_group, player, queue.peek().next());
                    platform::info(&format!(
                        "pharos: queue idle start verdict={} target={target} place={place_label} item={:?}",
                        verdict.label(),
                        match verdict {
                            IdleStart::Start(id) => Some(id),
                            _ => None,
                        }
                    ));
                    let started = match (verdict, nav) {
                        (IdleStart::Start(id), Some(nav)) => {
                            nav.0.call(Route::Watch(id));
                            true
                        }
                        _ => false,
                    };
                    note.set(Some(match (place, count) {
                        (_, 0) => kind.nothing(&name),
                        (_, _) if started && leads => format!("Playing {name}."),
                        (_, _) if started => format!("{name} added. Playing the queue."),
                        (Place::Next, _) => format!("{name} plays next."),
                        (Place::End, _) => format!("{name} added to the queue."),
                    }));
                }
                Err(e) => {
                    platform::warn(&format!(
                        "pharos: queue add failed place={place_label} target={target} album={album:?} error={e}"
                    ));
                    note.set(Some(format!("Could not queue {name}.")));
                }
            }
            let mine = *shown.peek() + 1;
            shown.set(mine);
            platform::sleep_ms(QUEUED_NOTE_MS).await;
            if *shown.peek() == mine {
                note.set(None);
            }
        });
    };
    let put_end = put.clone();
    // An album page shows them as round icon pills beside Play and Shuffle
    // (B1347/V1318); their names stay in the aria-label and title.
    let labelled = kind == QueueTarget::VideoPage;
    let button_class = kind.button_class();
    // Only music starts on a Shift-click.
    let hint = if kind.video() { "" } else { SHIFT_HINT };
    rsx! {
        div { class: "pharos-queue-buttons", "data-target": kind.label(),
            "data-noted": note().is_some_and(|t| !t.is_empty()).then_some("true"),
            button {
                class: "{button_class}",
                r#type: "button",
                title: "{next_label}{hint}",
                "data-key-action": "queue-next",
                "data-key-row-only": row_only.then_some("true"),
                aria_label: "{next_label}",
                onclick: move |evt: MouseEvent| {
                    evt.stop_propagation();
                    evt.prevent_default();
                    put(Place::Next, evt.modifiers().shift());
                },
                Icon { path: ICON_QUEUE_NEXT }
                if labelled { span { class: "pharos-button-label", "Play next" } }
            }
            button {
                class: "{button_class}",
                r#type: "button",
                title: "{end_label}{hint}",
                "data-key-action": "queue-end",
                "data-key-row-only": row_only.then_some("true"),
                aria_label: "{end_label}",
                onclick: move |evt: MouseEvent| {
                    evt.stop_propagation();
                    evt.prevent_default();
                    put_end(Place::End, evt.modifiers().shift());
                },
                Icon { path: ICON_QUEUE_ADD }
                if labelled { span { class: "pharos-button-label", "Add to queue" } }
            }
            if pick.is_some() && !listed.is_empty() {
                button {
                    class: "{button_class} pharos-playlist-add",
                    r#type: "button",
                    title: "{playlist_label}",
                    "data-key-action": "playlist-add",
                    "data-key-row-only": row_only.then_some("true"),
                    aria_label: "{playlist_label}",
                    onclick: move |evt: MouseEvent| {
                        evt.stop_propagation();
                        evt.prevent_default();
                        super::playlists::ask_to_add(pick, super::playlists::PickRequest {
                            items: listed.clone(),
                            name: playlist_name.clone(),
                            from: playlist_from,
                        });
                    },
                    Icon { path: super::playlists::ICON_PLAYLIST }
                    if labelled { span { class: "pharos-button-label", "Add to playlist" } }
                }
            }
            if let (Some(song), Some(MixCtx(mut mix))) = (mix_song, mix) {
                button {
                    class: "pharos-queue-button pharos-mix-from",
                    "data-key-action": "mix",
                    r#type: "button",
                    title: "{mix_label}",
                    aria_label: "{mix_label}",
                    onclick: move |evt: MouseEvent| {
                        evt.stop_propagation();
                        evt.prevent_default();
                        mixes::start(&mut queue.write(), &mut mix.write(), "More like this".to_owned(), radio(song), true);
                    },
                    Icon { path: ICON_MIX }
                }
            }
            span { class: "pharos-queue-note", role: "status",
                if let Some(text) = note() { "{text}" }
            }
        }
    }
}

/// The episodes either side of one, for the player's previous and next.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Neighbours {
    pub previous: Option<ItemRef>,
    pub next: Option<ItemRef>,
}

/// `episode`'s neighbours: the episodes beside it in its season, else the
/// last of the season before or the first of the season after. Crossing a
/// season skips specials (season 0), so season 1 runs on into season 2; a
/// special has neighbours only among the specials. A track's parent is its
/// album, so it gets the tracks beside it; its artist lists no seasons, so
/// it never crosses albums.
pub async fn neighbours<A: PharosApi>(
    api: &A,
    info: &CallInfo,
    episode: &Item,
) -> Result<Neighbours, ClientError> {
    Ok(neighbours_and_rest(api, info, episode).await?.0)
}

/// [`neighbours`], and the items after `episode` in its season or on its
/// album, which seed the play queue (B435/V375).
pub async fn neighbours_and_rest<A: PharosApi>(
    api: &A,
    info: &CallInfo,
    episode: &Item,
) -> Result<(Neighbours, Vec<Item>), ClientError> {
    let Some(season) = episode.parent else {
        return Ok((Neighbours::default(), Vec::new()));
    };
    let episodes = |season| list_all(api, info, season, None, INDEX_ORDER);
    // The season's series is needed only at a season's edge, but asking for
    // it alongside the episodes costs no extra round trip.
    let (here, season_detail) = join(episodes(season), api.detail(info, season)).await;
    let here = here?;
    let Some(at) = here.iter().position(|e| e.id == episode.id) else {
        return Ok((Neighbours::default(), Vec::new()));
    };
    let mut near = Neighbours {
        previous: at.checked_sub(1).and_then(|i| here.get(i)).map(|e| e.id),
        next: here.get(at + 1).map(|e| e.id),
    };
    let rest = here.get(at + 1..).map(<[Item]>::to_vec).unwrap_or_default();
    if near.previous.is_some() && near.next.is_some() {
        return Ok((near, rest));
    }
    let Some(series) = season_detail?.item.parent else {
        return Ok((near, rest));
    };
    let mut seasons = list_all(api, info, series, Some(ItemKind::Season), "").await?;
    seasons.sort_by_key(|s| s.episode.unwrap_or(u32::MAX));
    let Some(s) = seasons.iter().position(|x| x.id == season) else {
        return Ok((near, rest));
    };
    let regular = |x: &&Item| x.episode != Some(0);
    if seasons.get(s).is_some_and(|x| !regular(&x)) {
        return Ok((near, rest));
    }
    let before = near
        .previous
        .is_none()
        .then(|| seasons.get(..s).and_then(|b| b.iter().rev().find(regular)))
        .flatten();
    let after = near
        .next
        .is_none()
        .then(|| seasons.get(s + 1..).and_then(|a| a.iter().find(regular)))
        .flatten();
    let edge = |season: Option<&Item>| {
        let id = season.map(|s| s.id);
        async move {
            match id {
                Some(id) => episodes(id).await.map(Some),
                None => Ok(None),
            }
        }
    };
    let (before, after) = try_join(edge(before), edge(after)).await?;
    if let Some(before) = before {
        near.previous = before.last().map(|e| e.id);
    }
    if let Some(after) = after {
        near.next = after.first().map(|e| e.id);
    }
    Ok((near, rest))
}

/// Every child of `parent`, page after page: a season can run past one page.
pub(super) async fn list_all<A: PharosApi>(
    api: &A,
    info: &CallInfo,
    parent: ItemRef,
    group: Option<ItemKind>,
    sort_by: &str,
) -> Result<Vec<Item>, ClientError> {
    let mut items = Vec::new();
    loop {
        let start = u32::try_from(items.len()).unwrap_or(u32::MAX);
        let page = api
            .list(info, parent, group, sort_by, start, BROWSE_PAGE)
            .await?;
        let got = page.items.len();
        items.extend(page.items);
        if got == 0 || u32::try_from(items.len()).unwrap_or(u32::MAX) >= page.total {
            return Ok(items);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::cell::RefCell;
    use std::collections::HashMap;

    use pharos_client::api::{
        Capabilities, Decision, Home, PlaybackGrant, StartTracks, TrackPicks,
    };

    use super::*;
    use crate::native::views::Nav;

    fn item(id: ItemRef, kind: ItemKind, name: &str) -> Item {
        Item {
            id,
            kind,
            name: name.into(),
            year: None,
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

    fn detail(item: Item) -> Detail {
        Detail {
            item,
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
            book: None,
            read_position: None,
            extras: Vec::new(),
        }
    }

    fn page(items: Vec<Item>) -> Page {
        Page {
            total: items.len() as u32,
            items,
            start: 0,
        }
    }

    #[test]
    fn the_tiles_from_the_first_in_view_arrive_and_each_has_its_place() {
        assert_eq!(
            arrival(0, 0, false),
            (Some("pharos-arrive"), Some("--fx-r: 0".to_owned()))
        );
        assert_eq!(
            arrival(3, 0, true),
            (
                Some("pharos-album-tile pharos-arrive"),
                Some("--fx-r: 10".to_owned())
            )
        );
        assert_eq!(
            arrival(ARRIVING_TILES - 1, 0, false).0,
            Some("pharos-arrive")
        );
        assert_eq!(arrival(ARRIVING_TILES, 0, false), (None, None));
        assert_eq!(
            arrival(ARRIVING_TILES, 0, true),
            (Some("pharos-album-tile"), None)
        );
        // B579: a grid that comes back scrolled to tile 150 animates the
        // tiles from a screen above there, not the ones far above it.
        let first = 150 - ARRIVING_LEAD;
        assert_eq!(arrival(first - 1, 150, false), (None, None));
        assert_eq!(
            arrival(first, 150, false).1,
            Some(format!("--fx-r: {}", (first * 7) % 11))
        );
        assert_eq!(
            arrival(150 + ARRIVING_TILES - 1, 150, false).0,
            Some("pharos-arrive")
        );
        assert_eq!(arrival(150 + ARRIVING_TILES, 150, false), (None, None));
        let scatter: Vec<usize> = (0..ARRIVING_TILES)
            .map(|at| {
                let style = arrival(at, 0, false).1.unwrap_or_default();
                style
                    .rsplit(' ')
                    .next()
                    .and_then(|r| r.parse().ok())
                    .unwrap_or(99)
            })
            .collect();
        assert!(scatter.iter().all(|r| *r <= 10), "{scatter:?}");
    }

    #[test]
    fn arriving_tiles_know_their_row_and_column_on_screen() {
        // Three columns, rows 300 px apart, the last row short.
        let tiles: Vec<(f64, f64)> = [10.0, 10.0, 10.5, 310.0, 310.0, 310.0, 610.0]
            .iter()
            .map(|top| (*top, 280.0))
            .collect();
        assert_eq!(
            arrival_cells(&tiles, 0.0),
            vec![(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2), (2, 0)]
        );
        // Scrolled so the first row is out of view: the second row leads.
        assert_eq!(
            arrival_cells(&tiles, 300.0),
            vec![(0, 0), (0, 1), (0, 2), (0, 0), (0, 1), (0, 2), (1, 0)]
        );
        assert!(arrival_cells(&[], 0.0).is_empty());
    }

    #[test]
    fn the_warp_flies_each_tile_out_from_the_middle_of_the_screen() {
        let view = (1000.0, 600.0);
        // A tile centred on the screen goes nowhere and leads the ripple.
        assert_eq!(
            arrival_pull((450.0, 250.0, 100.0, 100.0), view),
            (0.0, 0.0, 0.0)
        );
        // One in the top left corner starts from the middle, a whole half
        // diagonal away.
        let (dx, dy, share) = arrival_pull((-50.0, -50.0, 100.0, 100.0), view);
        assert_eq!((dx, dy), (500.0, 300.0));
        assert!((share - 1.0).abs() < 1e-9, "{share}");
        // Far below the fold it is last, but no later than twice that.
        assert_eq!(arrival_pull((450.0, 5000.0, 100.0, 100.0), view).2, 2.0);
        assert_eq!(arrival_pull((0.0, 0.0, 0.0, 0.0), (0.0, 0.0)).2, 0.0);
    }

    /// B490: switching libraries from the top bar keeps the same `GridView`
    /// mounted with new props, so the grid must start afresh for the new
    /// library rather than keep showing the one it opened on.
    #[test]
    fn a_switch_to_another_library_shows_that_library() {
        use futures_util::FutureExt as _;
        use std::rc::Rc;

        #[derive(Clone)]
        struct Props(Rc<RefCell<(u64, &'static str)>>);
        impl PartialEq for Props {
            fn eq(&self, _: &Self) -> bool {
                false
            }
        }
        #[component]
        fn Harness(shown: Props) -> Element {
            use_context_provider(|| Nav(EventHandler::new(|_: Route| {})));
            let api = use_signal(|| None::<pharos_client::api::NativeApi>);
            let machine = use_signal(super::super::machine::Machine::new);
            let marks = use_signal(|| 0);
            use_context_provider(|| Ctx {
                api,
                offline: Signal::new(None),
                machine,
                marks,
            });
            let (id, name) = *shown.0.borrow();
            let kind = ItemKind::Movie;
            rsx! {
                GridView {
                    title: name.to_owned(),
                    page: page(vec![item(ItemRef::Real(id * 10), kind, name)]),
                    more: Some(Listing::of(ItemRef::Real(id), None, "SortName")),
                    library: true,
                }
            }
        }
        let settle = |dom: &mut VirtualDom| {
            for _ in 0..8 {
                if dom.wait_for_work().now_or_never().is_none() {
                    break;
                }
                dom.render_immediate(&mut dioxus::dioxus_core::NoOpMutations);
            }
        };
        let shown = Props(Rc::new(RefCell::new((1, "Films"))));
        let mut dom = VirtualDom::new_with_props(
            Harness,
            HarnessProps {
                shown: shown.clone(),
            },
        );
        dom.rebuild_in_place();
        settle(&mut dom);
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains(r#"href="/ui/title/10""#), "{html}");

        *shown.0.borrow_mut() = (2, "Shows");
        dom.mark_dirty(ScopeId::APP);
        dom.render_immediate(&mut dioxus::dioxus_core::NoOpMutations);
        settle(&mut dom);
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains(r#"href="/ui/title/20""#), "{html}");
        assert!(!html.contains(r#"href="/ui/title/10""#), "{html}");
    }

    struct NoGrant;
    impl PlaybackGrant for NoGrant {
        async fn report(
            &self,
            _: &CallInfo,
            _: u64,
            _: bool,
            _: TrackPicks,
        ) -> Result<(), ClientError> {
            Ok(())
        }
        async fn stop(&self, _: &CallInfo, _: u64) -> Result<(), ClientError> {
            Ok(())
        }
    }

    /// A server with fixed details and listings; records each listing asked
    /// for as (parent, group, sort).
    #[derive(Default)]
    struct Fake {
        details: HashMap<ItemRef, Detail>,
        lists: HashMap<(ItemRef, Option<ItemKind>), Vec<Item>>,
        asked: RefCell<Vec<(ItemRef, Option<ItemKind>, String)>>,
        /// Every listing's route, action, start index and limit.
        stamped: RefCell<Vec<(String, String, u32, u32)>>,
        /// Refuses every listing.
        refuse_lists: bool,
        /// Refuses the listings of these parents only.
        refuse_parents: Vec<ItemRef>,
        /// Refuses the listings grouped as these kinds only.
        refuse_groups: Vec<ItemKind>,
        /// Whether each listing asked for box sets folded (B1086).
        collapsed: RefCell<Vec<bool>>,
        /// Each listing's choice about books no client can open (B1420).
        unreadable: RefCell<Vec<Unreadable>>,
    }

    fn refused() -> ClientError {
        ClientError::Api {
            kind: "notFound",
            reason: "item not found".into(),
            trace_id: String::new(),
        }
    }

    impl PharosApi for Fake {
        type Playing = NoGrant;
        async fn home(&self, _: &CallInfo) -> Result<Home, ClientError> {
            Ok(Home::default())
        }
        async fn views(&self, _: &CallInfo) -> Result<Page, ClientError> {
            Ok(Page::default())
        }
        async fn query(
            &self,
            info: &CallInfo,
            listing: &Listing,
            start: u32,
            limit: u32,
        ) -> Result<Page, ClientError> {
            let (parent, group) = (listing.parent, listing.group);
            self.collapsed.borrow_mut().push(listing.collapse);
            self.unreadable.borrow_mut().push(listing.unreadable);
            self.asked
                .borrow_mut()
                .push((parent, group, listing.sort_by.clone()));
            self.stamped.borrow_mut().push((
                info.ui_route.clone(),
                info.ui_action.clone(),
                start,
                limit,
            ));
            if self.refuse_lists
                || self.refuse_parents.contains(&parent)
                || group.is_some_and(|g| self.refuse_groups.contains(&g))
            {
                return Err(refused());
            }
            let all = self
                .lists
                .get(&(parent, group))
                .cloned()
                .unwrap_or_default();
            Ok(Page {
                total: all.len() as u32,
                items: all
                    .into_iter()
                    .skip(start as usize)
                    .take(limit as usize)
                    .collect(),
                start,
            })
        }
        async fn index(&self, _: &CallInfo, _: &Listing) -> Result<ListIndex, ClientError> {
            Ok(ListIndex::default())
        }
        async fn search(&self, _: &CallInfo, _: &str, _: u32) -> Result<Page, ClientError> {
            Ok(Page::default())
        }
        async fn detail(&self, _: &CallInfo, id: ItemRef) -> Result<Detail, ClientError> {
            self.details.get(&id).cloned().ok_or_else(refused)
        }
        async fn person(
            &self,
            _: &CallInfo,
            _: ItemRef,
        ) -> Result<pharos_client::api::PersonPage, ClientError> {
            Err(refused())
        }
        async fn lyrics(
            &self,
            _: &CallInfo,
            _: ItemRef,
            _: bool,
        ) -> Result<pharos_client::api::Lyrics, ClientError> {
            Ok(Default::default())
        }
        async fn mix(
            &self,
            _: &CallInfo,
            _: &pharos_client::mix::MixSpec,
            _: &[ItemRef],
            _: u32,
        ) -> Result<pharos_client::mix::MixBatch, ClientError> {
            Ok(Default::default())
        }
        async fn play(
            &self,
            _: &CallInfo,
            _: ItemRef,
            _: &str,
            _: &Capabilities,
            _: TrackPicks,
        ) -> Result<(Decision, NoGrant), ClientError> {
            Err(refused())
        }
        async fn start_tracks(
            &self,
            _: &CallInfo,
            _: ItemRef,
            _: &Capabilities,
        ) -> Result<StartTracks, ClientError> {
            Err(refused())
        }
    }

    /// Runs a future the fake answers without waiting.
    fn run<T>(f: impl std::future::Future<Output = T>) -> T {
        use std::task::{Context, Poll, Waker};
        let mut f = std::pin::pin!(f);
        match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("the fake server never waits"),
        }
    }

    const SERIES: ItemRef = ItemRef::Synth(10);
    const SPECIALS: ItemRef = ItemRef::Synth(11);
    const S1: ItemRef = ItemRef::Synth(12);
    const S2: ItemRef = ItemRef::Synth(13);
    const S3: ItemRef = ItemRef::Synth(14);
    const S4: ItemRef = ItemRef::Synth(15);

    fn show_fake() -> Fake {
        let mut fake = Fake::default();
        fake.details
            .insert(SERIES, detail(item(SERIES, ItemKind::Series, "Show")));
        let mut s2 = item(S2, ItemKind::Season, "Season 2");
        s2.parent = Some(SERIES);
        s2.series_name = Some("Show".into());
        fake.details.insert(S2, detail(s2));
        let season = |id, n, name| {
            let mut s = item(id, ItemKind::Season, name);
            s.episode = Some(n);
            s
        };
        fake.lists.insert(
            (SERIES, Some(ItemKind::Season)),
            vec![
                season(SPECIALS, 0, "Specials"),
                season(S1, 1, "Season 1"),
                season(S2, 2, "Season 2"),
            ],
        );
        fake.lists.insert(
            (S1, None),
            vec![item(ItemRef::Real(1), ItemKind::Episode, "Pilot")],
        );
        fake.lists.insert(
            (S2, None),
            vec![item(ItemRef::Real(2), ItemKind::Episode, "Return")],
        );
        fake
    }

    #[test]
    fn a_series_opens_on_its_first_regular_season_in_episode_order() {
        let fake = show_fake();
        let Browse::Show(show) = run(load(&fake, &CallInfo::default(), SERIES, |_| {})).unwrap()
        else {
            panic!("not a show page");
        };
        assert_eq!(show.title, "Show");
        assert_eq!(show.selected, Some(S1));
        assert_eq!(show.seasons.len(), 3);
        assert_eq!(show.episodes.items[0].name, "Pilot");
        assert!(fake
            .asked
            .borrow()
            .contains(&(S1, None, INDEX_ORDER.to_owned())));
    }

    /// T038-200 (FR-201 before): a viewer who has watched all of season 1
    /// still lands on season 1, and the page says why.
    #[test]
    fn a_series_page_says_why_it_opened_on_its_season() {
        let mut fake = show_fake();
        let mut pilot = item(ItemRef::Real(1), ItemKind::Episode, "Pilot");
        pilot.played = true;
        fake.lists.insert((S1, None), vec![pilot]);
        let Browse::Show(show) = run(load(&fake, &CallInfo::default(), SERIES, |_| {})).unwrap()
        else {
            panic!("not a show page");
        };
        assert_eq!(show.selected, Some(S1));
        assert_eq!(show.pick, SeasonPick::FirstRegular);
        let html = render(move || rsx! { ShowView { show: show.clone() } });
        assert!(
            html.contains("data-season-pick=\"first-regular\""),
            "{html}"
        );

        let Browse::Show(asked) = run(load(&fake, &CallInfo::default(), S2, |_| {})).unwrap()
        else {
            panic!("not a show page");
        };
        assert_eq!(asked.pick, SeasonPick::Asked);
    }

    /// An episode of `season` numbered `n`, as the series' listings give it.
    fn ep_of(id: u64, season: ItemRef, n: u32, name: &str) -> Item {
        let mut e = item(ItemRef::Real(id), ItemKind::Episode, name);
        e.parent = Some(season);
        e.episode = Some(n);
        e
    }

    fn opened(fake: &Fake) -> Show {
        let Browse::Show(show) = run(load(fake, &CallInfo::default(), SERIES, |_| {})).unwrap()
        else {
            panic!("not a show page");
        };
        show
    }

    /// FR-201: season 1 watched, the page opens on season 2 and Play starts
    /// its first episode.
    #[test]
    fn a_series_opens_on_the_season_after_a_finished_one() {
        let mut fake = show_fake();
        let mut pilot = ep_of(1, S1, 1, "Pilot");
        pilot.played = true;
        fake.lists.insert((S1, None), vec![pilot.clone()]);
        fake.lists.insert((SERIES, None), vec![pilot]);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S2));
        assert_eq!(show.pick, SeasonPick::NextUp);
        assert_eq!(show.next_up, Some(ItemRef::Real(2)));
        assert_eq!(play_target(&show).map(|e| e.name.as_str()), Some("Return"));
        assert!(fake.asked.borrow().contains(&(
            SERIES,
            None,
            "DatePlayed,ParentIndexNumber,IndexNumber".to_owned()
        )));
        let html = render(move || rsx! { ShowView { show: show.clone() } });
        assert!(html.contains("data-season-pick=\"next-up\""), "{html}");
    }

    /// FR-201: a part-watched episode keeps its season and Play resumes it.
    #[test]
    fn a_series_opens_on_the_season_being_watched() {
        let mut fake = show_fake();
        let mut back = ep_of(2, S2, 1, "Return");
        back.position_ms = 5_000;
        back.runtime_ms = 60_000;
        fake.lists.insert((S2, None), vec![back.clone()]);
        fake.lists.insert((SERIES, None), vec![back]);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S2));
        assert_eq!(show.pick, SeasonPick::Resume);
        assert_eq!(play_target(&show).map(|e| e.id), Some(ItemRef::Real(2)));
    }

    /// FR-102's rule: the next is the first unwatched after the last played,
    /// not the first unwatched of the season.
    #[test]
    fn play_starts_the_episode_after_the_last_played_not_a_skipped_one() {
        let mut fake = show_fake();
        let first = ep_of(1, S1, 1, "Skipped");
        let mut second = ep_of(3, S1, 2, "Seen");
        second.played = true;
        let third = ep_of(4, S1, 3, "Next");
        fake.lists
            .insert((S1, None), vec![first, second.clone(), third]);
        fake.lists.insert((SERIES, None), vec![second]);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S1));
        assert_eq!(show.pick, SeasonPick::NextUp);
        assert_eq!(play_target(&show).map(|e| e.name.as_str()), Some("Next"));
    }

    #[test]
    fn a_finished_series_opens_on_the_last_season_watched() {
        let mut fake = show_fake();
        let mut pilot = ep_of(1, S1, 1, "Pilot");
        pilot.played = true;
        let mut back = ep_of(2, S2, 1, "Return");
        back.played = true;
        fake.lists.insert((S1, None), vec![pilot]);
        fake.lists.insert((S2, None), vec![back.clone()]);
        fake.lists.insert((SERIES, None), vec![back]);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S2));
        assert_eq!(show.pick, SeasonPick::Finished);
        assert_eq!(show.next_up, None);
    }

    /// Nothing watched: the most recent "play" the server lists is an
    /// unstarted episode, and the page keeps its first regular season.
    #[test]
    fn a_series_with_nothing_watched_opens_on_season_one() {
        let mut fake = show_fake();
        fake.lists
            .insert((SERIES, None), vec![ep_of(2, S2, 1, "Return")]);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S1));
        assert_eq!(show.pick, SeasonPick::FirstRegular);
    }

    /// `n` watched episodes of `season`, numbered from 1, ids from `base`.
    fn watched(base: u64, season: ItemRef, n: u32) -> Vec<Item> {
        (1..=n)
            .map(|i| {
                let mut e = ep_of(base + u64::from(i), season, i, "Seen");
                e.played = true;
                e
            })
            .collect()
    }

    /// The show fake with four regular seasons after the specials.
    fn long_show_fake() -> Fake {
        let mut fake = show_fake();
        let season = |id, n, name| {
            let mut s = item(id, ItemKind::Season, name);
            s.episode = Some(n);
            s
        };
        fake.lists.insert(
            (SERIES, Some(ItemKind::Season)),
            vec![
                season(SPECIALS, 0, "Specials"),
                season(S1, 1, "Season 1"),
                season(S2, 2, "Season 2"),
                season(S3, 3, "Season 3"),
                season(S4, 4, "Season 4"),
            ],
        );
        fake
    }

    /// The walk reads SEASON_WALK later seasons; all watched with more
    /// unread, the page stays on the last played episode's season.
    #[test]
    fn a_walk_past_its_limit_stays_on_the_last_played_season() {
        let mut fake = long_show_fake();
        let s1 = watched(100, S1, 1);
        fake.lists.insert((S1, None), s1.clone());
        fake.lists.insert((S2, None), watched(200, S2, 1));
        fake.lists.insert((S3, None), watched(300, S3, 1));
        fake.lists
            .insert((S4, None), vec![ep_of(401, S4, 1, "Unread")]);
        fake.lists.insert((SERIES, None), s1);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S1));
        assert_eq!(show.pick, SeasonPick::WalkLimit);
        assert_eq!(show.next_up, None);
        assert!(!fake.asked.borrow().iter().any(|(p, _, _)| *p == S4));
    }

    /// A later season longer than one page, its first page all watched:
    /// the next episode is past what was read.
    #[test]
    fn a_later_season_watched_past_its_first_page_is_unplaced() {
        let mut fake = show_fake();
        let s1 = watched(100, S1, 1);
        fake.lists.insert((S1, None), s1.clone());
        fake.lists
            .insert((S2, None), watched(1000, S2, BROWSE_PAGE + 1));
        fake.lists.insert((SERIES, None), s1);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S2));
        assert_eq!(show.pick, SeasonPick::Unplaced);
        assert_eq!(show.next_up, None);
    }

    /// The last played episode is past the first page of its season: the
    /// page keeps that season and cannot name the next.
    #[test]
    fn a_last_played_episode_past_the_first_page_is_unplaced() {
        let mut fake = show_fake();
        let mut s1 = watched(1000, S1, BROWSE_PAGE + 1);
        s1.push(ep_of(2000, S1, BROWSE_PAGE + 2, "Next"));
        let last = s1[BROWSE_PAGE as usize].clone();
        fake.lists.insert((S1, None), s1);
        fake.lists.insert((SERIES, None), vec![last]);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S1));
        assert_eq!(show.pick, SeasonPick::Unplaced);
        assert_eq!(show.next_up, None);
    }

    /// Part-watched past the first page: Play could not start it from the
    /// page, so the page says it cannot place the next rather than "resume".
    #[test]
    fn a_part_watched_episode_past_the_first_page_is_unplaced() {
        let mut fake = show_fake();
        let mut s1 = watched(1000, S1, BROWSE_PAGE);
        let mut stopped = ep_of(2000, S1, BROWSE_PAGE + 1, "Stopped");
        stopped.position_ms = 5_000;
        stopped.runtime_ms = 60_000;
        s1.push(stopped.clone());
        fake.lists.insert((S1, None), s1);
        fake.lists.insert((SERIES, None), vec![stopped]);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S1));
        assert_eq!(show.pick, SeasonPick::Unplaced);
        assert_eq!(show.next_up, None);
    }

    /// A watched special: the walk goes on to the first regular season
    /// after the specials.
    #[test]
    fn a_last_played_special_opens_the_next_regular_season() {
        let mut fake = show_fake();
        let special = watched(500, SPECIALS, 1);
        fake.lists.insert((SPECIALS, None), special.clone());
        fake.lists
            .insert((S1, None), vec![ep_of(1, S1, 1, "Pilot")]);
        fake.lists.insert((SERIES, None), special);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S1));
        assert_eq!(show.pick, SeasonPick::NextUp);
        assert_eq!(show.next_up, Some(ItemRef::Real(1)));
    }

    /// An episode marked unwatched keeps its play date and tops the
    /// listing; the newest started one below it is the viewer's place.
    #[test]
    fn an_episode_marked_unwatched_does_not_hide_the_last_started() {
        let mut fake = show_fake();
        let mut pilot = ep_of(1, S1, 1, "Pilot");
        pilot.played = true;
        fake.lists.insert((S1, None), vec![pilot.clone()]);
        fake.lists
            .insert((SERIES, None), vec![ep_of(9, S2, 3, "Unmarked"), pilot]);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S2));
        assert_eq!(show.pick, SeasonPick::NextUp);
    }

    /// A listing the next-up search needs fails: the page still opens, on
    /// its default season.
    #[test]
    fn a_failed_next_up_listing_falls_back_to_the_default_season() {
        let mut fake = show_fake();
        let mut back = ep_of(2, S2, 1, "Return");
        back.played = true;
        fake.lists.insert((SERIES, None), vec![back]);
        fake.refuse_parents.push(S2);
        let show = opened(&fake);
        assert_eq!(show.selected, Some(S1));
        assert_eq!(show.pick, SeasonPick::FirstRegular);
        assert_eq!(show.next_up, None);
    }

    #[test]
    fn the_next_episode_past_a_partial_page_is_unknown() {
        let mut last = ep_of(1, S1, 1, "Pilot");
        last.played = true;
        let partial = Page {
            items: vec![last.clone()],
            total: 30,
            start: 0,
        };
        assert_eq!(after_last(&last, &partial), After::Unknown);
        assert_eq!(after_last(&last, &page(vec![last.clone()])), After::Past);
        assert_eq!(after_last(&last, &page(Vec::new())), After::Unknown);
    }

    /// FR-202: a row offering the queue buttons has one "more" control
    /// that folds them on a phone; a row without them has none.
    #[test]
    fn an_episode_row_folds_its_queue_buttons_behind_more() {
        let ep = ep_of(1, S1, 1, "Pilot");
        let row = ep.clone();
        let html = render(move || {
            use_context_provider(|| {
                VideoQueueCtx(Signal::new(Default::default()), Signal::new(false))
            });
            rsx! { EpisodeRow { episode: row.clone() } }
        });
        assert!(html.contains("class=\"pharos-episode-more\""), "{html}");
        assert!(html.contains("aria-label=\"More for 1. Pilot\""), "{html}");
        assert!(html.contains("aria-expanded=false"), "{html}");
        assert!(html.contains("data-target=\"episode_row\""), "{html}");
        let bare = render(move || rsx! { EpisodeRow { episode: ep.clone() } });
        assert!(!bare.contains("pharos-episode-more"), "{bare}");
    }

    /// FR-204: the tab and the albums' order round-trip through the URL;
    /// Artists in name order keeps the bare URL.
    #[test]
    fn a_music_library_keeps_its_tab_and_album_order_in_the_url() {
        let plain = Narrow::default();
        assert_eq!(music_query(MusicTab::Artists, &plain), "");
        assert_eq!(music_query(MusicTab::Playlists, &plain), "?tab=playlists");
        assert_eq!(music_query(MusicTab::Albums, &plain), "?tab=albums");
        let newest = plain.ordered(Order::Released);
        assert_eq!(
            music_query(MusicTab::Albums, &newest),
            "?tab=albums&sort=released"
        );
        assert_eq!(
            music_choice("?tab=albums&sort=released"),
            (MusicTab::Albums, newest.clone())
        );
        assert_eq!(music_choice(""), (MusicTab::Artists, Narrow::default()));
        assert_eq!(
            music_choice("?tab=nonsense&genre=Rock"),
            (MusicTab::Artists, Narrow::default())
        );
        for tab in MusicTab::ALL {
            assert_eq!(music_choice(&music_query(tab, &newest)).0, tab);
        }
    }

    /// FR-204: the arrows, Home and End move along the tabs, wrapping.
    #[test]
    fn music_tabs_step_by_arrow_key() {
        let key = |k| Key::Named(k);
        assert_eq!(
            MusicTab::Artists.stepped(&key(NamedKey::ArrowRight)),
            Some(MusicTab::Albums)
        );
        assert_eq!(
            MusicTab::Artists.stepped(&key(NamedKey::ArrowLeft)),
            Some(MusicTab::Playlists)
        );
        assert_eq!(
            MusicTab::Playlists.stepped(&key(NamedKey::ArrowRight)),
            Some(MusicTab::Artists)
        );
        assert_eq!(
            MusicTab::Albums.stepped(&key(NamedKey::Home)),
            Some(MusicTab::Artists)
        );
        assert_eq!(
            MusicTab::Albums.stepped(&key(NamedKey::End)),
            Some(MusicTab::Playlists)
        );
        assert_eq!(MusicTab::Albums.stepped(&Key::Character("a".into())), None);
    }

    /// FR-204: the tabs are one tab stop that the arrows, `[` and `]` step
    /// along.
    #[test]
    fn a_music_library_has_keyed_tabs() {
        #[component]
        fn Harness() -> Element {
            use_context_provider(|| Nav(EventHandler::new(|_: Route| {})));
            let api = use_signal(|| None::<pharos_client::api::NativeApi>);
            let machine = use_signal(super::super::machine::Machine::new);
            let marks = use_signal(|| 0);
            use_context_provider(|| Ctx {
                api,
                offline: Signal::new(None),
                machine,
                marks,
            });
            let artist = item(ItemRef::Synth(5), ItemKind::Artist, "An Artist");
            rsx! {
                MusicLibraryView {
                    title: "Music".to_owned(),
                    library: ItemRef::Real(1),
                    artists: page(vec![artist]),
                    albums: page(Vec::new()),
                }
            }
        }
        let mut dom = VirtualDom::new(Harness);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("data-key-tabs=\"music\""), "{html}");
        assert!(html.contains("id=\"pharos-music-tab-artists\""), "{html}");
        assert_eq!(html.matches("tabindex=\"0\"").count(), 1, "{html}");
        assert_eq!(html.matches("tabindex=\"-1\"").count(), 2, "{html}");
    }

    /// B1334/V1305: a music library's name is lit in the bar above, so its
    /// heading is for screen readers only, and its tabs sit in the one row
    /// that holds the Albums order. Artists, the tab it opens on, has no
    /// order to choose, so no Sort pill.
    #[test]
    fn a_music_library_keeps_its_heading_for_readers_and_its_tabs_on_one_row() {
        let html = render(|| {
            let api = use_signal(|| None::<pharos_client::api::NativeApi>);
            let machine = use_signal(super::super::machine::Machine::new);
            let marks = use_signal(|| 0);
            use_context_provider(|| Ctx {
                api,
                offline: Signal::new(None),
                machine,
                marks,
            });
            rsx! {
                MusicLibraryView {
                    title: "Music".to_owned(),
                    library: ItemRef::Real(1),
                    artists: page(Vec::new()),
                    albums: page(Vec::new()),
                }
            }
        });
        assert!(
            html.contains("class=\"pharos-browse pharos-browse-library pharos-music\""),
            "{html}"
        );
        assert!(html.contains("<h2>Music</h2>"), "{html}");
        let bar = html
            .split("class=\"pharos-music-bar\"")
            .nth(1)
            .unwrap_or_else(|| panic!("no tab row: {html}"));
        assert!(bar.contains("role=\"tablist\""), "{html}");
        assert!(!html.contains("<select"), "{html}");
        assert!(!html.contains(SORT_BUTTON_ID), "{html}");
    }

    /// B1334/V1305: the albums' order is one Sort pill, no `<select>`, and
    /// it opens the sheet with only the Sort by and Order groups.
    #[test]
    fn the_albums_order_is_a_sort_pill_and_a_sort_only_sheet() {
        let pill = render(|| {
            let narrow = use_signal(|| Narrow {
                order: Order::Added,
                descending: true,
                ..Narrow::default()
            });
            rsx! { SortPill { narrow } }
        });
        assert!(!pill.contains("<select"), "{pill}");
        assert!(
            pill.contains("aria-label=\"Sort: Date added, Newest first\""),
            "{pill}"
        );
        assert!(pill.contains("aria-haspopup=\"dialog\""), "{pill}");
        assert!(!pill.contains("aria-modal"), "{pill}");

        let sheet = render(|| {
            let narrow = use_signal(Narrow::default);
            let genres = use_signal(|| vec!["Rock".to_owned()]);
            let open = use_signal(|| Some(Opened::Sort));
            rsx! {
                FilterSheet { narrow, genres, grouped: None, opened: Opened::Sort, open, sort_only: true }
            }
        });
        assert!(sheet.contains("aria-modal=\"true\""), "{sheet}");
        assert!(sheet.contains(">Sort</h2>"), "{sheet}");
        let groups: Vec<&str> = sheet
            .split("class=\"pharos-sheet-group\" role=\"group\" aria-label=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        assert_eq!(groups, ["Sort by", "Order"], "{sheet}");
        assert!(!sheet.contains("Rock"), "{sheet}");
    }

    /// FR-210: a failed paging step says why beside its retry.
    /// B1405, V1375: a TV's grid steps by whole rows of 4, 6, 8 or 12, and by
    /// fewer tiles than a browser's.
    /// A grid under a listing read from the device keeps paging the device
    /// while a switch to the server is still loading; outside a listing,
    /// and once signed out under a server listing, there is none to read.
    #[test]
    fn a_shown_device_listing_keeps_reading_the_device() {
        use super::super::source::Library;
        let device = std::rc::Rc::new(super::super::offline_library::OfflineLibrary::default());
        let shown = ShownLibrary {
            generation: 3,
            library: Library::Device(device.clone()),
        };
        assert!(matches!(
            reads_from(Some(&shown), None),
            Some(Library::Device(d)) if std::rc::Rc::ptr_eq(&d, &device)
        ));
        assert!(reads_from(None, None).is_none());
        assert!(
            shown
                == ShownLibrary {
                    generation: 3,
                    library: Library::Device(std::rc::Rc::default()),
                },
            "a listing's source is told apart by its switch"
        );
    }

    #[test]
    fn a_kept_index_is_dropped_by_age_and_by_a_library_change() {
        let mut kept = Vec::new();
        for n in 0..10 {
            keep_newest(&mut kept, format!("k{n}"), n, 8);
        }
        let keys: Vec<_> = kept.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"]);
        // Kept again, it is the newest, once.
        keep_newest(&mut kept, "k3".to_owned(), 30, 8);
        assert_eq!(kept.last(), Some(&("k3".to_owned(), 30)));
        assert_eq!(kept.iter().filter(|(k, _)| k == "k3").count(), 1);

        // Used again, an entry outlasts the ones kept after it.
        assert_eq!(reuse_newest(&mut kept, "k2"), Some(2));
        keep_newest(&mut kept, "k10".to_owned(), 10, 8);
        assert!(kept.iter().any(|(k, _)| k == "k2"));
        assert!(!kept.iter().any(|(k, _)| k == "k4"));
        assert_eq!(reuse_newest(&mut kept, "gone"), None);

        let listing = Listing::of(ItemRef::Real(7), None, "SortName");
        assert_ne!(
            index_key(&listing, 1, 0, None),
            index_key(&listing, 2, 0, None)
        );
        assert_ne!(
            index_key(&listing, 1, 0, None),
            index_key(&listing, 1, 1, None)
        );
        // The device's index is never the server's.
        assert_ne!(
            index_key(&listing, 1, 0, None),
            index_key(&listing, 1, 0, Some(1))
        );
        // Nor is a new device snapshot's index the last one's.
        assert_ne!(
            index_key(&listing, 1, 0, Some(1)),
            index_key(&listing, 1, 0, Some(2))
        );
        let key = index_key(&listing, 1, 0, None);
        keep_index(key.clone(), ListIndex::default());
        assert_eq!(kept_index(&key), Some(ListIndex::default()));
        assert_eq!(kept_index(&index_key(&listing, 2, 0, None)), None);
        assert_eq!(kept_index(&index_key(&listing, 1, 0, Some(1))), None);
        // Signing out drops them, and one fetched before it is never found.
        forget_indexes();
        assert_eq!(kept_index(&key), None);
        keep_index(key.clone(), ListIndex::default());
        assert_eq!(kept_index(&index_key(&listing, 1, 0, None)), None);
    }

    #[test]
    fn a_tv_grid_steps_by_fewer_whole_rows() {
        let tv = grid_page(true);
        assert_eq!(tv, 48);
        assert!(tv < grid_page(false));
        for across in [4, 6, 8, 12] {
            assert_eq!(tv % across, 0, "{across} across");
        }
        assert_eq!(grid_page(false), BROWSE_PAGE);
    }

    #[test]
    fn a_failed_page_says_why() {
        let html =
            render(|| rsx! { PageFailure { reason: Some("media store unavailable".to_owned()) } });
        assert!(
            html.contains("load more: media store unavailable"),
            "{html}"
        );
        assert!(html.contains("role=\"alert\""), "{html}");
        let quiet = render(|| rsx! { PageFailure { reason: None } });
        assert!(!quiet.contains("load more"), "{quiet}");
    }

    /// FR-212: the hero asks for its art at the size it is drawn.
    #[test]
    fn the_hero_asks_for_art_at_its_drawn_size() {
        let mut series = item(SERIES, ItemKind::Series, "Show");
        series.image = Some("/Items/10/Images/Primary".into());
        let d = detail(series);
        let html = render(move || {
            rsx! { Hero { title: "Show".to_owned(), detail: Some(d.clone()), facts: vec![], square: false } }
        });
        assert!(html.contains("fillWidth=240"), "{html}");
        assert!(html.contains("(max-width: 40rem) 10rem, 12rem"), "{html}");
        assert!(html.contains("loading=\"eager\""), "{html}");
    }

    #[test]
    fn season_pick_labels_are_distinct() {
        let labels: HashSet<&str> = SeasonPick::ALL.iter().map(|p| p.label()).collect();
        assert_eq!(labels.len(), SeasonPick::ALL.len());
    }

    #[test]
    fn a_season_opens_its_series_page_with_that_season_shown() {
        let fake = show_fake();
        let Browse::Show(show) = run(load(&fake, &CallInfo::default(), S2, |_| {})).unwrap() else {
            panic!("not a show page");
        };
        assert_eq!(show.title, "Show");
        assert!(show.series.is_some());
        assert_eq!(show.selected, Some(S2));
        assert_eq!(show.seasons.len(), 3);
        assert_eq!(show.episodes.items[0].name, "Return");
    }

    #[test]
    fn a_browse_screen_without_a_title_still_shows_its_listing() {
        let mut fake = Fake::default();
        let id = ItemRef::Synth(7);
        fake.lists.insert(
            (id, None),
            vec![item(ItemRef::Real(3), ItemKind::Movie, "Film")],
        );
        let warned = RefCell::new(Vec::new());
        let browse = run(load(&fake, &CallInfo::default(), id, |w| {
            warned.borrow_mut().push(w)
        }))
        .unwrap();
        assert_eq!(
            browse,
            Browse::Grid {
                title: BROWSE_TITLE_FALLBACK.into(),
                page: page(vec![item(ItemRef::Real(3), ItemKind::Movie, "Film")]),
                more: Some(Listing::of(id, None, "SortName")),
                library: false,
                sets: false,
            }
        );
        assert!(
            warned.borrow()[0].contains("title unavailable"),
            "{:?}",
            warned.borrow()
        );
    }

    #[test]
    fn libraries_list_by_what_they_hold() {
        let library = |kind| {
            let mut i = item(ItemRef::Synth(1), ItemKind::Library, "L");
            i.library_kind = Some(kind);
            detail(i)
        };
        assert_eq!(plan(Some(&library(LibraryKind::TvShows))), Plan::SeriesGrid);
        assert_eq!(plan(Some(&library(LibraryKind::Music))), Plan::MusicLibrary);
        assert_eq!(plan(Some(&library(LibraryKind::Books))), Plan::BooksLibrary);
        assert_eq!(plan(Some(&library(LibraryKind::Movies))), Plan::Grid);
        assert_eq!(plan(Some(&library(LibraryKind::Mixed))), Plan::MixedLibrary);
        assert_eq!(plan(None), Plan::Grid);
        let artist = detail(item(ItemRef::Synth(2), ItemKind::Artist, "A"));
        assert_eq!(plan(Some(&artist)), Plan::Artist);
    }

    fn mixed_library(series: u64, stored: Vec<Item>) -> (Fake, ItemRef) {
        let lib = ItemRef::Synth(50);
        let mut fake = Fake::default();
        let mut l = item(lib, ItemKind::Library, "Mixed");
        l.library_kind = Some(LibraryKind::Mixed);
        fake.details.insert(lib, detail(l));
        fake.lists.insert(
            (lib, Some(ItemKind::Series)),
            (0..series)
                .map(|n| item(ItemRef::Synth(1000 + n), ItemKind::Series, &format!("S{n}")))
                .collect(),
        );
        fake.lists.insert((lib, None), stored);
        (fake, lib)
    }

    #[test]
    fn a_mixed_library_shows_series_in_place_of_their_episodes() {
        let stored = vec![
            item(ItemRef::Real(1), ItemKind::Episode, "Pilot"),
            item(ItemRef::Real(2), ItemKind::Movie, "Film"),
        ];
        let (fake, lib) = mixed_library(1, stored);
        let Browse::Mixed { page, chain, .. } =
            run(load(&fake, &CallInfo::default(), lib, |_| {})).unwrap()
        else {
            panic!("not a mixed library");
        };
        let names: Vec<_> = chain
            .shown(&page.items)
            .iter()
            .map(|i| i.name.clone())
            .collect();
        assert_eq!(names, ["S0", "Film"]);
        assert_eq!(chain.head_total, 1);
        assert_eq!(page.total, 3, "every place the server counts");
    }

    #[test]
    fn a_mixed_library_without_series_shows_what_it_stores() {
        let stored = vec![item(ItemRef::Real(1), ItemKind::Episode, "Pilot")];
        let (fake, lib) = mixed_library(0, stored);
        let Browse::Mixed { page, chain, .. } =
            run(load(&fake, &CallInfo::default(), lib, |_| {})).unwrap()
        else {
            panic!("not a mixed library");
        };
        assert_eq!(chain.shown(&page.items).len(), 1);
    }

    #[test]
    fn a_mixed_library_with_more_series_than_a_page_continues_them_first() {
        let stored = vec![item(ItemRef::Real(2), ItemKind::Movie, "Film")];
        let (fake, lib) = mixed_library(u64::from(BROWSE_PAGE) + 20, stored);
        let Browse::Mixed { page, chain, .. } =
            run(load(&fake, &CallInfo::default(), lib, |_| {})).unwrap()
        else {
            panic!("not a mixed library");
        };
        assert_eq!(page.items.len(), BROWSE_PAGE as usize, "series only so far");
        assert_eq!(page.total, BROWSE_PAGE + 21);
        let (part, start, limit) = chain.step(BROWSE_PAGE, BROWSE_PAGE);
        assert_eq!(chain.listing(part).group, Some(ItemKind::Series));
        assert_eq!((start, limit), (BROWSE_PAGE, 20));
    }

    /// B1424: a Books library loads its books' grid as before and its
    /// courses as series.
    #[test]
    fn a_books_library_loads_its_books_and_its_courses() {
        let lib = ItemRef::Synth(61);
        let mut fake = Fake::default();
        let mut l = item(lib, ItemKind::Library, "Reading");
        l.library_kind = Some(LibraryKind::Books);
        fake.details.insert(lib, detail(l));
        fake.lists.insert(
            (lib, None),
            vec![item(ItemRef::Real(1), ItemKind::Book, "Widget Handbook")],
        );
        fake.lists.insert(
            (lib, Some(ItemKind::Series)),
            vec![item(
                ItemRef::Synth(2),
                ItemKind::Series,
                "Intro to Widgets",
            )],
        );
        let Browse::Books {
            library,
            books,
            courses,
            ..
        } = run(load(&fake, &CallInfo::default(), lib, |_| {})).unwrap()
        else {
            panic!("not a books library");
        };
        assert_eq!(library, lib);
        assert_eq!(books.items[0].name, "Widget Handbook");
        assert_eq!(courses.items[0].name, "Intro to Widgets");
        assert!(fake
            .asked
            .borrow()
            .iter()
            .any(|(parent, group, _)| *parent == lib && *group == Some(ItemKind::Series)));
    }

    /// B1424: courses that cannot be listed leave the books' grid shown.
    #[test]
    fn a_books_library_whose_courses_fail_still_lists_its_books() {
        let lib = ItemRef::Synth(61);
        let mut fake = Fake::default();
        let mut l = item(lib, ItemKind::Library, "Reading");
        l.library_kind = Some(LibraryKind::Books);
        fake.details.insert(lib, detail(l));
        fake.lists.insert(
            (lib, None),
            vec![item(ItemRef::Real(1), ItemKind::Book, "Widget Handbook")],
        );
        fake.lists.insert(
            (lib, Some(ItemKind::Series)),
            vec![item(
                ItemRef::Synth(2),
                ItemKind::Series,
                "Intro to Widgets",
            )],
        );
        fake.refuse_groups = vec![ItemKind::Series];
        let warned = RefCell::new(Vec::new());
        let Browse::Books { books, courses, .. } =
            run(load(&fake, &CallInfo::default(), lib, |line| {
                warned.borrow_mut().push(line)
            }))
            .unwrap()
        else {
            panic!("not a books library");
        };
        assert_eq!(books.items.len(), 1);
        assert_eq!(courses.total, 0);
        assert!(
            warned
                .borrow()
                .iter()
                .any(|l| l.contains("courses unavailable")),
            "{:?}",
            warned.borrow()
        );
    }

    #[test]
    fn a_books_tab_round_trips_through_the_url() {
        assert_eq!(books_query(BooksTab::Books), "");
        assert_eq!(books_query(BooksTab::Courses), "?tab=courses");
        for tab in BooksTab::ALL {
            assert_eq!(books_choice(&books_query(tab)), tab);
        }
        assert_eq!(books_choice("?sort=year&tab=courses"), BooksTab::Courses);
        assert_eq!(books_choice("?tab=nonsense"), BooksTab::Books);
        assert_eq!(books_choice("?sort=year"), BooksTab::Books);
        let tokens: HashSet<&str> = BooksTab::ALL.iter().map(|t| t.token()).collect();
        assert_eq!(tokens.len(), BooksTab::ALL.len());
    }

    /// Books → Courses → Books reopens the book grid on the filters it had:
    /// the URL takes the grid's saved choice before the grid mounts, never
    /// the Courses tab's query, which reads as the default choice.
    #[test]
    fn returning_to_the_books_tab_keeps_its_filters() {
        let chosen = Narrow {
            genre: Some("Gardening".into()),
            unreadable: Unreadable::Show,
            descending: true,
            ..Narrow::default()
        };
        let saved = chosen.to_query();
        assert_eq!(
            books_tab_query(BooksTab::Courses, Some(&saved)),
            "?tab=courses"
        );
        let back = books_tab_query(BooksTab::Books, Some(&saved));
        assert_eq!(Narrow::from_query(&back), chosen);
        assert_eq!(books_choice(&back), BooksTab::Books);
        assert_eq!(books_tab_query(BooksTab::Books, None), "");
        assert_eq!(
            books_tab_query(BooksTab::Books, Some("?tab=courses")),
            "",
            "a saved tab query is no book choice"
        );
    }

    #[test]
    fn the_books_tabs_step_with_the_arrows() {
        let key = |k| Key::Named(k);
        let two = BooksTab::shown(1, 0);
        assert_eq!(
            BooksTab::Books.stepped(&two, &key(NamedKey::ArrowRight)),
            Some(BooksTab::Courses)
        );
        assert_eq!(
            BooksTab::Courses.stepped(&two, &key(NamedKey::ArrowRight)),
            Some(BooksTab::Books)
        );
        assert_eq!(
            BooksTab::Books.stepped(&two, &key(NamedKey::ArrowLeft)),
            Some(BooksTab::Courses)
        );
        assert_eq!(
            BooksTab::Courses.stepped(&two, &key(NamedKey::Home)),
            Some(BooksTab::Books)
        );
        assert_eq!(
            BooksTab::Books.stepped(&two, &key(NamedKey::End)),
            Some(BooksTab::Courses)
        );
        assert_eq!(
            BooksTab::Books.stepped(&two, &Key::Character("a".into())),
            None
        );
        let all = BooksTab::shown(1, 1);
        assert_eq!(
            BooksTab::Courses.stepped(&all, &key(NamedKey::ArrowRight)),
            Some(BooksTab::Audiobooks)
        );
        assert_eq!(
            BooksTab::Books.stepped(&all, &key(NamedKey::End)),
            Some(BooksTab::Audiobooks)
        );
        assert_eq!(
            BooksTab::Audiobooks.stepped(&two, &key(NamedKey::Home)),
            None,
            "a tab not shown steps nowhere"
        );
    }

    /// ADR-0132: the tab row offers only the lists a Books library has.
    #[test]
    fn a_books_library_shows_only_the_tabs_it_has() {
        assert_eq!(BooksTab::shown(0, 0), [BooksTab::Books]);
        assert_eq!(BooksTab::shown(2, 0), [BooksTab::Books, BooksTab::Courses]);
        assert_eq!(
            BooksTab::shown(0, 3),
            [BooksTab::Books, BooksTab::Audiobooks]
        );
        assert_eq!(BooksTab::shown(1, 1), BooksTab::ALL);
        assert_eq!(books_query(BooksTab::Audiobooks), "?tab=audiobooks");
    }

    /// ADR-0132: a tab whose list emptied while it was open gives way to
    /// Books, so no hidden panel stays drawn and the arrows step from Books.
    #[test]
    fn a_tab_no_longer_shown_falls_back_to_books() {
        let left = BooksTab::shown(1, 0);
        assert_eq!(BooksTab::Audiobooks.within(&left), BooksTab::Books);
        assert_eq!(BooksTab::Courses.within(&left), BooksTab::Courses);
        assert_eq!(
            BooksTab::Audiobooks
                .within(&left)
                .stepped(&left, &Key::Named(NamedKey::ArrowRight)),
            Some(BooksTab::Courses)
        );
    }

    /// ADR-0132: a Books library lists its audiobooks as albums beside its
    /// books, and a listing that fails leaves the books shown.
    /// V1403: an audiobook longer than one page resumes on a part begun
    /// past the first page.
    #[test]
    fn an_audiobook_resumes_past_its_first_page() {
        let book = ItemRef::Synth(62);
        let mut fake = Fake::default();
        let mut album = item(book, ItemKind::Album, "Gadget Tales");
        album.audiobook = true;
        fake.details.insert(book, detail(album));
        let parts: Vec<Item> = (1..=u64::from(BROWSE_PAGE) + 5)
            .map(|n| {
                let mut part = item(ItemRef::Real(n), ItemKind::Audio, &format!("Part {n}"));
                part.played = n <= u64::from(BROWSE_PAGE) + 2;
                part.position_ms = if n == u64::from(BROWSE_PAGE) + 3 {
                    5_000
                } else {
                    0
                };
                part
            })
            .collect();
        fake.lists.insert((book, None), parts);
        let Browse::Album { tracks, .. } =
            run(load(&fake, &CallInfo::default(), book, |_| {})).unwrap()
        else {
            panic!("not an album");
        };
        assert_eq!(tracks.items.len(), BROWSE_PAGE as usize + 5);
        assert_eq!(
            super::super::audiobook::resume_track(&tracks.items).map(|t| t.id),
            Some(ItemRef::Real(u64::from(BROWSE_PAGE) + 3))
        );
    }

    #[test]
    fn a_books_library_loads_its_audiobooks() {
        let lib = ItemRef::Synth(61);
        let mut fake = Fake::default();
        let mut l = item(lib, ItemKind::Library, "Reading");
        l.library_kind = Some(LibraryKind::Books);
        fake.details.insert(lib, detail(l));
        fake.lists.insert(
            (lib, None),
            vec![item(ItemRef::Real(1), ItemKind::Book, "Widget Handbook")],
        );
        fake.lists.insert(
            (lib, Some(ItemKind::Album)),
            vec![item(ItemRef::Synth(3), ItemKind::Album, "Gadget Tales")],
        );
        let Browse::Books {
            books, audiobooks, ..
        } = run(load(&fake, &CallInfo::default(), lib, |_| {})).unwrap()
        else {
            panic!("not a books library");
        };
        assert_eq!(books.items[0].name, "Widget Handbook");
        assert_eq!(audiobooks.items[0].name, "Gadget Tales");

        fake.refuse_groups = vec![ItemKind::Album];
        let warned = RefCell::new(Vec::new());
        let Browse::Books {
            books, audiobooks, ..
        } = run(load(&fake, &CallInfo::default(), lib, |line| {
            warned.borrow_mut().push(line)
        }))
        .unwrap()
        else {
            panic!("not a books library");
        };
        assert_eq!(books.items.len(), 1);
        assert_eq!(audiobooks.total, 0);
        assert!(warned
            .borrow()
            .iter()
            .any(|l| l.contains("audiobooks unavailable")));
    }

    /// B1424: the tab row shows only once the library has a course; without
    /// one the books' grid is the page, as before.
    #[test]
    fn a_books_library_shows_its_tabs_only_with_courses() {
        let view = |courses: Vec<Item>| {
            render(move || {
                let api = use_signal(|| None::<pharos_client::api::NativeApi>);
                let machine = use_signal(super::super::machine::Machine::new);
                let marks = use_signal(|| 0);
                use_context_provider(|| Ctx {
                    api,
                    offline: Signal::new(None),
                    machine,
                    marks,
                });
                rsx! {
                    BooksLibraryView {
                        title: "Reading".to_owned(),
                        library: ItemRef::Real(1),
                        books: page(vec![item(ItemRef::Real(2), ItemKind::Book, "Widget Handbook")]),
                        courses: page(courses.clone()),
                        audiobooks: page(Vec::new()),
                    }
                }
            })
        };
        let plain = view(Vec::new());
        assert!(!plain.contains("role=\"tablist\""), "{plain}");
        let tabbed = view(vec![item(
            ItemRef::Synth(3),
            ItemKind::Series,
            "Intro to Widgets",
        )]);
        let bar = tabbed
            .split("class=\"pharos-books-bar\"")
            .nth(1)
            .unwrap_or_else(|| panic!("no tab row: {tabbed}"));
        assert!(bar.contains("role=\"tablist\""), "{tabbed}");
        assert!(tabbed.contains("data-key-tabs=\"books\""), "{tabbed}");
        assert!(
            tabbed.contains("id=\"pharos-books-tab-courses\""),
            "{tabbed}"
        );
        assert_eq!(tabbed.matches("role=\"tab\"").count(), 2, "{tabbed}");
    }

    #[test]
    fn a_music_library_names_itself_for_its_tabs_to_page() {
        let lib = ItemRef::Synth(60);
        let mut fake = Fake::default();
        let mut l = item(lib, ItemKind::Library, "Music");
        l.library_kind = Some(LibraryKind::Music);
        fake.details.insert(lib, detail(l));
        fake.lists.insert(
            (lib, Some(ItemKind::Artist)),
            (0..150)
                .map(|n| item(ItemRef::Synth(2000 + n), ItemKind::Artist, "A"))
                .collect(),
        );
        let Browse::Music {
            library, artists, ..
        } = run(load(&fake, &CallInfo::default(), lib, |_| {})).unwrap()
        else {
            panic!("not a music library");
        };
        assert_eq!(library, lib);
        assert_eq!((artists.items.len(), artists.total), (100, 150));
    }

    #[test]
    fn a_season_longer_than_a_page_offers_the_rest() {
        let episodes: Vec<Item> = (0..100)
            .map(|n| item(ItemRef::Real(n), ItemKind::Episode, "E"))
            .collect();
        let mut long = page(episodes);
        long.total = 150;
        let source = Some(Listing::of(S1, None, INDEX_ORDER));
        let (paged, plain) = (long.clone(), long);
        let html = render(move || {
            rsx! { EpisodeList { page: paged.clone(), source: source.clone() } }
        });
        assert!(html.contains("Showing 100 of 150."), "{html}");
        assert!(html.contains(">Show more<"), "{html}");
        let html = render(move || rsx! { EpisodeList { page: plain.clone() } });
        assert!(html.contains("Showing 100 of 150."), "{html}");
        assert!(!html.contains("Show more"), "{html}");
    }

    #[test]
    fn an_album_lists_its_tracks_by_disc_with_lengths() {
        let track = |id, disc, n, name: &str, ms| {
            let mut t = item(ItemRef::Real(id), ItemKind::Audio, name);
            t.season = Some(disc);
            t.episode = Some(n);
            t.runtime_ms = ms;
            t
        };
        let tracks = vec![
            track(1, 1, 1, "Opener", 187_000),
            track(2, 1, 2, "Second", 61_000),
            track(3, 2, 1, "Disc two", 5_000),
        ];
        assert_eq!(
            discs(&tracks)
                .iter()
                .map(|(d, t)| (*d, t.len()))
                .collect::<Vec<_>>(),
            [(1, 2), (2, 1)]
        );
        let album = detail(item(ItemRef::Synth(5), ItemKind::Album, "Record"));
        let html = render(move || {
            rsx! { AlbumView { detail: album.clone(), tracks: page(tracks.clone()) } }
        });
        assert!(html.contains("Disc 2"), "{html}");
        assert!(html.contains("3:07"), "{html}");
        assert!(html.contains("3 tracks"), "{html}");
        assert!(html.contains("/ui/watch/1"), "{html}");
    }

    /// V1403: an audiobook begun opens on Resume, on the part last begun;
    /// its parts are counted as parts. A music album keeps Play on track 1.
    #[test]
    fn a_begun_audiobook_resumes_on_the_part_last_begun() {
        let part = |id, position_ms, played| {
            let mut t = item(ItemRef::Real(id), ItemKind::Audio, "Part");
            t.episode = u32::try_from(id).ok();
            t.position_ms = position_ms;
            t.played = played;
            t
        };
        let tracks = vec![part(1, 0, true), part(2, 120_000, false), part(3, 0, false)];
        let mut book = item(ItemRef::Synth(5), ItemKind::Album, "Gadget Tales");
        book.audiobook = true;
        let album = detail(book);
        let shown = tracks.clone();
        let html = render(move || {
            rsx! { AlbumView { detail: album.clone(), tracks: page(shown.clone()) } }
        });
        assert!(html.contains("Resume"), "{html}");
        assert!(html.contains("3 parts"), "{html}");
        assert!(
            html.contains(r#"data-key-action="play" href="/ui/watch/2""#),
            "{html}"
        );

        let album = detail(item(ItemRef::Synth(6), ItemKind::Album, "Record"));
        let html = render(move || {
            rsx! { AlbumView { detail: album.clone(), tracks: page(tracks.clone()) } }
        });
        assert!(!html.contains("Resume"), "{html}");
        assert!(
            html.contains(r#"data-key-action="play" href="/ui/watch/1""#),
            "{html}"
        );
    }

    /// B1085: an album or an artist can be made a favourite from its page,
    /// and shows when it is one; neither offers a watched mark.
    #[test]
    fn albums_and_artists_offer_a_favourite_mark() {
        let mut record = item(ItemRef::Synth(5), ItemKind::Album, "Record");
        record.favorite = true;
        let album = detail(record);
        let tracks = vec![item(ItemRef::Real(1), ItemKind::Audio, "Opener")];
        let html = render(move || {
            rsx! { AlbumView { detail: album.clone(), tracks: page(tracks.clone()) } }
        });
        assert!(
            html.contains(r#"data-key-action="favorite""#)
                && html.contains(r#"aria-pressed="true""#)
                && html.contains("pharos-favorite on"),
            "a favourite album says so: {html}"
        );
        assert!(!html.contains(r#"data-key-action="watched""#), "{html}");

        let artist = detail(item(ItemRef::Synth(6), ItemKind::Artist, "Band"));
        let albums = vec![item(ItemRef::Synth(5), ItemKind::Album, "Record")];
        let html = render(move || {
            rsx! { ArtistView { detail: artist.clone(), albums: page(albums.clone()) } }
        });
        assert!(
            html.contains(r#"data-key-action="favorite""#)
                && html.contains(r#"aria-pressed="false""#),
            "an artist can be made a favourite: {html}"
        );
    }

    /// A season route's tab names the season and the show; the series route
    /// names the show alone, whichever season it shows by default.
    #[test]
    fn a_season_page_is_named_with_its_season() {
        let show = Browse::Show(Show {
            title: "Show".into(),
            series: None,
            seasons: vec![
                item(S1, ItemKind::Season, "Season 1"),
                item(S2, ItemKind::Season, "Season 2"),
            ],
            selected: Some(S2),
            episodes: page(Vec::new()),
            season_played: None,
            pick: SeasonPick::Asked,
            next_up: None,
        });
        assert_eq!(show.name(S2), "Season 2 · Show");
        assert_eq!(show.name(SERIES), "Show");
    }

    /// B1324: a season tab keeps the show page mounted (its scroll and
    /// focus); another parent's page mounts afresh.
    #[test]
    fn a_show_is_mounted_per_series_and_other_pages_per_parent() {
        let show = |selected| {
            Browse::Show(Show {
                title: "Show".into(),
                series: Some(detail(item(SERIES, ItemKind::Series, "Show"))),
                seasons: vec![
                    item(S1, ItemKind::Season, "Season 1"),
                    item(S2, ItemKind::Season, "Season 2"),
                ],
                selected: Some(selected),
                episodes: page(Vec::new()),
                season_played: None,
                pick: SeasonPick::Asked,
                next_up: None,
            })
        };
        assert_eq!(show(S1).mount_key(S1), show(S2).mount_key(S2));
        assert_eq!(show(S1).mount_key(S1), show(S1).mount_key(SERIES));
        let grid = |_: ItemRef| Browse::Grid {
            title: "Films".into(),
            page: page(Vec::new()),
            more: None,
            library: true,
            sets: false,
        };
        assert_ne!(grid(S1).mount_key(S1), grid(S2).mount_key(S2));
        assert_ne!(show(S1).mount_key(S1), grid(SERIES).mount_key(SERIES));
    }

    #[test]
    fn a_show_page_marks_its_season_and_shows_episode_progress() {
        let mut ep = item(ItemRef::Real(1), ItemKind::Episode, "Pilot");
        ep.episode = Some(1);
        ep.runtime_ms = 60_000;
        ep.position_ms = 30_000;
        let show = Show {
            title: "Show".into(),
            series: None,
            seasons: vec![
                item(S1, ItemKind::Season, "Season 1"),
                item(S2, ItemKind::Season, "Season 2"),
            ],
            selected: Some(S2),
            episodes: page(vec![ep]),
            season_played: None,
            pick: SeasonPick::Asked,
            next_up: None,
        };
        let html = render(move || rsx! { ShowView { show: show.clone() } });
        assert!(
            html.contains("pharos-tab pharos-tab-active\" href=\"/ui/browse/s13\"")
                || html.contains("href=\"/ui/browse/s13\" class=\"pharos-tab pharos-tab-active\""),
            "{html}"
        );
        assert!(html.contains("1. Pilot"), "{html}");
        assert!(html.contains("width: 50%"), "{html}");
        assert!(html.contains("Resume"), "{html}");
    }

    #[test]
    fn a_show_page_marks_each_episode_its_season_and_the_show_watched() {
        let mut pilot = item(ItemRef::Real(1), ItemKind::Episode, "Pilot");
        pilot.episode = Some(1);
        let mut second = item(ItemRef::Real(2), ItemKind::Episode, "Second");
        second.episode = Some(2);
        second.played = true;
        let mut series = item(ItemRef::Synth(9), ItemKind::Series, "Show");
        series.played = false;
        let show = |episodes: Vec<Item>| Show {
            title: "Show".into(),
            series: Some(detail(series.clone())),
            seasons: vec![item(S1, ItemKind::Season, "Season 1")],
            selected: Some(S1),
            episodes: page(episodes),
            season_played: None,
            pick: SeasonPick::Asked,
            next_up: None,
        };

        let part = show(vec![pilot.clone(), second.clone()]);
        let html = render(move || rsx! { ShowView { show: part.clone() } });
        assert!(html.contains("Mark 1. Pilot watched"), "{html}");
        assert!(
            html.contains("pharos-episode-mark is-watched")
                && html.contains("Mark 2. Second unwatched"),
            "{html}"
        );
        assert!(
            html.contains(">Season 1<") && html.contains(">Mark season watched<"),
            "{html}"
        );
        assert!(html.contains(">Mark show watched<"), "{html}");
        assert!(
            html.contains(r#"data-key-action="favorite""#)
                && html.contains(r#"aria-pressed="false""#),
            "the show can be made a favourite (B1082): {html}"
        );

        pilot.played = true;
        let all = show(vec![pilot, second]);
        let html = render(move || rsx! { ShowView { show: all.clone() } });
        assert!(html.contains(">Mark season unwatched<"), "{html}");
    }

    #[test]
    fn a_season_longer_than_its_page_offers_to_mark_it_watched() {
        let mut ep = item(ItemRef::Real(1), ItemKind::Episode, "Pilot");
        ep.played = true;
        let mut partial = page(vec![ep]);
        assert!(all_played(&partial, None));
        partial.total = 30;
        assert!(!all_played(&partial, None));
        assert!(!all_played(&page(vec![]), None));
        // A fully watched season longer than its page can still be
        // marked unwatched, from the server's season aggregate.
        assert!(all_played(&partial, Some(true)));
        assert!(!all_played(&partial, Some(false)));
        // A whole page answers for itself, whatever the aggregate says.
        partial.total = 1;
        assert!(all_played(&partial, Some(false)));
    }

    #[test]
    fn only_a_shift_click_with_nothing_playing_starts_the_queue() {
        let song = Some(ItemRef::Real(3));
        let idle = Some(None);
        let busy = Some(Some(ItemRef::Real(1)));
        assert_eq!(
            idle_start(true, false, false, idle, song),
            IdleStart::Start(ItemRef::Real(3))
        );
        assert_eq!(
            idle_start(false, false, false, idle, song),
            IdleStart::NotAsked
        );
        assert_eq!(idle_start(true, true, false, idle, song), IdleStart::Video);
        assert_eq!(idle_start(true, false, true, idle, song), IdleStart::Group);
        assert_eq!(
            idle_start(true, false, false, None, song),
            IdleStart::NoPlayer
        );
        assert_eq!(
            idle_start(true, false, false, busy, song),
            IdleStart::Playing
        );
        assert_eq!(idle_start(true, false, false, idle, None), IdleStart::Empty);
    }

    #[test]
    fn idle_start_verdicts_are_distinct() {
        let labels: HashSet<&str> = [
            IdleStart::Start(ItemRef::Real(1)),
            IdleStart::NotAsked,
            IdleStart::Video,
            IdleStart::Group,
            IdleStart::Playing,
            IdleStart::NoPlayer,
            IdleStart::Empty,
        ]
        .iter()
        .map(|v| v.label())
        .collect();
        assert_eq!(labels.len(), 7);
    }

    #[test]
    fn music_queue_buttons_say_shift_starts_playing_and_video_ones_do_not() {
        let song = render(|| {
            use_context_provider(|| QueueCtx(Signal::new(Default::default())));
            rsx! { QueueButtons { name: "A song".to_owned(), tracks: vec![], album: None, kind: QueueTarget::Song } }
        });
        assert!(song.contains("Shift-click to start playing"), "{song}");
        let video = render(|| {
            use_context_provider(|| {
                VideoQueueCtx(Signal::new(Default::default()), Signal::new(false))
            });
            rsx! { QueueButtons { name: "A film".to_owned(), tracks: vec![], album: None, kind: QueueTarget::VideoPage } }
        });
        assert!(video.contains("pharos-queue-buttons"), "{video}");
        assert!(!video.contains("Shift-click"), "{video}");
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
                    super::super::views::MarkFavorite(EventHandler::new(
                        |_: (ItemRef, bool, String)| {},
                    ))
                });
                body()
            },
            body,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    /// B1200 (V1160): an "In progress" grid gives each tile its watched
    /// mark, a show's naming the show; any other grid gives none.
    /// Disarm check: with `mark` left false, no button renders.
    #[test]
    fn an_in_progress_grid_offers_each_tile_its_watched_mark() {
        let mut film = item(ItemRef::Real(1), ItemKind::Movie, "Film A");
        film.position_ms = 60_000;
        film.runtime_ms = 600_000;
        let show = item(ItemRef::Synth(2), ItemKind::Series, "Show B");
        let tiles = page(vec![film, show]);
        let marked = tiles.clone();
        let html = render(
            move || rsx! { PosterList { page: marked.clone(), square: None, sentinel: None, mark: true } },
        );
        assert!(html.contains(">Mark watched<"), "{html}");
        assert!(html.contains(">Mark show watched<"), "{html}");
        let html = render(
            move || rsx! { PosterList { page: tiles.clone(), square: None, sentinel: None } },
        );
        assert!(!html.contains("Mark "), "{html}");
        let empty = render(
            || rsx! { PosterList { page: page(vec![]), square: None, sentinel: None, mark: true } },
        );
        assert!(empty.contains("Nothing in progress here."), "{empty}");
    }

    /// B801 (V751): an album with no cover heads its page with the music
    /// tile; a series with no poster keeps an empty frame.
    #[test]
    fn an_album_without_a_cover_heads_its_page_with_the_music_tile() {
        let album = detail(item(ItemRef::Synth(7), ItemKind::Album, "Mezzanine"));
        let html = render(move || {
            rsx! { Hero { title: "Mezzanine", detail: Some(album.clone()), facts: vec![], square: true } }
        });
        assert!(html.contains("pharos-art-song"), "{html}");

        let series = detail(item(ItemRef::Synth(8), ItemKind::Series, "Frieren"));
        let html = render(move || {
            rsx! { Hero { title: "Frieren", detail: Some(series.clone()), facts: vec![], square: false } }
        });
        assert!(!html.contains("pharos-art-song"), "{html}");
    }

    fn seen_by(id: &str, name: &str, items: Vec<seen::ItemSeen>) -> MemberSeen {
        MemberSeen {
            member: pharos_client::group::GroupMember {
                id: id.into(),
                name: name.into(),
                buffering: false,
                own_tracks: false,
            },
            items,
        }
    }

    fn show_of_two_episodes() -> Show {
        const S1: ItemRef = ItemRef::Synth(12);
        let mut one = item(ItemRef::Real(1), ItemKind::Episode, "Pilot");
        one.episode = Some(1);
        let mut two = item(ItemRef::Real(2), ItemKind::Episode, "Return");
        two.episode = Some(2);
        Show {
            title: "Show".into(),
            series: Some(detail(item(ItemRef::Synth(11), ItemKind::Series, "Show"))),
            seasons: vec![item(S1, ItemKind::Season, "Season 1")],
            selected: Some(S1),
            episodes: page(vec![one, two]),
            season_played: None,
            pick: SeasonPick::Asked,
            next_up: None,
        }
    }

    #[test]
    fn the_show_page_asks_about_the_series_the_season_and_its_episodes() {
        assert_eq!(
            seen_ids(&show_of_two_episodes()),
            vec![
                ItemRef::Synth(11),
                ItemRef::Synth(12),
                ItemRef::Real(1),
                ItemRef::Real(2)
            ]
        );
    }

    #[test]
    fn a_show_in_a_group_shows_counts_and_who_has_seen_each_episode() {
        let count = |id, seen, of| seen::ItemSeen {
            id,
            played: seen == of,
            position_pct: 0,
            played_count: seen,
            total_count: of,
        };
        let answer = vec![
            seen_by(
                "a",
                "Ada",
                vec![
                    count(ItemRef::Synth(11), 6, 10),
                    count(ItemRef::Synth(12), 1, 2),
                    seen::ItemSeen {
                        id: ItemRef::Real(1),
                        played: true,
                        position_pct: 0,
                        played_count: 0,
                        total_count: 0,
                    },
                ],
            ),
            seen_by("b", "Bo", vec![]),
        ];
        let show = show_of_two_episodes();
        let html = render(move || rsx! { ShowView { show: show.clone(), seen: answer.clone() } });
        assert!(html.contains("In this group"), "{html}");
        assert!(html.contains("6/10 episodes"), "{html}");
        assert!(html.contains("This season"), "{html}");
        assert!(html.contains("1/2 episodes"), "{html}");
        // The pilot row has a dot each; Ada's is seen, Bo's is not.
        assert!(html.contains("pharos-seen-dot is-seen"), "{html}");
        assert!(html.contains("pharos-seen-dot is-unseen"), "{html}");
    }

    #[test]
    fn a_show_outside_a_group_has_no_marks() {
        let show = show_of_two_episodes();
        let html = render(move || rsx! { ShowView { show: show.clone() } });
        assert!(!html.contains("In this group"), "{html}");
        assert!(!html.contains("pharos-seen-dot"), "{html}");
    }

    fn stamp(route: &str, action: &str) -> CallInfo {
        CallInfo {
            ui_route: route.into(),
            ui_action: action.into(),
            ..CallInfo::default()
        }
    }

    const BULK: ItemRef = ItemRef::Synth(20);

    fn bulk_source() -> Listing {
        Listing::of(BULK, None, "SortName")
    }

    #[test]
    fn a_further_page_is_asked_for_under_the_more_action() {
        let fake = Fake::default();
        let events = RefCell::new(Vec::new());
        run(fetch_more(
            &fake,
            stamp,
            &bulk_source(),
            100,
            BROWSE_PAGE,
            |_| {},
            |e| events.borrow_mut().push(e),
        ))
        .unwrap();
        assert_eq!(
            *fake.stamped.borrow(),
            [("browse".into(), "more".into(), 100, BROWSE_PAGE)]
        );
        assert!(events.borrow().is_empty(), "a success reports no failure");
    }

    #[test]
    fn a_failed_page_warns_and_reports_an_rpc_failed_event() {
        let fake = Fake {
            refuse_lists: true,
            ..Fake::default()
        };
        let warned = RefCell::new(Vec::new());
        let events = RefCell::new(Vec::new());
        let result = run(fetch_more(
            &fake,
            stamp,
            &bulk_source(),
            200,
            BROWSE_PAGE,
            |l| warned.borrow_mut().push(l),
            |e| events.borrow_mut().push(e),
        ));
        assert!(result.is_err());
        let warned = warned.borrow();
        assert_eq!(warned.len(), 1);
        assert!(warned[0].contains("start=200"), "{}", warned[0]);
        assert!(warned[0].contains("notFound"), "{}", warned[0]);
        let events = events.borrow();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, ClientEventKind::RpcFailed);
        assert_eq!(events[0].route, "browse");
        assert!(events[0]
            .fields
            .contains(&("outcome", "notFound".to_owned())));
        assert!(events[0].fields.contains(&("method", "list".to_owned())));
    }

    #[test]
    fn the_filter_bar_orders_and_narrows_the_listing() {
        let base = Listing::of(ItemRef::Real(4), Some(ItemKind::Series), "SortName");
        assert_eq!(Narrow::default().apply(&base), base, "opens as listed");
        let newest = Narrow::default().ordered(Order::Added);
        let listing = newest.apply(&base);
        assert_eq!(listing.sort_by, "DateCreated,SortName");
        assert!(listing.descending, "a date order starts newest first");
        assert_eq!(listing.group, Some(ItemKind::Series));
        let released = Narrow {
            genre: Some("Drama".into()),
            watched: Some(Watched::Unwatched),
            ..Narrow::default().ordered(Order::Released)
        };
        let listing = released.apply(&base);
        assert_eq!(listing.sort_by, "PremiereDate,ProductionYear,SortName");
        assert_eq!(listing.genre.as_deref(), Some("Drama"));
        assert_eq!(listing.watched, Some(Watched::Unwatched));
        let three_d = Narrow {
            stereo: Some(true),
            ..Narrow::default()
        };
        assert_eq!(three_d.apply(&base).stereo, Some(true));
        let by_name = released.ordered(Order::Name);
        assert!(by_name.rail() == Rail::Letters && !by_name.descending);
        assert_eq!(by_name.apply(&base).sort_by, "SortName");
        assert_eq!(
            by_name.genre.as_deref(),
            Some("Drama"),
            "a new order keeps the filters"
        );
        assert_eq!(newest.rail(), Rail::Years);
    }

    /// B1420: books that cannot be opened are hidden by default, the default
    /// keeps the bare URL, and only a listing that already hides them (a Books
    /// library's) takes the choice.
    #[test]
    fn unopenable_books_are_hidden_unless_the_choice_and_the_library_say_otherwise() {
        assert_eq!(Narrow::default().unreadable, Unreadable::Hide);
        assert_eq!(
            Narrow::from_query("?unreadable=bogus").unreadable,
            Unreadable::Hide
        );
        assert_eq!(
            Narrow::from_query("?unreadable=show").to_query(),
            "?unreadable=show"
        );
        let books = Listing {
            unreadable: Unreadable::Hide,
            ..Listing::of(ItemRef::Real(1), None, "SortName")
        };
        let films = Listing::of(ItemRef::Real(2), None, "SortName");
        let show = Narrow {
            unreadable: Unreadable::Only,
            ..Narrow::default()
        };
        assert_eq!(Narrow::default().apply(&books).unreadable, Unreadable::Hide);
        assert_eq!(show.apply(&books).unreadable, Unreadable::Only);
        assert_eq!(
            show.apply(&films).unreadable,
            Unreadable::Show,
            "a library without the facet never filters"
        );
        assert!(active_filters(&Narrow::default(), false).is_empty());
        let on = active_filters(&show, false);
        assert_eq!(on, [(Facet::Unreadable, "Can't open: Only".to_owned())]);
        assert_eq!(Facet::Unreadable.cleared(&show), Narrow::default());
    }

    #[test]
    fn a_library_choice_round_trips_through_its_query() {
        assert_eq!(
            Narrow::default().to_query(),
            "",
            "the default is the bare URL"
        );
        assert_eq!(Narrow::from_query(""), Narrow::default());
        for narrow in [
            Narrow::default().ordered(Order::Added),
            Narrow {
                descending: true,
                ..Narrow::default()
            },
            Narrow {
                descending: false,
                genre: Some("Sci-Fi & Fantasy".into()),
                watched: Some(Watched::Unwatched),
                ..Narrow::default().ordered(Order::Released)
            },
            Narrow {
                genre: Some("Comédie+ 100%".into()),
                watched: Some(Watched::Watched),
                ..Narrow::default()
            },
            Narrow {
                watched: Some(Watched::InProgress),
                ..Narrow::default()
            },
            Narrow {
                stereo: Some(false),
                ..Narrow::default()
            },
            Narrow {
                unreadable: Unreadable::Show,
                ..Narrow::default()
            },
            Narrow {
                unreadable: Unreadable::Only,
                watched: Some(Watched::Unwatched),
                ..Narrow::default()
            },
        ] {
            let query = narrow.to_query();
            assert!(
                !query.contains(' ') && query.matches('&').count() < 4,
                "{query}"
            );
            assert_eq!(Narrow::from_query(&query), narrow, "{query}");
        }
        assert_eq!(
            Narrow::default().ordered(Order::Added).to_query(),
            "?sort=added",
            "a date order's own direction is left out"
        );
    }

    #[test]
    fn a_library_query_reads_what_it_can_and_ignores_the_rest() {
        let narrow =
            Narrow::from_query("?sort=bogus&dir=up&genre=Sci-Fi+%26+Fantasy&watched=x&y=1");
        assert_eq!(
            narrow,
            Narrow {
                genre: Some("Sci-Fi & Fantasy".into()),
                ..Narrow::default()
            }
        );
        assert_eq!(
            Narrow::from_query("genre=100%2"),
            Narrow {
                genre: Some("100%2".into()),
                ..Narrow::default()
            },
            "a broken escape is kept as written"
        );
        assert_eq!(
            Narrow::from_query("genre=a%+1b").genre.as_deref(),
            Some("a% 1b"),
            "a sign is not a hex digit"
        );
    }

    #[test]
    fn order_tokens_round_trip() {
        for order in Order::ALL {
            assert_eq!(Order::from_token(order.token()), Some(order));
        }
        assert_eq!(Order::from_token("bogus"), None);
    }

    /// B810: collections and playlists open as the generic grid of their
    /// members, without the library filter bar.
    #[test]
    fn collections_and_playlists_load_as_a_plain_grid() {
        let mut fake = Fake::default();
        for (n, kind) in [(10, ItemKind::Collection), (11, ItemKind::Playlist)] {
            let id = ItemRef::Real(n);
            fake.details.insert(id, detail(item(id, kind, "Set")));
            assert_eq!(plan(fake.details.get(&id)), Plan::Grid, "{kind:?}");
            let opened = run(load(&fake, &CallInfo::default(), id, |_| {})).unwrap();
            assert!(
                matches!(opened, Browse::Grid { library: false, .. }),
                "{kind:?}"
            );
        }
    }

    /// B1086: a Movies library opens with its films grouped into box sets
    /// unless the device turned that off, and offers the choice; a Books
    /// library or a collection neither groups nor offers it.
    /// Disarm check: with `load` leaving `collapse` unset, the Movies
    /// listing asks for each film.
    #[test]
    fn a_movies_library_groups_its_box_sets_and_offers_the_choice() {
        let mut fake = Fake::default();
        for (n, kind) in [(9, LibraryKind::Movies), (8, LibraryKind::Books)] {
            let id = ItemRef::Real(n);
            let mut library = item(id, ItemKind::Library, "Lib");
            library.library_kind = Some(kind);
            fake.details.insert(id, detail(library));
        }
        let set = ItemRef::Real(10);
        fake.details
            .insert(set, detail(item(set, ItemKind::Collection, "Boxset")));
        let opened = |id| run(load(&fake, &CallInfo::default(), id, |_| {})).unwrap();
        let sets = |b: &Browse| matches!(b, Browse::Grid { sets: true, .. });
        assert!(sets(&opened(ItemRef::Real(9))));
        assert!(!sets(&opened(ItemRef::Real(8))));
        assert!(!sets(&opened(set)));
        // The Books library asks for its books, its courses and its
        // audiobooks.
        assert_eq!(*fake.collapsed.borrow(), [true, false, false, false, false]);
        assert!(collections_on(None));
        assert!(collections_on(Some("on")));
        assert!(!collections_on(Some("off")));
    }

    /// B1420: a Books library opens listing without the books no client can
    /// open; a Movies library's listing is not made to hide anything.
    #[test]
    fn a_books_library_opens_hiding_unopenable_books() {
        let mut fake = Fake::default();
        for (n, kind) in [(9, LibraryKind::Movies), (8, LibraryKind::Books)] {
            let id = ItemRef::Real(n);
            let mut library = item(id, ItemKind::Library, "Lib");
            library.library_kind = Some(kind);
            fake.details.insert(id, detail(library));
        }
        match run(load(&fake, &CallInfo::default(), ItemRef::Real(9), |_| {})).unwrap() {
            Browse::Grid {
                more: Some(more), ..
            } => assert_eq!(more.unreadable, Unreadable::Show),
            other => panic!("not a grid: {other:?}"),
        }
        fake.unreadable.borrow_mut().clear();
        let books = run(load(&fake, &CallInfo::default(), ItemRef::Real(8), |_| {})).unwrap();
        assert!(matches!(books, Browse::Books { .. }), "{books:?}");
        // The book grid's first page hides them; the course listing is not
        // a book listing and is left alone.
        assert_eq!(
            fake.unreadable.borrow().first(),
            Some(&Unreadable::Hide),
            "{:?}",
            fake.unreadable.borrow()
        );
        assert_eq!(books_listing(ItemRef::Real(8)).unreadable, Unreadable::Hide);
    }

    #[test]
    fn only_a_library_grid_gets_the_filter_bar() {
        let mut fake = Fake::default();
        let lib = ItemRef::Real(9);
        let mut library = item(lib, ItemKind::Library, "Films");
        library.library_kind = Some(LibraryKind::Movies);
        fake.details.insert(lib, detail(library));
        let collection = ItemRef::Real(10);
        fake.details.insert(
            collection,
            detail(item(collection, ItemKind::Collection, "Boxset")),
        );
        let opened = |id| run(load(&fake, &CallInfo::default(), id, |_| {})).unwrap();
        assert!(matches!(opened(lib), Browse::Grid { library: true, .. }));
        assert!(matches!(
            opened(collection),
            Browse::Grid { library: false, .. }
        ));
    }

    fn episode_in(id: ItemRef, season: ItemRef) -> Item {
        let mut e = item(id, ItemKind::Episode, "Episode");
        e.parent = Some(season);
        e
    }

    /// Season 1 of two episodes, season 2 of one, and a special.
    fn run_fake() -> Fake {
        let mut fake = show_fake();
        let mut s1 = item(S1, ItemKind::Season, "Season 1");
        s1.parent = Some(SERIES);
        fake.details.insert(S1, detail(s1));
        let mut specials = item(SPECIALS, ItemKind::Season, "Specials");
        specials.parent = Some(SERIES);
        fake.details.insert(SPECIALS, detail(specials));
        fake.lists.insert(
            (S1, None),
            vec![
                episode_in(ItemRef::Real(1), S1),
                episode_in(ItemRef::Real(4), S1),
            ],
        );
        fake.lists
            .insert((S2, None), vec![episode_in(ItemRef::Real(2), S2)]);
        fake.lists.insert(
            (SPECIALS, None),
            vec![episode_in(ItemRef::Real(9), SPECIALS)],
        );
        fake
    }

    fn near(fake: &Fake, id: ItemRef, season: ItemRef) -> Neighbours {
        run(neighbours(
            fake,
            &CallInfo::default(),
            &episode_in(id, season),
        ))
        .unwrap()
    }

    #[test]
    fn an_episode_inside_its_season_neighbours_its_season() {
        let fake = run_fake();
        assert_eq!(
            near(&fake, ItemRef::Real(1), S1),
            Neighbours {
                previous: None,
                next: Some(ItemRef::Real(4))
            }
        );
    }

    #[test]
    fn the_end_of_a_season_runs_on_into_the_next_skipping_specials() {
        let fake = run_fake();
        assert_eq!(
            near(&fake, ItemRef::Real(4), S1),
            Neighbours {
                previous: Some(ItemRef::Real(1)),
                next: Some(ItemRef::Real(2))
            }
        );
        assert_eq!(
            near(&fake, ItemRef::Real(2), S2),
            Neighbours {
                previous: Some(ItemRef::Real(4)),
                next: None
            }
        );
    }

    #[test]
    fn a_season_longer_than_a_page_is_read_to_its_end() {
        let mut fake = run_fake();
        let long: Vec<Item> = (100..100 + u64::from(BROWSE_PAGE) + 50)
            .map(|n| episode_in(ItemRef::Real(n), S1))
            .collect();
        let last = long.last().map(|e| e.id);
        fake.lists.insert((S1, None), long);
        let beyond = ItemRef::Real(100 + u64::from(BROWSE_PAGE) + 10);
        assert_eq!(
            near(&fake, beyond, S1),
            Neighbours {
                previous: Some(ItemRef::Real(100 + u64::from(BROWSE_PAGE) + 9)),
                next: Some(ItemRef::Real(100 + u64::from(BROWSE_PAGE) + 11)),
            }
        );
        assert_eq!(near(&fake, ItemRef::Real(2), S2).previous, last);
    }

    #[test]
    fn a_special_stays_among_the_specials() {
        let fake = run_fake();
        assert_eq!(
            near(&fake, ItemRef::Real(9), SPECIALS),
            Neighbours::default()
        );
    }

    #[test]
    fn a_track_neighbours_its_album_and_stops_at_its_ends() {
        let mut fake = Fake::default();
        let artist = ItemRef::Synth(30);
        let album = ItemRef::Synth(31);
        let mut a = item(album, ItemKind::Album, "Album");
        a.parent = Some(artist);
        fake.details.insert(album, detail(a));
        let track = |n| {
            let mut t = item(ItemRef::Real(n), ItemKind::Audio, "Track");
            t.parent = Some(album);
            t
        };
        fake.lists.insert((album, None), vec![track(40), track(41)]);
        let near = |n| run(neighbours(&fake, &CallInfo::default(), &track(n))).unwrap();
        assert_eq!(
            near(40),
            Neighbours {
                previous: None,
                next: Some(ItemRef::Real(41)),
            }
        );
        assert_eq!(
            near(41),
            Neighbours {
                previous: Some(ItemRef::Real(40)),
                next: None,
            }
        );
    }

    #[test]
    fn a_track_brings_the_rest_of_its_album_for_the_queue() {
        let mut fake = Fake::default();
        let album = ItemRef::Synth(31);
        fake.details
            .insert(album, detail(item(album, ItemKind::Album, "Album")));
        let track = |n| {
            let mut t = item(ItemRef::Real(n), ItemKind::Audio, "Track");
            t.parent = Some(album);
            t
        };
        fake.lists
            .insert((album, None), vec![track(40), track(41), track(42)]);
        let rest = |n| {
            run(neighbours_and_rest(&fake, &CallInfo::default(), &track(n)))
                .unwrap()
                .1
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(rest(40), [ItemRef::Real(41), ItemRef::Real(42)]);
        assert_eq!(rest(42), []);
    }

    fn with_queue(body: impl Fn() -> Element + 'static) -> String {
        render(move || {
            let queue = use_signal(crate::native::queue::Queue::default);
            use_context_provider(|| QueueCtx(queue));
            body()
        })
    }

    #[test]
    fn songs_and_albums_get_play_next_and_add_to_queue() {
        let mut song = item(ItemRef::Real(1), ItemKind::Audio, "Opener");
        song.episode = Some(1);
        let album = detail(item(ItemRef::Synth(5), ItemKind::Album, "Record"));
        let tracks = page(vec![song]);
        let html = with_queue({
            let (album, tracks) = (album.clone(), tracks.clone());
            move || rsx! { AlbumView { detail: album.clone(), tracks: tracks.clone() } }
        });
        for label in [
            "Play Opener next",
            "Add Opener to the queue",
            "Play Record next",
            "Add Record to the queue",
        ] {
            assert!(
                html.contains(&format!(r#"aria-label="{label}""#)),
                "{label}: {html}"
            );
        }
        // Both are icon pills now, named by their labels (B1347/V1318).
        assert!(html.contains(r#"data-target="album_page""#), "{html}");
        assert!(html.contains(r#"data-target="song""#), "{html}");
        assert!(!html.contains(">Play next</span>"), "{html}");
        // Buttons are not inside the row's link.
        let link = html
            .split_once(r#"class="pharos-track""#)
            .and_then(|(_, rest)| rest.split_once("</a>"))
            .map(|(inner, _)| inner)
            .expect("a track link");
        assert!(!link.contains("<button"), "{link}");

        let cards = page(vec![
            item(ItemRef::Synth(5), ItemKind::Album, "Record"),
            item(ItemRef::Synth(6), ItemKind::Artist, "Band"),
        ]);
        let grid = with_queue(move || rsx! { PosterGrid { page: cards.clone(), square: true } });
        assert!(grid.contains(r#"data-target="album_card""#), "{grid}");
        assert!(grid.contains(r#"aria-label="Play Record next""#), "{grid}");
        assert!(!grid.contains("Play Band next"), "{grid}");
    }

    /// B1343/V1314 (ADR 0120): every button in the family is the one pill
    /// shape, and no rule bends a family button or any other button back to
    /// a 4px block. Disarm check: give `.pharos-leave-undo .pharos-button` a
    /// `border-radius: 4px` and this fails.
    #[test]
    fn every_family_button_is_the_one_pill() {
        let mut sheet = include_str!("../../assets/pharos.css").to_owned();
        while let Some(open) = sheet.find("/*") {
            let close = sheet[open..]
                .find("*/")
                .map_or(sheet.len(), |c| open + c + 2);
            sheet.replace_range(open..close, "");
        }
        let pill = "border-radius: calc(var(--px-radius) * 999);";
        let mut family = 0;
        for chunk in sheet.split('}') {
            let Some((head, body)) = chunk.rsplit_once('{') else {
                continue;
            };
            let selector = head.rsplit_once('{').map_or(head, |(_, s)| s).trim();
            let Some(radius) = body
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with("border-radius:"))
            else {
                continue;
            };
            if selector == ".pharos-button,\n.pharos-chip" {
                assert_eq!(radius, pill, "{selector}");
                family += 1;
            } else {
                // A rule kept off family buttons by `:not` is not about them.
                let about = selector.replace(":where(:not(.pharos-button))", "");
                for name in ["pharos-button", "pharos-chip"] {
                    let hit = about
                        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                        .any(|w| w == name);
                    assert!(!hit, "{selector} sets its own corner: {radius}");
                }
            }
            if selector.contains("button") {
                assert_ne!(radius, "border-radius: 4px;", "{selector}");
            }
        }
        assert_eq!(family, 1, "the family rule");
    }

    /// B1344/V1315: the page's queue buttons are secondary family buttons,
    /// the same shape on an album and a film; a row's stay bare icons.
    /// Disarm check: return "pharos-queue-button" for every target.
    #[test]
    fn page_queue_buttons_are_family_buttons_and_row_ones_are_not() {
        let family = "pharos-button pharos-button-secondary";
        for page in [QueueTarget::AlbumPage, QueueTarget::VideoPage] {
            assert!(page.button_class().contains(family), "{}", page.label());
        }
        for row in [
            QueueTarget::Song,
            QueueTarget::AlbumCard,
            QueueTarget::EpisodeRow,
        ] {
            assert_eq!(row.button_class(), "pharos-queue-button", "{}", row.label());
        }
        let album = detail(item(ItemRef::Synth(5), ItemKind::Album, "Record"));
        let tracks = page(vec![item(ItemRef::Real(1), ItemKind::Audio, "Opener")]);
        let html = with_queue(
            move || rsx! { AlbumView { detail: album.clone(), tracks: tracks.clone() } },
        );
        let classed = format!(r#"class="pharos-queue-button {family} is-icon""#);
        assert_eq!(html.matches(&classed).count(), 2, "{html}");
    }

    /// B1347/V1318, B1349/V1320: the album page puts its cover, facts and
    /// every album button in a side column ahead of the list: Play (the
    /// first song), Shuffle, the queue pills and the favourite star, in that
    /// order. Disarm check: dropping the `lead` from the Hero fails the
    /// order assertion.
    #[test]
    fn an_album_page_has_its_buttons_beside_the_list() {
        let mut song = item(ItemRef::Real(1), ItemKind::Audio, "Opener");
        song.episode = Some(1);
        let album = detail(item(ItemRef::Synth(5), ItemKind::Album, "Record"));
        let tracks = page(vec![song]);
        let html = with_queue({
            let (album, tracks) = (album.clone(), tracks.clone());
            move || rsx! { AlbumView { detail: album.clone(), tracks: tracks.clone() } }
        });
        let side = html
            .split_once(r#"class="pharos-album-side""#)
            .and_then(|(_, rest)| rest.split_once(r#"class="pharos-album-tracks""#))
            .map(|(side, _)| side)
            .expect("a side column before the track list");
        let at = |needle: &str| {
            side.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {side}"))
        };
        let order = [
            at("pharos-album-play"),
            at(r#"aria-label="Shuffle Record""#),
            at(r#"aria-label="Play Record next""#),
            at(r#"aria-label="Add Record to the queue""#),
            at("pharos-favorite is-icon"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{side}");
        assert!(side.contains(r#"data-key-action="play""#), "{side}");
        // The star alone shows; its word stays for screen readers.
        assert!(
            side.contains(r#"<span class="pharos-button-label">Favourite</span>"#),
            "{side}"
        );
        // The track list follows, holding the songs.
        assert!(!side.contains("Opener"), "{side}");
    }

    /// A Shuffle that lands late gives way to what came after it, and names
    /// why in its log line; a mix it was pressed over is one it replaces.
    #[test]
    fn a_late_album_shuffle_gives_way_to_a_later_press_or_mix() {
        assert_eq!(shuffle_overtaken(1, 1, None, None), None);
        assert_eq!(shuffle_overtaken(1, 1, Some(4), Some(4)), None);
        assert_eq!(shuffle_overtaken(1, 1, Some(4), None), None);
        assert_eq!(shuffle_overtaken(1, 2, None, None), Some("later press"));
        assert_eq!(shuffle_overtaken(1, 1, None, Some(5)), Some("mix started"));
        assert_eq!(
            shuffle_overtaken(1, 1, Some(4), Some(5)),
            Some("mix started")
        );
    }

    /// An album folder can hold a clip: Play opens the first song, and an
    /// album of clips alone offers neither Play nor Shuffle.
    #[test]
    fn an_albums_play_opens_its_first_song_not_a_clip() {
        let album = detail(item(ItemRef::Synth(5), ItemKind::Album, "Record"));
        let clip = item(ItemRef::Real(1), ItemKind::Movie, "Clip");
        let song = item(ItemRef::Real(2), ItemKind::Audio, "Opener");
        let html = with_queue({
            let (album, items) = (album.clone(), vec![clip.clone(), song]);
            move || rsx! { AlbumView { detail: album.clone(), tracks: page(items.clone()) } }
        });
        let play = html
            .split("<a ")
            .find(|a| a.contains("pharos-album-play"))
            .and_then(|a| a.split('>').next())
            .unwrap_or_default();
        assert!(play.contains(r#"href="/ui/watch/2""#), "{html}");
        let html = with_queue(move || {
            rsx! { AlbumView { detail: album.clone(), tracks: page(vec![clip.clone()]) } }
        });
        assert!(!html.contains("pharos-album-play"), "{html}");
        assert!(!html.contains("pharos-album-shuffle"), "{html}");
    }

    #[test]
    fn an_album_with_no_songs_offers_no_play_or_shuffle() {
        let album = detail(item(ItemRef::Synth(5), ItemKind::Album, "Record"));
        let html = with_queue(move || {
            rsx! { AlbumView { detail: album.clone(), tracks: page(Vec::new()) } }
        });
        assert!(!html.contains("pharos-album-play"), "{html}");
        assert!(!html.contains("pharos-album-shuffle"), "{html}");
        assert!(html.contains("No tracks yet."), "{html}");
    }

    /// B1348/V1319: the TV reports no hover, which shows every song row's
    /// buttons; its own rules hide them and show them on the focused row,
    /// after the no-hover rule so they win. Disarm check: deleting the TV
    /// rules fails the first lookup.
    #[test]
    fn the_tv_shows_a_song_rows_buttons_only_on_the_focused_row() {
        let sheet = include_str!("../../assets/pharos.css");
        let at = |needle: &str| sheet.find(needle).unwrap_or_else(|| panic!("{needle}"));
        let hide = at(":root[data-device=\"tv\"] .pharos-queue-buttons[data-target=\"song\"] .pharos-queue-button {\n  opacity: 0;");
        let show = at(":root[data-device=\"tv\"] .pharos-track-item:focus-within .pharos-queue-button {\n  opacity: 1;");
        let touch = at("@media (hover: none) {\n  .pharos-queue-buttons[data-target=\"song\"] .pharos-queue-button,");
        assert!(touch < hide && hide < show);
    }

    /// A show of two seasons, the first shown, with two episodes.
    fn two_season_show() -> Show {
        let mut pilot = item(ItemRef::Real(1), ItemKind::Episode, "Pilot");
        pilot.episode = Some(1);
        let mut second = item(ItemRef::Real(2), ItemKind::Episode, "Second");
        second.episode = Some(2);
        let mut series = detail(item(ItemRef::Synth(9), ItemKind::Series, "Show"));
        series.overview = "An overview.".into();
        Show {
            title: "Show".into(),
            series: Some(series),
            seasons: vec![
                item(S1, ItemKind::Season, "Season 1"),
                item(ItemRef::Synth(14), ItemKind::Season, "Season 2"),
            ],
            selected: Some(S1),
            episodes: page(vec![pilot, second]),
            season_played: None,
            pick: SeasonPick::Asked,
            next_up: None,
        }
    }

    /// B1354/V1325: a show's page is two columns. The side column holds
    /// the art, name, Resume and the show's marks as round icon pills (their
    /// words kept for screen readers); the main column starts with the
    /// season tabs and the season's mark, then the episodes. Disarm check:
    /// moving the season bar into the side column fails the order check.
    #[test]
    fn a_show_page_keeps_its_art_and_marks_beside_the_seasons_and_episodes() {
        let show = two_season_show();
        let html = render(move || rsx! { ShowView { show: show.clone() } });
        let side = html
            .split_once(r#"class="pharos-show-side""#)
            .and_then(|(_, rest)| rest.split_once(r#"class="pharos-show-main""#))
            .map(|(inner, _)| inner)
            .expect("a side column before the main one");
        assert!(side.contains("pharos-hero"), "{side}");
        assert!(side.contains(">Play E1<"), "{side}");
        assert!(
            side.contains(r#"<span class="pharos-button-label">Mark show watched</span>"#)
                && side.contains("pharos-watched is-icon"),
            "{side}"
        );
        assert!(side.contains("pharos-favorite is-icon"), "{side}");
        let main = html
            .split_once(r#"class="pharos-show-main""#)
            .map(|(_, rest)| rest)
            .expect("a main column");
        let tabs = main.find(r#"aria-label="Seasons""#).expect("season tabs");
        let mark = main.find("Mark season watched").expect("the season's mark");
        let episodes = main.find("pharos-episodes").expect("episodes");
        assert!(tabs < mark && mark < episodes, "{main}");
    }

    /// B1355/V1326: an episode row's Play is a round icon pill naming the
    /// episode, and its Play and queue buttons show on the hovered or
    /// focused row only, on a TV by focus alone (a TV reports no hover).
    /// Disarm check: deleting the TV rules fails the stylesheet lookup;
    /// a labelled Play fails the first.
    #[test]
    fn an_episode_rows_play_and_queue_buttons_wait_for_its_focus() {
        let show = two_season_show();
        let html = render(move || rsx! { ShowView { show: show.clone() } });
        assert!(
            html.contains("pharos-button pharos-button-secondary is-icon pharos-episode-play")
                && html.contains(r#"aria-label="Play 1. Pilot""#),
            "{html}"
        );
        let sheet = include_str!("../../assets/pharos.css");
        let at = |needle: &str| sheet.find(needle).unwrap_or_else(|| panic!("{needle}"));
        let hide =
            at(":root[data-device=\"tv\"] .pharos-show-main .pharos-episode .pharos-episode-play,");
        let show = at(":root[data-device=\"tv\"] .pharos-show-main .pharos-episode:focus-within .pharos-episode-play,");
        let hover = at("  .pharos-show-main .pharos-episode:hover .pharos-episode-play,");
        assert!(hover < hide && hide < show);
        // B1355: only the buttons fade; the row's "Added" note stays readable
        // after focus leaves the row.
        assert!(sheet.contains(
            ":root[data-device=\"tv\"] .pharos-show-main .pharos-episode .pharos-queue-buttons[data-target=\"episode_row\"] > button {"
        ));
        assert!(sheet.contains(
            "  .pharos-show-main .pharos-episode .pharos-queue-buttons[data-target=\"episode_row\"] > button {"
        ));
    }

    #[test]
    fn on_the_narrowest_phones_an_episodes_name_gets_a_line_of_its_own() {
        // B1355: the one-line phone row left a 320px screen a few letters
        // of the name; the narrow rule must come after the one-line rule.
        let sheet = include_str!("../../assets/pharos.css");
        let at = |needle: &str| sheet.find(needle).unwrap_or_else(|| panic!("{needle}"));
        let one_line =
            at("  .pharos-show-main .pharos-episode:not(.is-more-open) {\n    flex-wrap: nowrap;");
        let narrow = at("@media (max-width: 22.5rem) {\n  .pharos-show-main .pharos-episode:not(.is-more-open) {\n    flex-wrap: wrap;\n  }\n  .pharos-show-main .pharos-episode-link {\n    flex-basis: 100%;");
        assert!(one_line < narrow);
    }

    #[test]
    fn without_the_apps_queue_there_are_no_queue_buttons() {
        let album = detail(item(ItemRef::Synth(5), ItemKind::Album, "Record"));
        let tracks = page(vec![item(ItemRef::Real(1), ItemKind::Audio, "Opener")]);
        let html =
            render(move || rsx! { AlbumView { detail: album.clone(), tracks: tracks.clone() } });
        assert!(!html.contains("pharos-queue-button"), "{html}");
    }

    #[test]
    fn a_queued_song_says_so_on_its_row() {
        let song = item(ItemRef::Real(1), ItemKind::Audio, "Opener");
        let album = detail(item(ItemRef::Synth(5), ItemKind::Album, "Record"));
        let tracks = page(vec![song.clone()]);
        let html = render(move || {
            let queue = use_signal(|| {
                let mut q = crate::native::queue::Queue::default();
                q.add(vec![Track::from(&song)]);
                q
            });
            use_context_provider(|| QueueCtx(queue));
            rsx! { AlbumView { detail: album.clone(), tracks: tracks.clone() } }
        });
        assert!(html.contains("In queue"), "{html}");
    }

    #[test]
    fn queue_labels_are_distinct() {
        assert_ne!(Place::Next.label(), Place::End.label());
        let targets = [
            QueueTarget::Song.label(),
            QueueTarget::AlbumCard.label(),
            QueueTarget::AlbumPage.label(),
        ];
        for (i, a) in targets.iter().enumerate() {
            assert!(!targets[i + 1..].contains(a), "{a}");
        }
    }

    /// B1311/V1282: the bar is one row of pills, with no `<select>`; the
    /// Filters pill counts the filters on and each has a pill that takes
    /// it off. Disarm check: back on the old `<select>` bar, the first
    /// assertion fails.
    #[test]
    fn a_library_filter_row_is_pills_that_count_and_remove_what_is_on() {
        let html = render(|| {
            let narrow = use_signal(|| Narrow {
                watched: Some(Watched::Unwatched),
                genre: Some("Drama".to_owned()),
                ..Narrow::default()
            });
            let genres = use_signal(Vec::new);
            rsx! { FilterBar { narrow, genres } }
        });
        assert!(!html.contains("<select"), "{html}");
        assert!(html.contains("aria-label=\"Sort: Name, A to Z\""), "{html}");
        assert!(html.contains("aria-label=\"Filters, 2 on\""), "{html}");
        assert!(
            html.contains("aria-label=\"Remove filter: Unwatched\""),
            "{html}"
        );
        assert!(
            html.contains("aria-label=\"Remove filter: Drama\""),
            "{html}"
        );
        assert!(html.contains("Reset filters"), "{html}");
        // The sheet opens only on a press.
        assert!(!html.contains("aria-modal"), "{html}");

        let bare = render(|| {
            let narrow = use_signal(Narrow::default);
            let genres = use_signal(Vec::new);
            rsx! { FilterBar { narrow, genres } }
        });
        assert!(bare.contains("aria-label=\"Filters\""), "{bare}");
        assert!(!bare.contains("pharos-filter-count"), "{bare}");
        assert!(!bare.contains("Remove filter"), "{bare}");
        assert!(!bare.contains("Reset filters"), "{bare}");
    }

    /// B1420: the "Can't open" group is offered in a Books library only, with
    /// Hide pressed as it opens.
    #[test]
    fn the_filter_sheet_offers_cant_open_only_in_a_books_library() {
        let sheet = |books: bool| {
            render(move || {
                let narrow = use_signal(Narrow::default);
                let genres = use_signal(Vec::<String>::new);
                let open = use_signal(|| Some(Opened::Filters));
                rsx! { FilterSheet { narrow, genres, opened: Opened::Filters, open, books } }
            })
        };
        let books = sheet(true);
        assert!(
            books.contains("Can&#39;t open") || books.contains("Can't open"),
            "{books}"
        );
        assert!(
            books.contains(">Only<") && books.contains(">Show<"),
            "{books}"
        );
        let films = sheet(false);
        assert!(!films.contains("t open"), "{films}");
        assert!(!films.contains(">Only<"), "{films}");
    }

    /// B1432 (V1406): a Books library's sheet speaks of books: read, not watched; published,
    /// not released; and no 3D group. A film library's is unchanged.
    #[test]
    fn a_books_librarys_filter_sheet_uses_a_books_words() {
        let sheet = |books: bool| {
            render(move || {
                let narrow = use_signal(Narrow::default);
                let genres = use_signal(Vec::<String>::new);
                let open = use_signal(|| Some(Opened::Filters));
                rsx! { FilterSheet { narrow, genres, opened: Opened::Filters, open, books } }
            })
        };
        let books = sheet(true);
        for word in [">Read<", ">Unread<", ">Reading<", ">Published<"] {
            assert!(books.contains(word), "{word} in {books}");
        }
        for word in [
            ">Watched<",
            ">Unwatched<",
            ">In progress<",
            ">Release date<",
            ">3D<",
            "3D only",
        ] {
            assert!(!books.contains(word), "{word} in {books}");
        }
        let films = sheet(false);
        for word in [">Watched<", ">Unwatched<", ">Release date<", ">3D<"] {
            assert!(films.contains(word), "{word} in {films}");
        }
        assert!(!films.contains(">Unread<"), "{films}");

        let reading = Narrow {
            watched: Some(Watched::InProgress),
            ..Narrow::default()
        };
        assert_eq!(
            active_filters(&reading, true),
            vec![(Facet::Watched, "Reading".to_owned())]
        );
        assert_eq!(
            active_filters(&reading, false),
            vec![(Facet::Watched, "In progress".to_owned())]
        );
    }

    /// B1311/V1283: the sheet is a modal dialog of pills, the chosen one
    /// in each group pressed, so a D-pad walks it and stays inside it;
    /// Collections is offered only on a library that groups box sets.
    #[test]
    fn the_filter_sheet_offers_every_choice_as_a_pressed_pill() {
        let sheet = |grouped: bool| {
            render(move || {
                let narrow = use_signal(|| Narrow {
                    order: Order::Added,
                    descending: true,
                    watched: Some(Watched::InProgress),
                    genre: Some("Gone".to_owned()),
                    stereo: Some(false),
                    unreadable: Unreadable::Hide,
                });
                let genres = use_signal(|| vec!["Comedy".to_owned()]);
                let open = use_signal(|| Some(Opened::Filters));
                let grouped = grouped.then(|| use_signal(|| true));
                rsx! { FilterSheet { narrow, genres, grouped, opened: Opened::Filters, open } }
            })
        };
        let html = sheet(true);
        assert!(!html.contains("<select"), "{html}");
        assert!(html.contains("role=\"dialog\""), "{html}");
        assert!(html.contains("aria-modal=\"true\""), "{html}");
        let pressed: Vec<&str> = html
            .split("aria-pressed=\"true\"")
            .skip(1)
            .filter_map(|rest| rest.split_once('>').and_then(|(_, t)| t.split('<').next()))
            .collect();
        // A chosen genre no longer listed is still offered, and chosen.
        assert_eq!(
            pressed,
            [
                "Date added",
                "Newest first",
                "In progress",
                "Gone",
                "2D only",
                "Grouped"
            ],
            "{html}"
        );
        for group in ["Sort by", "Order", "Watched", "Genre", "3D", "Collections"] {
            assert!(
                html.contains(&format!("aria-label=\"{group}\"")),
                "{group}: {html}"
            );
        }
        assert!(html.contains("Comedy"), "{html}");
        assert!(!sheet(false).contains("aria-label=\"Collections\""));
    }

    #[test]
    fn each_filter_on_has_a_pill_and_clearing_it_keeps_the_rest() {
        let narrow = Narrow {
            order: Order::Released,
            descending: false,
            genre: Some("Drama".to_owned()),
            watched: Some(Watched::Watched),
            stereo: Some(true),
            unreadable: Unreadable::Hide,
        };
        assert_eq!(
            active_filters(&narrow, false),
            [
                (Facet::Watched, "Watched".to_owned()),
                (Facet::Genre, "Drama".to_owned()),
                (Facet::Stereo, "3D only".to_owned()),
            ]
        );
        let cleared = Facet::Genre.cleared(&narrow);
        assert_eq!(cleared.genre, None);
        assert_eq!(
            Narrow {
                genre: Some("Drama".to_owned()),
                ..cleared
            },
            narrow
        );
        assert!(active_filters(&Narrow::default(), false).is_empty());
        assert_eq!(direction_label(Order::Released, false), "Oldest first");
        assert_eq!(direction_label(Order::Name, true), "Z to A");
    }

    /// B1312/V1283: the library tabs' scroll box leaves room for the TV's
    /// focus ring (3px outline 3px out, 8px glow), so it is not cut off.
    /// Disarm check: drop the padding and the reach exceeds zero room.
    #[test]
    fn the_library_tabs_leave_room_for_the_tv_focus_ring() {
        let sheet = include_str!("../../assets/pharos.css");
        let rule = |selector: &str| {
            let at = sheet
                .find(&format!("{selector} {{"))
                .unwrap_or_else(|| panic!("{selector}"));
            let body = &sheet[at..];
            body[..body.find('}').unwrap_or(body.len())].to_owned()
        };
        let px = |rule: &str, prop: &str| -> f64 {
            rule.lines()
                .find_map(|l| l.trim().strip_prefix(&format!("{prop}:")))
                .and_then(|v| {
                    v.trim()
                        .trim_end_matches(';')
                        .split_whitespace()
                        .next()
                        .map(str::to_owned)
                })
                .and_then(|v| v.trim_end_matches("px").parse().ok())
                .unwrap_or(0.0)
        };
        let nav = rule(".pharos-library-nav");
        let tv_ring = rule(":root[data-device=\"tv\"] :focus-visible:not(.pharos-poster, .pharos-player),\n:root[data-device=\"tv\"] .pharos-poster:focus-visible .pharos-poster-art");
        let outline = 3.0 + px(&tv_ring, "outline-offset");
        let glow = tv_ring
            .lines()
            .find_map(|l| l.trim().strip_prefix("box-shadow: 0 0 0 "))
            .and_then(|v| v.split("px").next())
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(f64::MAX);
        let reach = outline.max(glow);
        // The filter row scrolls sideways too (B1311), and so does the
        // music library's tab row (B1334), whose tabs inside it are no
        // scroll box of their own to clip the ring again.
        for row in [
            nav,
            rule(".pharos-filters"),
            rule(".pharos-music-bar,\n.pharos-books-bar"),
        ] {
            assert!(px(&row, "padding") >= reach, "{row}\nreach {reach}");
            assert!(row.contains("overflow-x: auto"), "{row}");
        }
        let tabs = rule(".pharos-music-bar .pharos-tabs,\n.pharos-books-bar .pharos-tabs");
        assert!(tabs.contains("overflow: visible"), "{tabs}");
    }

    #[test]
    fn a_film_has_no_neighbours() {
        let fake = Fake::default();
        let film = item(ItemRef::Real(3), ItemKind::Movie, "Film");
        let n = run(neighbours(&fake, &CallInfo::default(), &film)).unwrap();
        assert_eq!(n, Neighbours::default());
    }

    /// B1322/V1293: the TV draws no queue buttons on an album card, so the
    /// remote's moves land on the tile itself; elsewhere they stay.
    #[test]
    fn the_tv_draws_no_queue_buttons_on_album_cards() {
        let sheet = include_str!("../../assets/pharos.css");
        let rule = |head: &str| {
            sheet
                .split(head)
                .nth(1)
                .and_then(|r| r.split('}').next())
                .unwrap_or_default()
                .to_owned()
        };
        // The buttons go; the note beside them stays, for a queue key.
        let tv = rule(
            "\n:root[data-device=\"tv\"] .pharos-queue-buttons[data-target=\"album_card\"] .pharos-queue-button {\n  display",
        );
        assert!(tv.trim_start().starts_with(": none;"), "{tv}");
        let card = ".pharos-queue-buttons[data-target=\"album_card\"]";
        let web = rule(&format!("\n{card} {{"));
        assert!(!web.contains("display: none"), "{web}");
        let tv_card = rule(&format!("\n:root[data-device=\"tv\"] {card} {{"));
        assert!(!tv_card.contains("display: none"), "{tv_card}");
    }
}
