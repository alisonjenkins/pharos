use serde::Deserialize;
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Config {
    pub server: ServerConfig,
    pub obs: ObsConfig,
    pub media: MediaConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
    /// T68 — optional parental-rating score table. Absent → the built-in US
    /// default table (see [`crate::parental::ParentalRatingMap`]).
    #[serde(default)]
    pub parental: ParentalConfig,
    /// T81 — optional TMDB integration for cast-portrait enrichment. Absent /
    /// no `api_key` → the person-image backfill never spawns (feature off).
    #[serde(default)]
    pub tmdb: TmdbConfig,
    /// Optional TVDB integration, mirroring `tmdb` — supplies `api_key` via
    /// `PHAROS_TVDB_API_KEY` rather than committing it to `config.toml`.
    #[serde(default)]
    pub tvdb: TvdbConfig,
    /// B341 — optional OMDb integration for IMDb and Rotten Tomatoes scores.
    /// Supply `api_key` via `PHAROS_OMDB_API_KEY`, never `config.toml`.
    #[serde(default)]
    pub omdb: OmdbConfig,
    /// Spec 030 — optional OpenSubtitles.com subtitle search and download.
    /// Off unless `api_key` (or `PHAROS_OPENSUBTITLES_API_KEY`) is set.
    #[serde(default)]
    pub opensubtitles: OpenSubtitlesConfig,
    /// Optional MusicBrainz + Cover Art Archive album artwork. Gated on
    /// `contact` rather than a key — see [`MusicBrainzConfig`].
    #[serde(default)]
    pub musicbrainz: MusicBrainzConfig,
    /// Song lyrics: the online provider switch and where its answers are kept.
    #[serde(default)]
    pub lyrics: LyricsConfig,
    /// Spec 040: checking subtitle tracks against their video with the aligner.
    #[serde(default)]
    pub subtitle_check: SubtitleCheckConfig,
    /// Books: the Open Library subject lookup switch (spec 043).
    #[serde(default)]
    pub books: BooksConfig,
    /// Online metadata/artwork enrichment tunables (refresh cadence, batch
    /// size, match-confidence floor). All fields default when the
    /// `[metadata]` section is absent.
    #[serde(default)]
    pub metadata: MetadataConfig,
    /// Track preferences a NEWLY created user starts with. Absent → Jellyfin's
    /// own defaults, which is what every user got before this existed.
    #[serde(default)]
    pub user_defaults: UserDefaultsConfig,
    /// 008 — URL-backed media sources. Absent / `enabled = false` (the default)
    /// leaves the feature entirely off.
    #[serde(default)]
    pub remote: RemoteConfig,
    /// Cast-to-TV seats (009). Absent / no `[[cast.tvs]]` → the feature is inert.
    #[serde(default)]
    pub cast: CastConfig,
    /// Watching together: guest passes (ADR-0173). Absent → defaults (on).
    #[serde(default)]
    pub together: TogetherConfig,
}

/// `[together]` — watching together.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct TogetherConfig {
    /// Members may mint guest passes and guests may redeem them (ADR-0173).
    /// `false` refuses minting, redeeming and every existing guest's
    /// requests; the web UI hides the button.
    #[serde(default = "default_true")]
    pub guest_passes: bool,
}

impl Default for TogetherConfig {
    fn default() -> Self {
        Self { guest_passes: true }
    }
}

/// `[remote]` — URL-backed media sources (008).
///
/// Off by default, and deliberately not merely "unconfigured but harmless":
/// restreaming from most sites is contrary to their terms of service, so
/// switching this on is an operator's decision to make explicitly rather than
/// something a fresh install inherits.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RemoteConfig {
    /// Master switch. `false` (the default) means the ingestion endpoint refuses
    /// and no resolver is ever spawned.
    #[serde(default)]
    pub enabled: bool,
    /// The `yt-dlp` executable. Follows the `PHAROS_FFMPEG` precedent — a bare
    /// name is resolved on `PATH`, so the devShell and the OCI image both work
    /// without configuration, and an operator can pin an absolute path.
    #[serde(default = "default_ytdlp_bin")]
    pub ytdlp_bin: String,
    /// Where fetched source bytes are cached. `None` places it beside the
    /// transcode cache, which is where every other derived artefact lives and is
    /// what the deployment already sizes and retains.
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
    /// Ceiling on the source cache, in bytes. This is TRANSIENT working space,
    /// not library storage: a remote item's row survives eviction because its
    /// identity is the synthetic path, not the bytes, so the only cost of
    /// evicting is re-fetching on next play.
    #[serde(default = "default_remote_cache_max_bytes")]
    pub cache_max_bytes: u64,
    /// How long a resolved media URL is reused before being re-resolved.
    ///
    /// Signed URLs carry their own expiry, which is generally hours, but it is
    /// neither uniform across sites nor always honestly advertised. This is a
    /// ceiling on pharos's own reuse, not a claim about the upstream lifetime:
    /// an expired URL still has to be handled when it is used, because a URL can
    /// be revoked before any TTL elapses.
    #[serde(default = "default_resolve_ttl_secs")]
    pub resolve_ttl_secs: u64,
    /// Hosts a URL may name although they resolve to a private, loopback or
    /// link-local address (B260). Empty, the default, means a catalogued URL
    /// must point at the public internet: cataloguing makes the server fetch
    /// it, and a LAN address would turn that into a request from inside.
    #[serde(default)]
    pub allow_private_hosts: Vec<String>,
}

fn default_ytdlp_bin() -> String {
    "yt-dlp".to_string()
}

/// Parse a boolean env override, or `None` if the value is not recognised.
///
/// Unrecognised is deliberately NOT "false": a typo in a chart value would then
/// silently disable a feature the operator had just switched on, and nothing
/// would say so. `None` leaves the configured value alone and the caller warns.
fn env_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// 8 GiB — a few films' worth of working space, small enough not to crowd the
/// segment cache on the same volume.
fn default_remote_cache_max_bytes() -> u64 {
    8 * 1024 * 1024 * 1024
}

/// 30 minutes. Comfortably inside the shortest signed-URL lifetimes seen in
/// practice while still amortising the resolver spawn across a whole viewing.
fn default_resolve_ttl_secs() -> u64 {
    30 * 60
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ytdlp_bin: default_ytdlp_bin(),
            cache_dir: None,
            cache_max_bytes: default_remote_cache_max_bytes(),
            resolve_ttl_secs: default_resolve_ttl_secs(),
            allow_private_hosts: Vec::new(),
        }
    }
}

/// `[user_defaults]` — the track preferences a newly created user starts with.
///
/// Jellyfin has no notion of a server-wide default: every account begins at the
/// stock values and each person re-picks them by hand. On a family server the
/// stock values are wrong for everyone — "the first audio stream in the
/// container" is how a film with three Ukrainian dubs ahead of its English
/// track plays in Ukrainian for a household that speaks neither.
///
/// Field names and accepted values are Jellyfin's, so what is written here is
/// exactly what jellyfin-web shows in Settings → Playback and a user can still
/// change any of it afterwards. Defaults match Jellyfin's, so an absent section
/// changes nothing.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct UserDefaultsConfig {
    /// `AudioLanguagePreference`: an ISO 639 code (`eng`), the literal
    /// `OriginalLanguage` (rank by each title's own language), or empty for
    /// "no preference". Default empty.
    #[serde(default)]
    pub audio_language_preference: String,
    /// `SubtitleLanguagePreference`, same forms minus `OriginalLanguage`.
    #[serde(default)]
    pub subtitle_language_preference: String,
    /// `SubtitleMode`: `Default` | `Always` | `OnlyForced` | `None` | `Smart`.
    /// Default `Default`.
    #[serde(default = "default_subtitle_mode")]
    pub subtitle_mode: String,
    /// `PlayDefaultAudioTrack`. Jellyfin defaults this ON, which lets a
    /// container's default-flagged track BEAT the language preference — set it
    /// false for the preference to decide. Default true.
    #[serde(default = "default_play_default_audio_track")]
    pub play_default_audio_track: bool,
}

fn default_subtitle_mode() -> String {
    "Default".into()
}

fn default_play_default_audio_track() -> bool {
    true
}

impl Default for UserDefaultsConfig {
    fn default() -> Self {
        Self {
            audio_language_preference: String::new(),
            subtitle_language_preference: String::new(),
            subtitle_mode: default_subtitle_mode(),
            play_default_audio_track: default_play_default_audio_track(),
        }
    }
}

impl UserDefaultsConfig {
    /// Whether anything here departs from Jellyfin's defaults — when nothing
    /// does, user creation writes no configuration row at all.
    pub fn is_stock(&self) -> bool {
        *self == Self::default()
    }

    /// The stored configuration a new user starts with.
    pub fn to_configuration(&self) -> pharos_jellyfin_api::dto::UserConfigurationDto {
        pharos_jellyfin_api::dto::UserConfigurationDto {
            audio_language_preference: self.audio_language_preference.clone(),
            subtitle_language_preference: self.subtitle_language_preference.clone(),
            subtitle_mode: self.subtitle_mode.clone(),
            play_default_audio_track: self.play_default_audio_track,
            ..Default::default()
        }
    }
}

/// `[tmdb]` — TMDB (themoviedb.org) integration. Only `api_key` matters
/// today; it gates the T81 person-image backfill. Supply it via
/// `PHAROS_TMDB_API_KEY` (a k8s Secret env var) rather than committing it to
/// `config.toml`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct TmdbConfig {
    /// TMDB v3 API key. `None` (the default) disables the feature.
    #[serde(default)]
    pub api_key: Option<String>,
}

/// `[tvdb]` — TVDB (thetvdb.com) integration, mirroring `[tmdb]`. Only
/// `api_key` matters today. Supply it via `PHAROS_TVDB_API_KEY` (a k8s
/// Secret env var) rather than committing it to `config.toml`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct TvdbConfig {
    /// TVDB v4 API key. `None` (the default) disables the feature.
    #[serde(default)]
    pub api_key: Option<String>,
}

/// `[opensubtitles]` — OpenSubtitles.com REST API v1 (spec 030, ADR-0069).
/// Supply the secrets via `PHAROS_OPENSUBTITLES_API_KEY`,
/// `PHAROS_OPENSUBTITLES_USERNAME` and `PHAROS_OPENSUBTITLES_PASSWORD` (k8s
/// Secret env vars) rather than putting them in `config.toml`. `Debug` is
/// hand-written so the secrets cannot reach a log line (V570).
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct OpenSubtitlesConfig {
    /// API key from an OpenSubtitles consumer. `None` (the default) turns the
    /// whole feature off.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Account name; with `password` it raises the daily download quota.
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// Languages the background job fills in (slice 2). Default `["en"]`.
    #[serde(default = "default_opensubtitles_languages")]
    pub languages: Vec<String>,
    /// Ceiling on background downloads per UTC day (slice 2). Default 20,
    /// under the lowest account quota.
    #[serde(default = "default_opensubtitles_daily_limit")]
    pub max_downloads_per_day: u32,
}

fn default_opensubtitles_languages() -> Vec<String> {
    vec!["en".to_string()]
}

fn default_opensubtitles_daily_limit() -> u32 {
    20
}

impl Default for OpenSubtitlesConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            username: None,
            password: None,
            languages: default_opensubtitles_languages(),
            max_downloads_per_day: default_opensubtitles_daily_limit(),
        }
    }
}

impl OpenSubtitlesConfig {
    /// `(username, password)` when both are set and non-empty.
    pub fn login(&self) -> Option<(String, String)> {
        match (self.username.as_deref(), self.password.as_deref()) {
            (Some(u), Some(p)) if !u.is_empty() && !p.is_empty() => {
                Some((u.to_string(), p.to_string()))
            }
            _ => None,
        }
    }

    /// The API key when set and non-blank.
    pub fn key(&self) -> Option<&str> {
        self.api_key.as_deref().filter(|k| !k.trim().is_empty())
    }
}

impl std::fmt::Debug for OpenSubtitlesConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenSubtitlesConfig")
            .field("api_key_set", &self.api_key.is_some())
            .field("login_set", &self.login().is_some())
            .field("languages", &self.languages)
            .field("max_downloads_per_day", &self.max_downloads_per_day)
            .finish()
    }
}

/// `[omdb]` — OMDb (omdbapi.com): IMDb and Rotten Tomatoes scores for films
/// and shows (B341). Supply the key via `PHAROS_OMDB_API_KEY` (a k8s Secret
/// env var) rather than committing it to `config.toml`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct OmdbConfig {
    /// OMDb API key. `None` (the default) leaves the ratings sweep off.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Lookups per UTC day. Default 900: under the free tier's 1000, leaving
    /// room for anything else using the same key.
    #[serde(default = "default_omdb_daily_limit")]
    pub daily_limit: u32,
    /// Days before a title's scores are looked up again. Default 30.
    #[serde(default = "default_refresh_ttl_days")]
    pub refresh_ttl_days: u32,
}

fn default_omdb_daily_limit() -> u32 {
    900
}

impl Default for OmdbConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            daily_limit: default_omdb_daily_limit(),
            refresh_ttl_days: default_refresh_ttl_days(),
        }
    }
}

/// `[musicbrainz]` — MusicBrainz + Cover Art Archive album artwork.
///
/// Unlike `[tmdb]` / `[tvdb]` there is no API key: the gate is `contact`.
/// MusicBrainz's policy requires an identifying `User-Agent` carrying a way to
/// reach the operator, and blocks clients that omit one — so rather than
/// inventing a contact address, the feature stays off until an operator states
/// theirs. Set it to a URL or email you actually read.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct MusicBrainzConfig {
    /// Contact URL or email for the `User-Agent`. `None` (the default)
    /// disables album-art enrichment entirely.
    #[serde(default)]
    pub contact: Option<String>,
}

impl MusicBrainzConfig {
    /// The contact string, when it is set to something usable. A blank or
    /// whitespace-only value is treated as unset — sending `pharos/x ( )` would
    /// be rejected by MusicBrainz anyway, and failing at config time is clearer
    /// than failing on every request.
    pub fn contact(&self) -> Option<&str> {
        self.contact
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
    }
}

/// `[books]` — where books' subjects come from beyond their own files.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct BooksConfig {
    /// Look a book with no usable subjects, or no description, up on Open
    /// Library (ADR-0129, ADR-0135). Off by default: each lookup sends the
    /// book's title, author and ISBN to that service. Env: `PHAROS_BOOKS_ONLINE`.
    #[serde(default)]
    pub online_subjects: bool,
}

/// `[lyrics]` — where songs' lyrics come from beyond their own tags and
/// sidecar files.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct LyricsConfig {
    /// Look up lyrics on LRCLIB (lrclib.net) when a song has none locally.
    /// Off by default: each lookup sends the song's title, artist, album and
    /// length to that service. Env: `PHAROS_LYRICS_ONLINE`.
    #[serde(default)]
    pub online: bool,
    /// Base URL of a pharos-aligner service, ADR-0066; unset means no alignment.
    /// Env: `PHAROS_LYRICS_ALIGNER_URL`.
    #[serde(default)]
    pub aligner_url: Option<String>,
    /// Base URL of a second aligner that each finished song is also sent to,
    /// after the primary's answer is stored, for a comparison that is logged
    /// and counted; its answers are never stored or served (spec 039, R21).
    /// Unset means no shadow. Env: `PHAROS_LYRICS_ALIGNER_SHADOW_URL`.
    #[serde(default)]
    pub aligner_shadow_url: Option<String>,
    /// The media directory as the aligner sees it, the same mount as the
    /// server's; item paths under it are sent relative to it, others are not
    /// aligned. Default `/var/lib/pharos/media`. Env:
    /// `PHAROS_LYRICS_ALIGNER_MEDIA_ROOT`.
    #[serde(default)]
    pub aligner_media_root: Option<PathBuf>,
    /// Directory to keep online answers under, so each song is asked about
    /// once rather than once per start (B361). When unset, pharos derives a
    /// `lyrics` sibling of `transcode_cache_dir` / `image_cache_dir` if either
    /// is set; otherwise answers are kept in memory only. Entries are a few
    /// KiB each and need no cap.
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
}

/// `[subtitle_check]` — spec 040. The job runs only with `[lyrics].aligner_url`
/// set (FR-018); the thresholds are FR-007's, calibrated by query (FR-014).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct SubtitleCheckConfig {
    /// Kill switch for the background job. Env: `PHAROS_SUBTITLE_CHECK_ENABLED`.
    pub enabled: bool,
    /// Serve corrections and mark tracks (FR-012/FR-013). Off until a
    /// calibration run (FR-014); while off, checks only log and store.
    pub apply: bool,
    /// Serve timing-check corrections made against an in-sync embedded track
    /// (FR-027): the release's own track is the video's timing, so these are
    /// on by default. Speech and aligner corrections wait for `apply`.
    pub apply_reference: bool,
    /// `T_median`.
    pub median: f32,
    /// `T_line`.
    pub line: f32,
    /// `T_margin`.
    pub margin: f32,
}

impl Default for SubtitleCheckConfig {
    fn default() -> Self {
        let t = pharos_subs::check::verdict::Thresholds::default();
        Self {
            enabled: true,
            apply: false,
            apply_reference: true,
            median: t.median,
            line: t.line,
            margin: t.margin,
        }
    }
}

impl SubtitleCheckConfig {
    /// Which stored corrections subtitle delivery applies (FR-027).
    pub fn corrections(&self) -> crate::subtitle_correction::Policy {
        crate::subtitle_correction::Policy {
            reference: self.apply_reference,
            other: self.apply,
        }
    }

    pub fn thresholds(&self) -> pharos_subs::check::verdict::Thresholds {
        pharos_subs::check::verdict::Thresholds {
            median: self.median,
            line: self.line,
            margin: self.margin,
        }
    }
}

/// `[metadata]` — online metadata/artwork enrichment tunables. All fields
/// have defaults, so the section may be omitted entirely.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct MetadataConfig {
    /// Days before a previously-enriched item is eligible for re-fetch.
    /// Default 30.
    #[serde(default = "default_refresh_ttl_days")]
    pub refresh_ttl_days: u32,
    /// Max items considered per enrichment pass. Default 5000.
    #[serde(default = "default_max_per_pass")]
    pub max_per_pass: i64,
    /// Minimum match-confidence score (0.0-1.0) required to accept an
    /// online match. Default 0.7.
    #[serde(default = "default_match_min_confidence")]
    pub match_min_confidence: f32,
    /// Seconds the enrichment loop idles after a pass that enriched nothing
    /// (the pool is drained) before re-checking for newly-scanned or
    /// TTL-re-admitted items. While a pass is still enriching, the loop
    /// re-runs after a short fixed drain gap instead (see
    /// `metadata_backfill::DRAIN_GAP`), so a large first-boot backlog clears
    /// without waiting a full interval between passes. Default 21600 (6h).
    #[serde(default = "default_refresh_interval_secs")]
    pub refresh_interval_secs: u64,
    /// Ask the provider for the text of shows and episodes matched before
    /// B564 in English and in every language a user picked, and replace a
    /// stored description that is the provider's base-record text (not local
    /// NFO text) with the English one (ADR-0062). The kill switch for that
    /// rewrite. Default true.
    #[serde(default = "default_true")]
    pub fetch_translations: bool,
    /// Spec 033 — `"dry_run"` (default) logs the series split and key
    /// repairs a full scan decides; `"apply"` writes them.
    #[serde(default)]
    pub series_identity_repair: pharos_scanner::series_split::RepairMode,
    /// Artwork whose file is gone from disk is relinked to a same-named file
    /// in the item's folder, or else dropped so online art can replace it, on
    /// a daily sweep (B1180). `false` only logs the dead rows and writes
    /// nothing. Default true.
    #[serde(default = "default_true")]
    pub repair_stale_artwork: bool,
}

fn default_refresh_ttl_days() -> u32 {
    30
}

fn default_max_per_pass() -> i64 {
    5000
}

fn default_match_min_confidence() -> f32 {
    0.7
}

fn default_refresh_interval_secs() -> u64 {
    21_600
}

impl Default for MetadataConfig {
    fn default() -> Self {
        Self {
            refresh_ttl_days: default_refresh_ttl_days(),
            max_per_pass: default_max_per_pass(),
            match_min_confidence: default_match_min_confidence(),
            refresh_interval_secs: default_refresh_interval_secs(),
            fetch_translations: true,
            series_identity_repair: pharos_scanner::series_split::RepairMode::DryRun,
            repair_stale_artwork: true,
        }
    }
}

/// `[parental]` — override the official-rating → score mapping used to enforce
/// each user's `MaxParentalRating`. Empty (the default) selects the built-in
/// US table.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct ParentalConfig {
    /// `rating string → ordinal score`, e.g. `PG-13 = 13`. Only the ordering
    /// vs `MaxParentalRating` matters.
    #[serde(default)]
    pub ratings: HashMap<String, i32>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ServerConfig {
    pub bind: String,
    #[serde(default = "default_server_name")]
    pub name: String,
    /// Directory containing the built Dioxus UI bundle. When set, the
    /// server serves it at `/ui/` (ADR-0038, spec 009
    /// contracts/serving.md). Run `dx build` in `crates/pharos-ui` to
    /// produce one; the OCI image carries one at `/share/pharos-ui`.
    #[serde(default)]
    pub ui_dir: Option<PathBuf>,
    /// Directory pharos writes extracted poster images to. When unset,
    /// /Items/{id}/Images/Primary returns 404.
    #[serde(default)]
    pub image_cache_dir: Option<PathBuf>,
    /// Seek timestamp (seconds) for poster / thumb frame extraction from
    /// video sources. Default 30 suits real movies; lower it for short
    /// test fixtures so the seek lands inside the clip (a seek past EOF
    /// yields no frame and the image 404s).
    #[serde(default = "default_image_seek_seconds")]
    pub image_seek_seconds: u32,
    /// ADR-0073 / V712 — refuse an image request that carries no credential
    /// and no `tag=` this server minted for that image. Off by default:
    /// `pharos_image_tag_check_total{verdict}` counts the verdict either way,
    /// so turn this on once `invalid` and `absent` have gone quiet.
    #[serde(default)]
    pub image_tags_enforced: bool,
    /// Spec 041 / ADR-0123 — serve an eligible H.264 source's video unchanged
    /// on the `h264copy` surface to a client that asks for it, instead of
    /// re-encoding it. Off by default until it is proven on the TV.
    #[serde(default)]
    pub hls_copy_surface: bool,
    /// Soft cap on the extracted-image cache (posters / backdrops / thumbs /
    /// scaled sidecar artwork / chapter thumbs), in bytes. `0` = unbounded
    /// (no janitor — the historical behaviour). When non-zero a periodic
    /// sweep recounts the cache tree and deletes the oldest files once it
    /// exceeds the cap; evicted images are re-extracted on next request
    /// (V6: never fatal). Default 0. Set it on large libraries so the image
    /// cache can't slowly fill the shared cache volume.
    #[serde(default)]
    pub image_cache_max_bytes: u64,
    /// Directory used to cache transcoded HLS segments (T42). When
    /// unset, segments stream live without persisting — every request
    /// spawns ffmpeg.
    #[serde(default)]
    pub transcode_cache_dir: Option<PathBuf>,
    /// Soft cap on the HLS segment cache, in bytes. Enforced both in-line
    /// (LRU since boot) and by a periodic janitor that covers segments from
    /// earlier boots and the audio sessions (`_contaudio/`, `_audiohls/`).
    /// `0` disables the cap. Default 1 GiB.
    #[serde(default = "default_transcode_cache_bytes")]
    pub transcode_cache_max_bytes: u64,
    /// Directory used to cache Trickplay sprite sheets. When unset,
    /// trickplay generation is disabled and BaseItemDto.Trickplay emits
    /// an empty map.
    #[serde(default)]
    pub trickplay_cache_dir: Option<PathBuf>,
    /// Soft cap on the Trickplay cache, in bytes. LRU eviction kicks in
    /// once exceeded. Default 256 MiB.
    #[serde(default = "default_trickplay_cache_bytes")]
    pub trickplay_cache_max_bytes: u64,
    /// Milliseconds between thumbnails. Default 10000 (one thumb per
    /// 10s). Lower = denser sprite + more disk + more ffmpeg work.
    #[serde(default = "default_trickplay_interval_ms")]
    pub trickplay_interval_ms: u32,
    /// Sprite widths to generate. Empty = trickplay disabled even when
    /// `trickplay_cache_dir` is set. Default `[320]`.
    #[serde(default = "default_trickplay_widths")]
    pub trickplay_widths: Vec<u32>,
    /// P14 — hardware encoder selection. `"auto"` probes
    /// `ffmpeg -hwaccels` at boot and prefers VideoToolbox →
    /// NVENC → QSV → VAAPI in that order. `"off"` keeps the
    /// software libx264 / libx265 path. Default `"auto"`.
    #[serde(default)]
    pub hwaccel: pharos_transcode::HwAccel,
    /// Concurrent encode sessions to allow per hardware device (per GPU
    /// / render node). The load-balancing transcode scheduler caps each
    /// GPU at this many simultaneous segment encodes; the CPU device gets
    /// one permit per logical core. Default 2 (a safe value for consumer
    /// GPUs; raise for server-class cards). Set to 0 to disable the
    /// scheduler and use the legacy single-ffmpeg path.
    #[serde(default = "default_transcode_hw_session_cap")]
    pub transcode_hw_session_cap: usize,
    /// Auto-probe each hardware device's real concurrent-session cap at
    /// boot (ramp trial encodes until one fails). When false, every GPU
    /// uses `transcode_hw_session_cap`. Probing adds a few seconds to
    /// startup but learns true caps (e.g. consumer NVENC's session limit)
    /// instead of guessing. Default true.
    #[serde(default = "default_true")]
    pub transcode_probe_caps: bool,
    /// May speculative transcode work WAIT for a device permit (006 phase 2b)?
    ///
    /// True — the default — lets a refused prefetch enter the scheduler's queue
    /// and be reconsidered, by how close it is to the viewer, on every freed
    /// permit (V58): served late beats never, which is what stops the loser of
    /// a two-viewer race taking a cold miss on every segment. False restores
    /// the rule that preceded it: refused speculation is shed at the door.
    ///
    /// It is here because that reversal was made against an invariant written
    /// after a production outage (B108). If deep queues of speculation turn out
    /// to hurt a real deployment, this is the way back — a config flip, not a
    /// rollback. It touches speculation ONLY: client requests still queue, the
    /// learned admission controller still runs, and the segment cache's
    /// shared-result single-flight is unaffected.
    #[serde(default = "default_true")]
    pub transcode_queue_background: bool,
    /// Keep a VAAPI segment's frames on the GPU from decoder to encoder
    /// (`-hwaccel_output_format vaapi`, no download/`hwupload`). Default false.
    ///
    /// Applies only to VAAPI placements of H.264/HEVC targets with no burn-in,
    /// a plain 8-bit SDR source and no rotation or interlacing; everything else
    /// keeps today's CPU-filter pipeline. A resident run that fails is retried
    /// once on that pipeline. See `pharos_transcode::ResidentVerdict`.
    #[serde(default)]
    pub transcode_vaapi_gpu_resident: bool,
    /// Per-segment encode timing: `"basic"` (default) records process spawn,
    /// time to first frame, total wall, frames, effective fps and speed as
    /// `pharos_transcode_stage_seconds{device_kind,codec,stage}`; `"detailed"`
    /// adds ffmpeg's `-benchmark_all` decode/encode/flush split (extra stderr
    /// per segment, diagnostic use); `"off"` records nothing.
    #[serde(default)]
    pub transcode_stage_timing: pharos_transcode::stage_timing::StageTimingMode,
    /// In-process subtitle cache cap in bytes. P5 — keeps WebVTT
    /// extraction results so subsequent fetches skip the ffmpeg
    /// spawn. Default 64 MiB.
    #[serde(default = "default_subtitle_cache_bytes")]
    pub subtitle_cache_max_bytes: u64,
    /// Maximum subtitle cache entry count. Default 1024 — generous
    /// for the largest realistic library; pairs with byte cap.
    #[serde(default = "default_subtitle_cache_entries")]
    pub subtitle_cache_max_entries: usize,
    /// Directory to PERSIST extracted subtitles under (the cache PVC). A
    /// subtitle extraction demuxes the whole source (~tens of seconds over
    /// NFS), so persisting it makes that a once-ever cost instead of
    /// re-incurring on every pod restart. When unset, pharos derives a
    /// `subtitles` sibling of `transcode_cache_dir` / `image_cache_dir` if
    /// either is set; otherwise the cache stays memory-only.
    #[serde(default)]
    pub subtitle_cache_dir: Option<PathBuf>,
    /// 005-kindle-conversion — directory to persist converted Kindle books
    /// (`.mobi`/`.azw`/`.azw3` → EPUB) under. When unset, pharos derives a
    /// `books` sibling of `transcode_cache_dir` / `image_cache_dir` if either
    /// is set; with none of the three set, conversion delivery is OFF and a
    /// Kindle book downloads as its original file.
    ///
    /// Converted books are small (the deployed library's 17 total ~80 MiB) and
    /// regenerate on demand, so this needs no byte cap of its own — unlike
    /// trickplay, an evicted entry costs one 60 ms rebuild rather than a
    /// whole-file decode.
    #[serde(default)]
    pub book_cache_dir: Option<PathBuf>,
    /// Live-TV M3U playlist path (T47). When set, /LiveTv/Channels
    /// + /LiveTv/Programs serve channels + EPG from this backend.
    #[serde(default)]
    pub live_tv_m3u: Option<PathBuf>,
    /// Optional XMLTV file for the EPG side of the live-TV backend.
    #[serde(default)]
    pub live_tv_xmltv: Option<PathBuf>,
    /// Serve the DLNA / UPnP ContentDirectory routes under `/Dlna/`. UPnP
    /// control points send no credentials, so a Browse lists the whole
    /// library to anyone who can reach the server; leave this off on any
    /// instance reachable from outside a trusted LAN. Default false (V190).
    #[serde(default)]
    pub dlna_enabled: bool,
    /// T48 phase 2 — enable SSDP UDP-multicast responder on
    /// 239.255.255.250:1900 so DLNA / UPnP control points discover
    /// pharos without manual configuration. Default false; flip on
    /// per-deployment when you actually want LAN discovery.
    #[serde(default)]
    pub ssdp_enabled: bool,
    /// Externally-reachable origin pharos publishes in SSDP NOTIFY +
    /// M-SEARCH replies (`LOCATION:` field points at
    /// `{advertise_url}/Dlna/{server_id}/description.xml`). Falls
    /// back to a synthesised `http://{first_lan_ip}:{port}` when
    /// unset.
    #[serde(default)]
    pub ssdp_advertise_url: Option<String>,
    /// P36 — percentage-of-runtime threshold for marking an item
    /// `played=true` when `POST /Sessions/Playing/Stopped` fires.
    /// Real-world tuning: 80 lets the credits-skipper crowd flip
    /// before the recap; 95 keeps documentary watchers from auto-
    /// completing during the credits roll. Clamped to `[50, 100]`
    /// on read so a typo doesn't make every touch mark played.
    #[serde(default = "default_played_threshold_pct")]
    pub played_threshold_pct: u32,
    /// Spec 038 FR-107, ADR-0114 — a video stopped before the larger of this
    /// share of its runtime and `min_resume_secs` keeps no resume point.
    /// Clamped to at most 10.
    #[serde(default = "default_min_resume_pct")]
    pub min_resume_pct: u32,
    /// The seconds half of the minimum resume point, for video and songs
    /// alike. Books have none. Clamped to at most 600.
    #[serde(default = "default_min_resume_secs")]
    pub min_resume_secs: u32,
    /// Seconds between database writes of one play session's resume position.
    /// Clients report every ~10 s; writing each report made the progress
    /// route the busiest in the server. A report is still written at once on
    /// the first tick, a pause flip, a seek and Stopped. A crash loses at
    /// most this much progress. 0 writes every report.
    #[serde(default = "default_playback_progress_persist_secs")]
    pub playback_progress_persist_secs: u64,
    /// P43 — inter-probe sleep in milliseconds for the scanner +
    /// `/Library/Refresh` background pass. 0 (default) keeps the
    /// CLI scan behaviour unchanged. Production deployments with
    /// active streaming during re-scan can set this to 50–500 ms
    /// so ffprobe spawns don't saturate disk + CPU during the
    /// catalog walk.
    #[serde(default)]
    pub scan_rate_limit_ms: u64,
    /// #11 — cap on concurrent per-file probes during a scan. `0` (default)
    /// auto-sizes conservatively (leaves shared-storage I/O headroom so a scan
    /// doesn't starve foreground reads — subtitle extraction, HLS segments,
    /// trickplay generation). Raise it (e.g. 8) on local-SSD deployments that
    /// want faster catalog walks; lower it further on a slow NFS/SMB link.
    #[serde(default)]
    pub scan_probe_concurrency: usize,
    /// LIB-A9 — enable native filesystem watching (inotify / kqueue /
    /// ReadDirectoryChangesW) for media roots that support it, so the
    /// library index stays live between full scans without polling.
    /// Default `true`, but the watch tier only engages when the binary was
    /// built with the `watch` feature *and* the root's filesystem can
    /// deliver events (local fs — not NFS / SMB / FUSE, which always fall
    /// back to the periodic rescan below). With the `watch` feature off this
    /// flag is a no-op; periodic rescan still applies.
    #[serde(default = "default_true")]
    pub library_watch_enabled: bool,
    /// LIB-A9 — interval, in seconds, for the periodic incremental rescan
    /// that backstops every media root (and is the primary detector for
    /// network / fuse roots, or when the `watch` feature is off). The rescan
    /// reuses the cheap incremental `scan_into` path (unchanged files cost
    /// only a stat). Default `300` (5 min). Set to `0` to disable periodic
    /// rescans entirely — roots then rely solely on a native watch (if
    /// eligible + built) or on manual `/Library/Refresh` (the floor tier).
    #[serde(default = "default_library_poll_interval_secs")]
    pub library_poll_interval_secs: u64,
    /// Phase B3 (graceful drain) — seconds to keep serving in-flight
    /// requests after SIGTERM flips `/readyz` unready, before the HTTP
    /// server begins its graceful stop. This window lets the load balancer
    /// observe the unready probe and stop routing new requests, so a rolling
    /// deploy doesn't cut a viewer mid-segment. Should be ≥ the k8s readiness
    /// probe period; the pod's `terminationGracePeriodSeconds` must exceed
    /// this plus the in-flight drain. Default `10`.
    #[serde(default = "default_drain_grace_secs")]
    pub drain_grace_secs: u64,
    /// actix-web worker threads (ADR-0083). Each costs ~5.6 MiB of heap for
    /// its own copy of the route table. Unset or `0`: one per CPU, capped at
    /// 16, where the 2026-11-09 benchmark stopped gaining throughput.
    #[serde(default)]
    pub http_workers: Option<usize>,
    /// Default video-bitrate ceiling (bps) applied to a TRANSCODE when the
    /// client connects from a REMOTE (non-private, non-loopback) address.
    ///
    /// jellyfin-web's "Auto" quality advertises an enormous MaxStreamingBitrate
    /// (effectively "unlimited"), so an uncapped transcode targets the source
    /// bitrate up to the 12 Mbps encoder ceiling — fine on a LAN, but far more
    /// than a home broadband uplink can sustain, so a remote viewer rebuffers
    /// constantly (Lace incident, 2026-07-16: a 10 Mbps h264 source + a 34 Mbps
    /// movie were transcoded at ~10–12 Mbps over WAN). Capping a remote session
    /// to a WAN-friendly rate keeps playback smooth at a small quality cost.
    ///
    /// The cap is a CEILING, taken as the min with any explicit (lower) client
    /// pick, so a viewer who manually selects 2 Mbps still gets 2 Mbps. LAN
    /// clients are never capped by this. `0` disables it entirely (every client
    /// falls back to the source/ceiling behaviour). Default 6 Mbps.
    #[serde(default = "default_remote_default_bitrate_bps")]
    pub remote_default_bitrate_bps: u64,
    /// Enforce `VideoRangeType` conditions (Jellyfin profiles, and a native
    /// player with `hdr=false`) so an HDR source is transcoded instead of
    /// direct-played. Default `false`: a transcode tonemaps HDR to SDR in
    /// software (ADR-0070), which is costly and coarser than a browser
    /// tonemapping the direct play itself. While off, the verdict is still computed and a
    /// would-block is counted in `pharos_video_range_unenforced_total`.
    ///
    /// Native clients built before the `hdr` capability existed send
    /// `hdr=false`, so enabling this also transcodes HDR for them even if
    /// their display can show it.
    #[serde(default)]
    pub enforce_video_range: bool,
    /// `[server.native_api]` — the pharos-native Cap'n Proto API (spec 017).
    #[serde(default)]
    pub native_api: NativeApiConfig,
    /// Online-guessing throttle for password logins. See [`LoginThrottleConfig`].
    #[serde(default)]
    pub login_throttle: LoginThrottleConfig,
    /// `[server.app_links]` — apps allowed to open this server's links
    /// (spec 051 FR-603, ADR 0172). Empty: no `/.well-known/assetlinks.json`.
    #[serde(default)]
    pub app_links: crate::app_links::AppLinksConfig,
    /// Reverse proxies whose `X-Forwarded-For` header is believed, as IPs or
    /// CIDRs (`"10.0.0.0/8"`, `"fd00::/8"`, `"192.168.1.5"`). The header is
    /// client-controlled, so it is ignored unless the direct TCP peer is listed
    /// here; with an empty list (the default) every client is identified by its
    /// peer address. Behind an ingress, list the ingress so each client is
    /// throttled on its own address rather than all sharing the proxy's.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
}

/// `[server.login_throttle]` — slows online password guessing against
/// `POST /Users/AuthenticateByName`. Accounts are never locked: past the
/// threshold an attempt is refused with `429` + `Retry-After` for a delay that
/// doubles with every further failure (1 s, 2 s, 4 s, ...) up to
/// `max_backoff_secs`. A success clears that username's counter; an address's
/// count only decays with the window, so a valid account cannot reset it.
///
/// The defaults are deliberately generous: a household mistyping a TV
/// password ten times in a row is rare and is held for seconds, never minutes
/// (the delay only reaches the cap after ~9 failures past the threshold),
/// while an attacker is held to roughly `max_failures_per_user` guesses up
/// front plus about 3 per minute at the cap, per username — useless against a
/// non-trivial password. The per-IP limit is three times the per-user one so a
/// family sharing one NAT address and several accounts do not trip it, while
/// one address spraying many usernames still does.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LoginThrottleConfig {
    /// Failures for one (case-insensitive) username within the window before
    /// further attempts for it are delayed.
    pub max_failures_per_user: u32,
    /// Failures from one client address within the window before further
    /// attempts from it are delayed.
    pub max_failures_per_ip: u32,
    /// A key's failure count is forgotten once this long passes with no new
    /// failure for it.
    pub window_secs: u64,
    /// Longest a throttled key can be told to wait.
    pub max_backoff_secs: u64,
}

impl LoginThrottleConfig {
    /// Names the first field whose zero would switch the throttle off or make
    /// it meaningless: a zero window or backoff never holds anyone, and a zero
    /// threshold would be silently read as one.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_failures_per_user == 0 {
            return Err("max_failures_per_user");
        }
        if self.max_failures_per_ip == 0 {
            return Err("max_failures_per_ip");
        }
        if self.window_secs == 0 {
            return Err("window_secs");
        }
        if self.max_backoff_secs == 0 {
            return Err("max_backoff_secs");
        }
        Ok(())
    }
}

impl Default for LoginThrottleConfig {
    fn default() -> Self {
        Self {
            max_failures_per_user: 10,
            max_failures_per_ip: 30,
            window_secs: 15 * 60,
            max_backoff_secs: 5 * 60,
        }
    }
}

/// `[server.native_api]` — the pharos-native API (`/pharos/rpc`). Off by
/// default: every push to main deploys (ADR-0010), so this surface stays dark
/// until it is complete and reviewed; while off its routes are not registered
/// and answer 404.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct NativeApiConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Browser origins allowed to open `/pharos/rpc`, e.g.
    /// `https://pharos.example.org`, INCLUDING the origin pharos-ui is served
    /// from: the request's own Host is not trusted (DNS rebinding). Exact match
    /// on scheme, host and port; no wildcards. Empty (the default) admits no
    /// browser. A request without an `Origin` header (a native app) is not
    /// subject to this list.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    /// Signed-in `/pharos/rpc` connections one user may hold at once; a
    /// further `resume` is refused with `Error.kind.limit`. A household runs a
    /// few devices per person. Zero is rejected: it would lock every user out.
    #[serde(default = "default_native_max_connections_per_user")]
    pub max_connections_per_user: NonZeroU32,
    /// How often an open connection re-checks the tokens it resumed with. A
    /// revoked token, or a disabled or deleted user, closes the connection
    /// within this many seconds (cause `revoked`).
    #[serde(default = "default_native_revalidate_secs")]
    pub revalidate_secs: NonZeroU32,
    /// How long an unauthenticated connection may stay open without a session.
    #[serde(default = "default_native_auth_deadline_secs")]
    pub auth_deadline_secs: NonZeroU32,
    /// How long a connection may stay open without a session however many
    /// pending QuickConnect polls extend `auth_deadline_secs`.
    #[serde(default = "default_native_max_unauthenticated_secs")]
    pub max_unauthenticated_secs: NonZeroU32,
    /// How long a token from `Session.mediaToken` stays valid (ADR-0058), at
    /// most [`MAX_MEDIA_TOKEN_TTL_SECS`]. It reaches only item images and
    /// what lies under `/videos/{id}/` and `/audio/{id}/`, and a native
    /// client asks for a fresh one before it expires.
    #[serde(default = "default_native_media_token_ttl_secs")]
    pub media_token_ttl_secs: NonZeroU32,
}

impl Default for NativeApiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_origins: Vec::new(),
            max_connections_per_user: default_native_max_connections_per_user(),
            revalidate_secs: default_native_revalidate_secs(),
            auth_deadline_secs: default_native_auth_deadline_secs(),
            max_unauthenticated_secs: default_native_max_unauthenticated_secs(),
            media_token_ttl_secs: default_native_media_token_ttl_secs(),
        }
    }
}

/// Longest `media_token_ttl_secs` accepted: a day. A media token outlives a
/// sign-out until it expires (ADR-0058), so its lifetime stays bounded.
pub const MAX_MEDIA_TOKEN_TTL_SECS: u32 = 86_400;

impl NativeApiConfig {
    /// Names the first field outside its accepted range.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.media_token_ttl_secs.get() > MAX_MEDIA_TOKEN_TTL_SECS {
            return Err("media_token_ttl_secs");
        }
        Ok(())
    }
}

fn default_native_media_token_ttl_secs() -> NonZeroU32 {
    // Checked at compile time. Six hours: a long film plus a pause.
    const DEFAULT: NonZeroU32 = match NonZeroU32::new(21_600) {
        Some(n) => n,
        None => panic!("the default media token lifetime must not be zero"),
    };
    DEFAULT
}

fn default_native_max_unauthenticated_secs() -> NonZeroU32 {
    // Checked at compile time.
    const DEFAULT: NonZeroU32 = match NonZeroU32::new(
        crate::api::pharos::rpc::limits::MAX_UNAUTHENTICATED_FOR.as_secs() as u32,
    ) {
        Some(n) => n,
        None => panic!("the default unauthenticated lifetime must not be zero"),
    };
    DEFAULT
}

fn default_native_auth_deadline_secs() -> NonZeroU32 {
    // Checked at compile time.
    const DEFAULT: NonZeroU32 =
        match NonZeroU32::new(crate::api::pharos::rpc::limits::AUTH_DEADLINE.as_secs() as u32) {
            Some(n) => n,
            None => panic!("the default auth deadline must not be zero"),
        };
    DEFAULT
}

fn default_native_revalidate_secs() -> NonZeroU32 {
    // Checked at compile time.
    const DEFAULT: NonZeroU32 = match NonZeroU32::new(60) {
        Some(n) => n,
        None => panic!("the default revalidation interval must not be zero"),
    };
    DEFAULT
}

fn default_native_max_connections_per_user() -> NonZeroU32 {
    // Checked at compile time.
    const DEFAULT: NonZeroU32 = match NonZeroU32::new(16) {
        Some(n) => n,
        None => panic!("the default cap must not be zero"),
    };
    DEFAULT
}

fn default_played_threshold_pct() -> u32 {
    90
}

fn default_min_resume_pct() -> u32 {
    crate::services::play_state::MinResume::default().pct
}

fn default_min_resume_secs() -> u32 {
    crate::services::play_state::MinResume::default().secs
}

fn default_playback_progress_persist_secs() -> u64 {
    crate::progress_writes::DEFAULT_INTERVAL_SECS
}

fn default_remote_default_bitrate_bps() -> u64 {
    // 6 Mbps — a WAN-friendly 1080p H.264 ceiling that most home uplinks +
    // remote downlinks sustain without rebuffering, while still visibly better
    // than the 3 Mbps 720p rung.
    6_000_000
}

fn default_drain_grace_secs() -> u64 {
    10
}

fn default_library_poll_interval_secs() -> u64 {
    300
}

fn default_image_seek_seconds() -> u32 {
    30
}

fn default_transcode_cache_bytes() -> u64 {
    1024 * 1024 * 1024
}

fn default_transcode_hw_session_cap() -> usize {
    2
}

fn default_true() -> bool {
    true
}

fn default_trickplay_cache_bytes() -> u64 {
    256 * 1024 * 1024
}

fn default_trickplay_interval_ms() -> u32 {
    10_000
}

fn default_trickplay_widths() -> Vec<u32> {
    // P21 — three rungs cover mobile (320) + desktop hover (640)
    // + TV-overlay (1280). Default cap is 256 MiB which handles
    // all three for typical libraries.
    vec![320, 640, 1280]
}

fn default_subtitle_cache_bytes() -> u64 {
    64 * 1024 * 1024
}

fn default_subtitle_cache_entries() -> usize {
    1024
}

/// Replace the password in a database URL with `***`.
///
/// SEC — the startup line logged `cfg.database.url` verbatim, so the postgres
/// password went to stdout and into Loki on every boot, where it outlives the
/// pod and is readable by anyone with log access. A credential in a log is a
/// credential disclosed: nothing downstream re-redacts it.
///
/// Conservative by construction: anything between `://` and the LAST `@` of the
/// authority is the userinfo, and everything after the first `:` in it is the
/// password. A URL with no userinfo, or no password, is returned unchanged. On
/// any shape it does not recognise it returns the whole string masked rather
/// than risk emitting a secret it failed to parse.
pub fn redact_dsn(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    // The authority ends at the first '/', '?' or '#'.
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(auth_end);
    let Some((userinfo, host)) = authority.rsplit_once('@') else {
        return url.to_string(); // no credentials present
    };
    match userinfo.split_once(':') {
        Some((user, _pass)) => format!("{scheme}://{user}:***@{host}{tail}"),
        None => url.to_string(), // user, but no password
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct DatabaseConfig {
    #[serde(default = "default_db_url")]
    pub url: String,
    /// Connections the pool holds open; requests beyond it queue.
    #[serde(default = "default_db_max_connections")]
    pub max_connections: NonZeroU32,
    /// Seconds a query waits for a free connection before failing.
    #[serde(default = "default_db_acquire_timeout_secs")]
    pub acquire_timeout_secs: NonZeroU32,
}

impl DatabaseConfig {
    /// The pool size the stores are opened with.
    pub fn pool(&self) -> pharos_store_sqlx::PoolConfig {
        pharos_store_sqlx::PoolConfig {
            max_connections: self.max_connections.get(),
            acquire_timeout: std::time::Duration::from_secs(u64::from(
                self.acquire_timeout_secs.get(),
            )),
        }
    }
}

/// Hand-written so `{:?}` on a `Config` — anywhere, now or later — cannot print
/// the password. Deriving `Debug` here is what made the leak a one-liner away.
impl std::fmt::Debug for DatabaseConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseConfig")
            .field("url", &redact_dsn(&self.url))
            .field("max_connections", &self.max_connections)
            .field("acquire_timeout_secs", &self.acquire_timeout_secs)
            .finish()
    }
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: default_db_url(),
            max_connections: default_db_max_connections(),
            acquire_timeout_secs: default_db_acquire_timeout_secs(),
        }
    }
}

fn default_db_url() -> String {
    "sqlite::memory:".into()
}

fn default_db_max_connections() -> NonZeroU32 {
    // Checked at compile time.
    const DEFAULT: NonZeroU32 =
        match NonZeroU32::new(pharos_store_sqlx::PoolConfig::DEFAULT_MAX_CONNECTIONS) {
            Some(n) => n,
            None => panic!("the default pool size must not be zero"),
        };
    DEFAULT
}

fn default_db_acquire_timeout_secs() -> NonZeroU32 {
    // Checked at compile time.
    const DEFAULT: NonZeroU32 = match NonZeroU32::new(
        pharos_store_sqlx::PoolConfig::DEFAULT_ACQUIRE_TIMEOUT.as_secs() as u32,
    ) {
        Some(n) => n,
        None => panic!("the default acquire timeout must not be zero"),
    };
    DEFAULT
}

fn default_server_name() -> String {
    "pharos".into()
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ObsConfig {
    #[serde(default)]
    pub otlp_endpoint: Option<String>,
    /// Fraction of new traces exported over OTLP, 0.0..=1.0. A request that
    /// arrives with a sampled `traceparent` is always kept (parent-based), so
    /// only traces that start here are thinned. 1.0 keeps everything.
    #[serde(default = "default_sampling_ratio")]
    pub sampling_ratio: f64,
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// Directory pharos writes / surfaces log files from. When set,
    /// `/System/Logs` lists every regular file in it with size + mtime
    /// and `/System/Logs/Log?name=…` serves the file body. Pharos does
    /// not write to it itself today — operators point this at the dir
    /// their log shipper (journald-to-file, supervisor, etc.) populates.
    #[serde(default)]
    pub log_dir: Option<PathBuf>,
    /// Where "Report a problem" documents are kept (016 FR-008). Unset, they
    /// go under `<log_dir>/clientlog/reports`; with neither set, reports are
    /// refused as unavailable rather than kept nowhere.
    #[serde(default)]
    pub report_dir: Option<PathBuf>,
    /// Days a problem report is kept before the sweep deletes it.
    #[serde(default = "default_report_retention_days")]
    pub report_retention_days: u32,
}

impl ObsConfig {
    /// The report directory in force: `report_dir`, else the clientlog area
    /// under `log_dir`, else none.
    pub fn resolved_report_dir(&self) -> Option<PathBuf> {
        self.report_dir.clone().or_else(|| {
            self.log_dir
                .as_ref()
                .map(|d| d.join("clientlog").join("reports"))
        })
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MediaConfig {
    /// Back-compat plain root list. Each entry becomes a `mixed` library
    /// named after the directory basename. Still the simplest config;
    /// existing files keep working unchanged.
    #[serde(default)]
    pub roots: Vec<PathBuf>,
    /// LIB-C1 — richer per-library declaration. When present, each entry
    /// becomes a typed library with an explicit `kind` + optional display
    /// `name`. `[[media.libraries]]` and `roots` coexist: the union of
    /// both is reconciled into the `libraries` table at boot (a path
    /// appearing in both is treated as one library, the typed entry
    /// winning its kind/name).
    #[serde(default)]
    pub libraries: Vec<LibraryConfig>,
}

/// LIB-C1 — one typed library in `[[media.libraries]]`.
///
/// ```toml
/// [[media.libraries]]
/// path = "/srv/Movies"
/// name = "Movies"
/// kind = "movies"   # movies | tvshows | music | mixed (default)
/// ```
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct LibraryConfig {
    pub path: PathBuf,
    /// Display name. Defaults to the directory basename when omitted.
    #[serde(default)]
    pub name: Option<String>,
    /// `movies` | `tvshows` | `music` | `mixed`. Unknown / omitted →
    /// `mixed` (parsed leniently by `LibraryKind::parse`).
    #[serde(default)]
    pub kind: Option<String>,
}

impl MediaConfig {
    /// The full set of filesystem roots pharos scans — the union of the
    /// plain `roots` list and any `[[media.libraries]]` paths, de-duped
    /// preserving order (plain roots first, then typed-only paths). Used
    /// by the scanner + watcher so a path declared only under
    /// `[[media.libraries]]` is still walked.
    pub fn scan_roots(&self) -> Vec<PathBuf> {
        let mut out = self.roots.clone();
        for lib in &self.libraries {
            if !out.iter().any(|r| r == &lib.path) {
                out.push(lib.path.clone());
            }
        }
        out
    }

    /// The configured libraries' roots, under which a video is a course
    /// lesson when the innermost library holding it is a Books library
    /// (ADR-0126).
    pub fn course_roots(&self) -> pharos_scanner::course::CourseRoots {
        pharos_scanner::course::CourseRoots::new(
            self.library_specs()
                .into_iter()
                .map(|(_, path, kind)| (path, kind == pharos_core::LibraryKind::Books)),
        )
    }

    /// LIB-C1 — reconcile config into `(name, root_path, kind)` tuples for
    /// the `libraries` table. A path appearing in both `roots` and
    /// `[[media.libraries]]` yields a single typed entry (the typed kind
    /// wins); a plain-only root yields a `mixed` library named after its
    /// basename.
    pub fn library_specs(&self) -> Vec<(String, PathBuf, pharos_core::LibraryKind)> {
        let mut out: Vec<(String, PathBuf, pharos_core::LibraryKind)> = Vec::new();
        let basename = |p: &Path| -> String {
            p.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Media")
                .to_string()
        };
        // Plain roots first (mixed unless overridden by a typed entry below).
        for root in &self.roots {
            out.push((
                basename(root),
                root.clone(),
                pharos_core::LibraryKind::Mixed,
            ));
        }
        for lib in &self.libraries {
            let kind = lib
                .kind
                .as_deref()
                .map(pharos_core::LibraryKind::parse)
                .unwrap_or_default();
            let name = lib.name.clone().unwrap_or_else(|| basename(&lib.path));
            if let Some(existing) = out.iter_mut().find(|(_, p, _)| p == &lib.path) {
                // Typed entry wins for a path also listed under `roots`.
                existing.0 = name;
                existing.2 = kind;
            } else {
                out.push((name, lib.path.clone(), kind));
            }
        }
        out
    }
}

fn default_report_retention_days() -> u32 {
    crate::client_reports::DEFAULT_RETENTION_DAYS
}

fn default_sampling_ratio() -> f64 {
    1.0
}

fn default_log_level() -> String {
    "info".into()
}

const DEFAULT_CAST_PORT: u16 = 8009;

fn default_cast_reconnect_grace_secs() -> u64 {
    20
}

fn default_cast_drift_threshold_ms() -> u64 {
    1500
}

fn default_cast_correction_cooldown_ms() -> u64 {
    5000
}

fn default_cast_tv_token_lifetime_secs() -> u64 {
    crate::cast::DEFAULT_TV_TOKEN_LIFETIME.as_secs()
}

/// `[cast]` — Chromecast-style TV seats (009). Inert unless `[[cast.tvs]]` is
/// configured. Validation runs at parse time; address resolution stays lazy.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(try_from = "RawCastConfig")]
pub struct CastConfig {
    /// Base URL the TV uses to reach pharos (`http://` on a LAN is fine).
    /// Stored without a trailing slash. Required when any TV is configured.
    pub server_url: Option<String>,
    /// Lost → Ended bound for a seat whose TV stops answering.
    pub reconnect_grace_secs: u64,
    /// Dead-band before a drifting TV is corrected.
    pub drift_threshold_ms: u64,
    /// Hysteresis between corrections.
    pub correction_cooldown_ms: u64,
    /// How long a TV's access token lives; a running cast replaces it at half
    /// that, so a cast is never cut off by expiry.
    pub tv_token_lifetime_secs: u64,
    pub tvs: Vec<ConfiguredTv>,
}

impl Default for CastConfig {
    fn default() -> Self {
        Self {
            server_url: None,
            reconnect_grace_secs: default_cast_reconnect_grace_secs(),
            drift_threshold_ms: default_cast_drift_threshold_ms(),
            correction_cooldown_ms: default_cast_correction_cooldown_ms(),
            tv_token_lifetime_secs: default_cast_tv_token_lifetime_secs(),
            tvs: Vec::new(),
        }
    }
}

impl CastConfig {
    /// Case-insensitive lookup by the TV's configured name.
    pub fn tv(&self, name: &str) -> Option<&ConfiguredTv> {
        let wanted = name.to_lowercase();
        self.tvs.iter().find(|t| t.name.to_lowercase() == wanted)
    }
}

/// One `[[cast.tvs]]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredTv {
    /// Unique (case-insensitively), 1-64 characters.
    pub name: String,
    pub address: CastAddress,
    /// User ids allowed to start a seat on this TV. Empty = all users.
    pub allowed_users: Vec<String>,
}

impl ConfiguredTv {
    /// Whether `user_id` (dashed or simple, any case) may see this TV in the
    /// device picker and cast to it: an admin always, anyone else when
    /// `allowed_users` is empty or names them. The picker and the start check
    /// both ask this, so a listed TV is never refused as not permitted.
    pub fn permits(&self, user_id: &str, is_admin: bool) -> bool {
        fn normalise(id: &str) -> String {
            id.chars()
                .filter(|c| *c != '-')
                .flat_map(char::to_lowercase)
                .collect()
        }
        let wanted = normalise(user_id);
        is_admin
            || self.allowed_users.is_empty()
            || self.allowed_users.iter().any(|u| normalise(u) == wanted)
    }
}

/// A TV's control endpoint as written in config. Not resolved to IPs at load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastAddress {
    /// Hostname, IPv4 literal, or IPv6 literal without brackets.
    pub host: String,
    pub port: u16,
}

impl CastAddress {
    /// Parse `host`, `host:port`, `[v6]` or `[v6]:port`; the port defaults to 8009.
    fn parse(raw: &str) -> Result<Self, &'static str> {
        if let Some(rest) = raw.strip_prefix('[') {
            let (inner, after) = rest
                .split_once(']')
                .ok_or("missing ']' closing the IPv6 address")?;
            if inner.parse::<Ipv6Addr>().is_err() {
                return Err("the bracketed host is not an IPv6 address");
            }
            let port = match after {
                "" => None,
                p => Some(
                    p.strip_prefix(':')
                        .ok_or("unexpected text after ']' (expected ':port' or nothing)")?,
                ),
            };
            return Ok(Self {
                host: inner.to_string(),
                port: parse_cast_port(port)?,
            });
        }
        if raw.matches(':').count() > 1 {
            return Err("an IPv6 address must be in brackets, e.g. [fe80::1]:8009");
        }
        let (host, port) = match raw.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (raw, None),
        };
        Ok(Self {
            host: validate_cast_host(host)?.to_string(),
            port: parse_cast_port(port)?,
        })
    }
}

impl std::fmt::Display for CastAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

fn parse_cast_port(port: Option<&str>) -> Result<u16, &'static str> {
    match port {
        None => Ok(DEFAULT_CAST_PORT),
        Some(p) => p
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0)
            .ok_or("the port must be a number from 1 to 65535"),
    }
}

fn validate_cast_host(host: &str) -> Result<&str, &'static str> {
    if host.is_empty() {
        return Err("the host is empty");
    }
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return match host.parse::<Ipv4Addr>() {
            Ok(_) => Ok(host),
            Err(_) => Err("not a valid IPv4 address"),
        };
    }
    let labels_ok = host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    if labels_ok {
        Ok(host)
    } else {
        Err("not a valid host name, IPv4 address or bracketed IPv6 address")
    }
}

/// Strip trailing slashes and require a plain `http://` or `https://` URL with a host.
fn normalise_cast_server_url(raw: &str) -> Result<String, CastConfigError> {
    let trimmed = raw.trim_end_matches('/');
    let authority = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .and_then(|rest| rest.split('/').next());
    match authority {
        Some(a) if !a.is_empty() && !a.chars().any(char::is_whitespace) => Ok(trimmed.to_string()),
        _ => Err(CastConfigError::ServerUrl {
            value: raw.to_string(),
        }),
    }
}

#[derive(Debug, Deserialize)]
struct RawCastConfig {
    #[serde(default)]
    server_url: Option<String>,
    #[serde(default = "default_cast_reconnect_grace_secs")]
    reconnect_grace_secs: u64,
    #[serde(default = "default_cast_drift_threshold_ms")]
    drift_threshold_ms: u64,
    #[serde(default = "default_cast_correction_cooldown_ms")]
    correction_cooldown_ms: u64,
    #[serde(default = "default_cast_tv_token_lifetime_secs")]
    tv_token_lifetime_secs: u64,
    #[serde(default)]
    tvs: Vec<RawConfiguredTv>,
}

#[derive(Debug, Deserialize)]
struct RawConfiguredTv {
    name: String,
    address: String,
    #[serde(default)]
    allowed_users: Vec<String>,
}

/// Every way a `[cast]` block can be rejected. Each message names the entry
/// or key and the offending value.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CastConfigError {
    #[error("cast.tvs[{index}] name {name:?} must be 1-64 characters")]
    TvNameLength { index: usize, name: String },
    #[error("cast.tvs[{index}] name {name:?} duplicates {first:?} (names are unique, case-insensitively)")]
    DuplicateTvName {
        index: usize,
        name: String,
        first: String,
    },
    #[error("cast.tvs[{index}] {name:?} has address {address:?}: {reason}")]
    TvAddress {
        index: usize,
        name: String,
        address: String,
        reason: &'static str,
    },
    #[error("cast.server_url is required because cast.tvs configures {names}; set it to a URL the TV can reach, e.g. \"http://pharos.lan:8096\"")]
    ServerUrlMissing { names: String },
    #[error("cast.server_url {value:?} must be an http:// or https:// URL with a host")]
    ServerUrl { value: String },
    #[error("cast.{key} {value} must be {rule}")]
    Scalar {
        key: &'static str,
        value: u64,
        rule: &'static str,
    },
}

impl TryFrom<RawCastConfig> for CastConfig {
    type Error = CastConfigError;

    fn try_from(raw: RawCastConfig) -> Result<Self, Self::Error> {
        if !(1..=600).contains(&raw.reconnect_grace_secs) {
            return Err(CastConfigError::Scalar {
                key: "reconnect_grace_secs",
                value: raw.reconnect_grace_secs,
                rule: "between 1 and 600",
            });
        }
        if raw.drift_threshold_ms == 0 {
            return Err(CastConfigError::Scalar {
                key: "drift_threshold_ms",
                value: raw.drift_threshold_ms,
                rule: "greater than 0",
            });
        }
        if raw.correction_cooldown_ms == 0 {
            return Err(CastConfigError::Scalar {
                key: "correction_cooldown_ms",
                value: raw.correction_cooldown_ms,
                rule: "greater than 0",
            });
        }
        if !(2..=30 * 24 * 60 * 60).contains(&raw.tv_token_lifetime_secs) {
            return Err(CastConfigError::Scalar {
                key: "tv_token_lifetime_secs",
                value: raw.tv_token_lifetime_secs,
                rule: "between 2 and 2592000 (30 days)",
            });
        }
        let server_url = raw
            .server_url
            .as_deref()
            .map(normalise_cast_server_url)
            .transpose()?;

        let mut tvs: Vec<ConfiguredTv> = Vec::with_capacity(raw.tvs.len());
        for (index, tv) in raw.tvs.into_iter().enumerate() {
            let len = tv.name.chars().count();
            if !(1..=64).contains(&len) {
                return Err(CastConfigError::TvNameLength {
                    index,
                    name: tv.name,
                });
            }
            let lowered = tv.name.to_lowercase();
            if let Some(first) = tvs.iter().find(|t| t.name.to_lowercase() == lowered) {
                return Err(CastConfigError::DuplicateTvName {
                    index,
                    name: tv.name,
                    first: first.name.clone(),
                });
            }
            let address =
                CastAddress::parse(&tv.address).map_err(|reason| CastConfigError::TvAddress {
                    index,
                    name: tv.name.clone(),
                    address: tv.address.clone(),
                    reason,
                })?;
            tvs.push(ConfiguredTv {
                name: tv.name,
                address,
                allowed_users: tv.allowed_users,
            });
        }

        if server_url.is_none() && !tvs.is_empty() {
            let names = tvs
                .iter()
                .map(|t| format!("{:?}", t.name))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(CastConfigError::ServerUrlMissing { names });
        }

        Ok(Self {
            server_url,
            reconnect_grace_secs: raw.reconnect_grace_secs,
            drift_threshold_ms: raw.drift_threshold_ms,
            correction_cooldown_ms: raw.correction_cooldown_ms,
            tv_token_lifetime_secs: raw.tv_token_lifetime_secs,
            tvs,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parse: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("obs.sampling_ratio must be within 0.0..=1.0, got {0}")]
    SamplingRatio(f64),
    #[error("server.trusted_proxies: {0}")]
    TrustedProxies(String),
    #[error("server.login_throttle.{0} must not be 0: it would disable the login throttle")]
    LoginThrottleZero(&'static str),
    #[error("server.native_api.{0} is out of range (media_token_ttl_secs: at most 86400)")]
    NativeApiRange(&'static str),
    #[error("server.app_links.{0}")]
    AppLinks(#[from] crate::app_links::AppLinksError),
}

impl Config {
    pub fn from_toml_str(s: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(s)?;
        let ratio = cfg.obs.sampling_ratio;
        if !(0.0..=1.0).contains(&ratio) {
            return Err(ConfigError::SamplingRatio(ratio));
        }
        cfg.server
            .login_throttle
            .validate()
            .map_err(ConfigError::LoginThrottleZero)?;
        cfg.server
            .native_api
            .validate()
            .map_err(ConfigError::NativeApiRange)?;
        cfg.server.app_links.validate()?;
        Ok(cfg)
    }

    pub fn from_path(path: &Path) -> Result<Self, ConfigError> {
        let body = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&body)
    }

    /// Override fields from environment vars. Prefix `PHAROS_`.
    /// Recognized: `PHAROS_BIND`, `PHAROS_LOG_LEVEL`, `PHAROS_OTLP_ENDPOINT`,
    /// `PHAROS_DATABASE_URL`, `PHAROS_TMDB_API_KEY`, `PHAROS_TVDB_API_KEY`.
    pub fn apply_env(mut self) -> Self {
        if let Ok(v) = std::env::var("PHAROS_BIND") {
            self.server.bind = v;
        }
        if let Ok(v) = std::env::var("PHAROS_LOG_LEVEL") {
            self.obs.log_level = v;
        }
        if let Ok(v) = std::env::var("PHAROS_OTLP_ENDPOINT") {
            self.obs.otlp_endpoint = Some(v);
        }
        // Lets the DB connection string (incl. a generated Postgres password)
        // be injected from a Secret at runtime instead of baked into config.toml
        // — so no credential lands in git. Overrides `[database].url`.
        if let Ok(v) = std::env::var("PHAROS_DATABASE_URL") {
            self.database.url = v;
        }
        // T81 — the TMDB key is a secret; inject it from a k8s Secret env var
        // rather than committing it to config.toml. A blank value counts as
        // unset so an empty Secret leaves the feature off. Overrides
        // `[tmdb].api_key`.
        if let Ok(v) = std::env::var("PHAROS_TMDB_API_KEY") {
            let v = v.trim();
            if !v.is_empty() {
                self.tmdb.api_key = Some(v.to_string());
            }
        }
        // Mirrors PHAROS_TMDB_API_KEY above — the TVDB key is a secret;
        // inject it from a k8s Secret env var rather than committing it to
        // config.toml. A blank value counts as unset. Overrides
        // `[tvdb].api_key`.
        if let Ok(v) = std::env::var("PHAROS_TVDB_API_KEY") {
            let v = v.trim();
            if !v.is_empty() {
                self.tvdb.api_key = Some(v.to_string());
            }
        }
        // Mirrors PHAROS_TMDB_API_KEY above. Each overrides the matching
        // `[opensubtitles]` field; a blank value counts as unset.
        for (var, slot) in [
            (
                "PHAROS_OPENSUBTITLES_API_KEY",
                &mut self.opensubtitles.api_key,
            ),
            (
                "PHAROS_OPENSUBTITLES_USERNAME",
                &mut self.opensubtitles.username,
            ),
            (
                "PHAROS_OPENSUBTITLES_PASSWORD",
                &mut self.opensubtitles.password,
            ),
        ] {
            if let Ok(v) = std::env::var(var) {
                let v = v.trim();
                if !v.is_empty() {
                    *slot = Some(v.to_string());
                }
            }
        }
        // Mirrors PHAROS_TMDB_API_KEY above. Overrides `[omdb].api_key`.
        if let Ok(v) = std::env::var("PHAROS_OMDB_API_KEY") {
            let v = v.trim();
            if !v.is_empty() {
                self.omdb.api_key = Some(v.to_string());
            }
        }
        // MusicBrainz needs no key, but it does need a contact address in the
        // User-Agent. Env-overridable for the same reason as the keys above:
        // the deployment, not the repo, knows who to name. Blank counts as
        // unset, which leaves album-art enrichment off.
        if let Ok(v) = std::env::var("PHAROS_MUSICBRAINZ_CONTACT") {
            let v = v.trim();
            if !v.is_empty() {
                self.musicbrainz.contact = Some(v.to_string());
            }
        }
        if let Ok(v) = std::env::var("PHAROS_BOOKS_ONLINE") {
            match env_bool(&v) {
                Some(b) => self.books.online_subjects = b,
                None if !v.trim().is_empty() => tracing::warn!(
                    value = %v,
                    "PHAROS_BOOKS_ONLINE is not a recognised boolean; leaving [books].online_subjects unchanged"
                ),
                None => {}
            }
        }
        if let Ok(v) = std::env::var("PHAROS_LYRICS_ONLINE") {
            match env_bool(&v) {
                Some(b) => self.lyrics.online = b,
                None if !v.trim().is_empty() => tracing::warn!(
                    value = %v,
                    "PHAROS_LYRICS_ONLINE is not a recognised boolean; leaving [lyrics].online unchanged"
                ),
                None => {}
            }
        }
        if let Ok(v) = std::env::var("PHAROS_SUBTITLE_CHECK_ENABLED") {
            match env_bool(&v) {
                Some(b) => self.subtitle_check.enabled = b,
                None if !v.trim().is_empty() => tracing::warn!(
                    value = %v,
                    "PHAROS_SUBTITLE_CHECK_ENABLED is not a recognised boolean; leaving [subtitle_check].enabled unchanged"
                ),
                None => {}
            }
        }
        if let Ok(v) = std::env::var("PHAROS_LYRICS_ALIGNER_URL") {
            let v = v.trim();
            if !v.is_empty() {
                self.lyrics.aligner_url = Some(v.to_string());
            }
        }
        if let Ok(v) = std::env::var("PHAROS_LYRICS_ALIGNER_SHADOW_URL") {
            let v = v.trim();
            if !v.is_empty() {
                self.lyrics.aligner_shadow_url = Some(v.to_string());
            }
        }
        if let Ok(v) = std::env::var("PHAROS_LYRICS_ALIGNER_MEDIA_ROOT") {
            let v = v.trim();
            if !v.is_empty() {
                self.lyrics.aligner_media_root = Some(PathBuf::from(v));
            }
        }
        // 008 — the feature switch is env-overridable so a deployment can turn
        // URL-backed sources on without a chart edit, and the binary path
        // follows the `PHAROS_FFMPEG` precedent for the same reason it exists
        // there: the image knows where its tools are, the repo does not.
        // Anything other than a recognised truthy value leaves the default
        // (off) in place rather than guessing.
        if let Ok(v) = std::env::var("PHAROS_REMOTE_ENABLED") {
            match env_bool(&v) {
                Some(b) => self.remote.enabled = b,
                None if !v.trim().is_empty() => tracing::warn!(
                    value = %v,
                    "PHAROS_REMOTE_ENABLED is not a recognised boolean; leaving [remote].enabled unchanged"
                ),
                None => {}
            }
        }
        if let Ok(v) = std::env::var("PHAROS_YTDLP") {
            let v = v.trim();
            if !v.is_empty() {
                self.remote.ytdlp_bin = v.to_string();
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn opensubtitles_is_off_by_default_and_debug_hides_secrets() {
        let c: OpenSubtitlesConfig = toml::from_str("").unwrap();
        assert_eq!(c, OpenSubtitlesConfig::default());
        assert!(c.key().is_none() && c.login().is_none());
        assert_eq!(c.languages, ["en"]);
        let c: OpenSubtitlesConfig = toml::from_str(
            "api_key = \"k-secret\"\nusername = \"bob-user\"\npassword = \"pw-secret\"",
        )
        .unwrap();
        assert_eq!(c.key(), Some("k-secret"));
        assert!(c.login().is_some());
        let dbg = format!("{c:?}");
        for secret in ["k-secret", "bob-user", "pw-secret"] {
            assert!(!dbg.contains(secret), "{dbg}");
        }
        let blank: OpenSubtitlesConfig = toml::from_str("api_key = \"  \"").unwrap();
        assert!(blank.key().is_none(), "a blank key counts as unset");
    }

    #[test]
    fn gpu_resident_vaapi_is_off_unless_asked_for() {
        let parse =
            |extra: &str| toml::from_str::<ServerConfig>(&format!("bind = \"0.0.0.0:1\"\n{extra}"));
        assert!(!parse("").expect("parses").transcode_vaapi_gpu_resident);
        assert!(
            parse("transcode_vaapi_gpu_resident = true")
                .expect("parses")
                .transcode_vaapi_gpu_resident
        );
    }

    #[test]
    fn http_workers_is_unset_unless_given() {
        let parse =
            |extra: &str| toml::from_str::<ServerConfig>(&format!("bind = \"0.0.0.0:1\"\n{extra}"));
        assert_eq!(parse("").expect("parses").http_workers, None);
        assert_eq!(
            parse("http_workers = 4").expect("parses").http_workers,
            Some(4)
        );
    }

    #[test]
    fn login_throttle_defaults_when_absent_and_merges_partial_sections() {
        let parse =
            |extra: &str| toml::from_str::<ServerConfig>(&format!("bind = \"0.0.0.0:1\"\n{extra}"));
        let c = parse("").expect("parses");
        assert_eq!(c.login_throttle, LoginThrottleConfig::default());
        assert_eq!(c.login_throttle.max_failures_per_user, 10);
        assert_eq!(c.login_throttle.max_failures_per_ip, 30);
        assert_eq!(c.login_throttle.window_secs, 900);
        assert_eq!(c.login_throttle.max_backoff_secs, 300);
        assert!(c.trusted_proxies.is_empty());

        let c = parse(
            "trusted_proxies = [\"10.0.0.0/8\"]\n[login_throttle]\nmax_failures_per_user = 3",
        )
        .expect("parses");
        assert_eq!(c.login_throttle.max_failures_per_user, 3);
        assert_eq!(c.login_throttle.max_failures_per_ip, 30);
        assert_eq!(c.trusted_proxies, ["10.0.0.0/8"]);
    }

    #[test]
    fn stage_timing_defaults_to_basic_and_accepts_its_other_spellings() {
        use pharos_transcode::stage_timing::StageTimingMode;
        let parse =
            |extra: &str| toml::from_str::<ServerConfig>(&format!("bind = \"0.0.0.0:1\"\n{extra}"));
        assert_eq!(
            parse("").expect("parses").transcode_stage_timing,
            StageTimingMode::Basic
        );
        for (spelling, want) in [
            ("off", StageTimingMode::Off),
            ("basic", StageTimingMode::Basic),
            ("detailed", StageTimingMode::Detailed),
        ] {
            let c = parse(&format!("transcode_stage_timing = \"{spelling}\"")).expect("parses");
            assert_eq!(c.transcode_stage_timing, want);
        }
        assert!(parse("transcode_stage_timing = \"loud\"").is_err());
    }

    /// 017 — new network surface ships dark (ADR-0010): off, and no browser
    /// origin admitted, unless the operator says otherwise.
    #[test]
    fn native_api_is_off_by_default() {
        let cfg: ServerConfig = toml::from_str("bind = \"0.0.0.0:1\"").expect("parses");
        assert_eq!(cfg.native_api, NativeApiConfig::default());
        assert!(!cfg.native_api.enabled);
        assert!(cfg.native_api.allowed_origins.is_empty());
    }

    #[test]
    fn a_zero_connection_cap_is_rejected() {
        assert!(toml::from_str::<NativeApiConfig>("max_connections_per_user = 0").is_err());
        let cfg: NativeApiConfig = toml::from_str("max_connections_per_user = 2").expect("parses");
        assert_eq!(cfg.max_connections_per_user.get(), 2);
    }

    /// B542: a media token's lifetime is capped at a day.
    #[test]
    fn a_media_token_ttl_over_a_day_is_rejected() {
        assert!(NativeApiConfig::default().validate().is_ok());
        let ok: NativeApiConfig = toml::from_str("media_token_ttl_secs = 86400").expect("parses");
        assert!(ok.validate().is_ok());
        let long: NativeApiConfig = toml::from_str("media_token_ttl_secs = 86401").expect("parses");
        assert_eq!(long.validate(), Err("media_token_ttl_secs"));
    }

    /// B541: the auth deadline defaults to 30 s and a zero is refused.
    #[test]
    fn a_zero_auth_deadline_is_rejected() {
        assert_eq!(NativeApiConfig::default().auth_deadline_secs.get(), 30);
        assert!(toml::from_str::<NativeApiConfig>("auth_deadline_secs = 0").is_err());
        let cfg: NativeApiConfig = toml::from_str("auth_deadline_secs = 2").expect("parses");
        assert_eq!(cfg.auth_deadline_secs.get(), 2);
        assert_eq!(
            NativeApiConfig::default().max_unauthenticated_secs.get(),
            300
        );
        assert!(toml::from_str::<NativeApiConfig>("max_unauthenticated_secs = 0").is_err());
    }

    /// V174: a zero in `[server.login_throttle]` would quietly switch the
    /// throttle off, so it is refused at load and the error names the field.
    #[test]
    fn a_zero_login_throttle_value_is_rejected() {
        for field in [
            "max_failures_per_user",
            "max_failures_per_ip",
            "window_secs",
            "max_backoff_secs",
        ] {
            let toml = format!("{SAMPLE}\n[server.login_throttle]\n{field} = 0\n");
            let err = Config::from_toml_str(&toml).expect_err(field).to_string();
            assert!(err.contains(field), "{field}: {err}");
        }
        assert!(LoginThrottleConfig::default().validate().is_ok());
    }

    /// V1619 / ADR 0172: no `[server.app_links]` serves no document, and a
    /// listed app with a malformed fingerprint fails the load, naming it.
    #[test]
    fn app_links_are_off_by_default_and_a_bad_print_fails_the_load() {
        let c = Config::from_toml_str(SAMPLE).unwrap();
        assert!(c.server.app_links.android.is_empty());
        assert!(c.server.app_links.render().is_none());

        let print = ["AB"; 32].join(":");
        let ok = format!(
            "{SAMPLE}\n[[server.app_links.android]]\npackage = \"com.example.app\"\nsha256_cert_fingerprints = [\"{print}\"]\n"
        );
        let c = Config::from_toml_str(&ok).unwrap();
        assert_eq!(c.server.app_links.android.len(), 1);
        assert!(c.server.app_links.render().is_some());

        let bad = ok.replace(&print, "AB:CD");
        let err = Config::from_toml_str(&bad)
            .expect_err("bad print")
            .to_string();
        assert!(
            err.contains("server.app_links") && err.contains("AB:CD"),
            "{err}"
        );
    }

    /// 008 — the feature is off unless somebody says otherwise, and the rest of
    /// the section still has usable defaults so turning it on is one line.
    #[test]
    fn remote_sources_are_off_by_default_but_fully_defaulted() {
        let r = RemoteConfig::default();
        assert!(!r.enabled, "restreaming must never be on by default");
        assert_eq!(r.ytdlp_bin, "yt-dlp");
        assert_eq!(r.cache_dir, None);
        assert!(
            r.cache_max_bytes > 0,
            "an unbounded source cache fills the volume"
        );
        assert!(
            r.resolve_ttl_secs > 0,
            "a zero TTL re-resolves on every segment"
        );

        // The section is optional: a config.toml that predates 008 still parses,
        // and lands on exactly the same defaults.
        let parsed: RemoteConfig = toml::from_str("").expect("empty section parses");
        assert_eq!(parsed, r);

        // And enabling it does not require restating everything else.
        let parsed: RemoteConfig = toml::from_str("enabled = true").expect("parses");
        assert!(parsed.enabled);
        assert_eq!(parsed.ytdlp_bin, "yt-dlp");
        assert_eq!(parsed.cache_max_bytes, r.cache_max_bytes);
    }

    /// An unrecognised env value leaves the configured setting ALONE.
    ///
    /// Mapping it to `false` would mean a typo in a chart value silently
    /// disables a feature the operator had just switched on, with nothing to
    /// show for it. Both truthy and falsy spellings are pinned because the chart
    /// and a shell disagree about which one is idiomatic.
    #[test]
    fn an_unrecognised_boolean_override_is_not_silently_false() {
        for v in ["1", "true", "TRUE", " yes ", "on"] {
            assert_eq!(env_bool(v), Some(true), "{v:?}");
        }
        for v in ["0", "false", "No", "off"] {
            assert_eq!(env_bool(v), Some(false), "{v:?}");
        }
        for v in ["", "  ", "maybe", "tru", "2", "enabled"] {
            assert_eq!(env_bool(v), None, "{v:?}");
        }
    }

    const SAMPLE: &str = r#"
        [server]
        bind = "0.0.0.0:8096"
        name = "pharos-test"

        [obs]
        log_level = "debug"

        [media]
        roots = ["/srv/media"]

        [database]
        url = "sqlite::memory:"
    "#;

    #[test]
    fn parses_minimal_toml() {
        let c = Config::from_toml_str(SAMPLE).unwrap();
        assert_eq!(c.server.bind, "0.0.0.0:8096");
        assert_eq!(c.obs.log_level, "debug");
        assert_eq!(c.media.roots, vec![PathBuf::from("/srv/media")]);
        assert!(c.obs.otlp_endpoint.is_none());
        assert_eq!(c.obs.report_retention_days, 30);
        assert_eq!(c.obs.resolved_report_dir(), None);
    }

    #[test]
    fn reports_default_under_the_log_dir_and_an_explicit_dir_wins() {
        let mut c = Config::from_toml_str(SAMPLE).unwrap();
        c.obs.log_dir = Some(PathBuf::from("/var/log/pharos"));
        assert_eq!(
            c.obs.resolved_report_dir(),
            Some(PathBuf::from("/var/log/pharos/clientlog/reports"))
        );
        c.obs.report_dir = Some(PathBuf::from("/data/reports"));
        assert_eq!(
            c.obs.resolved_report_dir(),
            Some(PathBuf::from("/data/reports"))
        );
    }

    #[test]
    fn database_pool_defaults_to_eight_connections_and_a_thirty_second_wait() {
        let c = Config::from_toml_str(SAMPLE).unwrap();
        let pool = c.database.pool();
        assert_eq!(pool.max_connections, 8);
        assert_eq!(pool.acquire_timeout, std::time::Duration::from_secs(30));
    }

    #[test]
    fn database_pool_is_configurable_and_refuses_zero() {
        let with = |extra: &str| {
            Config::from_toml_str(&SAMPLE.replace(
                "url = \"sqlite::memory:\"",
                &format!("url = \"sqlite::memory:\"\n{extra}"),
            ))
        };
        let pool = with("max_connections = 24\nacquire_timeout_secs = 5")
            .unwrap()
            .database
            .pool();
        assert_eq!(pool.max_connections, 24);
        assert_eq!(pool.acquire_timeout, std::time::Duration::from_secs(5));
        assert!(with("max_connections = 0").is_err());
        assert!(with("acquire_timeout_secs = 0").is_err());
    }

    #[test]
    fn sampling_ratio_defaults_to_everything() {
        let c = Config::from_toml_str(SAMPLE).unwrap();
        assert_eq!(c.obs.sampling_ratio, 1.0);
    }

    #[test]
    fn sampling_ratio_is_read_from_toml() {
        let s = SAMPLE.replace("log_level = \"debug\"", "sampling_ratio = 0.25");
        assert_eq!(Config::from_toml_str(&s).unwrap().obs.sampling_ratio, 0.25);
    }

    /// The Helm chart renders the default as the bare integer `1`.
    #[test]
    fn sampling_ratio_accepts_a_toml_integer() {
        let s = SAMPLE.replace("log_level = \"debug\"", "sampling_ratio = 1");
        assert_eq!(Config::from_toml_str(&s).unwrap().obs.sampling_ratio, 1.0);
    }

    #[test]
    fn sampling_ratio_outside_zero_to_one_is_rejected() {
        for bad in ["1.5", "-0.1"] {
            let s = SAMPLE.replace("log_level = \"debug\"", &format!("sampling_ratio = {bad}"));
            let err = Config::from_toml_str(&s).unwrap_err();
            assert!(
                matches!(err, ConfigError::SamplingRatio(_)),
                "{bad} -> {err}"
            );
        }
    }

    #[test]
    fn defaults_log_level() {
        let s = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
        "#;
        let c = Config::from_toml_str(s).unwrap();
        assert_eq!(c.obs.log_level, "info");
        assert_eq!(c.server.name, "pharos");
        assert_eq!(c.database.url, "sqlite::memory:");
    }

    #[test]
    fn env_overrides_bind_and_log_level() {
        // Serial via unique var names per test; clear after.
        std::env::set_var("PHAROS_BIND", "1.2.3.4:9000");
        std::env::set_var("PHAROS_LOG_LEVEL", "trace");
        std::env::set_var("PHAROS_OTLP_ENDPOINT", "http://otel:4317");
        std::env::set_var(
            "PHAROS_DATABASE_URL",
            "postgresql://u:p@pharos-db-rw:5432/pharos",
        );
        let c = Config::from_toml_str(SAMPLE).unwrap().apply_env();
        assert_eq!(c.server.bind, "1.2.3.4:9000");
        assert_eq!(c.obs.log_level, "trace");
        assert_eq!(c.obs.otlp_endpoint.as_deref(), Some("http://otel:4317"));
        assert_eq!(c.database.url, "postgresql://u:p@pharos-db-rw:5432/pharos");
        std::env::remove_var("PHAROS_BIND");
        std::env::remove_var("PHAROS_LOG_LEVEL");
        std::env::remove_var("PHAROS_OTLP_ENDPOINT");
        std::env::remove_var("PHAROS_DATABASE_URL");
    }

    #[test]
    fn plain_roots_synthesise_mixed_libraries_back_compat() {
        // LIB-C1 — a legacy config with only `roots` keeps working: each
        // root becomes one `mixed` library named after its basename.
        let s = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
            roots = ["/srv/Movies", "/srv/TV"]
        "#;
        let c = Config::from_toml_str(s).unwrap();
        assert!(c.media.libraries.is_empty());
        let specs = c.media.library_specs();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].0, "Movies");
        assert_eq!(specs[0].2, pharos_core::LibraryKind::Mixed);
        assert_eq!(specs[1].0, "TV");
        // scan_roots = the plain roots (no extra typed paths).
        assert_eq!(
            c.media.scan_roots(),
            vec![PathBuf::from("/srv/Movies"), PathBuf::from("/srv/TV")]
        );
    }

    /// ADR-0126 — only a Books library's root holds course lessons.
    #[test]
    fn course_roots_are_the_books_libraries() {
        let s = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
            roots = ["/srv/Shared"]

            [[media.libraries]]
            path = "/srv/Shows"
            kind = "tvshows"

            [[media.libraries]]
            path = "/srv/Reading"
            kind = "books"
        "#;
        let c = Config::from_toml_str(s).unwrap();
        let roots = c.media.course_roots();
        let under = |p: &str| roots.root_of(Path::new(p)).map(Path::to_path_buf);
        assert_eq!(
            under("/srv/Reading/Intro to Widgets/01 - Start.mp4"),
            Some(PathBuf::from("/srv/Reading"))
        );
        assert_eq!(under("/srv/Shows/Show A/S01E01.mkv"), None);
        assert_eq!(under("/srv/Shared/Intro to Widgets/01 - Start.mp4"), None);
    }

    /// ADR-0126 — a TV library nested in a Books root keeps its episodes:
    /// only a video whose innermost library is the Books one is a lesson.
    #[test]
    fn a_tv_library_nested_in_a_books_root_holds_no_lessons() {
        let s = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]

            [[media.libraries]]
            path = "/srv/Reading"
            kind = "books"

            [[media.libraries]]
            path = "/srv/Reading/Shows"
            kind = "tvshows"
        "#;
        let c = Config::from_toml_str(s).unwrap();
        let roots = c.media.course_roots();
        assert_eq!(
            roots.root_of(Path::new("/srv/Reading/Shows/Show A/S01E01.mkv")),
            None
        );
        assert_eq!(
            roots.root_of(Path::new("/srv/Reading/Intro to Widgets/01 - Start.mp4")),
            Some(Path::new("/srv/Reading"))
        );
    }

    #[test]
    fn typed_libraries_array_drives_kind_and_name() {
        let s = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
            roots = ["/srv/Shared"]

            [[media.libraries]]
            path = "/srv/Films"
            name = "Films"
            kind = "movies"

            [[media.libraries]]
            path = "/srv/Shows"
            kind = "tvshows"
        "#;
        let c = Config::from_toml_str(s).unwrap();
        let specs = c.media.library_specs();
        // Shared (mixed, from roots) + Films (movies) + Shows (tvshows,
        // name defaulted to basename).
        assert_eq!(specs.len(), 3);
        assert_eq!(specs[0].0, "Shared");
        assert_eq!(specs[0].2, pharos_core::LibraryKind::Mixed);
        assert_eq!(specs[1].0, "Films");
        assert_eq!(specs[1].2, pharos_core::LibraryKind::Movies);
        assert_eq!(specs[2].0, "Shows");
        assert_eq!(specs[2].2, pharos_core::LibraryKind::TvShows);
        // scan_roots unions both lists.
        assert_eq!(
            c.media.scan_roots(),
            vec![
                PathBuf::from("/srv/Shared"),
                PathBuf::from("/srv/Films"),
                PathBuf::from("/srv/Shows"),
            ]
        );
    }

    /// The section the Helm chart renders must parse, and an absent one must
    /// leave Jellyfin's defaults — the two states an operator can be in.
    #[test]
    fn user_defaults_parse_and_default_to_jellyfins_values() {
        let absent = Config::from_toml_str(
            r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
        "#,
        )
        .unwrap();
        assert!(absent.user_defaults.is_stock());
        assert!(absent.user_defaults.play_default_audio_track);
        assert_eq!(absent.user_defaults.subtitle_mode, "Default");

        // Exactly what charts/pharos renders.
        let configured = Config::from_toml_str(
            r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
            [user_defaults]
            audio_language_preference = "OriginalLanguage"
            subtitle_language_preference = "eng"
            subtitle_mode = "Smart"
            play_default_audio_track = false
        "#,
        )
        .unwrap();
        assert!(!configured.user_defaults.is_stock());
        assert_eq!(
            configured.user_defaults.audio_language_preference,
            "OriginalLanguage"
        );
        assert_eq!(configured.user_defaults.subtitle_mode, "Smart");
        assert!(!configured.user_defaults.play_default_audio_track);
    }

    #[test]
    fn metadata_defaults_and_tvdb_env_override() {
        // Minimal TOML omitting [tvdb]/[metadata] so the `#[serde(default)]`
        // paths are exercised.
        let s = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
        "#;
        let cfg = Config::from_toml_str(s).unwrap();
        assert_eq!(cfg.metadata.refresh_ttl_days, 30);
        assert_eq!(cfg.metadata.max_per_pass, 5000);
        assert_eq!(cfg.metadata.refresh_interval_secs, 21_600);
        assert!((cfg.metadata.match_min_confidence - 0.7).abs() < f32::EPSILON);
        std::env::set_var("PHAROS_TVDB_API_KEY", "  abc123  ");
        let cfg = cfg.apply_env();
        assert_eq!(cfg.tvdb.api_key.as_deref(), Some("abc123"));
        std::env::remove_var("PHAROS_TVDB_API_KEY");
    }

    /// Sets an environment variable for the rest of a test and puts back
    /// whatever was there when dropped, a panic included.
    struct EnvVar {
        key: &'static str,
        prior: Option<std::ffi::OsString>,
    }

    impl EnvVar {
        fn set(key: &'static str, value: &str) -> Self {
            let prior = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, prior }
        }
    }

    impl Drop for EnvVar {
        fn drop(&mut self) {
            match self.prior.take() {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn subtitle_check_defaults_section_and_env_switch() {
        let base = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
        "#;
        let cfg = Config::from_toml_str(base).unwrap();
        assert!(cfg.subtitle_check.enabled);
        assert!(
            !cfg.subtitle_check.apply,
            "nothing is surfaced until calibrated"
        );
        assert_eq!(
            cfg.subtitle_check.thresholds(),
            pharos_subs::check::verdict::Thresholds::default()
        );
        let tuned = Config::from_toml_str(&format!(
            "{base}\n[subtitle_check]\nmedian = 0.5\nmargin = 0.25\n"
        ))
        .unwrap();
        let t = tuned.subtitle_check.thresholds();
        assert_eq!((t.median, t.line, t.margin), (0.5, 0.5, 0.25));
        assert_eq!(
            cfg.subtitle_check.corrections(),
            crate::subtitle_correction::Policy {
                reference: true,
                other: false
            },
            "in-sync-track corrections are served by default, the rest wait for apply"
        );
        let off = Config::from_toml_str(&format!(
            "{base}\n[subtitle_check]\napply_reference = false\napply = true\n"
        ))
        .unwrap();
        assert_eq!(
            off.subtitle_check.corrections(),
            crate::subtitle_correction::Policy {
                reference: false,
                other: true
            }
        );

        let _env = [EnvVar::set("PHAROS_SUBTITLE_CHECK_ENABLED", "false")];
        assert!(!cfg.apply_env().subtitle_check.enabled);
    }

    #[test]
    fn lyrics_defaults_and_env_overrides() {
        let s = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
        "#;
        let cfg = Config::from_toml_str(s).unwrap();
        assert!(!cfg.lyrics.online);
        assert_eq!(cfg.lyrics.aligner_url, None);
        assert_eq!(cfg.lyrics.aligner_shadow_url, None, "no shadow by default");
        assert_eq!(cfg.lyrics.aligner_media_root, None);

        let _env = [
            EnvVar::set("PHAROS_LYRICS_ONLINE", "true"),
            EnvVar::set("PHAROS_LYRICS_ALIGNER_URL", "  http://aligner.lan:8790  "),
            EnvVar::set(
                "PHAROS_LYRICS_ALIGNER_SHADOW_URL",
                " http://shadow.lan:8790 ",
            ),
            EnvVar::set("PHAROS_LYRICS_ALIGNER_MEDIA_ROOT", "  /srv/media  "),
        ];

        let cfg = cfg.apply_env();
        assert!(cfg.lyrics.online);
        assert_eq!(
            cfg.lyrics.aligner_url.as_deref(),
            Some("http://aligner.lan:8790")
        );
        assert_eq!(
            cfg.lyrics.aligner_shadow_url.as_deref(),
            Some("http://shadow.lan:8790")
        );
        assert_eq!(
            cfg.lyrics.aligner_media_root.as_deref(),
            Some(Path::new("/srv/media"))
        );
    }

    #[test]
    fn book_lookups_are_off_unless_asked_for() {
        let s = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
        "#;
        let cfg = Config::from_toml_str(s).unwrap();
        assert!(
            !cfg.books.online_subjects,
            "a third party is never asked by default"
        );
        let on = Config::from_toml_str(&format!("{s}\n[books]\nonline_subjects = true\n")).unwrap();
        assert!(on.books.online_subjects);
        let _env = [EnvVar::set("PHAROS_BOOKS_ONLINE", "true")];
        assert!(cfg.apply_env().books.online_subjects);
    }

    #[test]
    fn lyrics_config_parses_aligner_fields() {
        let s = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
            [lyrics]
            online = true
            aligner_url = "http://localhost:8790"
            aligner_shadow_url = "http://localhost:8791"
            aligner_media_root = "/var/media"
        "#;
        let cfg = Config::from_toml_str(s).unwrap();
        assert!(cfg.lyrics.online);
        assert_eq!(
            cfg.lyrics.aligner_shadow_url.as_deref(),
            Some("http://localhost:8791")
        );
        assert_eq!(
            cfg.lyrics.aligner_url.as_deref(),
            Some("http://localhost:8790")
        );
        assert_eq!(
            cfg.lyrics.aligner_media_root.as_deref(),
            Some(Path::new("/var/media"))
        );
    }

    #[test]
    fn typed_entry_wins_for_path_listed_under_both_roots_and_libraries() {
        let s = r#"
            [server]
            bind = "127.0.0.1:0"
            [obs]
            [media]
            roots = ["/srv/Movies"]

            [[media.libraries]]
            path = "/srv/Movies"
            name = "My Movies"
            kind = "movies"
        "#;
        let c = Config::from_toml_str(s).unwrap();
        let specs = c.media.library_specs();
        // One entry — the typed declaration overrides the plain root's
        // mixed/basename defaults, not a duplicate.
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].0, "My Movies");
        assert_eq!(specs[0].2, pharos_core::LibraryKind::Movies);
        assert_eq!(c.media.scan_roots(), vec![PathBuf::from("/srv/Movies")]);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod dsn_redaction_tests {
    use super::*;

    /// SEC — the exact production shape that leaked. The password must not
    /// survive, and everything an operator actually needs from the line (which
    /// host, which database, which user) must.
    #[test]
    fn a_postgres_password_never_survives_redaction() {
        // A same-SHAPED fake. Never put a real credential in a test: the repo
        // is a worse place for it than the log this exists to clean up.
        let secret = "0000000000000000000000000000000000000000000000000000000000000000";
        let url = format!("postgresql://pharos:{secret}@pharos-db-rw.pharos:5432/pharos");
        let out = redact_dsn(&url);
        assert!(!out.contains(secret), "password leaked: {out}");
        assert_eq!(
            out,
            "postgresql://pharos:***@pharos-db-rw.pharos:5432/pharos"
        );
    }

    /// `{:?}` is the other way it escapes — a stray debug print of the config.
    #[test]
    fn debug_of_the_config_does_not_print_the_password() {
        let cfg = DatabaseConfig {
            url: "postgres://u:hunter2@db:5432/pharos".into(),
            ..DatabaseConfig::default()
        };
        let shown = format!("{cfg:?}");
        assert!(
            !shown.contains("hunter2"),
            "password leaked via Debug: {shown}"
        );
        assert!(shown.contains("***"));
    }

    /// A password containing '@' must still be fully removed — the authority is
    /// split on the LAST '@', not the first.
    #[test]
    fn an_at_sign_inside_the_password_does_not_defeat_it() {
        let out = redact_dsn("postgres://user:p@ss@w0rd@host:5432/db");
        assert!(!out.contains("p@ss@w0rd"), "leaked: {out}");
        assert_eq!(out, "postgres://user:***@host:5432/db");
    }

    /// Shapes with nothing to hide must be left alone, so the line stays useful.
    #[test]
    fn urls_without_a_password_are_unchanged() {
        for url in [
            "sqlite:///var/lib/pharos/pharos.db",
            "postgres://host:5432/pharos",
            "postgres://useronly@host/pharos",
            "not a url at all",
        ] {
            assert_eq!(redact_dsn(url), url, "should be untouched: {url}");
        }
    }
}

#[cfg(test)]
mod cast_config_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const CAST_BASE: &str = r#"
        [server]
        bind = "0.0.0.0:8096"
        name = "pharos-test"

        [obs]
        log_level = "debug"

        [media]
        roots = ["/srv/media"]

        [database]
        url = "sqlite::memory:"
    "#;

    fn with_cast(cast: &str) -> String {
        format!("{CAST_BASE}\n[cast]\n{cast}")
    }

    fn cast_error(cast: &str) -> String {
        match Config::from_toml_str(&with_cast(cast)) {
            Ok(c) => panic!("expected a startup error, got {:?}", c.cast),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn full_cast_block_parses_and_normalises_server_url() {
        let c = Config::from_toml_str(&with_cast(
            r#"
            server_url = "http://pharos.lan:8096/"
            reconnect_grace_secs = 30
            drift_threshold_ms = 1200
            correction_cooldown_ms = 4000

            [[cast.tvs]]
            name = "Living room"
            address = "192.168.1.60:8009"
            allowed_users = ["u1", "u2"]

            [[cast.tvs]]
            name = "Bedroom"
            address = "bedroom.lan:9000"
            "#,
        ))
        .unwrap();
        assert_eq!(
            c.cast.server_url.as_deref(),
            Some("http://pharos.lan:8096"),
            "trailing slash must be stripped"
        );
        assert_eq!(c.cast.reconnect_grace_secs, 30);
        assert_eq!(c.cast.drift_threshold_ms, 1200);
        assert_eq!(c.cast.correction_cooldown_ms, 4000);
        assert_eq!(c.cast.tvs.len(), 2);
        let living = &c.cast.tvs[0];
        assert_eq!(living.name, "Living room");
        assert_eq!(
            living.address,
            CastAddress {
                host: "192.168.1.60".into(),
                port: 8009
            }
        );
        assert_eq!(
            living.allowed_users,
            vec!["u1".to_string(), "u2".to_string()]
        );
        assert_eq!(
            c.cast.tvs[1].address,
            CastAddress {
                host: "bedroom.lan".into(),
                port: 9000
            }
        );
        assert!(c.cast.tvs[1].allowed_users.is_empty(), "empty = all users");
    }

    #[test]
    fn tv_lookup_is_case_insensitive() {
        let c = Config::from_toml_str(&with_cast(
            r#"
            server_url = "http://pharos.lan:8096"

            [[cast.tvs]]
            name = "Living room"
            address = "192.168.1.60"
            "#,
        ))
        .unwrap();
        assert_eq!(
            c.cast.tv("LIVING ROOM").map(|t| t.name.as_str()),
            Some("Living room")
        );
        assert!(c.cast.tv("Kitchen").is_none());
    }

    #[test]
    fn port_defaults_to_8009() {
        let c = Config::from_toml_str(&with_cast(
            r#"
            server_url = "http://pharos.lan:8096"
            [[cast.tvs]]
            name = "TV"
            address = "192.168.1.60"
            "#,
        ))
        .unwrap();
        assert_eq!(c.cast.tvs[0].address.port, 8009);
        assert_eq!(c.cast.tvs[0].address.to_string(), "192.168.1.60:8009");
    }

    #[test]
    fn ipv6_and_hostname_addresses_parse() {
        let c = Config::from_toml_str(&with_cast(
            r#"
            server_url = "https://pharos.lan"
            [[cast.tvs]]
            name = "V6"
            address = "[fe80::1]:8009"
            [[cast.tvs]]
            name = "V6 default port"
            address = "[fe80::2]"
            [[cast.tvs]]
            name = "Host"
            address = "tv.lan"
            "#,
        ))
        .unwrap();
        assert_eq!(
            c.cast.tvs[0].address,
            CastAddress {
                host: "fe80::1".into(),
                port: 8009
            }
        );
        assert_eq!(c.cast.tvs[0].address.to_string(), "[fe80::1]:8009");
        assert_eq!(c.cast.tvs[1].address.port, 8009);
        assert_eq!(c.cast.tvs[2].address.host, "tv.lan");
    }

    #[test]
    fn no_cast_section_is_inert_with_defaults() {
        let c = Config::from_toml_str(CAST_BASE).unwrap();
        assert!(c.cast.tvs.is_empty());
        assert!(c.cast.server_url.is_none());
        assert_eq!(c.cast, CastConfig::default());
        assert_eq!(c.cast.reconnect_grace_secs, 20);
        assert_eq!(c.cast.drift_threshold_ms, 1500);
        assert_eq!(c.cast.correction_cooldown_ms, 5000);
        assert!(c.cast.tv("anything").is_none());
    }

    /// The picker and the start check share one rule: admins always, others
    /// when the list is empty or names them, however the id is written.
    #[test]
    fn a_tv_permits_admins_and_its_listed_users() {
        let id = "4C1F3E5A-90B2-4D6E-8F70-1A2B3C4D5E6F";
        let tv = |allowed: &[&str]| ConfiguredTv {
            name: "Den".into(),
            address: CastAddress {
                host: "192.168.1.60".into(),
                port: 8009,
            },
            allowed_users: allowed.iter().map(|s| s.to_string()).collect(),
        };
        assert!(tv(&[]).permits(id, false));
        assert!(tv(&["4c1f3e5a90b24d6e8f701a2b3c4d5e6f"]).permits(id, false));
        assert!(!tv(&["someone-else"]).permits(id, false));
        assert!(tv(&["someone-else"]).permits(id, true));
    }

    #[test]
    fn cast_section_without_tvs_needs_no_server_url() {
        let c = Config::from_toml_str(&with_cast("reconnect_grace_secs = 60\n")).unwrap();
        assert!(c.cast.tvs.is_empty());
        assert_eq!(c.cast.reconnect_grace_secs, 60);
    }

    #[test]
    fn duplicate_tv_names_are_rejected_case_insensitively() {
        let err = cast_error(
            r#"
            server_url = "http://pharos.lan:8096"
            [[cast.tvs]]
            name = "Den"
            address = "192.168.1.60"
            [[cast.tvs]]
            name = "den"
            address = "192.168.1.61"
            "#,
        );
        assert!(err.contains("\"den\""), "names the duplicate: {err}");
        assert!(err.contains("\"Den\""), "names the first entry: {err}");
    }

    #[test]
    fn empty_tv_name_is_rejected_naming_the_entry() {
        let err = cast_error(
            r#"
            server_url = "http://pharos.lan:8096"
            [[cast.tvs]]
            name = ""
            address = "192.168.1.60"
            "#,
        );
        assert!(err.contains("cast.tvs[0]"), "names the entry: {err}");
        assert!(err.contains("\"\""), "names the value: {err}");
    }

    #[test]
    fn over_long_tv_name_is_rejected_naming_the_value() {
        let long = "x".repeat(65);
        let err = cast_error(&format!(
            r#"
            server_url = "http://pharos.lan:8096"
            [[cast.tvs]]
            name = "{long}"
            address = "192.168.1.60"
            "#
        ));
        assert!(err.contains("cast.tvs[0]"), "names the entry: {err}");
        assert!(err.contains(&long), "names the value: {err}");
    }

    #[test]
    fn bad_tv_addresses_are_rejected_naming_the_value() {
        for bad in [
            "192.168.1.300:8009",
            "tv.lan:0",
            "tv.lan:70000",
            "tv.lan:",
            "[fe80::1:8009",
            "fe80::1:8009",
            "bad host.lan",
            "",
        ] {
            let err = cast_error(&format!(
                r#"
                server_url = "http://pharos.lan:8096"
                [[cast.tvs]]
                name = "Living room"
                address = "{bad}"
                "#
            ));
            assert!(
                err.contains("Living room"),
                "names the entry for {bad:?}: {err}"
            );
            assert!(err.contains(bad), "names the value {bad:?}: {err}");
        }
    }

    #[test]
    fn tvs_without_server_url_are_rejected_naming_the_tvs() {
        let err = cast_error(
            r#"
            [[cast.tvs]]
            name = "Living room"
            address = "192.168.1.60"
            "#,
        );
        assert!(err.contains("server_url"), "names the key: {err}");
        assert!(err.contains("Living room"), "names the tv: {err}");
    }

    #[test]
    fn server_url_must_be_an_http_or_https_url_with_a_host() {
        for bad in [
            "ftp://pharos.lan:8096",
            "http://",
            "pharos.lan:8096",
            "http://pharos lan",
        ] {
            let err = cast_error(&format!("server_url = \"{bad}\"\n"));
            assert!(err.contains(bad), "names the value {bad:?}: {err}");
        }
    }

    #[test]
    fn zero_drift_threshold_is_rejected() {
        let err = cast_error("drift_threshold_ms = 0\n");
        assert!(err.contains("drift_threshold_ms"), "names the key: {err}");
        assert!(err.contains('0'), "names the value: {err}");
    }

    #[test]
    fn zero_correction_cooldown_is_rejected() {
        let err = cast_error("correction_cooldown_ms = 0\n");
        assert!(
            err.contains("correction_cooldown_ms"),
            "names the key: {err}"
        );
    }

    #[test]
    fn tv_token_lifetime_too_short_to_renew_is_rejected_naming_the_value() {
        let err = cast_error("tv_token_lifetime_secs = 1\n");
        assert!(
            err.contains("tv_token_lifetime_secs"),
            "names the key: {err}"
        );
        assert!(err.contains('1'), "names the value: {err}");
        assert_eq!(
            Config::from_toml_str(&with_cast("tv_token_lifetime_secs = 4\n"))
                .map(|c| c.cast.tv_token_lifetime_secs)
                .ok(),
            Some(4)
        );
    }

    #[test]
    fn reconnect_grace_out_of_range_is_rejected_naming_the_value() {
        for bad in [0u64, 601] {
            let err = cast_error(&format!("reconnect_grace_secs = {bad}\n"));
            assert!(err.contains("reconnect_grace_secs"), "names the key: {err}");
            assert!(
                err.contains(&bad.to_string()),
                "names the value {bad}: {err}"
            );
        }
        let ok = Config::from_toml_str(&with_cast("reconnect_grace_secs = 600\n")).unwrap();
        assert_eq!(ok.cast.reconnect_grace_secs, 600);
    }
}
