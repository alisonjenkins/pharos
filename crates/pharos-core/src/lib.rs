//! pharos-core: domain traits at IO boundary (V12).
//! No IO impls here. Servers/adapters live in pharos-server and friends.

pub mod auth;
pub mod client_ids;
pub mod copy_plan;
pub mod ensemble;
pub mod fuzzy;
pub mod guest_pass;
pub mod language;
pub mod lyrics_text;
pub mod metadata_edit;
pub mod origin;
pub mod parental_rank;
pub mod reader_password;
pub mod secret;
pub mod segment_grid;
pub mod time;
pub mod video_3d;
pub mod video_range;

pub use segment_grid::{
    frame_snapped_start, segment_range, segment_seek_bias, SegmentGrid, SegmentIndex,
    SegmentWindow, SEGMENT_SECONDS,
};

pub use auth::{
    AccessSchedule, AdminCensus, AuthBackend, AuthError, AuthResult, AuthToken, FailedLogins,
    IssuedToken, Keep, ResolvedToken, Revoked, SessionRecord, TokenId, TokenRecord, TokenScope,
    TokenSelector, TokenStore, User, UserId, UserPolicy, UserRecord, UserStore,
    API_KEY_DEVICE_PREFIX, GUEST_SCOPE_PREFIX,
};
pub use client_ids::{ClientDeviceId, PlaySessionId};
pub use ensemble::ensemble_cast;
pub use guest_pass::{GuestPassId, GuestPassRecord, GuestPassStore};
pub use metadata_edit::{
    EditRejected, EditTarget, EditableField, LockedFields, MetadataEdit, MetadataEditStore,
};
pub use origin::{LocalPath, Origin, RemoteRef, RemoteRefError, REMOTE_SCHEME};
pub use reader_password::{
    format_reader_password, ReaderPassword, ReaderPasswordId, ReaderPasswordRecord,
    ReaderPasswordStore, TypedReaderPassword,
};
pub use secret::{secret_prefix, SecretString};
pub use video_3d::{Detect3DSource, ParseVideo3DFormatError, Video3DFormat};
pub use video_range::{ParseVideoRangeTypeError, VideoRangeType};

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub type MediaId = u64;

/// LIB-A6 — content fingerprint: a raw 8-byte digest of a file's bytes
/// (size + probed duration + head/tail content), computed by the scanner
/// (the hash itself is IO and lives in `pharos-scanner`, never here — V12).
/// Unlike the path-derived [`stable_id`](MediaItem::id), a fingerprint
/// survives a rename/move because it depends only on content, so the
/// scanner can recognise a moved file as the same item instead of
/// import-then-sweep churn. Persisted raw (no encoding) as a BLOB/BYTEA.
pub type Fingerprint = [u8; 8];

// Note: no `Eq` — `MediaMetadata` carries `f32` ratings (which are not
// `Eq`). `MediaItem` is only ever a HashMap *value* (keyed by MediaId),
// never a key, so `PartialEq` suffices for the round-trip assertions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaItem {
    pub id: MediaId,
    pub path: PathBuf,
    pub title: String,
    pub kind: MediaKind,
    /// Probed file/stream metadata persisted alongside the item.
    /// All fields optional — a probe failure or pre-ffprobe scan still
    /// yields a row, just with `MediaProbe::default()`. Jellyfin DTOs
    /// omit fields whose value is `None` so clients negotiate against
    /// reality, not a stub.
    pub probe: MediaProbe,
    /// 004-books — book-specific facts when kind == Book, `None` otherwise.
    /// A book's `probe` stays `MediaProbe::default()`: it is never handed to
    /// ffmpeg (FR-001) and offers nothing to play (FR-008).
    pub book: Option<BookMeta>,
    /// Show-hierarchy metadata when kind == Episode. None for
    /// Movie / Audio. Synthesised Series + Season DTOs derive their
    /// stable ids from `series_name` + `(series_name, season_number)`
    /// respectively (via `series_id_for` / `season_id_for`).
    pub series: Option<SeriesInfo>,
    /// Unix-seconds timestamp of the first time pharos saw this
    /// item. Set on initial INSERT; preserved by `ON CONFLICT` so
    /// rescans don't reset "added on" dates. `None` for rows
    /// imported before migration 0010.
    pub created_at: Option<i64>,
    /// LIB-C7/C8/C9 — descriptive (non-technical) metadata: overview,
    /// tagline, ratings, production year, premiere date, external
    /// provider ids. Distinct from [`MediaProbe`], which stays
    /// TECHNICAL-only (codecs/HDR/streams). EPIC D populates these from
    /// NFO / online providers; here we PLUMB them so they round-trip
    /// through the store and project down into the Jellyfin
    /// `BaseItemDto`. `Default` = all `None` / empty.
    pub metadata: MediaMetadata,
    /// Denormalized "a servable local Primary image exists for this item"
    /// flag, mirrored from the `artwork` table by the store. The Jellyfin DTO
    /// advertises `ImageTags.Primary` for every VIDEO item (a frame-extract
    /// always satisfies it), but an Audio track's only Primary source is a
    /// local sidecar (`folder`/`cover.jpg`); advertising it for a coverless
    /// track promises a poster the image route 404s. `image_tags_for` gates
    /// the audio Primary tag on this so that invalid state is unrepresentable.
    /// `Default` = `false`.
    pub has_primary_art: bool,
    /// B124 — how many times this item's artwork BYTES have been replaced.
    /// Part of every `ImageTag`, so replacing art changes the image URL a
    /// client requests. Without it the tag was a pure function of (item, role)
    /// and a downloaded poster stayed invisible behind `Cache-Control:
    /// max-age=604800` for a week. `Default` = `0`.
    pub art_version: i64,
    /// Online-enrichment match state. Which provider (`"tmdb"`/`"tvdb"`) and
    /// id authoritatively identified this item, and how (`match_source`:
    /// `"nfo_id"`/`"search"`/`"manual"`/`"none"`). `None` = never matched
    /// (eligible for the background enricher). `manual` is never re-matched,
    /// so a user override survives rescans. `nfo_id` IS re-admitted by the TTL
    /// — the stored id short-circuits the search, so a refresh re-fetches that
    /// record's current fields without ever reconsidering which record it is.
    pub match_provider: Option<String>,
    pub match_external_id: Option<String>,
    pub match_source: Option<String>,
    /// 0..1 search-match score; 1.0 for `nfo_id`/`manual`. `None` when unmatched.
    pub match_confidence: Option<f32>,
    /// Unix-seconds of the last successful enrichment write; drives the TTL
    /// that stops already-matched items being re-fetched every pass.
    pub metadata_refreshed_at: Option<i64>,
    /// The grouped edition (`AlternateMediaSource::id`) whose file and probe
    /// this value carries, when a playback request selected one. Never
    /// persisted: a store read always yields the primary, with `None`.
    pub edition: Option<String>,
    /// The fields an admin edited, which no scan or refresh overwrites
    /// (ADR-0097). Written only by [`MetadataEditStore::edit_metadata`].
    pub locked: LockedFields,
    /// FR-906 (ADR-0170) — set when this video is an extra of a film or a
    /// show (a trailer, a featurette, a deleted scene), `None` for anything
    /// else. An extra is listed only on its owner's page: every listing,
    /// search, rail and Next Up leaves it out (V1606).
    pub extra: Option<ExtraOf>,
}

/// FR-906 (ADR-0170) — the kind of extra a video is, from its folder or the
/// suffix of its name (V1607). The `as_str` tokens are stored and are a wire
/// contract; never rename one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    pub const ALL: [ExtraKind; 8] = [
        ExtraKind::Trailer,
        ExtraKind::Featurette,
        ExtraKind::BehindTheScenes,
        ExtraKind::DeletedScene,
        ExtraKind::Interview,
        ExtraKind::Scene,
        ExtraKind::Short,
        ExtraKind::Other,
    ];

    /// The stored token, also the metric label.
    pub const fn as_str(self) -> &'static str {
        match self {
            ExtraKind::Trailer => "trailer",
            ExtraKind::Featurette => "featurette",
            ExtraKind::BehindTheScenes => "behind_the_scenes",
            ExtraKind::DeletedScene => "deleted_scene",
            ExtraKind::Interview => "interview",
            ExtraKind::Scene => "scene",
            ExtraKind::Short => "short",
            ExtraKind::Other => "other",
        }
    }

    /// `None` for a token a newer version wrote.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// Jellyfin's `ExtraType` spelling.
    pub const fn jellyfin_extra_type(self) -> &'static str {
        match self {
            ExtraKind::Trailer => "Trailer",
            ExtraKind::Featurette => "Featurette",
            ExtraKind::BehindTheScenes => "BehindTheScenes",
            ExtraKind::DeletedScene => "DeletedScene",
            ExtraKind::Interview => "Interview",
            ExtraKind::Scene => "Scene",
            ExtraKind::Short => "Short",
            ExtraKind::Other => "Clip",
        }
    }
}

/// FR-906 (ADR-0170) — what an extra belongs to. The owner is named by
/// folder, not by id, so a scan can classify a file before its film or show
/// has a row, and a rescan that re-ids the film keeps its extras.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraOf {
    pub kind: ExtraKind,
    /// The folder of the film or show the extra belongs to: a show's folder
    /// (the one holding its season folders), or the folder a film's file
    /// sits in.
    pub owner_folder: String,
    /// For an extra named after its film (`Film (1999)-trailer.mkv`), the
    /// film's file name less its extension, case-folded, so two films in one
    /// folder each keep their own. `None` when the name does not say.
    pub owner_stem: Option<String>,
}

impl MediaItem {
    /// Where this item's bytes come from — 008.
    ///
    /// `path` is a `PathBuf` for every item, but only a `Local` one names a
    /// filesystem location. Matching on the result is the only way to obtain a
    /// [`LocalPath`], which is what filesystem-only helpers take by signature;
    /// see [`origin`](crate::origin) for why that is a type rather than an `if`.
    pub fn origin(&self) -> Origin<'_> {
        Origin::classify(&self.path)
    }
}

/// LIB-C7/C8/C9 — item-level descriptive metadata persisted alongside
/// the [`MediaProbe`]. All fields optional: a freshly-scanned file that
/// hasn't been enriched yet still yields a row, just with
/// `MediaMetadata::default()`. The Jellyfin DTO omits fields whose value
/// is `None` (and emits an empty `Taglines` array when `tagline` is
/// `None`) to preserve wire compatibility.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaMetadata {
    /// Jellyfin `CommunityRating` (0–10 audience score).
    pub community_rating: Option<f32>,
    /// Jellyfin `CriticRating` (0–100 critic score).
    pub critic_rating: Option<f32>,
    /// Parental rating string, e.g. `"PG-13"` → Jellyfin
    /// `OfficialRating`.
    pub official_rating: Option<String>,
    /// Release / production year → Jellyfin `ProductionYear`.
    pub production_year: Option<u32>,
    /// Original premiere/air date as unix-seconds (mirrors
    /// `created_at`'s encoding). The DTO converts to Jellyfin's ISO-8601
    /// `PremiereDate`.
    pub premiere_date: Option<i64>,
    /// Long-form synopsis → Jellyfin `Overview`.
    pub overview: Option<String>,
    /// Short tagline → Jellyfin `Taglines` (an array carrying the single
    /// value, or empty when `None`).
    pub tagline: Option<String>,
    /// External provider ids → Jellyfin `ProviderIds` map.
    pub provider_ids: ProviderIds,
    /// Production countries (Kodi NFO `<country>`) → Jellyfin
    /// `ProductionLocations` (an array of country names). Empty when none.
    pub production_locations: Vec<String>,
    /// Trailer URLs (Kodi NFO `<trailer>`) → Jellyfin `RemoteTrailers`
    /// (`[{Url, Name}]`). Empty when none.
    pub trailers: Vec<String>,
    /// The language the title was made in, as the provider states it (TMDB
    /// gives ISO 639-1, e.g. `ja`). Drives the `OriginalLanguage` audio
    /// preference — "play each title in its own language" — which is the only
    /// way to want Japanese for anime and English for everything else from a
    /// single setting.
    pub original_language: Option<String>,
    /// IMDb and Rotten Tomatoes scores from a ratings source. Written only
    /// by [`RatingsStore::set_ratings`], never by a put, so a rescan keeps them.
    #[serde(default)]
    pub ratings: ExternalRatings,
}

/// A title's scores from a ratings source (OMDb), each with a known source,
/// unlike the mixed-source `community_rating`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ExternalRatings {
    /// IMDb user score, 0–10.
    pub imdb: Option<f32>,
    /// Rotten Tomatoes Tomatometer, a percentage.
    pub tomatometer: Option<u16>,
}

/// LIB-C9 — external metadata-provider identifiers. Persisted as a JSON
/// object string in the `provider_ids` column; projected into the
/// Jellyfin `BaseItemDto.ProviderIds` map under the canonical provider
/// keys (`Tmdb` / `Tvdb` / `Imdb` / `MusicBrainzTrack`). All optional —
/// `Default` = no known ids.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderIds {
    /// TheMovieDB id (→ `Tmdb`).
    pub tmdb: Option<String>,
    /// TheTVDB id (→ `Tvdb`).
    pub tvdb: Option<String>,
    /// IMDb id, e.g. `tt0111161` (→ `Imdb`).
    pub imdb: Option<String>,
    /// MusicBrainz track id (→ `MusicBrainzTrack`).
    pub mbid: Option<String>,
}

impl ProviderIds {
    /// True when no provider id is set (so the DTO can emit an empty
    /// `ProviderIds` map rather than fabricating keys).
    pub fn is_empty(&self) -> bool {
        self.tmdb.is_none() && self.tvdb.is_none() && self.imdb.is_none() && self.mbid.is_none()
    }
}

/// LIB-D1 — artwork image role. Mirrors `pharos_cache::ImageRole` but
/// lives in core (V12: core must not depend on `pharos-cache`). The cache
/// crate maps its `ImageRole` from this enum, the same pattern by which
/// [`MediaKind`] is shared across crates. The Jellyfin image API serves
/// each role under its canonical token (`Primary` / `Backdrop` / ...).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ArtworkRole {
    /// Poster / cover. `poster.jpg` / `folder.jpg` / `cover.jpg`.
    #[default]
    Primary,
    /// Background art. `fanart.jpg` / `backdrop.jpg`.
    Backdrop,
    /// Wide thumbnail. `<name>-thumb.jpg`.
    Thumb,
    /// Transparent logo. `logo.png` / `clearlogo.png`.
    Logo,
    /// Banner strip. `banner.jpg`.
    Banner,
    /// Disc / CD art. `disc.png`.
    Disc,
    /// Clear-art. `clearart.png`.
    Art,
}

impl ArtworkRole {
    /// Canonical Jellyfin `ImageType` token for this role.
    pub fn as_str(self) -> &'static str {
        match self {
            ArtworkRole::Primary => "Primary",
            ArtworkRole::Backdrop => "Backdrop",
            ArtworkRole::Thumb => "Thumb",
            ArtworkRole::Logo => "Logo",
            ArtworkRole::Banner => "Banner",
            ArtworkRole::Disc => "Disc",
            ArtworkRole::Art => "Art",
        }
    }
}

/// LIB-D1 — where the bytes for an [`ArtworkRef`] come from. A local-first
/// scan yields [`ArtworkSource::LocalFile`] (a sibling sidecar discovered
/// on disk); a future online provider yields [`ArtworkSource::Url`] (to be
/// fetched + cached lazily). The D5 image-serving branch reads
/// `LocalFile` paths directly; `Url` is carried now and persisted later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtworkSource {
    /// A sidecar image file already on the user's disk.
    LocalFile(PathBuf),
    /// A remote image URL (online providers, fetched + cached lazily).
    Url(String),
}

/// LIB-D1 — one discovered/resolved artwork image for an item: its [role]
/// plus where the bytes live ([source]). Produced by a
/// [`MetadataProvider`] and merged (union + dedupe) by the resolver; D4
/// persists `LocalFile` refs into the `artwork` table keyed by item id +
/// role.
///
/// [role]: ArtworkRef::role
/// [source]: ArtworkRef::source
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkRef {
    pub role: ArtworkRole,
    pub source: ArtworkSource,
}

/// LIB-D1 — the kind of credit a [`PersonRef`] carries. `Other` is the
/// fallback for NFO `<type>` strings outside the common vocabulary so a
/// malformed/unknown role never drops the person.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PersonKind {
    #[default]
    Actor,
    Director,
    Writer,
    Producer,
    Composer,
    GuestStar,
    Other,
}

impl PersonKind {
    /// Canonical Jellyfin `PersonType` token.
    pub fn as_str(self) -> &'static str {
        match self {
            PersonKind::Actor => "Actor",
            PersonKind::Director => "Director",
            PersonKind::Writer => "Writer",
            PersonKind::Producer => "Producer",
            PersonKind::Composer => "Composer",
            PersonKind::GuestStar => "GuestStar",
            PersonKind::Other => "Unknown",
        }
    }

    /// Jellyfin `PersonKind` token for a credit on an item: ebook authors
    /// are stored as `Writer` but Jellyfin's Books UI keys on `Author`.
    pub fn wire_type(self, on_book: bool) -> &'static str {
        match (self, on_book) {
            (PersonKind::Writer, true) => "Author",
            _ => self.as_str(),
        }
    }

    /// LIB-C2 — parse a stored / wire `PersonType` token back into a
    /// kind. Unknown tokens (and the empty string from a legacy row) fall
    /// back to [`PersonKind::Other`] so a stray value never drops the
    /// credit. Case-insensitive on the canonical tokens.
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "Actor" => PersonKind::Actor,
            "Director" => PersonKind::Director,
            "Writer" => PersonKind::Writer,
            "Producer" => PersonKind::Producer,
            "Composer" => PersonKind::Composer,
            "GuestStar" => PersonKind::GuestStar,
            _ => match s.trim().to_ascii_lowercase().as_str() {
                "actor" => PersonKind::Actor,
                "director" => PersonKind::Director,
                "writer" => PersonKind::Writer,
                "producer" => PersonKind::Producer,
                "composer" => PersonKind::Composer,
                "gueststar" | "guest star" => PersonKind::GuestStar,
                _ => PersonKind::Other,
            },
        }
    }
}

/// LIB-D1 / LIB-C2 — one person credit (cast / crew) carried by a
/// [`MetadataResult`]. The C2 `people` + `item_people` tables persist
/// these: `name` keys the [`Person`] row; `role` (free-form NFO `<role>`
/// string, e.g. department), `character` (played character for cast),
/// [`kind`] (structured [`PersonKind`]), and `sort_order` (NFO ordering)
/// are the per-link join columns. `thumb` is the NFO `<actor><thumb>`
/// image URL (a cast headshot), stored on the [`Person`] row;
/// `provider_ids` is a serialised per-person id blob (TMDB/IMDB person
/// ids) carried for a later online-enrichment pass.
///
/// [kind]: PersonRef::kind
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonRef {
    pub name: String,
    pub role: Option<String>,
    pub kind: PersonKind,
    pub character: Option<String>,
    pub sort_order: Option<u32>,
    /// LIB-C2 — NFO `<actor><thumb>` headshot URL, persisted on the
    /// `people` row's `thumb_url` column so the image API can serve a
    /// cast portrait. `None` when the NFO carried no actor thumb.
    pub thumb: Option<String>,
    /// LIB-C2 — serialised per-person provider ids (e.g. `tmdb:1234`)
    /// carried for a later online-enrichment pass; stored on the
    /// `people` row's `provider_ids` column. `None` when unknown.
    pub provider_ids: Option<String>,
}

/// LIB-D1 — inputs a [`MetadataProvider`] resolves metadata from. Borrows
/// everything (no owned allocation per request): the media `path` (for
/// sidecar / NFO lookup), its [`MediaKind`] (so a provider can early-out
/// via [`supports`](MetadataProvider::supports)), the already-computed
/// [`MediaProbe`] (embedded tags a provider may fold in), and the
/// `series` hierarchy when the item is an episode (for show-level NFO /
/// season-level art). Lifetime `'a` ties the borrows to the scan closure.
#[derive(Debug, Clone, Copy)]
pub struct MetadataRequest<'a> {
    pub path: &'a std::path::Path,
    pub kind: MediaKind,
    pub probe: &'a MediaProbe,
    pub series: Option<&'a SeriesInfo>,
}

/// LIB-D1 — the merge-friendly result of one [`MetadataProvider::fetch`].
/// Every scalar is `Option` so the [`MetadataResolver`] can priority-merge
/// ("first `Some` by provider priority wins"); the `Vec` fields union +
/// dedupe across providers. `Default` = wholly empty (a provider that
/// found nothing returns this rather than erroring — V6 spirit).
///
/// Only a subset has a persistence home today: `overview` / `tagline` /
/// ratings / years / `provider_ids` land on [`MediaMetadata`], `genres`
/// on the genre join, `people` on the C2 `people` + `item_people` join,
/// and `artwork` (LocalFile refs) on the D4 artwork table. `studios` /
/// `tags` / `collections` are CARRIED now even though their tables don't
/// exist yet — the merge logs them as not-yet-persisted and a later
/// slice adds the tables.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetadataResult {
    /// Canonical title override (NFO `<title>`); `None` keeps the
    /// scanner's filename-derived title.
    pub title: Option<String>,
    pub overview: Option<String>,
    pub tagline: Option<String>,
    pub production_year: Option<u32>,
    pub premiere_date: Option<i64>,
    pub community_rating: Option<f32>,
    pub critic_rating: Option<f32>,
    pub official_rating: Option<String>,
    pub genres: Vec<String>,
    pub studios: Vec<String>,
    pub people: Vec<PersonRef>,
    pub tags: Vec<String>,
    pub collections: Vec<String>,
    /// Production countries (NFO `<country>`) → `MediaMetadata::production_locations`.
    pub production_locations: Vec<String>,
    /// Trailer URLs (NFO `<trailer>`) → `MediaMetadata::trailers`.
    pub trailers: Vec<String>,
    pub provider_ids: ProviderIds,
    pub artwork: Vec<ArtworkRef>,
}

/// LIB-D1 — a source of descriptive metadata for a scanned item (local
/// NFO, sidecar art, filename convention, or a future online provider).
/// Declared here (V12: IO-free) so the resolver and store live in core;
/// the IO-bearing impls (NFO XML read, sidecar `stat`) live in
/// `pharos-scanner` exactly as [`Prober`] is declared here but
/// `FfmpegProber` is implemented there.
///
/// Providers are ordered by [`priority`](Self::priority) (highest first)
/// when merged: a local NFO edit (high priority) wins a scalar field over
/// an online provider (lower priority). `fetch` returns owned
/// [`MetadataResult`] data — no IO type leaks into core. A provider that
/// finds nothing returns an empty result; one that hits an IO/parse error
/// returns `Err`, which the resolver logs + skips (V6) rather than
/// aborting the whole merge.
pub trait MetadataProvider: Send + Sync {
    /// Stable identifier for logs/metrics (e.g. `"nfo"`, `"sidecar"`).
    fn name(&self) -> &'static str;

    /// Merge priority — higher wins a scalar field. Local sources
    /// (NFO/sidecar) sit above online providers so user-curated local
    /// edits take precedence.
    fn priority(&self) -> i32;

    /// Whether this provider can resolve metadata for `kind`. The
    /// resolver skips providers that don't support the item's kind
    /// before calling [`fetch`](Self::fetch).
    fn supports(&self, kind: MediaKind) -> bool;

    /// Resolve metadata for `req`. Owned-data return keeps core IO-free.
    /// On a missing source return `Ok(MetadataResult::default())`; on an
    /// IO/parse error return `Err` (the resolver logs + skips it).
    fn fetch(
        &self,
        req: &MetadataRequest<'_>,
    ) -> impl std::future::Future<Output = DomainResult<MetadataResult>> + Send;
}

/// Whether an `artwork.source` names bytes pharos holds on disk and can serve
/// as a file.
///
/// The `artwork` table mixes two kinds of locator: a filesystem path (a local
/// sidecar, or a provider image already downloaded into the image cache) and a
/// bare remote `url` that nothing has fetched yet. Only the former can answer
/// an image request, and only the former should flip `has_primary_art` — a
/// `url` row advertises a tile that would 404 on every render.
///
/// This lives in core, and is the single list, because the same predicate is
/// applied in three places that must never disagree: the sqlite and postgres
/// `set_artwork` writers (which maintain the denormalised flag) and the image
/// route that resolves a role to a path. When those were three separate
/// `matches!` arms, adding MusicBrainz as an artwork source cached covers that
/// were never advertised and never served — the flag simply stayed false.
pub fn artwork_source_is_item_servable(source: &str) -> bool {
    matches!(
        source.to_ascii_lowercase().as_str(),
        "local" | "tmdb" | "tvdb" | "musicbrainz"
    )
}

/// `artwork.source` of a Primary that is not a file pharos holds but a cover
/// inside the media file itself; the image route extracts it on demand (B1437).
/// Deliberately not [`artwork_source_is_item_servable`]: there is no locator
/// file to serve or sweep, so the route falls through to extraction.
pub const EMBEDDED_ARTWORK_SOURCE: &str = "embedded";

/// Whether a Primary row of this `source` lets the item advertise a Primary
/// image: every servable source, plus an embedded cover (V1411, V82).
pub fn artwork_source_advertises_primary(source: &str) -> bool {
    artwork_source_is_item_servable(source) || source.eq_ignore_ascii_case(EMBEDDED_ARTWORK_SOURCE)
}

/// One `artwork` row as the stale-art sweep reads it. `(item_id, role)` keys
/// the row; `source` and `locator` say where its bytes are supposed to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtworkRow {
    pub item_id: MediaId,
    pub role: String,
    pub source: String,
    pub locator: String,
}

/// LIB-C4 — stable 32-hex wire id for an aggregate entity (genre /
/// artist / album / studio), keyed on a `kind` namespace + `name`. Pure
/// arithmetic over the UTF-8 bytes — not IO, so it lives in core (V12
/// only forbids IO impls, not deterministic hashing). The Jellyfin DTO's
/// `genre_id_for` / `artist_id_for` / … delegate here so the wire id a
/// `genres.wire_id` column stores at upsert is byte-identical to the id
/// clients send back as `?ParentId=`.
///
/// Layout: `xxh3_64("{kind}:{name}") & 0x7FFF…` rendered as the 16-hex
/// digest repeated twice (32 chars) — a GUID-shaped string jellyfin-web
/// accepts as an item id.
pub fn name_aggregate_wire_id(kind: &str, name: &str) -> String {
    use xxhash_rust::xxh3::xxh3_64;
    let h = xxh3_64(format!("{kind}:{name}").as_bytes()) & 0x7FFF_FFFF_FFFF_FFFF;
    format!("{h:016x}{h:016x}")
}

/// LIB-C4 — the `genres.wire_id` value for a genre `name`. Thin wrapper
/// over [`name_aggregate_wire_id`] with the `"genre"` namespace; the
/// store stamps this at upsert so `/Items?ParentId=<genre id>` resolves
/// by an indexed `wire_id` lookup instead of an in-memory DISTINCT scan.
pub fn genre_wire_id(name: &str) -> String {
    name_aggregate_wire_id("genre", name)
}

/// LIB-C2 — the `people.wire_id` value for a person `name`. Thin wrapper
/// over [`name_aggregate_wire_id`] with the `"person"` namespace; the
/// store stamps this at upsert so `/Items?ParentId=<person id>` resolves
/// by an indexed `wire_id` lookup and the Jellyfin DTO's `person_id_for`
/// delegates here (so the id a client sends back as `?ParentId=` is
/// byte-identical to the stored `wire_id`).
pub fn person_wire_id(name: &str) -> String {
    name_aggregate_wire_id("person", name)
}

/// LIB-C3 — the `studios.wire_id` value for a studio `name`. Thin wrapper
/// over [`name_aggregate_wire_id`] with the `"studio"` namespace; the
/// store stamps this at upsert so `/Items?ParentId=<studio id>` resolves
/// by an indexed `wire_id` lookup and the Jellyfin DTO's `studio_id_for`
/// delegates here (so the id a client sends back as `?ParentId=` is
/// byte-identical to the stored `wire_id`).
pub fn studio_wire_id(name: &str) -> String {
    name_aggregate_wire_id("studio", name)
}

/// LIB-C5 — the `collections.wire_id` value for a collection / box set
/// `name`. Thin wrapper over [`name_aggregate_wire_id`] with the
/// `"collection"` namespace; the store stamps this at upsert so the box
/// set itself resolves by an indexed `wire_id` lookup
/// (`/Items/{wire_id}` → a BoxSet DTO), `/Items?ParentId=<collection id>`
/// pivots through `collection_items` to the members, and the Jellyfin
/// DTO's `collection_id_for` delegates here (so the id a client sends
/// back is byte-identical to the stored `wire_id`).
pub fn collection_wire_id(name: &str) -> String {
    name_aggregate_wire_id("collection", name)
}

/// LIB-C6 — the `tags.wire_id` value for a tag `name`. Thin wrapper over
/// [`name_aggregate_wire_id`] with the `"tag"` namespace; the store
/// stamps this at upsert so `/Items?ParentId=<tag id>` resolves by an
/// indexed `wire_id` lookup and the Jellyfin DTO's `tag_id_for` delegates
/// here (so the id a client clicks is byte-identical to the stored
/// `wire_id`).
pub fn tag_wire_id(name: &str) -> String {
    name_aggregate_wire_id("tag", name)
}

/// LIB-C4 — a genre entity row. `wire_id` is the stable
/// [`genre_wire_id`] the Jellyfin DTO emits as the Genre's `Id`; the
/// integer `id` is the internal PK used by the `item_genres` join.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Genre {
    pub id: i64,
    pub name: String,
    pub wire_id: String,
}

/// LIB-C4 — one genre plus how many items carry it, for the `/Genres`
/// list (jellyfin-web shows the tile; the count drives library stats).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenreCount {
    pub genre: Genre,
    pub item_count: u32,
}

/// LIB-C4 — genres as first-class entities. Split from [`MediaStore`] so
/// the in-memory test stores that only need item round-tripping don't
/// have to implement the join, while the scanner (which links items to
/// genres on write) and the API (which lists genres + resolves the
/// ParentId pivot) require both bounds.
///
/// The wire id a genre row stores is [`genre_wire_id`] of its name,
/// computed at [`upsert_genre`](Self::upsert_genre) time — so the
/// `/Items?ParentId=<genre id>` pivot is an indexed `wire_id` lookup
/// (see [`item_ids_for_genre`](Self::item_ids_for_genre)) rather than the
/// legacy in-memory DISTINCT scan over every item's `genre` string.
pub trait GenreStore: Send + Sync {
    /// Upsert a genre by `name`, returning its internal PK. Idempotent:
    /// re-upserting an existing name returns the same id without
    /// duplicating the row. Empty/whitespace names are rejected by the
    /// caller (the scanner trims + drops blanks before linking).
    fn upsert_genre(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = DomainResult<i64>> + Send;

    /// Replace `item`'s genre links with exactly `names` (trimmed,
    /// de-duplicated, blanks dropped by the impl). Upserts any missing
    /// genre rows first. Idempotent — a rescan that yields the same
    /// genres leaves the join unchanged.
    fn link_item_genres(
        &self,
        item: MediaId,
        names: &[String],
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Every genre with its item count, ordered by name, for `/Genres`.
    fn genres_with_counts(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<GenreCount>>> + Send;

    /// Item ids tagged with the genre whose `wire_id` matches — the exact
    /// `/Items?ParentId=<genre id>` pivot. Empty Vec when no genre row
    /// carries that wire id (so the caller renders an empty library).
    fn item_ids_for_genre(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaId>>> + Send;

    /// The genre names linked to `item`, by name. Empty for an item with
    /// none, or no such item. What an admin edits (spec 043).
    fn item_genre_names(
        &self,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<String>>> + Send;

    /// One-time backfill: read every `media_items.genre` string, split on
    /// comma/pipe, and populate `genres` + `item_genres` for rows scanned
    /// before C4. Idempotent (upsert + INSERT-OR-IGNORE join), so it is
    /// safe to run repeatedly. Returns the number of `item_genres` links
    /// present after the pass.
    fn backfill_genres(&self) -> impl std::future::Future<Output = DomainResult<u64>> + Send;
}

/// Zero-padded width of a digit run in a [`sort_name`]; wide enough for any
/// `u64`, so "Ep 2" sorts before "Ep 10" without a run ever overflowing it.
const SORT_NAME_DIGIT_WIDTH: usize = 20;

/// Leading words Jellyfin's default `SortRemoveWords` drops from a sort name.
const SORT_NAME_ARTICLES: [&str; 3] = ["the", "a", "an"];

/// The key `SortBy=SortName` orders items by: the title lowercased the same
/// way as `title_fold`, minus one leading article (`the` / `a` / `an`), with
/// every run of ASCII digits zero-padded so numbers compare by value. An
/// article is only dropped when a word follows it, so a title that is just
/// "The" keeps its text.
pub fn sort_name(title: &str) -> String {
    let folded = title.trim().to_lowercase();
    let body = strip_leading_article(&folded);
    let mut out = String::with_capacity(body.len());
    let mut digits = String::new();
    for ch in body.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        flush_digit_run(&mut out, &mut digits);
        out.push(ch);
    }
    flush_digit_run(&mut out, &mut digits);
    out
}

fn strip_leading_article(folded: &str) -> &str {
    for article in SORT_NAME_ARTICLES {
        let Some(rest) = folded.strip_prefix(article) else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let rest = rest.trim_start();
        if !rest.is_empty() {
            return rest;
        }
    }
    folded
}

fn flush_digit_run(out: &mut String, digits: &mut String) {
    if digits.is_empty() {
        return;
    }
    if digits.len() > SORT_NAME_DIGIT_WIDTH {
        // Longer than any u64: clamp so every over-long run compares equal
        // and above all shorter ones, instead of ordering by raw digits.
        out.push_str(&"9".repeat(SORT_NAME_DIGIT_WIDTH));
    } else {
        out.push_str(&"0".repeat(SORT_NAME_DIGIT_WIDTH - digits.len()));
        out.push_str(digits);
    }
    digits.clear();
}

/// LIB-C4 — split a raw `media_items.genre` string into individual genre
/// names. Jellyfin's wire convention separates genres with `|`; NFO /
/// ffprobe tags often use `,`. We split on either, trim, and drop blanks.
/// Shared by the scanner (link on write) and the backfill so both derive
/// the same genre set from one source column.
pub fn split_genre_field(raw: &str) -> Vec<String> {
    raw.split(['|', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// LIB-B4 — split a raw search term into FTS-safe, prefix-marked tokens.
///
/// Pure / IO-free (V12) so both store backends derive an IDENTICAL token
/// set from one source. The term is split on any non-alphanumeric run
/// (Unicode-aware via `char::is_alphanumeric`), each token lower-cased; a
/// blank result (term was all punctuation / whitespace) yields an empty
/// Vec, which both backends treat as "match nothing". By sanitising to
/// alphanumeric runs we strip every FTS operator (`"`, `:`, `*`, `(`, `^`,
/// `-`, `OR`, `NEAR`, …) so a user term can never inject matcher syntax —
/// the tokens reach the index only as a parameter the backend wraps in its
/// own prefix marker (`token*` for fts5, `token:*` for `to_tsquery`).
pub fn search_tokens(term: &str) -> Vec<String> {
    term.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect()
}

/// A single search result returned by an online metadata provider, as
/// input to [`match_best`]. `id` is the provider's own identifier for the
/// candidate (opaque to this crate). `aliases` are the candidate's other
/// names (an English translation, a romanisation, a former title): TVDB names
/// an anime by its Japanese title and carries the English one only as a
/// translation, so scoring `title` alone lets an English-titled fan work win.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchCandidate {
    pub id: String,
    pub title: String,
    pub year: Option<u32>,
    pub aliases: Vec<String>,
}

/// The winning [`SearchCandidate`] chosen by [`match_best`], with the
/// confidence score (`title_similarity × year_factor`) that won it.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchOutcome {
    pub id: String,
    pub confidence: f32,
}

/// Lowercase, keep only alphanumerics + single spaces (collapse the rest).
fn normalize_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for c in s.chars() {
        if c.is_alphanumeric() {
            for l in c.to_lowercase() {
                out.push(l);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

/// Normalized Levenshtein similarity in 0..1 over normalized titles.
pub fn title_similarity(a: &str, b: &str) -> f32 {
    let (a, b) = (normalize_title(a), normalize_title(b));
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let (av, bv): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (n, m) = (av.len(), bv.len());
    if n == 0 || m == 0 {
        return 0.0;
    }
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut cur = vec![0usize; m + 1];
    for i in 1..=n {
        cur[0] = i;
        for j in 1..=m {
            let cost = if av[i - 1] == bv[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let dist = prev[m] as f32;
    let maxlen = n.max(m) as f32;
    let levenshtein = 1.0 - dist / maxlen;
    levenshtein.max(prefix_containment(&a, &b))
}

/// Fewest characters a shared whole-token prefix must span before it counts as
/// a subtitle/qualifier match. Below this, the whole-string Levenshtein still
/// governs, so a bare `Code` cannot blanket-match every `Code …` show.
const MIN_PREFIX_MATCH_CHARS: usize = 6;

/// Subtitle/qualifier-tolerant similarity for the shape Levenshtein punishes:
/// one canonical title extends the other with an appended tail — a provider
/// subtitle (`Alpha Beta` ⊂ `Alpha Beta: Rebellion Arc`) or a local
/// qualifier (`Show D` ⊂ `Show D (US)`). When the shorter normalized title
/// is an exact whole-token prefix of the longer, the shared portion is a
/// perfect match and only the dropped tail is uncertain, so it scores high
/// (0.9 + a small credit for how much of the longer title the prefix covers)
/// rather than being penalised in proportion to the length gap. Returns 0 when
/// there is no whole-token prefix relationship, or when the shared prefix is
/// too short (< [`MIN_PREFIX_MATCH_CHARS`]) to trust — the guard that stops a
/// trivial leading word from matching an unrelated show. Inputs are already
/// normalized by [`title_similarity`].
fn prefix_containment(a: &str, b: &str) -> f32 {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if short.len() < MIN_PREFIX_MATCH_CHARS {
        return 0.0;
    }
    // Whole-token prefix: `long` must be `short` followed by nothing or a space
    // (so `forever` matches `forever us` but not `forevermore`).
    let is_prefix = long == short
        || long
            .strip_prefix(short)
            .is_some_and(|rest| rest.starts_with(' '));
    if !is_prefix {
        return 0.0;
    }
    0.9 + 0.1 * (short.len() as f32 / long.len() as f32)
}

/// Year agreement multiplier: exact = 1.0, ±1 = 0.9, else 0.6; unknown = 0.85.
fn year_factor(q: Option<u32>, c: Option<u32>) -> f32 {
    match (q, c) {
        (Some(q), Some(c)) => {
            let d = q.abs_diff(c);
            if d == 0 {
                1.0
            } else if d == 1 {
                0.9
            } else {
                0.6
            }
        }
        _ => 0.85,
    }
}

/// Score gap within which [`match_best`] treats inexact matches as tied. The
/// prefix credit (0.1 × the share of the longer title the query covers)
/// differs by a few hundredths between two subtitles of one franchise and says
/// nothing about which one is meant.
const PREFIX_NEAR_TIE: f32 = 0.03;

/// Lead over the runner-up below which a match is ambiguous (spec 033 §3): a
/// rival that matches the name the same way and scores within this of the
/// winner is as good a reading of the evidence.
pub const AMBIGUOUS_MATCH_MARGIN: f32 = 0.2;

/// Which rule picked [`MatchDecision::chosen`] over the runner-up. A metric
/// label (`pharos_series_match_total{decided_by}`), so the strings in
/// [`label`](Self::label) are a dashboard contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchDecidedBy {
    /// Only one candidate cleared the confidence floor.
    SoleCandidate,
    /// The chosen name fits the query better: an exact name over a prefix
    /// match, an earlier exact name (title before alias), or a closer name.
    Name,
    /// The names fit equally; the year agreement separated them.
    Year,
    /// Several subtitles of one franchise tied; the earliest premiere won.
    EarliestPremiere,
    /// Nothing separated the candidates; the provider's order did (B930).
    ProviderOrder,
    /// The candidates' episode lists were compared with the files' (V891).
    EpisodeFit,
    /// The `tvshow.nfo` ids broke the tie (V891).
    NfoVote,
}

impl MatchDecidedBy {
    /// Stable, bounded metric label.
    pub fn label(self) -> &'static str {
        match self {
            Self::SoleCandidate => "sole_candidate",
            Self::Name => "name",
            Self::Year => "year",
            Self::EarliestPremiere => "earliest_premiere",
            Self::ProviderOrder => "provider_order",
            Self::EpisodeFit => "episode_fit",
            Self::NfoVote => "nfo_vote",
        }
    }
}

/// One search candidate as [`match_decide`] scored it.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredCandidate {
    pub id: String,
    pub title: String,
    pub year: Option<u32>,
    /// `title_similarity × year_factor`, the confidence it would match at.
    pub score: f32,
    /// One of its names equals the query after normalization.
    pub exact: bool,
}

/// Everything [`match_decide`] weighed, for the `series match` decision log.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchDecision {
    /// Every candidate, in the provider's order.
    pub candidates: Vec<ScoredCandidate>,
    pub chosen: Option<MatchOutcome>,
    /// The best other candidate over the floor.
    pub runner_up: Option<MatchOutcome>,
    /// `None` exactly when nothing was chosen.
    pub decided_by: Option<MatchDecidedBy>,
    /// The runner-up matches the name the same way (both exactly, or both
    /// not) and trails by less than [`AMBIGUOUS_MATCH_MARGIN`].
    pub ambiguous: bool,
}

impl MatchDecision {
    /// Chosen score minus the runner-up's. Negative when an exact name beat a
    /// prefix match that scored higher.
    pub fn margin(&self) -> Option<f32> {
        Some(self.chosen.as_ref()?.confidence - self.runner_up.as_ref()?.confidence)
    }
}

/// Best-scoring candidate over `min_confidence`, else None. See
/// [`match_decide`] for the rules; this is its `chosen`.
pub fn match_best(
    query_title: &str,
    query_year: Option<u32>,
    candidates: &[SearchCandidate],
    min_confidence: f32,
) -> Option<MatchOutcome> {
    match_decide(query_title, query_year, candidates, min_confidence).chosen
}

/// A candidate's fit, kept apart so the decision can say which part decided.
struct Fit<'a> {
    c: &'a SearchCandidate,
    exact_at: Option<usize>,
    similarity: f32,
    year_factor: f32,
    score: f32,
}

/// Pick the best candidate over `min_confidence` and say why. A candidate's
/// title similarity is the best over its title and aliases; score = that ×
/// year factor. Among candidates over `min_confidence`, one whose name equals
/// the query (after normalization) outranks any that only shares a prefix with
/// it, whatever the years: otherwise "Show A R&R" beats "Show A" when
/// the real show's year is a year off (B557). An exact name whose year is far
/// off falls under the floor and so cannot shut out a good prefix match
/// ("Show C" 1963 vs "Show C (2005)"). When several candidates match
/// exactly, the one matching by an earlier name wins: a provider lists a
/// show's own title and translation before its aliases, and an alias is how
/// the newer live-action SHOW B also answers to "Show B". With no exact
/// match, candidates within [`PREFIX_NEAR_TIE`] of the best score go to the
/// earliest-premiered: the query is then a franchise name that every entry
/// extends with a subtitle, and the folder that carries just that name is
/// almost always the original ("Alpha Beta" is the 2006 series, not the 2024
/// Recapture Arc). Remaining ties resolve to the earliest candidate.
pub fn match_decide(
    query_title: &str,
    query_year: Option<u32>,
    candidates: &[SearchCandidate],
    min_confidence: f32,
) -> MatchDecision {
    let query = normalize_title(query_title);
    let fits: Vec<Fit<'_>> = candidates
        .iter()
        .map(|c| {
            let names = || std::iter::once(&c.title).chain(&c.aliases);
            let exact_at = names().position(|n| normalize_title(n) == query);
            let similarity = names()
                .map(|n| title_similarity(query_title, n))
                .fold(0.0_f32, f32::max);
            let year_factor = year_factor(query_year, c.year);
            Fit {
                c,
                exact_at,
                similarity,
                year_factor,
                score: similarity * year_factor,
            }
        })
        .collect();
    let over: Vec<usize> = (0..fits.len())
        .filter(|&i| fits.get(i).is_some_and(|f| f.score >= min_confidence))
        .collect();
    let fit = |i: usize| fits.get(i);

    let mut best: Option<usize> = None;
    for &i in &over {
        let (Some(f), b) = (fit(i), best.and_then(fit)) else {
            continue;
        };
        let beats = match b {
            None => true,
            Some(b) => match (f.exact_at, b.exact_at) {
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(at), Some(best_at)) if at != best_at => at < best_at,
                _ => f.score > b.score,
            },
        };
        if beats {
            best = Some(i);
        }
    }
    let mut franchise_tie = false;
    if let Some(top) = best.and_then(fit).filter(|f| f.exact_at.is_none()) {
        let top = top.score;
        let near: Vec<usize> = over
            .iter()
            .copied()
            .filter(|&i| {
                fit(i).is_some_and(|f| f.exact_at.is_none() && f.score >= top - PREFIX_NEAR_TIE)
            })
            .collect();
        franchise_tie = near.len() > 1;
        best = near
            .into_iter()
            .min_by_key(|&i| fit(i).and_then(|f| f.c.year).unwrap_or(u32::MAX));
    }

    let runner = best.and_then(|b| {
        over.iter()
            .copied()
            .filter(|&i| i != b)
            .fold(None::<usize>, |acc, i| match (acc.and_then(fit), fit(i)) {
                (Some(a), Some(f)) if f.score <= a.score => acc,
                _ => Some(i),
            })
    });
    let decided_by = best.and_then(fit).map(|chosen| match runner.and_then(fit) {
        None => MatchDecidedBy::SoleCandidate,
        Some(_) if franchise_tie => MatchDecidedBy::EarliestPremiere,
        Some(r) if chosen.exact_at != r.exact_at => MatchDecidedBy::Name,
        Some(r) if chosen.similarity > r.similarity => MatchDecidedBy::Name,
        Some(r) if chosen.year_factor > r.year_factor => MatchDecidedBy::Year,
        Some(_) => MatchDecidedBy::ProviderOrder,
    });
    let outcome = |i: usize| {
        fit(i).map(|f| MatchOutcome {
            id: f.c.id.clone(),
            confidence: f.score,
        })
    };
    let chosen = best.and_then(outcome);
    let runner_up = runner.and_then(outcome);
    let ambiguous = match (best.and_then(fit), runner.and_then(fit)) {
        (Some(c), Some(r)) => {
            c.exact_at.is_some() == r.exact_at.is_some()
                && c.score - r.score < AMBIGUOUS_MATCH_MARGIN
        }
        _ => false,
    };
    MatchDecision {
        candidates: fits
            .iter()
            .map(|f| ScoredCandidate {
                id: f.c.id.clone(),
                title: f.c.title.clone(),
                year: f.c.year,
                score: f.score,
                exact: f.exact_at.is_some(),
            })
            .collect(),
        chosen,
        runner_up,
        decided_by,
        ambiguous,
    }
}

/// Parse a bare `YYYY-MM-DD` date (TMDB/TVDB style) to unix seconds at UTC
/// midnight. `None` on any malformed/empty input. Pure integer arithmetic —
/// no date-library dependency (uses the days-from-civil algorithm).
pub fn parse_ymd_to_unix(s: &str) -> Option<i64> {
    let s = s.trim();
    let mut it = s.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None; // reject extra components
    }
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d) * 86_400)
}

/// Howard Hinnant's days-from-civil: days since 1970-01-01 for a proleptic
/// Gregorian (y, m in [1,12], d in [1,31]). Exact integer arithmetic.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 }; // [0, 11]
    let doy = (153 * i64::from(mp) + 2) / 5 + i64::from(d) - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// LIB-C2 — a person entity row (one per distinct cast/crew member
/// name). `wire_id` is the stable [`person_wire_id`] the Jellyfin DTO
/// emits as the Person's `Id`; the integer `id` is the internal PK used
/// by the `item_people` join. `sort_name` drives the name-ordered
/// `/Persons` list; `provider_ids` (serialised TMDB/IMDB person ids) and
/// `thumb_url` (NFO `<actor><thumb>` headshot) are carried for the image
/// API + a later online-enrichment pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Person {
    pub id: i64,
    pub name: String,
    pub sort_name: Option<String>,
    pub wire_id: String,
    pub provider_ids: Option<String>,
    pub thumb_url: Option<String>,
}

/// What a metadata provider says about a person, kept so their page does
/// not ask again. Every field `None` records that the provider had nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonDetails {
    pub biography: Option<String>,
    /// `YYYY-MM-DD`, as the provider gives it.
    pub birth_date: Option<String>,
    pub death_date: Option<String>,
    pub birth_place: Option<String>,
    /// `nm` and digits.
    pub imdb_id: Option<String>,
    /// `Q` and digits.
    pub wikidata_id: Option<String>,
    /// Unix seconds.
    pub fetched_at: i64,
}

/// LIB-C2 — one person plus how many items credit them, for the
/// `/Persons` list (jellyfin-web shows the cast tile; the count drives
/// "appears in N items").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonCount {
    pub person: Person,
    pub item_count: u32,
}

/// LIB-C2 — one resolved credit on a specific item: the [`Person`] row
/// joined with the per-link detail from `item_people` (`role`,
/// `character`, `kind`, `sort_order`). Built by
/// [`PersonStore::people_for_item`] so the API can project an item's
/// cast/crew onto its `BaseItemDto.People` in NFO order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemPerson {
    pub name: String,
    pub wire_id: String,
    pub role: Option<String>,
    pub character: Option<String>,
    pub kind: PersonKind,
    pub sort_order: Option<u32>,
    /// T79 — the person's resolved portrait URL (`people.thumb_url`), carried
    /// so the cast-list DTO can advertise a `PrimaryImageTag` ONLY when a
    /// servable image exists (jellyfin-web then requests the photo via the
    /// T77 `/Items/{personWireId}/Images/Primary` route). `None` / a legacy
    /// non-`http` path → no tag, so no 404 churn for portrait-less cast.
    pub thumb_url: Option<String>,
}

/// LIB-C2 — people (cast & crew) as first-class entities. Split from
/// [`MediaStore`] like [`GenreStore`] so in-memory test stores that only
/// round-trip items don't have to implement the join, while the scanner
/// (which links items to people on write) and the API (which lists
/// people, resolves the ParentId pivot, and projects an item's cast)
/// require both bounds.
///
/// The wire id a person row stores is [`person_wire_id`] of its name,
/// computed at [`upsert_person`](Self::upsert_person) time — so the
/// `/Items?ParentId=<person id>` pivot is an indexed `wire_id` lookup
/// (see [`item_ids_for_person`](Self::item_ids_for_person)).
///
/// Unlike [`GenreStore`] there is NO backfill: `media_items` carries no
/// legacy people column (genres backfill exists only because `probe.genre`
/// predates the join), so people are populated purely by the scanner
/// wire-in from [`MetadataResult::people`].
pub trait PersonStore: Send + Sync {
    /// Upsert a person by `name`, returning its internal PK. Idempotent:
    /// re-upserting an existing name returns the same id and refreshes the
    /// `sort_name` / `provider_ids` / `thumb_url` when the new values are
    /// `Some` (so a later scan that learned the headshot fills it in
    /// without clobbering an existing value with `None`). Empty/whitespace
    /// names are rejected by the caller (the scanner trims + drops blanks).
    fn upsert_person(
        &self,
        name: &str,
        sort_name: Option<&str>,
        provider_ids: Option<&str>,
        thumb_url: Option<&str>,
    ) -> impl std::future::Future<Output = DomainResult<i64>> + Send;

    /// Replace `item`'s person links with exactly `people` (blank names
    /// dropped, de-duplicated on (name, role) by the impl). Upserts any
    /// missing person rows first, carrying each one's `thumb` /
    /// `provider_ids` / sort_name onto the row. Idempotent — a rescan that
    /// yields the same credits leaves the join unchanged.
    fn link_item_people(
        &self,
        item: MediaId,
        people: &[PersonRef],
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Every person with their item count, ordered by sort_name (falling
    /// back to name), for `/Persons`.
    fn people_with_counts(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<PersonCount>>> + Send;

    /// The single person whose `wire_id` matches, for `/Persons/{id}`.
    /// `None` when no person row carries that wire id.
    fn person_by_wire_id(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Option<Person>>> + Send;

    /// Item ids crediting the person whose `wire_id` matches — the exact
    /// `/Items?ParentId=<person id>` pivot. Empty Vec when no person row
    /// carries that wire id.
    fn item_ids_for_person(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaId>>> + Send;

    /// Every credit on `item`, in NFO order (sort_order asc, then name),
    /// for projecting the item's cast/crew onto `BaseItemDto.People`.
    fn people_for_item(
        &self,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<ItemPerson>>> + Send;

    /// T81 — people whose portrait is unresolved: `thumb_url` is NULL or a
    /// non-`http(s)` legacy path (this library's NFO `<actor><thumb>` values
    /// are all unreachable local metadata paths). The person-image backfill
    /// pulls these (newest-first by id, capped at `limit`) to resolve real
    /// portraits from TMDB. A resolved `http(s)` `thumb_url` excludes the row
    /// from the next pull, so the backfill is self-terminating.
    fn people_needing_images(
        &self,
        limit: i64,
    ) -> impl std::future::Future<Output = DomainResult<Vec<Person>>> + Send;

    /// Every `Actor` credit on any of `items`, paired with the item that
    /// carries it, so a show's or season's cast can be ranked across its
    /// episodes with [`ensemble_cast`]. Guest stars and crew are left out.
    fn actor_credits_for_items(
        &self,
        items: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<Vec<(MediaId, ItemPerson)>>> + Send;

    /// Every credit of the person whose `wire_id` matches, each paired with
    /// the item that carries it, in item order: what a person's page lists.
    /// Empty when no person row carries that wire id.
    fn credits_for_person(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<(MediaId, ItemPerson)>>> + Send;

    /// Up to `limit` people with an acting credit (`Actor` or `GuestStar`)
    /// whose name holds every one of `words` (compared lowercased), shortest
    /// name first. Nothing when `words` is empty. A database may fold only
    /// ASCII case, so a word with other letters is matched by its ASCII part
    /// and more names may come back: callers check each name.
    fn actors_named(
        &self,
        words: &[String],
        limit: u32,
    ) -> impl std::future::Future<Output = DomainResult<Vec<Person>>> + Send;

    /// The provider details kept for the person whose `wire_id` matches;
    /// `None` when none were ever fetched.
    fn person_details(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Option<PersonDetails>>> + Send;

    /// Keep `details` for `wire_id`, replacing any kept before.
    fn put_person_details(
        &self,
        wire_id: &str,
        details: &PersonDetails,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;
}

/// LIB-C3 — a studio entity row (one per distinct production/network
/// studio name). `wire_id` is the stable [`studio_wire_id`] the Jellyfin
/// DTO emits as the Studio's `Id`; the integer `id` is the internal PK
/// used by the `item_studios` join.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Studio {
    pub id: i64,
    pub name: String,
    pub wire_id: String,
}

/// LIB-C3 — one studio plus how many items carry it, for the `/Studios`
/// list (jellyfin-web shows the studio tile; the count drives library
/// stats).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StudioCount {
    pub studio: Studio,
    pub item_count: u32,
}

/// LIB-C3 — studios (production companies / TV networks) as first-class
/// entities. Split from [`MediaStore`] like [`GenreStore`] so in-memory
/// test stores that only round-trip items don't have to implement the
/// join, while the scanner (which links items to studios on write) and
/// the API (which lists studios + resolves the ParentId pivot) require
/// both bounds.
///
/// The wire id a studio row stores is [`studio_wire_id`] of its name,
/// computed at [`upsert_studio`](Self::upsert_studio) time — so the
/// `/Items?ParentId=<studio id>` pivot is an indexed `wire_id` lookup
/// (see [`item_ids_for_studio`](Self::item_ids_for_studio)) rather than
/// the legacy `/Studios` stub that aggregated `probe.album_artist`.
///
/// Unlike [`GenreStore`] there is NO backfill: `media_items` carries no
/// legacy studio column (genres backfill exists only because `probe.genre`
/// predates the join), so studios are populated purely by the scanner
/// wire-in from [`MetadataResult::studios`].
pub trait StudioStore: Send + Sync {
    /// Upsert a studio by `name`, returning its internal PK. Idempotent:
    /// re-upserting an existing name returns the same id without
    /// duplicating the row. Empty/whitespace names are rejected by the
    /// caller (the scanner trims + drops blanks before linking).
    fn upsert_studio(
        &self,
        name: &str,
    ) -> impl std::future::Future<Output = DomainResult<i64>> + Send;

    /// Replace `item`'s studio links with exactly `names` (trimmed,
    /// de-duplicated, blanks dropped by the impl). Upserts any missing
    /// studio rows first. Idempotent — a rescan that yields the same
    /// studios leaves the join unchanged.
    fn link_item_studios(
        &self,
        item: MediaId,
        names: &[String],
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Every studio with its item count, ordered by name, for `/Studios`.
    fn studios_with_counts(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<StudioCount>>> + Send;

    /// Item ids tagged with the studio whose `wire_id` matches — the exact
    /// `/Items?ParentId=<studio id>` pivot. Empty Vec when no studio row
    /// carries that wire id (so the caller renders an empty library).
    fn item_ids_for_studio(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaId>>> + Send;

    /// Every studio name on `item`, ordered by name, for projecting the
    /// item's studios onto `BaseItemDto.Studios`. Empty Vec when the item
    /// carries no studios.
    fn studios_for_item(
        &self,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<Studio>>> + Send;
}

/// LIB-C5 — a collection / box set entity row (one per distinct
/// collection name). `wire_id` is the stable [`collection_wire_id`] the
/// Jellyfin DTO emits as the BoxSet's `Id`; the integer `id` is the
/// internal PK used by the `collection_items` membership join. `kind` is
/// the box-set discriminator (`"boxset"` by default); `overview` is the
/// optional synopsis a manual create may carry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Collection {
    pub id: i64,
    pub name: String,
    pub wire_id: String,
    pub kind: String,
    pub overview: Option<String>,
}

/// LIB-C5 — one collection plus how many items it contains, for the
/// `/Collections`-style list and the BoxSet tile's `ChildCount`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollectionCount {
    pub collection: Collection,
    pub item_count: u32,
}

/// LIB-C5 — collections / box sets as first-class entities. Split from
/// [`MediaStore`] like [`GenreStore`] so in-memory test stores that only
/// round-trip items don't have to implement the join, while the scanner
/// (which links NFO `<set>` membership on write) and the API (which
/// lists box sets, resolves the ParentId pivot, surfaces the BoxSet DTO,
/// and drives the manual CRUD endpoints) require both bounds.
///
/// The wire id a collection row stores is [`collection_wire_id`] of its
/// name, computed at [`upsert_collection`](Self::upsert_collection) time
/// — so the box set itself resolves by an indexed `wire_id` lookup and
/// `/Items?ParentId=<collection id>` returns its members in `sort_order`
/// (see [`collection_items`](Self::collection_items)).
///
/// Unlike [`GenreStore`] there is NO backfill: `media_items` carries no
/// legacy collection column, so collections are populated by the scanner
/// wire-in from [`MetadataResult::collections`] and by the manual CRUD
/// endpoints — never derived from a probe column.
pub trait CollectionStore: Send + Sync {
    /// Upsert a collection by `name`, returning its internal PK.
    /// Idempotent: re-upserting an existing name returns the same id and
    /// refreshes `kind` / `overview` ONLY when a new value is supplied
    /// (so a later NFO scan doesn't clobber an operator's manual
    /// overview with `None`). Empty/whitespace names are rejected by the
    /// caller. `wire_id` is computed via [`collection_wire_id`].
    fn upsert_collection(
        &self,
        name: &str,
        kind: Option<&str>,
        overview: Option<&str>,
    ) -> impl std::future::Future<Output = DomainResult<i64>> + Send;

    /// Add `item` to the collection named by `names` (each upserted
    /// first), appending after the current max `sort_order` so members
    /// keep a stable curated order. Idempotent — re-linking an item
    /// already in the set is a no-op (PK conflict ignored). This is the
    /// scanner wire-in path: a movie's NFO `<set>` tags name the box
    /// set(s) it belongs to.
    fn link_item_collections(
        &self,
        item: MediaId,
        names: &[String],
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Every collection with its member count, ordered by name, for the
    /// `/Collections`-style list + BoxSet tiles.
    fn collections_with_counts(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<CollectionCount>>> + Send;

    /// The single collection whose `wire_id` matches, for surfacing the
    /// BoxSet `BaseItemDto` and resolving manual CRUD targets. `None`
    /// when no collection row carries that wire id.
    fn collection_by_wire_id(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Option<Collection>>> + Send;

    /// Member item ids of the collection whose `wire_id` matches, in
    /// curated `sort_order` (ties broken by item id) — the exact
    /// `/Items?ParentId=<collection id>` pivot. Empty Vec when no
    /// collection row carries that wire id (so the box set renders empty).
    fn collection_items(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaId>>> + Send;

    /// Create a collection (manual CRUD: `POST /Collections`), upserting
    /// the row and seeding it with `item_ids` (in the given order).
    /// Returns the created/existing collection so the handler can echo
    /// its wire id back as the new BoxSet's `Id`. Idempotent on the name.
    fn create_collection(
        &self,
        name: &str,
        item_ids: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<Collection>> + Send;

    /// Add `item_ids` to the collection named by `wire_id` (manual CRUD:
    /// `POST /Collections/{id}/Items`), appending after the current max
    /// `sort_order`. No-op for ids already present. Returns
    /// `Some(rows newly added)`, or `None` when no collection carries
    /// that wire id (the handler maps `None` to 404 — distinct from the
    /// `MediaId`-keyed [`DomainError::NotFound`]).
    fn add_collection_items(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<Option<u64>>> + Send;

    /// Remove `item_ids` from the collection named by `wire_id` (manual
    /// CRUD: `DELETE /Collections/{id}/Items`). Returns
    /// `Some(rows actually removed)`, or `None` when no collection
    /// carries that wire id (the handler maps `None` to 404).
    fn remove_collection_items(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<Option<u64>>> + Send;
}

/// T70 — a playlist header row. Unlike a [`Collection`], a playlist is
/// user-owned, ordered, and may hold the same item more than once, so its
/// `wire_id` is a fresh random id (not a hash of the name — names collide
/// and duplicate). Membership lives in `playlist_items`, each row carrying
/// its own [`PlaylistEntry::entry_id`] so the client's per-entry remove /
/// reorder (Jellyfin's `EntryIds` + `Move`) target one specific slot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Playlist {
    pub id: i64,
    pub wire_id: String,
    pub name: String,
    /// The creating user's id (`user.id.0.simple()`), or `None` for a
    /// server-owned playlist. Jellyfin scopes playlists to their owner.
    pub owner_user_id: Option<String>,
    /// Jellyfin `MediaType` — `Audio` for a music queue, else `Video`.
    pub media_type: String,
}

/// T70 — one ordered playlist membership: the media item plus the stable
/// per-entry id the client uses to remove or move exactly this slot (the
/// same item may appear more than once, so the media id alone can't
/// identify a slot). `entry_id` is Jellyfin's `PlaylistItemId`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistEntry {
    pub entry_id: String,
    pub item_id: MediaId,
}

/// T9-series — enriched, provider-sourced metadata for a Series *container*.
///
/// pharos has no `media_items` row for a show (Series/Season are synthesised
/// from their episodes' [`SeriesInfo`]), so series-level metadata can't hang
/// off the episode match columns the way movie/episode enrichment does. This
/// is its own table keyed by [`SeriesInfo::series_key`] — the same identity
/// the synthesised Series wire id hashes on — so the API can look a show's
/// overview / genres / rating / poster back up when it builds the folder tile.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SeriesMetadata {
    /// [`SeriesInfo::series_key`] — `series_folder` when present, else
    /// `series_name`. Primary key.
    pub series_key: String,
    /// The show's display name at enrichment time (for logs / fallback).
    pub series_name: String,
    /// Which provider matched (`"tvdb"`). `None` until first matched.
    pub match_provider: Option<String>,
    /// The matched id on `match_provider`.
    pub match_external_id: Option<String>,
    /// Match state, mirroring the `media_items` discipline: `"search"` (an
    /// online match), `"none"` (searched, nothing over the confidence floor —
    /// don't re-search until the TTL), or `"manual"` (an operator override the
    /// enricher must never clobber). `None` = never matched = eligible now.
    pub match_source: Option<String>,
    /// Confidence of the accepted match (0.0-1.0).
    pub match_confidence: Option<f32>,
    /// Unix seconds of the last enrichment attempt; drives the TTL re-admit.
    pub metadata_refreshed_at: Option<i64>,
    pub overview: Option<String>,
    pub community_rating: Option<f32>,
    /// First-aired date, Unix seconds.
    pub premiere_date: Option<i64>,
    pub official_rating: Option<String>,
    /// The language the SHOW was made in. Providers report it on the series
    /// record and never per episode — it is a property of the show — so an
    /// episode's own `MediaMetadata::original_language` is always `None` and
    /// the `OriginalLanguage` audio preference resolves TV through here.
    pub original_language: Option<String>,
    pub genres: Vec<String>,
    pub studios: Vec<String>,
    pub provider_ids: ProviderIds,
    /// [`pharos_cache`] locator for the cached poster (Primary). `None` when no
    /// poster was fetched; the API then falls back to a representative episode
    /// frame (see the images route).
    pub poster_locator: Option<String>,
    /// Locator for the cached backdrop (Backdrop), same fallback semantics.
    pub backdrop_locator: Option<String>,
    /// The show's IMDb and Rotten Tomatoes scores. Written only by
    /// [`RatingsStore::set_ratings`]; an upsert leaves them alone.
    pub ratings: ExternalRatings,
    /// Spec 033 (V891): `"ambiguous"` when the match was a close call between
    /// same-named shows, for an admin to check. Every upsert writes it, so a
    /// later clear decision (or a manual match) clears it.
    pub match_flag: Option<String>,
    /// The candidate the flagged match beat, on `match_provider`.
    pub match_runner_up_id: Option<String>,
    /// That candidate's score in the decision that flagged the match.
    pub match_runner_up_score: Option<f32>,
    /// The fields an admin edited, which the enricher's upsert keeps
    /// (ADR-0097). Written only by [`MetadataEditStore::edit_metadata`].
    pub locked: LockedFields,
}

/// T9-series — one distinct show that needs (or is due for re-)enrichment,
/// derived from its episodes' [`SeriesInfo`]. `series_year` is the max year
/// seen across the show's episodes (disambiguates same-name reboots).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeriesMatchCandidate {
    pub series_key: String,
    pub series_name: String,
    pub series_year: Option<u32>,
}

/// T9-series — series-container metadata as a first-class table, split from
/// [`MediaStore`] like [`CollectionStore`]/[`GenreStore`] so in-memory test
/// stores that only round-trip items don't have to implement it. The
/// background enricher (T9) populates it from TVDB; the Jellyfin items API
/// reads it when it synthesises a Series folder tile.
pub trait SeriesMetadataStore: Send + Sync {
    /// Distinct shows eligible for enrichment: those with no metadata row yet,
    /// or whose last attempt predates `ttl_cutoff` — excluding `manual`
    /// overrides. Mirrors [`MediaStore::items_needing_match`]'s filter, over
    /// the synthesised-from-episodes series identity. At most `limit` rows.
    fn series_needing_match(
        &self,
        limit: i64,
        ttl_cutoff: i64,
    ) -> impl std::future::Future<Output = DomainResult<Vec<SeriesMatchCandidate>>> + Send;

    /// Upsert a show's metadata by `series_key` (insert or replace). Idempotent
    /// — re-running an enrichment pass overwrites the prior provider record.
    fn upsert_series_metadata(
        &self,
        meta: SeriesMetadata,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Batch-fetch metadata for the given `series_key`s, keyed by `series_key`
    /// (missing keys are simply absent). Batched so building a Series *list*
    /// (hundreds of tiles) is one query, not N.
    fn series_metadata_by_keys(
        &self,
        keys: &[String],
    ) -> impl std::future::Future<
        Output = DomainResult<std::collections::HashMap<String, SeriesMetadata>>,
    > + Send;

    /// Make every show and episode whose match came from a search, or that a
    /// search found nothing for, eligible again at once, regardless of the
    /// TTL. Used when the matcher that chose them has changed (B557). NFO and
    /// manual matches are left alone. Returns the rows re-admitted (shows +
    /// episodes).
    fn readmit_searched_tv(&self) -> impl std::future::Future<Output = DomainResult<u64>> + Send;
}

/// Spec 033 — who wrote a [`SeriesOverride`]. A `Scanner` row records a
/// decision the scanner made once and must not remake (which group of a split
/// folder keeps the plain folder key); an `Admin` row is a hand fix and always
/// wins over a `Scanner` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideSource {
    Scanner,
    Admin,
}

impl OverrideSource {
    /// The `series_overrides.source` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scanner => "scanner",
            Self::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "scanner" => Some(Self::Scanner),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

/// Spec 033 (V893, V896) — a grouping decision a rescan must not undo: the
/// files of `series_folder` (one file when `path` is set) belong to
/// `target_key`. A folder-wide `Scanner` row whose `target_key` is the folder
/// itself names the group that keeps the plain key, by `target_year`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesOverride {
    pub id: i64,
    pub series_folder: String,
    pub path: Option<String>,
    pub target_key: String,
    pub target_name: Option<String>,
    pub target_year: Option<u32>,
    pub source: OverrideSource,
    pub created_by: Option<String>,
    pub created_at: i64,
}

impl SeriesOverride {
    /// An admin's "keep together" for `folder` (V896): the folder is one show
    /// whatever years its files state. Told apart from an owner row by having
    /// no `target_year`.
    pub fn keep_together(folder: &str, by: Option<String>, at: i64) -> Self {
        Self {
            id: 0,
            series_folder: folder.to_string(),
            path: None,
            target_key: folder.to_string(),
            target_name: None,
            target_year: None,
            source: OverrideSource::Admin,
            created_by: by,
            created_at: at,
        }
    }

    /// Whether this row is a [`Self::keep_together`].
    pub fn keeps_together(&self) -> bool {
        self.source == OverrideSource::Admin
            && self.path.is_none()
            && self.target_key == self.series_folder
            && self.target_year.is_none()
    }
}

/// Spec 033 — an episode row's identity as stored: what the scanner diffs its
/// split plan against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesIdentityRow {
    pub path: String,
    pub series_folder: Option<String>,
    /// `None` reads as the folder.
    pub series_key: Option<String>,
    pub series_year: Option<u32>,
}

/// Spec 033 (V891) — one stored episode of a show, the local side of an
/// episode-fit score.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesEpisodeRow {
    pub id: MediaId,
    pub path: String,
    /// Stored episode title (the provider's, or the local resolver's).
    pub title: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    /// Stored air date, unix seconds.
    pub premiere_date: Option<i64>,
    pub match_source: Option<String>,
    pub match_provider: Option<String>,
    pub match_external_id: Option<String>,
}

/// Spec 033 — one row's new identity. `series_key: None` returns the row to
/// its folder's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesKeyUpdate {
    pub path: String,
    pub series_key: Option<String>,
    pub series_year: Option<u32>,
}

/// Spec 033 — the store side of deciding which show a file belongs to. Every
/// method has a do-nothing default so in-memory test stores need not care;
/// the sqlx stores implement them all.
pub trait SeriesIdentityStore: Send + Sync {
    /// Every override for these folders.
    fn series_overrides(
        &self,
        _folders: &[String],
    ) -> impl std::future::Future<Output = DomainResult<Vec<SeriesOverride>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// Insert `o`, unless a row for the same folder (folder-wide) or path and
    /// source exists, which is kept. Returns whether a row was inserted.
    fn insert_series_override(
        &self,
        _o: SeriesOverride,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send {
        async { Ok(false) }
    }

    /// Every override, newest first (spec 033 §7).
    fn all_series_overrides(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<SeriesOverride>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// Write `o` as the `admin` row for its folder (folder-wide) or path,
    /// replacing any admin row there; `scanner` rows are kept. Returns its id.
    fn replace_admin_override(
        &self,
        _o: SeriesOverride,
    ) -> impl std::future::Future<Output = DomainResult<i64>> + Send {
        async { Ok(0) }
    }

    /// Delete override `id`, returning it as it was; `None` when absent.
    fn delete_series_override(
        &self,
        _id: i64,
    ) -> impl std::future::Future<Output = DomainResult<Option<SeriesOverride>>> + Send {
        async { Ok(None) }
    }

    /// Every show whose stored match is flagged ambiguous (V891), by key.
    fn flagged_series_keys(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<String>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// Clear the own manual match of each of `ids` that has one, returning
    /// `(id, its external id)` for each row cleared, by id.
    fn clear_manual_matches(
        &self,
        _ids: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<Vec<(MediaId, String)>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// The stored identity of every episode under `root_prefix`.
    fn series_identity_rows(
        &self,
        _root_prefix: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<SeriesIdentityRow>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// Write each row's key and year. Returns how many rows changed.
    fn set_series_keys(
        &self,
        _updates: &[SeriesKeyUpdate],
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send {
        async { Ok(0) }
    }

    /// Every stored episode whose identity key is `series_key`.
    fn series_episodes(
        &self,
        _series_key: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<SeriesEpisodeRow>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// The premiere year of each stored show match, by series key.
    fn series_premiere_years(
        &self,
        _keys: &[String],
    ) -> impl std::future::Future<Output = DomainResult<std::collections::HashMap<String, u32>>> + Send
    {
        async { Ok(std::collections::HashMap::new()) }
    }

    /// The keys in `keys` whose stored show match is flagged ambiguous (V891).
    fn ambiguous_series(
        &self,
        _keys: &[String],
    ) -> impl std::future::Future<Output = DomainResult<std::collections::HashSet<String>>> + Send
    {
        async { Ok(std::collections::HashSet::new()) }
    }

    /// Mark every non-manual episode of `series_key` for reconciliation at `at`; returns rows changed.
    fn mark_series_reconcile(
        &self,
        _series_key: &str,
        _at: i64,
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send {
        async { Ok(0) }
    }

    /// Mark every non-manual episode in `ids` for reconciliation at `at`; returns rows changed.
    fn mark_reconcile_items(
        &self,
        _ids: &[MediaId],
        _at: i64,
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send {
        async { Ok(0) }
    }

    /// Mark every non-manual episode at one of `paths` for reconciliation at `at`; returns rows changed.
    fn mark_reconcile_paths(
        &self,
        _paths: &[String],
        _at: i64,
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send {
        async { Ok(0) }
    }

    /// Episode `(id, mark)` pairs pending reconciliation, ordered by mark then id, at most `limit`.
    fn series_reconcile_pending(
        &self,
        _limit: i64,
    ) -> impl std::future::Future<Output = DomainResult<Vec<(MediaId, i64)>>> + Send {
        async { Ok(Vec::new()) }
    }

    /// Clear `id`'s reconciliation mark only when it still equals `at`; returns whether a row changed.
    fn clear_series_reconcile(
        &self,
        _id: MediaId,
        _at: i64,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send {
        async { Ok(false) }
    }

    /// Re-admit searched or unmatched `series_metadata` rows in `keys` by clearing `metadata_refreshed_at`.
    fn readmit_series(
        &self,
        _keys: &[String],
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send {
        async { Ok(0) }
    }

    /// Delete `id`'s artwork rows that a provider wrote (any source but
    /// `local`), returning each deleted `(role, locator)` so the caller can
    /// remove the cached file. Local sidecar rows stay.
    fn delete_provider_artwork(
        &self,
        _id: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<(String, String)>>> + Send {
        async { Ok(Vec::new()) }
    }
}

/// A provider's title and description for one show or episode in one
/// language (ADR-0062). `title` and `overview` both `None` records a language
/// the provider was asked for and does not have, so it is not asked again on
/// every pass. `is_original` marks the provider's base-record text: the
/// language the record was written in, kept so "original" stays recoverable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalizedText {
    /// ISO 639-2 three-letter code as the provider names it (`eng`, `jpn`).
    pub language: String,
    pub title: Option<String>,
    pub overview: Option<String>,
    pub is_original: bool,
}

/// What a [`LocalizedText`] row describes: a stored episode, or a show by
/// its [`SeriesMetadata::series_key`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TranslationOwner {
    Item(MediaId),
    Series(String),
}

/// A stored show or episode that has no [`LocalizedText`] row yet for
/// `language`, with what is needed to ask the provider for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationGap {
    pub owner: TranslationOwner,
    /// The matched provider (`"tvdb"`).
    pub provider: String,
    /// The SERIES id on `provider` (an episode is addressed by its series
    /// plus season and episode number, the way enrichment fetches it).
    pub series_external_id: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub language: String,
}

/// Per-language provider text for shows and episodes (ADR-0062). Split from
/// [`MediaStore`] like [`RatingsStore`] so in-memory test stores don't have to
/// implement it.
pub trait MetadataTranslationStore: Send + Sync {
    /// Insert or replace `owner`'s rows for each text's language, stamped
    /// `fetched_at` (unix seconds).
    fn upsert_translations(
        &self,
        owner: &TranslationOwner,
        texts: &[LocalizedText],
        fetched_at: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Every stored row for `owners` whose language is one of `languages`, or
    /// that is the original (`is_original`) when `with_original` is set.
    /// Batched: one query for a whole list page.
    fn translations_for(
        &self,
        owners: &[TranslationOwner],
        languages: &[String],
        with_original: bool,
    ) -> impl std::future::Future<Output = DomainResult<Vec<(TranslationOwner, LocalizedText)>>> + Send;

    /// Shows and episodes matched on `provider` (`search`/`nfo_id`/`manual`
    /// matches with an external id) that have no row for `language`, or whose
    /// row recording a missing translation predates `missing_cutoff`. Shows
    /// first, then episodes, at most `limit`.
    fn translation_gaps(
        &self,
        provider: &str,
        language: &str,
        missing_cutoff: i64,
        limit: i64,
    ) -> impl std::future::Future<Output = DomainResult<Vec<TranslationGap>>> + Send;

    /// Delete every stored row of `owner`; returns how many.
    fn delete_translations(
        &self,
        _owner: &TranslationOwner,
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send {
        async { Ok(0) }
    }
}

/// What a ratings lookup is for: a stored film, or a show by its
/// [`SeriesMetadata::series_key`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RatingsTarget {
    Item(MediaId),
    Series(String),
}

/// A film or show due a ratings lookup: its IMDb id when one is stored,
/// else its title and year to search by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RatingsSubject {
    pub target: RatingsTarget,
    pub imdb_id: Option<String>,
    pub title: String,
    pub year: Option<u32>,
}

/// Scores from a ratings source, kept apart from the rows a scan writes.
/// Split from [`MediaStore`] like [`SeriesMetadataStore`] so in-memory test
/// stores don't have to implement it.
pub trait RatingsStore: Send + Sync {
    /// Films, then shows with a [`SeriesMetadata`] row, never looked up or
    /// last looked up before `ttl_cutoff` (unix seconds), never-looked-up
    /// first. At most `limit`.
    fn needing_ratings(
        &self,
        limit: i64,
        ttl_cutoff: i64,
    ) -> impl std::future::Future<Output = DomainResult<Vec<RatingsSubject>>> + Send;

    /// Record a lookup's scores (both `None` when it found nothing) and when
    /// it ran. A target with no row is a no-op.
    fn set_ratings(
        &self,
        target: &RatingsTarget,
        ratings: ExternalRatings,
        fetched_at: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;
}

/// The style director's effect plan for one subtitle track of a video item
/// (spec 028). The signature fields (`source_*`, `sidecar_*`) are what the
/// plan was read against: when the file's current signature differs the plan
/// is stale and the item is styled again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleStyling {
    pub item_id: MediaId,
    /// The subtitle stream (or sidecar slot) the plan was made from.
    pub source_index: u32,
    pub source_mtime: i64,
    pub source_size: u64,
    /// The sidecar file's signature; `None` when the source is an embedded stream.
    pub sidecar_mtime: Option<i64>,
    pub sidecar_size: Option<u64>,
    pub director_version: u32,
    pub outcome: String,
    /// The plan as JSON; `None` for a version-only row (an undecodable file
    /// or no usable source), kept so the item is not retried every pass.
    pub plan_json: Option<String>,
    pub styled_at: i64,
}

/// One item's stored subtitle signal pass (spec 028, B1202): the audio
/// measured per subtitle line, kept so a new director re-directs from it
/// instead of decoding the audio again. `source_*` is the video file's
/// signature and `audio_stream` the stream analysed; `signals_json` holds the
/// line windows and their measures, opaque to the store. `signals_version`
/// names the signal pass that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleSignalsRow {
    pub item_id: MediaId,
    pub source_mtime: i64,
    pub source_size: u64,
    pub audio_stream: Option<u32>,
    pub signals_version: u32,
    pub signals_json: String,
    pub measured_at: i64,
}

/// Storage for [`SubtitleStyling`] rows. Split from [`MediaStore`] like
/// [`RatingsStore`] so in-memory test stores don't have to implement it.
pub trait SubtitleStylingStore: Send + Sync {
    /// Upsert by `(item_id, source_index)`, and delete the item's other rows:
    /// an item has one styled track, so a new source choice replaces the old
    /// one rather than leaving a stale plan beside it.
    fn put_subtitle_styling(
        &self,
        row: SubtitleStyling,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// The item's row, or `None` when it was never styled. Callers compare
    /// its signature with the file's before using `plan_json`.
    fn subtitle_styling(
        &self,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Option<SubtitleStyling>>> + Send;

    /// Every row with `plan_json` always `None`: the backfill pass only needs
    /// the signatures and version to skip finished items, and the plans are
    /// the bulk of the data.
    fn subtitle_styling_index(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<SubtitleStyling>>> + Send;

    /// Upsert the item's stored signal pass (one per item).
    fn put_subtitle_signals(
        &self,
        row: SubtitleSignalsRow,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// The item's stored signal pass, or `None`. Callers compare its
    /// signature, stream and version before using it.
    fn subtitle_signals(
        &self,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Option<SubtitleSignalsRow>>> + Send;
}

/// One subtitle track's check against its video (spec 040). Keyed by item and
/// `source_key` (`stream:<index>` for an embedded stream, `sidecar:<hash>` for
/// a sidecar file, so a new sidecar beside it does not move the key). The
/// signature fields are what the check read; a mismatch, or an older
/// `check_version`, means the track is checked again (FR-015).
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleCheckRow {
    pub item_id: MediaId,
    pub source_key: String,
    pub source_mtime: i64,
    pub source_size: u64,
    /// The sidecar file's signature; `None` for an embedded stream.
    pub sidecar_mtime: Option<i64>,
    pub sidecar_size: Option<u64>,
    pub check_version: u32,
    /// `fits`, `retimed`, `wrong_video`, `segmented` or `unknown`; `None`
    /// while an aligner failure waits for its retry (FR-015a).
    pub verdict: Option<String>,
    /// The reason with its numbers, or the last aligner error while pending.
    pub reason: String,
    /// The correction for a `retimed` track.
    pub offset_ms: Option<i64>,
    pub ratio: Option<f64>,
    /// Every probe and decoy score per candidate tried, opaque to the store.
    pub scores_json: Option<String>,
    /// Aligner failures so far (FR-015a).
    pub attempts: u32,
    /// Not before this unix second, while `verdict` is `None`.
    pub retry_at: Option<i64>,
    pub checked_at: i64,
    /// A timing-only check's correction (FR-026, migration 0083): JSON
    /// `[{"from_ms", "offset_ms"}, ...]`, keyed by the subtitle time of each
    /// piece's first cue; `None` for every other row.
    pub pieces_json: Option<String>,
}

/// Storage for [`SubtitleCheckRow`]s. Split from [`MediaStore`] like
/// [`SubtitleStylingStore`].
pub trait SubtitleCheckStore: Send + Sync {
    /// Upsert by `(item_id, source_key)`.
    fn put_subtitle_check(
        &self,
        row: SubtitleCheckRow,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// The item's rows, ordered by `source_key`.
    fn subtitle_checks(
        &self,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<SubtitleCheckRow>>> + Send;

    /// Every row with `scores_json` always `None`, for the backfill to skip
    /// finished tracks.
    fn subtitle_check_index(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<SubtitleCheckRow>>> + Send;
}

/// T70 — playlists as first-class, user-owned, ordered item containers.
/// Split from [`MediaStore`] like [`CollectionStore`] so in-memory test
/// stores that only round-trip items don't have to implement the join.
///
/// A playlist resolves as a Jellyfin `Playlist` folder item by its
/// `wire_id`; `GET /Playlists/{id}/Items` (and the `/Items?ParentId=`
/// pivot) returns its members in curated order. Every mutating method that
/// targets a playlist by `wire_id` returns `Option`: `None` means no
/// playlist carries that id (the handler maps it to 404), distinct from a
/// `MediaId`-keyed [`DomainError::NotFound`].
pub trait PlaylistStore: Send + Sync {
    /// Create a playlist owned by `owner_user_id` (None = server-owned),
    /// seeding it with `item_ids` in order. Returns the created row so the
    /// handler can echo its `wire_id` as the new item's `Id`.
    fn create_playlist(
        &self,
        name: &str,
        owner_user_id: Option<&str>,
        media_type: &str,
        item_ids: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<Playlist>> + Send;

    /// The playlist whose `wire_id` matches, or `None`.
    fn playlist_by_wire_id(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Option<Playlist>>> + Send;

    /// Every playlist owned by `owner_user_id` (server-owned rows always
    /// included), ordered by name — the `/Items?IncludeItemTypes=Playlist`
    /// and Playlists-view listing.
    fn playlists_for_owner(
        &self,
        owner_user_id: Option<&str>,
    ) -> impl std::future::Future<Output = DomainResult<Vec<Playlist>>> + Send;

    /// Ordered members of the playlist whose `wire_id` matches, in curated
    /// order. Empty Vec when the playlist doesn't exist (renders empty).
    fn playlist_entries(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<PlaylistEntry>>> + Send;

    /// Append `item_ids` to the playlist named by `wire_id`, each as a new
    /// entry (duplicates allowed — a playlist can hold an item twice).
    /// Returns `Some(entries added)`, or `None` when the wire id matches no
    /// playlist.
    fn add_playlist_items(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<Option<u64>>> + Send;

    /// [`Self::add_playlist_items`], but only while the playlist then holds
    /// at most `cap` entries: the count and the append run in one
    /// transaction that locks the playlist, so two appends, from this server
    /// or another sharing the store, cannot both take the last slots.
    /// Answers `Some(Ok(added))`, `Some(Err(held))` when it would pass `cap`
    /// (nothing is written), or `None` for no such playlist.
    fn add_playlist_items_within(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
        cap: u64,
    ) -> impl std::future::Future<Output = DomainResult<Option<Result<u64, u64>>>> + Send;

    /// Remove the entries whose `entry_id` is in `entry_ids` from the
    /// playlist named by `wire_id`, then re-pack the remaining order.
    /// Returns `Some(entries removed)`, or `None` when the wire id matches
    /// no playlist.
    fn remove_playlist_entries(
        &self,
        wire_id: &str,
        entry_ids: &[String],
    ) -> impl std::future::Future<Output = DomainResult<Option<u64>>> + Send;

    /// Move the entry `entry_id` to `new_index` (clamped to the valid
    /// range) within the playlist named by `wire_id`, re-packing the order.
    /// `None` = no such playlist; `Some(false)` = playlist exists but has no
    /// such entry; `Some(true)` = moved.
    fn move_playlist_entry(
        &self,
        wire_id: &str,
        entry_id: &str,
        new_index: usize,
    ) -> impl std::future::Future<Output = DomainResult<Option<bool>>> + Send;

    /// Delete the playlist named by `wire_id` (and cascade its entries).
    /// Returns `Some(())` when a row was deleted, `None` otherwise.
    fn delete_playlist(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Option<()>>> + Send;
}

/// LIB-C6 — a tag entity row (one per distinct tag name). `wire_id` is the
/// stable [`tag_wire_id`] the Jellyfin DTO emits for a synthesised Tag
/// item; the integer `id` is the internal PK used by the `item_tags`
/// join.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tag {
    pub id: i64,
    pub name: String,
    pub wire_id: String,
}

/// LIB-C6 — one tag plus how many items carry it, for a `/Tags`-style
/// list + the tag tile's child count.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagCount {
    pub tag: Tag,
    pub item_count: u32,
}

/// LIB-C6 — tags as first-class entities. Split from [`MediaStore`] like
/// [`GenreStore`] so in-memory test stores that only round-trip items
/// don't have to implement the join, while the scanner (which links NFO
/// `<tag>` + filename quality/source tokens on write) and the API (which
/// lists tags, resolves the ParentId pivot, projects the item's `Tags`,
/// and drives the manual add/remove endpoints) require both bounds.
///
/// The wire id a tag row stores is [`tag_wire_id`] of its name, computed
/// at [`upsert_tag`](Self::upsert_tag) time — so the
/// `/Items?ParentId=<tag id>` pivot is an indexed `wire_id` lookup (see
/// [`item_ids_for_tag`](Self::item_ids_for_tag)).
///
/// Unlike [`GenreStore`] there is NO backfill: `media_items` carries no
/// legacy tag column (genres backfill exists only because `probe.genre`
/// predates the join), so tags are populated by the scanner wire-in from
/// [`MetadataResult::tags`] and by the manual add/remove endpoints.
///
/// Two mutation paths share the join: [`link_item_tags`](Self::link_item_tags)
/// replaces an item's tags *wholesale* (the scanner rescan path — a
/// dropped `<tag>` clears its stale link), while
/// [`add_item_tags`](Self::add_item_tags) /
/// [`remove_item_tags`](Self::remove_item_tags) mutate the set
/// *incrementally* (the manual `POST`/`DELETE /Items/{id}/Tags` path,
/// which must not clobber tags the operator didn't name).
pub trait TagStore: Send + Sync {
    /// Upsert a tag by `name`, returning its internal PK. Idempotent:
    /// re-upserting an existing name returns the same id without
    /// duplicating the row. Empty/whitespace names are rejected by the
    /// caller (the scanner trims + drops blanks before linking).
    fn upsert_tag(&self, name: &str)
        -> impl std::future::Future<Output = DomainResult<i64>> + Send;

    /// Replace `item`'s tag links with exactly `names` (trimmed,
    /// de-duplicated, blanks dropped by the impl). Upserts any missing
    /// tag rows first. Idempotent — a rescan that yields the same tags
    /// leaves the join unchanged. This is the scanner wire-in path.
    fn link_item_tags(
        &self,
        item: MediaId,
        names: &[String],
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Manual CRUD: add `names` to `item`'s tags (each upserted first)
    /// WITHOUT touching tags the item already carries. Idempotent —
    /// re-adding a tag already present is a no-op. Returns the count of
    /// links newly created. The `POST /Items/{id}/Tags` path.
    fn add_item_tags(
        &self,
        item: MediaId,
        names: &[String],
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send;

    /// Manual CRUD: remove `names` from `item`'s tags, leaving the rest
    /// intact. A name the item doesn't carry is a no-op. The tag *row*
    /// stays (it may still be linked to other items); only the join link
    /// is dropped. Returns the count of links actually removed. The
    /// `DELETE /Items/{id}/Tags` path.
    fn remove_item_tags(
        &self,
        item: MediaId,
        names: &[String],
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send;

    /// Every tag with its item count, ordered by name, for a `/Tags`
    /// list + the aggregate search hints.
    fn tags_with_counts(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<TagCount>>> + Send;

    /// Item ids carrying the tag whose `wire_id` matches — the exact
    /// `/Items?ParentId=<tag id>` pivot. Empty Vec when no tag row carries
    /// that wire id (so the caller renders an empty library).
    fn item_ids_for_tag(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaId>>> + Send;

    /// Every tag name on `item`, ordered by name, for projecting onto
    /// `BaseItemDto.Tags`. Empty Vec when the item carries no tags.
    fn tags_for_item(
        &self,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<Tag>>> + Send;
}

/// LIB-C1 — the typed kind of a top-level library, driving the Jellyfin
/// `CollectionType` a `/Library/VirtualFolders` / `/Library/MediaFolders`
/// entry advertises. `Mixed` is the back-compat default for a plain
/// `[media].roots` entry that didn't declare a kind (matches the legacy
/// single "All Media / mixed" stub).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LibraryKind {
    Movies,
    TvShows,
    Music,
    /// 004-books / FR-005 — a library of ebooks, comics and PDFs. `books` is a
    /// `CollectionType` the deployed jellyfin-web bundle already understands, so
    /// the client renders a book grid rather than a video grid.
    Books,
    #[default]
    Mixed,
}

impl LibraryKind {
    /// The Jellyfin `CollectionType` wire token. `Mixed` serialises as
    /// `"mixed"` — the same value the legacy stub emitted, so existing
    /// clients keep resolving the view.
    pub fn collection_type(self) -> &'static str {
        match self {
            LibraryKind::Movies => "movies",
            LibraryKind::TvShows => "tvshows",
            LibraryKind::Music => "music",
            LibraryKind::Books => "books",
            LibraryKind::Mixed => "mixed",
        }
    }

    /// Parse a config / wire token (case-insensitive) into a kind.
    /// Unknown / empty tokens fall back to [`LibraryKind::Mixed`] so a
    /// typo never crashes startup — the operator just gets a mixed view.
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "movies" | "movie" => LibraryKind::Movies,
            "tvshows" | "tvshow" | "tv" | "shows" | "series" => LibraryKind::TvShows,
            "music" | "audio" => LibraryKind::Music,
            "books" | "book" => LibraryKind::Books,
            _ => LibraryKind::Mixed,
        }
    }
}

/// LIB-C1 — a typed top-level library: one per configured media root.
/// `wire_id` is the stable 32-hex `library_id_for_root(root_path)` the
/// Jellyfin views/virtual-folder DTOs already emit as a library `Id`, so
/// existing client URLs survive promoting the single "All Media" stub to
/// real per-root typed libraries. The integer `id` is the internal PK;
/// `media_items.library_id` references it after the path-prefix backfill.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Library {
    pub id: i64,
    pub name: String,
    pub root_path: String,
    pub kind: LibraryKind,
    pub wire_id: String,
}

/// Outcome of [`LibraryStore::backfill_library_ids`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LibraryBackfill {
    /// Items that now belong to some library.
    pub assigned: u64,
    /// Rows whose `library_id` this run changed.
    pub changed: u64,
}

/// LIB-C1 — typed libraries as first-class rows. Split from
/// [`MediaStore`] so in-memory test stores that only round-trip items
/// don't have to implement library reconciliation. Reconciled from
/// `[media]` config at boot (one row per root), then
/// [`backfill_library_ids`](Self::backfill_library_ids) stamps each
/// existing `media_items.library_id` by path-prefix.
pub trait LibraryStore: Send + Sync {
    /// Upsert a library by its unique `root_path`, returning its internal
    /// PK. Idempotent: re-upserting the same root updates the name/kind
    /// (config may have changed) and returns the existing id without
    /// duplicating the row. `wire_id` is supplied by the caller (computed
    /// from the root via the DTO's `library_id_for_root` so the hash
    /// lives at the API boundary, not in the store).
    fn upsert_library(
        &self,
        name: &str,
        root_path: &str,
        kind: LibraryKind,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<i64>> + Send;

    /// Every configured library, ordered by name, for
    /// `/Library/VirtualFolders` + `/Library/MediaFolders` + the view list.
    fn libraries(&self) -> impl std::future::Future<Output = DomainResult<Vec<Library>>> + Send;

    /// Delete the library identified by its unique `root_path`. Idempotent
    /// (deleting an absent root is a no-op). The `media_items` under that
    /// path keep their rows — only the typed grouping is removed; their
    /// `library_id` is cleared on the next `backfill_library_ids`.
    fn delete_library(
        &self,
        root_path: &str,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Path-boundary-safe backfill: assign `media_items.library_id` for
    /// every item whose path is strictly under the library's `root_path`
    /// (so `/media/movies` never claims `/media/movies-4k`). Idempotent —
    /// re-running re-points each item at the library covering its path.
    /// Returns how many items belong to some library and how many rows this
    /// run actually rewrote; a repeat over an unchanged library rewrites none.
    fn backfill_library_ids(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<LibraryBackfill>> + Send;

    /// Item ids belonging to the library whose `wire_id` matches — the
    /// exact `/Items?ParentId=<library id>` pivot. Empty Vec when no
    /// library row carries that wire id.
    fn item_ids_for_library(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaId>>> + Send;

    /// Whether any item belongs to the library whose `wire_id` matches:
    /// [`Self::item_ids_for_library`] is non-empty, without reading the ids.
    fn library_has_items(
        &self,
        wire_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// The `wire_id` of the library `item` belongs to. `None` when the item
    /// is in no library or does not exist.
    fn library_wire_id_of(
        &self,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Option<String>>> + Send;
}

/// Parent-show / season / episode metadata for items the scanner
/// promoted to `MediaKind::Episode`. `season_number` + `episode_number`
/// fall back to None when the path didn't yield them but the
/// containing dir still flagged as a season layout.
///
/// LIB-C11 — series identity is keyed on the **show folder path**
/// (`series_folder`), not the bare `series_name`, so two distinct shows
/// that happen to share a name (`Show G (1980)` vs `Show G (2014)`) get
/// distinct synthesised Series/Season wire ids and don't interleave
/// their episodes. `series_folder` is the canonical filesystem path of
/// the directory that holds the season dirs / episode files (captured by
/// the scanner). `series_year` is parsed from a `Show Name (YYYY)` folder
/// convention so clients can disambiguate the two shows visually. Both
/// are `Option` and additive: rows scanned before C11 (or items whose
/// path didn't yield a folder) decode with `None` and fall back to the
/// legacy name-keyed identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeriesInfo {
    pub series_name: String,
    pub season_number: Option<u32>,
    pub episode_number: Option<u32>,
    /// LIB-C11 — canonical filesystem path of the show's root folder
    /// (the closest non-"Season NN" ancestor of the episode). `None` for
    /// legacy rows; the wire-id helpers fall back to `series_name` then.
    pub series_folder: Option<String>,
    /// LIB-C11 — release year parsed from a `Show Name (YYYY)` folder
    /// name, surfaced as `ProductionYear` so same-name shows are
    /// distinguishable in clients. `None` when the folder carries no year.
    pub series_year: Option<u32>,
    /// Spec 033 (V893) — the identity key a split folder's group was given
    /// (`"{folder}\u{1f}{YYYY}"`), or the folder itself. `None` until the
    /// scanner or the store says, which reads as the folder. Never a path:
    /// file lookups (`tvshow.nfo`, folder art) use `series_folder`.
    pub series_key: Option<String>,
}

impl SeriesInfo {
    /// LIB-C11 — the identity key the synthesised Series/Season wire ids
    /// hash on. Prefers the split key, then the stable, per-show-on-disk
    /// `series_folder`; falls back to `series_name` for legacy rows lacking a
    /// folder so pre-backfill client URLs keep resolving.
    pub fn series_key(&self) -> &str {
        self.identity_folder().unwrap_or(&self.series_name)
    }

    /// The folder-shaped key the wire-id helpers take as their `folder`
    /// argument: the split key, else the folder, and `None` for a legacy row
    /// with no folder (whose key is its name, hashed the legacy way). A split
    /// key is only ever given to a row that has a folder.
    pub fn identity_folder(&self) -> Option<&str> {
        let folder = self.series_folder.as_deref()?;
        Some(self.series_key.as_deref().unwrap_or(folder))
    }
}

/// An EXACT video frame rate, as the rational `num/den` the container
/// actually declares (24000/1001, not 23.976).
///
/// ## Why this type exists (B-class: segment-boundary stutter)
///
/// HLS segments are independent transcodes seeked to their own boundary. For
/// consecutive segments to butt-join without a duplicated or dropped frame,
/// every boundary must land EXACTLY on a source frame, and consecutive
/// boundaries must differ by a whole number of frames. Two properties are
/// load-bearing there, and both were previously left to a bare `u32`
/// frames-per-second×1000 scalar:
///
/// 1. **Exactness.** `frame_rate_mille = 23976` is a lossy decimal of the true
///    24000/1001. Frame times computed from the decimal drift off the real
///    frame grid (~7 ms across a 2 h title). Rational arithmetic does not.
/// 2. **Plausibility.** A probe that cannot determine the rate falls back to
///    the container clock — MPEG-TS reports `r_frame_rate = 90000/1`, i.e.
///    `frame_rate_mille = 90_000_000`. Snapping to a "90 kHz frame grid" is a
///    no-op, silently degrading every segment boundary back to the unsnapped
///    grid: a measured −6 ms hitch per boundary plus a dropped frame whenever
///    the error wraps — continuous playback stutter on every client.
///
/// [`FrameRate`] makes both unrepresentable: it is constructible only through
/// validating constructors that reject a rate outside [`MIN_FPS`]..=[`MAX_FPS`],
/// and it stores the exact rational, so `secs_of_frame` is drift-free. Code
/// holding a `FrameRate` therefore holds a *usable* rate — "unknown" is the
/// `Option::None` case the caller must handle explicitly, not a poisoned value
/// that silently produces a broken grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameRate {
    num: u32,
    den: u32,
}

/// Slowest frame rate accepted as a real video rate. Below this a "rate" is a
/// probe artefact, not something you can build a frame grid from.
pub const MIN_FPS: f64 = 1.0;

/// Fastest frame rate accepted as a real video rate. Comfortably above every
/// real delivery format (600 fps high-speed capture is not a thing pharos
/// serves) and far below the 90 kHz container clock that leaks in from
/// MPEG-TS `r_frame_rate`.
pub const MAX_FPS: f64 = 480.0;

impl FrameRate {
    /// Build from an exact rational. `None` when the rational is degenerate
    /// (zero numerator/denominator) or implies an implausible rate — this is
    /// the gate that keeps a 90000/1 container clock from becoming a frame
    /// rate. Stored reduced so equal rates compare equal.
    pub fn new(num: u32, den: u32) -> Option<Self> {
        if num == 0 || den == 0 {
            return None;
        }
        let fps = f64::from(num) / f64::from(den);
        if !(MIN_FPS..=MAX_FPS).contains(&fps) {
            return None;
        }
        let g = gcd_u32(num, den);
        Some(Self {
            num: num / g,
            den: den / g,
        })
    }

    /// Recover the exact rational from the legacy `fps × 1000` scalar.
    ///
    /// The NTSC-family rates are *defined* as `N000/1001` and round to a
    /// repeating decimal, so they are mapped explicitly rather than
    /// reconstructed from the lossy scalar; everything else is exactly
    /// `mille/1000` reduced. Implausible scalars (the 90 kHz clock, a 500 fps
    /// artefact) yield `None`, exactly as [`new`](Self::new) would.
    pub fn from_mille(mille: u32) -> Option<Self> {
        // NTSC pull-down family: the true rate is N000/1001, whose decimal is
        // 23.976023…, 29.970029…, etc. Probes report the rounded scalar, so
        // accept the near neighbours each one is reported as.
        let ntsc = match mille {
            23_970..=23_981 => Some((24_000, 1001)),
            29_960..=29_975 => Some((30_000, 1001)),
            47_940..=47_960 => Some((48_000, 1001)),
            59_930..=59_945 => Some((60_000, 1001)),
            119_870..=119_890 => Some((120_000, 1001)),
            _ => None,
        };
        match ntsc {
            Some((n, d)) => Self::new(n, d),
            None => Self::new(mille, 1000),
        }
    }

    /// The exact rational, reduced.
    pub const fn as_ratio(self) -> (u32, u32) {
        (self.num, self.den)
    }

    /// Frames per second as a float — for display and for the DTO boundary
    /// only. Never use this to compute a frame boundary; that is what
    /// [`secs_of_frame`](Self::secs_of_frame) is for.
    pub fn fps(self) -> f64 {
        f64::from(self.num) / f64::from(self.den)
    }

    /// Index of the frame nearest `secs`. Exact rational arithmetic in
    /// `u128`, so it does not drift for long titles the way `secs * fps`
    /// does. Negative/NaN inputs clamp to frame 0.
    pub fn frame_index_at(self, secs: f64) -> u64 {
        if !secs.is_finite() || secs <= 0.0 {
            return 0;
        }
        // round(secs * num / den) without ever forming secs*fps.
        let scaled = secs * f64::from(self.num) / f64::from(self.den);
        if scaled >= u64::MAX as f64 {
            return u64::MAX;
        }
        scaled.round() as u64
    }

    /// Exact presentation time of frame `idx`, in seconds. Consecutive frame
    /// indices are therefore exactly one frame apart — the property the
    /// segment grid relies on to butt-join without a dup/dropped frame.
    pub fn secs_of_frame(self, idx: u64) -> f64 {
        (idx as f64) * f64::from(self.den) / f64::from(self.num)
    }

    /// Duration of one frame, in seconds.
    pub fn frame_duration_secs(self) -> f64 {
        f64::from(self.den) / f64::from(self.num)
    }
}

/// Binary GCD for reducing a frame-rate rational. `gcd(n, 0) == n`.
const fn gcd_u32(a: u32, b: u32) -> u32 {
    let (mut a, mut b) = (a, b);
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// Stream/format metadata pulled by `Prober::probe` (today: ffprobe).
/// Persisted on `MediaItem` so the API surface (PlaybackInfo, BaseItemDto)
/// reports real codec / container / size / runtime per file.
///
/// `frame_rate_mille` stores frames-per-second × 1000 to keep MediaProbe
/// `Eq` without leaking floats into the domain layer. Conversion helpers
/// (`frame_rate_f32`) live in the DTO boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaProbe {
    pub size_bytes: Option<u64>,
    pub duration_ms: Option<u64>,
    pub container: Option<String>,
    pub bitrate_bps: Option<u64>,
    pub video_codec: Option<String>,
    /// Canonical H.264/HEVC/VP9 profile name as ffprobe reports
    /// (`"High"`, `"Main"`, `"Main 10"`, `"Profile 0"`). Used to
    /// build RFC 6381 CODECS strings for HLS playlists.
    pub video_profile: Option<String>,
    /// Codec level × 10 (e.g. 40 = level 4.0, 51 = level 5.1). Wire
    /// format for the trailing two hex digits of `avc1.…` /
    /// `hvc1.…L<level>` codec tokens.
    pub video_level: Option<u32>,
    /// P13 — ffprobe `pix_fmt` token (e.g. `"yuv420p"`,
    /// `"yuv420p10le"`). Distinguishes 8-bit vs 10-bit pipelines so
    /// HDR-capable clients pick the right decoder path.
    pub pixel_format: Option<String>,
    /// ffprobe `color_primaries` (`"bt709"`, `"bt2020"`).
    pub color_primaries: Option<String>,
    /// ffprobe `color_transfer` (`"bt709"`, `"smpte2084"` = HDR10,
    /// `"arib-std-b67"` = HLG). Primary HDR discriminator.
    pub color_transfer: Option<String>,
    /// ffprobe `color_space` (`"bt709"`, `"bt2020nc"`).
    pub color_space: Option<String>,
    pub audio_codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate_mille: Option<u32>,
    pub audio_channels: Option<u32>,
    pub sample_rate: Option<u32>,
    /// Embedded subtitle tracks discovered by the prober. Stored
    /// JSON-serialised in the `subtitle_tracks` column.
    pub subtitle_tracks: Vec<SubtitleTrack>,
    /// P16 — every audio stream the source carries. The scalar
    /// `audio_codec` / `audio_channels` / `sample_rate` above stay
    /// populated from the first stream for back-compat with rows that
    /// pre-date the multi-track migration. Empty Vec = no audio
    /// streams in source.
    pub audio_tracks: Vec<AudioTrack>,
    /// Embedded attachment streams (fonts for ASS/SSA subtitles). Stored
    /// JSON-serialised in the `attachments_json` column; empty when the source
    /// carries none. Defaulted so rows written before the column existed
    /// deserialise cleanly.
    #[serde(default)]
    pub attachments: Vec<MediaAttachment>,
    /// Common audio-file format tags (`title` / `artist` / `album` /
    /// `album_artist` / `genre`). Populated by FfmpegProber from
    /// ffprobe's `format.tags`. None when the file lacks the tag.
    ///
    /// `title` is the embedded track title (ID3 `TIT2` / Vorbis `TITLE`).
    /// It is the authoritative song name for an Audio item — the scanner
    /// prefers it over the filename stem so tracks don't inherit the
    /// album-folder name. Defaulted so rows written before it existed
    /// deserialise cleanly.
    #[serde(default)]
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    /// Track number within its disc (`track` tag; "3/12" forms parse the
    /// leading integer). Drives album track ordering + the wire
    /// `IndexNumber`. Defaulted so pre-existing rows deserialise.
    #[serde(default)]
    pub track_number: Option<u32>,
    /// Disc number for multi-disc albums (`disc` tag) → wire
    /// `ParentIndexNumber`; sorts ahead of `track_number`.
    #[serde(default)]
    pub disc_number: Option<u32>,
    /// Release year (leading 4 digits of the `date`/`year` tag) → wire
    /// `ProductionYear`; drives the PremiereDate/ProductionYear album sort.
    #[serde(default)]
    pub year: Option<u32>,
    /// B90 — embedded long-form synopsis (`synopsis`/`description`/`comment`/
    /// `plot`/`summary` container tag) → the `embedded` metadata provider maps
    /// it to Jellyfin `Overview` for files without a sidecar NFO. None when the
    /// container carries no such tag. Defaulted so pre-B90 rows deserialise.
    #[serde(default)]
    pub synopsis: Option<String>,
    /// B90 — embedded parental/content rating (`content_rating`/`rating`/
    /// `mpaa`/`icra` tag) → `OfficialRating`. Defaulted for pre-B90 rows.
    #[serde(default)]
    pub content_rating: Option<String>,
    /// B90 — embedded network / publisher / studio (`network`/`publisher`/
    /// `studio` tag) → the `Studios` array. Defaulted for pre-B90 rows.
    #[serde(default)]
    pub network: Option<String>,
    /// B90 — the full raw release/air date string (`date`/`originaldate`
    /// tag, e.g. `2003-09-22`) BEFORE it is reduced to `year`. B169 removed
    /// the container `creation_time` fallback: that is the MUX time, not a
    /// release date.
    /// The `embedded` provider parses a full `YYYY-MM-DD` into Jellyfin
    /// `PremiereDate`; a year-only value leaves PremiereDate unset. Defaulted
    /// for pre-B90 rows.
    #[serde(default)]
    pub release_date: Option<String>,
    /// Embedded chapter markers extracted by ffprobe `-show_chapters`.
    /// Each entry's `start_ms` lands on Jellyfin's `Chapters[].StartPositionTicks`.
    pub chapters: Vec<MediaChapter>,
    /// P34 — alternate playable versions of the same logical item
    /// (theatrical / director's cut / extended / alternate dubs).
    /// PlaybackInfo emits one MediaSource per entry in addition to
    /// the primary version this struct describes. Empty Vec leaves
    /// PlaybackInfo single-source. A future scanner enrichment pass
    /// populates this from sibling-file convention or NFO metadata.
    pub alternate_sources: Vec<AlternateMediaSource>,
    /// Stereoscopic packing of the primary file, when known (filename
    /// `3D.<tag>` flag). `None` for ordinary 2D video.
    #[serde(default)]
    pub video_3d_format: Option<Video3DFormat>,
    /// Spec 024 — a song's tempo and energy, written by the background audio
    /// analysis sweep (never by the prober or `put`). `None` until the song has
    /// been analysed, and again once its file changes (V385). Read it through
    /// [`MediaProbe::bpm`], [`MediaProbe::energy`] and
    /// [`MediaProbe::tempo_source`].
    // No `skip_serializing_if`: `MediaProbe` crosses the worker pipe as
    // bincode, which cannot decode a skipped field.
    #[serde(default)]
    pub audio_analysis: Option<AudioAnalysis>,
    /// The picture area found by the background black-bar check, written by
    /// the sweep (never by the prober or `put`). `None` until the file has
    /// been checked, and again once it changes. Read it through
    /// [`MediaProbe::picture_area`].
    // No `skip_serializing_if`: bincode over the worker pipe (see above).
    #[serde(default)]
    pub picture_check: Option<PictureCheck>,
    /// The file carries an embedded cover (an `attached_pic` stream). Set by
    /// the prober, read by the scanner to record an [`EMBEDDED_ARTWORK_SOURCE`]
    /// Primary row (B1437). Not stored: the artwork row is the record.
    // No `skip_serializing_if`: bincode over the worker pipe (see above).
    #[serde(default)]
    pub has_embedded_cover: bool,
}

impl MediaProbe {
    /// Beats per minute: the file's BPM tag when it has one, else the
    /// analysed tempo. `None` when neither is known.
    pub fn bpm(&self) -> Option<f32> {
        self.audio_analysis?.bpm()
    }

    /// 0.0 (calm) to 1.0 (intense), from audio analysis.
    pub fn energy(&self) -> Option<f32> {
        self.audio_analysis?.energy()
    }

    /// Where [`bpm`](Self::bpm) came from.
    pub fn tempo_source(&self) -> Option<TempoSource> {
        self.audio_analysis?.tempo_source
    }
}

impl MediaProbe {
    /// The picture inside baked-in black bars, when the check found bars.
    /// `None` for an unchecked file and for a file with no bars.
    pub fn picture_area(&self) -> Option<PictureArea> {
        self.picture_check?.area
    }
}

/// A rectangle of the decoded frame that holds the picture, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PictureArea {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// One black-bar check result. `area: None` is a check that found no bars (or
/// could not tell): it is kept so the file is not decoded again on every pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PictureCheck {
    /// The detector version that produced this; an older one is redone.
    pub version: u32,
    pub area: Option<PictureArea>,
}

/// Spec 024 — where a song's tempo came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TempoSource {
    /// The file's own BPM tag (ID3 `TBPM`, Vorbis `BPM`, MP4 `tmpo`).
    Tag,
    /// Estimated from the audio.
    Analysis,
}

impl TempoSource {
    /// Stable string for the store column, logs and metric labels.
    pub fn label(self) -> &'static str {
        match self {
            TempoSource::Tag => "tag",
            TempoSource::Analysis => "analysis",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        match s {
            "tag" => Some(TempoSource::Tag),
            "analysis" => Some(TempoSource::Analysis),
            _ => None,
        }
    }
}

/// Spec 024 — one analysis result. Integers in thousandths keep
/// [`MediaProbe`] `Eq` (the `frame_rate_mille` convention).
///
/// A row with a `version` and nothing else is an analysis that found nothing
/// (silence, no beat, too short): it is kept, so the song is not decoded
/// again on every pass (V385, the V134 shape).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AudioAnalysis {
    /// Beats per minute × 1000.
    pub bpm_mille: Option<u32>,
    pub tempo_source: Option<TempoSource>,
    /// Energy × 1000, 0 to 1000.
    pub energy_mille: Option<u16>,
    /// The analyser version that produced this; an older one is redone.
    pub version: u32,
}

impl AudioAnalysis {
    pub fn bpm(&self) -> Option<f32> {
        self.bpm_mille.map(|m| m as f32 / 1000.0)
    }

    pub fn energy(&self) -> Option<f32> {
        self.energy_mille.map(|m| f32::from(m) / 1000.0)
    }

    /// Build from float readings, rounding to thousandths and clamping energy
    /// into 0..=1. A non-finite or non-positive tempo is dropped.
    pub fn from_readings(
        bpm: Option<(f32, TempoSource)>,
        energy: Option<f32>,
        version: u32,
    ) -> Self {
        let (bpm_mille, tempo_source) = match bpm {
            Some((b, src)) if b.is_finite() && b > 0.0 => {
                (Some((b * 1000.0).round() as u32), Some(src))
            }
            _ => (None, None),
        };
        let energy_mille = energy
            .filter(|e| e.is_finite())
            .map(|e| (e.clamp(0.0, 1.0) * 1000.0).round() as u16);
        Self {
            bpm_mille,
            tempo_source,
            energy_mille,
            version,
        }
    }
}

/// P34 — minimal MediaSource shape carried alongside the primary
/// probe so PlaybackInfo can advertise multiple editions of the same
/// item. Path is stored so the segment + direct-play handlers know
/// which file to mux. Fields not listed here fall back to the primary
/// probe at PlaybackInfo build time (saves duplicating the entire
/// codec stack for every edition).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlternateMediaSource {
    /// Stable id suffix appended to the parent item id when forming
    /// the wire `MediaSourceInfo.Id`. Real Jellyfin uses a free-form
    /// string here so existing client URLs survive a re-scan.
    pub id: String,
    /// Filesystem path to the alternate-edition source file. Same
    /// shape as `MediaItem.path`; the request-path handlers honour
    /// it instead of the primary path when the wire MediaSourceId
    /// selects this entry.
    pub path: std::path::PathBuf,
    pub container: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub bitrate_bps: Option<u64>,
    pub size_bytes: Option<u64>,
    pub duration_ms: Option<u64>,
    /// Human-readable edition tag (`"Director's Cut"`, `"Extended"`,
    /// `"Theatrical"`). Surfaces as `MediaSourceInfo.Name` so the
    /// jellyfin-web edition picker labels rows correctly.
    pub name: Option<String>,
    /// Stereoscopic packing of this edition's file, when known.
    #[serde(default)]
    pub video_3d_format: Option<Video3DFormat>,
    /// The edition's own full probe (streams, tracks, dimensions), so a
    /// request for this edition is served from its file without probing on
    /// the playback path. `None` on rows probed before schema v9.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<Box<MediaProbe>>,
    /// Spec 037 — `Some(n)` when this file is part `n` (2 or more) of a film
    /// split across files (`cd1`/`cd2`), played after the parts before it;
    /// `None` for a version (an edition or copy) of the whole item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<u32>,
}

/// One chapter marker. `title` defaults to `Chapter {N}` when ffprobe
/// reports no name (most BluRay rips).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaChapter {
    pub start_ms: u64,
    pub end_ms: u64,
    pub title: String,
}

/// P16 — one embedded audio stream from the source file. Multi-track
/// containers (TV episodes with eng + jpn dubs, movies with director
/// commentary) emit one entry per stream so the PlaybackInfo wire
/// shape surfaces a track picker.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrack {
    pub stream_index: u32,
    pub codec: Option<String>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    /// P37 — track-level ReplayGain in centidecibels (× 100). ffprobe
    /// reports `tags.replaygain_track_gain` as `"-7.34 dB"`; the
    /// scanner parses the leading float and rounds to centidecibels.
    /// `Option<i16>` keeps the Eq derive (Option<f32> would break it)
    /// and the range easily fits all realistic gain values.
    pub replaygain_track_centidb: Option<i16>,
    /// P37 — album-level ReplayGain, same encoding as the track field.
    pub replaygain_album_centidb: Option<i16>,
}

/// One embedded subtitle stream from the source file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleTrack {
    /// ffprobe stream index — what we pass `ffmpeg -map 0:s:<n>`.
    pub stream_index: u32,
    /// ISO-639 language tag when ffprobe emitted one.
    pub language: Option<String>,
    /// Codec name (`subrip`, `webvtt`, `ass`, ...) used to pick the
    /// right extraction pipeline.
    pub codec: Option<String>,
    /// Optional human-readable title.
    pub title: Option<String>,
    /// `true` when the stream's `disposition.default` flag is set.
    pub is_default: bool,
    /// `true` when the stream's `disposition.forced` flag is set.
    pub is_forced: bool,
    /// P35 — `true` when ffprobe reports `disposition.hearing_impaired`
    /// (the SDH / CC flag). Surfaces in MediaStream as
    /// `IsHearingImpaired` so jellyfin-web's subtitle picker can
    /// label the track and accessibility filtering works.
    pub is_hearing_impaired: bool,
}

/// One embedded attachment stream — typically a font that ASS/SSA subtitles
/// reference. jellyfin-web hands these to SubtitlesOctopus (libass) so styled
/// subtitles render with the right glyphs; without them libass fails to start
/// the track and the subtitle doesn't show at all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaAttachment {
    /// ffprobe stream index — `ffmpeg -dump_attachment:<n>` extracts it.
    pub stream_index: u32,
    /// `filename` tag (e.g. `Arial.ttf`).
    pub filename: Option<String>,
    /// `mimetype` tag (e.g. `application/x-truetype-font`).
    pub mime_type: Option<String>,
    /// Codec name (`ttf`, `otf`, …).
    pub codec: Option<String>,
}

impl MediaProbe {
    /// Convenience accessor — fps as f32, rounded back from the
    /// `× 1000` integer storage. Returns `None` if absent.
    pub fn frame_rate_f32(&self) -> Option<f32> {
        self.frame_rate_mille.map(|m| m as f32 / 1000.0)
    }

    /// Spec 037 — the versions of this item (editions and copies of the whole
    /// of it): its alternates that are not parts.
    pub fn versions(&self) -> impl Iterator<Item = &AlternateMediaSource> {
        self.alternate_sources.iter().filter(|a| a.part.is_none())
    }

    /// Spec 037 — the files after the first of a film split across files, in
    /// play order (V1150).
    pub fn parts(&self) -> Vec<&AlternateMediaSource> {
        let mut parts: Vec<_> = self
            .alternate_sources
            .iter()
            .filter(|a| a.part.is_some())
            .collect();
        parts.sort_by_key(|a| a.part);
        parts
    }

    /// How long the item plays, in ms: its file's duration, and for a split
    /// film every part's too (V1155).
    pub fn run_time_ms(&self) -> Option<u64> {
        let rest: u64 = self
            .parts()
            .iter()
            .filter_map(|p| {
                p.probe
                    .as_ref()
                    .and_then(|p| p.duration_ms)
                    .or(p.duration_ms)
            })
            .sum();
        self.duration_ms.map(|ms| ms.saturating_add(rest))
    }

    /// [`Self::run_time_ms`] in Jellyfin's 100-ns ticks (10_000 ticks / ms).
    pub fn run_time_ticks(&self) -> Option<u64> {
        self.run_time_ms().map(|ms| ms.saturating_mul(10_000))
    }

    /// P13 — derive the Jellyfin `VideoRange` discriminator (`"HDR"`
    /// vs `"SDR"`) from probe color metadata. HDR10 uses
    /// `smpte2084`; HLG broadcast uses `arib-std-b67`; Dolby Vision
    /// ffprobe also reports `smpte2084` for the base layer.
    pub fn video_range(&self) -> &'static str {
        match self.color_transfer.as_deref() {
            Some("smpte2084") | Some("arib-std-b67") => "HDR",
            _ => "SDR",
        }
    }

    /// Jellyfin `VideoRangeType` from the transfer characteristic: `HDR10`
    /// (`smpte2084`), `HLG` (`arib-std-b67`), else `SDR`. Dolby Vision and
    /// HDR10+ are not told apart: the probe keeps no side data for them, so
    /// a Dolby Vision stream reports whatever its base layer carries.
    pub fn video_range_type(&self) -> VideoRangeType {
        match self.color_transfer.as_deref() {
            Some("smpte2084") => VideoRangeType::Hdr10,
            Some("arib-std-b67") => VideoRangeType::Hlg,
            _ => VideoRangeType::Sdr,
        }
    }

    /// True when the probe carries HDR transfer characteristics.
    pub fn is_hdr(&self) -> bool {
        matches!(self.video_range(), "HDR")
    }

    /// 018-3d-media — true when the probe detected a 3D stereoscopic layout.
    pub fn is_3d(&self) -> bool {
        self.video_3d_format.is_some()
    }
}

/// 004-books — what KIND of book a file is, decided from its extension at scan
/// time. The store discriminator is [`Self::as_str`].
///
/// `Unreadable` is a first-class variant rather than an omission from a list of
/// readable extensions. `.mobi` and `.azw3` are indexed and downloadable but no
/// client ships a reader for either, and modelling that as a variant means a DTO
/// builder cannot forget it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BookFormat {
    /// epub — read by jellyfin-web's `bookPlayer` (epub.js).
    #[default]
    Epub,
    /// PDF — read by `pdfPlayer` (pdf.js).
    Pdf,
    /// cbz / cbr / cbt / cb7 — read by `comicsPlayer` (libarchive.js), which
    /// unpacks the archive in the browser. pharos only ever opens it to find a
    /// cover and count pages.
    Comic,
    /// Indexed and downloadable, but NO client can open it (`.mobi`, `.azw3`).
    Unreadable,
}

impl BookFormat {
    /// Store discriminator. Distinct values are asserted in a test — a
    /// collision would silently merge two formats on read-back.
    pub fn as_str(self) -> &'static str {
        match self {
            BookFormat::Epub => "epub",
            BookFormat::Pdf => "pdf",
            BookFormat::Comic => "comic",
            BookFormat::Unreadable => "unreadable",
        }
    }

    /// Inverse of [`Self::as_str`]. `None` for an unrecognised token so a
    /// hand-edited row cannot silently become a readable format.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "epub" => Some(BookFormat::Epub),
            "pdf" => Some(BookFormat::Pdf),
            "comic" => Some(BookFormat::Comic),
            "unreadable" => Some(BookFormat::Unreadable),
            _ => None,
        }
    }

    /// THE single authority on whether a client can open this format.
    ///
    /// Deliberately not a second extension list. The design draft had both this
    /// and a `READABLE_BY_CLIENT` set of extensions, which is two answers to one
    /// question and they drift. "Does pharos walk this file?" is a different
    /// question, asked before any `BookFormat` exists, and that one IS an
    /// extension list (`BOOK_EXTENSIONS`).
    pub fn readable_by_client(self) -> bool {
        !matches!(self, BookFormat::Unreadable)
    }
}

/// 004-books — the book-SPECIFIC facts read from the file at scan time.
///
/// Title, release date and description are deliberately NOT here: they are
/// ordinary [`MediaItem`] / [`ItemMetadata`] fields populated by the metadata
/// resolver from the same OPF / `ComicInfo.xml` read. Duplicating them would
/// create a second authority for a field every other kind already has, and the
/// DTO would then have to decide which one wins.
///
/// Separate from [`MediaProbe`] for the same reason: `MediaProbe` is
/// stream-shaped, and "author" does not belong beside "pix_fmt".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BookMeta {
    pub format: BookFormat,
    /// Comic archive entry count / PDF page count. `None` for epub, which has
    /// no stable page count — pagination is a function of the reader's viewport,
    /// so any number pharos invented would be wrong on every device.
    pub page_count: Option<u32>,
    /// epub `dc:creator`, ComicInfo `Writer`.
    pub author: Option<String>,
    /// epub `dc:publisher`.
    pub publisher: Option<String>,
    /// `calibre:series`, ComicInfo `Series`.
    pub series_name: Option<String>,
    /// `calibre:series_index`, ComicInfo `Number`. `None` sorts LAST within a
    /// series, not as zero — an unnumbered volume is unknown, not first.
    pub series_index: Option<u32>,
    /// epub `dc:identifier` when it carries an ISBN.
    pub isbn: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaKind {
    Movie,
    Episode,
    #[default]
    Audio,
    /// 004-books — an ebook, comic archive or PDF. Carries NO stream facts:
    /// a book is never probed by ffmpeg (FR-001) and offers nothing to play
    /// (FR-008), so its `MediaProbe` is always `default()` and its book-specific
    /// facts live in [`BookMeta`].
    ///
    /// Adding this variant did NOT make the compiler enumerate every site that
    /// must decide about books — only exhaustive `match` sites. 34 `matches!` /
    /// `==` predicates decide on `MediaKind` and rustc reports none of them; see
    /// `specs/004-books/kind-decision-audit.md` for the audited list. Adding a
    /// fifth variant means redoing that audit (V-clause in invariants.md).
    Book,
}

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Movie => "movie",
            MediaKind::Episode => "episode",
            MediaKind::Audio => "audio",
            MediaKind::Book => "book",
        }
    }

    /// The Jellyfin `BaseItemKind` wire token (`BaseItemDto.Type`) for this
    /// kind — PascalCase, the spelling `ItemType::from_wire` in
    /// `pharos-jellyfin-api` parses back. Distinct from
    /// [`Self::as_str`], which is the lowercase internal token. The kotlin
    /// `BaseItemDto` deserializer hard-REQUIRES `Type` on every item, so this
    /// is the single canonical projection every wire builder must use — a
    /// mis-cased or omitted value crashes strict native clients.
    pub fn base_item_kind(self) -> &'static str {
        match self {
            MediaKind::Movie => "Movie",
            MediaKind::Episode => "Episode",
            MediaKind::Audio => "Audio",
            MediaKind::Book => "Book",
        }
    }
}

impl std::str::FromStr for MediaKind {
    type Err = DomainError;
    fn from_str(s: &str) -> DomainResult<Self> {
        match s {
            "movie" => Ok(MediaKind::Movie),
            "episode" => Ok(MediaKind::Episode),
            "audio" => Ok(MediaKind::Audio),
            "book" => Ok(MediaKind::Book),
            other => Err(DomainError::Backend(format!("unknown media kind: {other}"))),
        }
    }
}

#[cfg(test)]
mod artwork_source_tests {
    use super::artwork_source_is_item_servable;

    #[test]
    fn every_provider_that_downloads_bytes_is_servable() {
        // These four write a file into the image cache and record its path, so
        // the image route can serve them and `has_primary_art` is true.
        for source in ["local", "tmdb", "tvdb", "musicbrainz"] {
            assert!(
                artwork_source_is_item_servable(source),
                "{source} downloads bytes and must be servable"
            );
        }
        // Casing comes from whatever wrote the row; the predicate must not
        // care.
        assert!(artwork_source_is_item_servable("Local"));
        assert!(artwork_source_is_item_servable("MusicBrainz"));
    }

    #[test]
    fn embedded_cover_advertises_but_is_not_a_servable_file() {
        use super::artwork_source_advertises_primary;
        assert!(artwork_source_advertises_primary("embedded"));
        assert!(artwork_source_advertises_primary("local"));
        assert!(!artwork_source_advertises_primary("url"));
        assert!(!artwork_source_is_item_servable("embedded"));
    }

    #[test]
    fn a_bare_remote_url_is_not_servable() {
        // A `url` row is a pointer nothing has fetched. Advertising it would
        // put a tile on screen that 404s on every render.
        assert!(!artwork_source_is_item_servable("url"));
        assert!(!artwork_source_is_item_servable(""));
        assert!(!artwork_source_is_item_servable("fanart"));
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DomainError {
    #[error("not found: {0}")]
    NotFound(MediaId),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("backend: {0}")]
    Backend(String),
}

pub type DomainResult<T> = Result<T, DomainError>;

/// LIB-A1 — per-row scan-state signature used for incremental rescans.
/// `file_mtime` / `file_size` are the filesystem stat values seen on the
/// last scan (distinct from `MediaProbe::size_bytes`, which is the
/// ffprobe-reported format size). The A2 skip-unchanged path compares a
/// fresh stat against this signature to decide whether re-probing is
/// needed; `last_seen_scan_id` ties the row to the most recent scan run
/// that observed it (the A3 mark-and-sweep token).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanState {
    /// Unix-seconds timestamp of the scan that last touched this row.
    pub last_scanned: i64,
    /// Filesystem mtime (unix seconds) recorded at last scan.
    pub file_mtime: i64,
    /// Filesystem size in bytes recorded at last scan.
    pub file_size: u64,
    /// Id of the most recent `scan_runs` entry that saw this row.
    pub last_seen_scan_id: i64,
    /// [`PROBE_SCHEMA_VERSION`] in force when this row was last probed. The
    /// incremental scan re-probes a file whose `(mtime, size)` is unchanged but
    /// whose stored version is older than current — so a probe-schema addition
    /// (a new field like embedded-font attachments or subtitle tracks) is
    /// backfilled automatically on the next scan, resumably, without a manual
    /// `--force`. Legacy rows (pre-migration) read back as 0, which is older
    /// than any real version, so they are re-probed exactly once.
    pub probe_schema_version: i64,
    /// Whether the row stores grouped editions (`alternate_sources`). The
    /// incremental scan reads the stored editions only when this is set or the
    /// file has editions on disk, so an unchanged file with none on either
    /// side costs no extra store read (B289).
    pub has_editions: bool,
    /// FR-906 (V1607) — whether the row is stored as an extra. What a video
    /// is an extra of depends on the files beside it (a film added or
    /// removed), so the incremental scan compares this with what the path
    /// classifies as now before it skips an unchanged file.
    pub is_extra: bool,
}

/// Bump this whenever [`MediaProbe`]'s extracted content changes (a new stream
/// field, a new attachment kind, a bug-fix that yields different output) so the
/// incremental scan re-probes already-indexed files whose bytes are unchanged.
/// See [`ScanState::probe_schema_version`].
///
/// History:
///   1 — baseline: subtitle tracks, audio-track detail, embedded-font
///       MediaAttachments, chapters (the set present as of 2026-07).
// v2: audio tags gained track_number / disc_number / year (album track
// ordering + album-year sort) — re-probe so music rows pick them up.
// v3: audio gained the embedded `title` tag (authoritative track name over
// the filename stem) and `year` now prefers the original-release tag
// (ID3 `TDOR` / Vorbis `ORIGINALDATE`) over the reissue `date` — re-probe
// so music rows get real per-track names + original years.
// v4 (B90): the prober now extracts embedded descriptive tags —
// `synopsis`/`description`/`comment` → synopsis, `content_rating`/`rating` →
// content_rating, `network`/`publisher` → network, and the full raw
// `release_date` — feeding the new `embedded` metadata provider (Overview /
// OfficialRating / Studios / PremiereDate for sidecar-less files). Re-probe so
// existing movie/episode rows pick up their embedded descriptions.
// v5: `frame_rate_mille` is now rejected unless it is a plausible video frame
// rate. Sources with no `avg_frame_rate` fell back to `r_frame_rate`, which for
// MPEG-TS is the 90 kHz container clock — stored as frame_rate_mille =
// 90_000_000, which silently flattened the HLS segment grid (see
// `pharos_core::FrameRate`) and stuttered playback. Re-probe so the rows
// currently holding a container clock record an honest "unknown" instead.
// v6 (B169): the container's `creation_time` no longer feeds `year` /
// `release_date`. It records when the FILE was muxed, so every film carried
// the date it was copied into the library rather than the date it came out —
// 139 of them here, "Film AE" as 2026-07-20, "Film AC" as 2025-05-06.
// Re-probe so those rows drop the mux date; the metadata backfill then fills
// the real year from the provider it had already matched correctly.
// v7: `video_3d_format` and 3D edition grouping. A skipped (unchanged) primary
// never reaches `probe_with_alternates`, so without a re-probe an existing 3D
// rip is demoted to an alternate of its 2D title yet never attached to it, and
// a lone 3D file keeps `has_3d = 0`.
// v8: 3D layout from container/stream metadata (`stereo_mode`, side data, MVC
// profile). v7 rows were probed before that detection existed.
// v9: each grouped edition keeps its full probe, so it can be played from its
// own file.
pub const PROBE_SCHEMA_VERSION: i64 = 9;

/// 005-kindle-conversion — bump when the BOOK extraction changes in a way that
/// makes already-indexed book rows stale.
///
/// Books never reach the prober (a book path is never probed — V12/FR-001), so
/// their freshness has nothing to do with [`PROBE_SCHEMA_VERSION`] and gating
/// it there conflates two independent pipelines. The practical cost of that
/// conflation is asymmetric and was measured: making 142 books re-read by
/// bumping the probe version would re-probe ~14,000 video files through ffmpeg
/// over NFS, hours of work to refresh rows that no change touched. Leaving it
/// alone instead leaves the books permanently skipped by `(mtime, size)` — the
/// shape that shipped Kindle conversion to a library where nothing changed,
/// because all 75 Kindle rows already carried the current probe version.
///
/// The scan compares a row against whichever version governs the pipeline that
/// PRODUCED it, so the two move independently. Both are stored in the same
/// `probe_schema_version` column: it records the version of the extraction
/// that made the row, and for a book that extraction is the book parser.
///
/// v1: initial. Kindle files (`.mobi`/`.azw`/`.azw3`) are read for metadata and
/// covers and converted to EPUB where DRM-free, so rows previously stored as
/// `unreadable` with no cover must be re-read.
///
/// v2: a stem-derived title is cleaned, a book is no longer tagged with video
/// release tags, and a PDF's `/Producer` is no longer stored as its publisher
/// (B1421), so every book row must be re-read to lose them.
///
/// v3: a book's subjects (`dc:subject`, EXTH 105, PDF `/Keywords`) are read
/// and mapped to shelves stored as its genres (spec 043), so every book row
/// must be re-read to gain them.
///
/// v4: a stem title also loses a bracketed format or edition tag (`[eBook]`,
/// `[Kindle in Motion]`) and a trailing `-ebook` (B1433), so every book row
/// must be re-read to lose them.
///
/// v5: a description loses its HTML markup and entities, and one too short
/// to be a synopsis is dropped (B1440), so every book row must be re-read.
pub const BOOK_SCHEMA_VERSION: i64 = 5;

/// T86/ADR-0018 — bump when the FINGERPRINT changes in a way that invalidates
/// cached points (a different chromaprint configuration, a different analysis
/// window). Every episode is then re-decoded from its source, so this is the
/// expensive one: 10k+ NFS reads on the deployed library.
pub const SEGMENT_SCHEMA_VERSION: i64 = 1;

/// B123 — bump when the CONSENSUS changes in a way that invalidates stored
/// segments, without invalidating the fingerprints that produced them. Kept
/// apart from [`SEGMENT_SCHEMA_VERSION`] precisely so a gate change re-runs
/// the cheap half (pairwise comparison over cached points) and not the
/// expensive one.
/// 3 (spec 002): shift discovery in `align::compare` no longer seeds from an
/// exact-value inverted index, so pairs that share an opening only within the
/// fuzzy acceptance tolerance are now compared at all. Every season re-runs the
/// cheap half over its cached fingerprints.
/// 4 (T102): consensus confidence is weighted by matched DURATION rather than
/// by comparison COUNT, so several peers agreeing on a full title sequence are
/// no longer outvoted by a crowd of short coincidental matches. Cheap half
/// only — fingerprints are untouched.
/// 5 (T107): agreement is met by EITHER the agreeing-comparison share or the
/// agreeing-seconds share. Duration-only (4) regressed endings — a short true
/// outro outweighed by a few long spurious matches — costing 78 outro rows
/// library-wide while intros gained 66. Cheap half only.
/// 6 (T106, B1060): an episode the endpoint reading drops gets a second,
/// overlap reading, so a fragmented match of one opening can agree. Adds
/// segments only. Cheap half only.
pub const SEGMENT_DETECT_VERSION: i64 = 6;

/// A typed playback segment (Jellyfin `MediaSegmentType`). Intro/Outro drive
/// jellyfin-web's Skip Intro / Skip Outro overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaSegmentKind {
    Intro,
    Outro,
    Recap,
    Preview,
    Commercial,
}

impl MediaSegmentKind {
    /// The wire `Type` string jellyfin-web expects on a MediaSegment.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Intro => "Intro",
            Self::Outro => "Outro",
            Self::Recap => "Recap",
            Self::Preview => "Preview",
            Self::Commercial => "Commercial",
        }
    }
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "Intro" => Some(Self::Intro),
            "Outro" => Some(Self::Outro),
            "Recap" => Some(Self::Recap),
            "Preview" => Some(Self::Preview),
            "Commercial" => Some(Self::Commercial),
            _ => None,
        }
    }
}

/// One detected segment for an item, ready to persist / serve.
#[derive(Debug, Clone, PartialEq)]
pub struct DetectedSegment {
    pub kind: MediaSegmentKind,
    pub start_ms: u64,
    pub end_ms: u64,
    /// How it was found: `"chromaprint"`, `"blackframe"`, or `"chapter"`.
    pub detector: String,
    /// Detector confidence 0..=1 (chapters = 1.0).
    pub confidence: f32,
}

/// Which fingerprint window a cached fingerprint covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FingerprintKind {
    /// The episode head (intro detection).
    Intro,
    /// The episode tail (credits/outro detection).
    Credits,
}

impl FingerprintKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Intro => "intro",
            Self::Credits => "credits",
        }
    }
}

/// Persistence for detected segments + the cached episode fingerprints that
/// produced them (ADR-0018). Separate from [`MediaStore`] so only the real
/// SQL backends implement it — the scanner's in-memory test stores don't.
pub trait MediaSegmentStore: Send + Sync {
    /// Replace ALL segments for `item_id` with `segments` (stamped with
    /// `schema_version`). An empty slice clears them.
    fn set_media_segments(
        &self,
        item_id: MediaId,
        segments: &[DetectedSegment],
        schema_version: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Every stored segment for `item_id`, any schema version (the caller
    /// checks freshness). Empty when none.
    fn media_segments_for(
        &self,
        item_id: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<DetectedSegment>>> + Send;

    /// Cache an episode's window fingerprint (points serialized little-endian).
    fn set_episode_fingerprint(
        &self,
        item_id: MediaId,
        kind: FingerprintKind,
        points: &[u32],
        schema_version: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// A cached fingerprint at the current `schema_version`, or `None`.
    fn episode_fingerprint_for(
        &self,
        item_id: MediaId,
        kind: FingerprintKind,
        schema_version: i64,
    ) -> impl std::future::Future<Output = DomainResult<Option<Vec<u32>>>> + Send;

    /// Record that `item_id` was ANALYSED at `schema_version`, whatever the
    /// analysis found.
    ///
    /// Detection finding nothing is the common case — most shows have no
    /// shared intro — and `set_media_segments` with an empty slice writes no
    /// row, so results alone cannot express "analysed, nothing there". Without
    /// this stamp the sweep re-analyses such a season on every pass forever,
    /// and a `SEGMENT_SCHEMA_VERSION` bump cannot reach an episode that has no
    /// row to carry a version.
    fn set_segment_scan(
        &self,
        item_id: MediaId,
        schema_version: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// The `schema_version` `item_id` was last analysed at, or `None` when it
    /// never was.
    fn segment_scan_version(
        &self,
        item_id: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Option<i64>>> + Send;

    /// T103 — copy every current segment under `label`, unless `label` already
    /// holds one. Returns the number of rows copied (0 when a snapshot already
    /// existed, which is not an error).
    ///
    /// A detector change rewrites `media_segments` in place, and once it has,
    /// "did recall drop?" is unanswerable. Taking the copy BEFORE the sweep is
    /// the only moment the answer exists. Idempotent on purpose: a second sweep
    /// at the same detect version must not overwrite the baseline it is meant to
    /// be compared against.
    fn snapshot_media_segments(
        &self,
        label: &str,
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send;
}

/// LIB-A4 — structured result of an incremental scan. Replaces the bare
/// `usize` probed-count `scan_into` used to return so callers can broadcast
/// content deltas to connected clients and print richer CLI summaries.
///
/// `added` / `updated` / `removed` carry the affected [`MediaId`]s; `skipped`
/// is the count of unchanged files whose probe was elided (no ids retained —
/// they're noise for a delta broadcast). Invariants:
/// - `added`   — files inserted for the first time this run.
/// - `updated` — existing rows re-probed because their fs signature changed.
/// - `removed` — rows swept because the backing file vanished from disk.
/// - `skipped` — unchanged files (`mark_seen` only, probe skipped).
/// - `walk_errors` — entries the walk could not read; above 0 the root was
///   only partly scanned and its deletion sweep was skipped.
/// - `sweep_error` — the deletion sweep failed (V1587): `removed` still
///   holds the copies retired before it, and the rows it would have
///   deleted wait for a later pass, so the root needs another scan.
/// - `finish_error` — the run's end could not be recorded (the scan record
///   still reads as running); everything else in the outcome stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanOutcome {
    pub added: Vec<MediaId>,
    pub updated: Vec<MediaId>,
    pub removed: Vec<MediaId>,
    pub skipped: usize,
    pub walk_errors: usize,
    pub sweep_error: Option<String>,
    pub finish_error: Option<String>,
}

impl ScanOutcome {
    /// Total rows touched (probed+stored) this run — the legacy `usize`
    /// `scan_into` returned, i.e. `added + updated`. Skipped/removed excluded.
    pub fn probed(&self) -> usize {
        self.added.len() + self.updated.len()
    }
}

/// LIB-B1 — the entity / hierarchy a `/Items?ParentId=<id>` request pivots
/// on. Every variant covers exactly one of the `restrict_to_parent`
/// branches the API used to resolve in memory; the store turns each into a
/// SQL `WHERE` predicate (an indexed `EXISTS`/join on the relevant
/// `item_<entity>` table by `wire_id`, or an equality on a `media_items`
/// column) so the page + total are computed entirely server-side.
///
/// The wire-id variants carry the 32-hex synthetic id a Jellyfin client
/// sends back as `?ParentId=` — byte-identical to the `wire_id` column the
/// entity tables stamp at upsert (see [`genre_wire_id`] & friends), so the
/// store joins on it directly. [`ParentFilter::Library`] carries the
/// library `wire_id`, resolved against the `media_items.library_id` column
/// the C1 backfill stamped (the store maps wire_id → library row → id).
///
/// [`ParentFilter::Series`] / [`ParentFilter::Season`] match on the
/// `series_folder` (folder-keyed show identity, LIB-C11) plus the season
/// number — the same key `series_id_for_key` / `season_id_for_key` hash, so
/// the API resolves the synthetic id to its `(folder, season)` and the
/// store filters on the raw columns (an indexed `series_folder` lookup).
/// [`ParentFilter::Artist`] / [`ParentFilter::Album`] match the
/// `media_items.artist` / `album_artist` / `album` probe columns (the music
/// path is probe-aggregate, not entity-backed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentFilter {
    /// Library / root: items whose `library_id` is the library carrying
    /// this `wire_id`. Resolved by the store (wire_id → libraries.id →
    /// media_items.library_id).
    Library { wire_id: String },
    /// Series folder: every episode whose `series_folder` equals this
    /// canonical show-folder path (falling back to `series_name` for legacy
    /// rows that never recorded a folder).
    Series {
        folder: Option<String>,
        name: String,
    },
    /// A `(series, season)` pair: episodes matching the series key AND the
    /// season number.
    Season {
        folder: Option<String>,
        name: String,
        season: u32,
    },
    /// Music artist: tracks whose `artist` OR `album_artist` equals `name`.
    Artist { name: String },
    /// Music album: tracks whose `album` equals `name`.
    Album { name: String },
    /// Genre: items linked to the genre row carrying this `wire_id`
    /// (indexed `item_genres` join).
    Genre { wire_id: String },
    /// Studio: items linked to the studio row carrying this `wire_id`
    /// (indexed `item_studios` join).
    Studio { wire_id: String },
    /// Person: items crediting the person row carrying this `wire_id`
    /// (indexed `item_people` join).
    Person { wire_id: String },
    /// Collection / box set: members of the collection carrying this
    /// `wire_id`, in the join's curated `sort_order` (indexed
    /// `collection_items` join). When this filter is active the store
    /// orders by the membership `sort_order` ahead of any [`SortKey`].
    Collection { wire_id: String },
    /// Tag: items carrying the tag row with this `wire_id` (indexed
    /// `item_tags` join).
    Tag { wire_id: String },
}

/// LIB-B1 — an allowlisted sort column for [`MediaQuery::sort`]. The store
/// maps each variant to a fixed SQL `ORDER BY` expression — user-supplied
/// strings NEVER reach the SQL text (injection-safe: the variant is the
/// only thing interpolated, and it comes from this closed set). Mirrors the
/// in-memory `filter_and_sort` keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    /// `Name` — case-folded title (`title_fold`).
    Name,
    /// `SortName` — [`sort_name`] of the title: no leading article, digits
    /// padded. The default.
    SortName,
    /// `DateCreated` / `DateAdded` — `created_at`.
    DateCreated,
    /// `RuntimeTicks` / `Runtime` — `duration_ms`.
    Runtime,
    /// `PremiereDate` — the metadata `premiere_date`.
    PremiereDate,
    /// `ProductionYear` — the metadata `production_year`.
    ProductionYear,
    /// `CommunityRating` — the metadata `community_rating`.
    CommunityRating,
    /// `CriticRating` — the metadata `critic_rating`.
    CriticRating,
    /// `ParentalRating` — [`parental_rank::parental_rating_rank`] of
    /// `official_rating`; unknown and empty ratings rank lowest.
    ParentalRating,
    /// `PlayCount` — the requesting user's `user_data.play_count`. Needs
    /// [`UserDataQuery::user`]; ignored without one.
    PlayCount,
    /// `DatePlayed` — the requesting user's `user_data.last_played_at`.
    /// Needs [`UserDataQuery::user`]; ignored without one.
    DatePlayed,
    /// `Album` — case-folded `album` probe column.
    Album,
    /// `ParentIndexNumber` — audio `disc_number` (multi-disc album order).
    DiscNumber,
    /// Audio `track_number` (within-disc order). Distinct from
    /// [`SortKey::IndexNumber`], which is the EPISODE number column.
    TrackNumber,
    /// `AlbumArtist` — case-folded `album_artist` probe column.
    AlbumArtist,
    /// `IndexNumber` — the episode number (`episode_number`).
    IndexNumber,
    /// `ParentIndexNumber` for an EPISODE — the season number
    /// (`season_number`). Distinct from [`SortKey::DiscNumber`], which is the
    /// audio `ParentIndexNumber` (disc). The `SortBy=ParentIndexNumber` token
    /// is type-overloaded in Jellyfin (season for episodes, disc for tracks);
    /// the API picks the column by the query's kind/parent (B87).
    SeasonNumber,
    /// 004-books — `SeriesSortName` for a book: the shelf it belongs to
    /// (`book_series`). Distinct from [`SortKey::Name`] so a series of books
    /// groups together whatever the individual titles are — "Book A Part 2"
    /// alphabetises nowhere near "Part 1 of Book A".
    BookSeries,
    /// 004-books — the volume number within that series (`book_series_index`).
    /// An UNNUMBERED volume sorts LAST rather than as zero: unknown is not
    /// first, and a companion volume with no number belongs after book 6, not
    /// before book 1.
    BookSeriesIndex,
    /// Stable id order — the implicit final tiebreak on every sort, and the
    /// key for "no explicit sort" callers.
    Id,
}

/// LIB-B1 — sort direction for a [`SortKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

/// LIB-B1 — optional per-user-data predicate folded into [`MediaQuery`].
/// When `user` is `Some`, the store LEFT JOINs `user_data` for that user
/// and applies the active flags; a missing `user_data` row is treated as
/// all-defaults (unplayed, not-favourite, position 0) so the predicates
/// behave exactly like the in-memory `UserDataFilter`. When `user` is
/// `None` every flag is ignored (the join is skipped entirely).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UserDataQuery {
    pub user: Option<UserId>,
    /// `Some(true)` → only favourites; `Some(false)` → only non-favourites.
    pub is_favorite: Option<bool>,
    /// `Some(true)` → only played; `Some(false)` → only unplayed.
    pub is_played: Option<bool>,
    /// `true` → only resumable items (a non-zero resume position AND not
    /// yet fully played).
    pub is_resumable: bool,
}

impl UserDataQuery {
    /// Whether any user-data predicate is active (so the store joins
    /// `user_data`). A `user` without any flag set is inert.
    pub fn is_active(&self) -> bool {
        self.user.is_some()
            && (self.is_favorite.is_some() || self.is_played.is_some() || self.is_resumable)
    }
}

/// LIB-B1 — a fully-described media-list query, resolved by
/// [`MediaStore::query`] as ONE parameterised SQL statement per backend
/// (dynamic `WHERE` + allowlisted `ORDER BY` + `LIMIT`/`OFFSET`, total via a
/// window count). Replaces the legacy `list()` + in-memory
/// `filter_and_sort` + `restrict_to_parent` pipeline for large libraries;
/// `list()` stays for small / test callers.
///
/// `Default` = "every item, id-ordered, unpaged" (equivalent to `list()`).
/// All filters are conjunctive (`AND`). Every string field that reaches the
/// SQL text does so ONLY as a bound parameter — the only interpolation is
/// the allowlisted [`SortKey`] column map, so the query is injection-safe.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaQuery {
    /// Restrict to these [`MediaKind`]s (`kind IN (…)`). Empty = no kind
    /// filter.
    pub kinds: Vec<MediaKind>,
    /// The `?ParentId=` pivot, resolved to a typed [`ParentFilter`] by the
    /// API. `None` = no parent restriction (the whole library / a view
    /// root).
    pub parent: Option<ParentFilter>,
    /// Every word of the term (split by [`search_tokens`]) found, any case,
    /// as a substring of the title, show, artist or album, in any order
    /// (B624/V558). The `?SearchTerm=` / `NameStartsWith` family is layered
    /// by the API. `None` = no search.
    pub search_term: Option<String>,
    /// Look for `search_term` with typos: each word of four or more letters
    /// is found by its first or last letters ([`fuzzy::loose_needles`]), a
    /// superset the caller narrows with [`fuzzy::score`].
    pub search_loose: bool,
    /// Items linked to the genre row carrying this `wire_id` (an `EXISTS`
    /// on `item_genres`). Distinct from a [`ParentFilter::Genre`] pivot so a
    /// `?Genres=` filter can stack on top of a different parent.
    pub genre_wire_id: Option<String>,
    /// Items linked to the studio row carrying this `wire_id`.
    pub studio_wire_id: Option<String>,
    /// Items crediting the person row carrying this `wire_id`.
    pub person_wire_id: Option<String>,
    /// Items carrying the tag row with this `wire_id`. `?Tags=` is an AND
    /// across several tags; the API issues one wire-id per tag and the
    /// store ANDs them (see [`MediaQuery::tag_wire_ids`]).
    pub tag_wire_ids: Vec<String>,
    /// Items belonging to the collection carrying this `wire_id`.
    pub collection_wire_id: Option<String>,
    /// Items assigned the library carrying this `wire_id` (distinct from a
    /// [`ParentFilter::Library`] pivot so it can stack).
    pub library_wire_id: Option<String>,
    /// T68 — user-policy library restriction. When non-empty, only items in
    /// these library wire ids are returned (AND-composed with the pivot /
    /// [`Self::library_wire_id`]). Empty = the user may see every library.
    pub allowed_library_wire_ids: Vec<String>,
    /// T68 — user-policy parental restriction. `None` = unrestricted.
    pub parental: Option<ParentalScope>,
    /// User-policy tag restriction (`BlockedTags` / `AllowedTags`). `None` =
    /// unrestricted.
    pub tag_scope: Option<TagScope>,
    /// Per-user-data predicates (favourite / played / resumable).
    pub user_data: UserDataQuery,
    /// The sort chain. Empty = the implicit `(Id, Asc)` order. The store
    /// always appends `Id` as the final tiebreak for a stable page.
    pub sort: Vec<(SortKey, SortDir)>,
    /// Zero-based page offset (`OFFSET`). `0` = first page.
    pub start_index: u64,
    /// Page size (`LIMIT`). `None` = no limit (every matching row).
    pub limit: Option<u32>,
    /// LIB-B2 — the residual `/Items` chip filters the legacy in-memory
    /// `filter_and_sort` applied AFTER the parent/kind/entity scope. Folded
    /// into the single `query()` statement so no whole-library load + filter
    /// remains. All conjunctive (`AND`) with the rest of the query.
    pub filters: MediaFilters,
}

/// FR-906 (V1607) — the columns of a row as a reader listed them, which a
/// write guarded on them ([`MediaStore::mark_extra`]) requires to be
/// unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedRow {
    pub path: std::path::PathBuf,
    pub kind: MediaKind,
    pub extra: Option<ExtraOf>,
    pub title: String,
    /// The row's scan stamp as read, when the reader read one: the write
    /// then also requires no scan to have stamped the row since. A scan that
    /// confirms what the row already says changes none of the columns above,
    /// only this.
    pub seen: Option<SeenStamp>,
}

/// The scan-state columns a scan writes each time it sees a row
/// ([`MediaStore::mark_seen`], [`MediaStore::mark_for_reprobe`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeenStamp {
    pub last_scanned: i64,
    pub last_seen_scan_id: i64,
    pub probe_schema_version: i64,
}

impl SeenStamp {
    pub fn of(state: &ScanState) -> Self {
        Self {
            last_scanned: state.last_scanned,
            last_seen_scan_id: state.last_seen_scan_id,
            probe_schema_version: state.probe_schema_version,
        }
    }
}

impl ListedRow {
    /// `item` as listed, with no scan stamp read.
    pub fn of(item: &MediaItem) -> Self {
        Self {
            path: item.path.clone(),
            kind: item.kind,
            extra: item.extra.clone(),
            title: item.title.clone(),
            seen: None,
        }
    }

    /// This row, also guarded on the scan stamp `state` read.
    #[must_use]
    pub fn with_seen(self, state: &ScanState) -> Self {
        Self {
            seen: Some(SeenStamp::of(state)),
            ..self
        }
    }
}

/// T68 — a user's resolved parental-control scope, applied as a query filter
/// so page totals and offsets stay honest (vs post-filtering a page). Built
/// from `UserPolicy.max_parental_rating` + the config rating table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParentalScope {
    /// Official-rating strings (lowercased) whose configured score is within
    /// the user's `max_parental_rating`. An item whose rating is not in this
    /// set (scored above the max, or unknown to the table) is filtered.
    pub allowed_ratings_lc: Vec<String>,
    /// Whether unrated items (NULL / empty `official_rating`) are blocked.
    pub block_unrated: bool,
}

/// User-policy tag restriction, applied in SQL like [`ParentalScope`]. Names
/// are lowercased; an item's tags match without regard to case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagScope {
    /// An item carrying any of these is hidden.
    pub blocked_lc: Vec<String>,
    /// When non-empty, only an item carrying one of these is shown.
    pub allowed_lc: Vec<String>,
}

/// LIB-B2 — the residual scalar / boolean `/Items` chip filters (the
/// `ExcludeItemTypes` / `MediaTypes` / `HasSubtitles` / resolution / width /
/// index-number / name-prefix / `Ids` / probe-`Genres` family). Every field
/// reaches the SQL ONLY as a bound parameter; the predicates mirror the
/// legacy in-memory `filter_and_sort` semantics byte-for-byte.
///
/// `Default` = no residual filter (every field inert).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaFilters {
    /// `ExcludeItemTypes` — drop items of any listed kind (`kind NOT IN`).
    pub exclude_kinds: Vec<MediaKind>,
    /// Restrict to these kinds — the `MediaTypes=Audio|Video` projection,
    /// pre-intersected with `MediaQuery.kinds` by the API. Empty = inert.
    /// Distinct from `MediaQuery.kinds` so the two can stack without one
    /// clobbering the other (both apply as `kind IN`).
    pub media_type_kinds: Vec<MediaKind>,
    /// `HasSubtitles` — `Some(true)` keeps only items with at least one
    /// embedded subtitle track (`subtitle_tracks_json IS NOT NULL`);
    /// `Some(false)` keeps only those without.
    pub has_subtitles: Option<bool>,
    /// `Is4K` — `Some(true)` keeps only `width >= 3840`; `Some(false)` keeps
    /// only items whose width is present and `< 3840`. Items lacking a width
    /// drop either way (mirrors `width.map(..) == Some(want)`).
    pub is_4k: Option<bool>,
    /// `IsHD` — `Some(true)` keeps only `1280 <= width < 3840`; `Some(false)`
    /// keeps only items whose width is present and outside that band.
    pub is_hd: Option<bool>,
    /// `Is3D` — `Some(true)` keeps items whose primary file or any grouped
    /// edition is 3D; `Some(false)` keeps only items with no 3D version.
    pub is_3d: Option<bool>,
    /// Books no client can open (`book_format = 'unreadable'`): `Some(true)`
    /// keeps every item except those; `Some(false)` keeps only those (B1420).
    /// Items that are not books are never dropped by `Some(true)`.
    pub book_readable: Option<bool>,
    /// `MinWidth` — keep only items whose `width >= n`.
    pub min_width: Option<u32>,
    /// `MaxWidth` — keep only items whose `width <= n`.
    pub max_width: Option<u32>,
    /// `MinIndexNumber` — keep only items whose `episode_number >= n`.
    pub min_index_number: Option<u32>,
    /// `MaxIndexNumber` — keep only items whose `episode_number <= n`.
    pub max_index_number: Option<u32>,
    /// `NameStartsWith` / `NameStartsWithOrGreater` — case-insensitive title
    /// prefix (`LOWER(title) LIKE 'prefix%'`).
    pub name_starts_with: Option<String>,
    /// `NameLessThan` — strict case-insensitive upper bound on the title
    /// (`LOWER(title) < bound`). Used by the "0-9" letter chip.
    pub name_less_than: Option<String>,
    /// `Ids` — restrict to these numeric store ids (`id IN`). Empty Vec when
    /// the param was absent. An EMPTY-but-PRESENT `Ids=` (the API signals
    /// this via [`MediaFilters::ids_present`]) matches nothing.
    pub ids: Vec<MediaId>,
    /// Whether an `Ids=` param was present at all (even if it parsed to zero
    /// numeric ids). When `true` with an empty [`MediaFilters::ids`] the
    /// query matches nothing (Jellyfin's "you asked for nothing" semantics).
    pub ids_present: bool,
    /// `Genres=` — the LEGACY probe-column genre filter: keep items whose
    /// whole `probe.genre` string (case-folded) is in this set. Distinct
    /// from the entity-backed [`MediaQuery::genre_wire_id`] pivot; kept for
    /// byte-identical parity with the in-memory `filter_and_sort` which
    /// matched the raw probe column, not the join.
    pub genre_probe_names: Vec<String>,
    /// LIB-B2 — component-boundary path-prefix scope: keep items whose `path`
    /// equals this prefix OR lives strictly under it (`path = p` OR
    /// `path LIKE p || '/%'`). The fallback for a `ParentId` that names a
    /// configured media root WITHOUT a typed-library entity row (the entity
    /// path uses [`ParentFilter::Library`]). Boundary-safe: `/media/movies`
    /// never claims `/media/movies-4k`, mirroring `Path::starts_with`.
    pub path_prefix: Option<String>,
    /// LIB-B2 — LEGACY `ParentId=<genre>` fallback: keep items whose
    /// `probe.genre` field, SPLIT on `|`/`,` and trimmed (the
    /// [`split_genre_field`] convention), CONTAINS this token (case-folded).
    /// Distinct from [`MediaFilters::genre_probe_names`] (which matches the
    /// WHOLE genre string — the `?Genres=` filter's semantics). Active only
    /// when the `item_genres` entity join is empty (un-backfilled pre-LIB-C4
    /// rows), preserving the legacy `restrict_to_parent` genre fallback.
    pub genre_probe_token: Option<String>,
    /// `AudioLanguages` — keep items with at least one audio track whose
    /// language is in this set (case-insensitive). Empty = inert.
    pub audio_languages: Vec<String>,
    /// `SubtitleLanguages` — as [`MediaFilters::audio_languages`], over the
    /// embedded subtitle tracks.
    pub subtitle_languages: Vec<String>,
    /// FR-906 (V1606) — `None` (the default) leaves every extra out, so no
    /// listing, search, facet or rail can show one by accident, except from a
    /// query that names its items ([`MediaFilters::ids_present`]); `Some(folder)`
    /// keeps ONLY the extras whose owner folder is `folder`. Applied always,
    /// not only when [`MediaFilters::is_active`].
    pub extras_of: Option<String>,
    /// FR-906 (V1608) — an extra carries no rating or tags of its own, so a
    /// query under a parental or tag scope leaves every extra out (fails
    /// closed) but the ones listed here. The server lists them only on a
    /// query naming its items ([`MediaFilters::ids_present`]), after judging
    /// each named extra by its owner: an extra passes the scope's rating and
    /// tag tests only while its row still holds the owner it was judged by,
    /// so one reclassified or moved to another owner between the check and
    /// the query is left out.
    pub extras_vetted: Vec<VettedExtra>,
    /// FR-906 — keeps only the extras (`extra_type IS NOT NULL`), on a query
    /// naming its items: the cheap way to find which named items are extras.
    pub extras_only: bool,
    /// FR-906 (V1607, V1608) — leaves out every video marked to be read
    /// again (`probe_schema_version = 0`), whose extra classification is
    /// pending: an extra's row may still name the owner it had before a
    /// move, and an ordinary film moved into an extras folder still reads
    /// as a film. Set on every query for a restricted viewer.
    pub extras_settled: bool,
}

/// FR-906 (V1608) — an extra the server judged by its owner: its id and the
/// owner the row held when it was judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VettedExtra {
    pub id: MediaId,
    pub owner_folder: String,
    pub owner_stem: Option<String>,
}

impl MediaFilters {
    /// Whether any residual filter is active (so the builder emits clauses).
    pub fn is_active(&self) -> bool {
        !self.exclude_kinds.is_empty()
            || !self.media_type_kinds.is_empty()
            || self.has_subtitles.is_some()
            || self.is_4k.is_some()
            || self.is_hd.is_some()
            || self.is_3d.is_some()
            || self.book_readable.is_some()
            || self.min_width.is_some()
            || self.max_width.is_some()
            || self.min_index_number.is_some()
            || self.max_index_number.is_some()
            || self.name_starts_with.is_some()
            || self.name_less_than.is_some()
            || self.ids_present
            || !self.genre_probe_names.is_empty()
            || self.path_prefix.is_some()
            || self.genre_probe_token.is_some()
            || !self.audio_languages.is_empty()
            || !self.subtitle_languages.is_empty()
    }
}

/// LIB-B4 — a full-text search request resolved by [`MediaStore::search`].
///
/// The backend matches `term` against its native FTS index over
/// `title` + `overview` (SQLite fts5 external-content vtable; postgres a
/// GENERATED `tsvector` column + GIN), returning items ranked best-first.
/// The result is a SUPERSET of the legacy case-insensitive substring match
/// on `title`: the backend UNIONs the ranked FTS hits with a substring
/// match so mid-word substrings the tokenizer can't reach (e.g. `kemon`
/// inside `Pokemon`) are never dropped — the substring arm is part of the
/// search CONTRACT on BOTH backends (not a per-backend fallback), so the
/// two stay behaviourally identical.
///
/// `term` reaches the SQL ONLY as a bound parameter; the FTS query string
/// is assembled from `term`'s whitespace-split tokens, each sanitised to
/// `[A-Za-z0-9]` runs + a trailing prefix marker, so no operator syntax
/// (`"`, `:`, `*`, `(`, `OR`, `NEAR`, …) leaks into the matcher.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchQuery {
    /// The raw user search term. Empty / whitespace-only matches nothing.
    pub term: String,
    /// Restrict to these [`MediaKind`]s (`kind IN (…)`). Empty = no kind
    /// filter (mirrors `/Search/Hints?IncludeItemTypes=`).
    pub kinds: Vec<MediaKind>,
    /// Max rows to return. The ranked page is sliced to `limit` AFTER the
    /// FTS + substring union + de-dup.
    pub limit: u32,
    /// Zero-based offset into the ranked result (for paging hints).
    pub offset: u32,
}

/// LIB-B5 — which facet dimensions [`MediaStore::facets`] should aggregate
/// for a base [`MediaQuery`]. Each `true` dimension yields one
/// `Vec<FacetValue>` ([`MediaFacets`]) of `(value, count)` over the items
/// matching the base query — the data a client filter UI needs to show how
/// many items each chip would leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FacetRequest {
    pub genres: bool,
    pub studios: bool,
    pub tags: bool,
    pub years: bool,
    pub official_ratings: bool,
    pub people: bool,
    /// Distinct audio-track language codes in scope.
    pub audio_languages: bool,
    /// Distinct embedded subtitle-track language codes in scope.
    pub subtitle_languages: bool,
    /// Distinct languages an item in scope, or its show, has a stored
    /// description in (`metadata_translations`).
    pub description_languages: bool,
    /// Distinct audio and subtitle languages of the other files (editions,
    /// parts) grouped under items in scope. Apart from the two track
    /// dimensions above, which count what the item filters match.
    pub edition_languages: bool,
}

impl Default for FacetRequest {
    /// The default `/Items/Filters2` set: the dimensions Jellyfin's filter
    /// drawer renders. `people` is opt-in (large cardinality) and off by
    /// default.
    fn default() -> Self {
        FacetRequest {
            genres: true,
            studios: true,
            tags: true,
            years: true,
            official_ratings: true,
            people: false,
            audio_languages: false,
            subtitle_languages: false,
            description_languages: false,
            edition_languages: false,
        }
    }
}

impl FacetRequest {
    /// Whether any facet dimension is requested.
    pub fn is_any(&self) -> bool {
        self.genres
            || self.studios
            || self.tags
            || self.years
            || self.official_ratings
            || self.people
            || self.audio_languages
            || self.subtitle_languages
            || self.description_languages
            || self.edition_languages
    }
}

/// LIB-B5 — one facet bucket: a display value, its wire id (the 32-hex
/// synth id for entity facets; the raw value for scalar facets like year /
/// rating), and the number of base-query items in the bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FacetValue {
    /// The human display value (genre name, studio name, "2019", "PG-13").
    pub value: String,
    /// The wire id a `?Genres=` / `?Studios=` / `?Years=` chip would send.
    /// For entity facets this is the entity's `wire_id`; for scalar facets
    /// it equals `value`.
    pub wire_id: String,
    /// How many items in the base query fall in this bucket.
    pub count: u32,
}

/// LIB-B5 — the aggregated facet counts for a base [`MediaQuery`]. Each
/// field is the bucket list for one requested dimension (empty when the
/// dimension wasn't requested or had no values). Counts reflect the base
/// query's WHERE scope (parent / kind / entity / user-data filters).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaFacets {
    pub genres: Vec<FacetValue>,
    pub studios: Vec<FacetValue>,
    pub tags: Vec<FacetValue>,
    /// Production-year buckets, descending by year (newest first).
    pub years: Vec<FacetValue>,
    pub official_ratings: Vec<FacetValue>,
    pub people: Vec<FacetValue>,
    /// Audio languages, most common first; `value == wire_id ==` the
    /// lower-cased stored language code.
    pub audio_languages: Vec<FacetValue>,
    pub subtitle_languages: Vec<FacetValue>,
    /// Stored description languages, most common first; `value == wire_id ==`
    /// the code the provider's text was stored under. A show's description
    /// counts each of its episodes in scope.
    pub description_languages: Vec<FacetValue>,
    /// Languages of grouped files' tracks, lower-cased; several spellings of
    /// one language may each have a bucket.
    pub edition_audio_languages: Vec<FacetValue>,
    pub edition_subtitle_languages: Vec<FacetValue>,
}

/// Whether [`MediaStore::merge_user_data`] carries the resume point over.
/// A position only means the same moment in a file with the same timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldResume {
    Carry,
    Drop,
}

/// What [`MediaStore::retire_folded_copy`] did with a folded copy's row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetiredCopy {
    /// Its marks were carried and its row deleted, in one step.
    Retired,
    /// Nothing changed: `left_out` of its marks would not fit under
    /// [`ANNOTATIONS_PER_ITEM`] on an item it folds into, so the copy stays
    /// its own item with its marks.
    Kept { left_out: u64 },
    /// The store keeps no marks and left the row for the sweep.
    LeftToSweep,
}

pub trait MediaStore: Send + Sync {
    fn get(&self, id: MediaId)
        -> impl std::future::Future<Output = DomainResult<MediaItem>> + Send;

    /// The items carrying `ids`, in the order of `ids`. An id with no row
    /// (deleted since the caller learned it) is skipped, not an error. A
    /// backend should answer in one query; the default loops over
    /// [`get`](Self::get).
    fn get_many(
        &self,
        ids: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaItem>>> + Send {
        async move {
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                match self.get(*id).await {
                    Ok(item) => out.push(item),
                    Err(DomainError::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(out)
        }
    }

    fn put(&self, item: MediaItem) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Upsert many items. Equivalent to calling [`put`](Self::put) on each in
    /// order: when an id repeats, the last occurrence wins. A backend may
    /// commit the batch as a unit (one transaction instead of one commit per
    /// item); the default just loops over `put`.
    ///
    /// If an item cannot be written, every other item is still written and
    /// the first error is returned, so one bad row never discards its
    /// neighbours.
    fn put_batch(
        &self,
        items: &[MediaItem],
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send {
        async move {
            let mut first_err = None;
            for item in items {
                if let Err(e) = self.put(item.clone()).await {
                    first_err.get_or_insert(e);
                }
            }
            first_err.map_or(Ok(()), Err)
        }
    }

    fn list(&self) -> impl std::future::Future<Output = DomainResult<Vec<MediaItem>>> + Send;

    /// LIB-B1 — resolve a [`MediaQuery`] as ONE parameterised statement,
    /// returning the requested page of items plus the TOTAL number of rows
    /// that matched the filters BEFORE `LIMIT`/`OFFSET` (the
    /// `TotalRecordCount` Jellyfin reports). The page respects the
    /// allowlisted [`SortKey`] order, `start_index` (OFFSET) and `limit`
    /// (LIMIT). The total is computed in the same scan via a window count
    /// (`COUNT(*) OVER ()`) so no second round-trip is needed for an empty
    /// or partial page.
    ///
    /// Injection-safe: every value reaches the SQL as a bound parameter;
    /// the only interpolated text is the closed-set [`SortKey`] column map.
    fn query(
        &self,
        q: &MediaQuery,
    ) -> impl std::future::Future<Output = DomainResult<(Vec<MediaItem>, u64)>> + Send;

    /// The ids of the items [`query`](Self::query) would return for `q`, in
    /// the same order and page, without loading their rows. An access check
    /// over a whole library asks for ids only; the default reads full rows.
    fn query_ids(
        &self,
        q: &MediaQuery,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaId>>> + Send {
        async move {
            let (items, _) = self.query(q).await?;
            Ok(items.into_iter().map(|i| i.id).collect())
        }
    }

    /// [`query`](Self::query) without the per-stream and long-text fields:
    /// subtitle, audio and attachment tracks, chapters, alternate sources,
    /// trailers, production locations, provider ids, overview, tagline and
    /// synopsis come back empty. For a caller that folds many rows by their
    /// series, album or dates and never reads those. The default reads full
    /// rows.
    fn query_shallow(
        &self,
        q: &MediaQuery,
    ) -> impl std::future::Future<Output = DomainResult<(Vec<MediaItem>, u64)>> + Send {
        self.query(q)
    }

    /// LIB-B4 — full-text search over `title` + `overview` via the
    /// backend's native FTS (SQLite fts5 external-content vtable; postgres
    /// a GENERATED `tsvector` + GIN). Returns up to `limit` items ranked
    /// best-first (FTS `rank` / `ts_rank`) PLUS the total number of distinct
    /// matches BEFORE `limit`/`offset`. Prefix-friendly (each token matches
    /// as a prefix) and a guaranteed SUPERSET of the legacy substring match
    /// on `title` (see [`SearchQuery`]). An empty / whitespace term returns
    /// `(vec![], 0)`.
    fn search(
        &self,
        q: &SearchQuery,
    ) -> impl std::future::Future<Output = DomainResult<(Vec<MediaItem>, u64)>> + Send;

    /// LIB-B5 — aggregate per-facet counts for the items matching a base
    /// [`MediaQuery`]'s WHERE scope (the parent / kind / entity / user-data
    /// filters; `sort` / `limit` / `start_index` are ignored — facets
    /// describe the WHOLE result set, not a page). Only the dimensions set
    /// in `req` are computed. Powers the Jellyfin `/Items/Filters2` filter
    /// drawer, letting a client show "Action (42)" before the user clicks.
    fn facets(
        &self,
        base: &MediaQuery,
        req: &FacetRequest,
    ) -> impl std::future::Future<Output = DomainResult<MediaFacets>> + Send;

    /// LIB-A1 — read the stored fs-stat signature for one item, or
    /// `None` when the row is absent or predates migration 0016 (no
    /// signature recorded yet, so the caller must re-probe).
    fn scan_state(
        &self,
        id: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Option<ScanState>>> + Send;

    /// The grouped editions stored on row `id` (empty when the row is absent
    /// or has none). The scanner compares this to the editions on disk before
    /// it skips an unchanged primary (B289). The default reads the whole item;
    /// the SQL backends override it with a single-column select, because the
    /// scanner asks once per skipped file.
    fn alternate_sources(
        &self,
        id: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<AlternateMediaSource>>> + Send {
        async move {
            match self.get(id).await {
                Ok(item) => Ok(item.probe.alternate_sources),
                Err(DomainError::NotFound(_)) => Ok(Vec::new()),
                Err(e) => Err(e),
            }
        }
    }

    /// Spec 024 — store one song's tempo and energy, against the file
    /// signature `(mtime, size)` the analysis read. A read returns it in
    /// [`MediaProbe::audio_analysis`] only while the row's scan signature still
    /// matches, so a replaced file reads as unanalysed without any write on the
    /// scan path (V385). `put` never writes these columns, so a re-probe keeps
    /// them. No-op when the row is gone.
    ///
    /// The default reads the item and `put`s it back, which suits in-memory
    /// stores; the SQL stores override it with a single `UPDATE`, because their
    /// `put` does not carry these columns.
    fn put_audio_analysis(
        &self,
        id: MediaId,
        analysis: AudioAnalysis,
        signature: (i64, u64),
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send {
        async move {
            let _ = signature;
            match self.get(id).await {
                Ok(mut item) => {
                    item.probe.audio_analysis = Some(analysis);
                    self.put(item).await
                }
                Err(DomainError::NotFound(_)) => Ok(()),
                Err(e) => Err(e),
            }
        }
    }

    /// Store one file's black-bar check, against the file signature
    /// `(mtime, size)` the check read. Same contract as
    /// [`put_audio_analysis`](Self::put_audio_analysis): a read returns it in
    /// [`MediaProbe::picture_check`] only while the row's scan signature still
    /// matches, `put` never writes it, and a missing row is a no-op.
    fn put_picture_check(
        &self,
        id: MediaId,
        check: PictureCheck,
        signature: (i64, u64),
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send {
        async move {
            let _ = signature;
            match self.get(id).await {
                Ok(mut item) => {
                    item.probe.picture_check = Some(check);
                    self.put(item).await
                }
                Err(DomainError::NotFound(_)) => Ok(()),
                Err(e) => Err(e),
            }
        }
    }

    /// B257 — the id of the row whose `path` is `path`, or `None` when no row
    /// holds it. A row's id is the path-derived one unless it was seeded or
    /// rebound after a move, so the scanner asks this when a lookup by the
    /// path-derived id misses, rather than inserting a second row for the path.
    fn id_at_path(
        &self,
        path: &std::path::Path,
    ) -> impl std::future::Future<Output = DomainResult<Option<MediaId>>> + Send;

    /// LIB-A1 — open a scan run against `root`, recording the start
    /// time. Returns the new `scan_runs.id` used as the mark-and-sweep
    /// token for `mark_seen` / `sweep_unseen` / `finish_scan`.
    fn begin_scan(
        &self,
        root: &std::path::Path,
    ) -> impl std::future::Future<Output = DomainResult<i64>> + Send;

    /// LIB-A1 — stamp `id` as seen by scan run `scan_id`, persisting the
    /// freshly-stat'd `mtime` / `size`. No-op (zero rows) when the id is
    /// absent — the caller `put`s before marking on a fresh insert.
    fn mark_seen(
        &self,
        id: MediaId,
        scan_id: i64,
        mtime: i64,
        size: u64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// V1587 — stamp `id` as seen by scan run `scan_id` and nothing else, so
    /// the sweep keeps it: its stored signature, probe schema version and
    /// last-scanned time stay as they were, and a copy kept as its own item
    /// without being read this pass is still re-read when it next needs to
    /// be. `false` when there is no such row. The default re-stamps the
    /// stored signature through [`MediaStore::mark_seen`], which also
    /// advances the rest; stores with a probe schema override it.
    fn keep_seen(
        &self,
        id: MediaId,
        scan_id: i64,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send {
        async move {
            let Some(stored) = self.scan_state(id).await? else {
                return Ok(false);
            };
            self.mark_seen(id, scan_id, stored.file_mtime, stored.file_size)
                .await?;
            Ok(true)
        }
    }

    /// V1607 — stamp `id` as seen by scan run `scan_id`, so the sweep keeps
    /// it, and have the next pass read it again whatever its signature says
    /// (its probe schema version is cleared). For a file whose
    /// classification could not be finished this pass: a moved file keeps
    /// its mtime and size, so its signature alone would skip it for good.
    /// `false` when there is no such row. The default only keeps it seen;
    /// stores with a probe schema override it.
    fn mark_for_reprobe(
        &self,
        id: MediaId,
        scan_id: i64,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send {
        self.keep_seen(id, scan_id)
    }

    /// Stamp many rows' scan signatures in ONE transaction. During a scan the
    /// bulk of writes are `mark_seen`s for unchanged files; committing each
    /// autonomously fsyncs the WAL per row and pressures checkpointing, which
    /// showed up as occasional ~1s `UPDATE media_items` stalls under scan load.
    /// Batching amortizes the commit cost. `items` = `(id, mtime, size)`. The
    /// default loops per-item (correct, unbatched) so non-sqlite stores keep
    /// working; the sqlite store overrides with a real transaction.
    fn mark_seen_batch(
        &self,
        items: &[(MediaId, i64, u64)],
        scan_id: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send {
        async move {
            for &(id, mtime, size) in items {
                self.mark_seen(id, scan_id, mtime, size).await?;
            }
            Ok(())
        }
    }

    /// LIB-A1 — root-scoped mark-and-sweep delete. Removes
    /// `media_items` rows under `root_prefix` whose `last_seen_scan_id`
    /// is NULL or != `scan_id` (i.e. not observed by the current run),
    /// returning the deleted ids. Root-scoped so sweeping one root never
    /// deletes another root's items (V10: a single atomic DELETE).
    fn sweep_unseen(
        &self,
        scan_id: i64,
        root_prefix: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaId>>> + Send;

    /// B98 / V1587 — whether a sweep of `root_prefix` taken now would trip
    /// the blast-radius guard. Asked before a pass retires its folded
    /// copies, while they are still unseen rows, so the guard weighs them
    /// with every other row the pass would delete, as when the sweep
    /// deleted them. Stores without the guard answer `false`.
    fn sweep_would_abort(
        &self,
        scan_id: i64,
        root_prefix: &str,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send {
        let _ = (scan_id, root_prefix);
        async { Ok(false) }
    }

    /// LIB-A1 — close the scan run, recording the finish time and the
    /// seen/swept counts for observability.
    fn finish_scan(
        &self,
        scan_id: i64,
        items_seen: i64,
        items_swept: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// LIB-A6 — find the first `media_items` row whose stored content
    /// [`Fingerprint`] equals `fp`, or `None` when no row carries that
    /// fingerprint (including rows predating migration 0017 whose column
    /// is NULL). "First" is by ascending id for determinism. Lets the
    /// scanner recognise a moved/renamed file (whose path-derived id
    /// changed) by its stable content digest.
    fn find_by_fp(
        &self,
        fp: Fingerprint,
    ) -> impl std::future::Future<Output = DomainResult<Option<MediaItem>>> + Send;

    /// LIB-A6 — persist the content fingerprint for `id`. Dedicated
    /// setter (rather than widening `put`) so the scanner can stamp the
    /// fingerprint independently of the probe-write path. No-op (zero
    /// rows) when the id is absent, mirroring [`mark_seen`](Self::mark_seen).
    fn set_fingerprint(
        &self,
        id: MediaId,
        fp: Fingerprint,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// LIB-A7 — rebind an existing row to a new `path`, keeping its `id`
    /// (and therefore every `user_data` FK / watch-history row hung off
    /// it). Used by the scanner's move/rename detection: a file recognised
    /// by content [`Fingerprint`] under a new path has its row's `path`
    /// column repointed in place rather than being swept + re-inserted
    /// under a fresh path-derived id. No-op (zero rows) when the id is
    /// absent, mirroring [`mark_seen`](Self::mark_seen).
    fn rebind_path(
        &self,
        id: MediaId,
        new_path: &std::path::Path,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// FR-906 (V1607) — [`rebind_path`](Self::rebind_path), but only while
    /// the row is still the extra (or not-an-extra) `was` says, as the
    /// caller read it; `false`, writing nothing, when it is not (the start-up
    /// backfill marked it after the read). The caller then rebinds with the
    /// mark to read it again, so a moved row never keeps a classification
    /// nobody checked against its new path. The default reads then writes;
    /// the SQL stores guard the one `UPDATE`.
    fn rebind_path_if_extra_is(
        &self,
        id: MediaId,
        new_path: &std::path::Path,
        was: Option<&ExtraOf>,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send {
        async move {
            let now = match self.get(id).await {
                Ok(item) => item.extra,
                Err(DomainError::NotFound(_)) => return Ok(true),
                Err(e) => return Err(e),
            };
            if now.as_ref() != was {
                return Ok(false);
            }
            self.rebind_path(id, new_path).await?;
            Ok(true)
        }
    }

    /// FR-906 (V1607) — [`rebind_path`](Self::rebind_path) and
    /// [`mark_for_reprobe`](Self::mark_for_reprobe) in one write: a moved
    /// extra's row never holds its new path without the mark, so no reader
    /// sees the new path with the classification (owner) of the old one
    /// unmarked. The default does the two in turn; the SQL stores override
    /// it with one `UPDATE`.
    fn rebind_path_for_reprobe(
        &self,
        id: MediaId,
        new_path: &std::path::Path,
        scan_id: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send {
        async move {
            self.rebind_path(id, new_path).await?;
            self.mark_for_reprobe(id, scan_id).await?;
            Ok(())
        }
    }

    /// FR-906 (V1607) — store row `id` as the extra `extra` titled `title`
    /// (a locked title stays): a film, with no series. Only the columns that
    /// say so are written, and only while the row is still what the caller
    /// read (`was`: its path, kind, classification and title). So any newer
    /// write to those stands (a scan's other classification, a metadata
    /// refresh's title), a row moved or deleted since is left alone (and
    /// not brought back), and a repeat is a no-op. Returns whether a row
    /// changed.
    fn mark_extra(
        &self,
        id: MediaId,
        was: &ListedRow,
        title: &str,
        extra: &ExtraOf,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// Copy each user's played, play count, favourite and resume state for
    /// `from` onto `into`, keeping the furthest of the two: played or
    /// favourite on either stays set, the higher play count wins, and resume
    /// follows the later play. With [`FoldResume::Drop`] the resume point
    /// stays `into`'s own, for files whose timelines differ (a double
    /// episode folded into one of its episodes). Stored audio and subtitle
    /// choices are not copied: their stream indexes name the other file's
    /// streams. A book's reading place follows its resume point: with
    /// [`FoldResume::Carry`] the newer save of the two is kept (V1391).
    /// Annotations are not copied here, and a store that keeps them merges
    /// in [`retire_folded_copy`] instead, in the step that deletes the copy
    /// (V1587). Used
    /// when a file's row is folded into another item as one of its versions.
    ///
    /// [`retire_folded_copy`]: Self::retire_folded_copy
    /// Idempotent; a no-op when `into` has no row. Stores
    /// without user data keep the default.
    fn merge_user_data(
        &self,
        from: MediaId,
        into: MediaId,
        resume: FoldResume,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send {
        let _ = (from, into, resume);
        async { Ok(()) }
    }

    /// How many of the folded copy `from`'s annotations would not fit under
    /// [`ANNOTATIONS_PER_ITEM`] on the items in `into` (those it folds into
    /// with [`FoldResume::Carry`]), counting each user apart. Read before a
    /// fold, so a copy whose marks do not fit is kept as its own item before
    /// any state is merged (V1587). Stores without annotations answer 0.
    fn annotations_left_out(
        &self,
        from: MediaId,
        into: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send {
        let _ = (from, into);
        async { Ok(0) }
    }

    /// Retires the folded copy `from` into the items it is now a version of:
    /// in one transaction, with the copy's row and its annotations locked
    /// against adds, edits and deletes, each viewer's state is merged onto
    /// every item in `into` as [`merge_user_data`] does, each user's
    /// annotations are copied onto every item it carries its place to
    /// ([`FoldResume::Carry`]; once: by origin, and a note edited since an
    /// earlier copy carried), and the copy's row is deleted. So a mark added,
    /// edited or deleted on the copy is either in the copy or refused as on a
    /// missing item, and a pass that stops never leaves a copy to be made
    /// again. When the marks would not all fit, counted on exactly the rows
    /// that would be inserted, it changes nothing (no state merged either)
    /// and answers [`RetiredCopy::Kept`] (V1587). Stores without annotations
    /// answer [`RetiredCopy::LeftToSweep`] and the caller merges with
    /// [`merge_user_data`].
    ///
    /// [`merge_user_data`]: Self::merge_user_data
    fn retire_folded_copy(
        &self,
        from: MediaId,
        into: &[(MediaId, FoldResume)],
    ) -> impl std::future::Future<Output = DomainResult<RetiredCopy>> + Send {
        let _ = (from, into);
        async { Ok(RetiredCopy::LeftToSweep) }
    }

    /// LIB-D4 — upsert one artwork row for `(item_id, role)`. `role` is an
    /// [`ArtworkRole::as_str`] token (`"Primary"` / `"Backdrop"` / …);
    /// `source` is `"local"` or `"url"`; `locator` is the absolute sidecar
    /// path (for `local`) or the remote URL (for `url`). One row per
    /// `(item, role)` — re-`set`ing the same role overwrites the locator so
    /// the highest-priority source wins (the resolver feeds rows in
    /// priority order; the scanner writes the winner). IO-free signature —
    /// the SQL lives in the store impls (V12).
    fn set_artwork(
        &self,
        item_id: MediaId,
        role: &str,
        source: &str,
        locator: &str,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// B124 — record that this item's artwork BYTES were replaced, rotating
    /// every `ImageTag` it advertises so clients fetch the new picture instead
    /// of the copy they cached for a week.
    ///
    /// Called where bytes change (a provider download, a manual upload, a
    /// delete) — NOT from `set_artwork`, which the scanner calls on every pass
    /// to re-record the same sidecar path and which would otherwise invalidate
    /// every client's image cache on every scan.
    fn bump_art_version(
        &self,
        item_id: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// LIB-D4 — every artwork row for `item_id` as `(role, source,
    /// locator)` triples, ordered by `role`. Empty Vec when the item has no
    /// recorded artwork. The D5 image-serving branch reads this to serve a
    /// recorded sidecar before falling back to ffmpeg frame-extraction.
    fn artwork_for(
        &self,
        item_id: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<(String, String, String)>>> + Send;

    /// Write the 5 online-match columns for `id` in one UPDATE. `confidence`
    /// is `None` for `nfo_id`/`manual`. No-op (zero rows) if the id is absent.
    fn set_item_match(
        &self,
        item_id: MediaId,
        provider: &str,
        external_id: &str,
        source: &str,
        confidence: Option<f32>,
        refreshed_at: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Items eligible for online enrichment: `match_source` NULL or in
    /// (`search`,`none`,`nfo_id`), not refreshed since `ttl_cutoff`, kind
    /// movie/episode, ascending id, capped at `limit`. An episode is eligible
    /// only once its show has a `series_metadata` row (V892: it takes its
    /// record from the show's match). Excludes `manual` only —
    /// a user's explicit pick is never revisited, while an NFO id merely
    /// settles WHICH record the item is and short-circuits the search on every
    /// refresh, so re-admitting one re-fetches that record without
    /// reconsidering the match.
    fn items_needing_match(
        &self,
        limit: i64,
        ttl_cutoff: i64,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaItem>>> + Send;

    /// Audio items still lacking cover art, eligible for an album-art lookup:
    /// kind `audio`, `has_primary_art` false, `match_source` NULL or in
    /// (`search`,`none`), not refreshed since `ttl_cutoff`, ascending id,
    /// capped at `limit`.
    ///
    /// Separate from [`items_needing_match`](Self::items_needing_match)
    /// because the two select disjoint sets for different reasons. That query
    /// is restricted to movies and episodes and asks "what metadata is stale?";
    /// this one asks "what has no cover?" — a track whose overview and year are
    /// perfectly current is still worth a lookup if its tile is blank, and a
    /// track that already has art is not worth one however old its match is.
    /// Excluding rows that already have art also means an album resolved once
    /// never spends a rate-limited MusicBrainz search again.
    /// `current_miss_marker` is the `match_external_id` a miss reached by the
    /// CURRENT lookup logic carries. A row stamped with anything else is
    /// re-admitted immediately regardless of `ttl_cutoff`: its verdict came
    /// from an older, worse query, and holding it for the full TTL would mean
    /// an improvement to that query does nothing for a month on exactly the
    /// albums it fixes.
    fn audio_items_needing_art(
        &self,
        limit: i64,
        ttl_cutoff: i64,
        current_miss_marker: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaItem>>> + Send;

    /// Delete every artwork row recorded by `provider` and re-admit those items
    /// for a fresh lookup, returning how many items were affected.
    ///
    /// The escape hatch for a provider whose MATCHING changed rather than
    /// whose data did. A cached cover is keyed on `has_primary_art`, which the
    /// eligibility query uses to skip items that already have art — so an item
    /// given the WRONG cover is invisible to every later pass, however much the
    /// matcher improves. Clearing the provider's rows is what lets a corrected
    /// matcher revisit its own mistakes.
    fn clear_provider_artwork(
        &self,
        provider: &str,
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send;

    /// One page of the artwork rows whose source the image route serves from
    /// disk ([`artwork_source_is_item_servable`]), ordered by `(item_id, role)`
    /// and strictly after `after`. `None` starts from the first row.
    ///
    /// Keyset paging: a sweep that relinks or deletes the rows it has just read
    /// neither skips nor revisits one, because the cursor is a key, not an
    /// offset.
    fn servable_artwork_page(
        &self,
        after: Option<(MediaId, String)>,
        limit: i64,
    ) -> impl std::future::Future<Output = DomainResult<Vec<ArtworkRow>>> + Send;

    /// Remove the artwork row `(item_id, role)` whose file is gone and bump the
    /// item's art version so clients refetch. A removed Primary also clears
    /// `has_primary_art`. With `readmit`, the item's `metadata_refreshed_at` is
    /// cleared so the next match pass picks it up for online art, unless its
    /// match is `manual` (a user's explicit pick is never revisited).
    fn remove_dead_artwork(
        &self,
        item_id: MediaId,
        role: &str,
        readmit: bool,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Count of linked genres/people/studios for `id` (fill-if-empty gate).
    fn item_entity_counts(
        &self,
        item_id: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<EntityCounts>> + Send;
}

/// Linked-entity population counts for one item (online-enrich fill-if-empty gate).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntityCounts {
    pub genres: u32,
    pub people: u32,
    pub studios: u32,
}

/// Per-(user, item) state Jellyfin tracks: watched/unwatched, play
/// count, resume position, favourite flag. T33 — drives the watched
/// indicator + resume tiles in jellyfin-web.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UserItemData {
    pub played: bool,
    pub play_count: u32,
    /// Resume position in Jellyfin's 100ns ticks (10_000_000 per
    /// second). Stays 0 once the item is fully played.
    pub last_played_position_ticks: u64,
    pub is_favorite: bool,
    /// Unix-seconds timestamp of the last progress/playback event.
    /// `0` means "never played" — kept separate from `played` so a
    /// favourited-but-never-played item still reports last_played=0.
    pub last_played_at: i64,
    /// The audio track this user last played the item with, so a resume
    /// returns to it instead of re-running the language preference. `None`
    /// means they never chose one.
    pub audio_stream_index: Option<i32>,
    /// The subtitle track this user last played the item with. Signed and
    /// distinct from `None`: `-1` is subtitles explicitly OFF, a choice that
    /// must survive a resume exactly as a chosen track does.
    pub subtitle_stream_index: Option<i32>,
}

/// A resume position as stored, with the row's `last_played_at`: what
/// [`UserDataStore::set_resume_position_if`] expects to find before it
/// writes (051 FR-401). Remove names the row it read; an Undo names the row
/// its Remove left (position 0, the same last played). `played` and
/// `play_count` are matched too: a Mark played or a finished play in the
/// same second as the Remove leaves `last_played_at` as it was, but not
/// those (CR #1618).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeMark {
    pub position_ticks: u64,
    pub last_played_at: i64,
    pub played: bool,
    pub play_count: u32,
}

/// What one in-flight playback report says about the item: where the viewer
/// is and, when the report names them, which tracks they are playing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackProgress {
    pub position_ticks: u64,
    /// Unix seconds at which the report was taken.
    pub at: i64,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    /// Apply the report only when the stored `last_played_at` is strictly
    /// older than `at`. Set for a report that was held back and is written
    /// late: anything stored since (a stop, on this replica or another) is
    /// newer than the moment the report was taken and must win. A live report
    /// leaves it unset and is applied unless the stored play is more than
    /// [`LIVE_WRITE_SKEW_SECS`] newer than `at`, so a replica whose clock
    /// runs a little behind another's is not silenced, and a report that
    /// stalled on its way never undoes a newer play (ADR-0167).
    pub only_if_newer: bool,
}

/// How far a live write's time (a progress report or a stop, stamped with
/// the server's now) may be behind the stored `last_played_at` and still be
/// applied: the clock skew allowed between replicas. A stored play newer than
/// that was written after the live write was stamped (an offline place sent
/// meanwhile, or a later report), and a live write never undoes it.
pub const LIVE_WRITE_SKEW_SECS: i64 = 5;

/// A playback's end as a stop reports it, written by
/// [`UserDataStore::record_playback_stop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackStop {
    /// The resume point; ignored (stored as 0) when `finished`.
    pub position_ticks: u64,
    /// Past the played threshold: marks played and counts one more play.
    pub finished: bool,
    /// Unix seconds the stop was taken (the server's now).
    pub at: i64,
    /// The tracks the stop names; `None` keeps the stored one.
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
}

/// A place played from a download while the server could not be told, sent
/// once it can (spec 051 FR-102, ADR-0167).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfflinePlay {
    /// The resume point; ignored (stored as 0) when `finished`.
    pub position_ticks: u64,
    /// A finished play: marks played and adds one to the play count.
    pub finished: bool,
    /// Unix seconds it was played.
    pub at: i64,
    /// `at` is the server's now, not the device's time (none was sent, or
    /// one ahead of the server's clock). A retry of the same record then
    /// carries a later `at`, so a finished one is not written over a row
    /// that is already finished: it counts no second play.
    pub at_moved: bool,
    /// The device's id for this record, the same on every send of it; 0 when
    /// the device sent none. Stored on the row, so a retry of a record that
    /// was already stored is refused whatever its time says.
    pub record_id: u64,
}

/// What [`UserDataStore::record_offline_play`] did with a play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfflineWrite {
    /// Stored; the row as it now stands.
    Stored(UserItemData),
    /// The stored play is as new or newer: nothing written.
    NotNewer,
    /// The row was last written by this very record (its `record_id`):
    /// a retry, nothing written.
    Repeat,
}

pub trait UserDataStore: Send + Sync {
    fn get_user_data(
        &self,
        user: UserId,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<UserItemData>> + Send;

    /// Record a playback report in one statement and return the row as stored.
    /// Touches only the resume position, `last_played_at` and the tracks the
    /// report names; `played`, `play_count` and `is_favorite` are left exactly
    /// as they are, so a concurrent change to them is never overwritten by a
    /// stale read-modify-write. With `only_if_newer` set, a report not
    /// strictly newer than the stored `last_played_at` is dropped and the
    /// stored row returned: a report held back for a while must not overwrite
    /// what a later event (a stop, on this replica or another) already wrote.
    fn record_playback_progress(
        &self,
        user: UserId,
        item: MediaId,
        progress: PlaybackProgress,
    ) -> impl std::future::Future<Output = DomainResult<UserItemData>> + Send;

    fn set_user_data(
        &self,
        user: UserId,
        item: MediaId,
        data: UserItemData,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Record a playback's end in one statement and return the row as
    /// stored: the resume point (0 when finished), `last_played_at`, the
    /// tracks it names, and for a finished stop `played` and one more play,
    /// added in the write so a play stored meanwhile (an offline record, a
    /// stop on another replica) is never lost to a stale read. `None` when
    /// the stored play is more than [`LIVE_WRITE_SKEW_SECS`] newer than
    /// `stop.at` and nothing was written: a stop never undoes a newer play.
    /// Favourite is left as stored.
    fn record_playback_stop(
        &self,
        user: UserId,
        item: MediaId,
        stop: PlaybackStop,
    ) -> impl std::future::Future<Output = DomainResult<Option<UserItemData>>> + Send;

    /// Record an offline play in one statement, only when `play.at` is
    /// strictly newer than the stored `last_played_at` and the row was not
    /// last written by the same record (`play.record_id`, when not 0), and
    /// return what it did. The comparisons are in the write itself, so a play
    /// stored meanwhile by another replica is never overwritten (V1569) and a
    /// retry is never stored twice. Touches the resume point,
    /// `last_played_at` and the stored record id; a finished play also sets
    /// `played` and adds one to `play_count`. Favourite and tracks are left
    /// as stored.
    fn record_offline_play(
        &self,
        user: UserId,
        item: MediaId,
        play: OfflinePlay,
    ) -> impl std::future::Future<Output = DomainResult<OfflineWrite>> + Send;

    /// Whether `item` accepted the offline record `record_id` for `user`
    /// (one of the ids [`Self::record_offline_play`] keeps). Reads only: it
    /// tells a retry from an older record without any write.
    fn offline_record_accepted(
        &self,
        user: UserId,
        item: MediaId,
        record_id: u64,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// Set the resume position alone, in one statement, and only while the
    /// row still holds `expect` (051 FR-401). `last_played_at`, played, play
    /// count, favourite and the tracks are left as stored by the statement
    /// itself, so a playback report landing meanwhile is never written over.
    /// Answers the row as written, or `None` when it no longer matches
    /// `expect` (or there is no row) and nothing was written.
    fn set_resume_position_if(
        &self,
        user: UserId,
        item: MediaId,
        position_ticks: u64,
        expect: ResumeMark,
    ) -> impl std::future::Future<Output = DomainResult<Option<UserItemData>>> + Send;

    /// Bulk fetch keyed by `(user, item)`. Items not in the store
    /// default to `UserItemData::default()` — callers do not need to
    /// distinguish "row missing" from "all zeros". O(1) round trip
    /// instead of N point-fetches when rendering a library list.
    fn user_data_bulk(
        &self,
        user: UserId,
        items: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<Vec<UserItemData>>> + Send;

    /// Item ids that have a non-zero `last_played_position_ticks` and
    /// are not flagged as played — drives Jellyfin's Resume row.
    fn resumable_items(
        &self,
        user: UserId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaId>>> + Send;

    /// Every item of `kind` the user has played or has a resume point on,
    /// with its row, most recently played first (ties by id, highest
    /// first). Drives Next Up from the user's own rows instead of a scan of
    /// the whole library (spec 038 FR-105).
    fn started_items(
        &self,
        user: UserId,
        kind: MediaKind,
    ) -> impl std::future::Future<Output = DomainResult<Vec<(MediaId, UserItemData)>>> + Send;
}

/// Where a user left off in a book (023): the reader's opaque locator and the
/// whole-book fraction, 0 to 1. Kept apart from [`UserItemData`] so it never
/// shares a field with `last_played_position_ticks` (V354).
#[derive(Debug, Clone, PartialEq)]
pub struct ReadPosition {
    pub locator: String,
    pub fraction: f32,
    /// Unix seconds the page was read (the client's `readAt`, clamped to the
    /// server's now); the newest reading wins.
    pub updated_at: i64,
}

pub trait ReadPositionStore: Send + Sync {
    fn get_read_position(
        &self,
        user: UserId,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Option<ReadPosition>>> + Send;

    /// One entry per requested item, in order; `None` where nothing is saved.
    fn read_positions_bulk(
        &self,
        user: UserId,
        items: &[MediaId],
    ) -> impl std::future::Future<Output = DomainResult<Vec<Option<ReadPosition>>>> + Send;

    /// Insert the position for `(user, item)`, or replace the stored one when
    /// `position.updated_at` is not older than it (newest reading wins, 036).
    /// Answers whether the position was stored; `false` means a newer one
    /// was already there and is kept. Atomic: one statement decides.
    fn set_read_position(
        &self,
        user: UserId,
        item: MediaId,
        position: ReadPosition,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// Items with a saved fraction above 0 that the user has not marked
    /// played, newest save first: drives "Continue reading".
    fn part_read_items(
        &self,
        user: UserId,
        limit: u32,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaId>>> + Send;
}

/// Why a listener flagged a song's lyrics (spec 051 FR-303). The stored form
/// is [`LyricsFlagReason::label`], also the metric label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LyricsFlagReason {
    /// The lyrics belong to another song.
    WrongSong,
    /// The lyrics are the right ones but out of time with the music.
    OutOfTime,
}

impl LyricsFlagReason {
    pub const ALL: [LyricsFlagReason; 2] =
        [LyricsFlagReason::WrongSong, LyricsFlagReason::OutOfTime];

    /// Stable string: the stored `reason` column and the metric label.
    pub fn label(self) -> &'static str {
        match self {
            LyricsFlagReason::WrongSong => "wrong_song",
            LyricsFlagReason::OutOfTime => "out_of_time",
        }
    }

    /// The reason a stored label names, or `None` for an unknown one.
    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.label() == label)
    }
}

/// One stored lyrics flag, for the admin list (spec 051 FR-304).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsFlagRow {
    pub item_id: MediaId,
    /// The song's title, joined from the item.
    pub item_name: String,
    pub user_id: UserId,
    pub user_name: String,
    pub reason: LyricsFlagReason,
    /// Unix seconds.
    pub flagged_at: i64,
}

/// Lyrics flags (spec 051 FR-303, migration 0084). Split from [`MediaStore`]
/// like [`ReadPositionStore`] so in-memory test stores need not implement it.
pub trait LyricsFlagStore: Send + Sync {
    /// Store one user's flag on one song. A flag already there (same song,
    /// user and reason) is kept as it is: answers `true` when a new row was
    /// stored, `false` when it was already there.
    fn flag_lyrics(
        &self,
        item: MediaId,
        user: UserId,
        reason: LyricsFlagReason,
        at: i64,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// Every flag, newest first.
    fn lyrics_flags(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<LyricsFlagRow>>> + Send;

    /// Delete every flag on one song (an admin dismissing them); answers how
    /// many rows went.
    fn clear_lyrics_flags(
        &self,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send;
}

/// What an [`Annotation`] marks (spec 051 FR-504, FR-505, FR-905).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnotationKind {
    /// A place: a book's locator, or a time in an audiobook's track.
    Bookmark,
    /// A range of a book's text, `locator` to `end_locator`, with its quote.
    Highlight,
    /// A place in a book with the reader's own words on it.
    Note,
}

impl AnnotationKind {
    pub const ALL: [Self; 3] = [Self::Bookmark, Self::Highlight, Self::Note];

    /// The stored `kind` column value, also the metric label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bookmark => "bookmark",
            Self::Highlight => "highlight",
            Self::Note => "note",
        }
    }

    /// The kind a stored `kind` column names; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// A bookmark, highlight or note a user keeps on one item (spec 051). Only
/// its owner ever reads or changes it. A book's place is the reader's opaque
/// `locator` (the same format as [`ReadPosition::locator`]) and
/// `position_ms` is `None`; an audiobook track's place is `position_ms`, a
/// time in that track, and `locator` is empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    /// The store's row id; what edit and remove name.
    pub id: u64,
    pub item: MediaId,
    pub kind: AnnotationKind,
    pub locator: String,
    pub position_ms: Option<u64>,
    /// Where a highlighted range ends; `None` for a single place.
    pub end_locator: Option<String>,
    /// The highlighted text.
    pub quote: Option<String>,
    pub note: Option<String>,
    /// Unix milliseconds, the server's clock.
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// What [`AnnotationStore::add_annotation`] stores: an [`Annotation`]
/// without the fields the store fills in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAnnotation {
    pub kind: AnnotationKind,
    pub locator: String,
    pub position_ms: Option<u64>,
    pub end_locator: Option<String>,
    pub quote: Option<String>,
    pub note: Option<String>,
}

/// The answer of [`AnnotationStore::add_annotation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddedAnnotation {
    Added(Annotation),
    /// The user already holds `held` annotations on the item, at least the
    /// cap the call named; nothing was stored.
    Full {
        held: u64,
    },
}

/// V1587 — the most annotations one user keeps on one item. An add past it
/// is refused, and a fold (V1391) carries no more than the room it leaves.
pub const ANNOTATIONS_PER_ITEM: u32 = 2000;

/// A user's bookmarks, highlights and notes (spec 051, migration 0086). Every
/// call is scoped by the user: an id another user owns reads as absent.
/// Deleting the user or the item deletes their rows.
pub trait AnnotationStore: Send + Sync {
    /// `user`'s annotations on `item`, oldest first (ties by id).
    fn annotations(
        &self,
        user: UserId,
        item: MediaId,
    ) -> impl std::future::Future<Output = DomainResult<Vec<Annotation>>> + Send;

    /// Stores `new` on `item` for `user` at `now_ms`, unless the user already
    /// holds `max_per_item` or more there. The count and the insert are one
    /// statement.
    fn add_annotation(
        &self,
        user: UserId,
        item: MediaId,
        new: NewAnnotation,
        now_ms: i64,
        max_per_item: u32,
    ) -> impl std::future::Future<Output = DomainResult<AddedAnnotation>> + Send;

    /// Replaces the note on `user`'s annotation `id` (`None` clears it) and
    /// answers it as stored; `None` when `user` holds no annotation `id`, or
    /// when `if_updated_at_ms` is given and the annotation was changed since
    /// (its updated time is another): the check and the write are one
    /// statement, so an edit landing in between is never overwritten (V1589).
    /// The updated time always moves forward, by a millisecond at least,
    /// so two edits in one millisecond still tell apart.
    fn edit_annotation_note(
        &self,
        user: UserId,
        id: u64,
        note: Option<String>,
        now_ms: i64,
        if_updated_at_ms: Option<i64>,
    ) -> impl std::future::Future<Output = DomainResult<Option<Annotation>>> + Send;

    /// `user`'s annotation `id`, or `None` when they hold none by that id.
    fn annotation(
        &self,
        user: UserId,
        id: u64,
    ) -> impl std::future::Future<Output = DomainResult<Option<Annotation>>> + Send;

    /// Removes `user`'s annotation `id`; answers the removed row, `None`
    /// when they held none by that id.
    fn remove_annotation(
        &self,
        user: UserId,
        id: u64,
    ) -> impl std::future::Future<Output = DomainResult<Option<Annotation>>> + Send;
}

/// Per-user free-form preferences (UserConfiguration + display
/// preferences). Stored as JSON strings — the schema lives in
/// jellyfin-web's UserConfigurationDto and varies by version, so
/// the storage layer treats them as opaque payloads.
pub trait PreferenceStore: Send + Sync {
    fn get_user_configuration(
        &self,
        user: UserId,
    ) -> impl std::future::Future<Output = DomainResult<Option<String>>> + Send;

    fn set_user_configuration(
        &self,
        user: UserId,
        json: &str,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    fn get_display_preferences(
        &self,
        user: UserId,
        dp_id: &str,
        client: &str,
    ) -> impl std::future::Future<Output = DomainResult<Option<String>>> + Send;

    fn set_display_preferences(
        &self,
        user: UserId,
        dp_id: &str,
        client: &str,
        json: &str,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;
}

/// Per-user key/value preferences the native API serves (`Prefs`). Values
/// are opaque bytes; which keys exist and how large a value may be is the
/// caller's policy, not the store's. Separate from [`PreferenceStore`],
/// whose rows are Jellyfin JSON documents keyed by display-preference id
/// and client, which a flat key per user does not fit.
pub trait UserPrefStore: Send + Sync {
    /// The value stored under `key` for `user`, or `None` when never set.
    fn get_user_pref(
        &self,
        user: UserId,
        key: &str,
    ) -> impl std::future::Future<Output = DomainResult<Option<Vec<u8>>>> + Send;

    /// Stores `value` under `key` for `user`, replacing any earlier value.
    fn set_user_pref(
        &self,
        user: UserId,
        key: &str,
        value: &[u8],
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Removes `key` for `user`; `true` when there was a value to remove.
    fn delete_user_pref(
        &self,
        user: UserId,
        key: &str,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// Every user's value under `key`, in one read, for a listing that
    /// needs it per user. Users with no value are absent.
    fn user_prefs_for_key(
        &self,
        key: &str,
    ) -> impl std::future::Future<Output = DomainResult<Vec<(UserId, Vec<u8>)>>> + Send;
}

/// Persisted transcode negotiation for a PlaySessionId (Phase B1 —
/// zero-downtime deploys). `decision_json` / `source_probe_json` are opaque
/// serde payloads owned by the server layer (`device_profile::Decision` +
/// [`MediaProbe`]); the store treats them as text, mirroring the
/// [`PreferenceStore`] JSON convention, so pharos-core stays codec-agnostic.
/// A replica that never saw the original negotiation can reload it from here
/// and serve the next segment instead of 410-ing a mid-stream client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedTranscodeSession {
    pub media_id: MediaId,
    pub decision_json: String,
    pub source_probe_json: String,
    /// JSON array of ABSOLUTE subtitle stream indices this client must have
    /// BURNED, resolved from the SubtitleProfiles it declared at PlaybackInfo.
    ///
    /// Persisted rather than recomputed because the client's profile is visible
    /// on that one request only — a rehydrated session that lost it would fall
    /// back to burning every requested subtitle, which is exactly the expensive
    /// default this set exists to avoid.
    pub burn_subtitle_indices_json: String,
    /// Who negotiated the session. `None` for a row written before sessions
    /// recorded it.
    pub holder: Option<SessionHolder>,
}

/// The user who negotiated a play session and the id of the token they used
/// ([`TokenStore::token_id`]), so the session ends with that token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHolder {
    pub user_id: UserId,
    pub token_id: String,
}

/// Who owns a play session's lease (B1490, migration 0082), read when a
/// takeover is refused, to say why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGrant {
    /// 0 = never leased.
    pub epoch: i64,
    /// `None` once let go.
    pub lease_until_unix_secs: Option<i64>,
    /// The file the first lease was taken playing.
    pub source: Option<String>,
}

/// Cross-replica store for [`PersistedTranscodeSession`]s keyed on
/// PlaySessionId. The in-memory `TranscodeSessionRegistry` is the hot cache;
/// this is the shared source of truth a failed-over replica falls back to.
///
/// `get` deliberately does NOT touch `updated_at`: the common path is a local
/// cache hit, so segment GETs never write to the DB; the row is stamped only
/// on negotiate (`upsert`) and on a failover re-cache. `prune` therefore uses
/// a generous cutoff — the row is a failover breadcrumb, not a liveness clock.
pub trait TranscodeSessionStore: Send + Sync {
    /// Upsert the session, setting `updated_at = now_unix_secs`.
    fn upsert_transcode_session(
        &self,
        play_session_id: &str,
        session: &PersistedTranscodeSession,
        now_unix_secs: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Makes `holder` the session's holder, stamping `updated_at`, but only
    /// when the row exists: `false` = no such row, and none is created. A
    /// session another replica stopped must not come back through a stale
    /// local cache (B256), which an upsert would allow.
    ///
    /// With `epoch`, only while the session's grant epoch has not moved past
    /// it ([`Self::lease_transcode_session`]): a grant the session has moved
    /// on from changes nothing. Not past rather than equal, so a grant unsure
    /// whether its first lease committed (epoch 1, or still 0) is fenced as 1.
    fn update_transcode_session_holder(
        &self,
        play_session_id: &str,
        holder: &SessionHolder,
        now_unix_secs: i64,
        epoch: Option<i64>,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// Fetch a session by PlaySessionId. `None` = no such row, or one last
    /// written before `updated_since_unix_secs`: an expired session must not
    /// authorize anything while it waits for the pruner.
    fn get_transcode_session(
        &self,
        play_session_id: &str,
        updated_since_unix_secs: i64,
    ) -> impl std::future::Future<Output = DomainResult<Option<PersistedTranscodeSession>>> + Send;

    fn remove_transcode_session(
        &self,
        play_session_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Drop sessions with `updated_at < cutoff_unix_secs`; returns the count
    /// removed. Called periodically by the owning replica.
    fn prune_transcode_sessions(
        &self,
        cutoff_unix_secs: i64,
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send;

    /// Remove `holder`'s live sessions (`updated_at >= updated_since_unix_secs`)
    /// other than `except_play_session_id`, keeping the newest `keep - 1` of
    /// them so that with the excepted row at most `keep` remain. Removal is a
    /// stop: the row is deleted, as `remove_transcode_session` does. One
    /// statement, so concurrent mints across replicas cannot both skip the
    /// trim. Returns the removed ids, oldest first.
    fn trim_transcode_sessions_for_holder(
        &self,
        holder: UserId,
        except_play_session_id: &str,
        keep: usize,
        updated_since_unix_secs: i64,
    ) -> impl std::future::Future<Output = DomainResult<Vec<String>>> + Send;

    /// The first native grant's lease on a session it just negotiated
    /// (B1490): its grant epoch goes from 0 to 1, it plays `source`, and its
    /// grant has it until `lease_until_unix_secs`. `None` when the session
    /// is gone or was claimed already. Answers the epoch the grant holds.
    fn lease_transcode_session(
        &self,
        play_session_id: &str,
        source: &str,
        lease_until_unix_secs: i64,
    ) -> impl std::future::Future<Output = DomainResult<Option<i64>>> + Send;

    /// A renewal's takeover of a claimed session no grant holds (B1490), in
    /// one statement, so two renewals on two replicas cannot both win: only
    /// when the session was claimed before, plays `source`, is `holder`'s
    /// user's, was written at or after `updated_since_unix_secs`, and its
    /// lease has lapsed (`< now_unix_secs`) or been let go. It then answers
    /// to `holder`, its epoch moves on (so the grants before it are fenced
    /// out) and its new grant has it until `lease_until_unix_secs`. Answers
    /// the new epoch, or `None` when any of that does not hold.
    fn take_over_transcode_session(
        &self,
        play_session_id: &str,
        source: &str,
        holder: &SessionHolder,
        now_unix_secs: i64,
        updated_since_unix_secs: i64,
        lease_until_unix_secs: i64,
    ) -> impl std::future::Future<Output = DomainResult<Option<i64>>> + Send;

    /// Extends the lease of the grant at `epoch` to `lease_until_unix_secs`.
    /// `false` when the session is gone, was let go, or another grant owns
    /// it now.
    fn renew_transcode_session_lease(
        &self,
        play_session_id: &str,
        epoch: i64,
        lease_until_unix_secs: i64,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// Lets the session go while it is still at `epoch`, so a renewal may
    /// take it over at once. `false` when another grant owns it now, or it
    /// is gone.
    fn release_transcode_session_lease(
        &self,
        play_session_id: &str,
        epoch: i64,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// The session's lease as it stands; `None` when there is no row.
    fn transcode_session_grant(
        &self,
        play_session_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Option<SessionGrant>>> + Send;

    /// A grant's stop: removes the session only while its epoch has not
    /// moved past `epoch` (as for the holder update), so a stop from a grant
    /// it has moved on from cannot end the stream its new grant plays.
    /// `false` when nothing was removed.
    fn remove_transcode_session_at(
        &self,
        play_session_id: &str,
        epoch: i64,
    ) -> impl std::future::Future<Output = DomainResult<bool>> + Send;

    /// The grant epoch a claimed session was at when its row was removed
    /// (B1490), by any end: a grant's stop, the session cap, a REST stop.
    /// Every removal of a row with a grant epoch above 0 records it, in the
    /// same transaction, and the prune forgets it with the sessions. `None`
    /// when no such removal is remembered.
    fn transcode_session_end(
        &self,
        play_session_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Option<i64>>> + Send;
}

/// Persisted SyncPlay group snapshot (Phase B4 — zero-downtime deploys).
///
/// The group's whole coordination state (leader, playback anchor, queue,
/// member roster, group name, readiness gate) is serialized by the sync layer
/// into `state_json` — the store treats it as opaque text, keeping pharos-core
/// free of any dependency on the `pharos-sync` wire types. `epoch_unix_ms` is
/// the group's wall-clock time base: it is persisted separately (not inside the
/// blob) because a replica that acquires ownership after a deploy must derive
/// the actor's monotonic `server_ms` clock from the SAME epoch the original
/// owner used, so already-scheduled `at_server_ms` instants stay absolute
/// across the handoff.
///
/// A single row per group is the source of truth; the per-group advisory-lock
/// owner is the sole writer, so no normalized/concurrent-update schema is
/// needed. `updated_at` (unix seconds) drives the idle-group pruner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedSyncGroup {
    pub group_id: String,
    pub epoch_unix_ms: i64,
    pub state_json: String,
    pub updated_at: i64,
}

/// Cross-replica store for [`PersistedSyncGroup`] snapshots keyed on group id.
///
/// The in-memory group actor is the hot coordinator/cache; this is the shared
/// state a replica re-hydrates from when it acquires ownership of a group whose
/// previous owner drained during a rolling deploy. SQLite deployments stay
/// single-replica (the actor never leaves the process), so this exists purely
/// for the Postgres multi-replica path — but the trait is implemented on both
/// backends for parity + testability.
pub trait SyncGroupStore: Send + Sync {
    /// Upsert the group snapshot, setting `updated_at = now_unix_secs`.
    fn upsert_sync_group(
        &self,
        group: &PersistedSyncGroup,
        now_unix_secs: i64,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Fetch a group snapshot by id. `None` = no such row.
    fn get_sync_group(
        &self,
        group_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<Option<PersistedSyncGroup>>> + Send;

    /// Every persisted group snapshot (for the `/SyncPlay/List` surface, which
    /// must include groups owned by other replicas). Ordered newest first by
    /// `updated_at`, ties broken by ascending `group_id`, on every backend.
    fn list_sync_groups(
        &self,
    ) -> impl std::future::Future<Output = DomainResult<Vec<PersistedSyncGroup>>> + Send;

    fn remove_sync_group(
        &self,
        group_id: &str,
    ) -> impl std::future::Future<Output = DomainResult<()>> + Send;

    /// Drop group snapshots with `updated_at < cutoff_unix_secs`; returns the
    /// count removed. Guards against a snapshot outliving a crash that never
    /// ran the group's own teardown.
    fn prune_sync_groups(
        &self,
        cutoff_unix_secs: i64,
    ) -> impl std::future::Future<Output = DomainResult<u64>> + Send;
}

pub trait Scanner: Send + Sync {
    fn scan(
        &self,
        root: &std::path::Path,
    ) -> impl std::future::Future<Output = DomainResult<Vec<MediaItem>>> + Send;
}

/// Result of a single probe call. `kind` informs MediaItem classification;
/// `probe` carries the full metadata block persisted on the item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeInfo {
    pub kind: MediaKind,
    pub probe: MediaProbe,
}

impl ProbeInfo {
    /// Backwards-compat shortcut for old callers that only checked
    /// `duration_ms`. Reads through to the inner probe block.
    pub fn duration_ms(&self) -> Option<u64> {
        self.probe.duration_ms
    }

    pub fn container(&self) -> Option<&str> {
        self.probe.container.as_deref()
    }
}

pub trait Prober: Send + Sync {
    fn probe(
        &self,
        path: &std::path::Path,
    ) -> impl std::future::Future<Output = DomainResult<ProbeInfo>> + Send;
}

/// Future transcoding ops (T8, T9). Inherits `probe` from `Prober`.
pub trait Transcoder: Prober {}

pub trait Clock: Send + Sync {
    fn now_unix_ms(&self) -> u64;
}

/// Live-TV channel exposed to Jellyfin clients via the /LiveTv API
/// surface (T47). `stream_url` is what the channel's video pulls
/// from — pharos may either pass-through or transcode depending on
/// the client's DeviceProfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveChannel {
    /// Stable id within the backend (e.g. `tvg-id` from M3U or
    /// HDHomeRun's `GuideNumber`).
    pub id: String,
    pub number: String,
    pub name: String,
    pub logo_url: Option<String>,
    pub stream_url: String,
    pub group_title: Option<String>,
}

/// EPG entry — one upcoming program on a channel. `start_unix_ms`
/// / `end_unix_ms` are absolute timestamps; consumers convert to
/// Jellyfin's ISO-8601 wire shape at the DTO boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpgProgram {
    pub channel_id: String,
    pub title: String,
    pub description: Option<String>,
    pub start_unix_ms: u64,
    pub end_unix_ms: u64,
}

pub trait TunerBackend: Send + Sync {
    fn channels(&self) -> impl std::future::Future<Output = DomainResult<Vec<LiveChannel>>> + Send;

    /// EPG programmes in `[start_unix_ms, end_unix_ms)`. Backends
    /// without an EPG return an empty Vec.
    fn programs(
        &self,
        start_unix_ms: u64,
        end_unix_ms: u64,
    ) -> impl std::future::Future<Output = DomainResult<Vec<EpgProgram>>> + Send;
}

#[cfg(test)]
mod video_3d_format_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    struct VariantNameSerializer;

    #[derive(Debug)]
    struct TestSerError;
    impl std::fmt::Display for TestSerError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "ser error")
        }
    }
    impl std::error::Error for TestSerError {}
    impl serde::ser::Error for TestSerError {
        fn custom<T: std::fmt::Display>(_msg: T) -> Self {
            TestSerError
        }
    }

    impl serde::Serializer for VariantNameSerializer {
        type Ok = &'static str;
        type Error = TestSerError;
        type SerializeSeq = serde::ser::Impossible<&'static str, TestSerError>;
        type SerializeTuple = serde::ser::Impossible<&'static str, TestSerError>;
        type SerializeTupleStruct = serde::ser::Impossible<&'static str, TestSerError>;
        type SerializeTupleVariant = serde::ser::Impossible<&'static str, TestSerError>;
        type SerializeMap = serde::ser::Impossible<&'static str, TestSerError>;
        type SerializeStruct = serde::ser::Impossible<&'static str, TestSerError>;
        type SerializeStructVariant = serde::ser::Impossible<&'static str, TestSerError>;

        fn serialize_unit_variant(
            self,
            _name: &'static str,
            _variant_index: u32,
            variant: &'static str,
        ) -> Result<Self::Ok, Self::Error> {
            Ok(variant)
        }

        fn serialize_bool(self, _v: bool) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_i8(self, _v: i8) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_i16(self, _v: i16) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_i32(self, _v: i32) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_i64(self, _v: i64) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_u8(self, _v: u8) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_u16(self, _v: u16) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_u32(self, _v: u32) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_u64(self, _v: u64) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_f32(self, _v: f32) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_f64(self, _v: f64) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_char(self, _v: char) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_str(self, _v: &str) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_bytes(self, _v: &[u8]) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_some<T: ?Sized + Serialize>(self, _v: &T) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_unit_struct(self, _name: &'static str) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_newtype_struct<T: ?Sized + Serialize>(
            self,
            _name: &'static str,
            _v: &T,
        ) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_newtype_variant<T: ?Sized + Serialize>(
            self,
            _name: &'static str,
            _vi: u32,
            _v: &'static str,
            _val: &T,
        ) -> Result<Self::Ok, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_tuple_struct(
            self,
            _name: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeTupleStruct, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_tuple_variant(
            self,
            _name: &'static str,
            _vi: u32,
            _v: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeTupleVariant, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_struct(
            self,
            _name: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeStruct, Self::Error> {
            Err(TestSerError)
        }
        fn serialize_struct_variant(
            self,
            _name: &'static str,
            _vi: u32,
            _v: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeStructVariant, Self::Error> {
            Err(TestSerError)
        }
    }

    #[test]
    fn video_3d_format_serde_wire_strings() {
        use serde::de::value::StrDeserializer;

        let cases = [
            (Video3DFormat::HalfSideBySide, "HalfSideBySide"),
            (Video3DFormat::FullSideBySide, "FullSideBySide"),
            (Video3DFormat::FullTopAndBottom, "FullTopAndBottom"),
            (Video3DFormat::HalfTopAndBottom, "HalfTopAndBottom"),
            (Video3DFormat::Mvc, "MVC"),
        ];
        for (variant, wire) in cases {
            let serialized = variant.serialize(VariantNameSerializer).expect("serialize");
            assert_eq!(serialized, wire);
            let deserialized =
                Video3DFormat::deserialize(StrDeserializer::<serde::de::value::Error>::new(wire))
                    .expect("deserialize");
            assert_eq!(deserialized, variant);
        }
    }

    #[test]
    fn metric_labels_are_distinct() {
        use std::collections::HashSet;
        let format_labels: HashSet<&'static str> =
            Video3DFormat::ALL.iter().map(|f| f.wire_name()).collect();
        assert_eq!(format_labels.len(), Video3DFormat::ALL.len());

        let source_labels: HashSet<&'static str> =
            Detect3DSource::ALL.iter().map(|s| s.label()).collect();
        assert_eq!(source_labels.len(), Detect3DSource::ALL.len());
    }

    #[test]
    fn video_3d_format_from_str_and_display() {
        for variant in Video3DFormat::ALL {
            let s = variant.to_string();
            assert_eq!(s, variant.wire_name());
            let parsed: Video3DFormat = s.parse().expect("parse canonical");
            assert_eq!(parsed, variant);
        }
        // Case-insensitive "mvc" and canonical variations
        assert_eq!(
            "mvc".parse::<Video3DFormat>().expect("parse mvc"),
            Video3DFormat::Mvc
        );
        assert_eq!(
            "Mvc".parse::<Video3DFormat>().expect("parse Mvc"),
            Video3DFormat::Mvc
        );
        assert_eq!(
            "halfsidebyside"
                .parse::<Video3DFormat>()
                .expect("parse lower"),
            Video3DFormat::HalfSideBySide
        );

        // Error carrying offending input value
        let err = "UnknownFormat".parse::<Video3DFormat>().unwrap_err();
        assert_eq!(err, ParseVideo3DFormatError("UnknownFormat".to_string()));
        assert_eq!(
            err.to_string(),
            "unknown 3D video format: \"UnknownFormat\""
        );
    }

    #[test]
    fn from_probe_signals_mkv_stereo_mode() {
        assert_eq!(
            Video3DFormat::from_probe_signals(
                Some("left_right"),
                None,
                None,
                None,
                false,
                Some(1920),
                Some(1080)
            ),
            (Some(Video3DFormat::HalfSideBySide), Some("probe_tag"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                Some("left_right"),
                None,
                None,
                None,
                false,
                Some(3840),
                Some(1080)
            ),
            (Some(Video3DFormat::FullSideBySide), Some("probe_tag"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                Some("top_bottom"),
                None,
                None,
                None,
                false,
                Some(1920),
                Some(1080)
            ),
            (Some(Video3DFormat::HalfTopAndBottom), Some("probe_tag"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                Some("top_bottom"),
                None,
                None,
                None,
                false,
                Some(1920),
                Some(2160)
            ),
            (Some(Video3DFormat::FullTopAndBottom), Some("probe_tag"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                Some("block_lr"),
                None,
                None,
                None,
                false,
                None,
                None
            ),
            (Some(Video3DFormat::Mvc), Some("probe_tag"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                Some("anaglyph_cyan_red"),
                None,
                None,
                None,
                false,
                None,
                None
            ),
            (None, Some("anaglyph"))
        );
    }

    #[test]
    fn from_probe_signals_side_data_type() {
        assert_eq!(
            Video3DFormat::from_probe_signals(
                None,
                Some("side by side"),
                None,
                None,
                false,
                Some(1920),
                Some(1080)
            ),
            (Some(Video3DFormat::HalfSideBySide), Some("probe_sidedata"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                None,
                Some("side by side"),
                None,
                None,
                false,
                Some(3840),
                Some(1080)
            ),
            (Some(Video3DFormat::FullSideBySide), Some("probe_sidedata"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                None,
                Some("top and bottom"),
                None,
                None,
                false,
                Some(1920),
                Some(1080)
            ),
            (
                Some(Video3DFormat::HalfTopAndBottom),
                Some("probe_sidedata")
            )
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                None,
                Some("top and bottom"),
                None,
                None,
                false,
                Some(1920),
                Some(2160)
            ),
            (
                Some(Video3DFormat::FullTopAndBottom),
                Some("probe_sidedata")
            )
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                None,
                Some("frame alternate"),
                None,
                None,
                false,
                None,
                None
            ),
            (Some(Video3DFormat::Mvc), Some("probe_sidedata"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                None,
                Some("anaglyph"),
                None,
                None,
                false,
                None,
                None
            ),
            (None, Some("anaglyph"))
        );
    }

    #[test]
    fn from_probe_signals_mvc_profile_and_codec() {
        assert_eq!(
            Video3DFormat::from_probe_signals(
                None,
                None,
                None,
                Some("Stereo High"),
                false,
                None,
                None
            ),
            (Some(Video3DFormat::Mvc), Some("probe_mvc"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                None,
                None,
                None,
                Some("Multiview High"),
                false,
                None,
                None
            ),
            (Some(Video3DFormat::Mvc), Some("probe_mvc"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(None, None, Some("mvc"), None, false, None, None),
            (Some(Video3DFormat::Mvc), Some("probe_mvc"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(
                None,
                None,
                Some("h264_mvc"),
                None,
                false,
                None,
                None
            ),
            (Some(Video3DFormat::Mvc), Some("probe_mvc"))
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(None, None, None, None, true, None, None),
            (Some(Video3DFormat::Mvc), Some("probe_mvc"))
        );
    }

    #[test]
    fn from_probe_signals_2d_and_unknown() {
        assert_eq!(
            Video3DFormat::from_probe_signals(None, None, None, None, false, None, None),
            (None, None)
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(Some("mono"), None, None, None, false, None, None),
            (None, None)
        );
        assert_eq!(
            Video3DFormat::from_probe_signals(Some("0"), None, None, None, false, None, None),
            (None, None)
        );
    }

    #[test]
    fn probe_schema_version_is_current() {
        assert_eq!(PROBE_SCHEMA_VERSION, 9);
    }

    #[test]
    fn video_3d_format_is_packed_sbs_or_tab() {
        assert!(Video3DFormat::HalfSideBySide.is_packed_sbs_or_tab());
        assert!(Video3DFormat::FullSideBySide.is_packed_sbs_or_tab());
        assert!(Video3DFormat::FullTopAndBottom.is_packed_sbs_or_tab());
        assert!(Video3DFormat::HalfTopAndBottom.is_packed_sbs_or_tab());
        assert!(!Video3DFormat::Mvc.is_packed_sbs_or_tab());
    }

    #[test]
    fn media_probe_video_3d_format_default() {
        let mut probe = MediaProbe::default();
        assert_eq!(probe.video_3d_format, None);
        assert!(!probe.is_3d());

        probe.video_3d_format = Some(Video3DFormat::FullSideBySide);
        assert_eq!(probe.video_3d_format, Some(Video3DFormat::FullSideBySide));
        assert!(probe.is_3d());
    }
}

#[cfg(test)]
mod tests;
