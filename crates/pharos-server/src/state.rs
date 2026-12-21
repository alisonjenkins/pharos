//! Shared application state held in `actix_web::web::Data`.
//!
//! Concrete backend types are wired here so handlers stay free of generics.
//! Swap point: change the type aliases below — handlers are untouched.

use crate::{
    auth::BuiltinAuth, sessions::SessionRegistry, transcode_sessions::TranscodeSessionRegistry,
};
use pharos_cache::{HlsSegmentCache, ImageCache, SubtitleCache, TrickplayCache};
use pharos_discovery::live_tv::M3uXmltvBackend;
use pharos_store_sqlx::ServerConfigStore;
use pharos_transcode::{FfmpegBackend, SegmentOpts};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;
use uuid::Uuid;

// Concrete store backend, chosen at COMPILE time by the `postgres` feature and
// at RUNTIME by the DB URL scheme:
// - default (sqlite only): the store is `SqliteStore` directly.
// - `--features postgres` (the shipped image): `AnyStore`, a runtime enum that
//   dispatches `sqlite://` vs `postgres://` to the matching backend. Handlers
//   stay free of generics either way — this alias is the only swap point.
#[cfg(feature = "postgres")]
pub type Stores = pharos_store_sqlx::any::AnyStore;
#[cfg(not(feature = "postgres"))]
pub type Stores = pharos_store_sqlx::sqlite::SqliteStore;
pub type Auth = BuiltinAuth<Stores>;

/// Concurrent heavy background file reads permitted when NOTHING is playing
/// (scan probes, subtitle warm-demuxes, trickplay pre-generation) — the `bg_io`
/// semaphore's full size. Sized for parallel background work on a many-core box
/// with a 13k-item NFS library: trickplay generation is I/O-bound (keyframe
/// seeks leave the CPU near-idle), so a low ceiling left the box mostly idle
/// while the backfill crawled. This is only the IDLE ceiling — during playback
/// the regulator parks down to `BG_IO_BUSY`, so live streams are unaffected.
const BG_IO_MAX: usize = 8;
/// …and during active playback: a trickle, so background work keeps making
/// progress but can't saturate NFS out from under a live stream's segment
/// reads. The regulator parks `BG_IO_MAX - BG_IO_BUSY` permits while playing.
const BG_IO_BUSY: usize = 1;
/// A live segment pulled within this many seconds counts as "playing".
const BG_IO_BUSY_WINDOW_SECS: i64 = 12;

/// Server-originated notifications fanned out to every connected
/// `/socket`. T40 phase 2 — keeps client UIs (jellyfin-web especially)
/// in sync with library + per-user state without polling.
#[derive(Debug, Clone)]
pub enum SocketBroadcast {
    /// Library content changed (item added/updated/removed).
    /// jellyfin-web treats this as a hint to invalidate its item
    /// cache and refresh visible views.
    ///
    /// LIB-A4 — carries the affected item ids (rendered as the decimal
    /// strings clients use as Jellyfin item ids) so the wire payload can
    /// populate `ItemsAdded` / `ItemsRemoved`. Both empty is still valid
    /// (a generic "something changed" hint, e.g. an image upload).
    LibraryChanged {
        added: Vec<String>,
        removed: Vec<String>,
    },
    /// Per-user item state changed (played, favourite, position).
    /// Carries the originating user plus the FULL serialized
    /// `UserItemDataDto` entries (B36) — jellyfin-web patches cards in
    /// place from `UserDataList[n].Played` / `.IsFavorite` / matched by
    /// `.ItemId` (canonical 32-hex) and `.Key`, so a bare item id is
    /// useless to it. One broadcast may carry many entries (folder
    /// cascade marks every child episode in a single frame).
    UserDataChanged {
        user_id: String,
        entries: Vec<serde_json::Value>,
    },
    /// Remote-control command targeted at a single session.
    /// T-fix-17 / T40 phase 2 — admin or another client tells session
    /// `session_id` to pause / play / stop / seek / change volume.
    /// `command` is the Jellyfin PlayState/Command name; `arg` is
    /// freeform JSON the receiving client interprets per command.
    SessionCommand {
        session_id: String,
        /// The user issuing the command — becomes the wire `ControllingUserId`
        /// (a NON-null UUID for GeneralCommand / PlayRequest; B79). 32-hex form.
        controlling_user_id: String,
        command: String,
        arg: serde_json::Value,
    },
    /// A command for ONE device's socket, addressed by its SyncPlay key
    /// (`"{user}:{device}"`, the key `/socket` registers under). Unlike
    /// [`Self::SessionCommand`], which every socket receives, only the named
    /// device's socket sees this; used to stop a player whose seat moved to a TV.
    DeviceCommand {
        device_key: String,
        controlling_user_id: String,
        command: String,
        arg: serde_json::Value,
    },
    /// A cast started or ended through a route. Not a wire message: the cast
    /// directory refreshes its cache on it and then sends [`Self::SessionsChanged`].
    CastChanged,
    /// The set of sessions changed with no playback event behind it (a cast
    /// started or ended). Each socket answers with a `Sessions` patch carrying
    /// the virtual TV sessions its viewer may see, so the picker refreshes.
    SessionsChanged,
    /// P10 — playback progress update fans out so jellyfin-web's
    /// "Currently Watching" sidebar + remote-control UIs reflect the
    /// active position without polling. Fired by
    /// `/Sessions/Playing/Progress`.
    PlaybackProgress {
        session_id: String,
        user_id: String,
        item_id: String,
        /// Resolved kind of `item_id`, so the `Sessions` broadcast can stamp
        /// the kotlin-REQUIRED `NowPlayingItem.Type`. `None` when the item
        /// couldn't be resolved — the broadcast then omits `NowPlayingItem`
        /// rather than emit a `Type`-less one that crashes strict clients.
        item_kind: Option<pharos_core::MediaKind>,
        position_ticks: u64,
        is_paused: bool,
    },
    /// Library-scan progress for a single library/collection item. jellyfin-web's
    /// legacy `emby-itemrefreshindicator` (the ring on a library card) listens
    /// for this and fills by matching `ItemId`; `Progress` is a STRING percent
    /// on the wire (the client does `parseFloat`). Fired by the tracked scan's
    /// progress sink when a per-library "Scan Library" is in flight. Not
    /// user-scoped — a library scan is not per-tenant private.
    RefreshProgress {
        item_id: String,
        /// Percent `0.0..=100.0`; serialized as a string to match Jellyfin.
        progress: f64,
    },
    /// The whole library scan moved: `progress` is percent `0.0..=100.0`, and
    /// `end` is how a pass finished and what it did. Native events only;
    /// jellyfin-web follows the scan through `ScheduledTasksInfo`.
    ScanProgress {
        progress: f64,
        end: Option<(crate::scan_tasks::ScanOutcome, crate::scan_tasks::ScanTally)>,
    },
    /// A new dashboard activity-log entry (pre-shaped `ActivityLogEntry`
    /// JSON). Admin-only: delivered solely to sockets that sent
    /// `ActivityLogEntryStart` and belong to an admin.
    ActivityLogEntry { entry: serde_json::Value },
}

/// Resolved on-disk directories the dashboard storage panel
/// (`GET /System/Info/Storage`) reports free/used space for — one per
/// Jellyfin folder slot. Populated from `[server]`/`[obs]` config at boot;
/// all-`None` in tests, where the storage handler falls back to the
/// advertised default paths (so the panel still renders real backing-disk
/// figures instead of spinning). A `None` slot means "not separately
/// configured" — the handler substitutes the advertised default path.
#[derive(Clone, Default)]
pub struct StorageFolders {
    pub cache: Option<PathBuf>,
    pub image_cache: Option<PathBuf>,
    pub program_data: Option<PathBuf>,
    pub log: Option<PathBuf>,
    pub metadata: Option<PathBuf>,
    pub transcodes: Option<PathBuf>,
    pub web: Option<PathBuf>,
}

/// T87 — what a play session last fetched a segment with, for SyncPlay seek
/// prewarming.
#[derive(Debug, Clone)]
pub struct SegmentOptsHint {
    pub media_id: u64,
    /// The grouped edition the session is playing, `None` for the item's own
    /// file: the edition's segments are keyed by its own file.
    pub edition: Option<String>,
    pub opts: SegmentOpts,
}

pub struct AppState {
    pub stores: Stores,
    pub auth: Auth,
    pub sessions: SessionRegistry,
    /// Per-play-session transcode negotiation cache (T-fix-2 part 2).
    /// Populated by `playback_info`; read by HLS segment handler so
    /// segments honour the negotiated codec/container/bitrate.
    pub transcode_sessions: TranscodeSessionRegistry<Stores>,
    pub images: Option<ImageCache>,
    pub hls: Option<HlsSegmentCache>,
    /// Container-integrity verdicts (whole-file demux scan). `None` on a
    /// build/platform without the sweep (non-unix, or `ffmpeg-lib` off —
    /// see `main.rs`'s `integrity_memo_for`, which is the only producer).
    /// Read by `GET /admin/integrity/damaged` — the one place "a number
    /// stating corruption" becomes "which files".
    pub integrity_memo: Option<std::sync::Arc<crate::integrity_memo::IntegrityMemo>>,
    /// The integrity sweep's re-check queue and its not-checkable set. `None`
    /// exactly when `integrity_memo` is: both come from the one spawn.
    pub integrity_sweep: Option<std::sync::Arc<crate::integrity_sweep::IntegritySweep>>,
    /// On-demand full decode checks. `None` where nothing set it up (tests).
    pub integrity_deep: Option<std::sync::Arc<crate::integrity_deep::DeepChecks>>,
    /// Spec 028 — queue of the video a viewer just opened, ahead of the
    /// subtitle styling backfill. `None` where the job is not spawned (no
    /// `ffmpeg-lib`, tests).
    pub subtitle_styling: Option<crate::subtitle_styling::OnDemand>,
    /// Spec 040 FR-029 — queue of the video a viewer just opened, ahead of
    /// the subtitle check backfill. `None` where the job is not spawned.
    pub subtitle_check: Option<crate::subtitle_styling::OnDemand>,
    /// Spec 040 FR-027 — which subtitle check corrections delivery applies.
    /// Off where nothing set it (tests); `main` sets it from
    /// `[subtitle_check]`.
    pub subtitle_corrections: crate::subtitle_correction::Policy,
    /// Load-balancing transcode scheduler (multi-GPU + all-CPU). When
    /// present, the live/uncached HLS path streams through it; the cached
    /// path uses its own clone held inside `HlsSegmentCache`.
    pub transcode_scheduler: Option<pharos_transcode::scheduler::TranscodeScheduler>,
    /// 008 — resolves a URL-backed item's locator at play time, memoised.
    /// `None` when `[remote].enabled` is false, which is the default: with no
    /// resolver an item whose origin is remote cannot be played, and the
    /// handler says so rather than handing ffmpeg a `ytdlp://` path it would
    /// reject with an unhelpful protocol error.
    pub remote: Option<std::sync::Arc<crate::remote::ResolverCache>>,
    /// 008 — the byte-range read-through cache in front of a remote source,
    /// and the loopback port it is served on. `None` leaves ffmpeg reading the
    /// CDN directly, which works but re-opens a connection per segment.
    pub remote_cache: Option<(
        std::sync::Arc<crate::remote::source_cache::SourceCache>,
        u16,
    )>,
    /// What THIS server can encode (trial-confirmed hardware families + software
    /// encoders in this ffmpeg build). The negotiator targets the best codec in
    /// (client-decodable ∩ server-encodable), hardware-preferred. Empty default
    /// = software-only assumption (tests / GPU-less boxes).
    pub encode_capabilities: std::sync::Arc<pharos_transcode::ServerEncodeCapabilities>,
    /// Total trial-confirmed HARDWARE encode-session budget (sum of every hw
    /// device's probed concurrent-session cap; 0 when CPU-only). Drives the HLS
    /// segment prefetch depth: a GPU that sustains N sessions at several×
    /// realtime warms a deeper buffer than the CPU thread budget would allow.
    pub hw_encode_session_budget: usize,
    pub trickplay: Option<TrickplayCache>,
    pub subtitles: Option<SubtitleCache>,
    /// 005-kindle-conversion — converted-EPUB store for Kindle books. `None`
    /// disables conversion delivery entirely: the item still lists and still
    /// downloads, as its original `.azw3`, which is the 004-books behaviour.
    pub books: Option<crate::book_convert::ConvertedBookCache>,
    /// Trickplay layout knobs surfaced to handlers + DTO emitter so
    /// the wire shape matches what was actually generated.
    pub trickplay_widths: Vec<u32>,
    pub trickplay_interval_ms: u32,
    /// Nudge the background trickplay pre-generator to prioritise an item's
    /// whole series (PlaybackInfo sends the played item id). None when
    /// trickplay is disabled.
    pub trickplay_priority: Option<crate::trickplay_backfill::PriorityTx>,
    pub live_tv: Option<M3uXmltvBackend>,
    pub server_id: String,
    /// ADR-0073 — signs the `ImageTag`s handed out in listings so an
    /// anonymous image request must carry one this server minted.
    pub image_tag_key: pharos_jellyfin_api::image_tag_sig::ImageTagKey,
    /// ADR-0073 — refuse an anonymous image request whose tag does not
    /// verify. Off by default: the verdict is counted either way, and the
    /// operator turns this on once the counts show clients send good tags.
    pub image_tags_enforced: bool,
    /// Spec 041 — the `h264copy` surface. `None` while `[server].hls_copy_surface`
    /// is off: the master then never offers it (V1435).
    pub copy_surface: Option<Arc<crate::copy_surface::CopySurface>>,
    pub server_name: String,
    pub version: &'static str,
    /// Configured media roots — same list the CLI `pharos scan`
    /// walks. Held here so admin endpoints (`/Library/Refresh`) can
    /// spawn a real background scan without re-parsing config.
    pub media_roots: Vec<PathBuf>,
    /// LIB-C1 — typed libraries reconciled from `[media]` config at boot
    /// (one per configured root, with its kind + stable wire id). Drives
    /// `/Library/VirtualFolders` + `/Library/MediaFolders` +
    /// `/Users/{u}/Views` so they advertise the real per-root
    /// CollectionType instead of the legacy single "All Media / mixed"
    /// stub. Empty → the views fall back to synthesising one `mixed`
    /// library per `media_roots` entry (tests that only call
    /// `with_media_roots`), and to the all-zeros placeholder when there
    /// are no roots either.
    /// Wrapped in an `RwLock` so the dashboard's Add/Remove-library
    /// endpoints (`POST`/`DELETE /Library/VirtualFolders`) can reconcile the
    /// set at runtime without a restart. Read via [`AppState::libraries`];
    /// replaced via [`AppState::set_libraries`].
    pub library_set: Arc<std::sync::RwLock<Vec<pharos_core::Library>>>,
    /// Directory pharos surfaces log files from for the
    /// `/System/Logs` admin endpoint. None disables the surface.
    pub log_dir: Option<PathBuf>,
    /// "Report a problem" documents (016 US5). None refuses reports as
    /// unavailable.
    pub client_reports: Option<crate::client_reports::ReportStore>,
    /// Resolved directories the dashboard storage panel reports disk
    /// usage for (`GET /System/Info/Storage`). Set from config at boot.
    pub storage_folders: StorageFolders,
    /// T-fix-Q1 — QuickConnect pending-request registry. Always
    /// available; the `/QuickConnect/Enabled` flag advertises true.
    pub quick_connect: crate::quick_connect::QuickConnectRegistry,
    /// Broadcast bus used by `/socket`. Capacity 256 — bursts during
    /// a library refresh stay buffered; slow consumers see a Lagged
    /// signal which `socket.rs` translates into "drop + re-subscribe".
    pub bus: broadcast::Sender<SocketBroadcast>,
    /// Per-user event streams for the native API's `Events.subscribe`, fed
    /// from [`Self::bus`] once someone subscribes (ADR-0094).
    pub events: Arc<crate::services::events::EventLog>,
    /// 009 — what the cast service knows, so configured TVs can be listed as
    /// sessions. `None` (the default) keeps `/Sessions` exactly as it was.
    pub cast_directory: Option<Arc<dyn crate::cast_sessions::CastDirectory>>,
    /// 009 — cast seats: TV reachability and the service handle. Inert unless
    /// `[[cast.tvs]]` is configured.
    pub cast: crate::cast_service::CastRuntime,
    /// SyncPlay hub, registry and sinks, for the native `Group` interface;
    /// installed by `main` once the groups exist.
    pub sync: crate::group_ops::SyncRuntime,
    /// T87 — the last segment-transcode options each PlaySessionId used,
    /// keyed by play session. Lets the SyncPlay seek handler PREWARM the
    /// target segments for every group member's exact variant (audio pick,
    /// burned sub, codec) the moment the Seek command is dispatched — the
    /// server knows the target seconds before any client applies the seek
    /// at `When` and requests data. Bounded small (one entry per live play
    /// session); cleared wholesale past a sanity cap.
    pub segment_opts_hints:
        Arc<std::sync::Mutex<std::collections::HashMap<String, SegmentOptsHint>>>,
    /// Cancellable registry of in-flight HLS segment-prefetch tasks, keyed by
    /// `PlaySessionId`, so an episode swap / track switch / session stop cancels
    /// the abandoned episode's prefetch instead of letting it transcode to
    /// completion and steal encoder slots from the new one.
    pub prefetch_tasks: crate::prefetch_registry::PrefetchRegistry,
    /// Which play sessions have already reported the segment they started on,
    /// so the report fires once per session. A player aimed off the end of the
    /// media is only visible in the FIRST index it asks for.
    pub session_starts: crate::session_start::SessionStarts,
    /// Repeat serves of one segment to one session (T126) — the signal a
    /// wedged player produces while every rate and latency metric reads green.
    pub segment_refetches: crate::session_start::SegmentRefetches,
    /// P36 — clamped played-flag threshold (50–100) used by
    /// `Sessions/Playing/Stopped` to decide when an item flips to
    /// `played=true`. Surfaced here so handlers stay zero-allocation
    /// per-request.
    pub played_threshold_pct: u32,
    /// Spec 038 FR-107 — the earliest position stored as a resume point
    /// (`[server].min_resume_pct` and `min_resume_secs`). Off until boot
    /// sets it from the config, so a test state keeps every position.
    pub min_resume: crate::services::play_state::MinResume,
    /// Whether the DLNA / UPnP HTTP routes answer (`[server].dlna_enabled`).
    /// UPnP has no authentication, so they are off unless asked for (V190).
    pub dlna_enabled: bool,
    /// Which progress reports reach the database now and which are held.
    pub progress_writes: Arc<crate::progress_writes::ProgressCoalescer>,
    /// Native grants released without a stop, waiting for their player to
    /// negotiate again (B1397).
    pub pending_releases: Arc<crate::pending_release::PendingReleases>,
    /// The play sessions this replica's live grants hold (B1490).
    pub play_holds: Arc<crate::services::playback::PlayHolds>,
    /// Track preferences a newly created user starts with (`[user_defaults]`).
    /// Stock by default, in which case creation writes no preferences row.
    pub user_defaults: crate::config::UserDefaultsConfig,
    /// Connection-aware default transcode ceiling (bps) for REMOTE clients.
    /// jellyfin-web's "Auto" quality advertises an effectively-unlimited
    /// MaxStreamingBitrate, so a remote (WAN) transcode otherwise targets the
    /// source/12 Mbps ceiling and rebuffers (Lace incident, 2026-07-16). When
    /// non-zero and the client is on a non-private address, PlaybackInfo clamps
    /// the negotiated cap to this value (min with any lower client pick). `0`
    /// disables it. Config `[server].remote_default_bitrate_bps`.
    pub remote_default_bitrate_bps: u64,
    /// Whether `VideoRangeType` conditions decide playback. Config
    /// `[server].enforce_video_range`; off until the transcoder tonemaps.
    pub enforce_video_range: bool,
    /// P43 — inter-probe sleep in milliseconds for background
    /// `/Library/Refresh` passes. 0 disables rate-limiting. Surfaced
    /// here so the admin spawn reads the configured value without
    /// re-parsing the toml config.
    pub scan_rate_limit_ms: u64,
    /// Spec 033 — `[metadata] series_identity_repair` for background scans.
    pub series_identity_repair: pharos_scanner::series_split::RepairMode,
    /// #11 — probe fan-out cap for background `/Library/Refresh` scans. 0 keeps
    /// the scanner's conservative default (leaves shared-storage I/O headroom).
    pub scan_probe_concurrency: usize,
    /// P48 — ffmpeg operations backend. `Arc<dyn FfmpegBackend>` so
    /// the spawn / lib-FFI swap happens at construction time without
    /// rippling generic parameters through every handler signature.
    /// Default at `AppState::new` is the spawn backend so tests get
    /// the production behaviour without extra wiring.
    pub ffmpeg: Arc<dyn FfmpegBackend>,
    /// Where provider-hosted cast portraits are fetched from (ADR-0076).
    pub portraits: Arc<dyn crate::portrait::PortraitSource>,
    /// Where a person's biography and external ids are fetched from
    /// (ADR-0084). `None` without a TMDB key: the page shows what is kept.
    pub person_details: Option<Arc<dyn crate::person_details::PersonDetailsSource>>,
    /// Memoises a synthesised Series/Season/Artist/Album wire id → the
    /// representative member item id whose frame/cover is its poster. Without
    /// this, every synth-item image request would re-scan the whole library
    /// (`list()`), and a TV-library grid fires one per visible tile. `None`
    /// caches a negative (id matched no group) so misses don't rescan either.
    pub synth_image_ids: Arc<std::sync::Mutex<std::collections::HashMap<String, Option<u64>>>>,
    /// B155 — bumped by the metadata backfill whenever a pass records new
    /// artwork. The synth-image memo above pins BOTH the chosen representative
    /// and its negatives for the life of the pod, and the representative is now
    /// chosen by whether it has art (B154) — so an album resolved before its
    /// cover was downloaded stayed blank until the next restart, however long
    /// the backfill had since been running. Bumping the epoch drops the memo so
    /// the next request re-warms against current artwork.
    pub artwork_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// The `artwork_epoch` the memo was built at. A mismatch means the memo
    /// predates artwork that has since landed.
    pub synth_image_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// The `library_generation` the memo's negatives were recorded at. A
    /// negative recorded before an album was scanned would hide it until
    /// artwork changed, so a library change drops the negatives; the
    /// representatives stay valid.
    pub synth_image_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Serialises the one-time synth-image-map warm (see
    /// `resolve_synth_image_item`). A library grid fires many poster requests
    /// at once for distinct synth ids; without this each would run its own
    /// full-library `list()` (seconds each, 13k rows). The first miss takes
    /// this lock, builds the whole synth-id → representative map in one scan,
    /// and every other request then hits the memo. Holds the
    /// [`list_generation`](Self::list_generation) of the last uncached
    /// confirm scan, so misses at that generation skip straight to a negative.
    pub synth_image_warm: Arc<tokio::sync::Mutex<Option<(u64, u64)>>>,
    /// Held across `services::user_data::update`'s read-modify-write, so two
    /// writes to one user's state (a native client pipelines them) cannot
    /// each store the row the other read before it. Keyed by (user, item), so
    /// one user's writes never wait on another's.
    pub user_data_writes: crate::services::user_data::WriteLocks,
    /// Unix-seconds of the last live-playback segment request. The
    /// background asset backfill (trickplay / subtitles) reads this and
    /// stands down while a client is actively streaming, so a whole-file
    /// decode never contends with live segment transcoding and makes
    /// playback buffer. Bumped by the HLS + VP9 segment handlers.
    pub playback_activity: Arc<std::sync::atomic::AtomicI64>,
    /// Adaptive backpressure for HEAVY background file reads (scan probes,
    /// subtitle warm-demuxes). Every such op acquires a permit here before
    /// touching the source; live playback does NOT. A regulator task
    /// ([`spawn_bg_io_regulator`](Self::spawn_bg_io_regulator)) parks all but
    /// [`BG_IO_BUSY`] permits while a client is streaming, so background I/O
    /// self-throttles to a trickle (but never stops) and can't starve a live
    /// stream's segment reads — then reopens to [`BG_IO_MAX`] once playback is
    /// quiet. This is what lets a full force-rescan run DURING playback.
    pub bg_io: Arc<tokio::sync::Semaphore>,
    /// Live scheduled-task progress (Jellyfin `ScheduledTasks` compat). A
    /// library scan starts its task here and streams percent from the scanner's
    /// progress callback; `GET /ScheduledTasks`, the `ScheduledTasksInfo` socket
    /// push, and `POST/DELETE /ScheduledTasks/Running/{id}` all read/drive it so
    /// jellyfin-web renders a real scan bar. See [`crate::scan_tasks`].
    pub scan_tasks: Arc<crate::scan_tasks::ScanTasks>,
    /// Song lyrics from tags, sidecars and an optional online provider.
    pub lyrics: Arc<crate::services::lyrics::LyricsFinder>,
    /// Phase B2 — true when this replica holds background-work leadership
    /// (the Postgres advisory lock, or unconditionally under SQLite). The
    /// DB-writing background loops (library rescan, trickplay/subtitle warm,
    /// image janitor) gate on it so exactly one replica runs them during a
    /// rolling-deploy surge. Flipped by [`spawn_bg_leadership`](Self::spawn_bg_leadership).
    pub is_bg_leader: Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic library version, bumped on every library-mutating notify
    /// (`notify_library_changed` / `notify_library_delta`). The full-item-list
    /// cache below keys on this so any add/remove instantly invalidates it.
    pub library_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Stale-while-revalidate cache of the whole `media_items` list, keyed on
    /// `(library_generation, artwork_epoch)` with a 60 s age backstop. See
    /// `item_list_cache` and `list_items_cached`.
    pub item_list_cache: Arc<crate::item_list_cache::ItemListCache>,
    /// Synthesised series/season/artist/album wire ids → the parent filter
    /// each names, so a `ParentId` lookup does not re-run four `SELECT
    /// DISTINCT` scans per request. See `items::synth_parent_filter`.
    pub(crate) synth_parents:
        Arc<std::sync::Mutex<Option<Arc<crate::api::jellyfin::items::SynthParents>>>>,
    /// Single-flight guard for rebuilding `synth_parents`; lookups that hit
    /// the memo never wait on it.
    pub(crate) synth_parents_build: Arc<tokio::sync::Mutex<()>>,
    /// T73 — recent activity entries (logins, etc.) for the dashboard's
    /// Activity panel, newest-first. In-memory ring buffer (session-scoped, not
    /// persisted — the panel wants "recent activity", and a bounded buffer keeps
    /// it cheap); capped at [`ACTIVITY_LOG_CAP`]. Entries are pre-shaped Jellyfin
    /// `ActivityLogEntry` JSON. `next_activity_id` hands out monotonic ids.
    pub activity_log: Arc<std::sync::Mutex<std::collections::VecDeque<serde_json::Value>>>,
    pub next_activity_id: Arc<std::sync::atomic::AtomicI64>,
    /// T97/B72 — in-memory memo + single-flight for computed audio waveforms, so
    /// a re-open / re-seek burst never re-decodes the whole source. Session-
    /// scoped (the endpoint is client-optional); see [`crate::api::jellyfin::waveform`].
    pub waveform: crate::api::jellyfin::waveform::WaveformCache,
    /// T68 — official-rating → score table backing `MaxParentalRating`
    /// enforcement. Defaults to the built-in US table; boot overrides it from
    /// `[parental]` config when present.
    pub parental_ratings: crate::parental::ParentalRatingMap,
    /// T11 — TMDB/TVDB API keys (mirrors `cfg.tmdb.api_key` /
    /// `cfg.tvdb.api_key`), held on state so the manual Identify endpoints
    /// (`RemoteSearch{,/Apply}`) can build a one-off provider enricher on
    /// demand. Deliberately NOT the enricher objects themselves (each holds
    /// a `reqwest::Client`) — a rare manual action building one fresh is
    /// cheap, and keeps `AppState` free of provider-specific types the way
    /// the T9 backfill's own spawn already does (see `main.rs`).
    pub tmdb_api_key: Option<String>,
    pub tvdb_api_key: Option<String>,
    /// Spec 030: OpenSubtitles search and download; None when off.
    pub opensubtitles: Option<crate::opensubtitles::OpenSubtitles>,
    /// T11 — online-enrichment tunables (refresh cadence, match-confidence
    /// floor), mirrored onto state so the manual apply endpoint's immediate
    /// re-enrich shares the configured knobs instead of silently defaulting.
    pub metadata_config: crate::config::MetadataConfig,
    /// Online-guessing throttle shared by every password check (V174). Built
    /// with the default policy so fixtures need no wiring; boot replaces it
    /// from `[server].login_throttle` via [`AppState::with_login_throttle`].
    pub login_throttle: crate::auth::LoginThrottle,
    /// The same throttle for e-reader passwords on `/opds/` (ADR-0128): its
    /// own budget, so a Kobo holding a revoked password cannot hold back its
    /// owner's sign-in on the web.
    pub reader_throttle: crate::auth::LoginThrottle,
    /// Reader passwords verified lately, so a catalogue page's covers do not
    /// each cost an argon2 verify (ADR-0128).
    pub reader_passwords: crate::services::reader_password::VerifiedCache,
    /// Tells open native connections a user's tokens may have been revoked
    /// (T025).
    pub revocations: crate::services::auth::Revocations,
    /// Per-user lock around a capped login's session count and token insert
    /// (V579).
    pub session_slots: crate::services::auth::SessionSlots,
    /// Guest passes' switch and redeem throttles (ADR-0173), from
    /// `[together] guest_passes`.
    pub guest_passes: Arc<crate::services::guest_pass::GuestPasses>,
    /// Proxies whose `X-Forwarded-For` is believed when keying the throttle
    /// (`[server].trusted_proxies`); empty means the peer address always.
    pub trusted_proxies: crate::client_ip::TrustedProxies,
}

/// Max recent activity entries retained in memory (T73).
pub const ACTIVITY_LOG_CAP: usize = 250;

/// Unix time in whole seconds (0 if the clock is before the epoch).
fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// One `ActivityLogEntry` for the admin dashboard (`/System/ActivityLog/Entries`
/// and the `ActivityLogEntry` socket push). Fields are declared in the order of
/// their PascalCase names, which is the order the former `serde_json::Value`
/// map serialized to (keys sorted), so the bytes are unchanged.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct ActivityLogEntryDto<'a> {
    date: String,
    id: i64,
    name: &'a str,
    severity: &'static str,
    short_overview: Option<&'a str>,
    #[serde(rename = "Type")]
    kind: &'a str,
    user_id: &'a str,
}

/// Jellyfin's `Guid.Empty`: the `UserId` of an activity entry with no user.
/// jellyfin-sdk-kotlin decodes `UserId` as a non-null UUID, so `null` here
/// fails the whole list. Jellyfin stores the `Guid` default and serializes it
/// as this value (`ActivityManager.ConvertToOldModel`).
const NIL_USER_ID: &str = "00000000-0000-0000-0000-000000000000";

/// The `UserId` an activity entry serializes with: the user, or the nil GUID.
fn activity_user_id(user_id: Option<&str>) -> &str {
    user_id.unwrap_or(NIL_USER_ID)
}

impl AppState {
    /// Look up a memoised synth-id → representative item id, if present.
    ///
    /// B155 — drops the whole memo first when artwork has landed since it was
    /// built, so a newly-covered album stops reporting the coverless
    /// representative (or the negative) it was warmed with, and drops the
    /// negatives when the library has changed since.
    pub fn synth_image_cached(&self, id: &str) -> Option<Option<u64>> {
        use std::sync::atomic::Ordering;
        let mut map = self
            .synth_image_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = self.artwork_epoch.load(Ordering::Relaxed);
        if self.synth_image_epoch.swap(now, Ordering::Relaxed) != now {
            map.clear();
        }
        let generation = self.library_generation.load(Ordering::Relaxed);
        if self
            .synth_image_generation
            .swap(generation, Ordering::Relaxed)
            != generation
        {
            map.retain(|_, item_id| item_id.is_some());
        }
        map.get(id).copied()
    }

    /// The synth ParentId memo as it stands, shared rather than copied.
    pub(crate) fn synth_parents_memo(
        &self,
    ) -> Option<Arc<crate::api::jellyfin::items::SynthParents>> {
        self.synth_parents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Record that artwork changed, invalidating the synth-image memo.
    pub fn note_artwork_changed(&self) {
        self.artwork_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Drop a memoised synth-id resolution to `item_id`, so the next lookup
    /// re-picks it; a newer pick made meanwhile is kept.
    pub fn synth_image_forget(&self, id: &str, item_id: u64) {
        let mut map = self
            .synth_image_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.get(id) == Some(&Some(item_id)) {
            map.remove(id);
        }
    }

    /// Record a synth-id → representative item id resolution.
    pub fn synth_image_remember(&self, id: &str, item_id: Option<u64>) {
        self.synth_image_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_string(), item_id);
    }

    /// Stamp "a client just pulled a live segment" — called from the segment
    /// handlers so the background backfill can yield to active playback.
    pub fn note_playback_activity(&self) {
        self.playback_activity
            .store(unix_now_secs(), std::sync::atomic::Ordering::Relaxed);
    }

    /// True when a live segment was pulled within the last [`BG_IO_BUSY_WINDOW_SECS`].
    pub fn playback_active(&self) -> bool {
        let last = self
            .playback_activity
            .load(std::sync::atomic::Ordering::Relaxed);
        last != 0 && unix_now_secs() - last < BG_IO_BUSY_WINDOW_SECS
    }

    /// Spawn the background-I/O regulator: while playback is active it parks
    /// `BG_IO_MAX - BG_IO_BUSY` permits (throttling all background reads to
    /// `BG_IO_BUSY` concurrent); when playback goes quiet it releases them so
    /// background work speeds back up. Idempotent per process — call once at
    /// startup (needs the tokio runtime). Not spawned in tests (no live
    /// playback), which keeps the semaphore at full `BG_IO_MAX`.
    pub fn spawn_bg_io_regulator(state: Arc<Self>) {
        let sem = state.bg_io.clone();
        actix_web::rt::spawn(async move {
            let reserve = (BG_IO_MAX - BG_IO_BUSY) as u32;
            let mut parked: Option<tokio::sync::OwnedSemaphorePermit> = None;
            loop {
                let active = state.playback_active();
                if active && parked.is_none() {
                    // Grab (and hold) the reserve so only BG_IO_BUSY remain.
                    // acquire_many_owned waits for running bg ops to free
                    // permits, so it converges within ~one op's duration.
                    if let Ok(p) = sem.clone().acquire_many_owned(reserve).await {
                        parked = Some(p);
                        tracing::debug!("bg-io regulator: throttled (playback active)");
                    }
                } else if !active && parked.is_some() {
                    parked = None; // drop → release the reserve
                    tracing::debug!("bg-io regulator: reopened (playback quiet)");
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
    }

    /// Phase B2 — does this replica currently hold background-work
    /// leadership? DB-writing background loops check this before doing work.
    pub fn is_bg_leader(&self) -> bool {
        self.is_bg_leader.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Await background-work leadership — resolves once this replica holds it.
    /// One-shot boot jobs (subtitle / trickplay warm) call this so a follower
    /// runs them only after it has been elected (e.g. the leader was replaced).
    pub async fn wait_until_bg_leader(&self) {
        while !self.is_bg_leader() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    /// Elect this replica as the background-work singleton, then hold the
    /// leadership lease for the process lifetime. Under Postgres this retries
    /// the advisory lock every 15 s until it wins — so when the current
    /// leader's pod is replaced, a surviving replica takes over within a few
    /// seconds and starts running the background loops. Under SQLite it wins
    /// immediately (single writer). Call once at startup.
    pub fn spawn_bg_leadership(state: Arc<Self>) {
        actix_web::rt::spawn(async move {
            let lease = loop {
                match state.stores.try_acquire_bg_leadership().await {
                    Ok(Some(lease)) => break lease,
                    Ok(None) => {
                        // Another replica leads; retry so we take over if it goes away.
                        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "bg-leadership election failed; retrying");
                        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                    }
                }
            };
            state
                .is_bg_leader
                .store(true, std::sync::atomic::Ordering::Relaxed);
            tracing::info!("acquired background-work leadership");
            // Hold the lease (and, under Postgres, the lock-owning connection)
            // for the process lifetime; dropping it would release leadership.
            let _lease = lease;
            std::future::pending::<()>().await;
        });
    }

    /// T73 — record a dashboard activity entry (newest-first, bounded). `kind`
    /// is the Jellyfin activity type (e.g. `"SessionStarted"`); `overview` is an
    /// optional one-line detail. Best-effort — a poisoned lock is ignored rather
    /// than propagated into a request path.
    pub fn record_activity(
        &self,
        name: &str,
        kind: &str,
        user_id: Option<&str>,
        overview: Option<&str>,
    ) {
        let id = self
            .next_activity_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Ok(entry) = serde_json::to_value(ActivityLogEntryDto {
            date: crate::api::jellyfin::dto::format_iso8601(unix_now_secs()),
            id,
            name,
            severity: "Information",
            short_overview: overview,
            kind,
            user_id: activity_user_id(user_id),
        }) else {
            // A struct of strings and integers cannot fail to serialize; if it
            // ever does, drop this one best-effort entry rather than panic.
            tracing::warn!(
                id,
                name,
                kind,
                "activity entry failed to serialize; dropped"
            );
            return;
        };
        let _ = self.bus.send(SocketBroadcast::ActivityLogEntry {
            entry: entry.clone(),
        });
        if let Ok(mut log) = self.activity_log.lock() {
            log.push_front(entry);
            while log.len() > ACTIVITY_LOG_CAP {
                log.pop_back();
            }
        }
    }

    /// T73 — a `(total, page)` snapshot of the activity log for
    /// `/System/ActivityLog/Entries`, applying `start_index` + `limit` over the
    /// newest-first buffer.
    pub fn activity_entries(
        &self,
        start_index: usize,
        limit: usize,
    ) -> (usize, Vec<serde_json::Value>) {
        match self.activity_log.lock() {
            Ok(log) => {
                let total = log.len();
                let page = log.iter().skip(start_index).take(limit).cloned().collect();
                (total, page)
            }
            Err(_) => (0, Vec::new()),
        }
    }

    /// Seconds since the last live-segment request (saturating; large when
    /// nobody has streamed recently). The backfill uses this as its
    /// yield-to-playback gate.
    pub fn seconds_since_playback(&self) -> i64 {
        unix_now_secs()
            .saturating_sub(
                self.playback_activity
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
            .max(0)
    }

    /// Construct with a fresh random `server_id`. Reserved for tests that
    /// don't care about identity persistence — production callers should
    /// use [`AppState::load`] so jellyfin clients don't re-pair across
    /// restarts (T35).
    pub fn new(stores: Stores, server_name: String) -> Self {
        let auth = BuiltinAuth::new(stores.clone());
        let sessions = SessionRegistry::spawn();
        let transcode_sessions = TranscodeSessionRegistry::spawn(stores.clone());
        let play_holds = Arc::new(crate::services::playback::PlayHolds::new(stores.clone()));
        let (bus, _) = broadcast::channel(256);
        Self {
            stores,
            auth,
            sessions,
            transcode_sessions,
            images: None,
            hls: None,
            integrity_memo: None,
            integrity_sweep: None,
            integrity_deep: None,
            subtitle_styling: None,
            subtitle_check: None,
            subtitle_corrections: Default::default(),
            transcode_scheduler: None,
            remote: None,
            remote_cache: None,
            encode_capabilities: std::sync::Arc::new(Default::default()),
            hw_encode_session_budget: 0,
            trickplay: None,
            subtitles: None,
            books: None,
            trickplay_widths: Vec::new(),
            trickplay_interval_ms: 10_000,
            trickplay_priority: None,
            live_tv: None,
            media_roots: Vec::new(),
            library_set: Arc::new(std::sync::RwLock::new(Vec::new())),
            log_dir: None,
            client_reports: None,
            storage_folders: StorageFolders::default(),
            quick_connect: crate::quick_connect::QuickConnectRegistry::spawn(),
            server_id: Uuid::new_v4().simple().to_string(),
            image_tag_key: fresh_image_tag_key(),
            image_tags_enforced: false,
            copy_surface: None,
            server_name,
            version: env!("CARGO_PKG_VERSION"),
            bus,
            events: Arc::default(),
            cast_directory: None,
            cast: crate::cast_service::CastRuntime::inert(),
            sync: crate::group_ops::SyncRuntime::default(),
            segment_opts_hints: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            prefetch_tasks: crate::prefetch_registry::PrefetchRegistry::new(),
            session_starts: crate::session_start::SessionStarts::new(),
            segment_refetches: crate::session_start::SegmentRefetches::new(),
            played_threshold_pct: 90,
            min_resume: crate::services::play_state::MinResume::OFF,
            dlna_enabled: false,
            progress_writes: Arc::new(crate::progress_writes::ProgressCoalescer::new(
                std::time::Duration::from_secs(crate::progress_writes::DEFAULT_INTERVAL_SECS),
            )),
            pending_releases: Arc::new(crate::pending_release::PendingReleases::new(
                crate::pending_release::DEFAULT_RELEASE_GRACE,
            )),
            play_holds,
            user_defaults: Default::default(),
            remote_default_bitrate_bps: 0,
            enforce_video_range: false,
            scan_rate_limit_ms: 0,
            series_identity_repair: pharos_scanner::series_split::RepairMode::DryRun,
            scan_probe_concurrency: 0,
            ffmpeg: default_ffmpeg_backend(),
            portraits: Arc::new(crate::portrait::HttpPortraits::new()),
            person_details: None,
            synth_image_ids: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            artwork_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            synth_image_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            synth_image_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            synth_image_warm: Arc::new(tokio::sync::Mutex::new(None)),
            user_data_writes: Default::default(),
            playback_activity: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            bg_io: Arc::new(tokio::sync::Semaphore::new(BG_IO_MAX)),
            scan_tasks: Arc::new(crate::scan_tasks::ScanTasks::new()),
            lyrics: Default::default(),
            is_bg_leader: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            library_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            item_list_cache: Arc::new(crate::item_list_cache::ItemListCache::new()),
            synth_parents: Arc::new(std::sync::Mutex::new(None)),
            synth_parents_build: Arc::new(tokio::sync::Mutex::new(())),
            activity_log: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            next_activity_id: Arc::new(std::sync::atomic::AtomicI64::new(1)),
            waveform: Default::default(),
            parental_ratings: crate::parental::ParentalRatingMap::us_default(),
            tmdb_api_key: None,
            tvdb_api_key: None,
            opensubtitles: None,
            metadata_config: crate::config::MetadataConfig::default(),
            login_throttle: crate::auth::LoginThrottle::default().with_per_ip(false),
            reader_throttle: crate::auth::LoginThrottle::default().with_per_ip(false),
            reader_passwords: crate::services::reader_password::VerifiedCache::new(),
            revocations: Default::default(),
            session_slots: Default::default(),
            guest_passes: Default::default(),
            trusted_proxies: crate::client_ip::TrustedProxies::default(),
        }
    }

    /// Builder: attach the cast runtime (TV reachability + service slot).
    pub fn with_cast_runtime(mut self, cast: crate::cast_service::CastRuntime) -> Self {
        self.cast = cast;
        self
    }

    /// TV name -> reachable at the last probe, for the virtual-session projection.
    pub fn reachable_tvs(&self) -> crate::cast_service::Reachability {
        self.cast.reachable_tvs()
    }

    /// Builder: attach the log-files directory the
    /// `/System/Logs` admin endpoint surfaces.
    pub fn with_log_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.log_dir = dir;
        self
    }

    /// Builder: attach the store "Report a problem" documents are kept in.
    pub fn with_client_reports(
        mut self,
        store: Option<crate::client_reports::ReportStore>,
    ) -> Self {
        self.client_reports = store;
        self
    }

    /// Builder: set the directories the dashboard storage panel reports
    /// disk usage for (`GET /System/Info/Storage`).
    pub fn with_storage_folders(mut self, folders: StorageFolders) -> Self {
        self.storage_folders = folders;
        self
    }

    /// Resolve the active `(server_name, login_disclaimer, custom_css)`
    /// triple. Reads `runtime_config` once per call; the override wins
    /// over the toml-supplied defaults. Returns `None` for fields with
    /// no override so callers can fall through to their own defaults.
    pub async fn effective_branding(&self) -> pharos_store_sqlx::RuntimeConfig {
        self.stores.load_runtime_config().await.unwrap_or_default()
    }

    /// Construct from a store, reading or initialising the persistent
    /// `server_id` from `system_identity`. Same id returned across
    /// restarts.
    pub async fn load(
        stores: Stores,
        server_name: String,
    ) -> Result<Self, pharos_store_sqlx::StoreError> {
        let server_id = stores.load_or_create_server_id().await?;
        let image_tag_key = load_image_tag_key(&stores).await?;
        let auth = BuiltinAuth::new(stores.clone());
        let sessions = SessionRegistry::spawn();
        let transcode_sessions = TranscodeSessionRegistry::spawn(stores.clone());
        let play_holds = Arc::new(crate::services::playback::PlayHolds::new(stores.clone()));
        let (bus, _) = broadcast::channel(256);
        Ok(Self {
            stores,
            auth,
            sessions,
            transcode_sessions,
            images: None,
            hls: None,
            integrity_memo: None,
            integrity_sweep: None,
            integrity_deep: None,
            subtitle_styling: None,
            subtitle_check: None,
            subtitle_corrections: Default::default(),
            transcode_scheduler: None,
            remote: None,
            remote_cache: None,
            encode_capabilities: std::sync::Arc::new(Default::default()),
            hw_encode_session_budget: 0,
            trickplay: None,
            subtitles: None,
            books: None,
            trickplay_widths: Vec::new(),
            trickplay_interval_ms: 10_000,
            trickplay_priority: None,
            live_tv: None,
            media_roots: Vec::new(),
            library_set: Arc::new(std::sync::RwLock::new(Vec::new())),
            log_dir: None,
            client_reports: None,
            storage_folders: StorageFolders::default(),
            quick_connect: crate::quick_connect::QuickConnectRegistry::spawn(),
            server_id,
            image_tag_key,
            image_tags_enforced: false,
            copy_surface: None,
            server_name,
            version: env!("CARGO_PKG_VERSION"),
            bus,
            events: Arc::default(),
            cast_directory: None,
            cast: crate::cast_service::CastRuntime::inert(),
            sync: crate::group_ops::SyncRuntime::default(),
            segment_opts_hints: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            prefetch_tasks: crate::prefetch_registry::PrefetchRegistry::new(),
            session_starts: crate::session_start::SessionStarts::new(),
            segment_refetches: crate::session_start::SegmentRefetches::new(),
            played_threshold_pct: 90,
            min_resume: crate::services::play_state::MinResume::OFF,
            dlna_enabled: false,
            progress_writes: Arc::new(crate::progress_writes::ProgressCoalescer::new(
                std::time::Duration::from_secs(crate::progress_writes::DEFAULT_INTERVAL_SECS),
            )),
            pending_releases: Arc::new(crate::pending_release::PendingReleases::new(
                crate::pending_release::DEFAULT_RELEASE_GRACE,
            )),
            play_holds,
            user_defaults: Default::default(),
            remote_default_bitrate_bps: 0,
            enforce_video_range: false,
            scan_rate_limit_ms: 0,
            series_identity_repair: pharos_scanner::series_split::RepairMode::DryRun,
            scan_probe_concurrency: 0,
            ffmpeg: default_ffmpeg_backend(),
            portraits: Arc::new(crate::portrait::HttpPortraits::new()),
            person_details: None,
            synth_image_ids: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            artwork_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            synth_image_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            synth_image_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            synth_image_warm: Arc::new(tokio::sync::Mutex::new(None)),
            user_data_writes: Default::default(),
            playback_activity: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            bg_io: Arc::new(tokio::sync::Semaphore::new(BG_IO_MAX)),
            scan_tasks: Arc::new(crate::scan_tasks::ScanTasks::new()),
            lyrics: Default::default(),
            is_bg_leader: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            library_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            item_list_cache: Arc::new(crate::item_list_cache::ItemListCache::new()),
            synth_parents: Arc::new(std::sync::Mutex::new(None)),
            synth_parents_build: Arc::new(tokio::sync::Mutex::new(())),
            activity_log: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            next_activity_id: Arc::new(std::sync::atomic::AtomicI64::new(1)),
            waveform: Default::default(),
            parental_ratings: crate::parental::ParentalRatingMap::us_default(),
            tmdb_api_key: None,
            tvdb_api_key: None,
            opensubtitles: None,
            metadata_config: crate::config::MetadataConfig::default(),
            login_throttle: crate::auth::LoginThrottle::default().with_per_ip(false),
            reader_throttle: crate::auth::LoginThrottle::default().with_per_ip(false),
            reader_passwords: crate::services::reader_password::VerifiedCache::new(),
            revocations: Default::default(),
            session_slots: Default::default(),
            guest_passes: Default::default(),
            trusted_proxies: crate::client_ip::TrustedProxies::default(),
        })
    }

    /// P36 builder — apply the configured played-threshold,
    /// clamping to `[50, 100]` so a misconfigured 0 doesn't
    /// flip every play to played=true and a 250 doesn't make
    /// played unreachable.
    /// Attach the resolved server encode capabilities (built at boot from the
    /// trial-confirmed hardware families + this ffmpeg build's software
    /// encoders). The negotiator reads it to pick a hardware-encodable target.
    pub fn with_encode_capabilities(
        mut self,
        caps: std::sync::Arc<pharos_transcode::ServerEncodeCapabilities>,
    ) -> Self {
        self.encode_capabilities = caps;
        self
    }

    /// Set the trial-confirmed hardware encode-session budget (0 = CPU-only).
    /// The HLS segment prefetch depth scales on this instead of the CPU thread
    /// count so a capable GPU warms a deeper buffer.
    pub fn with_hw_encode_session_budget(mut self, budget: usize) -> Self {
        self.hw_encode_session_budget = budget;
        self
    }

    /// Enforce `VideoRangeType` conditions. See `enforce_video_range`.
    pub fn with_enforce_video_range(mut self, enforce: bool) -> Self {
        self.enforce_video_range = enforce;
        self
    }

    /// Set the remote-client default transcode ceiling (bps). `0` disables
    /// remote capping. See `remote_default_bitrate_bps`.
    pub fn with_remote_default_bitrate_bps(mut self, bps: u64) -> Self {
        self.remote_default_bitrate_bps = bps;
        self
    }

    pub fn with_progress_persist_interval(mut self, interval: std::time::Duration) -> Self {
        self.progress_writes = Arc::new(crate::progress_writes::ProgressCoalescer::new(interval));
        self
    }

    /// How long a released native grant waits for its player to come back.
    pub fn with_release_grace(mut self, grace: std::time::Duration) -> Self {
        self.pending_releases = Arc::new(crate::pending_release::PendingReleases::new(grace));
        self
    }

    pub fn with_dlna_enabled(mut self, enabled: bool) -> Self {
        self.dlna_enabled = enabled;
        self
    }

    pub fn with_played_threshold_pct(mut self, pct: u32) -> Self {
        self.played_threshold_pct = pct.clamp(50, 100);
        self
    }

    /// Clamped so a typo can neither keep every touch nor drop most of a film.
    pub fn with_min_resume(mut self, pct: u32, secs: u32) -> Self {
        if pct > MIN_RESUME_PCT_MAX || secs > MIN_RESUME_SECS_MAX {
            tracing::warn!(
                pct,
                secs,
                max_pct = MIN_RESUME_PCT_MAX,
                max_secs = MIN_RESUME_SECS_MAX,
                "[server].min_resume_pct or min_resume_secs is over its cap; using the cap"
            );
        }
        self.min_resume = crate::services::play_state::MinResume {
            pct: pct.min(MIN_RESUME_PCT_MAX),
            secs: secs.min(MIN_RESUME_SECS_MAX),
        };
        self
    }

    /// The track preferences newly created users start with
    /// (`[user_defaults]`).
    pub fn with_user_defaults(mut self, defaults: crate::config::UserDefaultsConfig) -> Self {
        self.user_defaults = defaults;
        self
    }

    /// T11 builder — attach the TMDB/TVDB API keys the manual Identify
    /// endpoints build a one-off enricher from. Mirrors `cfg.tmdb.api_key`
    /// / `cfg.tvdb.api_key`; a blank string counts as unset (same rule as
    /// `Config::apply_env`'s secret-injection path).
    pub fn with_metadata_provider_keys(
        mut self,
        tmdb_api_key: Option<String>,
        tvdb_api_key: Option<String>,
    ) -> Self {
        self.tmdb_api_key = tmdb_api_key.filter(|k| !k.is_empty());
        self.tvdb_api_key = tvdb_api_key.filter(|k| !k.is_empty());
        self
    }

    /// Apply `[server].login_throttle` and `[server].trusted_proxies`. With no
    /// trusted proxies the per-address limit is off: behind an unlisted
    /// ingress every client would share one address.
    pub fn with_login_throttle(
        mut self,
        policy: crate::config::LoginThrottleConfig,
        trusted_proxies: crate::client_ip::TrustedProxies,
    ) -> Self {
        self.login_throttle =
            crate::auth::LoginThrottle::new(policy).with_per_ip(!trusted_proxies.is_empty());
        self.reader_throttle =
            crate::auth::LoginThrottle::new(policy).with_per_ip(!trusted_proxies.is_empty());
        self.trusted_proxies = trusted_proxies;
        self
    }

    /// T11 builder — attach the online-enrichment tunables (`[metadata]`)
    /// so the manual apply endpoint's immediate re-enrich shares the
    /// configured refresh knobs instead of silently defaulting.
    pub fn with_metadata_config(mut self, cfg: crate::config::MetadataConfig) -> Self {
        self.metadata_config = cfg;
        self
    }

    /// Attach the lyrics finder, carrying the online provider when
    /// `[lyrics].online` is on.
    pub fn with_lyrics(mut self, finder: crate::services::lyrics::LyricsFinder) -> Self {
        self.lyrics = Arc::new(finder);
        self
    }

    /// P43 builder — apply the configured per-probe rate-limit for
    /// background library refresh. Capped at 5 seconds so a typo
    /// can't make a refresh run effectively forever.
    /// Spec 033 builder — whether background scans write the series split.
    pub fn with_series_identity_repair(
        mut self,
        mode: pharos_scanner::series_split::RepairMode,
    ) -> Self {
        self.series_identity_repair = mode;
        self
    }

    pub fn with_scan_rate_limit_ms(mut self, ms: u64) -> Self {
        self.scan_rate_limit_ms = ms.min(5_000);
        self
    }

    /// #11 builder — probe fan-out cap for background refresh spawns. 0 keeps
    /// the scanner default; capped at the scanner's ceiling.
    pub fn with_scan_probe_concurrency(mut self, degree: usize) -> Self {
        self.scan_probe_concurrency = degree.min(8);
        self
    }

    /// P48 builder — install a custom `FfmpegBackend`. Tests use
    /// this to short-circuit real ffmpeg invocations entirely;
    /// production wiring picks `SpawnBackend` or `LibBackend` via
    /// the `pharos-transcode` cargo features.
    pub fn with_ffmpeg_backend(mut self, backend: Arc<dyn FfmpegBackend>) -> Self {
        self.ffmpeg = backend;
        self
    }

    /// Install the [`crate::portrait::PortraitSource`] the person image
    /// route passes provider portraits through from.
    pub fn with_portrait_source(
        mut self,
        source: Arc<dyn crate::portrait::PortraitSource>,
    ) -> Self {
        self.portraits = source;
        self
    }

    /// Install the [`crate::person_details::PersonDetailsSource`] a person's
    /// page asks for their biography and external ids.
    pub fn with_person_details_source(
        mut self,
        source: Arc<dyn crate::person_details::PersonDetailsSource>,
    ) -> Self {
        self.person_details = Some(source);
        self
    }

    pub fn with_image_cache(mut self, cache: ImageCache) -> Self {
        self.images = Some(cache);
        self
    }

    pub fn with_hls_cache(mut self, cache: HlsSegmentCache) -> Self {
        self.hls = Some(cache);
        self
    }

    pub fn with_transcode_scheduler(
        mut self,
        sched: pharos_transcode::scheduler::TranscodeScheduler,
    ) -> Self {
        self.transcode_scheduler = Some(sched);
        self
    }

    /// 008 — attach the URL-backed source resolver. Absent unless
    /// `[remote].enabled`, and its absence is what makes a remote item
    /// unplayable with a message that names the reason.
    /// 008 — attach the byte-range source cache and the loopback port serving
    /// it. Without this a remote item still plays; every segment just reaches
    /// the CDN itself.
    pub fn with_remote_cache(
        mut self,
        cache: std::sync::Arc<crate::remote::source_cache::SourceCache>,
        port: u16,
    ) -> Self {
        self.remote_cache = Some((cache, port));
        self
    }

    pub fn with_remote_resolver(
        mut self,
        resolver: std::sync::Arc<crate::remote::ResolverCache>,
    ) -> Self {
        self.remote = Some(resolver);
        self
    }

    pub fn with_trickplay_cache(mut self, cache: TrickplayCache) -> Self {
        self.trickplay = Some(cache);
        self
    }

    pub fn with_subtitle_corrections(mut self, policy: crate::subtitle_correction::Policy) -> Self {
        self.subtitle_corrections = policy;
        self
    }

    pub fn with_subtitle_check(mut self, queue: crate::subtitle_styling::OnDemand) -> Self {
        self.subtitle_check = Some(queue);
        self
    }

    pub fn with_subtitle_styling(mut self, queue: crate::subtitle_styling::OnDemand) -> Self {
        self.subtitle_styling = Some(queue);
        self
    }

    pub fn with_integrity_memo(
        mut self,
        memo: std::sync::Arc<crate::integrity_memo::IntegrityMemo>,
    ) -> Self {
        self.integrity_memo = Some(memo);
        self
    }

    pub fn with_integrity_deep(
        mut self,
        deep: std::sync::Arc<crate::integrity_deep::DeepChecks>,
    ) -> Self {
        self.integrity_deep = Some(deep);
        self
    }

    pub fn with_integrity_sweep(
        mut self,
        sweep: std::sync::Arc<crate::integrity_sweep::IntegritySweep>,
    ) -> Self {
        self.integrity_sweep = Some(sweep);
        self
    }

    /// Spec 030: attach the OpenSubtitles feature (a provider, its storage
    /// root and quota gate).
    pub fn with_opensubtitles(mut self, os: crate::opensubtitles::OpenSubtitles) -> Self {
        crate::opensubtitles::store::install_root(&os.root);
        self.opensubtitles = Some(os);
        self
    }

    pub fn with_subtitle_cache(mut self, cache: SubtitleCache) -> Self {
        self.subtitles = Some(cache);
        self
    }

    pub fn with_book_cache(mut self, cache: crate::book_convert::ConvertedBookCache) -> Self {
        self.books = Some(cache);
        self
    }

    pub fn with_trickplay_layout(mut self, widths: Vec<u32>, interval_ms: u32) -> Self {
        self.trickplay_widths = widths;
        self.trickplay_interval_ms = interval_ms.max(1_000);
        self
    }

    /// The configured trickplay widths that ACTUALLY have tiles on disk for
    /// `media_id` (B35). Empty when trickplay is disabled or nothing is
    /// generated yet — `with_trickplay` then omits the DTO field, so clients
    /// never render an empty scrub-preview box for tiles that 404.
    pub fn generated_trickplay_widths(&self, media_id: u64) -> Vec<u32> {
        match &self.trickplay {
            Some(cache) => cache.generated_widths(media_id, &self.trickplay_widths),
            None => Vec::new(),
        }
    }

    pub fn with_trickplay_priority(mut self, tx: crate::trickplay_backfill::PriorityTx) -> Self {
        self.trickplay_priority = Some(tx);
        self
    }

    pub fn with_live_tv(mut self, backend: M3uXmltvBackend) -> Self {
        self.live_tv = Some(backend);
        self
    }

    pub fn with_media_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.media_roots = roots;
        self
    }

    /// LIB-C1 builder — install the typed libraries reconciled from
    /// config. When set, `/Library/VirtualFolders` + `/Library/MediaFolders`
    /// and the view list advertise these (with per-kind CollectionType)
    /// instead of synthesising `mixed` libraries from `media_roots`.
    pub fn with_libraries(self, libraries: Vec<pharos_core::Library>) -> Self {
        self.set_libraries(libraries);
        self
    }

    /// Read snapshot of the typed libraries. Poison-safe (a panicked writer
    /// leaves the data intact; we read through the poison rather than
    /// propagating a panic into request handling).
    pub fn libraries(&self) -> std::sync::RwLockReadGuard<'_, Vec<pharos_core::Library>> {
        self.library_set
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The libraries' roots, under which a video is a course lesson when
    /// the innermost library holding it is a Books library (ADR-0126).
    pub fn course_roots(&self) -> pharos_scanner::course::CourseRoots {
        pharos_scanner::course::CourseRoots::new(self.libraries().iter().map(|l| {
            (
                std::path::PathBuf::from(&l.root_path),
                l.kind == pharos_core::LibraryKind::Books,
            )
        }))
    }

    /// ADR-0132 — whether `item` is an audiobook's track: a song whose
    /// innermost library is a Books library.
    pub fn is_audiobook(&self, item: &pharos_core::MediaItem) -> bool {
        item.kind == pharos_core::MediaKind::Audio
            && self.course_roots().root_of(&item.path).is_some()
    }

    /// Replace the typed-library set at runtime (dashboard Add/Remove).
    pub fn set_libraries(&self, libraries: Vec<pharos_core::Library>) {
        *self
            .library_set
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = libraries;
    }

    /// Fire a `LibraryChanged` event to every connected `/socket`.
    /// No-op when there are zero subscribers (broadcast::send returns
    /// Err but we don't care).
    pub fn notify_library_changed(&self) {
        self.library_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self.bus.send(SocketBroadcast::LibraryChanged {
            added: Vec::new(),
            removed: Vec::new(),
        });
    }

    /// What the item list cache is keyed on: the library generation and the
    /// artwork epoch. Artwork counts too: `has_primary_art` picks synth
    /// poster representatives, and the backfill records art without a rescan.
    pub fn list_generation(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering;
        (
            self.library_generation.load(Ordering::Relaxed),
            self.artwork_epoch.load(Ordering::Relaxed),
        )
    }

    /// Full `media_items` list, cached (see `item_list_cache`). Callers that
    /// only read/filter the list (home-screen rows, synth Series/Season
    /// resolution) should use this instead of `stores.list()`. Returns an
    /// `Arc` so the large Vec is shared, not cloned, across concurrent readers.
    /// After a library change or the age backstop the previous list is
    /// returned immediately while one background task refreshes it; use
    /// [`Self::list_items_fresh`] when a stale list would be wrong.
    pub async fn list_items_cached(
        &self,
    ) -> Result<Arc<Vec<pharos_core::MediaItem>>, pharos_core::DomainError> {
        let (lib, art) = (
            Arc::clone(&self.library_generation),
            Arc::clone(&self.artwork_epoch),
        );
        self.item_list_cache
            .get(&self.stores, move || {
                use std::sync::atomic::Ordering;
                (lib.load(Ordering::Relaxed), art.load(Ordering::Relaxed))
            })
            .await
    }

    /// Like [`Self::list_items_cached`] but never stale: waits for a load when
    /// the cached list predates the current generation. For a caller that
    /// just observed a library change and must see it.
    pub async fn list_items_fresh(
        &self,
    ) -> Result<Arc<Vec<pharos_core::MediaItem>>, pharos_core::DomainError> {
        self.item_list_cache
            .get_fresh(&self.stores, self.list_generation())
            .await
    }

    /// LIB-A4 — fire a `LibraryChanged` event carrying the item-id deltas
    /// from a scan so connected `/socket` clients can surgically refresh
    /// (ItemsAdded / ItemsRemoved) rather than invalidating their whole
    /// cache. `added` / `removed` are the [`pharos_core::MediaId`]s the
    /// scan produced, rendered as the decimal strings clients use as
    /// Jellyfin item ids. No-op when there are zero subscribers.
    pub fn notify_library_delta(
        &self,
        added: &[pharos_core::MediaId],
        removed: &[pharos_core::MediaId],
    ) {
        self.library_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self.bus.send(SocketBroadcast::LibraryChanged {
            added: added.iter().map(|id| id.to_string()).collect(),
            removed: removed.iter().map(|id| id.to_string()).collect(),
        });
    }

    /// T87 — record the transcode options a play session last used for a
    /// segment, for SyncPlay seek prewarming.
    pub fn note_segment_opts(
        &self,
        play_session_id: &str,
        media_id: u64,
        edition: Option<&str>,
        opts: &SegmentOpts,
    ) {
        if let Ok(mut m) = self.segment_opts_hints.lock() {
            // Sanity cap: play sessions number in the tens; a runaway caller
            // must not grow this unbounded.
            if m.len() > 512 {
                m.clear();
            }
            m.insert(
                play_session_id.to_string(),
                SegmentOptsHint {
                    media_id,
                    edition: edition.map(str::to_owned),
                    opts: opts.clone(),
                },
            );
        }
    }

    /// T87 — every recorded (play-session, options) pair currently pointing
    /// at `media_id`.
    ///
    /// Returns the play-session id alongside the options rather than dropping
    /// it. The caller warms segments for a specific member of a SyncPlay group,
    /// and the scheduler ranks speculative work by how far ahead of a stream's
    /// playhead it sits — work submitted with no stream sorts last forever, so
    /// discarding the key here would put the segments a whole group is about to
    /// need at the back of the queue.
    pub fn segment_opts_for_media(&self, media_id: u64) -> Vec<(String, SegmentOptsHint)> {
        self.segment_opts_hints
            .lock()
            .map(|m| {
                m.iter()
                    .filter(|(_, h)| h.media_id == media_id)
                    .map(|(psid, h)| (psid.clone(), h.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Fire a `UserDataChanged` event scoped to one user, carrying the
    /// full serialized `UserItemDataDto` for each changed item (B36).
    /// jellyfin-web needs `ItemId` (32-hex), `Key`, `Played`,
    /// `IsFavorite`, `PlayedPercentage` … to patch its UI in place.
    pub fn notify_user_data_changed(&self, user_id: &str, entries: Vec<serde_json::Value>) {
        let _ = self.bus.send(SocketBroadcast::UserDataChanged {
            user_id: user_id.to_string(),
            entries,
        });
    }

    /// Fire a `SessionCommand` event for one target session.
    /// Receivers ignore commands not addressed to them.
    pub fn notify_session_command(
        &self,
        session_id: &str,
        controlling_user_id: &str,
        command: &str,
        arg: serde_json::Value,
    ) {
        let _ = self.bus.send(SocketBroadcast::SessionCommand {
            session_id: session_id.to_string(),
            controlling_user_id: controlling_user_id.to_string(),
            command: command.to_string(),
            arg,
        });
    }

    /// Send a `DeviceCommand` to the socket registered under `device_key`.
    pub fn notify_device_command(
        &self,
        device_key: &str,
        controlling_user_id: &str,
        command: &str,
        arg: serde_json::Value,
    ) {
        let _ = self.bus.send(SocketBroadcast::DeviceCommand {
            device_key: device_key.to_string(),
            controlling_user_id: controlling_user_id.to_string(),
            command: command.to_string(),
            arg,
        });
    }

    /// P10 — fan out a `PlaybackProgress` event so connected `/socket`
    /// subscribers can update their Currently Watching UI without
    /// polling. Fired from `/Sessions/Playing/Progress`.
    pub fn notify_playback_progress(
        &self,
        session_id: &str,
        user_id: &str,
        item_id: &str,
        item_kind: Option<pharos_core::MediaKind>,
        position_ticks: u64,
        is_paused: bool,
    ) {
        let _ = self.bus.send(SocketBroadcast::PlaybackProgress {
            session_id: session_id.to_string(),
            user_id: user_id.to_string(),
            item_id: item_id.to_string(),
            item_kind,
            position_ticks,
            is_paused,
        });
    }

    /// Fan out a `ScanProgress` event for the whole library scan, which the
    /// native events turn into the `refresh-library` task. `progress` is
    /// `0.0..=100.0`; `end` is set once per pass, when it finishes.
    pub fn notify_scan_progress(
        &self,
        progress: f64,
        end: Option<(crate::scan_tasks::ScanOutcome, crate::scan_tasks::ScanTally)>,
    ) {
        let _ = self
            .bus
            .send(SocketBroadcast::ScanProgress { progress, end });
    }

    /// Fan out a `RefreshProgress` event for a library/collection item so
    /// jellyfin-web's library-card refresh indicator fills as a scan runs.
    /// `item_id` is the library's wire id; `progress` is `0.0..=100.0`.
    pub fn notify_refresh_progress(&self, item_id: &str, progress: f64) {
        let _ = self.bus.send(SocketBroadcast::RefreshProgress {
            item_id: item_id.to_string(),
            progress,
        });
    }
}

/// P48 — produce the compile-time-selected default backend. The
/// feature flags on `pharos-transcode` are mutually exclusive at
/// link time (build script enforces); pick whichever feature is
/// enabled. Tests + main both share this path so swap behaviour
/// stays consistent.
fn default_ffmpeg_backend() -> Arc<dyn FfmpegBackend> {
    #[cfg(feature = "ffmpeg-lib")]
    {
        Arc::new(pharos_transcode::LibBackend::new())
    }
    #[cfg(not(feature = "ffmpeg-lib"))]
    {
        Arc::new(pharos_transcode::SpawnBackend::new())
    }
}

/// Process-wide "we are draining" flag (B26). Set on SIGTERM/SIGINT (the
/// rolling-deploy drain) so teardown paths can tell "the CLIENT went away"
/// (dismantle its membership) from "WE are going away" (leave every
/// membership + the persisted group snapshot intact for the next process to
/// recover). Without this, the graceful drain closed every /socket, the
/// reconnect-grace teardown removed every member, the emptied group deleted
/// its own snapshot — and B24's restart recovery had nothing to recover.
static SHUTTING_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set (separately from `SHUTTING_DOWN`) only AFTER readiness has gone 503 and
/// the drain grace has elapsed — i.e. once the pod has left the Service
/// endpoints. Gates the `/socket` close so a client's reconnect lands on the
/// already-Ready new pod, never back on this draining one.
static SOCKETS_DRAINING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Woken by `drain_sockets` so long-lived `/socket` pumps close at once instead
/// of on their next 30 s keep-alive tick. A live socket parks on
/// `shutdown_signal().notified()`; the `sockets_draining()` poll at the top of
/// the pump catches a signal that fired between selects.
static SHUTDOWN_NOTIFY: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Mark the process as draining: `/readyz` goes 503 and socket teardown paths
/// preserve SyncPlay membership (B26). Does NOT yet close sockets — that waits
/// for [`drain_sockets`] after the LB has drained.
pub fn begin_shutdown() {
    SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// True once SIGTERM/SIGINT has been observed.
pub fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst)
}

/// Close every `/socket` pump — called AFTER readiness has flipped to 503 and
/// the drain grace has let the LB pull this pod from the Service, so the
/// clients' reconnects land on the already-Ready new pod. Membership is still
/// preserved (`is_shutting_down()` stays true through teardown, B26).
pub fn drain_sockets() {
    SOCKETS_DRAINING.store(true, std::sync::atomic::Ordering::SeqCst);
    SHUTDOWN_NOTIFY.notify_waiters();
}

/// True once [`drain_sockets`] has fired — the `/socket` pump's close gate.
pub fn sockets_draining() -> bool {
    SOCKETS_DRAINING.load(std::sync::atomic::Ordering::SeqCst)
}

/// The socket-drain wake-up. A `/socket` pump selects on `.notified()` to close
/// promptly (the client reconnects to the already-Ready new pod).
pub fn shutdown_signal() -> &'static tokio::sync::Notify {
    &SHUTDOWN_NOTIFY
}

/// Name of the persisted image-tag key in `server_secrets` (ADR-0073).
const IMAGE_TAG_KEY_SECRET: &str = "image_tag_key";

/// 32 bytes from the OS RNG. On the (never observed) failure of the RNG the
/// key is derived from a v4 UUID pair, which is itself OS-random.
fn fresh_image_tag_key() -> pharos_jellyfin_api::image_tag_sig::ImageTagKey {
    let mut bytes = [0u8; pharos_jellyfin_api::image_tag_sig::ImageTagKey::LEN];
    if getrandom::fill(&mut bytes).is_err() {
        bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    }
    pharos_jellyfin_api::image_tag_sig::ImageTagKey::from_array(bytes)
}

/// Read the persisted image-tag key, creating it on first boot. A stored
/// value of the wrong length is a corrupt row: refuse to start rather than
/// silently rotate the key, which would invalidate every cached tag.
async fn load_image_tag_key(
    stores: &Stores,
) -> Result<pharos_jellyfin_api::image_tag_sig::ImageTagKey, pharos_store_sqlx::StoreError> {
    use pharos_jellyfin_api::image_tag_sig::ImageTagKey;
    let fresh = fresh_image_tag_key();
    let fresh_bytes = fresh.to_bytes();
    let stored = stores
        .load_or_create_secret(IMAGE_TAG_KEY_SECRET, &fresh_bytes)
        .await?;
    ImageTagKey::from_bytes(&stored).ok_or_else(|| {
        pharos_store_sqlx::StoreError::Parse(format!(
            "server_secrets.{IMAGE_TAG_KEY_SECRET} holds {} bytes, want {}",
            stored.len(),
            ImageTagKey::LEN
        ))
    })
}

/// Largest `[server].min_resume_pct`: past it the minimum eats a real part of a film.
const MIN_RESUME_PCT_MAX: u32 = 10;
/// Largest `[server].min_resume_secs`: ten minutes.
const MIN_RESUME_SECS_MAX: u32 = 600;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod shutdown_tests {
    // The process-global drain flags: each test runs in its own process under
    // nextest, so mutating them is isolated. This pins the ORDERING contract
    // that makes the #1 fast-reconnect safe — closing sockets before the LB
    // drain would bounce reconnects back onto the dying pod.
    use super::*;

    #[test]
    fn activity_log_entry_serializes_to_the_former_literal() {
        let dto = ActivityLogEntryDto {
            date: "2026-11-07T00:00:00Z".into(),
            id: 3,
            name: "alice signed in",
            severity: "Information",
            short_overview: Some("from web"),
            kind: "SessionStarted",
            user_id: "8f0c2a1e5b6d4c3a9e7f1a2b3c4d5e6f",
        };
        let got = serde_json::to_value(&dto).unwrap();
        assert_eq!(
            got,
            serde_json::json!({
                "Id": 3,
                "Name": "alice signed in",
                "Type": "SessionStarted",
                "Date": "2026-11-07T00:00:00Z",
                "UserId": "8f0c2a1e5b6d4c3a9e7f1a2b3c4d5e6f",
                "Severity": "Information",
                "ShortOverview": "from web",
            })
        );
        // Byte-identical to the Value form (sorted keys) the log stores.
        assert_eq!(
            serde_json::to_string(&dto).unwrap(),
            serde_json::to_string(&got).unwrap()
        );
    }

    #[test]
    fn a_user_less_activity_entry_serializes_the_nil_guid_not_null() {
        // Jellyfin's Guid.Empty; kotlin's non-null UUID rejects null.
        assert_eq!(
            activity_user_id(None),
            "00000000-0000-0000-0000-000000000000"
        );
        assert_eq!(activity_user_id(Some("abc")), "abc");
        let dto = ActivityLogEntryDto {
            date: "2026-11-07T00:00:00Z".into(),
            id: 4,
            name: "pharos started",
            severity: "Information",
            short_overview: None,
            kind: "ServerStarted",
            user_id: activity_user_id(None),
        };
        let got = serde_json::to_value(&dto).unwrap();
        assert_eq!(
            got["UserId"],
            serde_json::json!("00000000-0000-0000-0000-000000000000")
        );
        assert_eq!(got["ShortOverview"], serde_json::Value::Null);
    }

    #[test]
    fn begin_shutdown_flips_readiness_but_leaves_sockets_open_until_drain() {
        assert!(!is_shutting_down());
        assert!(!sockets_draining());

        begin_shutdown();
        assert!(is_shutting_down(), "readiness must go 503 at SIGTERM");
        assert!(
            !sockets_draining(),
            "sockets must stay open through the LB drain grace — closing now \
             would bounce the reconnect back onto this draining pod"
        );

        drain_sockets();
        assert!(
            sockets_draining(),
            "sockets close only after the grace, once the LB has dropped this pod"
        );
    }

    #[tokio::test]
    async fn drain_sockets_wakes_a_parked_socket_pump() {
        // A pump parked on `notified()` must wake the instant `drain_sockets`
        // fires, not on its 30 s keep-alive tick.
        let waiter = tokio::spawn(async { shutdown_signal().notified().await });
        // Yield so the waiter is registered before we notify.
        tokio::task::yield_now().await;
        drain_sockets();
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("notified() must resolve promptly after drain_sockets")
            .expect("waiter task joined");
    }
}
