//! In-process subtitle cache.
//!
//! P5 — `subtitles.rs::deliver_vtt` (embedded WebVTT extraction) and
//! `serve_sidecar` (SRT → WebVTT conversion) both call ffmpeg on
//! every request. Subtitles are tiny and deterministic per
//! `(source_path, mtime, stream_index, kind)`; cache the converted
//! bytes so the second + Nth fetch never respawns ffmpeg.
//!
//! Concurrency follows the `HlsSegmentCache` pattern: per-key fetch
//! lock deduplicates concurrent first-fetches; LRU eviction keeps the
//! in-memory hot layer under the configured cap.
//!
//! **On-disk persistence (optional, via [`SubtitleCache::with_disk`]).**
//! Extracting an embedded subtitle demuxes the WHOLE source — a sparse
//! subtitle stream spans the entire container — so over an NFS-backed
//! multi-GB library a cold extraction costs tens of seconds, not the
//! "negligible" it was once assumed to be. A disk layer under the cache
//! PVC makes extraction a once-ever cost that survives pod restarts; the
//! in-memory map stays as a hot layer in front of it.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubtitleKind {
    /// Embedded stream extracted via `ffmpeg -map 0:<idx> -f webvtt`.
    Embedded,
    /// External `.srt` sidecar converted to WebVTT.
    Sidecar,
    /// Embedded ASS/SSA stream extracted verbatim (`-c:s ass -f ass`) for
    /// SubtitlesOctopus, which needs the raw ASS body — distinct cache key
    /// from `Embedded` (same index, different bytes).
    EmbeddedAss,
    /// Embedded stream extracted as SubRip (`-c:s subrip -f srt`) for the
    /// legacy `Stream.srt` delivery form — distinct bytes/key from the WebVTT
    /// `Embedded` extraction of the same track.
    EmbeddedSrt,
    /// JSON `[(start_ms, end_ms), …]` on-screen event windows of an IMAGE
    /// subtitle stream (codec-relative index) — drives per-segment burn
    /// gating: segments with no event skip the overlay re-encode entirely.
    /// Computed once per (file, mtime, track) by a whole-file demux scan.
    EventWindows,
    /// The decoded events of an IMAGE subtitle stream (codec-relative
    /// index) as PNGs and a manifest, in a directory of their own (spec
    /// 019): see [`SubtitleCache::image_subtitles`].
    Images,
    /// The generated "Pharos styled" ASS script compiled for one tier and
    /// effects level (spec 028). The disk name carries every input that
    /// changes the bytes, so a restyle (`plan_stamp`, the plan row's
    /// `styled_at`) or a compiler/director bump never serves a stale
    /// script. pharos-cache cannot depend on pharos-styling, so the caller
    /// passes the tier and level as their enum ordinals and the versions as
    /// plain numbers. `size_percent` is the viewer's subtitle size the
    /// theme was scaled to; 100 keeps the name it had before sizes existed.
    /// `speakers` is the viewer's speaker colours switch; off keeps the old
    /// name too.
    Styled {
        tier: u8,
        level: u8,
        compiler_version: u32,
        director_version: u32,
        plan_stamp: i64,
        size_percent: u16,
        speakers: bool,
    },
    /// An embedded track's [`EmbeddedAss`](Self::EmbeddedAss) script with a
    /// subtitle check's timing correction applied, for a text burn to draw
    /// (spec 040 FR-035). `stamp` identifies the correction, so a retime
    /// writes a new file and never reads the old one.
    RetimedAss { stamp: u64 },
}

/// Bump when extraction's output changes, so directories an older build
/// wrote are never read; the version is part of the directory name.
pub const IMAGE_SUB_GEN_VERSION: u32 = 1;

/// The manifest's name inside an image subtitle directory (the extractor's
/// `MANIFEST_FILE`; a test pins the two together).
pub const IMAGE_SUB_MANIFEST_FILE: &str = "manifest.json";

/// Where a track's image extraction stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSubs {
    /// The directory holding `manifest.json` and the PNGs it names. While
    /// the extraction is still reading the file, the manifest there covers
    /// its source up to `through_ms`.
    Dir(PathBuf),
    /// The extraction failed this boot; the track has no images until restart.
    Failed,
}

/// How a background image extraction ended: the `outcome` label of
/// `pharos_subtitle_image_extract_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(all(unix, feature = "ffmpeg-lib")), allow(dead_code))]
enum ImageExtractOutcome {
    Complete,
    Failed,
}

#[cfg_attr(not(all(unix, feature = "ffmpeg-lib")), allow(dead_code))]
impl ImageExtractOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Failed => "failed",
        }
    }
}

/// Cache key: source file + mtime stamps the input so any later edit
/// invalidates the cached bytes; stream index + kind distinguish
/// concurrent extractions from the same source.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    path: PathBuf,
    mtime_secs: i64,
    stream_index: u32,
    kind: SubtitleKind,
}

#[derive(Debug)]
struct EntryMeta {
    bytes: u64,
    last_used: u64,
}

#[derive(Debug, Default)]
struct CacheState {
    fetch_locks: HashMap<Key, Arc<Mutex<()>>>,
    entries: HashMap<Key, (Arc<Vec<u8>>, EntryMeta)>,
    total_bytes: u64,
    access_counter: u64,
}

/// Where a track's event-window scan stands. Callers that see anything but
/// `Known` burn conservatively (the pre-gating behaviour), so a missing /
/// failed / still-running scan can never LOSE subtitles — gating only ever
/// removes provably-empty burn windows.
#[derive(Debug, Clone)]
pub enum EventWindows {
    /// Merged, sorted `(start_ms, end_ms)` on-screen intervals.
    Known(Arc<Vec<(u64, u64)>>),
    /// Not computed yet — a background scan was kicked off (first ask) or
    /// is in flight; or the build has no libav pool. Burn conservatively.
    Unknown,
}

/// In-flight / negative state of a window scan, keyed per (path, mtime,
/// track). Separate from the byte LRU: entries are tiny and must not be
/// evicted mid-scan.
#[derive(Debug, Clone)]
enum WinScan {
    Pending,
    /// Scan failed this boot (bad stream, worker error). Don't re-scan on
    /// every segment; burn conservatively for the rest of the run.
    Failed,
}

#[derive(Clone)]
pub struct SubtitleCache {
    max_bytes: u64,
    max_entries: usize,
    /// Persistence root under the cache PVC. When set, extractions land on
    /// disk (`{root}/{key}.sub`) and survive restarts; the in-memory map is a
    /// hot layer in front. `None` → memory-only (tests / minimal deployments).
    root: Option<PathBuf>,
    state: Arc<Mutex<CacheState>>,
    /// Event-window scan bookkeeping (burn gating).
    win_scans: Arc<Mutex<HashMap<Key, WinScan>>>,
    /// Worker pool for the whole-file window scan (`ffmpeg-lib` builds; the
    /// distroless image ships no ffprobe, so the scan must be in-process).
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    pool: Option<pharos_transcode::worker::LibavWorkerPool>,
    /// Adaptive background-I/O gate (the server's shared semaphore, squeezed
    /// to a trickle while a client streams). The window scan reads the WHOLE
    /// source file over NFS — ungated it fights the very stream that
    /// triggered it (observed live: burn segments ballooned 7-11 s → 46-56 s
    /// while the scan crawled the file being played).
    bg_gate: Option<Arc<tokio::sync::Semaphore>>,
}

impl std::fmt::Debug for SubtitleCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubtitleCache")
            .field("max_bytes", &self.max_bytes)
            .field("max_entries", &self.max_entries)
            .finish()
    }
}

impl SubtitleCache {
    pub fn new(max_bytes: u64, max_entries: usize) -> Self {
        Self {
            max_bytes,
            max_entries,
            root: None,
            state: Arc::new(Mutex::new(CacheState::default())),
            win_scans: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(all(unix, feature = "ffmpeg-lib"))]
            pool: None,
            bg_gate: None,
        }
    }

    /// Attach the shared adaptive bg-I/O semaphore — every window scan takes
    /// one permit for its whole run, so the whole-file NFS read yields to
    /// live playback instead of starving it.
    pub fn with_bg_gate(mut self, gate: Arc<tokio::sync::Semaphore>) -> Self {
        self.bg_gate = Some(gate);
        self
    }

    /// Persist extracted subtitles under `root` (the cache PVC) so the cost is
    /// paid once ever and survives restarts, not re-incurred on every boot.
    pub fn with_disk(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = Some(root.into());
        self
    }

    /// Attach the shared libav worker pool — enables event-window scans
    /// (burn gating). Without it every ask returns
    /// [`EventWindows::Unknown`] and segments burn as before.
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    pub fn with_pool(mut self, pool: pharos_transcode::worker::LibavWorkerPool) -> Self {
        self.pool = Some(pool);
        self
    }

    /// On-screen event windows of the `rel_idx`-th subtitle stream (codec-
    /// relative, `-map 0:s:N` convention). Non-blocking: a cache hit (memory
    /// or disk) returns `Known`; the first miss kicks off ONE background
    /// whole-file scan and returns `Unknown` — callers burn conservatively
    /// until the scan lands (typically well within the first minutes of a
    /// watch; persisted per (path, mtime, track) so it's a once-ever cost).
    pub async fn image_sub_event_windows(
        &self,
        path: &Path,
        mtime_secs: i64,
        rel_idx: u32,
    ) -> EventWindows {
        if let Some(bytes) = self
            .get(path, mtime_secs, rel_idx, SubtitleKind::EventWindows)
            .await
        {
            match serde_json::from_slice::<Vec<(u64, u64)>>(&bytes) {
                Ok(w) => return EventWindows::Known(Arc::new(w)),
                Err(e) => {
                    // Corrupt persisted JSON — treat as absent and rescan.
                    tracing::warn!(error = %e, path = %path.display(), rel_idx,
                        "corrupt subtitle event-window cache entry; rescanning");
                }
            }
        }
        let key = Key {
            path: path.to_path_buf(),
            mtime_secs,
            stream_index: rel_idx,
            kind: SubtitleKind::EventWindows,
        };
        {
            let mut scans = self.win_scans.lock().await;
            match scans.get(&key) {
                Some(WinScan::Pending) | Some(WinScan::Failed) => return EventWindows::Unknown,
                None => {
                    scans.insert(key.clone(), WinScan::Pending);
                }
            }
        }
        self.spawn_window_scan(key);
        EventWindows::Unknown
    }

    /// Kick off the background scan for `key`. Split out so the non-libav
    /// build can stub it (no pool → mark Failed so we don't re-ask per
    /// segment).
    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    fn spawn_window_scan(&self, key: Key) {
        let Some(pool) = self.pool.clone() else {
            let scans = self.win_scans.clone();
            tokio::spawn(async move {
                scans.lock().await.insert(key, WinScan::Failed);
            });
            return;
        };
        let cache = self.clone();
        let gate = self.bg_gate.clone();
        tokio::spawn(async move {
            // Whole-file NFS read → background-I/O gated (yields to playback).
            let _permit = match &gate {
                Some(g) => g.clone().acquire_owned().await.ok(),
                None => None,
            };
            let started = std::time::Instant::now();
            let res = pool
                .subtitle_windows(key.path.clone(), key.stream_index)
                .await;
            match res {
                Ok(windows) => {
                    let n = windows.len();
                    let json = match serde_json::to_vec(&windows) {
                        Ok(j) => j,
                        Err(e) => {
                            tracing::warn!(error = %e, "event-window serialize failed");
                            cache.win_scans.lock().await.insert(key, WinScan::Failed);
                            return;
                        }
                    };
                    cache
                        .store(
                            &key.path,
                            key.mtime_secs,
                            key.stream_index,
                            SubtitleKind::EventWindows,
                            json,
                        )
                        .await;
                    cache.win_scans.lock().await.remove(&key);
                    tracing::info!(
                        path = %key.path.display(),
                        rel_idx = key.stream_index,
                        windows = n,
                        scan_ms = started.elapsed().as_millis() as u64,
                        "subtitle event-window scan complete; burn gating active"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        path = %key.path.display(),
                        rel_idx = key.stream_index,
                        scan_ms = started.elapsed().as_millis() as u64,
                        "subtitle event-window scan failed; burning every segment for this track"
                    );
                    cache.win_scans.lock().await.insert(key, WinScan::Failed);
                }
            }
        });
    }

    /// No pool in this build — mark the key Failed once so callers stop
    /// re-asking; segments burn as before gating existed.
    #[cfg(not(all(unix, feature = "ffmpeg-lib")))]
    fn spawn_window_scan(&self, key: Key) {
        let scans = self.win_scans.clone();
        tokio::spawn(async move {
            scans.lock().await.insert(key, WinScan::Failed);
        });
    }

    /// Whether this cache can extract image subtitles: it needs a disk root
    /// for the PNGs and the libav pool to decode them.
    pub fn extracts_images(&self) -> bool {
        #[cfg(all(unix, feature = "ffmpeg-lib"))]
        let pool = self.pool.is_some();
        #[cfg(not(all(unix, feature = "ffmpeg-lib")))]
        let pool = false;
        self.root.is_some() && pool
    }

    /// The decoded events of the `rel_idx`-th subtitle stream (codec-
    /// relative). Non-blocking, like [`Self::image_sub_event_windows`]: the
    /// first ask starts ONE background extraction (bg-I/O gated, never from
    /// a scan, B49/B52) and returns the directory it is filling; the
    /// manifest there grows as it runs. `None` when the cache cannot extract
    /// ([`Self::extracts_images`]).
    pub async fn image_subtitles(
        &self,
        path: &Path,
        mtime_secs: i64,
        rel_idx: u32,
        duration_ms: u64,
    ) -> Option<ImageSubs> {
        if !self.extracts_images() {
            return None;
        }
        let dir = self.image_dir(path, mtime_secs, rel_idx)?;
        let key = Key {
            path: path.to_path_buf(),
            mtime_secs,
            stream_index: rel_idx,
            kind: SubtitleKind::Images,
        };
        // A complete manifest is final, so the common case is answered
        // without the lock that every scan and extraction shares.
        if manifest_complete(&dir).await {
            return Some(ImageSubs::Dir(dir));
        }
        let mut scans = self.win_scans.lock().await;
        match scans.get(&key) {
            Some(WinScan::Pending) => return Some(ImageSubs::Dir(dir)),
            Some(WinScan::Failed) => return Some(ImageSubs::Failed),
            None => {}
        }
        // An extraction may have finished since the read above; checked again
        // under the lock so a second one never starts over a complete
        // directory and rewrites its manifest as incomplete.
        if manifest_complete(&dir).await {
            return Some(ImageSubs::Dir(dir));
        }
        // Absent, or left half-written by a run that died: extract (again).
        scans.insert(key.clone(), WinScan::Pending);
        drop(scans);
        self.spawn_image_extraction(key, duration_ms, dir.clone());
        Some(ImageSubs::Dir(dir))
    }

    /// Where the `rel_idx`-th subtitle stream's images are, without starting
    /// or checking an extraction:
    /// `{root}/subtitles/{hash(path)}-{mtime}-{idx}-i{IMAGE_SUB_GEN_VERSION}/`,
    /// where `mtime` is [`mtime_nanos`].
    /// `None` without a disk root.
    pub fn image_dir(&self, path: &Path, mtime_secs: i64, rel_idx: u32) -> Option<PathBuf> {
        let file = self.disk_path(&Key {
            path: path.to_path_buf(),
            mtime_secs,
            stream_index: rel_idx,
            kind: SubtitleKind::Images,
        })?;
        let stem = file.file_stem()?.to_str()?.to_owned();
        Some(file.with_file_name(format!("{stem}{IMAGE_SUB_GEN_VERSION}")))
    }

    /// Where the fonts subset for the subtitle at `stream_index` are cached, one
    /// file per attachment: `{root}/subtitles/{hash(path)}-{mtime}-{idx}-a-f{script_mtime}-v{version}/`.
    /// The font set follows the script (its glyphs), so the script's mtime is
    /// in the name beside the source's, and `version` is the subsetter's
    /// output version. `None` without a disk root.
    pub fn font_dir(
        &self,
        path: &Path,
        mtime_secs: i64,
        stream_index: u32,
        script_mtime_secs: i64,
        version: u32,
    ) -> Option<PathBuf> {
        let file = self.disk_path(&Key {
            path: path.to_path_buf(),
            mtime_secs,
            stream_index,
            kind: SubtitleKind::EmbeddedAss,
        })?;
        let stem = file.file_stem()?.to_str()?.to_owned();
        Some(file.with_file_name(format!("{stem}-f{script_mtime_secs}-v{version}")))
    }

    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    fn spawn_image_extraction(&self, key: Key, duration_ms: u64, dir: PathBuf) {
        let Some(pool) = self.pool.clone() else {
            return;
        };
        let scans = self.win_scans.clone();
        let gate = self.bg_gate.clone();
        tokio::spawn(async move {
            // Whole-file NFS read → background-I/O gated (yields to playback).
            let _permit = match &gate {
                Some(g) => g.clone().acquire_owned().await.ok(),
                None => None,
            };
            let started = std::time::Instant::now();
            let res = pool
                .subtitle_images(key.path.clone(), key.stream_index, duration_ms, dir.clone())
                .await;
            let extract_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            match res {
                Ok(events) => {
                    metrics::counter!(
                        "pharos_subtitle_image_extract_total",
                        "outcome" => ImageExtractOutcome::Complete.label()
                    )
                    .increment(1);
                    let decode_errors = read_manifest(&dir)
                        .await
                        .and_then(|m| m.get("decode_errors")?.as_u64())
                        .unwrap_or(0);
                    tracing::info!(
                        path = %key.path.display(),
                        rel_idx = key.stream_index,
                        events,
                        decode_errors,
                        extract_ms,
                        dir = %dir.display(),
                        "image subtitle extraction complete"
                    );
                    scans.lock().await.remove(&key);
                }
                Err(e) => {
                    metrics::counter!(
                        "pharos_subtitle_image_extract_total",
                        "outcome" => ImageExtractOutcome::Failed.label()
                    )
                    .increment(1);
                    tracing::warn!(
                        error = %e,
                        path = %key.path.display(),
                        rel_idx = key.stream_index,
                        extract_ms,
                        "image subtitle extraction failed; the track has no images for the rest of this run"
                    );
                    scans.lock().await.insert(key, WinScan::Failed);
                }
            }
        });
    }

    #[cfg(not(all(unix, feature = "ffmpeg-lib")))]
    fn spawn_image_extraction(&self, _key: Key, _duration_ms: u64, _dir: PathBuf) {}

    /// On-disk path for a key: `{root}/subtitles/{hash(path)}-{mtime}-{idx}-{k}.sub`.
    /// The source path is hashed (it contains `/` and arbitrary chars); mtime +
    /// index + kind keep distinct extractions apart and invalidate on edit.
    fn disk_path(&self, key: &Key) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.path.hash(&mut h);
        let ph = h.finish();
        let k = match key.kind {
            SubtitleKind::Embedded => "e".to_owned(),
            SubtitleKind::Sidecar => "s".to_owned(),
            SubtitleKind::EmbeddedAss => "a".to_owned(),
            SubtitleKind::EmbeddedSrt => "r".to_owned(),
            SubtitleKind::EventWindows => "w".to_owned(),
            SubtitleKind::Images => "i".to_owned(),
            SubtitleKind::Styled {
                tier,
                level,
                compiler_version,
                director_version,
                plan_stamp,
                size_percent,
                speakers,
            } => {
                let size = if size_percent == 100 {
                    String::new()
                } else {
                    format!(".z{size_percent}")
                };
                let speakers = if speakers { ".s" } else { "" };
                format!(
                    "y{tier}.{level}.c{compiler_version}.d{director_version}.p{plan_stamp}{size}{speakers}"
                )
            }
            SubtitleKind::RetimedAss { stamp } => format!("t{stamp:016x}"),
        };
        Some(root.join("subtitles").join(format!(
            "{ph:016x}-{}-{}-{k}.sub",
            key.mtime_secs, key.stream_index
        )))
    }

    /// On-disk path where a cached entry for this key lives (or would live)
    /// under the configured disk root, or `None` when the cache is memory-only.
    ///
    /// The path is deterministic; the file is present iff the entry has been
    /// `store`d (the disk write is part of `store`). Callers needing a
    /// guaranteed-present FILE (not bytes) — the subtitle-burn path points
    /// ffmpeg's `subtitles=` filter at the small cached `.ass` sidecar instead
    /// of re-demuxing the whole source per HLS segment — should `store` (or
    /// verify existence with `try_exists`) first. Exposing the path (rather
    /// than only the bytes via [`get`](Self::get)) is what lets the transcoder
    /// read the sidecar directly.
    pub fn disk_path_of(
        &self,
        path: &std::path::Path,
        mtime_secs: i64,
        stream_index: u32,
        kind: SubtitleKind,
    ) -> Option<PathBuf> {
        self.disk_path(&Key {
            path: path.to_path_buf(),
            mtime_secs,
            stream_index,
            kind,
        })
    }

    /// Lookup the cached WebVTT bytes for this key. Returns `None` on
    /// miss; caller is expected to populate via `store`.
    pub async fn get(
        &self,
        path: &std::path::Path,
        mtime_secs: i64,
        stream_index: u32,
        kind: SubtitleKind,
    ) -> Option<Arc<Vec<u8>>> {
        let key = Key {
            path: path.to_path_buf(),
            mtime_secs,
            stream_index,
            kind,
        };
        {
            let mut state = self.state.lock().await;
            state.access_counter += 1;
            let counter = state.access_counter;
            if let Some(entry) = state.entries.get_mut(&key) {
                entry.1.last_used = counter;
                return Some(entry.0.clone());
            }
        }
        // Memory miss → try the persistent disk layer (survives restart). A hit
        // promotes the bytes back into the in-memory hot map.
        let disk = self.disk_path(&key)?;
        let bytes = tokio::fs::read(&disk).await.ok()?;
        Some(self.insert(key, bytes).await)
    }

    /// Insert bytes into the in-memory hot map (shared by `get`'s disk-promote
    /// and `store`), returning the shared handle. Does NOT touch disk.
    async fn insert(&self, key: Key, bytes: Vec<u8>) -> Arc<Vec<u8>> {
        let len = bytes.len() as u64;
        let shared = Arc::new(bytes);
        let mut state = self.state.lock().await;
        state.access_counter += 1;
        let counter = state.access_counter;
        if let Some((_, old_meta)) = state.entries.insert(
            key,
            (
                shared.clone(),
                EntryMeta {
                    bytes: len,
                    last_used: counter,
                },
            ),
        ) {
            state.total_bytes = state.total_bytes.saturating_sub(old_meta.bytes);
        }
        state.total_bytes = state.total_bytes.saturating_add(len);
        self.evict_if_needed(&mut state);
        shared
    }

    /// Acquire the per-key fetch lock so concurrent first-fetchers
    /// don't all spawn ffmpeg. Caller is expected to invoke `get`
    /// again after acquiring the guard (peer may have populated while
    /// we waited).
    pub async fn lock(
        &self,
        path: &std::path::Path,
        mtime_secs: i64,
        stream_index: u32,
        kind: SubtitleKind,
    ) -> Arc<Mutex<()>> {
        let key = Key {
            path: path.to_path_buf(),
            mtime_secs,
            stream_index,
            kind,
        };
        let mut state = self.state.lock().await;
        state
            .fetch_locks
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Insert the resolved WebVTT bytes for this key. Triggers LRU
    /// eviction if the new total exceeds either bound.
    pub async fn store(
        &self,
        path: &std::path::Path,
        mtime_secs: i64,
        stream_index: u32,
        kind: SubtitleKind,
        bytes: Vec<u8>,
    ) -> Arc<Vec<u8>> {
        let key = Key {
            path: path.to_path_buf(),
            mtime_secs,
            stream_index,
            kind,
        };
        // Persist to disk first (atomic write) so a restart keeps the bytes; a
        // disk-write failure is non-fatal (memory layer still serves this run).
        if let Some(disk) = self.disk_path(&key) {
            if let Err(e) = write_atomic(&disk, &bytes).await {
                tracing::warn!(error = %e, path = %disk.display(), "subtitle cache disk write failed");
            }
        }
        let shared = self.insert(key.clone(), bytes).await;
        // Release the fetch lock — populated entry stays in the LRU.
        self.state.lock().await.fetch_locks.remove(&key);
        shared
    }

    fn evict_if_needed(&self, state: &mut CacheState) {
        while state.total_bytes > self.max_bytes || state.entries.len() > self.max_entries {
            let Some(victim) = state
                .entries
                .iter()
                .min_by_key(|(_, (_, m))| m.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some((_, m)) = state.entries.remove(&victim) {
                state.total_bytes = state.total_bytes.saturating_sub(m.bytes);
            }
        }
    }

    #[cfg(test)]
    pub async fn entry_count(&self) -> usize {
        self.state.lock().await.entries.len()
    }

    #[cfg(test)]
    pub async fn total_bytes(&self) -> u64 {
        self.state.lock().await.total_bytes
    }
}

/// Write `bytes` to `path` atomically (temp + rename) so a concurrent reader
/// or a crash mid-write never sees a truncated subtitle. Creates the parent.
///
/// The temp file is this writer's alone: two writers of one key (two tasks,
/// or two pods sharing the cache volume) each create their own with
/// `create_new`, so neither truncates the other's before its rename.
async fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_file_name(format!("{name}.{}.{nanos:x}.{seq}.tmp", std::process::id()));
    let written = async {
        let mut f = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .await?;
        f.write_all(bytes).await?;
        f.flush().await?;
        drop(f);
        tokio::fs::rename(&tmp, path).await
    }
    .await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    written
}

/// `dir`'s manifest, `None` before its first write.
async fn read_manifest(dir: &Path) -> Option<serde_json::Value> {
    let bytes = tokio::fs::read(dir.join(IMAGE_SUB_MANIFEST_FILE))
        .await
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Whether `dir`'s manifest says its extraction read the whole stream.
async fn manifest_complete(dir: &Path) -> bool {
    read_manifest(dir)
        .await
        .is_some_and(|m| m.get("complete").and_then(serde_json::Value::as_bool) == Some(true))
}

/// Read the source path's mtime as seconds since epoch. Returns `0`
/// when the file is missing or stat fails — handlers fall through to
/// "always miss" behaviour, which is the conservative default.
pub async fn mtime_secs(path: &std::path::Path) -> i64 {
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return 0;
    };
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The source path's mtime in nanoseconds since epoch, for the image
/// subtitle cache: its directory and its PNG URLs carry it, and the whole
/// second of [`mtime_secs`] would let a file replaced within that second
/// keep the previous file's images. `0` when stat fails, as there.
pub async fn mtime_nanos(path: &std::path::Path) -> i64 {
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return 0;
    };
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mtime_nanos_keeps_the_second_mtime_secs_drops() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.mkv");
        std::fs::write(&file, b"x").unwrap();
        let at = std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 123_456_789);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(at)
            .unwrap();
        assert_eq!(mtime_secs(&file).await, 1_700_000_000);
        assert_eq!(mtime_nanos(&file).await, 1_700_000_000_123_456_789);
        assert_eq!(mtime_nanos(&dir.path().join("missing")).await, 0);
    }
    use std::path::Path;

    #[tokio::test]
    async fn a_cache_without_a_disk_root_or_pool_extracts_no_images() {
        let cache = SubtitleCache::new(1 << 20, 16);
        assert!(!cache.extracts_images());
        assert_eq!(
            cache.image_subtitles(Path::new("/m/a.mkv"), 1, 0, 0).await,
            None
        );
        let tmp = tempfile::tempdir().unwrap();
        let disk_only = SubtitleCache::new(1 << 20, 16).with_disk(tmp.path());
        assert!(
            !disk_only.extracts_images(),
            "a disk root alone cannot decode"
        );
    }

    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    fn image_cache(root: &Path) -> SubtitleCache {
        // A worker that cannot start: every extraction fails.
        let pool = pharos_transcode::worker::LibavWorkerPool::new("/nonexistent/worker", 1);
        SubtitleCache::new(1 << 20, 16)
            .with_disk(root)
            .with_pool(pool)
    }

    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    #[test]
    fn a_failed_image_extraction_is_counted_and_the_track_stops_asking() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let tmp = tempfile::tempdir().unwrap();
        let cache = image_cache(tmp.path());
        let src = Path::new("/m/show-aw.mkv");
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let (first, later) = metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let first = cache.image_subtitles(src, 7, 0, 0).await;
                let mut later = None;
                for _ in 0..100 {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    later = cache.image_subtitles(src, 7, 0, 0).await;
                    if later == Some(ImageSubs::Failed) {
                        break;
                    }
                }
                (first, later)
            })
        });

        assert!(
            matches!(first, Some(ImageSubs::Dir(_))),
            "the first ask starts an extraction: {first:?}"
        );
        assert_eq!(later, Some(ImageSubs::Failed));
        let failed = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(k, ..)| {
                k.key().name() == "pharos_subtitle_image_extract_total"
                    && k.key()
                        .labels()
                        .any(|l| l.key() == "outcome" && l.value() == "failed")
            })
            .map(|(.., v)| v);
        assert_eq!(
            failed,
            Some(DebugValue::Counter(1)),
            "one extraction, counted once"
        );
    }

    #[test]
    fn image_extraction_outcome_labels_are_distinct() {
        let labels = [ImageExtractOutcome::Complete, ImageExtractOutcome::Failed]
            .map(ImageExtractOutcome::label);
        assert_eq!(labels, ["complete", "failed"]);
    }

    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    #[test]
    fn the_manifest_name_is_the_one_the_extractor_writes() {
        assert_eq!(
            IMAGE_SUB_MANIFEST_FILE,
            pharos_transcode::libav::subtitle_images::MANIFEST_FILE
        );
    }

    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    #[tokio::test]
    async fn a_complete_manifest_on_disk_is_served_without_extracting() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = image_cache(tmp.path());
        let src = Path::new("/m/show-aw.mkv");
        let dir = cache.image_dir(src, 7, 0).unwrap();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("manifest.json"), br#"{"complete":true}"#)
            .await
            .unwrap();

        for _ in 0..3 {
            let got = cache.image_subtitles(src, 7, 0, 0).await;
            assert_eq!(got, Some(ImageSubs::Dir(dir.clone())));
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[cfg(all(unix, feature = "ffmpeg-lib"))]
    #[test]
    fn image_directories_are_versioned_and_per_track() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = image_cache(tmp.path());
        let a = cache.image_dir(Path::new("/m/x.mkv"), 1, 0).unwrap();
        let b = cache.image_dir(Path::new("/m/x.mkv"), 1, 1).unwrap();
        assert_ne!(a, b);
        let name = a.file_name().unwrap().to_str().unwrap();
        assert!(
            name.ends_with(&format!("-0-i{IMAGE_SUB_GEN_VERSION}")),
            "{name}"
        );
        assert!(a.starts_with(tmp.path().join("subtitles")));
    }

    #[tokio::test]
    async fn miss_returns_none() {
        let cache = SubtitleCache::new(1_024, 64);
        assert!(cache
            .get(Path::new("/x"), 0, 0, SubtitleKind::Embedded)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn event_windows_round_trip_and_fail_open() {
        // B46 — a stored timeline comes back Known; anything else (miss,
        // no pool, scan pending/failed) is Unknown so the caller burns
        // conservatively — gating must never LOSE a subtitle.
        let cache = SubtitleCache::new(65_536, 64);
        let p = Path::new("/media/movie.mkv");

        // Unknown on first ask (kicks the background scan, which — with no
        // pool attached — resolves to a once-per-boot Failed marker).
        assert!(matches!(
            cache.image_sub_event_windows(p, 7, 0).await,
            EventWindows::Unknown
        ));

        // A stored timeline round-trips.
        let windows: Vec<(u64, u64)> = vec![(2_000, 4_000), (14_000, 16_000)];
        cache
            .store(
                p,
                7,
                0,
                SubtitleKind::EventWindows,
                serde_json::to_vec(&windows).unwrap(),
            )
            .await;
        match cache.image_sub_event_windows(p, 7, 0).await {
            EventWindows::Known(w) => assert_eq!(*w, windows),
            other => panic!("expected Known, got {other:?}"),
        }

        // A different mtime is a different key (edited file → rescan).
        assert!(matches!(
            cache.image_sub_event_windows(p, 8, 0).await,
            EventWindows::Unknown
        ));
        // Corrupt persisted bytes → Unknown (rescan path), not a panic.
        cache
            .store(p, 9, 0, SubtitleKind::EventWindows, b"not json".to_vec())
            .await;
        assert!(matches!(
            cache.image_sub_event_windows(p, 9, 0).await,
            EventWindows::Unknown
        ));
    }

    #[tokio::test]
    async fn disk_layer_survives_a_restart() {
        // The whole point of persistence: a subtitle extracted once must not be
        // re-demuxed (~30 s over NFS) after a pod restart. Model the restart as
        // a FRESH cache (empty memory) pointed at the same disk root.
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("cache");
        let bytes = b"WEBVTT\n\n00:00.000 --> 00:02.000\nhi\n".to_vec();

        let first = SubtitleCache::new(1_024 * 1_024, 64).with_disk(&root);
        first
            .store(
                Path::new("/m/x.mkv"),
                7,
                3,
                SubtitleKind::EmbeddedAss,
                bytes.clone(),
            )
            .await;

        // Fresh instance, cold memory, same disk → must hit disk (no re-extract).
        let restarted = SubtitleCache::new(1_024 * 1_024, 64).with_disk(&root);
        assert_eq!(restarted.entry_count().await, 0, "memory starts cold");
        let got = restarted
            .get(Path::new("/m/x.mkv"), 7, 3, SubtitleKind::EmbeddedAss)
            .await;
        assert_eq!(
            got.as_deref(),
            Some(&bytes),
            "disk layer must serve after restart"
        );
        // And it promoted into the hot memory map.
        assert_eq!(restarted.entry_count().await, 1);

        // A different mtime (edited file) must NOT match the stale disk entry.
        assert!(restarted
            .get(Path::new("/m/x.mkv"), 8, 3, SubtitleKind::EmbeddedAss)
            .await
            .is_none());
    }

    /// B572 / V488: a subset font is never read back after the script it was
    /// cut for, the source, the track or the subsetter changed.
    #[test]
    fn font_dir_names_every_input_of_a_subset() {
        let mem = SubtitleCache::new(1_024, 64);
        let m = Path::new("/m/x.mkv");
        assert_eq!(mem.font_dir(m, 7, 3, 9, 1), None);
        let disk = SubtitleCache::new(1_024, 64).with_disk("/cache");
        let base = disk.font_dir(m, 7, 3, 9, 1).unwrap();
        assert_eq!(base, disk.font_dir(m, 7, 3, 9, 1).unwrap());
        assert!(base.starts_with("/cache/subtitles"));
        for other in [
            disk.font_dir(Path::new("/m/y.mkv"), 7, 3, 9, 1),
            disk.font_dir(m, 8, 3, 9, 1),
            disk.font_dir(m, 7, 4, 9, 1),
            disk.font_dir(m, 7, 3, 10, 1),
            disk.font_dir(m, 7, 3, 9, 2),
        ] {
            assert_ne!(Some(&base), other.as_ref());
        }
    }

    #[tokio::test]
    async fn disk_path_of_is_deterministic_and_none_without_root() {
        // The burn path needs the on-disk PATH of a cached `.ass` sidecar so it
        // can point ffmpeg's `subtitles=` filter at the small local file. No
        // disk root → None (memory-only can't hand out a file path).
        let mem = SubtitleCache::new(1_024, 64);
        assert!(mem
            .disk_path_of(Path::new("/m/x.mkv"), 7, 3, SubtitleKind::EmbeddedAss)
            .is_none());

        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("cache");
        let disk = SubtitleCache::new(1_024, 64).with_disk(&root);
        let p1 = disk
            .disk_path_of(Path::new("/m/x.mkv"), 7, 3, SubtitleKind::EmbeddedAss)
            .expect("disk root set → Some path");
        let p2 = disk
            .disk_path_of(Path::new("/m/x.mkv"), 7, 3, SubtitleKind::EmbeddedAss)
            .unwrap();
        assert_eq!(p1, p2, "same key → same path");
        assert!(p1.starts_with(&root));
        // And it matches where `store` actually writes the bytes.
        disk.store(
            Path::new("/m/x.mkv"),
            7,
            3,
            SubtitleKind::EmbeddedAss,
            b"[Script Info]\n".to_vec(),
        )
        .await;
        assert!(
            tokio::fs::try_exists(&p1).await.unwrap(),
            "store must materialize the file at disk_path_of"
        );
        // Distinct kind / index / mtime → distinct paths (no aliasing).
        assert_ne!(
            p1,
            disk.disk_path_of(Path::new("/m/x.mkv"), 7, 3, SubtitleKind::Embedded)
                .unwrap()
        );
        assert_ne!(
            p1,
            disk.disk_path_of(Path::new("/m/x.mkv"), 8, 3, SubtitleKind::EmbeddedAss)
                .unwrap()
        );
    }

    /// Two writers of one key never share a temp file: each lands its own
    /// bytes whole and leaves no temp file behind.
    #[tokio::test]
    async fn concurrent_writes_of_one_key_each_land_whole() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("s").join("k.sub");
        let a = vec![b'a'; 64 * 1024];
        let b = vec![b'b'; 64 * 1024];
        let (ra, rb) = tokio::join!(write_atomic(&path, &a), write_atomic(&path, &b));
        ra.unwrap();
        rb.unwrap();
        let got = std::fs::read(&path).unwrap();
        assert!(got == a || got == b, "a torn write");
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from("k.sub")]);
    }

    /// Spec 040 FR-035: a retimed burn script lives apart from the track's
    /// own script, and each correction stamp has its own file.
    #[test]
    fn retimed_ass_names_differ_per_stamp_and_from_the_script() {
        let dir = tempfile::TempDir::new().unwrap();
        let disk = SubtitleCache::new(1_024, 64).with_disk(dir.path());
        let at = |kind| {
            disk.disk_path_of(Path::new("/m/x.mkv"), 7, 3, kind)
                .unwrap()
        };
        let script = at(SubtitleKind::EmbeddedAss);
        let one = at(SubtitleKind::RetimedAss { stamp: 1 });
        let two = at(SubtitleKind::RetimedAss { stamp: 2 });
        assert_ne!(one, script);
        assert_ne!(one, two);
        assert_eq!(one, at(SubtitleKind::RetimedAss { stamp: 1 }));
    }

    #[test]
    fn styled_names_differ_per_field() {
        let dir = tempfile::TempDir::new().unwrap();
        let disk = SubtitleCache::new(1_024, 64).with_disk(dir.path());
        let base = (0u8, 1u8, 1u32, 1u32, 100i64, 100u16, false);
        let name = |t: (u8, u8, u32, u32, i64, u16, bool)| {
            disk.disk_path_of(
                Path::new("/m/x.mkv"),
                7,
                3,
                SubtitleKind::Styled {
                    tier: t.0,
                    level: t.1,
                    compiler_version: t.2,
                    director_version: t.3,
                    plan_stamp: t.4,
                    size_percent: t.5,
                    speakers: t.6,
                },
            )
            .unwrap()
        };
        let b = name(base);
        assert_eq!(b, name(base));
        for variant in [
            (1, 1, 1, 1, 100, 100, false),
            (0, 2, 1, 1, 100, 100, false),
            (0, 1, 2, 1, 100, 100, false),
            (0, 1, 1, 2, 100, 100, false),
            (0, 1, 1, 1, 101, 100, false),
            (0, 1, 1, 1, 100, 125, false),
            (0, 1, 1, 1, 100, 100, true),
        ] {
            assert_ne!(b, name(variant), "{variant:?} must not alias the base");
        }
        let file = b.file_name().unwrap().to_string_lossy().into_owned();
        assert!(file.contains("-y0.1.c1.d1.p100."), "{file}");
    }

    #[tokio::test]
    async fn memory_only_when_no_disk_root() {
        // Without with_disk, nothing persists — a fresh instance is empty.
        let dir = tempfile::TempDir::new().unwrap();
        let _ = dir; // no disk root used
        let cache = SubtitleCache::new(1_024, 64);
        cache
            .store(Path::new("/x"), 1, 0, SubtitleKind::Embedded, b"x".to_vec())
            .await;
        let fresh = SubtitleCache::new(1_024, 64);
        assert!(fresh
            .get(Path::new("/x"), 1, 0, SubtitleKind::Embedded)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn store_then_get_returns_same_bytes() {
        let cache = SubtitleCache::new(1_024, 64);
        let bytes = b"WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nHello\n".to_vec();
        cache
            .store(
                Path::new("/x"),
                42,
                0,
                SubtitleKind::Embedded,
                bytes.clone(),
            )
            .await;
        let got = cache
            .get(Path::new("/x"), 42, 0, SubtitleKind::Embedded)
            .await
            .unwrap();
        assert_eq!(got.as_slice(), bytes.as_slice());
    }

    #[tokio::test]
    async fn srt_kind_is_a_distinct_key_from_webvtt() {
        // T97/B72: the SRT delivery form caches under its own key so it never
        // collides with the WebVTT extraction of the SAME track (same index,
        // different bytes).
        let cache = SubtitleCache::new(1_024, 64);
        cache
            .store(
                Path::new("/x"),
                1,
                3,
                SubtitleKind::Embedded,
                b"WEBVTT".to_vec(),
            )
            .await;
        cache
            .store(
                Path::new("/x"),
                1,
                3,
                SubtitleKind::EmbeddedSrt,
                b"1\n00:00:00,000 --> 00:00:01,000\nhi\n".to_vec(),
            )
            .await;
        let vtt = cache
            .get(Path::new("/x"), 1, 3, SubtitleKind::Embedded)
            .await
            .unwrap();
        let srt = cache
            .get(Path::new("/x"), 1, 3, SubtitleKind::EmbeddedSrt)
            .await
            .unwrap();
        assert_eq!(vtt.as_slice(), b"WEBVTT");
        assert_ne!(vtt.as_slice(), srt.as_slice(), "SRT must not alias WebVTT");
    }

    #[tokio::test]
    async fn mtime_change_invalidates_entry() {
        let cache = SubtitleCache::new(1_024, 64);
        cache
            .store(
                Path::new("/x"),
                42,
                0,
                SubtitleKind::Embedded,
                b"old".to_vec(),
            )
            .await;
        // Different mtime → different key → miss.
        assert!(cache
            .get(Path::new("/x"), 43, 0, SubtitleKind::Embedded)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn lru_evicts_least_recent_when_over_cap() {
        let cache = SubtitleCache::new(10, 64);
        cache
            .store(Path::new("/a"), 1, 0, SubtitleKind::Embedded, vec![0u8; 6])
            .await;
        cache
            .store(Path::new("/b"), 1, 0, SubtitleKind::Embedded, vec![0u8; 6])
            .await;
        // 12 bytes total > 10 cap → /a (oldest) evicted.
        assert!(cache.total_bytes().await <= 10);
        assert!(cache
            .get(Path::new("/a"), 1, 0, SubtitleKind::Embedded)
            .await
            .is_none());
        assert!(cache
            .get(Path::new("/b"), 1, 0, SubtitleKind::Embedded)
            .await
            .is_some());
    }

    #[tokio::test]
    async fn entry_cap_caps_count_independent_of_bytes() {
        let cache = SubtitleCache::new(u64::MAX, 2);
        for n in 0..5u32 {
            cache
                .store(Path::new("/x"), 1, n, SubtitleKind::Embedded, vec![0u8; 1])
                .await;
        }
        assert_eq!(cache.entry_count().await, 2);
    }
}
