//! The UI's view of the server (009 `PharosApi` port): library and playback
//! as pharos domain calls, with plain Rust types in and out. [`NativeApi`]
//! implements it over a signed-in capnp `Session`; nothing above this module
//! sees a capnp type.

use std::fmt;
use std::str::FromStr;

use pharos_api::pharos_capnp::{
    annotation, annotation_result, annotations_result, avatar_result, capabilities,
    created_reader_password_result, decision_result, detail_result, done, home_result,
    index_result, item_id, item_query, item_summary, items_result, library, lyrics, lyrics_result,
    me_result, media_token_result, my_devices_result, negotiate_result, new_annotation, opt_u16,
    opt_u32, playback, playback_grant, playlist_entries_result, playlist_result, playlists_result,
    pref_result, prefs, reader_passwords_result, report_document_result, report_list_result,
    report_result, resume_set_result, session, signed_out_result, start_tracks_result,
    stream_choice, telemetry, track, user_data, user_state_result,
    AnnotationKind as WireAnnotationKind, BookFormat as WireBookFormat,
    CreditKind as WireCreditKind, Kind, LibraryKind as WireLibraryKind,
    LyricsFlagReason as WireFlagReason, SegmentKind as WireSegmentKind, Stereo3d as WireStereo,
    StereoFilter, SubtitleDelivery, UnreadableFilter,
};
pub use pharos_api::pharos_capnp::{EventKind as ClientEventKind, Level as ClientLevel};
pub use pharos_api::PASSWORD_CHANGED_REVOKE_FAILED;

use crate::group::NativeGroup;
use crate::{CallInfo, ClientError};

/// An item's id. Stored items are `real`; series, seasons, albums and
/// artists the server groups are `synth`. In a URL a real id is its number
/// and a synth id is `s` and its number, so `/title/42` and `/title/s7`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemRef {
    Real(u64),
    Synth(u64),
}

impl fmt::Display for ItemRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ItemRef::Real(n) => write!(f, "{n}"),
            ItemRef::Synth(n) => write!(f, "s{n}"),
        }
    }
}

/// What a Remove from Continue watching cleared (051 FR-401), as its Undo
/// names it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeRemoval {
    pub position_ms: u64,
    /// The title's last played time, unix seconds; 0 = never.
    pub last_played_at: i64,
    /// Its played flag and play count then: a play or a Mark played since,
    /// even in the same second, makes the Undo stale (CR #1618).
    pub played: bool,
    pub play_count: u32,
}

/// What [`NativeApi::set_resume_position`] answers: the stored position and
/// the row it replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeSet {
    pub position_ms: u64,
    pub removal: ResumeRemoval,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not an item id: {0:?}")]
pub struct BadItemRef(pub String);

impl FromStr for ItemRef {
    type Err = BadItemRef;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || BadItemRef(s.to_owned());
        // Digits only: `parse` would also take a sign, and one item would
        // then have two URLs.
        let number = |n: &str| match n.bytes().all(|b| b.is_ascii_digit()) {
            true => n.parse::<u64>().map_err(|_| bad()),
            false => Err(bad()),
        };
        match s.strip_prefix('s') {
            Some(n) => number(n).map(ItemRef::Synth),
            None => number(s).map(ItemRef::Real),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemKind {
    Movie,
    Episode,
    Audio,
    Book,
    Series,
    Season,
    Album,
    Artist,
    Person,
    Collection,
    Playlist,
    Channel,
    Library,
    /// A kind added to the schema after this client was built.
    Other,
}

impl ItemKind {
    /// Whether `Playback.negotiate` can play it directly.
    pub fn playable(self) -> bool {
        matches!(self, ItemKind::Movie | ItemKind::Episode | ItemKind::Audio)
    }
}

/// What a library holds, which decides how its page lays it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryKind {
    Mixed,
    Movies,
    TvShows,
    Music,
    Books,
}

/// How a 3D video packs its two eyes into one frame (018).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stereo {
    HalfSideBySide,
    FullSideBySide,
    HalfTopAndBottom,
    FullTopAndBottom,
    /// A second view a browser cannot decode: it plays in 2D.
    Mvc,
}

/// One playable file of an item: its primary, a grouped edition, or another
/// copy of the same episode. Probe facts are 0 or empty when unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Version {
    /// What [`PharosApi::play`] and [`PharosApi::detail_version`] take;
    /// empty for the primary.
    pub id: String,
    pub name: String,
    pub stereo: Option<Stereo>,
    pub primary: bool,
    pub width: u32,
    pub height: u32,
    pub video_codec: String,
    /// `HDR10` or `HLG`; empty is SDR.
    pub hdr: String,
    pub audio: Vec<VersionAudio>,
    pub size_bytes: u64,
    pub container: String,
    /// The file on the server's disk; the server sends it to admins only.
    pub path: String,
    /// The integrity check found this file damaged.
    pub damaged: bool,
    /// The file's runtime; 0 when unknown (or from a server before
    /// schemaVersion 31).
    pub duration_ms: u64,
    /// Where the picture sits inside the frame when the file has black bars
    /// baked into it; `None` when it has none, or the server has not looked
    /// (or is older than schemaVersion 34).
    pub picture: Option<PictureArea>,
}

/// A rectangle of a [`Version`]'s coded frame, in its pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PictureArea {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// One audio stream of a [`Version`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionAudio {
    pub language: String,
    pub codec: String,
    pub channels: u32,
}

/// One item as a list or rail shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: ItemRef,
    pub kind: ItemKind,
    pub name: String,
    pub year: Option<u16>,
    pub runtime_ms: u64,
    /// Same-origin URL of its primary image; the browser's `pharos_media`
    /// cookie authenticates the fetch (ADR-0034).
    pub image: Option<String>,
    pub played: bool,
    pub favorite: bool,
    pub position_ms: u64,
    pub series_name: Option<String>,
    /// An episode's season, or a track's disc.
    pub season: Option<u32>,
    /// An episode's number, or a track's number on its disc.
    pub episode: Option<u32>,
    /// Where the server says: a season's series, an episode's season.
    pub parent: Option<ItemRef>,
    /// A library's kind; `None` for anything else.
    pub library_kind: Option<LibraryKind>,
    /// IMDb score in tenths: 78 is 7.8.
    pub imdb_rating: Option<u16>,
    /// Rotten Tomatoes Tomatometer, a percentage.
    pub critic_rating: Option<u16>,
    /// A song's artists, joined, for its card; `None` for anything else or
    /// from a server before schemaVersion 25.
    pub artist: Option<String>,
    /// Its 3D packing, or its first 3D version's when it is itself 2D.
    pub stereo: Option<Stereo>,
    /// The integrity check found its file damaged; [`Detail::damage`] says
    /// where. False from a server older than schemaVersion 30.
    pub damaged: bool,
    /// On a latest rail, a series or album tile: how many of its children
    /// are newly added. 0 otherwise, and from a server older than
    /// schemaVersion 42.
    pub new_children: u32,
    /// A song or album that is an audiobook or one of its tracks
    /// (ADR-0132); an audiobook album's `artist` is its author. False from
    /// a server older than schemaVersion 48.
    pub audiobook: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HomeRail {
    pub library: Item,
    pub latest: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Home {
    pub rails: Vec<HomeRail>,
    /// Films and episodes to resume.
    pub resume: Vec<Item>,
    /// Music to resume.
    pub listening: Vec<Item>,
    /// Books part read.
    pub reading: Vec<Item>,
    pub next_up: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Page {
    pub items: Vec<Item>,
    pub total: u32,
    pub start: u32,
}

/// One listing of a parent's children: what it holds, its order, and what
/// narrows it (B312/V252). Enough to ask for any page of it again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Listing {
    pub parent: ItemRef,
    /// A kind the server synthesises (series, season, album, artist) lists
    /// those groups; `None` lists the stored items.
    pub group: Option<ItemKind>,
    /// Jellyfin `SortBy` tokens, such as `SortName` or
    /// `ParentIndexNumber,IndexNumber`.
    pub sort_by: String,
    pub descending: bool,
    /// One genre, by name.
    pub genre: Option<String>,
    /// Only items in this play state.
    pub watched: Option<Watched>,
    /// Only 3D (`Some(true)`) or only 2D (`Some(false)`) titles.
    pub stereo: Option<bool>,
    /// Books the viewer cannot open (DRM): left out, kept, or the only ones
    /// (B1420). A server older than schemaVersion 46 ignores it and lists
    /// them. Only a Books library's listing sets it past `Show`.
    pub unreadable: Unreadable,
    /// Fold the films of each box set into one tile for the set (B1086).
    /// A server older than schemaVersion 37 ignores it and lists the films.
    pub collapse: bool,
}

/// A play state a [`Listing`] keeps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Watched {
    Unwatched,
    Watched,
    /// Started and not finished: a film part watched, a show with an
    /// episode watched and one still to watch (V1159).
    InProgress,
}

/// What a [`Listing`] does with books no client can open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Unreadable {
    /// Keep them with the rest.
    #[default]
    Show,
    /// Leave them out.
    Hide,
    /// Keep only them.
    Only,
}

impl Watched {
    /// The Jellyfin `Filters` token the server narrows by.
    pub fn filter(self) -> &'static str {
        match self {
            Watched::Unwatched => "IsUnplayed",
            Watched::Watched => "IsPlayed",
            Watched::InProgress => "IsResumable",
        }
    }
}

impl Listing {
    /// The whole of `group` under `parent` in `sort_by` order, ascending.
    pub fn of(parent: ItemRef, group: Option<ItemKind>, sort_by: &str) -> Self {
        Self {
            parent,
            group,
            sort_by: sort_by.to_owned(),
            descending: false,
            genre: None,
            watched: None,
            stereo: None,
            unreadable: Unreadable::Show,
            collapse: false,
        }
    }
}

/// Where each section of a listing starts, and the genres it can be narrowed
/// to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListIndex {
    /// Each section the listing holds and the offset of its first item, in
    /// listing order: in name order a first letter (`#` for anything not A to
    /// Z), in a date order a year (`#` for no date).
    pub letters: Vec<(String, u32)>,
    pub genres: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Detail {
    pub item: Item,
    pub overview: String,
    pub genres: Vec<String>,
    pub chapters: Vec<Chapter>,
    pub audio_tracks: Vec<Track>,
    pub subtitle_tracks: Vec<Track>,
    /// One sprite set per width the server renders, narrowest first as the
    /// server lists them.
    pub trickplay: Vec<Trickplay>,
    pub segments: Vec<Segment>,
    /// The fonts the file embeds, for drawing an ASS subtitle (026).
    pub fonts: Vec<Font>,
    /// A song's track artists, in display order; empty for anything else.
    pub artists: Vec<String>,
    /// A song's album name.
    pub album: Option<String>,
    /// Who appears in it, in billed order. A series or season lists its
    /// regulars ranked across its episodes.
    pub cast: Vec<Credit>,
    /// A film or episode's files, the primary first; empty for anything
    /// else, and from a server older than schema 29.
    pub versions: Vec<Version>,
    /// What is wrong with the file this detail describes; `None` when
    /// nothing is known to be.
    pub damage: Option<Damage>,
    /// A book's format, author and size; `None` for anything else, and from
    /// a server older than schema 32.
    pub book: Option<Book>,
    /// Where the signed-in user left a book; `None` when unread.
    pub read_position: Option<ReadPosition>,
    /// FR-906 — a film's or show's extras, trailers first; empty for
    /// anything else, and from a server older than schema 60.
    pub extras: Vec<Extra>,
}

/// FR-906 — a video that belongs to a film or show. It plays like any item.
#[derive(Debug, Clone, PartialEq)]
pub struct Extra {
    pub item: Item,
    pub kind: ExtraKind,
}

/// What kind of extra a video is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtraKind {
    Trailer,
    Featurette,
    BehindTheScenes,
    DeletedScene,
    Interview,
    Scene,
    Short,
    Other,
}

impl ExtraKind {
    fn from_wire(kind: pharos_api::pharos_capnp::ExtraKind) -> Self {
        use pharos_api::pharos_capnp::ExtraKind as W;
        match kind {
            W::Trailer => ExtraKind::Trailer,
            W::Featurette => ExtraKind::Featurette,
            W::BehindTheScenes => ExtraKind::BehindTheScenes,
            W::DeletedScene => ExtraKind::DeletedScene,
            W::Interview => ExtraKind::Interview,
            W::Scene => ExtraKind::Scene,
            W::Short => ExtraKind::Short,
            W::Other => ExtraKind::Other,
        }
    }
}

/// How a book can be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookFormat {
    Epub,
    Pdf,
    Comic,
    /// A file the reader cannot open (DRM, an unsupported container).
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Book {
    pub format: BookFormat,
    pub author: String,
    /// 0 when unknown.
    pub page_count: u32,
}

/// A book's saved reading position: an opaque locator and how far through
/// the book it is, 0 to 1, and when it was read.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadPosition {
    pub locator: String,
    pub fraction: f32,
    /// Unix ms the place was read, to the second; 0 from a server older than
    /// schemaVersion 39.
    pub read_at_ms: i64,
}

/// What the integrity check found wrong with one file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Damage {
    /// `damaged`, `short` or `unreadable`.
    pub verdict: String,
    /// The reader's own words for the first fault; empty when it gave none.
    pub reason: String,
    /// The damaged spans on the player's timeline, in media order.
    pub ranges: Vec<DamageSpan>,
    /// When the file was read, in unix seconds.
    pub checked_at: Option<i64>,
}

/// One damaged span, in ms. A span one packet wide has `start_ms == end_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DamageSpan {
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Someone who appears in an item, and who they play.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Credit {
    pub name: String,
    /// Empty when the credit names no character.
    pub character: String,
    pub kind: CreditKind,
    /// The person's photo on this server, `None` when there is none.
    pub image_url: Option<String>,
    /// What [`PharosApi::person`] takes; `None` from a server older than
    /// schemaVersion 28.
    pub person: Option<ItemRef>,
}

/// Someone in a cast, and what they appear in that the viewer may see.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PersonPage {
    pub id: Option<ItemRef>,
    pub name: String,
    /// Their photo on this server, `None` when there is none.
    pub image_url: Option<String>,
    /// Newest first.
    pub films: Vec<Appearance>,
    /// The show they are in most first.
    pub shows: Vec<ShowAppearances>,
    pub biography: Option<String>,
    /// `YYYY-MM-DD`.
    pub birth_date: Option<String>,
    /// `YYYY-MM-DD`.
    pub death_date: Option<String>,
    pub birth_place: Option<String>,
    /// Their IMDb id (`nm` and digits).
    pub imdb_id: Option<String>,
    /// Their Wikidata item (`Q` and digits).
    pub wikidata_id: Option<String>,
}

/// One item a person appears in, and who they play there.
#[derive(Debug, Clone, PartialEq)]
pub struct Appearance {
    pub item: Item,
    /// Empty when the credit names no one.
    pub character: String,
    pub kind: CreditKind,
}

/// The episodes of one show a person appears in, in season order.
#[derive(Debug, Clone, PartialEq)]
pub struct ShowAppearances {
    pub series: Item,
    /// Who they play in it, most episodes first.
    pub characters: Vec<String>,
    pub episodes: Vec<Appearance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CreditKind {
    #[default]
    Actor,
    /// Appears in this one episode only.
    GuestStar,
}

/// A font the file embeds. `url` holds `{subtitle}`, the index of the
/// subtitle track it is fetched for: the server cuts it to that track's glyphs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Font {
    pub index: u32,
    pub filename: String,
    pub mime: String,
    pub url: String,
}

/// A song's lyrics. When `synced`, every line has the time it is sung from;
/// otherwise the lines are plain text and a blank one parts verses. No lines
/// means the song has none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lyrics {
    pub synced: bool,
    pub lines: Vec<LyricLine>,
    pub words_pending: bool,
    /// Milliseconds left to time the words, as of when the server answered.
    pub words_eta_ms: Option<u32>,
}

/// Why a listener flags a song's lyrics (spec 051 FR-303): they belong to
/// another song, or are out of time with the music.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LyricsFlagReason {
    WrongSong,
    OutOfTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricLine {
    pub start_ms: u64,
    pub text: String,
    pub words: Vec<LyricWord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricWord {
    pub at: u32,
    pub start_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Chapter {
    pub name: String,
    pub start_ms: u64,
}

/// An audio or subtitle stream; `index` is what [`TrackChoice::Index`] names.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Track {
    pub index: u32,
    pub language: String,
    pub title: String,
    pub codec: String,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
    /// An audio track's channel count; 0 is unknown.
    pub channels: u16,
    /// A text subtitle's same-origin WebVTT, which the player renders
    /// itself. `None` for a subtitle the server must burn in, so choosing it
    /// renegotiates; always `None` for audio.
    pub vtt_url: Option<String>,
    /// An image subtitle's same-origin PNG manifest, which the player draws
    /// itself (spec 019); set only when the server extracts image subtitles.
    pub images_url: Option<String>,
    /// The generated Pharos-styled ASS script (spec 028), fetched with
    /// `?tier=&effects=`; `None` for every other track.
    pub styled_url: Option<String>,
    /// Where the track stands with the subtitle check (spec 040 FR-030).
    pub timing: TrackTiming,
}

/// A text subtitle's subtitle-check state; `Unchecked` for anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimingState {
    #[default]
    Unchecked,
    /// The video's check is queued or running; the track has no result yet.
    Checking,
    /// Checked; nothing to apply.
    Checked,
    /// Checked; the corrected timings are served.
    Retimed,
}

/// A track's check state and the generation it was served under. A player
/// that fetched the track under another generation fetches it again.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrackTiming {
    pub state: TimingState,
    pub generation: String,
}

/// Trickplay sprites: `tile_url` with `{tile}` replaced fetches tile n, a
/// `grid` × `grid` sheet of thumbnails, one every `interval_ms`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Trickplay {
    pub width: u32,
    pub height: u32,
    pub interval_ms: u32,
    pub thumb_count: u32,
    pub tile_count: u32,
    pub grid: u32,
    pub tile_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    Intro,
    Outro,
    Recap,
    Preview,
    Commercial,
}

/// A span the player offers to skip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub kind: SegmentKind,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Which track to play: the server's pick, none, or a stream index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackChoice {
    #[default]
    Default,
    Off,
    Index(u32),
}

/// The audio and subtitle a playback asks for, or a report says are playing.
/// `Default` in a report says nothing about that track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TrackPicks {
    pub audio: TrackChoice,
    pub subtitle: TrackChoice,
}

/// The tracks a playback naming neither would start on; `None` is no audio
/// track, or subtitles off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StartTracks {
    pub audio: Option<u32>,
    pub subtitle: Option<u32>,
}

/// What the player can decode, for the server to choose a delivery.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Capabilities {
    pub video_codecs: Vec<String>,
    pub audio_codecs: Vec<String>,
    pub containers: Vec<String>,
    /// Bits per second; 0 = no limit.
    pub max_bitrate: u64,
    /// Whether the display shows HDR; false gets HDR sources transcoded.
    pub hdr: bool,
    /// Image subtitle codecs the player draws from the server's PNGs.
    pub image_subtitles: Vec<String>,
    /// The player takes the H.264 copy surface (spec 041).
    pub copy_surface: bool,
}

/// The server's playback decision.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    /// `direct_play`, `audio_remux`, `video_remux` or `transcode`.
    pub method: String,
    pub direct_play_block: String,
    pub downgrade: String,
    /// Same-origin URL: a direct stream, or an HLS master playlist.
    pub stream_url: String,
    pub play_session: String,
    /// The audio track the playback starts on.
    pub audio: Option<u32>,
    /// The subtitle it starts with; `None` is off.
    pub subtitle: Option<u32>,
}

impl Decision {
    /// Whether `stream_url` is an HLS playlist rather than a file.
    pub fn is_hls(&self) -> bool {
        let path = self.stream_url.split('?').next().unwrap_or_default();
        path.ends_with(".m3u8")
    }
}

/// The calls the UI makes. Async methods without `Send`: the browser runs
/// everything on one thread.
#[allow(async_fn_in_trait)]
pub trait PharosApi {
    type Playing: PlaybackGrant;

    async fn home(&self, call: &CallInfo) -> Result<Home, ClientError>;
    /// The libraries the user may see, in the server's order.
    async fn views(&self, call: &CallInfo) -> Result<Page, ClientError>;
    /// The children of `parent` (a library, series, season, album), sorted
    /// by name, `limit` from `start`.
    async fn browse(
        &self,
        call: &CallInfo,
        parent: ItemRef,
        start: u32,
        limit: u32,
    ) -> Result<Page, ClientError> {
        self.list(call, parent, None, "SortName", start, limit)
            .await
    }
    /// The children of `parent` that `group` names: a kind the server
    /// synthesises (series, season, album, artist) lists those groups
    /// folded out of what is stored there; `None` lists the stored items.
    /// `sort_by` takes Jellyfin `SortBy` tokens, such as
    /// `ParentIndexNumber,IndexNumber` for episode or track order.
    async fn list(
        &self,
        call: &CallInfo,
        parent: ItemRef,
        group: Option<ItemKind>,
        sort_by: &str,
        start: u32,
        limit: u32,
    ) -> Result<Page, ClientError> {
        self.query(call, &Listing::of(parent, group, sort_by), start, limit)
            .await
    }
    /// `limit` items of `listing` from `start`.
    async fn query(
        &self,
        call: &CallInfo,
        listing: &Listing,
        start: u32,
        limit: u32,
    ) -> Result<Page, ClientError>;
    /// Where each letter starts in `listing`, and its genres.
    async fn index(&self, call: &CallInfo, listing: &Listing) -> Result<ListIndex, ClientError>;
    /// The items whose title or text matches `text`, best match first, at
    /// most `limit` (0 is the server's default page).
    async fn search(&self, call: &CallInfo, text: &str, limit: u32) -> Result<Page, ClientError>;
    async fn detail(&self, call: &CallInfo, id: ItemRef) -> Result<Detail, ClientError>;
    /// The person `id` names (a [`Credit::person`]) and what they appear in.
    async fn person(&self, call: &CallInfo, id: ItemRef) -> Result<PersonPage, ClientError>;
    /// [`Self::detail`] as the [`Version`] whose id is `version` plays: its
    /// tracks, fonts and subtitle URLs are that file's. Empty is the primary.
    async fn detail_version(
        &self,
        call: &CallInfo,
        id: ItemRef,
        version: &str,
    ) -> Result<Detail, ClientError> {
        let _ = version;
        self.detail(call, id).await
    }
    /// Each text subtitle's current check state, by track index (spec 040
    /// FR-030). A source that cannot say reports none.
    async fn subtitle_timing(
        &self,
        call: &CallInfo,
        id: ItemRef,
    ) -> Result<Vec<(u32, TrackTiming)>, ClientError> {
        let _ = (call, id);
        Ok(Vec::new())
    }
    async fn lyrics(
        &self,
        call: &CallInfo,
        id: ItemRef,
        want_words: bool,
    ) -> Result<Lyrics, ClientError>;
    /// Flag a song's lyrics as `reason` (spec 051 FR-303). The server keeps
    /// the flag for an admin and changes nothing about what plays; flagging
    /// twice does nothing more. A source that cannot flag refuses.
    async fn flag_lyrics(
        &self,
        call: &CallInfo,
        id: ItemRef,
        reason: LyricsFlagReason,
    ) -> Result<(), ClientError> {
        let _ = (call, id, reason);
        Err(ClientError::Api {
            kind: "unavailable",
            reason: "this source cannot flag lyrics".to_owned(),
            trace_id: String::new(),
        })
    }
    /// The next `count` songs for `spec`, given what was heard or queued
    /// (`recent`, oldest first). Short with `exhausted` when it runs out.
    async fn mix(
        &self,
        call: &CallInfo,
        spec: &crate::mix::MixSpec,
        recent: &[ItemRef],
        count: u32,
    ) -> Result<crate::mix::MixBatch, ClientError>;
    /// Negotiate playback of `id` with the tracks in `picks`.
    /// Negotiate playback of `id` with the tracks in `picks`, from the
    /// [`Version`] whose id is `version` (empty: the primary).
    async fn play(
        &self,
        call: &CallInfo,
        id: ItemRef,
        version: &str,
        caps: &Capabilities,
        picks: TrackPicks,
    ) -> Result<(Decision, Self::Playing), ClientError>;
    /// [`PharosApi::play`] again for a stream that is still running on the
    /// play session `resumes`, so the server can keep that session rather
    /// than open a second one (B1490). An API that cannot say so plays.
    async fn renew(
        &self,
        call: &CallInfo,
        id: ItemRef,
        version: &str,
        caps: &Capabilities,
        picks: TrackPicks,
        resumes: &str,
    ) -> Result<(Decision, Self::Playing), ClientError> {
        let _ = resumes;
        self.play(call, id, version, caps, picks).await
    }
    /// The tracks [`PharosApi::play`] with default picks would start `id`
    /// on: the user's last choice for it, else their preferences.
    async fn start_tracks(
        &self,
        call: &CallInfo,
        id: ItemRef,
        caps: &Capabilities,
    ) -> Result<StartTracks, ClientError>;
}

/// One negotiated playback, for progress reports.
#[allow(async_fn_in_trait)]
pub trait PlaybackGrant {
    /// `playing` names a track the player switched to without
    /// renegotiating, so the server remembers it.
    async fn report(
        &self,
        call: &CallInfo,
        position_ms: u64,
        paused: bool,
        playing: TrackPicks,
    ) -> Result<(), ClientError>;
    async fn stop(&self, call: &CallInfo, position_ms: u64) -> Result<(), ClientError>;
    /// What this playback waits behind on the server's encoders, asked while
    /// a start, seek or buffer waits (038 FR-402). A grant that cannot say
    /// answers that nothing is queued.
    async fn queue_hint(&self, _call: &CallInfo) -> Result<QueueHint, ClientError> {
        Ok(QueueHint::default())
    }
}

/// [`PlaybackGrant::queue_hint`]'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QueueHint {
    /// This playback's requests waiting for an encoder.
    pub queued: u32,
    /// How long the oldest of them has waited.
    pub waited_ms: u64,
    /// Other viewers' requests waiting too.
    pub others_queued: u32,
    /// Every encoder is running at capacity.
    pub busy: bool,
}

/// A device the signed-in user is signed in on, from [`NativeApi::my_devices`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MyDevice {
    pub id: String,
    pub name: String,
    /// The device this session runs on.
    pub current: bool,
    /// The sound formats it is sent converted rather than as they are.
    pub converted_audio: Vec<String>,
    /// The app it signed in from; empty when the server does not know
    /// (051 FR-801).
    pub app: String,
    /// Unix ms of its latest use, else of its sign-in; 0 from a server
    /// before schemaVersion 56.
    pub last_used_at_ms: i64,
}

/// A token from [`NativeApi::media_token`].
#[derive(Clone, PartialEq, Eq)]
pub struct MediaToken {
    /// The secret. Never log it.
    pub token: String,
    /// When the token stops working, in ms since the Unix epoch.
    pub expires_at_ms: u64,
}

impl fmt::Debug for MediaToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaToken")
            .field("token", &"<redacted>")
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// What an [`Annotation`] marks (spec 051).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnotationKind {
    Bookmark,
    Highlight,
    Note,
}

/// Where an annotation sits: a book reader's locator (the same format as
/// [`ReadPosition::locator`]), or a time in an audiobook track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnotationPlace {
    Locator(String),
    TimeMs(u64),
}

/// One of the signed-in user's bookmarks, highlights or notes, from
/// [`NativeApi::annotations`]. Empty text means none.
#[derive(Clone, PartialEq, Eq)]
pub struct Annotation {
    /// What [`NativeApi::edit_annotation`] and
    /// [`NativeApi::remove_annotation`] take.
    pub id: u64,
    pub item: ItemRef,
    pub kind: AnnotationKind,
    pub place: AnnotationPlace,
    /// Where a highlight ends.
    pub end_locator: String,
    /// The highlighted text. Never log it.
    pub quote: String,
    /// The reader's own words. Never log them.
    pub note: String,
    /// In ms since the Unix epoch, the server's clock.
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl fmt::Debug for Annotation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Annotation")
            .field("id", &self.id)
            .field("item", &self.item)
            .field("kind", &self.kind)
            .field("place", &self.place)
            .field("end_locator", &self.end_locator)
            .field("quote_bytes", &self.quote.len())
            .field("note_bytes", &self.note.len())
            .field("created_at_ms", &self.created_at_ms)
            .field("updated_at_ms", &self.updated_at_ms)
            .finish()
    }
}

/// An annotation to add with [`NativeApi::add_annotation`]. Empty text means
/// none. A highlight needs `end_locator`, a note a `note`; an audiobook track
/// takes only a bookmark at a time.
#[derive(Clone, PartialEq, Eq)]
pub struct NewAnnotation {
    pub kind: AnnotationKind,
    pub place: AnnotationPlace,
    pub end_locator: String,
    pub quote: String,
    pub note: String,
}

impl fmt::Debug for NewAnnotation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewAnnotation")
            .field("kind", &self.kind)
            .field("place", &self.place)
            .field("end_locator", &self.end_locator)
            .field("quote_bytes", &self.quote.len())
            .field("note_bytes", &self.note.len())
            .finish()
    }
}

/// An e-reader password as listed, from [`NativeApi::reader_passwords`]:
/// never the password itself (045).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReaderPassword {
    pub id: String,
    pub label: String,
    /// When it was made, in ms since the Unix epoch.
    pub created_at_ms: i64,
    /// When it last opened the catalogue, in ms since the Unix epoch;
    /// `None` when never.
    pub last_used_at_ms: Option<i64>,
}

/// A new e-reader password, from [`NativeApi::create_reader_password`]. The
/// password is in this value and nowhere else, ever.
#[derive(Clone, PartialEq, Eq)]
pub struct CreatedReaderPassword {
    pub listed: ReaderPassword,
    /// The secret. Never log it.
    pub password: String,
    /// The catalogue's path on the server, `/opds/`.
    pub opds_path: String,
}

impl fmt::Debug for CreatedReaderPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreatedReaderPassword")
            .field("listed", &self.listed)
            .field("password", &"<redacted>")
            .field("opds_path", &self.opds_path)
            .finish()
    }
}

fn reader_password(
    p: pharos_api::pharos_capnp::reader_password::Reader<'_>,
) -> Result<ReaderPassword, ClientError> {
    let last = p.get_last_used_at_ms();
    Ok(ReaderPassword {
        id: text(p.get_id())?,
        label: text(p.get_label())?,
        created_at_ms: p.get_created_at_ms(),
        last_used_at_ms: (last > 0).then_some(last),
    })
}

/// [`PharosApi`] over a signed-in native session.
#[derive(Clone)]
pub struct NativeApi {
    session: session::Client,
    library: library::Client,
    playback: playback::Client,
    prefs: prefs::Client,
    telemetry: telemetry::Client,
    group: NativeGroup,
    user_data: user_data::Client,
}

/// A language a library holds (051 FR-405): the code the language settings
/// store, and its English name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldLanguage {
    pub code: String,
    pub name: String,
}

/// The audio, subtitle and description languages the user's libraries hold.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryLanguages {
    pub audio: Vec<HeldLanguage>,
    pub subtitle: Vec<HeldLanguage>,
    /// Languages a title or its show has a stored description in.
    pub description: Vec<HeldLanguage>,
}

/// A hand-made playlist as listed (051 FR-404).
#[derive(Debug, Clone, PartialEq)]
pub struct PlaylistInfo {
    /// Opaque; what every other playlist call names it by.
    pub id: String,
    pub name: String,
    /// How many of its entries the user may open.
    pub count: u32,
    /// Its first entry, for its tile's art.
    pub art: Option<Item>,
}

/// One place in a playlist; the same item may hold two.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaylistEntry {
    pub entry_id: String,
    pub item: Item,
}

/// The signed-in user, as `Session.me` reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Me {
    /// The user's id in the simple hex form Jellyfin's routes take.
    pub id: String,
    pub name: String,
    pub is_admin: bool,
    /// Where the user's avatar is, when they have one; the URL carries its
    /// tag, so it changes when the picture does.
    pub avatar_url: Option<String>,
}

/// One stored problem report as `Telemetry.listReports` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportSummary {
    /// The id the user pastes, `XXXX-XXXX`.
    pub id: String,
    pub received_wall_ms: u64,
    pub user_name: String,
    pub note: String,
    pub bytes: u64,
}

/// One client event for `Telemetry.submit`, in plain Rust types.
#[derive(Debug, Clone)]
pub struct ClientEvent {
    pub kind: ClientEventKind,
    pub level: ClientLevel,
    pub route: String,
    pub fields: Vec<(&'static str, String)>,
}

impl NativeApi {
    /// The capabilities are pipelined: no round trip until the first call.
    pub fn new(session: &session::Client) -> Self {
        Self {
            session: session.clone(),
            library: session.library_request().send().pipeline.get_library(),
            playback: session.playback_request().send().pipeline.get_playback(),
            prefs: session.prefs_request().send().pipeline.get_prefs(),
            telemetry: session.telemetry_request().send().pipeline.get_telemetry(),
            group: NativeGroup::new(session),
            user_data: session.user_data_request().send().pipeline.get_user_data(),
        }
    }

    /// Live push of the signed-in user's changes: see
    /// [`crate::events::subscribe`].
    pub async fn subscribe_events(
        &self,
        call: &CallInfo,
        topics: &[&str],
        cursor: &crate::events::EventCursor,
        on_events: impl Fn(Vec<crate::events::PushEvent>) + 'static,
    ) -> Result<crate::events::EventSubscription, ClientError> {
        crate::events::subscribe(&self.session, call, topics, cursor, on_events).await
    }

    /// Marks `id` watched or not for the signed-in user; a series or season
    /// marks every episode in it. Unwatched also forgets where it was left.
    /// Answers whether it is now watched.
    pub async fn set_played(
        &self,
        call: &CallInfo,
        id: ItemRef,
        played: bool,
    ) -> Result<bool, ClientError> {
        let mut req = self.user_data.set_played_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            p.set_played(played);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            user_state_result::State(s) => Ok(s?.get_played()),
            user_state_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Saves where `id`, a book, was left for the signed-in user. The server
    /// refuses anything else, an unreadable book, a locator over 256 bytes
    /// and a fraction outside 0 to 1. A fraction of 0.99 or more also marks
    /// it read. `read_at_ms` is when the page was read, unix milliseconds
    /// (0 = now); the server keeps the newest reading, so a late save is
    /// answered, not stored, when a newer one is there. Answers whether it is
    /// now read.
    pub async fn set_read_position(
        &self,
        call: &CallInfo,
        id: ItemRef,
        locator: &str,
        fraction: f32,
        read_at_ms: i64,
    ) -> Result<bool, ClientError> {
        let mut req = self.user_data.set_read_position_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            p.set_locator(locator);
            p.set_fraction(fraction);
            p.set_read_at(read_at_ms);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            user_state_result::State(s) => Ok(s?.get_played()),
            user_state_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Sets where `id`, a film, episode or song, resumes for the signed-in
    /// user (051 FR-401), the position alone. 0 takes it off Continue
    /// watching or Continue listening, and the answer's `removal` names what
    /// that cleared. An Undo sends `removal.position_ms` with `undo` set to
    /// that removal; the server refuses it (`NotPermitted "moved_on"`) once
    /// the title was played or removed again since.
    pub async fn set_resume_position(
        &self,
        call: &CallInfo,
        id: ItemRef,
        position_ms: u64,
        undo: Option<ResumeRemoval>,
    ) -> Result<ResumeSet, ClientError> {
        let mut req = self.user_data.set_resume_position_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            p.set_position_ms(position_ms);
            if let Some(u) = undo {
                let mut w = p.init_undo();
                w.set_position_ms(u.position_ms);
                w.set_last_played_at(u.last_played_at);
                w.set_played(u.played);
                w.set_play_count(u.play_count);
            }
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            resume_set_result::Set(s) => {
                let s = s?;
                let removal = s.get_removal()?;
                Ok(ResumeSet {
                    position_ms: s.get_state()?.get_position_ms(),
                    removal: ResumeRemoval {
                        position_ms: removal.get_position_ms(),
                        last_played_at: removal.get_last_played_at(),
                        played: removal.get_played(),
                        play_count: removal.get_play_count(),
                    },
                })
            }
            resume_set_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    fn playlists_cap(&self) -> pharos_api::pharos_capnp::playlists::Client {
        self.session
            .playlists_request()
            .send()
            .pipeline
            .get_playlists()
    }

    /// The signed-in user's own playlists, by name (051 FR-404).
    /// The audio and subtitle languages the user's libraries hold, for the
    /// language settings (051 FR-405).
    pub async fn library_languages(
        &self,
        call: &CallInfo,
    ) -> Result<LibraryLanguages, ClientError> {
        use pharos_api::pharos_capnp::{language, languages_result};
        let mut req = self.library.languages_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        let read = |list: capnp::struct_list::Reader<'_, language::Owned>| {
            list.iter()
                .map(|l| {
                    Ok(HeldLanguage {
                        code: l.get_code()?.to_string()?,
                        name: l.get_name()?.to_string()?,
                    })
                })
                .collect::<Result<Vec<_>, capnp::Error>>()
        };
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            languages_result::Languages(l) => {
                let l = l?;
                Ok(LibraryLanguages {
                    audio: read(l.get_audio()?)?,
                    subtitle: read(l.get_subtitle()?)?,
                    description: read(l.get_description()?)?,
                })
            }
            languages_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    pub async fn playlists(&self, call: &CallInfo) -> Result<Vec<PlaylistInfo>, ClientError> {
        let mut req = self.playlists_cap().list_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            playlists_result::Playlists(list) => Ok(list?
                .iter()
                .map(read_playlist_info)
                .collect::<Result<_, capnp::Error>>()?),
            playlists_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// A new playlist `name` holding `items` in order; an album adds its
    /// songs.
    pub async fn create_playlist(
        &self,
        call: &CallInfo,
        name: &str,
        items: &[ItemRef],
    ) -> Result<PlaylistInfo, ClientError> {
        let mut req = self.playlists_cap().create_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_name(name);
            let mut list = p.init_items(u32::try_from(items.len()).unwrap_or(u32::MAX));
            for (i, id) in (0..list.len()).zip(items) {
                set_item_ref(list.reborrow().get(i), *id);
            }
        }
        let reply = req.send().promise.await?;
        read_playlist_result(reply.get()?.get_result()?)
    }

    /// Playlist `id`'s entries the user may open, in order.
    pub async fn playlist_entries(
        &self,
        call: &CallInfo,
        id: &str,
    ) -> Result<Vec<PlaylistEntry>, ClientError> {
        let mut req = self.playlists_cap().entries_request();
        call.write(req.get().init_ctx());
        req.get().set_id(id);
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            playlist_entries_result::Entries(list) => Ok(list?
                .iter()
                .map(|e| {
                    Ok(PlaylistEntry {
                        entry_id: text(e.get_entry_id())?,
                        item: read_item(e.get_item()?)?,
                    })
                })
                .collect::<Result<_, capnp::Error>>()?),
            playlist_entries_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Adds `items` to the end of playlist `id`.
    pub async fn add_to_playlist(
        &self,
        call: &CallInfo,
        id: &str,
        items: &[ItemRef],
    ) -> Result<PlaylistInfo, ClientError> {
        let mut req = self.playlists_cap().add_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_id(id);
            let mut list = p.init_items(u32::try_from(items.len()).unwrap_or(u32::MAX));
            for (i, item) in (0..list.len()).zip(items) {
                set_item_ref(list.reborrow().get(i), *item);
            }
        }
        let reply = req.send().promise.await?;
        read_playlist_result(reply.get()?.get_result()?)
    }

    /// Takes entry `entry_id` out of playlist `id`.
    pub async fn remove_from_playlist(
        &self,
        call: &CallInfo,
        id: &str,
        entry_id: &str,
    ) -> Result<PlaylistInfo, ClientError> {
        let mut req = self.playlists_cap().remove_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_id(id);
            p.init_entry_ids(1).set(0, entry_id);
        }
        let reply = req.send().promise.await?;
        read_playlist_result(reply.get()?.get_result()?)
    }

    /// Moves entry `entry_id` of playlist `id` to `index`.
    pub async fn move_playlist_entry(
        &self,
        call: &CallInfo,
        id: &str,
        entry_id: &str,
        index: u32,
    ) -> Result<PlaylistInfo, ClientError> {
        let mut req = self.playlists_cap().move_entry_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_id(id);
            p.set_entry_id(entry_id);
            p.set_index(index);
        }
        let reply = req.send().promise.await?;
        read_playlist_result(reply.get()?.get_result()?)
    }

    /// Deletes playlist `id`.
    pub async fn delete_playlist(&self, call: &CallInfo, id: &str) -> Result<(), ClientError> {
        let mut req = self.playlists_cap().delete_request();
        call.write(req.get().init_ctx());
        req.get().set_id(id);
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            done::Ok(()) => Ok(()),
            done::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Sends a place played from a download while the server could not be
    /// told (spec 051 FR-102, ADR-0167): `at_ms` is when it was played, unix
    /// milliseconds on this device's clock. The server keeps it only when it
    /// is newer than the item's last play it holds and answers what it did.
    /// `record_id` is the record's own id, the same on every send of it
    /// ([`crate::offline_progress::PendingPlay::record_id`]), so a retry the
    /// server already stored is answered `Repeat` and not stored twice (a
    /// server older than schema 62 ignores it). A server older than schema
    /// 54 answers unimplemented.
    pub async fn record_progress(
        &self,
        call: &CallInfo,
        id: ItemRef,
        position_ms: u64,
        finished: bool,
        at_ms: i64,
        record_id: u64,
    ) -> Result<crate::offline_progress::Verdict, ClientError> {
        use crate::offline_progress::Verdict;
        use pharos_api::pharos_capnp::{recorded_progress_result, ProgressVerdict as W};
        let mut req = self.user_data.record_progress_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            p.set_position_ms(position_ms);
            p.set_finished(finished);
            p.set_at(at_ms);
            p.set_record_id(record_id);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            recorded_progress_result::Recorded(r) => {
                Ok(match r?.get_verdict().map_err(capnp::Error::from)? {
                    W::Kept => Verdict::Kept,
                    W::Finished => Verdict::Finished,
                    W::Older => Verdict::Older,
                    W::Repeat => Verdict::Repeat,
                    W::BelowMinimum => Verdict::BelowMinimum,
                })
            }
            recorded_progress_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// The signed-in user's annotations on `id`, a book or an audiobook
    /// track, oldest first. Never another user's.
    pub async fn annotations(
        &self,
        call: &CallInfo,
        id: ItemRef,
    ) -> Result<Vec<Annotation>, ClientError> {
        let mut req = self.user_data.annotations_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            annotations_result::Annotations(list) => Ok(list?
                .iter()
                .map(read_annotation)
                .collect::<Result<_, _>>()?),
            annotations_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Adds `new` to `id` for the signed-in user and answers it as stored.
    /// The server refuses a locator, end locator or quote over 1024 bytes, a
    /// note over 4096 (limits named `*_bytes`) and a 2001st on one item
    /// (`annotations_per_item`).
    pub async fn add_annotation(
        &self,
        call: &CallInfo,
        id: ItemRef,
        new: &NewAnnotation,
    ) -> Result<Annotation, ClientError> {
        let mut req = self.user_data.add_annotation_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            write_new_annotation(p.init_annotation(), new);
        }
        let reply = req.send().promise.await?;
        read_annotation_result(reply.get()?.get_result()?)
    }

    /// Replaces the note on the signed-in user's annotation `annotation_id`;
    /// an empty note clears it. An id they hold none by answers notFound.
    pub async fn edit_annotation(
        &self,
        call: &CallInfo,
        annotation_id: u64,
        note: &str,
    ) -> Result<Annotation, ClientError> {
        let mut req = self.user_data.edit_annotation_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_annotation_id(annotation_id);
            p.set_note(note);
        }
        let reply = req.send().promise.await?;
        read_annotation_result(reply.get()?.get_result()?)
    }

    /// Removes the signed-in user's annotation `annotation_id`.
    pub async fn remove_annotation(
        &self,
        call: &CallInfo,
        annotation_id: u64,
    ) -> Result<(), ClientError> {
        let mut req = self.user_data.remove_annotation_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_annotation_id(annotation_id);
        }
        let reply = req.send().promise.await?;
        crate::read_done(reply.get()?.get_result()?)
    }

    /// Marks `id` one of the signed-in user's favourites (`true`) or not; a
    /// series or season marks every episode in it. Answers whether it is now
    /// a favourite.
    pub async fn set_favorite(
        &self,
        call: &CallInfo,
        id: ItemRef,
        favorite: bool,
    ) -> Result<bool, ClientError> {
        let mut req = self.user_data.set_favorite_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            p.set_favorite(favorite);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            user_state_result::State(s) => Ok(s?.get_favorite()),
            user_state_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// `limit` of the signed-in user's favourites of one `kind` from `start`,
    /// across every library, by name. A series counts while every episode
    /// in it is a favourite, which is what marking the series writes.
    pub async fn favorites(
        &self,
        call: &CallInfo,
        kind: ItemKind,
        start: u32,
        limit: u32,
    ) -> Result<Page, ClientError> {
        let Some(kind) = wire_kind(kind) else {
            return Ok(Page::default());
        };
        let mut req = self.library.query_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            let mut q = p.init_q();
            q.reborrow().init_kinds(1).set(0, kind);
            q.set_sort_by("SortName");
            q.reborrow().init_filters(1).set(0, "IsFavorite");
            q.set_start(start);
            q.set_limit(limit);
        }
        let reply = req.send().promise.await?;
        read_page(reply.get()?.get_result()?)
    }

    /// Who is signed in.
    pub async fn me(&self, call: &CallInfo) -> Result<Me, ClientError> {
        let mut req = self.session.me_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            me_result::Me(me) => {
                let me = me?;
                let id: String = me
                    .get_id()?
                    .get_uuid()?
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let tag = text(me.get_avatar_tag())?;
                let avatar_url =
                    (!tag.is_empty()).then(|| format!("/UserImage?userId={id}&tag={tag}"));
                Ok(Me {
                    id,
                    name: text(me.get_name())?,
                    is_admin: me.get_is_admin(),
                    avatar_url,
                })
            }
            me_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Watch together: the session's `Group`.
    pub fn group(&self) -> &NativeGroup {
        &self.group
    }

    /// Changes the signed-in user's password. The server checks `current`
    /// and signs the user's other sessions out; this one stays signed in.
    pub async fn change_password(
        &self,
        call: &CallInfo,
        current: &str,
        new: &str,
    ) -> Result<(), ClientError> {
        let mut req = self.session.change_password_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_current(current);
            p.set_new(new);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            done::Ok(()) => Ok(()),
            done::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Approves a Quick Connect code shown on another device, which then
    /// signs in as the signed-in user.
    pub async fn quick_connect_authorize(
        &self,
        call: &CallInfo,
        code: &str,
    ) -> Result<(), ClientError> {
        let mut req = self.session.quick_connect_authorize_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_code(code);
        }
        let reply = req.send().promise.await?;
        crate::read_done(reply.get()?.get_result()?)
    }

    /// Sets the signed-in user's avatar from a picture's bytes; answers the
    /// new tag.
    pub async fn set_avatar(&self, call: &CallInfo, image: &[u8]) -> Result<String, ClientError> {
        let mut req = self.session.set_avatar_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_image(image);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            avatar_result::Tag(tag) => Ok(text(tag)?),
            avatar_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// A narrow token for loading images and media in a player that cannot
    /// send the device token or a cookie (ADR-0058): put it in the URL as
    /// `api_key`. It reaches only item images and streams, and stops working
    /// at `expires_at_ms`; ask again before then.
    pub async fn media_token(&self, call: &CallInfo) -> Result<MediaToken, ClientError> {
        let mut req = self.session.media_token_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            media_token_result::Token(t) => {
                let t = t?;
                Ok(MediaToken {
                    token: text(t.get_token())?,
                    expires_at_ms: t.get_expires_at_ms(),
                })
            }
            media_token_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// A short-lived Full token for the Manage pages, which call the admin
    /// endpoints of the Jellyfin API with it as `X-Emby-Token` (ADR-0082).
    /// Admins only: anyone else is refused `notPermitted`. It stops working
    /// at `expires_at_ms` or when this session ends; ask again before then.
    pub async fn manage_token(&self, call: &CallInfo) -> Result<MediaToken, ClientError> {
        let mut req = self.session.manage_token_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            media_token_result::Token(t) => {
                let t = t?;
                Ok(MediaToken {
                    token: text(t.get_token())?,
                    expires_at_ms: t.get_expires_at_ms(),
                })
            }
            media_token_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// The devices the signed-in user is signed in on (T130).
    pub async fn my_devices(&self, call: &CallInfo) -> Result<Vec<MyDevice>, ClientError> {
        let mut req = self.session.my_devices_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            my_devices_result::Devices(list) => {
                let mut out = Vec::new();
                for d in list?.iter() {
                    let mut converted_audio = Vec::new();
                    for c in d.get_converted_audio()?.iter() {
                        converted_audio.push(text(c)?);
                    }
                    out.push(MyDevice {
                        id: text(d.get_id())?,
                        name: text(d.get_name())?,
                        current: d.get_current(),
                        converted_audio,
                        app: text(d.get_app())?,
                        last_used_at_ms: d.get_last_used_at_ms(),
                    });
                }
                Ok(out)
            }
            my_devices_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Sets the sound formats `device_id`, one the signed-in user is signed
    /// in on, is sent converted; empty clears it (T130).
    pub async fn set_device_converted_audio(
        &self,
        call: &CallInfo,
        device_id: &str,
        codecs: &[String],
    ) -> Result<(), ClientError> {
        let mut req = self.session.set_device_converted_audio_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_device_id(device_id);
            let len = u32::try_from(codecs.len()).unwrap_or(u32::MAX);
            let mut list = p.init_codecs(len);
            for (i, c) in codecs.iter().enumerate().take(len as usize) {
                list.set(i as u32, c.as_str());
            }
        }
        let reply = req.send().promise.await?;
        crate::read_done(reply.get()?.get_result()?)
    }

    /// Signs the user out of another of their devices at once (051
    /// FR-802): `notFound` when they hold no sign-in there, `notPermitted`
    /// for this device.
    pub async fn sign_out_device(
        &self,
        call: &CallInfo,
        device_id: &str,
    ) -> Result<(), ClientError> {
        let mut req = self.session.sign_out_device_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_device_id(device_id);
        }
        let reply = req.send().promise.await?;
        crate::read_done(reply.get()?.get_result()?)
    }

    /// Signs the user out of every device but this one (051 FR-802);
    /// answers how many went.
    pub async fn sign_out_other_devices(&self, call: &CallInfo) -> Result<u32, ClientError> {
        let mut req = self.session.sign_out_other_devices_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            signed_out_result::Count(n) => Ok(n),
            signed_out_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// The signed-in user's live e-reader passwords, newest first (045).
    pub async fn reader_passwords(
        &self,
        call: &CallInfo,
    ) -> Result<Vec<ReaderPassword>, ClientError> {
        let mut req = self.session.reader_passwords_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            reader_passwords_result::Passwords(list) => list?.iter().map(reader_password).collect(),
            reader_passwords_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Makes an e-reader password labelled `label` (045).
    pub async fn create_reader_password(
        &self,
        call: &CallInfo,
        label: &str,
    ) -> Result<CreatedReaderPassword, ClientError> {
        let mut req = self.session.create_reader_password_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_label(label);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            created_reader_password_result::Created(c) => {
                let c = c?;
                Ok(CreatedReaderPassword {
                    listed: reader_password(c.get_listed()?)?,
                    password: text(c.get_password())?,
                    opds_path: text(c.get_opds_path())?,
                })
            }
            created_reader_password_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Revokes the signed-in user's e-reader password `id` (045).
    pub async fn revoke_reader_password(
        &self,
        call: &CallInfo,
        id: &str,
    ) -> Result<(), ClientError> {
        let mut req = self.session.revoke_reader_password_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_id(id);
        }
        let reply = req.send().promise.await?;
        crate::read_done(reply.get()?.get_result()?)
    }

    /// Removes the signed-in user's avatar.
    pub async fn remove_avatar(&self, call: &CallInfo) -> Result<(), ClientError> {
        let mut req = self.session.remove_avatar_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            done::Ok(()) => Ok(()),
            done::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// The signed-in user's stored value for `key`, `None` when never set.
    pub async fn pref(&self, call: &CallInfo, key: &str) -> Result<Option<Vec<u8>>, ClientError> {
        let mut req = self.prefs.get_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_key(key);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            pref_result::Value(v) => Ok(Some(v?.to_vec())),
            pref_result::NotSet(()) => Ok(None),
            pref_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Stores `value` under `key` for the signed-in user.
    pub async fn set_pref(
        &self,
        call: &CallInfo,
        key: &str,
        value: &[u8],
    ) -> Result<(), ClientError> {
        let mut req = self.prefs.set_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_key(key);
            p.set_value(value);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            done::Ok(()) => Ok(()),
            done::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Sends `events` as one batch. The server logs and counts each one; a
    /// refusal (too many, or too fast) comes back as the error.
    pub async fn submit_events(
        &self,
        call: &CallInfo,
        events: &[ClientEvent],
    ) -> Result<(), ClientError> {
        let mut req = self.telemetry.submit_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            let mut list = p.reborrow().init_events(count(events.len()));
            for (i, event) in events.iter().enumerate() {
                let mut out = list.reborrow().get(count(i));
                out.set_kind(event.kind);
                out.set_level(event.level);
                out.set_route(&event.route);
                let mut fields = out.init_fields(count(event.fields.len()));
                for (j, (key, value)) in event.fields.iter().enumerate() {
                    let mut f = fields.reborrow().get(count(j));
                    f.set_key(key);
                    f.set_value(value);
                }
            }
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            done::Ok(()) => Ok(()),
            done::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Sends a "Report a problem": the user's `note` and the `bundle` JSON
    /// object the user was shown. Returns the report's id. Since schema 35.
    pub async fn report_problem(
        &self,
        call: &CallInfo,
        note: &str,
        bundle: &[u8],
    ) -> Result<String, ClientError> {
        let mut req = self.telemetry.report_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_note(note);
            p.set_bundle(bundle);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            report_result::ReportId(id) => Ok(text(id)?),
            report_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// The signed-in user's stored reports, newest first; with `everyone`
    /// (admins only) every user's.
    pub async fn list_reports(
        &self,
        call: &CallInfo,
        everyone: bool,
    ) -> Result<Vec<ReportSummary>, ClientError> {
        let mut req = self.telemetry.list_reports_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_everyone(everyone);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            report_list_result::Reports(rows) => rows?
                .iter()
                .map(|r| {
                    Ok(ReportSummary {
                        id: text(r.get_id())?,
                        received_wall_ms: r.get_received_wall_ms(),
                        user_name: text(r.get_user_name())?,
                        note: text(r.get_note())?,
                        bytes: r.get_bytes(),
                    })
                })
                .collect::<Result<_, capnp::Error>>()
                .map_err(ClientError::from),
            report_list_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// One stored report's JSON document.
    pub async fn get_report(&self, call: &CallInfo, id: &str) -> Result<Vec<u8>, ClientError> {
        let mut req = self.telemetry.get_report_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_id(id);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            report_document_result::Document(d) => Ok(d?.to_vec()),
            report_document_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    /// Deletes one stored report.
    pub async fn delete_report(&self, call: &CallInfo, id: &str) -> Result<(), ClientError> {
        let mut req = self.telemetry.delete_report_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_id(id);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            done::Ok(()) => Ok(()),
            done::Error(e) => Err(ClientError::from_api(e?)),
        }
    }
}

impl NativeApi {
    /// One `negotiate` call; `resumes` names the play session a renewal's
    /// stream already uses (empty: none).
    async fn negotiate(
        &self,
        call: &CallInfo,
        id: ItemRef,
        version: &str,
        caps: &Capabilities,
        picks: TrackPicks,
        resumes: &str,
    ) -> Result<(Decision, NativeGrant), ClientError> {
        let mut req = self.playback.negotiate_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            set_caps(p.reborrow().init_caps(), caps);
            set_choice(p.reborrow().init_audio(), picks.audio);
            set_choice(p.reborrow().init_subtitle(), picks.subtitle);
            p.set_version(version);
            if !resumes.is_empty() {
                p.init_resumes().set_value(resumes);
            }
        }
        let reply = req.send().promise.await?;
        let grant = match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            negotiate_result::Grant(grant) => grant?,
            negotiate_result::Error(e) => return Err(ClientError::from_api(e?)),
        };
        let mut req = grant.decision_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        let decision = match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            decision_result::Decision(d) => {
                let d = d?;
                Decision {
                    method: text(d.get_method())?,
                    direct_play_block: text(d.get_direct_play_block())?,
                    downgrade: text(d.get_downgrade())?,
                    stream_url: text(d.get_stream_url())?,
                    play_session: text(d.get_play_session()?.get_value())?,
                    audio: read_opt_u32(d.get_audio()?)?,
                    subtitle: read_opt_u32(d.get_subtitle()?)?,
                }
            }
            decision_result::Error(e) => return Err(ClientError::from_api(e?)),
        };
        Ok((decision, NativeGrant(grant)))
    }
}

impl PharosApi for NativeApi {
    type Playing = NativeGrant;

    async fn home(&self, call: &CallInfo) -> Result<Home, ClientError> {
        let mut req = self.library.home_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_latest_per_view(HOME_RAIL_LEN);
            p.set_resume_limit(HOME_RAIL_LEN);
            p.set_next_up_limit(HOME_RAIL_LEN);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            home_result::Home(home) => {
                let home = home?;
                let rails = home
                    .get_rails()?
                    .iter()
                    .map(|rail| {
                        Ok(HomeRail {
                            library: read_item(rail.get_view()?)?,
                            latest: read_items(rail.get_latest()?)?,
                        })
                    })
                    .collect::<Result<_, capnp::Error>>()?;
                Ok(Home {
                    rails,
                    resume: read_items(home.get_resume()?)?,
                    listening: read_items(home.get_listening()?)?,
                    reading: read_items(home.get_reading()?)?,
                    next_up: read_items(home.get_next_up()?)?,
                })
            }
            home_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    async fn query(
        &self,
        call: &CallInfo,
        listing: &Listing,
        start: u32,
        limit: u32,
    ) -> Result<Page, ClientError> {
        let mut req = self.library.query_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            let mut q = p.init_q();
            write_listing(q.reborrow(), listing);
            q.set_start(start);
            q.set_limit(limit);
        }
        let reply = req.send().promise.await?;
        read_page(reply.get()?.get_result()?)
    }

    async fn index(&self, call: &CallInfo, listing: &Listing) -> Result<ListIndex, ClientError> {
        let mut req = self.library.index_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            write_listing(p.init_q(), listing);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            index_result::Index(index) => {
                let index = index?;
                let letters = index
                    .get_letters()?
                    .iter()
                    .map(|l| Ok((text(l.get_letter())?, l.get_start())))
                    .filter(|l| !matches!(l, Ok((label, _)) if label.is_empty()))
                    .collect::<Result<_, capnp::Error>>()?;
                let genres = index
                    .get_genres()?
                    .iter()
                    .map(text)
                    .collect::<Result<_, capnp::Error>>()?;
                Ok(ListIndex { letters, genres })
            }
            index_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    async fn views(&self, call: &CallInfo) -> Result<Page, ClientError> {
        let mut req = self.library.views_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        read_page(reply.get()?.get_result()?)
    }

    async fn search(&self, call: &CallInfo, text: &str, limit: u32) -> Result<Page, ClientError> {
        let mut req = self.library.search_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_text(text);
            p.set_limit(limit);
        }
        let reply = req.send().promise.await?;
        read_page(reply.get()?.get_result()?)
    }

    async fn detail(&self, call: &CallInfo, id: ItemRef) -> Result<Detail, ClientError> {
        self.detail_version(call, id, "").await
    }

    async fn detail_version(
        &self,
        call: &CallInfo,
        id: ItemRef,
        version: &str,
    ) -> Result<Detail, ClientError> {
        let mut req = self.library.detail_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            p.set_version(version);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            detail_result::Detail(d) => {
                let d = d?;
                Ok(Detail {
                    item: read_item(d.get_summary()?)?,
                    overview: text(d.get_overview())?,
                    genres: d
                        .get_genres()?
                        .iter()
                        .map(text)
                        .collect::<Result<_, capnp::Error>>()?,
                    chapters: d
                        .get_chapters()?
                        .iter()
                        .map(|c| {
                            Ok(Chapter {
                                name: text(c.get_name())?,
                                start_ms: c.get_start_ms(),
                            })
                        })
                        .collect::<Result<_, capnp::Error>>()?,
                    audio_tracks: read_tracks(d.get_audio_tracks()?)?,
                    subtitle_tracks: read_tracks(d.get_subtitle_tracks()?)?,
                    trickplay: d
                        .get_trickplay()?
                        .iter()
                        .map(|t| {
                            Ok(Trickplay {
                                width: t.get_width(),
                                height: t.get_height(),
                                interval_ms: t.get_interval_ms(),
                                thumb_count: t.get_thumb_count(),
                                tile_count: t.get_tile_count(),
                                grid: t.get_grid(),
                                tile_url: text(t.get_tile_url())?,
                            })
                        })
                        .collect::<Result<_, capnp::Error>>()?,
                    segments: d
                        .get_segments()?
                        .iter()
                        .filter_map(|s| {
                            // A segment kind newer than this build has no skip
                            // button to offer, so it is left out.
                            let kind = match s.get_kind().ok()? {
                                WireSegmentKind::Intro => SegmentKind::Intro,
                                WireSegmentKind::Outro => SegmentKind::Outro,
                                WireSegmentKind::Recap => SegmentKind::Recap,
                                WireSegmentKind::Preview => SegmentKind::Preview,
                                WireSegmentKind::Commercial => SegmentKind::Commercial,
                            };
                            Some(Segment {
                                kind,
                                start_ms: s.get_start_ms(),
                                end_ms: s.get_end_ms(),
                            })
                        })
                        .collect(),
                    fonts: d
                        .get_fonts()?
                        .iter()
                        .map(|f| {
                            Ok(Font {
                                index: f.get_index(),
                                filename: text(f.get_filename())?,
                                mime: text(f.get_mime())?,
                                url: text(f.get_url())?,
                            })
                        })
                        .collect::<Result<_, capnp::Error>>()?,
                    artists: d
                        .get_artists()?
                        .iter()
                        .map(text)
                        .collect::<Result<_, capnp::Error>>()?,
                    album: Some(text(d.get_album())?).filter(|a| !a.is_empty()),
                    cast: d
                        .get_cast()?
                        .iter()
                        .filter_map(|c| {
                            let kind = read_credit_kind(c.get_kind())?;
                            Some((|| -> Result<Credit, capnp::Error> {
                                Ok(Credit {
                                    name: text(c.get_name())?,
                                    character: text(c.get_character())?,
                                    kind,
                                    image_url: Some(text(c.get_image_url())?)
                                        .filter(|u| !u.is_empty()),
                                    person: if c.has_person_id() {
                                        Some(read_item_ref(c.get_person_id()?)?)
                                    } else {
                                        None
                                    },
                                })
                            })())
                        })
                        .collect::<Result<_, capnp::Error>>()?,
                    versions: d
                        .get_versions()?
                        .iter()
                        .map(read_version)
                        .collect::<Result<_, capnp::Error>>()?,
                    damage: read_damage(d.get_damage()?)?,
                    book: read_book(&d)?,
                    read_position: read_read_position(d.get_summary()?.get_user_state()?)?,
                    extras: d
                        .get_extras()?
                        .iter()
                        .map(|e| {
                            Ok(Extra {
                                item: read_item(e.get_summary()?)?,
                                // A kind a newer server added reads as Other.
                                kind: e
                                    .get_kind()
                                    .map(ExtraKind::from_wire)
                                    .unwrap_or(ExtraKind::Other),
                            })
                        })
                        .collect::<Result<_, capnp::Error>>()?,
                })
            }
            detail_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    async fn person(&self, call: &CallInfo, id: ItemRef) -> Result<PersonPage, ClientError> {
        use pharos_api::pharos_capnp::{person_credit, person_result};
        // A credit kind newer than this build still lists the item: being on
        // the page matters more than the label.
        fn appearance(a: person_credit::Reader<'_>) -> Result<Appearance, capnp::Error> {
            Ok(Appearance {
                item: read_item(a.get_item()?)?,
                character: text(a.get_character())?,
                kind: read_credit_kind(a.get_kind()).unwrap_or_default(),
            })
        }
        let mut req = self.library.person_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.init_id(), id);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            person_result::Person(p) => {
                let p = p?;
                Ok(PersonPage {
                    id: Some(read_item_ref(p.get_id()?)?),
                    name: text(p.get_name())?,
                    image_url: Some(text(p.get_image_url())?).filter(|u| !u.is_empty()),
                    biography: known(p.get_biography())?,
                    birth_date: known(p.get_birth_date())?,
                    death_date: known(p.get_death_date())?,
                    birth_place: known(p.get_birth_place())?,
                    imdb_id: known(p.get_imdb_id())?,
                    wikidata_id: known(p.get_wikidata_id())?,
                    films: p
                        .get_films()?
                        .iter()
                        .map(appearance)
                        .collect::<Result<_, capnp::Error>>()?,
                    shows: p
                        .get_shows()?
                        .iter()
                        .map(|s| {
                            Ok(ShowAppearances {
                                series: read_item(s.get_series()?)?,
                                characters: s.get_characters()?.iter().map(text).collect::<Result<
                                    _,
                                    capnp::Error,
                                >>(
                                )?,
                                episodes: s
                                    .get_episodes()?
                                    .iter()
                                    .map(appearance)
                                    .collect::<Result<_, capnp::Error>>()?,
                            })
                        })
                        .collect::<Result<_, capnp::Error>>()?,
                })
            }
            person_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    async fn subtitle_timing(
        &self,
        call: &CallInfo,
        id: ItemRef,
    ) -> Result<Vec<(u32, TrackTiming)>, ClientError> {
        use pharos_api::pharos_capnp::timing_result;
        let mut req = self.library.subtitle_timing_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            timing_result::Tracks(list) => list?
                .iter()
                .map(|t| Ok((t.get_index(), read_timing(t.get_timing()?)?)))
                .collect::<Result<_, capnp::Error>>()
                .map_err(ClientError::from),
            timing_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    async fn lyrics(
        &self,
        call: &CallInfo,
        id: ItemRef,
        want_words: bool,
    ) -> Result<Lyrics, ClientError> {
        let mut req = self.library.lyrics_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            p.set_want_words(want_words);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            lyrics_result::Lyrics(l) => Ok(read_lyrics(l?)?),
            lyrics_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    async fn flag_lyrics(
        &self,
        call: &CallInfo,
        id: ItemRef,
        reason: LyricsFlagReason,
    ) -> Result<(), ClientError> {
        let mut req = self.library.flag_lyrics_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            p.set_reason(match reason {
                LyricsFlagReason::WrongSong => WireFlagReason::WrongSong,
                LyricsFlagReason::OutOfTime => WireFlagReason::OutOfTime,
            });
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            done::Ok(()) => Ok(()),
            done::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    async fn mix(
        &self,
        call: &CallInfo,
        spec: &crate::mix::MixSpec,
        recent: &[ItemRef],
        count: u32,
    ) -> Result<crate::mix::MixBatch, ClientError> {
        use pharos_api::pharos_capnp::mix_result;
        let mut req = self.library.mix_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            crate::mix::write_spec(p.reborrow().init_spec(), spec);
            let mut ids = p
                .reborrow()
                .init_recent(u32::try_from(recent.len()).unwrap_or(u32::MAX));
            for (i, id) in (0..ids.len()).zip(recent) {
                set_item_ref(ids.reborrow().get(i), *id);
            }
            p.set_count(count);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            mix_result::Batch(b) => Ok(crate::mix::read_batch(b?)?),
            mix_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }

    async fn play(
        &self,
        call: &CallInfo,
        id: ItemRef,
        version: &str,
        caps: &Capabilities,
        picks: TrackPicks,
    ) -> Result<(Decision, NativeGrant), ClientError> {
        self.negotiate(call, id, version, caps, picks, "").await
    }

    async fn renew(
        &self,
        call: &CallInfo,
        id: ItemRef,
        version: &str,
        caps: &Capabilities,
        picks: TrackPicks,
        resumes: &str,
    ) -> Result<(Decision, NativeGrant), ClientError> {
        self.negotiate(call, id, version, caps, picks, resumes)
            .await
    }

    async fn start_tracks(
        &self,
        call: &CallInfo,
        id: ItemRef,
        caps: &Capabilities,
    ) -> Result<StartTracks, ClientError> {
        let mut req = self.playback.start_tracks_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            set_item_ref(p.reborrow().init_id(), id);
            set_caps(p.reborrow().init_caps(), caps);
        }
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            start_tracks_result::Tracks(t) => {
                let t = t?;
                Ok(StartTracks {
                    audio: read_opt_u32(t.get_audio()?)?,
                    subtitle: read_opt_u32(t.get_subtitle()?)?,
                })
            }
            start_tracks_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }
}

fn set_caps(mut c: capabilities::Builder<'_>, caps: &Capabilities) {
    set_texts(
        c.reborrow().init_video_codecs(len(&caps.video_codecs)),
        &caps.video_codecs,
    );
    set_texts(
        c.reborrow().init_audio_codecs(len(&caps.audio_codecs)),
        &caps.audio_codecs,
    );
    set_texts(
        c.reborrow().init_containers(len(&caps.containers)),
        &caps.containers,
    );
    c.set_max_bitrate(caps.max_bitrate);
    c.set_hdr(caps.hdr);
    set_texts(
        c.reborrow()
            .init_image_subtitles(len(&caps.image_subtitles)),
        &caps.image_subtitles,
    );
    c.set_copy_surface(caps.copy_surface);
}

/// Items per home rail: a screen's width of posters and some to scroll.
const HOME_RAIL_LEN: u32 = 24;

/// A [`PlaybackGrant`] over the native `PlaybackGrant` capability.
#[derive(Clone)]
pub struct NativeGrant(playback_grant::Client);

impl PlaybackGrant for NativeGrant {
    async fn report(
        &self,
        call: &CallInfo,
        position_ms: u64,
        paused: bool,
        playing: TrackPicks,
    ) -> Result<(), ClientError> {
        let mut req = self.0.report_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_position_ms(position_ms);
            p.set_paused(paused);
            set_choice(p.reborrow().init_audio(), playing.audio);
            set_choice(p.init_subtitle(), playing.subtitle);
        }
        let reply = req.send().promise.await?;
        crate::read_done(reply.get()?.get_result()?)
    }

    async fn stop(&self, call: &CallInfo, position_ms: u64) -> Result<(), ClientError> {
        let mut req = self.0.stop_request();
        {
            let mut p = req.get();
            call.write(p.reborrow().init_ctx());
            p.set_position_ms(position_ms);
        }
        let reply = req.send().promise.await?;
        crate::read_done(reply.get()?.get_result()?)
    }

    async fn queue_hint(&self, call: &CallInfo) -> Result<QueueHint, ClientError> {
        use pharos_api::pharos_capnp::queue_hint_result;
        let mut req = self.0.queue_hint_request();
        call.write(req.get().init_ctx());
        let reply = req.send().promise.await?;
        match reply
            .get()?
            .get_result()?
            .which()
            .map_err(capnp::Error::from)?
        {
            queue_hint_result::Hint(h) => {
                let h = h?;
                Ok(QueueHint {
                    queued: h.get_queued(),
                    waited_ms: h.get_waited_ms(),
                    others_queued: h.get_others_queued(),
                    busy: h.get_busy(),
                })
            }
            queue_hint_result::Error(e) => Err(ClientError::from_api(e?)),
        }
    }
}

fn set_choice(mut out: stream_choice::Builder<'_>, choice: TrackChoice) {
    match choice {
        TrackChoice::Default => out.set_default(()),
        TrackChoice::Off => out.set_none(()),
        TrackChoice::Index(i) => out.set_index(i),
    }
}

fn read_tracks(
    list: capnp::struct_list::Reader<'_, track::Owned>,
) -> Result<Vec<Track>, capnp::Error> {
    list.iter()
        .map(|t| {
            Ok(Track {
                index: t.get_index(),
                language: text(t.get_language())?,
                title: text(t.get_title())?,
                codec: text(t.get_codec())?,
                is_default: t.get_is_default(),
                is_forced: t.get_is_forced(),
                is_hearing_impaired: t.get_is_hearing_impaired(),
                channels: t.get_channels(),
                vtt_url: match read_delivery(t.get_delivery()) {
                    SubtitleDelivery::External => Some(text(t.get_url())?),
                    SubtitleDelivery::Burn | SubtitleDelivery::Image => None,
                },
                images_url: match read_delivery(t.get_delivery()) {
                    SubtitleDelivery::Image => Some(text(t.get_url())?),
                    SubtitleDelivery::External | SubtitleDelivery::Burn => None,
                },
                styled_url: Some(text(t.get_styled_url())?).filter(|u| !u.is_empty()),
                timing: read_timing(t.get_timing()?)?,
            })
        })
        .collect()
}

/// A state newer than this build reads as `Unchecked`: the player keeps what
/// it has.
fn read_timing(
    t: pharos_api::pharos_capnp::track_timing::Reader<'_>,
) -> Result<TrackTiming, capnp::Error> {
    use pharos_api::pharos_capnp::TimingState as Wire;
    Ok(TrackTiming {
        state: match t.get_state() {
            Ok(Wire::Checking) => TimingState::Checking,
            Ok(Wire::Checked) => TimingState::Checked,
            Ok(Wire::Retimed) => TimingState::Retimed,
            Ok(Wire::Unchecked) | Err(_) => TimingState::Unchecked,
        },
        generation: text(t.get_generation())?,
    })
}

pub(crate) fn text(t: capnp::Result<capnp::text::Reader<'_>>) -> Result<String, capnp::Error> {
    Ok(t?.to_string()?)
}

/// `t`, or `None` when it is empty (unknown).
fn known(t: capnp::Result<capnp::text::Reader<'_>>) -> Result<Option<String>, capnp::Error> {
    Ok(Some(text(t)?).filter(|s| !s.is_empty()))
}

fn len(list: &[String]) -> u32 {
    count(list.len())
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn set_texts(mut out: capnp::text_list::Builder<'_>, values: &[String]) {
    for (i, v) in (0u32..).zip(values) {
        out.set(i, v.as_str());
    }
}

pub(crate) fn set_item_ref(mut out: item_id::Builder<'_>, id: ItemRef) {
    match id {
        ItemRef::Real(n) => out.set_real(n),
        ItemRef::Synth(n) => out.set_synth(n),
    }
}

pub(crate) fn read_item_ref(id: item_id::Reader<'_>) -> Result<ItemRef, capnp::Error> {
    Ok(match id.which()? {
        item_id::Real(n) => ItemRef::Real(n),
        item_id::Synth(n) => ItemRef::Synth(n),
    })
}

/// The wire kind for `kind`; `None` for a kind this client does not know.
fn wire_kind(kind: ItemKind) -> Option<Kind> {
    Some(match kind {
        ItemKind::Movie => Kind::Movie,
        ItemKind::Episode => Kind::Episode,
        ItemKind::Audio => Kind::Audio,
        ItemKind::Book => Kind::Book,
        ItemKind::Series => Kind::Series,
        ItemKind::Season => Kind::Season,
        ItemKind::Album => Kind::Album,
        ItemKind::Artist => Kind::Artist,
        ItemKind::Person => Kind::Person,
        ItemKind::Collection => Kind::Collection,
        ItemKind::Playlist => Kind::Playlist,
        ItemKind::Channel => Kind::Channel,
        ItemKind::Library => Kind::Library,
        ItemKind::Other => return None,
    })
}

/// A delivery newer than this build is one it cannot draw, so it reads as
/// `burn`, the server-drawn fallback, rather than failing the whole detail.
fn read_delivery(delivery: Result<SubtitleDelivery, capnp::NotInSchema>) -> SubtitleDelivery {
    delivery.unwrap_or(SubtitleDelivery::Burn)
}

fn read_library_kind(kind: Result<WireLibraryKind, capnp::NotInSchema>) -> LibraryKind {
    match kind {
        Ok(WireLibraryKind::Movies) => LibraryKind::Movies,
        Ok(WireLibraryKind::TvShows) => LibraryKind::TvShows,
        Ok(WireLibraryKind::Music) => LibraryKind::Music,
        Ok(WireLibraryKind::Books) => LibraryKind::Books,
        Ok(WireLibraryKind::Mixed) | Err(_) => LibraryKind::Mixed,
    }
}

/// A credit kind newer than this build has no row to show it in, so the
/// credit is left out rather than failing the whole detail.
fn read_credit_kind(kind: Result<WireCreditKind, capnp::NotInSchema>) -> Option<CreditKind> {
    match kind.ok()? {
        WireCreditKind::Actor => Some(CreditKind::Actor),
        WireCreditKind::GuestStar => Some(CreditKind::GuestStar),
    }
}

fn read_kind(kind: Result<Kind, capnp::NotInSchema>) -> ItemKind {
    let Ok(kind) = kind else {
        return ItemKind::Other;
    };
    match kind {
        Kind::Movie => ItemKind::Movie,
        Kind::Episode => ItemKind::Episode,
        Kind::Audio => ItemKind::Audio,
        Kind::Book => ItemKind::Book,
        Kind::Series => ItemKind::Series,
        Kind::Season => ItemKind::Season,
        Kind::Album => ItemKind::Album,
        Kind::Artist => ItemKind::Artist,
        Kind::Person => ItemKind::Person,
        Kind::Collection => ItemKind::Collection,
        Kind::Playlist => ItemKind::Playlist,
        Kind::Channel => ItemKind::Channel,
        Kind::Library => ItemKind::Library,
    }
}

fn read_opt_u16(o: opt_u16::Reader<'_>) -> Result<Option<u16>, capnp::Error> {
    Ok(match o.which()? {
        opt_u16::Some(n) => Some(n),
        opt_u16::None(()) => None,
    })
}

fn read_lyrics(l: lyrics::Reader<'_>) -> Result<Lyrics, capnp::Error> {
    Ok(Lyrics {
        synced: l.get_synced(),
        lines: l
            .get_lines()?
            .iter()
            .map(|line| {
                Ok(LyricLine {
                    start_ms: line.get_start_ms(),
                    text: text(line.get_text())?,
                    words: line
                        .get_words()?
                        .iter()
                        .map(|w| LyricWord {
                            at: w.get_at(),
                            start_ms: w.get_start_ms(),
                        })
                        .collect(),
                })
            })
            .collect::<Result<_, capnp::Error>>()?,
        words_pending: l.get_words_pending(),
        words_eta_ms: read_opt_u32(l.get_words_eta_ms()?)?,
    })
}

fn read_opt_u32(o: opt_u32::Reader<'_>) -> Result<Option<u32>, capnp::Error> {
    Ok(match o.which()? {
        opt_u32::Some(n) => Some(n),
        opt_u32::None(()) => None,
    })
}

/// An `ItemsResult` as a [`Page`], or the API error it carries.
/// `listing` into a wire `ItemQuery`, leaving its page unset.
fn write_listing(mut q: item_query::Builder<'_>, listing: &Listing) {
    set_item_ref(q.reborrow().init_parent_id(), listing.parent);
    if let Some(kind) = listing.group.and_then(wire_kind) {
        q.reborrow().init_kinds(1).set(0, kind);
    }
    q.set_sort_by(&listing.sort_by);
    q.set_descending(listing.descending);
    q.set_genre(listing.genre.as_deref().unwrap_or_default());
    q.set_stereo(match listing.stereo {
        None => StereoFilter::Any,
        Some(true) => StereoFilter::Only3d,
        Some(false) => StereoFilter::Only2d,
    });
    q.set_collapse_collections(listing.collapse);
    q.set_unreadable(match listing.unreadable {
        Unreadable::Show => UnreadableFilter::Show,
        Unreadable::Hide => UnreadableFilter::Hide,
        Unreadable::Only => UnreadableFilter::Only,
    });
    let watched = listing.watched.map(Watched::filter);
    let mut filters = q.init_filters(u32::from(watched.is_some()));
    if let Some(watched) = watched {
        filters.set(0, watched);
    }
}

fn read_page(result: items_result::Reader<'_>) -> Result<Page, ClientError> {
    match result.which().map_err(capnp::Error::from)? {
        items_result::Page(page) => {
            let page = page?;
            Ok(Page {
                items: read_items(page.get_items()?)?,
                total: page.get_total(),
                start: page.get_start(),
            })
        }
        items_result::Error(e) => Err(ClientError::from_api(e?)),
    }
}

fn read_playlist_info(
    p: pharos_api::pharos_capnp::playlist_info::Reader<'_>,
) -> Result<PlaylistInfo, capnp::Error> {
    let art = if p.has_art() {
        Some(read_item(p.get_art()?)?)
    } else {
        None
    };
    Ok(PlaylistInfo {
        id: text(p.get_id())?,
        name: text(p.get_name())?,
        count: p.get_count(),
        art,
    })
}

fn read_playlist_result(
    r: pharos_api::pharos_capnp::playlist_result::Reader<'_>,
) -> Result<PlaylistInfo, ClientError> {
    match r.which().map_err(capnp::Error::from)? {
        playlist_result::Playlist(p) => Ok(read_playlist_info(p?)?),
        playlist_result::Error(e) => Err(ClientError::from_api(e?)),
    }
}

fn read_items(
    list: capnp::struct_list::Reader<'_, item_summary::Owned>,
) -> Result<Vec<Item>, capnp::Error> {
    list.iter().map(read_item).collect()
}

pub(crate) fn read_item(item: item_summary::Reader<'_>) -> Result<Item, capnp::Error> {
    let year = read_opt_u16(item.get_year()?)?;
    let image = item
        .get_images()?
        .iter()
        .next()
        .map(|i| text(i.get_url()))
        .transpose()?
        .filter(|u| !u.is_empty());
    let series_name = Some(text(item.get_series_name())?).filter(|s| !s.is_empty());
    let state = item.get_user_state()?;
    let kind = read_kind(item.get_kind());
    let parent = match item.has_parent_id() {
        true => Some(read_item_ref(item.get_parent_id()?)?),
        false => None,
    };
    Ok(Item {
        id: read_item_ref(item.get_id()?)?,
        kind,
        name: text(item.get_name())?,
        year,
        runtime_ms: item.get_runtime_ms(),
        image,
        played: state.get_played(),
        favorite: state.get_favorite(),
        position_ms: state.get_position_ms(),
        series_name,
        season: read_opt_u32(item.get_parent_index_number()?)?,
        episode: read_opt_u32(item.get_index_number()?)?,
        parent,
        library_kind: (kind == ItemKind::Library)
            .then(|| read_library_kind(item.get_library_kind())),
        imdb_rating: read_opt_u16(item.get_imdb_rating()?)?,
        critic_rating: read_opt_u16(item.get_critic_rating()?)?,
        artist: Some(text(item.get_artist())?).filter(|a| !a.is_empty()),
        stereo: read_stereo(item.get_stereo()),
        damaged: item.get_damaged(),
        new_children: item.get_new_children(),
        audiobook: item.get_audiobook(),
    })
}

/// An enum value this build does not know (a newer server's) reads as 2D.
fn read_stereo(stereo: Result<WireStereo, capnp::NotInSchema>) -> Option<Stereo> {
    match stereo.ok()? {
        WireStereo::None => None,
        WireStereo::HalfSideBySide => Some(Stereo::HalfSideBySide),
        WireStereo::FullSideBySide => Some(Stereo::FullSideBySide),
        WireStereo::HalfTopAndBottom => Some(Stereo::HalfTopAndBottom),
        WireStereo::FullTopAndBottom => Some(Stereo::FullTopAndBottom),
        WireStereo::Mvc => Some(Stereo::Mvc),
    }
}

fn read_book(
    d: &pharos_api::pharos_capnp::item_detail::Reader<'_>,
) -> Result<Option<Book>, capnp::Error> {
    if !d.has_book() {
        return Ok(None);
    }
    let b = d.get_book()?;
    // A format newer than this build reads as unreadable: no Read action.
    let format = match b.get_format() {
        Ok(WireBookFormat::Epub) => BookFormat::Epub,
        Ok(WireBookFormat::Pdf) => BookFormat::Pdf,
        Ok(WireBookFormat::Comic) => BookFormat::Comic,
        Ok(WireBookFormat::Unreadable) | Err(_) => BookFormat::Unreadable,
    };
    Ok(Some(Book {
        format,
        author: text(b.get_author())?,
        page_count: b.get_page_count(),
    }))
}

fn annotation_kind_to_wire(kind: AnnotationKind) -> WireAnnotationKind {
    match kind {
        AnnotationKind::Bookmark => WireAnnotationKind::Bookmark,
        AnnotationKind::Highlight => WireAnnotationKind::Highlight,
        AnnotationKind::Note => WireAnnotationKind::Note,
    }
}

fn write_new_annotation(mut out: new_annotation::Builder<'_>, new: &NewAnnotation) {
    out.set_kind(annotation_kind_to_wire(new.kind));
    match &new.place {
        AnnotationPlace::Locator(l) => out.reborrow().init_place().set_locator(l.as_str()),
        AnnotationPlace::TimeMs(ms) => out.reborrow().init_place().set_position_ms(*ms),
    }
    out.set_end_locator(new.end_locator.as_str());
    out.set_quote(new.quote.as_str());
    out.set_note(new.note.as_str());
}

fn read_annotation(a: annotation::Reader<'_>) -> Result<Annotation, capnp::Error> {
    let kind = match a.get_kind()? {
        WireAnnotationKind::Bookmark => AnnotationKind::Bookmark,
        WireAnnotationKind::Highlight => AnnotationKind::Highlight,
        WireAnnotationKind::Note => AnnotationKind::Note,
    };
    let place = match a.get_place().which()? {
        annotation::place::Locator(l) => AnnotationPlace::Locator(text(l)?),
        annotation::place::PositionMs(ms) => AnnotationPlace::TimeMs(ms),
    };
    Ok(Annotation {
        id: a.get_id(),
        item: read_item_ref(a.get_item()?)?,
        kind,
        place,
        end_locator: text(a.get_end_locator())?,
        quote: text(a.get_quote())?,
        note: text(a.get_note())?,
        created_at_ms: a.get_created_at_ms(),
        updated_at_ms: a.get_updated_at_ms(),
    })
}

fn read_annotation_result(
    result: annotation_result::Reader<'_>,
) -> Result<Annotation, ClientError> {
    match result.which().map_err(capnp::Error::from)? {
        annotation_result::Annotation(a) => Ok(read_annotation(a?)?),
        annotation_result::Error(e) => Err(ClientError::from_api(e?)),
    }
}

fn read_read_position(
    state: pharos_api::pharos_capnp::user_state::Reader<'_>,
) -> Result<Option<ReadPosition>, capnp::Error> {
    let locator = text(state.get_read_locator())?;
    Ok((!locator.is_empty()).then(|| ReadPosition {
        locator,
        fraction: state.get_read_fraction(),
        read_at_ms: state.get_read_at(),
    }))
}

fn read_damage(
    d: pharos_api::pharos_capnp::damage::Reader<'_>,
) -> Result<Option<Damage>, capnp::Error> {
    let verdict = text(d.get_verdict())?;
    if verdict.is_empty() {
        return Ok(None);
    }
    Ok(Some(Damage {
        verdict,
        reason: text(d.get_reason())?,
        ranges: d
            .get_ranges()?
            .iter()
            .map(|r| DamageSpan {
                start_ms: r.get_start_ms(),
                end_ms: r.get_end_ms(),
            })
            .collect(),
        checked_at: Some(d.get_checked_at()).filter(|t| *t > 0),
    }))
}

fn read_version(v: pharos_api::pharos_capnp::version::Reader<'_>) -> Result<Version, capnp::Error> {
    Ok(Version {
        id: text(v.get_id())?,
        name: text(v.get_name())?,
        stereo: read_stereo(v.get_stereo()),
        primary: v.get_primary(),
        width: v.get_width(),
        height: v.get_height(),
        video_codec: text(v.get_video_codec())?,
        hdr: text(v.get_hdr())?,
        audio: v
            .get_audio()?
            .iter()
            .map(|a| {
                Ok(VersionAudio {
                    language: text(a.get_language())?,
                    codec: text(a.get_codec())?,
                    channels: a.get_channels(),
                })
            })
            .collect::<Result<_, capnp::Error>>()?,
        size_bytes: v.get_size_bytes(),
        container: text(v.get_container())?,
        path: text(v.get_path())?,
        damaged: v.get_damaged(),
        duration_ms: v.get_duration_ms(),
        picture: (v.get_picture_width() > 0 && v.get_picture_height() > 0).then(|| PictureArea {
            x: v.get_picture_x(),
            y: v.get_picture_y(),
            width: v.get_picture_width(),
            height: v.get_picture_height(),
        }),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn lyrics_carry_the_words_eta_when_the_server_gave_one() {
        for eta in [Some(4_500), Some(0), None] {
            let mut message = capnp::message::Builder::new_default();
            {
                let mut l = message.init_root::<lyrics::Builder<'_>>();
                l.set_words_pending(true);
                if let Some(ms) = eta {
                    l.init_words_eta_ms().set_some(ms);
                }
            }
            let read = read_lyrics(message.get_root_as_reader().unwrap()).unwrap();
            assert!(read.words_pending);
            assert_eq!(read.words_eta_ms, eta);
        }
    }

    /// An older server never writes field 4, so its pointer reads null.
    #[test]
    fn lyrics_without_the_eta_field_read_it_as_none() {
        let mut message = capnp::message::Builder::new_default();
        message.init_root::<lyrics::Builder<'_>>().set_synced(true);
        let read = read_lyrics(message.get_root_as_reader().unwrap()).unwrap();
        assert!(read.synced);
        assert_eq!(read.words_eta_ms, None);
    }

    #[test]
    fn item_refs_round_trip_through_urls() {
        for id in [ItemRef::Real(0), ItemRef::Real(42), ItemRef::Synth(7)] {
            assert_eq!(id.to_string().parse::<ItemRef>().unwrap(), id);
        }
        assert_eq!(ItemRef::Synth(7).to_string(), "s7");
        for bad in ["", "s", "x1", "-1", "s-1", "1.5", "+42", "s+7", " 1"] {
            assert!(bad.parse::<ItemRef>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_a_playlist_url_is_hls() {
        let decision = |method: &str, url: &str| Decision {
            method: method.into(),
            direct_play_block: String::new(),
            downgrade: String::new(),
            stream_url: url.into(),
            play_session: String::new(),
            audio: None,
            subtitle: None,
        };
        assert!(decision("transcode", "/videos/1/master.m3u8?PlaySessionId=p").is_hls());
        assert!(!decision("direct_play", "/videos/1/stream?static=true").is_hls());
        assert!(!decision("", "/videos/1/stream?static=true&x=.m3u8").is_hls());
    }

    #[test]
    fn a_credit_kind_newer_than_the_client_is_left_out() {
        assert_eq!(read_credit_kind(Err(capnp::NotInSchema(9))), None);
        assert_eq!(
            read_credit_kind(Ok(WireCreditKind::GuestStar)),
            Some(CreditKind::GuestStar)
        );
    }

    #[test]
    fn a_kind_newer_than_the_client_reads_as_other() {
        assert_eq!(read_kind(Err(capnp::NotInSchema(99))), ItemKind::Other);
        assert_eq!(read_kind(Ok(Kind::Movie)), ItemKind::Movie);
    }

    /// B559 / V469: a track whose delivery is newer than this build reads
    /// whole, with neither URL, instead of failing the detail it is in.
    /// Disarm check: with `read_tracks` using `t.get_delivery()?`, the read
    /// fails with `NotInSchema(9)`.
    #[test]
    fn a_track_with_an_unknown_delivery_reads_with_no_subtitle_url() {
        let mut message = capnp::message::Builder::new_default();
        {
            let root: capnp::any_pointer::Builder<'_> = message.init_root();
            let mut list = root.initn_as::<capnp::struct_list::Builder<'_, track::Owned>>(1);
            let mut t = list.reborrow().get(0);
            t.set_index(7);
            t.set_url("/subtitles/7");
            t.set_delivery(SubtitleDelivery::Image);
        }
        let mut bytes = capnp::serialize::write_message_to_words(&message);
        // Segment table (8 bytes), list pointer, composite tag word, then the
        // element's data section: `delivery` is the u16 at data offset 3.
        let at = 8 + 8 + 8 + 3 * 2;
        assert_eq!(bytes[at..at + 2], [SubtitleDelivery::Image as u8, 0]);
        bytes[at] = 9;
        let reader = capnp::serialize::read_message_from_flat_slice(
            &mut bytes.as_slice(),
            capnp::message::ReaderOptions::new(),
        )
        .unwrap();
        let root: capnp::any_pointer::Reader<'_> = reader.get_root().unwrap();
        let tracks = read_tracks(root.get_as().unwrap()).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].index, 7);
        assert_eq!(
            (
                tracks[0].vtt_url.as_deref(),
                tracks[0].images_url.as_deref()
            ),
            (None, None)
        );
    }

    #[test]
    fn a_styled_url_reads_as_some_and_an_empty_one_as_none() {
        let mut message = capnp::message::Builder::new_default();
        {
            let root: capnp::any_pointer::Builder<'_> = message.init_root();
            let mut list = root.initn_as::<capnp::struct_list::Builder<'_, track::Owned>>(2);
            let mut t = list.reborrow().get(0);
            t.set_delivery(SubtitleDelivery::External);
            t.set_url("/videos/1/subtitles/2/stream.vtt");
            t.set_styled_url("/videos/1/subtitles/2/stream.ass");
            let mut plain = list.reborrow().get(1);
            plain.set_delivery(SubtitleDelivery::External);
            plain.set_url("/videos/1/subtitles/2/stream.vtt");
        }
        let reader = message
            .get_root_as_reader::<capnp::any_pointer::Reader<'_>>()
            .unwrap();
        let tracks = read_tracks(reader.get_as().unwrap()).unwrap();
        assert_eq!(
            tracks[0].styled_url.as_deref(),
            Some("/videos/1/subtitles/2/stream.ass")
        );
        assert_eq!(
            tracks[0].vtt_url.as_deref(),
            Some("/videos/1/subtitles/2/stream.vtt")
        );
        assert_eq!(tracks[1].styled_url, None);
    }

    #[test]
    fn a_track_reads_its_subtitle_check_state_and_generation() {
        use pharos_api::pharos_capnp::TimingState as Wire;
        let mut message = capnp::message::Builder::new_default();
        {
            let root: capnp::any_pointer::Builder<'_> = message.init_root();
            let mut list = root.initn_as::<capnp::struct_list::Builder<'_, track::Owned>>(2);
            let mut t = list.reborrow().get(0).init_timing();
            t.set_state(Wire::Retimed);
            t.set_generation("1.1700000100");
        }
        let reader = message
            .get_root_as_reader::<capnp::any_pointer::Reader<'_>>()
            .unwrap();
        let tracks = read_tracks(reader.get_as().unwrap()).unwrap();
        assert_eq!(tracks[0].timing.state, TimingState::Retimed);
        assert_eq!(tracks[0].timing.generation, "1.1700000100");
        // A track the server says nothing about is unchecked, never an error.
        assert_eq!(tracks[1].timing, TrackTiming::default());
    }

    #[test]
    fn a_subtitle_delivery_newer_than_the_client_reads_as_burn() {
        assert_eq!(
            read_delivery(Err(capnp::NotInSchema(9))),
            SubtitleDelivery::Burn
        );
        assert_eq!(
            read_delivery(Ok(SubtitleDelivery::Image)),
            SubtitleDelivery::Image
        );
    }
}
