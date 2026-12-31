//! Videos downloaded for watching with no signal (spec 048, ADR 0143).
//!
//! Shared by every app that plays video: the web app stores the bytes in
//! Cache Storage (`kept_video_web.rs`), the phone app under its files dir.
//! Both sit behind the [`VideoStore`] port, so the Download control, the
//! Downloads page and the offline player draw the same on each.
//!
//! A download is the player's own HLS stream at one fixed quality: every
//! playlist, init and segment response stored under the exact URL the
//! player requests (path and query). Played back, the same URLs are asked
//! for and the store answers them, so the player code does not change.
//! `pharos_hls::offline` lists the URLs and estimates the size.

use serde::{Deserialize, Serialize};

use super::offline_ui::{FREE_GUARD_BYTES, GIB};

/// Every downloaded video together stays under this unless the viewer
/// raises it (the same default as offline music on the phone).
pub const DEFAULT_CAP_BYTES: u64 = 4 * GIB;

/// The caps a viewer can pick for downloaded video, in GiB. Wider than
/// offline music's: a film at 2 Mbps is about 1.5 GiB.
pub const CAP_CHOICES_GIB: [u64; 7] = [2, 4, 8, 16, 32, 64, 128];

/// Where a device keeps the viewer's chosen cap (the GiB count as text).
pub const CAP_KEY: &str = "pharos.kept_videos.cap_gib";

/// The cap choices as `Choices` options: the GiB count and its label.
pub fn cap_options() -> Vec<(String, String)> {
    CAP_CHOICES_GIB
        .iter()
        .map(|g| (g.to_string(), format!("{g} GiB")))
        .collect()
}

/// The option a cap presses; empty for a cap that is not a choice.
pub fn cap_selected(cap_bytes: u64) -> String {
    CAP_CHOICES_GIB
        .iter()
        .find(|g| g.saturating_mul(GIB) == cap_bytes)
        .map(u64::to_string)
        .unwrap_or_default()
}

/// The bytes an option stands for; `None` for anything not offered.
pub fn cap_from_option(value: &str) -> Option<u64> {
    let gib: u64 = value.trim().parse().ok()?;
    CAP_CHOICES_GIB
        .contains(&gib)
        .then(|| gib.saturating_mul(GIB))
}

/// The cap a stored value gives: the choice it names, else the default
/// (nothing stored, or a value from a build with other choices).
pub fn cap_from_stored(stored: Option<&str>) -> u64 {
    stored
        .and_then(cap_from_option)
        .unwrap_or(DEFAULT_CAP_BYTES)
}

/// The qualities a download can be made at, as the video bitrate cap the
/// player negotiates with (bits per second), lowest first.
pub const QUALITY_CHOICES_BPS: [u64; 3] = [1_000_000, 2_000_000, 4_000_000];

/// The quality picked when the viewer has not chosen: about 0.9 GiB an hour.
pub const DEFAULT_QUALITY_BPS: u64 = 2_000_000;

/// A quality's name on the Download control.
pub fn quality_label(bps: u64) -> &'static str {
    match bps {
        0..=1_499_999 => "Small (1 Mbps)",
        1_500_000..=2_999_999 => "Medium (2 Mbps)",
        _ => "Large (4 Mbps)",
    }
}

/// One subtitle track kept beside the video, as WebVTT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptSubtitle {
    /// The stream index the player names the track by.
    pub index: u32,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub language: Option<String>,
    /// The exact URL the player fetches it from; stored under that key.
    pub url: String,
}

/// Where a download is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum KeptState {
    /// Fetching: `done` of `total` files stored, `bytes` so far.
    Downloading { done: u32, total: u32, bytes: u64 },
    /// Every file stored: plays with no signal.
    Ready,
    /// Stopped short; `reason` names the cause and the offending value.
    Failed { reason: String },
}

/// One video on this device: what the Downloads page and the offline
/// player need, with no call to the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptVideo {
    // Identity and the stored files have no default: a record without them
    // names nothing it could serve. Every other field falls back, so a field
    // added later does not strand the manifests written before it (a
    // stranded manifest holds its folder, and the admission block with it).
    /// The item, as `ItemRef` prints it.
    pub item: String,
    /// The version played; empty is the primary.
    #[serde(default)]
    pub version: String,
    /// The signed-in user's id (hex, as `Session.me` reports), so one
    /// user's downloads are never listed for another.
    pub user: String,
    /// The display name ("Show · S1E2 · Title" for an episode).
    #[serde(default)]
    pub title: String,
    /// "movie" or "episode".
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub runtime_ms: u64,
    /// The exact master playlist URL the player opens.
    pub master_url: String,
    /// The audio and subtitle stream indexes the stream was made with.
    #[serde(default)]
    pub audio: Option<u32>,
    #[serde(default)]
    pub subtitles: Vec<KeptSubtitle>,
    /// Every stored key, master first.
    pub files: Vec<String>,
    /// The video bitrate cap it was made at.
    #[serde(default)]
    pub quality_bps: u64,
    /// The size estimated before starting.
    #[serde(default)]
    pub estimated_bytes: u64,
    pub state: KeptState,
    /// Where the viewer stopped, saved on the device while offline.
    #[serde(default)]
    pub position_ms: u64,
    /// ISO 8601 UTC.
    #[serde(default)]
    pub saved_at: String,
    /// The estimate was not set by an admitted plan: the record was adopted
    /// from a manifest that lacked one, so it is the folder's measured size
    /// and the files still missing were never reserved. A resume of such a
    /// record plans again and passes the shared-cap check as a fresh
    /// download. True when the manifest has no such field; false once a plan
    /// has been admitted and saved.
    #[serde(default = "estimate_from_adoption_default")]
    pub estimate_from_adoption: bool,
    /// The store's accounting, never saved: the bytes an earlier plan left
    /// on disk that this record's admitted plan could not prune. Part of
    /// its reservation and on disk already, so not owed. It lives and dies
    /// with the record: a removal or a replacing record drops it, a
    /// rollback that puts the record back restores it, and no other site
    /// has to clear it.
    #[serde(skip)]
    pub stale_on_disk: u64,
    /// What the transfer had written when it stopped (a pause or a failure):
    /// a Failed record reports its estimate as its bytes (the reservation),
    /// so the paused row's progress reads this instead. `None` on a record
    /// saved before it was kept (the estimate is shown, as it was); `Some(0)`
    /// is a transfer that stopped before its first byte.
    #[serde(default)]
    pub transferred: Option<u64>,
    /// Why a Failed record stopped when a later try can mend it (ADR 0148):
    /// the queue tries it again by itself, keeping its files. `None` on a
    /// failure only the viewer can act on, and on every other state. A build
    /// before the queue ignores it and shows a plain failure with Retry.
    #[serde(default)]
    pub halt: Option<super::download_queue::Halt>,
}

fn estimate_from_adoption_default() -> bool {
    true
}

impl KeptVideo {
    pub fn ready(&self) -> bool {
        self.state == KeptState::Ready
    }

    /// What the transfer holds for a row's progress: the bytes written so
    /// far while it runs, what it had written when it stopped, else
    /// [`Self::bytes`] (a record from before that was kept).
    pub fn held(&self) -> u64 {
        match &self.state {
            KeptState::Failed { .. } if self.transferred.is_some() => {
                self.transferred.unwrap_or_default()
            }
            _ => self.bytes(),
        }
    }

    /// Bytes this download holds now.
    pub fn bytes(&self) -> u64 {
        match &self.state {
            KeptState::Downloading { bytes, .. } => *bytes,
            KeptState::Ready | KeptState::Failed { .. } => self.estimated_bytes,
        }
    }
}

/// Drops from `tails` every short last segment that `files` (every playlist's
/// list, together) names more than once: a sliver one playlist may go without
/// is a file another needs whole, and its failed fetch is never excused.
/// Returns the keys dropped.
pub fn keep_only_unshared_tails(
    tails: &mut std::collections::HashSet<String>,
    files: &[String],
) -> Vec<String> {
    let mut listed: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for f in files {
        *listed.entry(f.as_str()).or_default() += 1;
    }
    let shared: Vec<String> = tails
        .iter()
        .filter(|t| listed.get(t.as_str()).copied().unwrap_or(0) != 1)
        .cloned()
        .collect();
    for t in &shared {
        tails.remove(t);
    }
    shared
}

/// What the Download control hands the store to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepVideoRequest {
    pub item: String,
    pub version: String,
    pub user: String,
    pub title: String,
    pub kind: String,
    pub runtime_ms: u64,
    /// `Decision.stream_url` from a negotiation that forced HLS at
    /// `quality_bps`.
    pub master_url: String,
    pub audio: Option<u32>,
    pub subtitles: Vec<KeptSubtitle>,
    pub quality_bps: u64,
}

/// Why a download was refused before it started.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeepVideoRefusal {
    #[error("needs about {needed} bytes but the downloads cap leaves {available}")]
    OverCap { needed: u64, available: u64 },
    #[error("needs about {needed} bytes but only {free} are free beyond the {guard}-byte guard")]
    LowSpace { needed: u64, free: u64, guard: u64 },
    #[error("already on this device: {item}")]
    AlreadyKept { item: String },
    #[error("video store failed: {0}")]
    Host(String),
}

/// Whether a download of `needed` bytes fits: under the cap with what is
/// kept already, and leaving [`FREE_GUARD_BYTES`] free on the device.
pub fn fits(needed: u64, used: u64, cap: u64, free: u64) -> Result<(), KeepVideoRefusal> {
    let available = cap.saturating_sub(used);
    if needed > available {
        return Err(KeepVideoRefusal::OverCap { needed, available });
    }
    if needed.saturating_add(FREE_GUARD_BYTES) > free {
        return Err(KeepVideoRefusal::LowSpace {
            needed,
            free,
            guard: FREE_GUARD_BYTES,
        });
    }
    Ok(())
}

/// The store of downloaded videos. The host fetches and stores in the
/// background; the UI polls [`VideoStore::videos`] for progress.
/// `Send + Sync` so it registers like the other ports; the web store keeps
/// its state in thread-locals, wasm being single-threaded.
pub trait VideoStore: Send + Sync {
    /// The signed-in user's downloads, newest first.
    fn videos(&self, user: &str) -> Vec<KeptVideo>;
    /// The user's Ready downloads, newest first, for a poll on the UI
    /// thread: a store whose [`Self::videos`] does filesystem work answers
    /// from memory and does that work elsewhere, for a later poll to see.
    fn ready_videos(&self, user: &str) -> Vec<KeptVideo> {
        self.videos(user)
            .into_iter()
            .filter(KeptVideo::ready)
            .collect()
    }
    /// Start fetching: plan the files with `pharos_hls::offline`, check
    /// [`fits`], store each under its exact URL, record progress.
    fn start(&self, request: KeepVideoRequest) -> Result<(), KeepVideoRefusal>;
    /// Delete a download's files and record.
    fn remove(&self, user: &str, item: &str);
    /// Every account that holds a download record on this device, for a
    /// sign-in with no owner on file (051 FR-803). None by default.
    fn owners(&self) -> Vec<String> {
        Vec::new()
    }
    /// Why the store cannot tell whose downloads it holds (its index
    /// could not be read), or None. A claim then removes nothing and
    /// records nobody. None by default.
    fn inventory_error(&self) -> Option<String> {
        None
    }
    /// A claim's removal of another account's download (051 FR-803), after
    /// [`Self::forget_account`]: a store that clears the account's storage
    /// whole drops only the record here. [`Self::remove`] by default.
    fn forget_record(&self, user: &str, item: &str) {
        self.remove(user, item);
    }
    /// Before a claim removes the downloads of `user` (051 FR-803): drop
    /// whatever storage the store keeps for that account, recording the
    /// cleanup durably first, so one that does not finish is listed by
    /// [`Self::pending_cleanup`]. Err when it could not be recorded: the
    /// claim then removes nothing of that account. Nothing by default: a
    /// store whose `remove` deletes the files leaves none.
    fn forget_account(&self, user: &str) -> Result<(), String> {
        let _ = user;
        Ok(())
    }
    /// The accounts whose [`Self::forget_account`] has not finished: a claim
    /// over any of them is not complete. Err when the list cannot be read,
    /// which leaves the claim incomplete too. None by default.
    fn pending_cleanup(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Tries each pending [`Self::forget_account`] again, `signing_in`'s
    /// too: the account signing in keeps its marker until its old storage
    /// is cleared, and its new downloads wait for that. Nothing by default.
    fn retry_cleanup(&self, signing_in: &str) {
        let _ = signing_in;
    }
    /// Note where the viewer stopped, for the next offline start.
    fn save_position(&self, user: &str, item: &str, position_ms: u64);
    fn cap_bytes(&self) -> u64;
    /// What every user's downloads hold or have reserved on this device,
    /// for the host to count against the cap it shares with other kinds.
    /// Zero for a store that shares no cap.
    fn kept_bytes(&self) -> u64 {
        0
    }
    /// What every user's running downloads are admitted for but have yet
    /// to write, for the host to take off the free space it guards for
    /// other kinds. Zero for a store that shares no disk.
    fn outstanding_bytes(&self) -> u64 {
        0
    }
    /// Whether the store holds a folder whose size or reservation it could
    /// not read, so the host cannot trust the cap it shares: nothing else
    /// is admitted either. False for a store that shares no cap.
    fn size_unknown(&self) -> bool {
        false
    }
    /// The three figures the music cache reads, as one snapshot: what is
    /// held, what is still owed, and whether a size is unknown. A store
    /// with state of its own reads them in one hold, so the verdict and the
    /// bytes describe the same moment.
    fn accounting(&self) -> (u64, u64, bool) {
        let unknown = self.size_unknown();
        (self.kept_bytes(), self.outstanding_bytes(), unknown)
    }
    /// How many folders hold downloads whose record cannot be read: they
    /// are kept, counted and block every admission until they read again or
    /// are discarded. Zero for a store with no such folders.
    fn unreadable_count(&self) -> usize {
        0
    }
    /// How many folders a removal or discard could not delete: they still
    /// count against the cap, and a sweep or a discard tries them again.
    /// Zero for a store with no such folders.
    fn leftover_count(&self) -> usize {
        0
    }
    /// Deletes the folders whose record still cannot be read, returning the
    /// bytes freed. Err names why it could not, or what stayed. A store with
    /// no folders to discard (the web's) refuses.
    fn discard_unreadable(&self) -> Result<u64, String> {
        Err("this device keeps no unreadable downloads".to_owned())
    }
    /// Set the cap. A host that cannot change it keeps the default and
    /// says why. Lowering it below what is kept deletes nothing; new
    /// downloads are refused until there is room.
    fn set_cap_bytes(&self, bytes: u64) -> Result<(), String> {
        Err(format!(
            "this device keeps the cap at {DEFAULT_CAP_BYTES} bytes, not {bytes}"
        ))
    }
    fn used_bytes(&self, user: &str) -> u64;
    /// What `user`'s videos alone hold, leaving out what `used_bytes` adds
    /// from the kinds the cap is shared with. The same by default.
    fn video_bytes(&self, user: &str) -> u64 {
        self.used_bytes(user)
    }
    /// `user`'s video subtotal and the shared usage, from one read of the
    /// subtotal, so a download writing between two calls cannot show more
    /// video than the shared figure holds. By default both are
    /// `used_bytes`; a store that overrides `video_bytes` overrides this.
    fn usage(&self, user: &str) -> Usage {
        let used = self.used_bytes(user);
        Usage { video: used, used }
    }
    /// Free space as the host last measured it.
    fn free_bytes(&self) -> u64;
    /// The stored file for a request's [`request_key`] among `user`'s own
    /// Ready downloads, if this store holds it whole: one user never reads
    /// another's, and a download still running (or failed, or paused) serves
    /// nothing, so the player's local origin is chosen only for a whole
    /// download. Every offline answer (`offline_file_for`,
    /// `hls_local_source`, the Android asset handler) goes through here. A host that answers the player's requests itself (the
    /// phone's server proxy) asks before going to the network; a store whose
    /// platform answers them another way (the web's service worker) keeps
    /// the default.
    fn stored_file(&self, _user: &str, _key: &str) -> Option<StoredFile> {
        None
    }
    /// A signed-in session ended: every running download of `owner`'s
    /// (every one, with `None`, when whose session it was is not known)
    /// stops before another user's token can be used. Each is parked: its
    /// record and files stay, Downloading, until [`resume_user`]. A store
    /// whose downloads carry no device token keeps the default.
    ///
    /// [`resume_user`]: VideoStore::resume_user
    fn park_runs(&self, _owner: Option<&str>) {}
    /// `user` signed in: their parked downloads run again.
    fn resume_user(&self, _user: &str) {}
    /// Stops `user`'s download of `item` where it is, keeping its files:
    /// the record turns Failed with [`Halt::Paused`], and a later start
    /// carries on (ADR 0148). Err names why it could not; a store that
    /// cannot pause keeps the default and the page offers no Pause.
    ///
    /// [`Halt::Paused`]: super::download_queue::Halt::Paused
    fn pause(&self, _user: &str, item: &str) -> Result<(), String> {
        Err(format!("this device cannot pause the download of {item}"))
    }
}

/// A file a [`VideoStore`] holds, ready to answer a request with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFile {
    pub path: std::path::PathBuf,
    pub len: u64,
    /// The `Content-Type` to answer with: derived from the key's extension
    /// by [`content_type_for`], never stored from the server's header.
    pub content_type: &'static str,
}

/// What follows `scheme://` when `url` starts with one. Only a prefix
/// counts: a `://` inside a path or query (a redirect target, say) is part
/// of that path or query.
fn after_scheme(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid.then_some(rest)
}

/// The key a request is stored under on a host that sees no scheme or
/// host: the path and the query, which names the play session. An absolute
/// URL is cut down to the same, so both spellings of one file agree. Its
/// authority ends at the first `/`, `?` or `#`: a URL with no path keeps
/// its query, under the path `/`.
pub fn request_key(url: &str) -> String {
    let path_and_query = match after_scheme(url) {
        Some(rest) => rest.find(['/', '?', '#']).map_or("", |i| &rest[i..]),
        None => url,
    };
    let key = path_and_query.split('#').next().unwrap_or_default();
    let key = if key.starts_with('/') {
        key.to_owned()
    } else {
        format!("/{key}")
    };
    without_encoded_dots(key)
}

/// `key` with its dot segments removed when one is percent-encoded
/// (`%2e`, `.%2E`, ...): the WebView's URL parser reads those as `.` and
/// `..` and asks for the path without them, so the key must name that
/// path too. The query is kept as it is; a key with no encoded dot
/// segment is returned unchanged.
fn without_encoded_dots(key: String) -> String {
    match decoded_dot_segments(&key) {
        Some(decoded) => without_dot_segments(&decoded),
        None => key,
    }
}

/// `r` with each percent-encoded dot segment (`%2e`, `.%2E`, `%2e%2e`,
/// any case) spelled as the `.` or `..` a URL parser reads it as, its
/// literal ones and its query left as they are, so one later pass removes
/// both kinds together in path order. None when it has no encoded one.
fn decoded_dot_segments(r: &str) -> Option<String> {
    let (path, query) = r.split_at(r.find(['?', '#']).unwrap_or(r.len()));
    let encoded = |s: &str| s.contains('%') && s.len() <= 6;
    let mut changed = false;
    let segments: Vec<&str> = path
        .split('/')
        .map(|s| {
            if !encoded(s) {
                return s;
            }
            let lower = s.to_ascii_lowercase();
            let decoded = if lower == "%2e" {
                Some(".")
            } else {
                ["%2e%2e", ".%2e", "%2e."]
                    .contains(&lower.as_str())
                    .then_some("..")
            };
            match decoded {
                Some(d) => {
                    changed = true;
                    d
                }
                None => s,
            }
        })
        .collect();
    changed.then(|| format!("{}{query}", segments.join("/")))
}

/// The `Content-Type` the server sends for a stored file, by its extension.
pub fn content_type_for(key: &str) -> &'static str {
    let path = url_path(key);
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("m3u8") => "application/vnd.apple.mpegurl",
        Some("m4s" | "mp4" | "m4a" | "m4v") => "video/mp4",
        Some("ts") => "video/mp2t",
        Some("vtt") => "text/vtt",
        _ => "application/octet-stream",
    }
}

/// What a user's downloads hold ([`VideoStore::usage`]): the videos'
/// own bytes, and the figure the shared cap counts, read together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub video: u64,
    pub used: u64,
}

/// What a request for a stream is, for the log line a host writes about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestClass {
    Master,
    Playlist,
    Init,
    Segment,
    Subtitle,
    /// Anything else the page asks the server for: not part of a download.
    Other,
}

impl RequestClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::Master => "master",
            Self::Playlist => "playlist",
            Self::Init => "init",
            Self::Segment => "segment",
            Self::Subtitle => "subtitle",
            Self::Other => "other",
        }
    }
}

/// The class of the request for `key`.
pub fn request_class(key: &str) -> RequestClass {
    let path = url_path(key);
    let name = path.rsplit('/').next().unwrap_or_default();
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("m3u8") if name.starts_with("master") => RequestClass::Master,
        Some("m3u8") => RequestClass::Playlist,
        Some("mp4") if name.starts_with("init") => RequestClass::Init,
        Some("m4s" | "mp4" | "m4a" | "m4v" | "ts") => RequestClass::Segment,
        Some("vtt") => RequestClass::Subtitle,
        _ => RequestClass::Other,
    }
}

/// Where a host answered a request from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// From a stored file, with no network.
    ServedOffline,
    /// From the server.
    Network,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::ServedOffline => "served_offline",
            Self::Network => "network",
        }
    }
}

/// How loudly a request's verdict is logged: playlists are few and say
/// which copy plays, so they are info; a film has a thousand segments, so
/// those are debug; a request that is no part of a stream is not logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loudness {
    Info,
    Debug,
}

pub fn loudness(class: RequestClass) -> Option<Loudness> {
    match class {
        RequestClass::Master | RequestClass::Playlist => Some(Loudness::Info),
        RequestClass::Init | RequestClass::Segment | RequestClass::Subtitle => {
            Some(Loudness::Debug)
        }
        RequestClass::Other => None,
    }
}

/// The log line for a request's verdict. The path only: the query carries
/// the play session.
pub fn request_line(key: &str, verdict: Verdict, bytes: u64) -> String {
    format!(
        "pharos: video request class={} verdict={} bytes={bytes} url_path={}",
        request_class(key).label(),
        verdict.label(),
        url_path(key)
    )
}

/// Opens an account's cache to write to (051 FR-803): once `cleared` (its
/// pending clearing) has settled, the run registers as a writer *before*
/// the handle is asked for, then opens. The browser may answer an open
/// and a later delete in either order, so an open already issued counts
/// for any clearing that starts after it, never for the one it waited on,
/// which settled first. Returns the handle and the registration.
pub async fn open_as_writer<T, G, F>(
    cleared: impl std::future::Future<Output = Result<(), String>>,
    register: impl FnOnce() -> G,
    open: impl FnOnce() -> F,
) -> Result<(T, G), String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    cleared.await?;
    let writing = register();
    let handle = open().await?;
    Ok((handle, writing))
}

/// One run of a download leaves the writers of its key, counted, so an
/// overlapping run (a resume before the paused run's future ends) stays
/// registered until it ends too.
pub fn leave_writers(
    writers: &mut std::collections::HashMap<(String, String), u32>,
    key: &(String, String),
) {
    if let Some(n) = writers.get_mut(key) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            writers.remove(key);
        }
    }
}

/// Whether a clearing of `user`'s cache may take the account off
/// the cleanup list: not while a download of theirs that is `writing` (has
/// the cache open) still runs, which could finish Ready over files the
/// delete took. One still waiting to open it writes only after the
/// clearing, so it holds nothing. Err names it; the account stays listed
/// and the next claim clears again.
pub fn clearing_may_finish(
    list: &[KeptVideo],
    user: &str,
    writing: &dyn Fn(&str) -> bool,
) -> Result<(), String> {
    match list.iter().find(|v| {
        v.user == user && matches!(v.state, KeptState::Downloading { .. }) && writing(&v.item)
    }) {
        Some(v) => Err(format!("download still running item={}", v.item)),
        None => Ok(()),
    }
}

/// Once `user`'s whole cache is deleted (051 FR-803): every finished
/// download of theirs listed *now* lost its files, one that turned Ready
/// while the delete ran included, so all of them go, saved; then a
/// download of theirs that was `writing` (had the cache open) holds the
/// account on the cleanup list ([`clearing_may_finish`]), whichever
/// clearing this is: a claim's, or one a returning account's open waits
/// on. A download still waiting to open the cache holds nothing. Err
/// leaves it listed.
pub fn settle_cleared_records(
    user: &str,
    edit: impl Fn(&mut dyn FnMut(&mut Vec<KeptVideo>)),
    save: impl FnOnce() -> Result<(), String>,
    writing: &dyn Fn(&str) -> bool,
) -> Result<(), String> {
    let mut finished = Vec::new();
    edit(&mut |list| {
        finished = list
            .iter()
            .filter(|v| v.user == user && v.ready())
            .map(|v| v.item.clone())
            .collect();
    });
    drop_finished_records(user, &finished, &edit, save)?;
    let mut verdict = Ok(());
    edit(&mut |list| verdict = clearing_may_finish(list, user, writing));
    verdict
}

/// Drops `user`'s finished downloads among `items` from the list `edit`
/// opens, then `save`s it (051 FR-803, a cleared cache's records). When the
/// save fails they are put back, so a retry without a reload finds and
/// removes them again instead of passing over a removal never persisted.
/// Err with the save's error.
pub fn drop_finished_records(
    user: &str,
    items: &[String],
    edit: &impl Fn(&mut dyn FnMut(&mut Vec<KeptVideo>)),
    save: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let mut removed = Vec::new();
    edit(&mut |list| {
        let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(list)
            .into_iter()
            .partition(|v| v.user == user && v.ready() && items.contains(&v.item));
        *list = kept;
        removed = gone;
    });
    if removed.is_empty() {
        return Ok(());
    }
    save().inspect_err(|_| edit(&mut |list| list.append(&mut removed.clone())))
}

/// Where the record of downloaded videos is kept on a device (a JSON array
/// of [`KeptVideo`]).
pub const RECORDS_KEY: &str = "pharos.kept_videos";

/// Cache Storage names for downloaded video start with this; the service
/// worker looks through every cache with it (ADR 0143).
pub const CACHE_PREFIX: &str = "pharos-videos-";

/// The Cache Storage cache holding `user`'s downloaded video.
pub fn cache_name(user: &str) -> String {
    format!("{CACHE_PREFIX}{user}")
}

/// `url` as an absolute URL against `origin` (`https://host`): the key the
/// service worker's `caches.match(request.url)` finds. An absolute URL is
/// returned as is.
pub fn absolute_url(origin: &str, url: &str) -> String {
    if after_scheme(url).is_some() {
        url.to_owned()
    } else if url.starts_with('/') {
        format!("{}{url}", origin.trim_end_matches('/'))
    } else {
        format!("{}/{url}", origin.trim_end_matches('/'))
    }
}

/// Cache Storage names of the service worker's app shell (`assets/sw.js`).
pub const SHELL_PREFIX: &str = "pharos-shell-";

/// What a shell cache must hold for a downloaded video to start offline:
/// the app's page (the worker keys `index.html` as `/ui/`) and its wasm,
/// which is the player since hls.js went (ADR-0165). `keys` are the
/// cache's request URLs. Errs naming what is missing, so a download is not
/// recorded Ready when the app itself cannot load offline.
pub fn shell_holds_app(shell: &str, keys: &[String]) -> Result<(), String> {
    let page = keys.iter().any(|k| url_path(k) == "/ui/");
    let wasm = keys.iter().any(|k| url_path(k).ends_with(".wasm"));
    match (page, wasm) {
        (true, true) => Ok(()),
        (false, true) => Err(format!("app shell {shell} has no page")),
        (true, false) => Err(format!("app shell {shell} has no wasm")),
        (false, false) => Err(format!("app shell {shell} has no page or wasm")),
    }
}

/// The path of `url`, with no query, for log lines (the query carries the
/// play session).
pub fn url_path(url: &str) -> &str {
    let rest = after_scheme(url).unwrap_or(url);
    let from_path = match after_scheme(url) {
        // The authority ends where `request_key`'s does.
        Some(_) => rest.find(['/', '?', '#']).map_or("", |i| &rest[i..]),
        // A relative reference: a slash in its query or fragment is no
        // path, so it is looked for before them only.
        None => {
            let path = rest.split(['?', '#']).next().unwrap_or("");
            path.find('/').map_or("", |i| &path[i..])
        }
    };
    from_path.split(['?', '#']).next().unwrap_or("")
}

/// The request key `final_url` (where a request to the server at `base`
/// ended up after its redirects) is for: its path and query with the
/// base's own path taken off, as [`request_key`] spells keys. `None` when
/// it is outside the base's path, where no key can name it.
pub fn key_under_base(base: &str, final_url: &str) -> Option<String> {
    // Normalized before the base is checked: a plain `..` would climb
    // out of it as an encoded one would.
    let full = normalized(&request_key(final_url));
    let base_path = url_path(base).trim_end_matches('/');
    under_base(&full, base_path).map(request_key)
}

/// Where a download's response landed against the URL it asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Landed {
    /// The same URL, however each spells it, or one naming the same key.
    Asked,
    /// A redirect to another key under the server's base path.
    Moved(String),
    /// A redirect out of the server's base path.
    OutsideBase,
}

/// Where `final_url` (the response's) leaves a download of `key` that asked
/// for `asked`, under the server at `base`. URLs are compared parsed, so a
/// path the client percent-encoded (`/café` sent, `/caf%C3%A9` answered) is
/// no redirect; the base is held to its parsed path, the response's form.
pub fn landed(base: &str, asked: &str, final_url: &str, key: &str) -> Landed {
    let parsed = |u: &str| url::Url::parse(u).ok();
    let (asked_url, final_parsed) = (parsed(asked), parsed(final_url));
    if asked_url.is_some() && asked_url == final_parsed {
        if asked != final_url {
            super::platform::info(&format!(
                "pharos: video download url verdict=same reason=spelled_differently url_path={}",
                url_path(final_url)
            ));
        }
        return Landed::Asked;
    }
    // The base as the response spells it: `Url` encodes its path.
    let base = parsed(base).map_or_else(|| base.to_owned(), |u| u.to_string());
    match key_under_base(
        &base,
        final_parsed.as_ref().map_or(final_url, url::Url::as_str),
    ) {
        Some(final_key) if final_key == key => Landed::Asked,
        Some(final_key) => Landed::Moved(final_key),
        None => Landed::OutsideBase,
    }
}

/// What [`localize_playlist`] made of a playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Localized {
    /// Every reference already names what the proxy serves: stored as sent.
    Unchanged,
    /// Rewritten so every reference names the key it is stored under.
    Rewritten(String),
    /// The rewrite would pass the limit.
    TooLarge,
    /// This reference names a file the phone cannot serve offline: another
    /// origin, or a path outside the server's base path.
    NotLocal(String),
}

/// The scheme and authority of `url`, lower-cased, when it names one.
fn origin_of(url: &str) -> Option<String> {
    let rest = after_scheme(url)?;
    let scheme = &url[..url.len() - rest.len() - 3];
    let authority = rest.find(['/', '?', '#']).map_or(rest, |i| &rest[..i]);
    Some(format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        authority.to_ascii_lowercase()
    ))
}

/// The key the reference `r` in a playlist names, as the offline proxy
/// serves it. `server` is the server's address with its base path;
/// `upstream` is the key the playlist was fetched from: the final one after
/// a redirect (`moved`), else the one requested. Relative references
/// resolve against it under the base path, in one path either way, and are
/// rewritten to their key only when `moved`.
/// Err when no stored key can answer it.
fn localize_ref<'a>(
    r: &'a str,
    upstream: &str,
    moved: bool,
    server: &str,
) -> Result<std::borrow::Cow<'a, str>, ()> {
    use std::borrow::Cow;
    if let Some(scheme_relative) = r.strip_prefix("//") {
        let scheme = origin_of(server).and_then(|o| o.split_once("://").map(|(s, _)| s.to_owned()));
        let full = format!("{}://{scheme_relative}", scheme.ok_or(())?);
        return localize_ref(&full, upstream, moved, server).map(|k| Cow::Owned(k.into_owned()));
    }
    if after_scheme(r).is_some() {
        // Scheme, host and effective port, parsed as the client sends: an
        // explicit default port is the origin without one.
        let parsed = super::tv_page::origin_of;
        if parsed(r).is_none() || parsed(r) != parsed(server) {
            return Err(());
        }
        // Same origin: its path and query, under the base path as any
        // absolute path is. A path that begins `//` is a path, never a
        // second authority: no key under the base can name it.
        let path = request_key(r);
        if path.starts_with("//") {
            outside_base(r, &path);
            return Err(());
        }
        return localize_ref(&path, upstream, moved, server).map(|k| Cow::Owned(k.into_owned()));
    }
    if r.starts_with('/') {
        // Its dot segments resolved first, percent-encoded ones included:
        // `/jf/../media/0.m4s` and `/jf/%2e%2e/media/0.m4s` are both
        // `/media/0.m4s`, outside a `/jf` base, whatever its prefix says.
        let resolved = parsed_form(&normalized(r));
        let base = parsed_form(url_path(server));
        let base_path = base.trim_end_matches('/');
        if base_path.is_empty() {
            local_key(&resolved)?;
            return Ok(if resolved == r {
                Cow::Borrowed(r)
            } else {
                Cow::Owned(resolved)
            });
        }
        return match under_base(&resolved, base_path) {
            Some(rest) => local_key(rest).map(Cow::Owned),
            None => {
                outside_base(r, &resolved);
                Err(())
            }
        };
    }
    // Resolved against the URL the playlist was fetched from (the final
    // one after a redirect), base path and all, so a reference that climbs
    // out of the base path is seen to; the key is what is left under it.
    let base = parsed_form(url_path(server));
    let base_path = base.trim_end_matches('/');
    // Encoded dot segments are spelled as dots before resolving, so the
    // resolver removes them with the literal ones in one pass, in order.
    let decoded = decoded_dot_segments(r);
    let resolved = parsed_form(&normalized(&pharos_hls::uri::resolve(
        &format!("{base_path}{upstream}"),
        decoded.as_deref().unwrap_or(r),
    )));
    let Some(rest) = under_base(&resolved, base_path) else {
        outside_base(r, &resolved);
        return Err(());
    };
    // Where the stored copy is read from is where it was fetched from
    // unless a redirect moved it: kept as written then, but only while it
    // resolves to the same key from there (the offline playlist's URL is
    // its key, under no base path). One that names the base path itself
    // (`../../jf/videos/0.m4s` under `/jf`) would not: rewritten to its
    // key, as when moved.
    let key = local_key(rest)?;
    if moved || request_key(&pharos_hls::uri::resolve(upstream, r)) != key {
        Ok(Cow::Owned(key))
    } else {
        Ok(Cow::Borrowed(r))
    }
}

/// A root-relative path with every dot segment removed, a percent-encoded
/// one (`%2e%2e`, either case) as the WebView reads it included, its query
/// kept: what a base path is checked against.
fn normalized(r: &str) -> String {
    // One pass over both kinds, in path order: `%2e%2e/..` climbs twice,
    // as the client's parser reads it, never once.
    match decoded_dot_segments(r) {
        Some(decoded) => without_dot_segments(&decoded),
        None => without_dot_segments(r),
    }
}

/// A root-relative path (query kept) in the form the client sends and the
/// response names it: parsed, so a character it percent-encodes (`é`) is its
/// escape. [`landed`] compares URLs this way; a base path and the paths
/// checked against it are held to it, so `/café` and `/caf%C3%A9` are one.
/// As given when it will not parse.
fn parsed_form(path: &str) -> String {
    match url::Url::parse(&format!("http://h{path}")) {
        Ok(u) => match u.query() {
            Some(q) => format!("{}?{q}", u.path()),
            None => u.path().to_owned(),
        },
        Err(_) => path.to_owned(),
    }
}

/// What is left of the normalized path `resolved` under `base_path`: None
/// when it is outside it.
fn under_base<'r>(resolved: &'r str, base_path: &str) -> Option<&'r str> {
    let rest = resolved.strip_prefix(base_path)?;
    (rest.starts_with('/') || rest.starts_with('?')).then_some(rest)
}

/// Logs a playlist reference that resolves outside the base path, by its
/// paths (a query may carry the play session).
fn outside_base(r: &str, resolved: &str) {
    super::platform::info(&format!(
        "pharos: video playlist reference verdict=refused reason=outside_base_path reference_path={} resolved_path={}",
        url_path(r),
        url_path(resolved)
    ));
}

/// A root-relative reference with its dot segments removed (RFC 3986
/// 5.2.4), its query kept.
fn without_dot_segments(r: &str) -> String {
    pharos_hls::uri::resolve("/", &format!(".{r}"))
}

/// The key `rest` (a path under the base path) is stored under, when it
/// reads back as a path on the page's own origin. One that begins `//` is
/// a network-path reference in a playlist: it names a host, so the player
/// would never ask the proxy for it. Err then.
fn local_key(rest: &str) -> Result<String, ()> {
    let key = request_key(rest);
    if key.starts_with("//") {
        Err(())
    } else {
        Ok(key)
    }
}

/// The HLS tags (RFC 8216bis) whose attribute list can carry a `URI`.
const URI_TAGS: &[&str] = &[
    "#EXT-X-KEY",
    "#EXT-X-MAP",
    "#EXT-X-MEDIA",
    "#EXT-X-I-FRAME-STREAM-INF",
    "#EXT-X-SESSION-DATA",
    "#EXT-X-SESSION-KEY",
    "#EXT-X-PART",
    "#EXT-X-PRELOAD-HINT",
    "#EXT-X-RENDITION-REPORT",
];

/// A playlist with each reference it makes (a URI line, and every
/// `URI="..."` attribute of a tag) rewritten to the key the offline proxy
/// serves it under ([`localize_ref`]), so the stored copy names exactly
/// the files that are stored, wherever it is read from. Line endings and
/// every other line stay as they are. The limit holds while the rewrite is
/// built: each piece is checked before it is appended.
pub fn localize_playlist(
    text: &str,
    upstream: &str,
    moved: bool,
    server: &str,
    limit: usize,
) -> Localized {
    let mut out = String::with_capacity(text.len().min(limit));
    let mut changed = false;
    let push = |out: &mut String, piece: &str| -> Result<(), Localized> {
        if out.len().saturating_add(piece.len()) <= limit {
            out.push_str(piece);
            Ok(())
        } else {
            Err(Localized::TooLarge)
        }
    };
    let mut reference = |out: &mut String, r: &str| -> Result<(), Localized> {
        let key = localize_ref(r, upstream, moved, server)
            .map_err(|()| Localized::NotLocal(r.to_owned()))?;
        changed |= key != r;
        push(out, &key)
    };
    let mut go = || -> Result<(), Localized> {
        for line in text.split_inclusive('\n') {
            let body = line.trim_end_matches(['\r', '\n']);
            let ending = &line[body.len()..];
            let trimmed = body.trim();
            // Blank lines and comments (a `#` line that is not an `#EXT`
            // tag) are kept as they are; only tags carry URI attributes.
            if trimmed.is_empty() || (trimmed.starts_with('#') && !trimmed.starts_with("#EXT")) {
                push(&mut out, line)?;
            } else if trimmed.starts_with('#') {
                // The tag's attribute list, parsed by name: only an
                // attribute named exactly `URI` is a reference, never one
                // whose name ends in it (`X-COM-EXAMPLE-URI`), and never
                // text inside another attribute's quoted value.
                // Only a tag whose value is an attribute list with a URI is
                // parsed: `EXTINF`'s title, and any other tag, is text.
                let Some(colon) = body
                    .find(':')
                    .filter(|&c| URI_TAGS.contains(&body[..c].trim_start()))
                else {
                    push(&mut out, line)?;
                    continue;
                };
                let (head, mut rest) = body.split_at(colon + 1);
                push(&mut out, head)?;
                while !rest.is_empty() {
                    let Some(at) = rest.find(['=', ',']) else {
                        push(&mut out, rest)?;
                        break;
                    };
                    let (name, sep) = (&rest[..at], &rest[at..=at]);
                    push(&mut out, &rest[..=at])?;
                    rest = &rest[at + 1..];
                    if sep == "," {
                        continue;
                    }
                    if let Some(quoted) = rest.strip_prefix('"') {
                        let Some(end) = quoted.find('"') else {
                            push(&mut out, rest)?;
                            break;
                        };
                        push(&mut out, "\"")?;
                        if name.trim() == "URI" {
                            reference(&mut out, &quoted[..end])?;
                        } else {
                            push(&mut out, &quoted[..end])?;
                        }
                        push(&mut out, "\"")?;
                        rest = &quoted[end + 1..];
                    } else {
                        let end = rest.find(',').unwrap_or(rest.len());
                        push(&mut out, &rest[..end])?;
                        rest = &rest[end..];
                    }
                    if let Some(next) = rest.strip_prefix(',') {
                        push(&mut out, ",")?;
                        rest = next;
                    }
                }
                push(&mut out, ending)?;
            } else {
                reference(&mut out, trimmed)?;
                push(&mut out, ending)?;
            }
        }
        Ok(())
    };
    match go() {
        Err(refused) => refused,
        Ok(()) if changed => Localized::Rewritten(out),
        Ok(()) => Localized::Unchanged,
    }
}

/// Whether a failed `cache.put` is the body transfer breaking (the browser
/// rejects with a `TypeError`) rather than the store refusing it (quota and
/// the like, which a retry cannot mend).
pub fn put_is_retryable(error_name: &str) -> bool {
    matches!(error_name, "TypeError" | "NetworkError")
}

/// Seconds to wait before retry number `attempt` (1-based) of one file, or
/// `None` once the attempts are used up.
pub fn retry_delay_secs(attempt: u32) -> Option<u64> {
    const DELAYS: [u64; 6] = [1, 2, 4, 8, 15, 30];
    DELAYS.get(attempt.checked_sub(1)? as usize).copied()
}

/// The device token a download run for `owner` may send: the stored token,
/// only while the user stored with it is `owner`. `token` and `token_user`
/// come from one read of the one token file, so a sign-in landing between
/// two reads cannot pair one user's token with another user's run. Fails
/// closed: Err names the refusal, `no_token`, `token_user_unknown` (a token
/// whose user is not stored yet, as during a sign-in) or
/// `token_owner_mismatch` with both internal ids.
pub fn token_for_owner(
    token: Option<&str>,
    token_user: Option<&str>,
    owner: &str,
) -> Result<String, String> {
    let Some(token) = token else {
        return Err(format!("no_token owner={owner}"));
    };
    match token_user {
        None => Err(format!("token_user_unknown owner={owner}")),
        Some(user) if user != owner => Err(format!(
            "token_owner_mismatch owner={owner} token_user={user}"
        )),
        Some(_) => Ok(token.to_owned()),
    }
}

/// Whether a failed fetch is worth another try: no answer at all (`None`),
/// a segment not ready yet (404) or a busy server (5xx).
pub fn is_retryable(status: Option<u16>) -> bool {
    match status {
        None => true,
        Some(s) => s == 404 || (500..600).contains(&s),
    }
}

/// Whether a fetch's last answer was the server's own failure (5xx), the only
/// answer that lets a download go without a short tail (B1484).
pub fn is_server_failure(status: Option<u16>) -> bool {
    status.is_some_and(|s| (500..600).contains(&s))
}

/// `files` that `cached` does not hold yet, in order: what a restarted
/// download still has to fetch.
pub fn missing_files(files: &[String], cached: &std::collections::HashSet<String>) -> Vec<String> {
    files
        .iter()
        .filter(|f| !cached.contains(*f))
        .cloned()
        .collect()
}

/// Files of an earlier plan that the new plan no longer names: a retry whose
/// plan changed must not leave them in the cache.
pub fn stale_files(old: &[String], new: &[String]) -> Vec<String> {
    let keep: std::collections::HashSet<&String> = new.iter().collect();
    old.iter().filter(|f| !keep.contains(f)).cloned().collect()
}

/// Whether progress is due to be saved: at most once a second.
pub fn progress_due(last_saved_ms: f64, now_ms: f64) -> bool {
    now_ms - last_saved_ms >= 1_000.0
}

/// The record of `item` for `user`, if any.
pub fn find<'a>(list: &'a [KeptVideo], user: &str, item: &str) -> Option<&'a KeptVideo> {
    list.iter().find(|v| v.user == user && v.item == item)
}

/// Refuses a second download of an item already kept or in progress; a
/// failed one may be started again.
pub fn check_not_kept(list: &[KeptVideo], user: &str, item: &str) -> Result<(), KeepVideoRefusal> {
    match find(list, user, item) {
        Some(v) if !matches!(v.state, KeptState::Failed { .. }) => {
            Err(KeepVideoRefusal::AlreadyKept {
                item: item.to_owned(),
            })
        }
        _ => Ok(()),
    }
}

/// Puts `video` at the front (newest first), replacing the record of the
/// same user and item.
pub fn insert_front(list: &mut Vec<KeptVideo>, video: KeptVideo) {
    list.retain(|v| !(v.user == video.user && v.item == video.item));
    list.insert(0, video);
}

/// Deletes the record of `item` for `user`, returning it.
pub fn take(list: &mut Vec<KeptVideo>, user: &str, item: &str) -> Option<KeptVideo> {
    let at = list.iter().position(|v| v.user == user && v.item == item)?;
    Some(list.remove(at))
}

/// Bytes `user`'s videos hold, leaving out `except` (the item being
/// started, whose old record must not count against itself).
pub fn used_by(list: &[KeptVideo], user: &str, except: Option<&str>) -> u64 {
    list.iter()
        .filter(|v| v.user == user && Some(v.item.as_str()) != except)
        .map(KeptVideo::bytes)
        .sum()
}

/// Bytes `user`'s videos hold or have promised to hold, for admission: a
/// download in progress counts at the larger of what it fetched and what it
/// estimated, so two started together cannot both claim the same room.
/// `except` is left out (the item being started).
pub fn reserved_by(list: &[KeptVideo], user: &str, except: Option<&str>) -> u64 {
    list.iter()
        .filter(|v| v.user == user && Some(v.item.as_str()) != except)
        .map(|v| match v.state {
            KeptState::Downloading { bytes, .. } => bytes.max(v.estimated_bytes),
            _ => v.bytes(),
        })
        .sum()
}

/// Whether a download still has to pass admission: a new one, or a restart
/// of one that closed before its plan was admitted (no estimate recorded).
pub fn needs_admission(resume: bool, recorded_estimate: u64) -> bool {
    !resume || recorded_estimate == 0
}

/// What a download still needs room for: its estimate less what is stored.
pub fn still_needed(estimate: u64, stored: u64) -> u64 {
    estimate.saturating_sub(stored)
}

/// The downloads a page load must restart: the page closed mid-download.
pub fn interrupted(list: &[KeptVideo]) -> Vec<KeptVideo> {
    list.iter()
        .filter(|v| matches!(v.state, KeptState::Downloading { .. }))
        .cloned()
        .collect()
}

/// A new record in the Downloading state, from the request.
pub fn new_record(request: &KeepVideoRequest, saved_at: String) -> KeptVideo {
    KeptVideo {
        item: request.item.clone(),
        version: request.version.clone(),
        user: request.user.clone(),
        title: request.title.clone(),
        kind: request.kind.clone(),
        runtime_ms: request.runtime_ms,
        master_url: request.master_url.clone(),
        audio: request.audio,
        subtitles: request.subtitles.clone(),
        files: Vec::new(),
        quality_bps: request.quality_bps,
        estimated_bytes: 0,
        state: KeptState::Downloading {
            done: 0,
            total: 0,
            bytes: 0,
        },
        position_ms: 0,
        saved_at,
        estimate_from_adoption: false,
        stale_on_disk: 0,
        transferred: None,
        halt: None,
    }
}

/// The play session a start under `request` renews when `old` is a stopped
/// download of the same stream (ADR 0148): same version and quality, files
/// on the device, and a master URL that differs from the stored one only in
/// its `PlaySessionId`. The stored keys are then kept and fetched under the
/// returned session; `None` starts afresh as before.
pub fn renewal(old: &KeptVideo, request: &KeepVideoRequest) -> Option<String> {
    use pharos_hls::offline::{play_session, rebind};
    if old.ready() || old.files.is_empty() {
        return None;
    }
    if old.version != request.version || old.quality_bps != request.quality_bps {
        return None;
    }
    let live = play_session(&request.master_url)?;
    play_session(&old.master_url)?;
    (rebind(&old.master_url, live) == request.master_url).then(|| live.to_owned())
}

/// The record a renewing start puts in place of `old`: the request's
/// settings, the stored keys and the room already admitted.
pub fn renewed_record(old: &KeptVideo, request: &KeepVideoRequest, saved_at: String) -> KeptVideo {
    let mut record = new_record(request, saved_at);
    record.master_url = old.master_url.clone();
    record.files = old.files.clone();
    record.estimated_bytes = old.estimated_bytes;
    record.estimate_from_adoption = old.estimate_from_adoption;
    record.position_ms = old.position_ms;
    record
}

/// Puts a planned download's files and estimate on its record, and its
/// progress at zero, only while it is still downloading: a pause that landed
/// while the plan was made stays paused. Whether it is still downloading.
pub fn apply_plan(v: &mut KeptVideo, files: Vec<String>, estimate: u64, total: u32) -> bool {
    v.files = files;
    v.estimated_bytes = estimate;
    let running = matches!(v.state, KeptState::Downloading { .. });
    if running {
        v.state = KeptState::Downloading {
            done: 0,
            total,
            bytes: 0,
        };
    }
    running
}

/// Which run owns each download, by user and item: a start claims the item
/// under a new id, and only the run holding the current id may fetch for it,
/// publish its progress or end it. An older run (a paused download started
/// again) sees its id is stale and stops without touching its successor.
#[derive(Debug, Default)]
pub struct RunIds {
    last: u64,
    current: std::collections::HashMap<(String, String), u64>,
    /// The cache writes in flight, per item and run: a write the browser has
    /// started cannot be cancelled, so a successor waits for a superseded
    /// run's before it writes the same keys.
    puts: std::collections::HashMap<(String, String, u64), u32>,
}

impl RunIds {
    /// A new id for `user`'s `item`, replacing the one before it.
    pub fn claim(&mut self, user: &str, item: &str) -> u64 {
        self.last += 1;
        self.current
            .insert((user.to_owned(), item.to_owned()), self.last);
        self.last
    }

    /// Whether `run` still owns the item.
    pub fn is_current(&self, user: &str, item: &str, run: u64) -> bool {
        self.current.get(&(user.to_owned(), item.to_owned())) == Some(&run)
    }

    /// `run` starts a cache write for its item.
    pub fn begin_put(&mut self, user: &str, item: &str, run: u64) {
        *self
            .puts
            .entry((user.to_owned(), item.to_owned(), run))
            .or_default() += 1;
    }

    /// `run`'s cache write settled, however it ended.
    pub fn end_put(&mut self, user: &str, item: &str, run: u64) {
        let key = (user.to_owned(), item.to_owned(), run);
        if let Some(n) = self.puts.get_mut(&key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.puts.remove(&key);
            }
        }
    }

    /// Whether another run of the item still has a cache write in flight:
    /// `run` must not write the same keys until it settles.
    pub fn put_in_flight_from_another(&self, user: &str, item: &str, run: u64) -> bool {
        self.puts
            .keys()
            .any(|(u, i, r)| u == user && i == item && *r != run)
    }

    /// Ends `run`'s ownership; whether it held it (a stale run did not).
    pub fn release(&mut self, user: &str, item: &str, run: u64) -> bool {
        let key = (user.to_owned(), item.to_owned());
        if self.current.get(&key) == Some(&run) {
            self.current.remove(&key);
            return true;
        }
        false
    }
}

/// Runs its closure when dropped: a count taken for a write that the
/// browser may still be making is given back by whoever owns this, whether
/// the future that started the write finished or was dropped.
pub struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> OnDrop<F> {
    pub fn new(f: F) -> Self {
        Self(Some(f))
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// The task that gives a write's count back: it waits for the browser's
/// write (`settled`) and only then drops `guard`. It runs on its own, so a
/// caller dropped while the write is pending (a sibling failed) does not
/// release the count early: the write still runs, and a successor stays
/// fenced until it settles. Generic over the future so the host tests it.
pub async fn release_when_settled<S, F>(settled: S, guard: OnDrop<F>)
where
    S: std::future::Future,
    F: FnOnce(),
{
    let _ = settled.await;
    drop(guard);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    /// A download is Ready only when the shell holds the page and the wasm
    /// that play it offline (ADR-0165): the check names what is missing.
    #[test]
    fn the_app_shell_must_hold_the_page_and_its_wasm() {
        let keys = |list: &[&str]| list.iter().map(|k| (*k).to_owned()).collect::<Vec<_>>();
        let shell = "pharos-shell-1";
        assert_eq!(
            shell_holds_app(
                shell,
                &keys(&[
                    "https://h.example/ui/",
                    "https://h.example/ui/assets/pharos-ui-web_bg-1.wasm",
                ])
            ),
            Ok(())
        );
        assert_eq!(
            shell_holds_app(shell, &keys(&["https://h.example/ui/"])),
            Err("app shell pharos-shell-1 has no wasm".to_owned())
        );
        assert_eq!(
            shell_holds_app(shell, &keys(&["https://h.example/ui/a.wasm"])),
            Err("app shell pharos-shell-1 has no page".to_owned())
        );
        assert_eq!(
            shell_holds_app(shell, &[]),
            Err("app shell pharos-shell-1 has no page or wasm".to_owned())
        );
    }

    /// CR 4666431623 / 4667502228: a write's count is given back by the task
    /// that owns the guard, not by the caller's future: a caller dropped
    /// mid-write (a sibling fetch failed) leaves the count until the write
    /// settles, and the settle releases it, so no successor waits forever.
    #[test]
    fn a_dropped_caller_does_not_leak_the_write_count() {
        let runs = std::rc::Rc::new(std::cell::RefCell::new(RunIds::default()));
        let old = runs.borrow_mut().claim("u", "1");
        runs.borrow_mut().begin_put("u", "1", old);
        let guard = OnDrop::new({
            let runs = runs.clone();
            move || runs.borrow_mut().end_put("u", "1", old)
        });
        let new = runs.borrow_mut().claim("u", "1");
        // The caller is gone; the write has not settled: still counted.
        assert!(runs.borrow().put_in_flight_from_another("u", "1", new));
        // The independent task finishes with the browser's write.
        drop(guard);
        assert!(!runs.borrow().put_in_flight_from_another("u", "1", new));
    }

    /// A write that settles when the test says so: the browser's promise.
    #[derive(Clone, Default)]
    struct Settle(std::rc::Rc<std::cell::Cell<bool>>);

    impl std::future::Future for Settle {
        type Output = ();
        fn poll(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<()> {
            if self.0.get() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        }
    }

    /// CR (kept_video_web.rs:405): the real settle task holds the count
    /// after its caller is dropped mid-write, and gives it back only once
    /// the write settles, so the successor is released then and not before.
    #[test]
    fn a_successor_is_released_only_after_the_write_settles() {
        use std::future::Future as _;
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let runs = std::rc::Rc::new(std::cell::RefCell::new(RunIds::default()));
        let old = runs.borrow_mut().claim("u", "1");
        runs.borrow_mut().begin_put("u", "1", old);
        let guard = OnDrop::new({
            let runs = runs.clone();
            move || runs.borrow_mut().end_put("u", "1", old)
        });
        let write = Settle::default();
        let mut task = std::pin::pin!(release_when_settled(write.clone(), guard));
        // The caller awaits the same write, is polled, then dropped because
        // a sibling file failed.
        let mut caller = Box::pin(write.clone());
        assert!(caller.as_mut().poll(&mut cx).is_pending());
        drop(caller);
        let new = runs.borrow_mut().claim("u", "1");
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert!(
            runs.borrow().put_in_flight_from_another("u", "1", new),
            "the successor ran while the write was pending"
        );
        // The browser settles the write; the task releases the successor.
        write.0.set(true);
        assert!(task.as_mut().poll(&mut cx).is_ready());
        assert!(!runs.borrow().put_in_flight_from_another("u", "1", new));
    }

    /// CR 4666431623: a superseded run's cache write that the browser
    /// already started cannot be cancelled; the successor waits for it
    /// rather than being overwritten, and a settled write frees it.
    #[test]
    fn a_successor_waits_for_a_superseded_runs_cache_write() {
        let mut runs = RunIds::default();
        let old = runs.claim("u", "1");
        runs.begin_put("u", "1", old);
        let new = runs.claim("u", "1");
        assert!(runs.put_in_flight_from_another("u", "1", new));
        // Its own write never blocks it, nor does another item's.
        assert!(!runs.put_in_flight_from_another("u", "1", old));
        assert!(!runs.put_in_flight_from_another("u", "2", new));
        runs.end_put("u", "1", old);
        assert!(!runs.put_in_flight_from_another("u", "1", new));
    }

    /// CR outside-diff (kept_video_web.rs:524): a short tail another playlist
    /// lists too is a file it needs whole, so it is not excused.
    #[test]
    fn a_short_tail_another_playlist_lists_is_not_excused() {
        let files = |u: &[&str]| u.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut tails: std::collections::HashSet<String> =
            ["a.m4s".to_owned(), "b.m4s".to_owned()].into();
        let dropped = keep_only_unshared_tails(
            &mut tails,
            &files(&["0.m4s", "a.m4s", "0.m4s", "a.m4s", "b.m4s"]),
        );
        assert_eq!(dropped, vec!["a.m4s".to_owned()]);
        assert_eq!(tails, ["b.m4s".to_owned()].into());
    }

    /// A plan lands on a download that was paused meanwhile without
    /// starting it again.
    #[test]
    fn a_plan_keeps_a_pause_that_landed_while_it_was_made() {
        let mut v = video("u", "1", KeptState::Ready);
        v.state = KeptState::Failed {
            reason: "paused".into(),
        };
        v.halt = Some(super::super::download_queue::Halt::Paused);
        assert!(!apply_plan(&mut v, vec!["a".into()], 9, 1));
        assert_eq!(v.halt, Some(super::super::download_queue::Halt::Paused));
        assert!(matches!(v.state, KeptState::Failed { .. }), "{:?}", v.state);
        assert_eq!((v.files.len(), v.estimated_bytes), (1, 9));
        v.state = KeptState::Downloading {
            done: 5,
            total: 9,
            bytes: 5,
        };
        assert!(apply_plan(&mut v, vec!["a".into()], 9, 1));
        assert_eq!(
            v.state,
            KeptState::Downloading {
                done: 0,
                total: 1,
                bytes: 0
            }
        );
    }

    /// An older run of an item does not own it once a newer one started.
    #[test]
    fn only_the_newest_run_of_an_item_owns_it() {
        let mut runs = RunIds::default();
        let old = runs.claim("u", "1");
        assert!(runs.is_current("u", "1", old));
        let new = runs.claim("u", "1");
        assert!(!runs.is_current("u", "1", old), "a stale run kept the item");
        assert!(runs.is_current("u", "1", new));
        assert!(!runs.release("u", "1", old), "a stale run released it");
        assert!(runs.is_current("u", "1", new));
        assert!(runs.release("u", "1", new));
        assert!(!runs.is_current("u", "1", new));
        assert!(!runs.is_current("v", "1", new));
    }

    /// Outside-diff item kept_video_disk.rs:2368: the limit holds while the
    /// rewrite is built. One byte short of the whole rewrite is `None`,
    /// and exactly its length fits.
    #[test]
    fn a_rebase_stops_at_its_limit() {
        let key = "/videos/7/hls/main.m3u8?s=1";
        let text = "#EXTINF:6.0,\n0.m4s?s=1\n";
        let server = "http://s:8096";
        let Localized::Rewritten(whole) = localize_playlist(text, key, true, server, usize::MAX)
        else {
            panic!("not rewritten");
        };
        assert_eq!(
            localize_playlist(text, key, true, server, whole.len()),
            Localized::Rewritten(whole.clone())
        );
        assert_eq!(
            localize_playlist(text, key, true, server, whole.len() - 1),
            Localized::TooLarge
        );
    }

    #[test]
    fn a_final_url_is_keyed_under_the_servers_base_path() {
        let moved = "http://s:8096/videos/7/hls/master.m3u8?s=1";
        assert_eq!(
            key_under_base("http://s:8096", moved).as_deref(),
            Some("/videos/7/hls/master.m3u8?s=1")
        );
        assert_eq!(
            key_under_base("http://s:8096/jf", "http://s:8096/jf/videos/7/a.m3u8?s=1").as_deref(),
            Some("/videos/7/a.m3u8?s=1")
        );
        assert_eq!(key_under_base("http://s:8096/jf", moved), None);
        assert_eq!(
            key_under_base("http://s:8096/jf", "http://s:8096/jfx/a.m3u8"),
            None
        );
    }

    /// CR 4638660953: an explicit default port is the same origin as none;
    /// another port is not.
    #[test]
    fn an_explicit_default_port_is_the_same_origin() {
        let server = "https://s.example/jf";
        assert_eq!(
            localize_playlist(
                "#EXTINF:6.0,\nhttps://s.example:443/jf/videos/1/0.m4s\n",
                "/videos/1/main.m3u8",
                false,
                server,
                usize::MAX
            ),
            Localized::Rewritten("#EXTINF:6.0,\n/videos/1/0.m4s\n".to_owned())
        );
        let other = "https://s.example:8443/jf/videos/1/0.m4s";
        assert_eq!(
            localize_playlist(
                &format!("#EXTINF:6.0,\n{other}\n"),
                "/videos/1/main.m3u8",
                false,
                server,
                usize::MAX
            ),
            Localized::NotLocal(other.to_owned())
        );
    }

    /// A base path with a character the client percent-encodes (`/café`) is
    /// held in its parsed, encoded form, as the response's is: a reference
    /// under it localizes whether it spells the character or its escape, by
    /// an absolute path and by a relative one, and one under another path
    /// does not.
    #[test]
    fn an_encoded_reference_under_an_encoded_base_path_localizes() {
        let server = "https://s.example/caf\u{e9}";
        let local =
            |text: &str| localize_playlist(text, "/videos/main.m3u8", false, server, usize::MAX);
        for reference in ["/caf%C3%A9/videos/1/0.m4s", "/caf\u{e9}/videos/1/0.m4s"] {
            assert_eq!(
                local(&format!("#EXTINF:6.0,\n{reference}\n")),
                Localized::Rewritten("#EXTINF:6.0,\n/videos/1/0.m4s\n".to_owned()),
                "{reference}"
            );
        }
        for reference in [
            "../../caf%C3%A9/videos/0.m4s",
            "../../caf\u{e9}/videos/0.m4s",
        ] {
            assert_eq!(
                local(&format!("#EXTINF:6.0,\n{reference}\n")),
                Localized::Rewritten("#EXTINF:6.0,\n/videos/0.m4s\n".to_owned()),
                "{reference}"
            );
        }
        assert!(
            matches!(
                local("#EXTINF:6.0,\n/cafe/videos/1/0.m4s\n"),
                Localized::NotLocal(_)
            ),
            "another path was taken for the base"
        );
    }

    /// CR 4644634634: an unmoved playlist's relative reference that names
    /// the base path itself resolves upstream to a key it would not reach
    /// offline: it is rewritten to that key. A plain sibling stays as
    /// written.
    #[test]
    fn a_relative_reference_through_the_base_path_is_rewritten_to_its_key() {
        let server = "https://s.example/jf";
        assert_eq!(
            localize_playlist(
                "#EXTINF:6.0,\n../../jf/videos/0.m4s\n#EXTINF:6.0,\n1.m4s\n",
                "/videos/main.m3u8",
                false,
                server,
                usize::MAX
            ),
            Localized::Rewritten("#EXTINF:6.0,\n/videos/0.m4s\n#EXTINF:6.0,\n1.m4s\n".to_owned())
        );
        assert_eq!(
            localize_playlist(
                "#EXTINF:6.0,\n0.m4s\n",
                "/videos/main.m3u8",
                false,
                server,
                usize::MAX
            ),
            Localized::Unchanged
        );
    }

    /// CR 4644634646: an encoded dot segment is a dot segment, as the
    /// WebView reads it: the key names the path it asks for. The query is
    /// kept, and a path with no dot segment is unchanged.
    #[test]
    fn an_encoded_dot_segment_is_removed_from_the_key() {
        assert_eq!(
            request_key("https://s.example/jf/videos/%2e/0.m4s?p=%2e"),
            "/jf/videos/0.m4s?p=%2e"
        );
        assert_eq!(
            request_key("https://s.example/jf/videos/x/%2E%2e/0.m4s"),
            "/jf/videos/0.m4s"
        );
        assert_eq!(
            key_under_base(
                "https://s.example/jf",
                "https://s.example/jf/videos/.%2e/v/0.m4s"
            ),
            Some("/v/0.m4s".to_owned())
        );
        assert_eq!(
            request_key("https://s.example/jf/videos/a%20b/0.m4s?q=1"),
            "/jf/videos/a%20b/0.m4s?q=1"
        );
    }

    /// CR 4638660955: a relative reference resolves against the URL the
    /// playlist was answered from, base path and all, before the key is
    /// taken. One that climbs out of the base path is not local; a sibling
    /// stays under it.
    #[test]
    fn a_relative_reference_resolves_against_the_upstream_url() {
        let server = "https://s.example/jf";
        let from = "/videos/main.m3u8";
        assert_eq!(
            localize_playlist("#EXTINF:6.0,\n0.m4s\n", from, true, server, usize::MAX),
            Localized::Rewritten("#EXTINF:6.0,\n/videos/0.m4s\n".to_owned())
        );
        assert_eq!(
            localize_playlist(
                "#EXTINF:6.0,\n../../x/0.m4s\n",
                from,
                true,
                server,
                usize::MAX
            ),
            Localized::NotLocal("../../x/0.m4s".to_owned()),
            "a reference outside the base path was kept"
        );
    }

    /// CR 4638660961: a comment line is kept verbatim, even one that holds
    /// `URI="..."`; tags still have theirs localized.
    #[test]
    fn a_playlist_comment_is_kept_verbatim() {
        let server = "https://s.example/jf";
        let text =
            "# see URI=\"https://elsewhere.example/x\"\n#EXT-X-MAP:URI=\"/jf/videos/1/init.mp4\"\n";
        assert_eq!(
            localize_playlist(text, "/videos/1/main.m3u8", false, server, usize::MAX),
            Localized::Rewritten(
                "# see URI=\"https://elsewhere.example/x\"\n#EXT-X-MAP:URI=\"/videos/1/init.mp4\"\n"
                    .to_owned()
            )
        );
    }

    /// CR 4646280263: an absolute URL's path is checked as a path: one
    /// that begins `//` is not read as a second authority, so it is not
    /// local, and an ordinary same-origin URL under the base still is.
    #[test]
    fn an_absolute_urls_double_slash_path_is_not_a_second_authority() {
        let server = "https://s.example/jf";
        let one = |r: &str| localize_playlist(r, "/videos/1/main.m3u8", false, server, usize::MAX);
        let r = "https://s.example//s.example/jf/videos/0.m4s";
        assert_eq!(one(r), Localized::NotLocal(r.to_owned()));
        assert_eq!(
            one("https://s.example/jf/videos/0.m4s"),
            Localized::Rewritten("/videos/0.m4s".to_owned())
        );
    }

    /// CR 4646280259: a relative reference's logged path is found before
    /// its query, so no query text reaches the log.
    #[test]
    fn a_relative_references_logged_path_holds_no_query() {
        assert_eq!(url_path("0.m4s?session=a/b"), "");
        assert_eq!(url_path("x/0.m4s?session=a/b#f/g"), "/0.m4s");
        assert_eq!(url_path("/videos/0.m4s?session=a/b"), "/videos/0.m4s");
    }

    /// CR 4646280242: a response URL is compared with the one asked for
    /// parsed: a path the client percent-encoded is no redirect, under a
    /// base whose path needs encoding too. A redirect inside the base still
    /// moves the key, and one out of it is refused.
    #[test]
    fn a_percent_encoded_response_url_is_not_a_redirect() {
        let base = "https://media.example/caf\u{e9}";
        let key = "/videos/1/main.m3u8?s=1";
        let asked = format!("{base}{key}");
        super::super::platform::take_info_lines();
        assert_eq!(
            landed(
                base,
                &asked,
                "https://media.example/caf%C3%A9/videos/1/main.m3u8?s=1",
                key
            ),
            Landed::Asked
        );
        assert!(super::super::platform::take_info_lines()
            .iter()
            .any(|l| l.contains("verdict=same reason=spelled_differently")));
        assert_eq!(
            landed(
                base,
                &asked,
                "https://media.example/caf%C3%A9/videos/2/main.m3u8?s=1",
                key
            ),
            Landed::Moved("/videos/2/main.m3u8?s=1".to_owned())
        );
        assert_eq!(
            landed(
                base,
                &asked,
                "https://media.example/other/videos/1/main.m3u8?s=1",
                key
            ),
            Landed::OutsideBase
        );
    }

    /// CR 4646045317: a redirect's final URL is normalized before its base
    /// is checked: a plain or encoded `..` that climbs out names no key,
    /// and one that stays inside names the key it resolves to.
    #[test]
    fn a_final_url_climbing_out_of_the_base_names_no_key() {
        let base = "https://s.example/jf";
        assert_eq!(
            key_under_base(base, "https://s.example/jf/../media/0.m4s"),
            None
        );
        assert_eq!(
            key_under_base(base, "https://s.example/jf/%2E%2E/media/0.m4s"),
            None
        );
        assert_eq!(
            key_under_base(base, "https://s.example/jf/videos/x/../0.m4s?s=1").as_deref(),
            Some("/videos/0.m4s?s=1")
        );
    }

    /// CR 4646045317: a percent-encoded `..` is resolved before the base
    /// path is checked, in a root-relative reference (either case) and in
    /// a relative one: one that climbs out of the base is refused and
    /// logged by its paths. An encoded `..` that stays inside the base is
    /// still accepted.
    #[test]
    fn an_encoded_dot_dot_out_of_the_base_is_not_local() {
        let server = "https://s.example/jf";
        let one = |r: &str| localize_playlist(r, "/videos/1/main.m3u8", false, server, usize::MAX);
        for r in [
            "/jf/%2e%2e/media/0.m4s",
            "/jf/%2E%2E/media/0.m4s",
            "../../../media/0.m4s",
            "%2e%2e/%2e%2e/%2E%2E/media/0.m4s",
        ] {
            super::super::platform::take_info_lines();
            assert_eq!(one(r), Localized::NotLocal(r.to_owned()), "{r}");
            assert!(
                super::super::platform::take_info_lines()
                    .iter()
                    .any(|l| l.contains(
                        "pharos: video playlist reference verdict=refused reason=outside_base_path"
                    ) && l.contains("resolved_path=/media/0.m4s")),
                "{r}: the refusal was not logged"
            );
        }
        assert_eq!(
            one("/jf/videos/x/%2e%2e/1/0.m4s"),
            Localized::Rewritten("/videos/1/0.m4s".to_owned())
        );
        // Relative and unmoved, it resolves to the same key: kept as written.
        assert_eq!(one("x/%2E%2E/0.m4s"), Localized::Unchanged);
    }

    /// CR 4647377545: encoded and literal dot segments are removed in one
    /// pass, in path order, as the client's URL parser does: `%2e%2e/..`
    /// climbs twice. Mixed forms that climb out of the base are refused,
    /// root-relative or relative, either order; one that stays inside
    /// names the key the client fetches.
    #[test]
    fn mixed_encoded_and_literal_dot_segments_resolve_in_one_pass() {
        let server = "https://s.example/jf";
        let one = |r: &str| localize_playlist(r, "/videos/1/main.m3u8", false, server, usize::MAX);
        for r in [
            "/jf/videos/%2e%2e/../media/0.m4s",
            "%2e%2e/../../media/0.m4s",
            "../%2E%2E/../media/0.m4s",
        ] {
            super::super::platform::take_info_lines();
            assert_eq!(one(r), Localized::NotLocal(r.to_owned()), "{r}");
            assert!(
                super::super::platform::take_info_lines()
                    .iter()
                    .any(|l| l.contains("reason=outside_base_path")
                        && l.contains("resolved_path=/media/0.m4s")),
                "{r}: the refusal was not logged"
            );
        }
        assert_eq!(
            one("/jf/videos/x/%2e%2e/../videos/1/0.m4s"),
            Localized::Rewritten("/videos/1/0.m4s".to_owned())
        );
        assert_eq!(
            key_under_base(server, "https://s.example/jf/videos/%2e%2e/../media/0.m4s"),
            None
        );
    }

    /// CR 4640611394: a root-relative reference is resolved before the
    /// base path is checked: one whose dot segments climb out of it is not
    /// local, and an ordinary one still is.
    #[test]
    fn a_root_relative_reference_climbing_out_of_the_base_is_not_local() {
        let server = "https://s.example/jf";
        let one = |r: &str| localize_playlist(r, "/videos/1/main.m3u8", false, server, usize::MAX);
        assert_eq!(
            one("/jf/../media/0.m4s"),
            Localized::NotLocal("/jf/../media/0.m4s".to_owned())
        );
        assert_eq!(
            one("/jf/videos/1/0.m4s"),
            Localized::Rewritten("/videos/1/0.m4s".to_owned())
        );
        assert_eq!(
            one("/jf/videos/x/../1/0.m4s?s=1"),
            Localized::Rewritten("/videos/1/0.m4s?s=1".to_owned())
        );
    }

    /// CR 4640611404: a key that would begin `//` names a host in a
    /// playlist, so it is refused; a single-slash key is kept.
    #[test]
    fn a_key_that_would_name_a_host_is_not_local() {
        let server = "https://s.example/jf";
        let one = |r: &str| localize_playlist(r, "/videos/1/main.m3u8", false, server, usize::MAX);
        assert_eq!(
            one("/jf//videos/1/0.m4s"),
            Localized::NotLocal("/jf//videos/1/0.m4s".to_owned())
        );
        assert_eq!(
            localize_playlist(
                "//videos/1/0.m4s",
                "/videos/1/main.m3u8",
                false,
                "https://s.example",
                usize::MAX
            ),
            Localized::NotLocal("//videos/1/0.m4s".to_owned())
        );
        assert_eq!(
            localize_playlist(
                "/videos/1/0.m4s",
                "/videos/1/main.m3u8",
                false,
                "https://s.example",
                usize::MAX
            ),
            Localized::Unchanged
        );
    }

    /// CR 4640611412: only an attribute named exactly `URI` is a reference.
    /// Client metadata whose name ends in `URI`, or a quoted value holding
    /// `URI="`, is kept as it is; a real `EXT-X-MAP` URI is still rewritten.
    #[test]
    fn only_an_attribute_named_uri_is_a_reference() {
        let server = "https://s.example/jf";
        let text = "#EXT-X-DATERANGE:ID=\"d\",X-COM-EXAMPLE-URI=\"https://elsewhere.example/x\",X-NOTE=\"a,URI=\"\n\
            #EXT-X-MAP:URI=\"/jf/videos/1/init.mp4\",BYTERANGE=\"10@0\"\n\
            #EXTINF:6.0,\n\
            /jf/videos/1/0.m4s\n";
        assert_eq!(
            localize_playlist(text, "/videos/1/main.m3u8", false, server, usize::MAX),
            Localized::Rewritten(
                "#EXT-X-DATERANGE:ID=\"d\",X-COM-EXAMPLE-URI=\"https://elsewhere.example/x\",X-NOTE=\"a,URI=\"\n\
                 #EXT-X-MAP:URI=\"/videos/1/init.mp4\",BYTERANGE=\"10@0\"\n\
                 #EXTINF:6.0,\n\
                 /videos/1/0.m4s\n"
                    .to_owned()
            )
        );
    }

    /// CR 4642574446: an `EXTINF` title is text, not an attribute list. A
    /// title reading like a `URI` attribute is kept verbatim, and an
    /// off-origin `EXT-X-MAP` URI is still refused.
    #[test]
    fn an_extinf_title_is_kept_verbatim() {
        let server = "https://s.example/jf";
        let text = "#EXTINF:6.0,URI=\"https://elsewhere.example/x\"\n\
            /jf/videos/1/0.m4s\n";
        assert_eq!(
            localize_playlist(text, "/videos/1/main.m3u8", false, server, usize::MAX),
            Localized::Rewritten(
                "#EXTINF:6.0,URI=\"https://elsewhere.example/x\"\n\
                 /videos/1/0.m4s\n"
                    .to_owned()
            )
        );
        let off = "#EXT-X-MAP:URI=\"https://elsewhere.example/init.mp4\"\n";
        assert_eq!(
            localize_playlist(off, "/videos/1/main.m3u8", false, server, usize::MAX),
            Localized::NotLocal("https://elsewhere.example/init.mp4".to_owned())
        );
    }

    #[test]
    fn a_redirected_playlist_names_its_files_by_absolute_path() {
        let master = "#EXTM3U\r\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",URI=\"../audio/a.m3u8?s=1\",NAME=\"x\"\r\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1\r\n\
            main.m3u8?s=1\r\n\
            \r\n\
            /already/absolute.m3u8?s=1\r\n\
            http://S:8096/videos/7/same.m3u8\r\n";
        assert_eq!(
            localize_playlist(
                master,
                "/videos/7/hls/master.m3u8?s=1",
                true,
                "http://s:8096",
                usize::MAX
            ),
            Localized::Rewritten(
            "#EXTM3U\r\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",URI=\"/videos/7/audio/a.m3u8?s=1\",NAME=\"x\"\r\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1\r\n\
            /videos/7/hls/main.m3u8?s=1\r\n\
            \r\n\
            /already/absolute.m3u8?s=1\r\n\
            /videos/7/same.m3u8\r\n"
                .to_owned()
            )
        );
        // A media playlist's init and segments, no final newline.
        assert_eq!(
            localize_playlist(
                "#EXT-X-MAP:URI=\"init.mp4?s=1\"\n#EXTINF:6.0,\n./0.m4s?s=1",
                "/videos/7/hls/main.m3u8?s=1",
                true,
                "http://s:8096",
                usize::MAX
            ),
            Localized::Rewritten(
                "#EXT-X-MAP:URI=\"/videos/7/hls/init.mp4?s=1\"\n#EXTINF:6.0,\n/videos/7/hls/0.m4s?s=1"
                    .to_owned()
            )
        );
    }

    /// Outside-diff items kept_video_disk.rs:3191 and :2344: a server under
    /// `/jf` names its files by absolute path or absolute URL with the base
    /// path in them. Stored, they name the keys (base path off), whether
    /// or not a redirect moved the playlist. Relative references stay. A
    /// file on another origin, or outside the base path, cannot be served
    /// offline.
    #[test]
    fn a_playlist_names_its_files_by_key_under_the_base_path() {
        let server = "https://s.example/jf";
        let media = "#EXT-X-MAP:URI=\"/jf/videos/1/init.mp4?s=1\"\n\
            #EXTINF:6.0,\nhttps://s.example/jf/videos/1/0.m4s?s=1\n\
            #EXTINF:6.0,\n//s.example/jf/videos/1/1.m4s?s=1\n\
            #EXTINF:6.0,\n2.m4s?s=1\n";
        assert_eq!(
            localize_playlist(media, "/videos/1/main.m3u8", false, server, usize::MAX),
            Localized::Rewritten(
                "#EXT-X-MAP:URI=\"/videos/1/init.mp4?s=1\"\n\
                #EXTINF:6.0,\n/videos/1/0.m4s?s=1\n\
                #EXTINF:6.0,\n/videos/1/1.m4s?s=1\n\
                #EXTINF:6.0,\n2.m4s?s=1\n"
                    .to_owned()
            )
        );
        assert_eq!(
            localize_playlist(
                "#EXTINF:6.0,\n0.m4s\n",
                "/videos/1/main.m3u8",
                false,
                server,
                usize::MAX
            ),
            Localized::Unchanged
        );
        for elsewhere in ["https://cdn.example/jf/0.m4s", "/other/0.m4s", "/jfx/0.m4s"] {
            assert_eq!(
                localize_playlist(
                    &format!("#EXTINF:6.0,\n{elsewhere}\n"),
                    "/videos/1/main.m3u8",
                    false,
                    server,
                    usize::MAX
                ),
                Localized::NotLocal(elsewhere.to_owned()),
                "{elsewhere}"
            );
        }
    }

    #[test]
    fn a_download_sends_the_token_only_for_the_user_it_belongs_to() {
        assert_eq!(
            token_for_owner(Some("tok"), Some("u1"), "u1"),
            Ok("tok".to_owned())
        );
        assert_eq!(
            token_for_owner(Some("tok"), Some("u2"), "u1"),
            Err("token_owner_mismatch owner=u1 token_user=u2".to_owned())
        );
        assert_eq!(
            token_for_owner(Some("tok"), None, "u1"),
            Err("token_user_unknown owner=u1".to_owned())
        );
        assert_eq!(
            token_for_owner(None, Some("u1"), "u1"),
            Err("no_token owner=u1".to_owned())
        );
    }

    /// A manifest written before a field existed still parses, and one
    /// written by a newer build (an extra field) does too: a manifest that
    /// does not parse holds its folder and blocks every admission. The
    /// fields that name the item and its files have no default.
    #[test]
    fn an_older_manifest_missing_later_fields_still_parses() {
        let old = r#"{"item":"7","user":"u1","master_url":"http://h/m.m3u8",
            "files":["http://h/m.m3u8"],"state":{"state":"ready"},
            "a_field_from_a_newer_build":1}"#;
        let v: KeptVideo = serde_json::from_str(old).unwrap();
        assert_eq!((v.item.as_str(), v.quality_bps, v.position_ms), ("7", 0, 0));
        assert!(v.subtitles.is_empty() && v.audio.is_none() && v.title.is_empty());
        assert!(v.ready());
        // What names the item or what it stored is not invented.
        for gone in ["item", "user", "master_url", "files", "state"] {
            let mut j: serde_json::Value = serde_json::from_str(old).unwrap();
            j.as_object_mut().unwrap().remove(gone);
            assert!(
                serde_json::from_value::<KeptVideo>(j).is_err(),
                "{gone} defaulted"
            );
        }
    }

    #[test]
    fn a_download_must_fit_under_the_cap_and_above_the_guard() {
        assert_eq!(fits(GIB, 0, 4 * GIB, 10 * GIB), Ok(()));
        assert_eq!(
            fits(2 * GIB, 3 * GIB, 4 * GIB, 10 * GIB),
            Err(KeepVideoRefusal::OverCap {
                needed: 2 * GIB,
                available: GIB
            })
        );
        assert!(matches!(
            fits(GIB, 0, 4 * GIB, 2 * GIB),
            Err(KeepVideoRefusal::LowSpace { .. })
        ));
    }

    #[test]
    fn the_quality_labels_are_distinct() {
        let labels: Vec<_> = QUALITY_CHOICES_BPS
            .iter()
            .map(|b| quality_label(*b))
            .collect();
        assert_eq!(
            labels,
            ["Small (1 Mbps)", "Medium (2 Mbps)", "Large (4 Mbps)"]
        );
    }

    /// A failed save puts the records back: the retry, without a reload,
    /// removes and persists them, and the reload finds none (CR on batch
    /// #1618). Disarm check: without the restore the retry finds nothing,
    /// saves nothing, and the reload brings the record back.
    #[test]
    fn a_failed_record_drop_is_retried_until_it_is_saved() {
        use std::cell::{Cell, RefCell};
        let list = RefCell::new(vec![
            video("alice", "a1", KeptState::Ready),
            video("bob", "b1", KeptState::Ready),
        ]);
        let stored = RefCell::new(list.borrow().clone());
        let fail = Cell::new(true);
        let edit = |f: &mut dyn FnMut(&mut Vec<KeptVideo>)| f(&mut list.borrow_mut());
        let save = || {
            if fail.get() {
                return Err("quota".to_owned());
            }
            *stored.borrow_mut() = list.borrow().clone();
            Ok(())
        };
        let items = ["a1".to_owned()];
        assert!(drop_finished_records("alice", &items, &edit, save).is_err());
        assert_eq!(list.borrow().len(), 2, "put back");
        fail.set(false);
        assert!(drop_finished_records("alice", &items, &edit, save).is_ok());
        // The reload: what storage holds.
        let reloaded: Vec<String> = stored.borrow().iter().map(|v| v.item.clone()).collect();
        assert_eq!(reloaded, ["b1"]);
    }

    /// A download still running keeps a claim's clearing listed, so it is
    /// cleared again once it stops (CR on batch #1618); another account's,
    /// or a finished or failed one, does not.
    #[test]
    fn a_running_download_keeps_the_clearing_listed() {
        let running = KeptState::Downloading {
            done: 1,
            total: 3,
            bytes: 10,
        };
        let list = vec![
            video("alice", "a1", KeptState::Ready),
            video("alice", "a2", KeptState::Failed { reason: "x".into() }),
            video("bob", "b1", running.clone()),
        ];
        let writing = |_: &str| true;
        assert!(clearing_may_finish(&list, "alice", &writing).is_ok());
        let mut list = list;
        list.push(video("alice", "a3", running));
        let e = clearing_may_finish(&list, "alice", &writing).unwrap_err();
        assert!(e.contains("item=a3"), "{e}");
        // Waiting to open the cache (a returning account's new download):
        // it writes only after the clearing, so it holds nothing (CR on
        // batch #1618). Disarm check: counting every Downloading record,
        // this is Err.
        assert!(clearing_may_finish(&list, "alice", &|_| false).is_ok());
    }

    /// A download that turns Ready while the cache delete runs lost files
    /// to it: read after the delete, it goes and the clearing finishes; one
    /// still running holds a claim's clearing (CR on batch #1618: the
    /// Ready records were read before the delete, so a1 stayed).
    #[test]
    fn a_download_finished_during_the_delete_is_cleared_with_it() {
        use std::cell::RefCell;
        let list = RefCell::new(vec![
            video(
                "alice",
                "a1",
                KeptState::Downloading {
                    done: 1,
                    total: 2,
                    bytes: 5,
                },
            ),
            video("bob", "b1", KeptState::Ready),
        ]);
        let stored = RefCell::new(list.borrow().clone());
        let edit = |f: &mut dyn FnMut(&mut Vec<KeptVideo>)| f(&mut list.borrow_mut());
        let save = || {
            *stored.borrow_mut() = list.borrow().clone();
            Ok(())
        };
        // The delete runs; a1 finishes meanwhile.
        list.borrow_mut()[0].state = KeptState::Ready;
        let writing = |_: &str| true;
        assert!(settle_cleared_records("alice", edit, save, &writing).is_ok());
        let kept: Vec<String> = stored.borrow().iter().map(|v| v.item.clone()).collect();
        assert_eq!(kept, ["b1"]);
        // Still running when the delete settles: a claim's clearing waits.
        list.borrow_mut().push(video(
            "alice",
            "a2",
            KeptState::Downloading {
                done: 0,
                total: 2,
                bytes: 0,
            },
        ));
        // Any clearing, a returning account's open's too (CR on batch
        // #1618: that one skipped the check).
        assert!(settle_cleared_records("alice", edit, || Ok(()), &writing).is_err());
        assert!(
            settle_cleared_records("alice", edit, || Ok(()), &|_| false).is_ok(),
            "a2 only waits for the cache"
        );
    }

    /// Two overlapping runs of one download: the first to end leaves the
    /// other registered (CR on batch #1618). Disarm check: removing the
    /// key outright drops the second run's registration.
    #[test]
    fn an_overlapping_run_stays_a_writer_until_it_ends() {
        let key = ("alice".to_owned(), "a1".to_owned());
        let mut writers = std::collections::HashMap::new();
        *writers.entry(key.clone()).or_insert(0) += 1;
        *writers.entry(key.clone()).or_insert(0) += 1;
        leave_writers(&mut writers, &key);
        assert!(writers.contains_key(&key), "the successor still writes");
        leave_writers(&mut writers, &key);
        assert!(writers.is_empty());
    }

    /// An open already issued, whose answer the browser holds back while a
    /// clearing that started after it settles: the run is a writer from
    /// before the open, so that clearing keeps the account listed and no
    /// Ready can land over files it took (CR on batch #1618). Disarm
    /// check: registering after the open resolves, the settle is Ok.
    #[tokio::test]
    async fn an_open_in_flight_holds_a_later_clearing() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let writers: Rc<RefCell<std::collections::HashMap<(String, String), u32>>> = Rc::default();
        let key = ("alice".to_owned(), "a1".to_owned());
        let (answer, held) = tokio::sync::oneshot::channel::<()>();
        let local = tokio::task::LocalSet::new();
        let run = {
            let (writers, key) = (writers.clone(), key.clone());
            local.spawn_local(async move {
                open_as_writer(
                    async { Ok(()) },
                    || *writers.borrow_mut().entry(key).or_insert(0) += 1,
                    || async move { held.await.map_err(|e| e.to_string()) },
                )
                .await
            })
        };
        local
            .run_until(async {
                tokio::task::yield_now().await;
                let list = RefCell::new(vec![video(
                    "alice",
                    "a1",
                    KeptState::Downloading {
                        done: 0,
                        total: 2,
                        bytes: 0,
                    },
                )]);
                let edit = |f: &mut dyn FnMut(&mut Vec<KeptVideo>)| f(&mut list.borrow_mut());
                let writing = |item: &str| {
                    writers
                        .borrow()
                        .contains_key(&("alice".to_owned(), item.to_owned()))
                };
                assert!(
                    settle_cleared_records("alice", edit, || Ok(()), &writing).is_err(),
                    "the open in flight holds the clearing"
                );
                answer.send(()).unwrap();
                assert!(run.await.unwrap().is_ok());
            })
            .await;
        assert_eq!(writers.borrow().get(&key), Some(&1));
    }

    fn video(user: &str, item: &str, state: KeptState) -> KeptVideo {
        new_record(
            &KeepVideoRequest {
                item: item.into(),
                version: String::new(),
                user: user.into(),
                title: "t".into(),
                kind: "movie".into(),
                runtime_ms: 1,
                master_url: "/videos/x/master.m3u8".into(),
                audio: None,
                subtitles: vec![],
                quality_bps: DEFAULT_QUALITY_BPS,
            },
            "2026-01-01T00:00:00Z".into(),
        )
        .with_state(state)
    }

    impl KeptVideo {
        fn with_state(mut self, state: KeptState) -> Self {
            self.state = state;
            self
        }
    }

    #[test]
    fn urls_become_absolute_keys() {
        assert_eq!(
            absolute_url("https://h", "/videos/1/m.m3u8?a=b"),
            "https://h/videos/1/m.m3u8?a=b"
        );
        assert_eq!(absolute_url("https://h/", "/x"), "https://h/x");
        assert_eq!(absolute_url("https://h", "https://o/y"), "https://o/y");
        assert_eq!(
            url_path("https://h/videos/1/0.m4s?PlaySessionId=z"),
            "/videos/1/0.m4s"
        );
        assert_eq!(url_path("/videos/1/0.m4s?a"), "/videos/1/0.m4s");
    }

    #[test]
    fn retries_back_off_then_stop() {
        let delays: Vec<_> = (1..=7).map(retry_delay_secs).collect();
        assert_eq!(
            delays,
            [Some(1), Some(2), Some(4), Some(8), Some(15), Some(30), None]
        );
        assert_eq!(retry_delay_secs(0), None);
        assert!(is_retryable(None) && is_retryable(Some(404)) && is_retryable(Some(500)));
        assert!(!is_retryable(Some(403)) && !is_retryable(Some(401)));
    }

    #[test]
    fn only_the_servers_own_failure_lets_a_short_tail_go() {
        // V1475: an ended session (401) or a lost network keeps the tail owed.
        assert!(is_server_failure(Some(500)) && is_server_failure(Some(503)));
        assert!(!is_server_failure(Some(401)) && !is_server_failure(Some(404)));
        assert!(!is_server_failure(None));
    }

    #[test]
    fn a_restart_skips_what_is_cached() {
        let files: Vec<String> = ["a", "b", "c"].map(String::from).into();
        let cached = ["a", "c"].map(String::from).into();
        assert_eq!(missing_files(&files, &cached), ["b"]);
    }

    #[test]
    fn progress_is_saved_once_a_second() {
        assert!(!progress_due(0.0, 999.0));
        assert!(progress_due(0.0, 1_000.0));
    }

    #[test]
    fn records_are_per_user_and_replace_by_item() {
        let mut list = vec![];
        insert_front(&mut list, video("u1", "a", KeptState::Ready));
        insert_front(&mut list, video("u2", "a", KeptState::Ready));
        insert_front(
            &mut list,
            video("u1", "a", KeptState::Failed { reason: "x".into() }),
        );
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].user, "u1");
        assert!(
            check_not_kept(&list, "u1", "a").is_ok(),
            "failed may restart"
        );
        assert!(matches!(
            check_not_kept(&list, "u2", "a"),
            Err(KeepVideoRefusal::AlreadyKept { .. })
        ));
        assert!(check_not_kept(&list, "u1", "b").is_ok());
        assert!(take(&mut list, "u2", "a").is_some());
        assert!(take(&mut list, "u2", "a").is_none());
    }

    #[test]
    fn used_bytes_leave_out_the_item_being_started() {
        let mut a = video("u", "a", KeptState::Ready);
        a.estimated_bytes = 10;
        let mut b = video(
            "u",
            "b",
            KeptState::Downloading {
                done: 1,
                total: 2,
                bytes: 5,
            },
        );
        b.estimated_bytes = 99;
        let list = vec![a, b];
        assert_eq!(used_by(&list, "u", None), 15);
        assert_eq!(used_by(&list, "u", Some("b")), 10);
        assert_eq!(used_by(&list, "other", None), 0);
        assert_eq!(interrupted(&list).len(), 1);
    }

    #[test]
    fn a_request_key_is_the_path_and_query_whatever_the_spelling() {
        let k = "/videos/1/0.m4s?PlaySessionId=z";
        assert_eq!(request_key(k), k);
        assert_eq!(
            request_key("https://h:8096/videos/1/0.m4s?PlaySessionId=z#f"),
            k
        );
        assert_eq!(request_key("videos/1/0.m4s?PlaySessionId=z"), k);
        assert_eq!(request_key("http://h"), "/");
        // No path: the query stays, under `/`, as the slash spelling has it.
        assert_eq!(
            request_key("https://h?PlaySessionId=z"),
            request_key("/?PlaySessionId=z")
        );
        assert_eq!(
            request_key("https://h:8096?PlaySessionId=z#f"),
            "/?PlaySessionId=z"
        );
        assert_eq!(request_key("https://h#f"), "/");
        // A `/` inside a query with no path before it is not the path.
        assert_eq!(request_key("https://h?next=/a"), "/?next=/a");
        assert_eq!(url_path("https://h?next=/a"), "");
        // A `://` inside the query is not a scheme.
        let redirect = "/videos/1/0.m4s?next=https://x.test/a&PlaySessionId=z";
        assert_eq!(request_key(redirect), redirect);
        assert_eq!(url_path(redirect), "/videos/1/0.m4s");
        assert_eq!(
            request_key("https://h/videos/1/0.m4s?next=https://x.test/a"),
            "/videos/1/0.m4s?next=https://x.test/a"
        );
        assert_eq!(
            absolute_url("https://h", redirect),
            format!("https://h{redirect}")
        );
    }

    #[test]
    fn a_stored_file_is_answered_with_the_type_its_key_names() {
        for (key, want) in [
            ("/videos/1/master.m3u8?a=b", "application/vnd.apple.mpegurl"),
            (
                "/videos/1/h264cmaf/main.m3u8",
                "application/vnd.apple.mpegurl",
            ),
            ("/videos/1/init.mp4?a=b.ts", "video/mp4"),
            ("/videos/1/0.m4s?a=b", "video/mp4"),
            ("/hls1/main/0.ts", "video/mp2t"),
            ("/videos/1/subtitles/3/stream.vtt", "text/vtt"),
            ("/videos/1/stream", "application/octet-stream"),
        ] {
            assert_eq!(content_type_for(key), want, "{key}");
        }
    }

    #[test]
    fn requests_are_classed_and_logged_by_how_often_they_come() {
        let cases = [
            (
                "/videos/1/master.m3u8?p=1",
                RequestClass::Master,
                Some(Loudness::Info),
            ),
            (
                "/videos/1/h264cmaf/main.m3u8?p=1",
                RequestClass::Playlist,
                Some(Loudness::Info),
            ),
            (
                "/videos/1/h264cmaf/init.mp4?p=1",
                RequestClass::Init,
                Some(Loudness::Debug),
            ),
            (
                "/videos/1/h264cmaf/7.m4s?p=1",
                RequestClass::Segment,
                Some(Loudness::Debug),
            ),
            (
                "/hls1/main/7.ts",
                RequestClass::Segment,
                Some(Loudness::Debug),
            ),
            (
                "/videos/1/subtitles/3/stream.vtt",
                RequestClass::Subtitle,
                Some(Loudness::Debug),
            ),
            ("/Items/1/Images/Primary", RequestClass::Other, None),
        ];
        for (key, class, loud) in cases {
            assert_eq!(request_class(key), class, "{key}");
            assert_eq!(loudness(class), loud, "{key}");
        }
    }

    #[test]
    fn the_request_labels_are_distinct_and_the_line_hides_the_query() {
        let mut labels = vec![
            RequestClass::Master.label(),
            RequestClass::Playlist.label(),
            RequestClass::Init.label(),
            RequestClass::Segment.label(),
            RequestClass::Subtitle.label(),
            RequestClass::Other.label(),
            Verdict::ServedOffline.label(),
            Verdict::Network.label(),
        ];
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), 8);
        let line = request_line(
            "/videos/1/7.m4s?PlaySessionId=secret",
            Verdict::ServedOffline,
            99,
        );
        assert_eq!(
            line,
            "pharos: video request class=segment verdict=served_offline bytes=99 url_path=/videos/1/7.m4s"
        );
    }

    #[test]
    fn the_cache_is_named_for_the_user() {
        assert_eq!(cache_name("ab"), "pharos-videos-ab");
    }

    /// The worker is JavaScript the page cannot call, so pin the contract
    /// the two share: the cache prefix, the message, the path it serves.
    #[test]
    fn the_service_worker_serves_the_video_caches_by_exact_url() {
        let sw = include_str!("../../assets/sw.js");
        assert!(sw.contains(&format!("const VIDEO_PREFIX = \"{CACHE_PREFIX}\"")));
        assert!(
            sw.contains("\"/ui/assets/vendor/\""),
            "the vendored subtitle renderer is cached"
        );
        assert!(sw.contains("\"videos-changed\""));
        assert!(sw.contains("const keys = [request.url];"));
        assert!(sw.contains("cache.match(key, { ignoreVary: true })"));
        // B1507: the master the engine asks for (`abr=1`) finds the one the
        // download stored, as `without_abr` does on the phone.
        assert!(sw.contains("const stored = withoutAbr(request.url);"));
        assert!(sw.contains(r#"params.filter((p) => p !== "abr=1")"#));
        assert!(
            !sw.contains("ignoreSearch"),
            "the query names the play session"
        );
        assert!(sw.contains("__PHAROS_BUNDLE_HASH__") && sw.contains("__PHAROS_PRECACHE__"));
    }

    #[test]
    fn a_download_in_progress_reserves_its_estimate() {
        let mut a = video(
            "u",
            "a",
            KeptState::Downloading {
                done: 1,
                total: 9,
                bytes: 5,
            },
        );
        a.estimated_bytes = 100;
        let mut b = video(
            "u",
            "b",
            KeptState::Downloading {
                done: 9,
                total: 9,
                bytes: 120,
            },
        );
        b.estimated_bytes = 100;
        let list = vec![a, b];
        assert_eq!(reserved_by(&list, "u", None), 220);
        assert_eq!(reserved_by(&list, "u", Some("a")), 120);
        assert_eq!(
            used_by(&list, "u", None),
            125,
            "display counts fetched bytes"
        );
    }

    #[test]
    fn a_restart_is_admitted_only_when_it_never_was() {
        assert!(needs_admission(false, 500));
        assert!(needs_admission(true, 0));
        assert!(!needs_admission(true, 500));
        assert_eq!(still_needed(100, 30), 70);
        assert_eq!(still_needed(100, 130), 0);
    }

    #[test]
    fn only_a_broken_transfer_is_retried_when_storing() {
        assert!(put_is_retryable("TypeError"));
        assert!(put_is_retryable("NetworkError"));
        assert!(!put_is_retryable("QuotaExceededError"));
        assert!(!put_is_retryable("InvalidStateError"));
    }

    #[test]
    fn a_changed_plan_drops_the_old_files() {
        let old: Vec<String> = ["a", "b", "c"].map(String::from).into();
        let new: Vec<String> = ["b", "d"].map(String::from).into();
        assert_eq!(stale_files(&old, &new), ["a", "c"]);
        assert!(stale_files(&[], &new).is_empty());
    }

    #[test]
    fn the_stored_cap_is_a_choice_or_the_default() {
        assert_eq!(cap_from_stored(None), DEFAULT_CAP_BYTES);
        assert_eq!(cap_from_stored(Some("64")), 64 * GIB);
        assert_eq!(cap_from_stored(Some("3")), DEFAULT_CAP_BYTES);
        assert_eq!(cap_from_stored(Some("lots")), DEFAULT_CAP_BYTES);
    }

    #[test]
    fn cap_options_round_trip_and_press_only_a_choice() {
        for (value, label) in cap_options() {
            let bytes = cap_from_option(&value).unwrap();
            assert_eq!(cap_selected(bytes), value);
            assert_eq!(label, format!("{value} GiB"));
        }
        assert_eq!(cap_selected(DEFAULT_CAP_BYTES), "4");
        assert_eq!(cap_selected(GIB), "");
        assert_eq!(cap_from_option("1"), None);
    }

    #[test]
    fn a_store_without_a_cap_setting_refuses_and_names_the_value() {
        struct Fixed;
        impl VideoStore for Fixed {
            fn videos(&self, _: &str) -> Vec<KeptVideo> {
                vec![]
            }
            fn start(&self, _: KeepVideoRequest) -> Result<(), KeepVideoRefusal> {
                Ok(())
            }
            fn remove(&self, _: &str, _: &str) {}
            fn save_position(&self, _: &str, _: &str, _: u64) {}
            fn cap_bytes(&self) -> u64 {
                DEFAULT_CAP_BYTES
            }
            fn used_bytes(&self, _: &str) -> u64 {
                0
            }
            fn free_bytes(&self) -> u64 {
                0
            }
        }
        let err = Fixed.set_cap_bytes(8 * GIB).unwrap_err();
        assert!(err.contains(&(8 * GIB).to_string()), "{err}");
    }

    fn renewing(old_url: &str, new_url: &str) -> Option<String> {
        let request = KeepVideoRequest {
            item: "8".into(),
            version: String::new(),
            user: "u".into(),
            title: "Invented Film".into(),
            kind: "movie".into(),
            runtime_ms: 1,
            master_url: new_url.into(),
            audio: None,
            subtitles: Vec::new(),
            quality_bps: 2_000_000,
        };
        let mut old = new_record(&request, String::new());
        old.master_url = old_url.into();
        old.files = vec![old_url.into()];
        old.state = KeptState::Failed { reason: "x".into() };
        renewal(&old, &request)
    }

    /// Disarm check: a `renewal` that skipped the rebind comparison would
    /// keep the files of another bitrate's stream.
    #[test]
    fn a_new_session_of_the_same_stream_renews_and_any_other_change_starts_afresh() {
        let old = "/videos/8/master.m3u8?PlaySessionId=a&VideoBitrate=2000000";
        assert_eq!(
            renewing(
                old,
                "/videos/8/master.m3u8?PlaySessionId=b&VideoBitrate=2000000"
            ),
            Some("b".into())
        );
        assert_eq!(
            renewing(
                old,
                "/videos/8/master.m3u8?PlaySessionId=b&VideoBitrate=1000000"
            ),
            None
        );
        assert_eq!(renewing(old, "/videos/8/master.m3u8"), None);
    }
}
