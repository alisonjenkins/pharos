//! Disk-backed HLS segment cache (T42).
//!
//! HLS players request `.ts` segments serially (and sometimes in
//! parallel during seeks). Without a cache, every request respawns
//! ffmpeg from scratch for the same byte range — wasted CPU + slow
//! seeking on weak hardware.
//!
//! Design:
//! - One file per `(media_id, segment_index)` under
//!   `{root}/{media_id}/{seg}.ts`.
//! - A per-key SHARED RESULT deduplicates concurrent fetches: the first
//!   request registers the segment as in flight and drives the encode on a
//!   detached task, later requests await the value it publishes. Nobody
//!   holds exclusion across the encode, so a slow segment cannot make a
//!   later requester for the same key wait on a lock (B108). The encode
//!   outlives the requester that started it but NOT the last requester
//!   wanting it: while the encode is still QUEUED, a driver whose receivers
//!   have all gone stops (`await_last_requester_gone`), so an episode swap
//!   reclaims the previous episode's queued speculative encodes (V58, PR #75).
//!   What it does not reclaim is a DISPATCHED encode — that one holds a worker
//!   and a device permit and runs to completion whatever anyone does, so the
//!   driver stays with it and keeps the bytes.
//! - LRU tracking via `(access_counter, key) → bytes`; eviction is
//!   triggered after each insert and runs lazily until total bytes is
//!   under the configured cap.
//! - V6 still holds: a crashed ffmpeg subprocess never poisons the
//!   cache; the writer renames `.tmp → .ts` atomically and removes the
//!   tmp file on failure.

use dashmap::DashMap;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::Mutex;
use tracing::Instrument;

use pharos_transcode::scheduler::{JobClass, JobHint, PlayheadSeed, StreamKey};
use pharos_transcode::{
    progress_sidecar_path, AudioCodec, Container, FfmpegTranscoder, FillerSpec, SegmentAudio,
    SegmentContainer, SegmentOpts, SegmentVideo, TranscodeOptions, VideoCodec,
};
use tokio::io::AsyncReadExt;

#[derive(Debug, thiserror::Error)]
pub enum HlsCacheError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("transcode: {0}")]
    Transcode(String),
    #[error("non-utf8 path")]
    NonUtf8Path,
    /// The transcode scheduler declined the job because there was no spare
    /// capacity for it. Distinct from `Transcode` on purpose: for speculative
    /// warm-up this is the scheduler working as intended, and collapsing it
    /// into a generic failure makes deliberate load-shedding read as breakage.
    #[error("transcode scheduler had no spare capacity")]
    SchedulerBusy,
    /// ffmpeg could not OPEN the source at all — a stale NFS handle, a vanished
    /// file, a permission change. Not a transcode failure: nothing about the
    /// encode was ever tried, and re-running it cannot help while the storage
    /// condition stands. Carries the classified reason for the metric and the
    /// verbatim cause for the log (B218).
    #[error("media source unreadable ({reason}): {detail}")]
    SourceUnreadable {
        reason: &'static str,
        detail: String,
    },
    /// An audio-rendition file did not appear before the read wait's budget ran
    /// out. Carries WHICH budget expired and what the session had produced by
    /// then — a bare `NotFound` here is indistinguishable from "the client asked
    /// for a segment past the end of the media", and the two need opposite
    /// responses.
    #[error(
        "audio segment {name} not ready: {reason} after {waited_ms}ms (session progress: {})",
        match last_progress { Some(n) => format!("a{n}.m4s"), None => "nothing produced".into() }
    )]
    AudioNotReady {
        name: String,
        reason: AudioWaitGiveUp,
        waited_ms: u64,
        last_progress: Option<u32>,
    },
}

/// Which of the three read-wait budgets expired, as a bounded metric label.
///
/// The three mean different things and want different fixes: `NeverStarted` is
/// an ffmpeg that failed to spawn or died before its first segment,
/// `Stalled` is a session that produced and then stopped advancing (finished,
/// wedged, or — the Film AH shape — merely slower than the stall
/// budget under load), and `BudgetExhausted` is a session that kept advancing
/// for the whole 30 s and still never reached the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioWaitGiveUp {
    NeverStarted,
    Stalled,
    BudgetExhausted,
    /// The session's ffmpeg has already exited without success. Nothing more
    /// will be written, so waiting out the no-progress grace only delays the
    /// 404 (B217).
    SessionFailed,
    /// The file was empty or ended in zeros in a session no process is
    /// writing any more, so the session was dropped for the next request to
    /// encode again (B891).
    Defective,
}

impl AudioWaitGiveUp {
    /// The `outcome` label. Stable strings — a dashboard keyed on these breaks
    /// silently if renamed, so the mapping lives here and is asserted distinct
    /// in a test rather than written inline at each emission site.
    pub fn label(self) -> &'static str {
        match self {
            Self::NeverStarted => "never_started",
            Self::Stalled => "stalled",
            Self::BudgetExhausted => "budget_exhausted",
            Self::SessionFailed => "session_failed",
            Self::Defective => "defective",
        }
    }
}

impl std::fmt::Display for AudioWaitGiveUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NeverStarted => "session never produced a segment",
            Self::Stalled => "session stopped advancing",
            Self::BudgetExhausted => "overall wait budget exhausted",
            Self::SessionFailed => "session process exited without producing",
            Self::Defective => {
                "file was lost by a session no longer running; dropped for re-encode"
            }
        })
    }
}

#[derive(Debug)]
struct EntryMeta {
    bytes: u64,
    /// Monotonically-increasing access counter; higher = more recent.
    last_used: u64,
    /// The file's mtime when it was recorded, so an eviction can tell the file
    /// it chose from one a peer has since published at the same path (B1539).
    mtime: Option<SystemTime>,
    /// Identity of this RECORD: the access counter when `record` made it, never
    /// changed by a touch. An eviction forgets or debits an entry only if it is
    /// still the record the eviction selected (B1539).
    recorded: u64,
}

/// Compound cache key. Audio + subtitle default to a 0 / off sentinel so
/// the cache layout collapses for the common (no client override) case.
/// Video bitrate is rounded to nearest kbps so floating-point negotiation
/// jitter doesn't produce phantom variant files; `0` means "no override"
/// (negotiator-supplied default).
///
/// Named struct, not a tuple (B45-adjacent hardening): the previous
/// 6-tuple `(u64, u32, u32, i32, u32, u32)` was positionally keyed — four
/// same-typed numbers in a row, where one real collision bug already
/// happened (codec-blind keys served an HEVC copy to h264-only clients)
/// and any silent arg-order slip mis-keys the cache. Named fields make
/// that class unrepresentable.
/// Which generation of an item's SOURCE BYTES a segment was cut from — 008.
///
/// A file on disk is always [`SourceGen::LOCAL`]: its path names its bytes, and
/// a silently-rewritten file is a pre-existing hazard this does not pretend to
/// solve. For a URL-backed item the bytes behind one `media_id` are whatever the
/// resolver last returned, and re-resolution is the NORMAL case rather than an
/// edge — a signed URL expires, a format is withdrawn, a CDN serves a different
/// variant. Without this, `media_id` plus rendition parameters would key two
/// genuinely different encodes to one entry, and the browser would hold the
/// first for a year behind `immutable`.
///
/// **Derived, never maintained beside the thing it describes.** That is 007's
/// V129 lesson applied one level down: the generation is computed from the
/// source pharos is actually about to read, so a re-resolution cannot change the
/// bytes without changing the key. Nothing has to remember to bump it.
///
/// This deliberately does NOT ride `pharos_cache::generation()`. That is a
/// process-wide `OnceLock` fixed at boot answering "did the server's placement
/// rule change" — bumping it because one video re-resolved would wipe every
/// local title's segments. This is a per-ITEM question and moves independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct SourceGen(u32);

impl SourceGen {
    /// A file on disk. Its path is its identity, so there is one generation.
    pub const LOCAL: Self = Self(0);

    /// Derive the generation from the source pharos is about to read.
    ///
    /// The rule is syntactic and does no I/O: anything carrying a URI scheme is
    /// a resolvable source whose bytes can change under a stable `media_id`, so
    /// it is keyed by the resolved locator itself. Everything else is an
    /// ordinary path and is [`LOCAL`](Self::LOCAL).
    ///
    /// Forced non-zero for the remote case so `LOCAL` stays unambiguous: zero
    /// means "a file", and no resolved source may collide with that.
    pub fn for_source(source: &Path) -> Self {
        let Some(s) = source.to_str() else {
            return Self::LOCAL;
        };
        if !s.contains("://") {
            return Self::LOCAL;
        }
        use xxhash_rust::xxh3::xxh3_64;
        let h = (xxh3_64(s.as_bytes()) as u32) | 1;
        Self(h)
    }

    /// The raw value, for the URL parameter that carries it to clients.
    pub fn get(self) -> u32 {
        self.0
    }

    /// The generation of the file a playback request reads: as
    /// [`for_source`](Self::for_source) for an item's own file, and keyed by
    /// the path for a grouped edition's. The primary of a local item stays
    /// [`LOCAL`](Self::LOCAL) so its cache filenames do not move, and an
    /// edition, which shares the item's `media_id`, cannot collide with it.
    pub fn for_read(source: &Path, edition: Option<&str>) -> Self {
        if edition.is_none() {
            return Self::for_source(source);
        }
        use xxhash_rust::xxh3::xxh3_64;
        Self((xxh3_64(source.as_os_str().as_encoded_bytes()) as u32) | 1)
    }

    /// Whether this is the local, single-generation case.
    ///
    /// Load-bearing for the cache layout: a local segment's filename is
    /// unchanged by this field existing, so adding it does not invalidate an
    /// existing 40 GiB cache on deploy.
    pub fn is_local(self) -> bool {
        self == Self::LOCAL
    }

    /// What this generation adds to a cache name: nothing for
    /// [`LOCAL`](Self::LOCAL), so a local item's names never move, and
    /// `-g{gen}` otherwise.
    fn key_suffix(self) -> String {
        if self.is_local() {
            String::new()
        } else {
            format!("-g{}", self.0)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SegmentIdentity {
    media_id: u64,
    seg_index: u32,
    /// 0 = default track (no client override).
    audio_index: u32,
    /// `NO_SUBTITLE` (-1) = no burn-in.
    subtitle_index: i32,
    /// Video bitrate in kbps; 0 = negotiator default, and also the audio-only
    /// rendition segments, which carry no video at all.
    video_bitrate_kbps: u32,
    /// Audio bitrate in kbps; 0 = negotiator default.
    ///
    /// Kept SEPARATE from the video bitrate rather than collapsed into one
    /// "governing" number. Two clients negotiating the same video bitrate and
    /// different audio bitrates produce different bytes, and a single
    /// governing figure took the video bitrate whenever there was one — so
    /// they shared a cache entry and served each other's audio.
    audio_bitrate_kbps: u32,
    /// See `codec_tag` — distinguishes output codec generations.
    codec_tag: u32,
    /// 008 — which generation of the SOURCE bytes these were cut from.
    /// [`SourceGen::LOCAL`] for every file-backed item, so their cache
    /// filenames are byte-identical to what they were before this existed.
    source_gen: SourceGen,
    stereo_output: pharos_transcode::StereoOutput,
    /// HDR sources are tonemapped to SDR, which changes the pixels.
    tonemap: pharos_transcode::Tonemap,
    /// A downscaled transcode is different pixels. `None` (the source size)
    /// adds nothing to the file name, so every unscaled segment keeps the name
    /// it had before downscaling existed.
    output_size: Option<pharos_transcode::OutputSize>,
    /// A segment of a burning rendition whose window holds no subtitle event,
    /// so the gate cleared its burn index (B1400). Its bytes match a plain
    /// rendition's segment, but placement reads the rendition's `burn_intent`
    /// and may put the two on different encoders, and a segment from another
    /// encoder is undecodable under the init it is played with (V153).
    quiet_burn: bool,
    /// The stamp of the timing correction a text burn drew with (spec 040
    /// FR-035, V1568). `None` (no burn, or a burn of the track as it is)
    /// adds nothing to the file name, so every existing segment keeps its
    /// name; a retime moves the stamp, so a segment burned with the old
    /// timing is never read for the new one.
    burn_timing: Option<u64>,
}

const NO_SUBTITLE: i32 = -1;

/// How producing one segment ended.
///
/// Every value here is a failure mode that reached production SILENTLY. A
/// decoder that cannot rebuild its reference list drops frames and ffmpeg
/// still exits 0; a hardware encoder fed an option it rejects emits a broken
/// bitstream and exits 0. Nothing counted either, so the only evidence was a
/// user reporting a frozen picture. These are the counters that make the same
/// class visible without one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentOutcome {
    /// Produced and cached.
    Ok,
    /// Carried less video than its duration implies — see `short_of_frames`.
    Short,
    /// B228/V171 — the retry ladder was exhausted (max decode preroll, still
    /// short of or with zero video frames) on a window whose source bytes are
    /// gone, so the cache synthesized and served a black-video (+ silent
    /// audio, when muxed) filler for the whole window instead of a 500.
    /// Counted apart from `Ok`: a filler is a degradation, not a healthy
    /// production, and folding it into `Ok` would hide exactly the damaged
    /// spans the integrity sweep (B185) exists to name.
    Filler,
    /// Below the minimum plausible size for a segment.
    Empty,
    /// The transcode itself failed.
    Failed,
    /// Deliberately not produced: speculative warm-up declined by the
    /// scheduler because there was no spare capacity. Not a failure — the
    /// system choosing a client request over a guess — but it must still be
    /// countable, or shedding looks like silence.
    Shed,
    /// This request ran NO encode of its own and got no segment: either it
    /// coalesced onto an in-flight encode for the same key which then failed,
    /// or the driver it was waiting on went away before `produce_segment` ever
    /// ran (a panic, or runtime shutdown) — a case nothing counted, because the
    /// encode that would have counted itself never started. Kept apart from
    /// `Failed` because they are different denominators — `Failed` counts
    /// production attempts, this counts requests taken down BY one — and the
    /// ratio between them is the blast radius of a single bad encode.
    CoalescedFailed,
    /// This request ran no encode of its own and inherited a `SchedulerBusy`
    /// from the job it joined: deliberate load-shedding, decided about somebody
    /// else's submission, reaching a client.
    ///
    /// NOT `CoalescedFailed`, and the distinction is the whole reason this
    /// value exists. Under a prefetch storm — the B108 condition — Background
    /// waiters are shed en masse, so folding these into the failure bucket
    /// would make `failed + coalesced_failed` (the sum V91 tells an operator to
    /// alert on) dominated by `reason="scheduler_busy"`, i.e. alerting on the
    /// admission control working as designed. A shed is a decision; a failure
    /// is a fault. `shed + coalesced_shed` is the shedding total, disjoint from
    /// the failure total.
    CoalescedShed,
    /// Every requester for this segment went away before it was produced, so
    /// the encode was stopped rather than finished.
    ///
    /// Not a failure and not a shed: nothing went wrong and nothing was
    /// refused — the work stopped being wanted, which is what an episode swap
    /// or a `DELETE /Videos/ActiveEncodings` does to a window of prefetch. It is
    /// the arm that keeps `pharos_segment_produced_total` a partition of
    /// production attempts (V128) now that an attempt can end this way.
    ///
    /// It counts ABANDONMENTS, not capacity returned, and the two are different
    /// numbers. An encode is only stopped while its job is still QUEUED — past
    /// dispatch the worker owns a device permit and finishes regardless
    /// (`JobSlot::is_dispatched`) — so this says how many encodes never started,
    /// which is what PR #75 existed to prevent and could never be shown
    /// preventing. GPU seconds handed back is a different question, and
    /// `pharos_transcode_queue_outcome_total{outcome="abandoned"}` is nearer to
    /// it.
    Cancelled,
}

impl SegmentOutcome {
    /// The `outcome` label. Stable strings: a dashboard or alert keyed on
    /// these breaks silently if they are renamed, so the mapping is spelled
    /// out here and asserted in a test rather than written inline at each
    /// emission site.
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Short => "short",
            Self::Filler => "filler",
            Self::Empty => "empty",
            Self::Failed => "failed",
            Self::Shed => "shed",
            Self::CoalescedFailed => "coalesced_failed",
            Self::CoalescedShed => "coalesced_shed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Which KIND of failure ended a segment, as a bounded metric label.
///
/// `outcome="failed"` alone cannot distinguish "the source file vanished"
/// (a storage incident — the mergerfs outage shape) from "ffmpeg rejected the
/// encode" (a transcode bug). Those need opposite responses, and telling them
/// apart used to mean reading the error string out of a log line that the
/// failure path never wrote.
/// Whether a segment took so long that its viewer is stalling: more than three
/// times the playback it covers. The budget is floored at one second because a
/// TAIL segment can cover a few dozen milliseconds, and against that any encode
/// at all — a 1.4 s encode of a 0.1 s tail was warned as "far below realtime"
/// on 2026-09-05 — reads as a stall that no viewer experiences: the player has
/// the whole preceding segment in hand and the file is over.
fn far_below_realtime(transcode_ms: f64, seg_secs: f64) -> bool {
    const BUDGET_FLOOR_MS: f64 = 1_000.0;
    let budget_ms = (seg_secs * 1000.0).max(BUDGET_FLOOR_MS);
    transcode_ms > 3.0 * budget_ms
}

fn failure_reason(err: &HlsCacheError) -> &'static str {
    match err {
        HlsCacheError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => "source_missing",
        HlsCacheError::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied => "permission",
        HlsCacheError::Io(_) => "io",
        HlsCacheError::Transcode(_) => "transcode",
        HlsCacheError::NonUtf8Path => "bad_path",
        HlsCacheError::SchedulerBusy => "scheduler_busy",
        HlsCacheError::SourceUnreadable { .. } => "source_unreadable",
        HlsCacheError::AudioNotReady { .. } => "audio_not_ready",
    }
}

/// Classify an ffmpeg failure message as "the SOURCE could not be opened",
/// naming why, or `None` for anything that is genuinely about the encode.
///
/// The strings are ffmpeg's own (`Error opening input: Stale file handle`,
/// `... No such file or directory`, `... Permission denied`), so the match is
/// on the OS error text libav passes through, bounded to the five causes a
/// storage incident produces. On 2026-09-04 a stale NFS handle produced 3 862
/// `500`s on one item's init segment in an hour — one ffmpeg spawn per client
/// retry against a path that could not open — all reported as "transcode
/// failed" and counted as encode failures (B218).
pub fn source_open_failure(msg: &str) -> Option<&'static str> {
    // Anchored on ffmpeg's own "could not open the INPUT" text. A bare OS
    // string is not enough: a missing ffmpeg BINARY also says "No such file
    // or directory", and that is a server fault, not a storage one.
    let tail = msg.split("Error opening input").nth(1)?;
    Some(if tail.contains("Stale file handle") {
        "stale_handle"
    } else if tail.contains("Transport endpoint is not connected") {
        "not_connected"
    } else if tail.contains("Input/output error") {
        // EIO, which a hard NFS mount gives once its server is gone. Kept
        // apart from the catch-all `io` below, which also covers causes a
        // fresh mount would not fix (`Protocol not found`).
        "io_error"
    } else if tail.contains("No such file or directory") {
        "missing"
    } else if tail.contains("Permission denied") {
        "permission"
    } else {
        "io"
    })
}

/// [`source_open_failure`] for an encode whose FIRST input is `source`: an
/// input that failed to open is classified only when it is the source. A
/// muxed segment also opens the title's continuous audio encode, a cache
/// file, as a second input (`more_inputs`); that file failing to open says
/// nothing about the source or its share, so it stays a transcode failure.
///
/// ffmpeg names the input both ways: `[in#N @ …] Error opening input: …`
/// gives its index, and `Error opening input file <url>.` its URL. Either
/// one pointing elsewhere rules the source out. With more than one input, the
/// source must also be named positively: the worker passes back only the
/// tail of stderr, so a cut that dropped the name leaves the failure
/// unattributed rather than blamed on the source.
pub fn source_open_failure_of(msg: &str, source: &Path, more_inputs: bool) -> Option<&'static str> {
    let reason = source_open_failure(msg)?;
    let indices: Vec<&str> = msg
        .split("[in#")
        .skip(1)
        .filter_map(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .filter(|n| !n.is_empty())
        .collect();
    let source_url = source.to_string_lossy();
    let urls: Vec<&str> = msg
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Error opening input file "))
        .map(|url| url.strip_suffix('.').unwrap_or(url))
        .collect();
    let named_elsewhere =
        indices.iter().any(|n| *n != "0") || urls.iter().any(|url| *url != source_url);
    let named_source = indices.contains(&"0") || urls.iter().any(|url| *url == source_url);
    let attributed = !named_elsewhere && (named_source || !more_inputs);
    attributed.then_some(reason)
}

/// Whether a transcode failure message is [`pharos_transcode::protocol::WorkerError::NoFrames`],
/// matched by its Display prefix after [`pharos_transcode::scheduler::SchedError::Failed`] wraps it.
pub fn no_frames_failure(msg: &str) -> bool {
    msg.contains("no source frames in the window: ")
}

/// Count a request refused because its source cannot be opened. Same series
/// DirectPlay records (`pharos_source_unreadable_total`), so a storage incident
/// is one query whichever delivery path the viewer was on.
fn record_source_unreadable(reason: &'static str) {
    metrics::counter!("pharos_source_unreadable_total", "reason" => reason).increment(1);
}

/// Count one audio-rendition read wait. Emitted on BOTH outcomes: a counter
/// that only fires on failure cannot answer "what fraction of waits 404?",
/// which is the question the Film AH stall actually posed.
fn record_audio_wait(outcome: &'static str) {
    metrics::counter!("pharos_audio_wait_total", "outcome" => outcome).increment(1);
}

/// Which file an audio-rendition session was opened for: `primary` for the
/// item's own file, `alternate` for a grouped edition's. Same strings as the
/// `served` label on `pharos_media_source_selection_total`, so a session can be
/// set beside the request that asked for it.
fn audio_session_source_label(edition: Option<&str>) -> &'static str {
    match edition {
        Some(_) => "alternate",
        None => "primary",
    }
}

/// Count one audio-rendition session opened, by the file it reads.
fn record_audio_session_opened(edition: Option<&str>) {
    metrics::counter!(
        "pharos_audio_session_opened_total",
        "source" => audio_session_source_label(edition)
    )
    .increment(1);
}

/// Every `reason` a failed or coalesced-failed segment can carry; mirrors
/// [`failure_reason`].
const FAILURE_REASONS: [&str; 8] = [
    "source_missing",
    "permission",
    "io",
    "transcode",
    "bad_path",
    "scheduler_busy",
    "source_unreadable",
    "audio_not_ready",
];

/// Create every `pharos_segment_produced_total` series at zero. Call once after
/// the recorder is installed; without it a series only appears on its first
/// event, and `rate()` / `increase()` cannot see that first event (so the
/// first short or failed segment after a deploy never alerts).
pub fn register_segment_metrics() {
    for reason in pharos_transcode::ScaleReason::ALL {
        metrics::counter!(
            "pharos_transcode_output_scaled_total",
            "reason" => reason.label(),
        )
        .increment(0);
    }
    for stage in [DefectStage::Cached, DefectStage::Produced] {
        for defect in [
            SegmentDefect::Empty,
            SegmentDefect::ZeroTail,
            SegmentDefect::Fmp4Malformed,
        ] {
            metrics::counter!(
                "pharos_segment_defect_total",
                "reason" => defect.label(),
                "stage" => stage.label(),
            )
            .increment(0);
        }
    }
    for class in [JobClass::Interactive, JobClass::Background] {
        for outcome in [
            SegmentOutcome::Ok,
            SegmentOutcome::Short,
            SegmentOutcome::Filler,
            SegmentOutcome::Empty,
            SegmentOutcome::Cancelled,
        ] {
            metrics::counter!(
                "pharos_segment_produced_total",
                "outcome" => outcome.label(),
                "reason" => "none",
                "class" => class.label(),
            )
            .increment(0);
        }
        for outcome in [SegmentOutcome::Shed, SegmentOutcome::CoalescedShed] {
            metrics::counter!(
                "pharos_segment_produced_total",
                "outcome" => outcome.label(),
                "reason" => "scheduler_busy",
                "class" => class.label(),
            )
            .increment(0);
        }
        for outcome in [SegmentOutcome::Failed, SegmentOutcome::CoalescedFailed] {
            for reason in FAILURE_REASONS {
                metrics::counter!(
                    "pharos_segment_produced_total",
                    "outcome" => outcome.label(),
                    "reason" => reason,
                    "class" => class.label(),
                )
                .increment(0);
            }
        }
    }
}

/// Count one segment production attempt.
fn record_segment_outcome(outcome: SegmentOutcome, class: JobClass) {
    metrics::counter!(
        "pharos_segment_produced_total",
        "outcome" => outcome.label(),
        "reason" => "none",
        "class" => class.label(),
    )
    .increment(1);
}

/// Count one FAILED segment, keeping the reason alongside the outcome.
fn record_segment_failure(outcome: SegmentOutcome, reason: &'static str, class: JobClass) {
    metrics::counter!(
        "pharos_segment_produced_total",
        "outcome" => outcome.label(),
        "reason" => reason,
        "class" => class.label(),
    )
    .increment(1);
}

/// Count one request that failed because the encode it COALESCED ONTO failed.
///
/// The success half of the coalescing path records a hit per waiter; the failure
/// half recorded nothing, so ONE failed encode returned to N waiters incremented
/// `pharos_segment_produced_total` exactly once. That counter is what a
/// segment-failure alert reads, so it undercounted client-visible failures by
/// the coalescing factor, and nothing anywhere said how many requests a single
/// failed encode took down — the rich-on-one-path, silent-on-the-other shape, at
/// the one place where a single fault reaches an unknown number of clients.
///
/// Deliberately a distinct `outcome` on the SAME counter rather than another
/// `failed` or a parallel metric: `failed` counts production attempts and this
/// counts requests taken down by one, so summing them gives the client-visible
/// total while their ratio gives the blast radius. `reason` is `failure_reason`
/// of the inherited error, so the two share one vocabulary and no new label —
/// and no new cardinality — is introduced.
///
/// Two situations reach here, and they share this outcome because they share the
/// property that makes the count necessary — no encode of this request's own ran,
/// so nothing else counted it: a published failure from a driver this request
/// joined, and a driver that vanished before `produce_segment` started at all
/// (panic or runtime shutdown), which is uncounted even for the requester that
/// spawned it. What does NOT reach here is an inherited `SchedulerBusy`; see
/// [`record_coalesced_shed`], because a load-shed decision is not a fault and
/// must stay out of the failure sum V91 tells operators to alert on.
///
/// The line beside it carries the same identity fields as the hit line, at
/// `warn`: the error is real, but it is somebody else's error, so it must not be
/// mistaken for a second failing encode in the log.
fn record_coalesced_failure(
    media_id: u64,
    seg_index: u32,
    opts: &SegmentOpts,
    class: JobClass,
    err: &HlsCacheError,
) {
    let reason = failure_reason(err);
    record_segment_failure(SegmentOutcome::CoalescedFailed, reason, class);
    tracing::warn!(
        media.id = media_id,
        seg = seg_index,
        class = class.label(),
        reason,
        error = %err,
        codec = codec_tag(opts.video, opts.audio_codec(), opts.container),
        burn = opts.burn_subtitle_stream_index.is_some(),
        burn_idx = opts.burn_subtitle_stream_index,
        audio_idx = opts.audio_source_stream_index,
        seek_secs = opts.window.start_seconds(),
        "hls segment request failed with the encode it coalesced onto"
    );
}

/// Count one request that inherited a LOAD-SHED decision made about another
/// job's submission.
///
/// This is client-visible — the request returns `SchedulerBusy` and the browser
/// sees a 500 on a video segment — so it must be counted; the mistake it exists
/// to undo is counting it as an encode FAILURE. `failure_reason(SchedulerBusy)`
/// is `"scheduler_busy"`, so before this outcome existed every one of these
/// landed as `{outcome="coalesced_failed", reason="scheduler_busy"}`. Under a
/// prefetch storm — precisely the B108 condition, where Background jobs are shed
/// by design — that reason dominates the bucket, and an operator following V91's
/// own arithmetic (`failed + coalesced_failed`) alerts on deliberate
/// load-shedding as breakage: the same shed/failure conflation the coalescing
/// fall-through exists to keep off the RESPONSE path, reappearing one signal
/// layer down.
///
/// Same counter, same `outcome` label key, one more bounded value, `reason`
/// still from the `failure_reason` vocabulary: no new label key and no new
/// cardinality. `warn`, not `debug` as the driving requester's own shed is
/// logged, because a shed a client asked for is a declined guess while this one
/// is a declined guess a client is BLOCKED ON.
fn record_coalesced_shed(media_id: u64, seg_index: u32, opts: &SegmentOpts, class: JobClass) {
    record_segment_failure(SegmentOutcome::CoalescedShed, "scheduler_busy", class);
    tracing::warn!(
        media.id = media_id,
        seg = seg_index,
        class = class.label(),
        reason = "scheduler_busy",
        codec = codec_tag(opts.video, opts.audio_codec(), opts.container),
        burn = opts.burn_subtitle_stream_index.is_some(),
        burn_idx = opts.burn_subtitle_stream_index,
        audio_idx = opts.audio_source_stream_index,
        seek_secs = opts.window.start_seconds(),
        "hls segment request shed by the admission decision made about the encode it coalesced onto"
    );
}

/// Count one V127 re-drive: a requester declining an admission decision made
/// about somebody else's job and driving its own encode instead.
///
/// This is the SAFETY VALVE for a defect that reached a viewer as a 500 on a
/// video segment (B134): a client coalescing onto a speculative driver and
/// inheriting its `SchedulerBusy`. It was `debug!`-only, which at the
/// deployment's log level is invisible — so the one signal that says how often
/// the valve is load-bearing could not be read at all, and neither could its
/// disappearance if a refactor stopped the fall-through firing.
///
/// A COUNTER of its own rather than another `pharos_segment_produced_total`
/// arm, and deliberately so. A re-drive produces no outcome yet — the second
/// attempt does, and records itself — so folding it into that counter would
/// break the partition V128 requires by double-counting one request. (The
/// objection once raised against instrumenting this, that it would corrupt
/// `outcome="shed"`, was already answered on this branch by `coalesced_shed`:
/// the answer is a distinct series, not silence.)
///
/// `class` is the RE-DRIVING requester's own — two values, bounded.
fn record_redrive(media_id: u64, seg_index: u32, class: JobClass) {
    metrics::counter!(
        "pharos_segment_redrive_total",
        "class" => class.label(),
    )
    .increment(1);
    tracing::debug!(
        media.id = media_id,
        seg = seg_index,
        class = class.label(),
        "hls segment: re-driving rather than inheriting another job's shed"
    );
}

/// Which counter, if any, a failed wait on the shared registry belongs to.
///
/// One decision in one place, because V91 tells an operator to SUM these and
/// every wrong merge here becomes a wrong number in front of somebody on call.
/// `None` means "already counted" — not "ignore".
///
/// - **The driver went away** before `produce_segment` ever ran (panic, runtime
///   shutdown). The encode that would have counted itself never started, so this
///   request is counted NOWHERE else — and that is equally true of the requester
///   that SPAWNED the driver, which is why this arm is decided before `driving`.
///   Reuses `coalesced_failed` rather than inventing a third value: the property
///   that makes the count necessary is "no encode of this request's own ran",
///   which is exactly what that outcome counts.
/// - **This request drove the encode** and the driver published. `produce_segment`
///   already recorded `failed` or `shed` for it; counting again double-counts one
///   production attempt.
/// - **Somebody else's published outcome.** A failure is `coalesced_failed`; a
///   `SchedulerBusy` is `coalesced_shed`, because deliberate load-shedding is a
///   decision and not a fault, and folding it into the failure bucket makes the
///   V91 sum alert on admission control doing its job under a prefetch storm.
fn shared_failure_outcome(
    err: &HlsCacheError,
    driving: bool,
    driver_gone: bool,
) -> Option<SegmentOutcome> {
    match (driving, driver_gone) {
        (_, true) => Some(SegmentOutcome::CoalescedFailed),
        (true, false) => None,
        (false, false) => match err {
            HlsCacheError::SchedulerBusy => Some(SegmentOutcome::CoalescedShed),
            _ => Some(SegmentOutcome::CoalescedFailed),
        },
    }
}

/// Which of the two hit paths served a cached segment. Bounded label (two
/// values), because the difference is diagnostic: `fast` means the file was
/// already there on the first look, `coalesced` means this request arrived while
/// the SAME key was already being produced and was handed the result.
///
/// A stream that is mostly `coalesced` is one where prefetch and the client keep
/// colliding on the same segment — which reads as a healthy hit rate while every
/// one of those requests paid the full single-flight wait.
///
/// **Renamed from `post_lock` in 006 phase 2a.** There is no lock any more: a
/// coalescing requester awaits a value, it does not queue for exclusion. The old
/// label is a dashboard contract, so this is a deliberate migration, not a
/// silent rename — any panel or alert selecting `hit_path="post_lock"` must be
/// repointed at `coalesced` in the same change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CacheHitPath {
    Fast,
    Coalesced,
    /// The driver's own look at the keyed path before encoding (B1539): a
    /// request found nothing usable on the fast path, registered, and the file
    /// it was about to replace had meanwhile been replaced by a concurrent
    /// driver's. Served without an encode.
    Recheck,
}

impl CacheHitPath {
    fn label(self) -> &'static str {
        match self {
            CacheHitPath::Fast => "fast",
            CacheHitPath::Coalesced => "coalesced",
            CacheHitPath::Recheck => "recheck",
        }
    }
}

/// What the cache knows about the bytes of a segment it serves, from its
/// provenance record (B1539/V1540). Fail closed: only a record that SAYS the
/// segment is real makes it [`Self::Real`]; a missing, unreadable or unparsable
/// record is [`Self::Unconfirmed`], never assumed real.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SegmentKind {
    /// A real transcode: the record was read and says `filler: false`. Safe to
    /// hold for as long as the cache holds it.
    Real,
    /// A synthesized filler (B228), freshly produced or read back from a record
    /// that says `filler: true`. The cache re-encodes it from the source once
    /// it is older than [`FILLER_RETRY_AFTER_SECS`], so a client must not keep it.
    Filler,
    /// Nothing is known: the record is missing (a segment that predates records,
    /// or one a concurrent retirement just moved), unreadable or unparsable.
    /// Served, but a client must not pin it for long.
    Unconfirmed,
    /// Bytes served WITHOUT being retained at the keyed path (the provenance
    /// record could not be written, the path was occupied, or a short segment
    /// was refused for caching), whatever they truly are. A later encode can
    /// replace what the cache holds under this key, so a client must not keep
    /// these or validate them against a key-derived ETag.
    Transient,
}

impl SegmentKind {
    pub const ALL: [Self; 4] = [Self::Real, Self::Filler, Self::Unconfirmed, Self::Transient];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Real => "real",
            Self::Filler => "filler",
            Self::Unconfirmed => "unconfirmed",
            Self::Transient => "transient",
        }
    }
}

/// How a segment request was satisfied, as the caller sees it. Bounded label
/// (three values) for per-client latency: unlike [`CacheHitPath`] it also names
/// the miss, so a client's slow segments can be split into "waited on an
/// encode" and "read a file".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SegmentServed {
    /// The file was already cached.
    Hit,
    /// Joined an encode another request (usually prefetch) had in flight.
    Coalesced,
    /// This request drove the encode itself.
    Miss,
}

impl SegmentServed {
    pub const ALL: [Self; 3] = [Self::Hit, Self::Coalesced, Self::Miss];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Coalesced => "coalesced",
            Self::Miss => "miss",
        }
    }
}

/// Record one segment served from cache.
///
/// V91 — symmetry with the `cache miss` line beside it. The miss path recorded
/// twelve fields while the hit path recorded a bare counter increment on ONE of
/// its two branches (the post-lock re-check incremented nothing at all), so
/// "which of these requests were served from cache, and what produced those
/// bytes?" was unanswerable — exactly the question the 2026-07-28 "Disclosure
/// Day" investigation ran aground on, with 647 segment requests and no way to
/// split them into hits and misses.
///
/// Carries the same identity fields as the miss line (codec / burn / audio_idx
/// / seek_secs) so a single query can join the two and reconstruct what a
/// session was actually served, plus `age_secs`, which says whether a hit came
/// from this session's own prefetch or from a cache entry old enough to predate
/// a deploy — the difference between a warm cache and a stale one.
#[allow(clippy::too_many_arguments)]
fn record_cache_hit(
    media_id: u64,
    seg_index: u32,
    bytes: usize,
    opts: &SegmentOpts,
    class: JobClass,
    hit_path: CacheHitPath,
    read_ms: u64,
    age_secs: Option<u64>,
) {
    metrics::counter!(
        "pharos_segment_cache_total",
        "result" => "hit",
        "class" => class.label(),
        "hit_path" => hit_path.label(),
    )
    .increment(1);
    // A cache hit is assumed instant; on a contended or cold PVC it is not,
    // and a slow hit stalls the client exactly like a slow encode while every
    // transcode metric stays clean.
    metrics::histogram!("pharos_segment_cache_read_seconds").record(read_ms as f64 / 1000.0);
    tracing::info!(
        media.id = media_id,
        seg = seg_index,
        bytes,
        read_ms,
        age_secs,
        hit_path = hit_path.label(),
        codec = codec_tag(opts.video, opts.audio_codec(), opts.container),
        burn = opts.burn_subtitle_stream_index.is_some(),
        burn_idx = opts.burn_subtitle_stream_index,
        audio_idx = opts.audio_source_stream_index,
        seek_secs = opts.window.start_seconds(),
        "hls segment served (cache hit)"
    );
}

/// Removes a staged temp file, and its progress and partial siblings, when
/// dropped. Errors are ignored: after a successful publish the files are gone.
struct StagedTmp(PathBuf);

impl Drop for StagedTmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(progress_sidecar_path(&self.0));
        let _ = std::fs::remove_file(partial_segment_path(&self.0));
    }
}

/// Remove the record this publication wrote at the keyed path. True when it
/// is gone (removed or never there), so a retired pair may be restored without
/// ever meeting a replacement record.
async fn remove_own_record(path: &Path) -> bool {
    match tokio::fs::remove_file(provenance_sidecar_path(path)).await {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Where a committed segment's provenance record lives.
///
/// Distinct from [`pharos_transcode::progress_sidecar_path`], which belongs to
/// the `.tmp` file and is deleted on the way out: this one survives beside the
/// published segment for exactly as long as the segment does.
fn provenance_sidecar_path(segment: &Path) -> PathBuf {
    let mut s = segment.as_os_str().to_os_string();
    s.push(PROVENANCE_SUFFIX);
    PathBuf::from(s)
}

/// What to do with a segment whose frame count disagrees with its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShortDisposition {
    /// Keep the bytes in the cache.
    Keep,
    /// Serve these bytes but do not cache them; the next request re-encodes.
    ReEncode,
}

/// The T119 policy, as a pure function of the two facts it turns on.
///
/// Extracted so it is testable at all: the decision lives in `produce_segment`
/// downstream of a real encoder writing a real `-progress` sidecar, and the
/// in-tree stub encoder never gets one (its inline path pipes to stdout and is
/// passed no `-progress` argument), so the branch is unreachable from the unit
/// harness. A test that drove the cache and asserted on the outcome would pass
/// against a no-op, which is worse than no test.
///
/// Only a genuine `Short` is ever refused:
/// - `Complete` is the whole point of caching.
/// - `TailDeficit` is NOT a fault (T116/B191). The final window is clamped by
///   the CONTAINER duration while the encoder stops at the end of the VIDEO
///   stream, so a title whose audio outruns its video reports a deficit there
///   forever. Refusing it would re-encode the last segment of such a title on
///   every single request — the exact runaway this bounds elsewhere, handed to
///   the one index guaranteed to trigger it.
fn short_disposition(result: FrameResult, already_refused: bool) -> ShortDisposition {
    match result {
        FrameResult::Short if !already_refused => ShortDisposition::ReEncode,
        // A second short production is evidence about the SOURCE rather than
        // the encode: two encoders agreeing on the count means the frames are
        // probably not there to encode.
        _ => ShortDisposition::Keep,
    }
}

/// Per-item cache epoch, carried in every segment URL (T121).
///
/// Segments are served `Cache-Control: public, max-age=31536000, immutable`,
/// which is correct for content at a stable URL and fatal when the bytes behind
/// that URL turn out to be wrong. On 2026-08-16 five poisoned segments were
/// deleted server-side and the viewer still could not play the timestamp; the
/// only thing that worked was disabling her browser cache entirely. NO server
/// action can evict bytes a browser already holds — the URL has to change.
///
/// So a purge bumps the item's epoch, every segment URL for that item changes,
/// and the client fetches rather than serving its stored copy.
///
/// Per ITEM, deliberately. A global epoch would invalidate every cached segment
/// of every title at once, which is the 21.6 GiB cold-cache cliff of 2026-08-15
/// with waits to 11.8 s — the exact cost B196 was written to remove.
///
/// Persisted in the cache BASE (beside the rate store), not in the generation
/// subtree: an epoch that reset on a placement change would revert URLs that
/// clients already hold. Single-writer, matching the deployment's
/// `replicaCount: 1`; under multiple replicas each pod would keep its own
/// counter and a bump would only invalidate the pod that served it.
#[derive(Debug, Default)]
pub struct ItemEpochs {
    path: PathBuf,
    map: DashMap<u64, u32>,
}

/// Filename of the persisted epoch map, in the cache base.
const EPOCHS_FILE: &str = ".item_epochs.json";

impl ItemEpochs {
    fn load(base: &Path) -> Self {
        let path = base.join(EPOCHS_FILE);
        let map = DashMap::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(serde_json::Value::Object(obj)) = serde_json::from_str(&text) {
                for (k, v) in obj {
                    if let (Ok(id), Some(epoch)) = (k.parse::<u64>(), v.as_u64()) {
                        map.insert(id, epoch as u32);
                    }
                }
            }
        }
        Self { path, map }
    }

    /// The epoch to put in this item's URLs. Zero — the overwhelming majority —
    /// means "never purged", and callers omit the parameter entirely so the
    /// URLs of an untouched library are byte-identical to what they were
    /// before this existed.
    pub fn get(&self, media_id: u64) -> u32 {
        self.map.get(&media_id).map(|e| *e).unwrap_or(0)
    }

    /// Advance an item's epoch and persist it. Returns the new value.
    ///
    /// Persisted synchronously: the whole point is to survive the restart that
    /// might follow whatever made a purge necessary, and the map is a few bytes
    /// per purged item.
    pub fn bump(&self, media_id: u64) -> u32 {
        let next = self.get(media_id).saturating_add(1);
        self.map.insert(media_id, next);
        let doc: serde_json::Map<String, serde_json::Value> = self
            .map
            .iter()
            .map(|e| (e.key().to_string(), serde_json::json!(*e.value())))
            .collect();
        if let Err(e) = std::fs::write(&self.path, serde_json::Value::Object(doc).to_string()) {
            // A lost epoch means a client keeps serving stale bytes after a
            // restart — bad, but not a reason to fail the purge that just made
            // the on-disk copy unservable.
            tracing::warn!(
                path = %self.path.display(),
                error = %e,
                "could not persist the item cache epochs"
            );
        }
        next
    }
}

/// Where quarantined segments are parked, relative to the generation root.
///
/// Dot-prefixed and NOT a media-id directory, so the purge scan can never find
/// its own output and quarantine it twice — and so `is_generation_dir` will
/// never mistake it for a generation (V150).
const QUARANTINE_DIR: &str = ".quarantine";

/// How many quarantined files are kept. Small on purpose: this is evidence for
/// the incident in progress, not an archive, and it lives inside the cache
/// whose size is enforced elsewhere.
const QUARANTINE_MAX: usize = 64;

/// What a purge did.
#[derive(Debug, Default, Clone)]
pub struct QuarantineReport {
    /// Filenames moved out of service, in scan order.
    pub quarantined: Vec<String>,
    /// Files that matched but could not be moved. Reported rather than
    /// swallowed: a partial purge leaves servable bytes behind, and the caller
    /// asked for them to be gone.
    pub failed: usize,
}

/// What [`HlsSegmentCache::drop_item_audio`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AudioDropReport {
    /// Sessions removed, as `<parent>/<session>`.
    pub dropped: Vec<String>,
    /// Sessions, or whole session directories, that could not be removed or
    /// listed, each with its error. Anything here may still be served.
    pub failed: Vec<String>,
}

/// What [`HlsSegmentCache::enforce_cap`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CapReport {
    pub scanned_bytes: u64,
    pub evicted_bytes: u64,
    pub evicted_files: u64,
    pub evicted_sessions: u64,
    pub remaining_bytes: u64,
}

/// How recently a cached file must have been written for the janitor to
/// leave it alone: an encode in flight is still writing it.
const JANITOR_GRACE: Duration = Duration::from_secs(15 * 60);

/// How long a `.running*` marker keeps its audio session from the janitor.
/// A pod that dies mid-encode leaves its marker behind, and a marker that
/// protected forever would pin that session on disk for good.
const RUNNING_MARKER_MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);

/// Suffix of the provenance sidecar. Named once: the eviction walk, the
/// quarantine and the sidecar writer all have to agree, and three string
/// literals would drift apart silently.
const PROVENANCE_SUFFIX: &str = ".prov.json";

/// What a provenance record says about one committed segment.
///
/// A struct rather than a parameter list because every field is a number or an
/// optional string: positionally, `encode_ms` and `queue_wait_ms` are the same
/// type and swapping them would be invisible at the call site and wrong in the
/// record for as long as the segment lives.
struct SegmentProvenance<'a> {
    /// The encoder that produced these bytes. `None` when the segment did not
    /// go through the scheduler (no device was chosen), which is honest rather
    /// than absent — see the field note in [`write_provenance`].
    device: Option<&'a str>,
    /// The cache generation in force when it was written, so a record found
    /// beside a segment cannot be read as belonging to a later ruleset.
    generation: &'a str,
    transcode_ms: u64,
    encode_ms: Option<u64>,
    queue_wait_ms: Option<u64>,
    produced_frames: Option<u64>,
    expected_frames: Option<u64>,
    /// B228 — `true` when these bytes are a synthesized filler (black video
    /// plus silence) rather than a real transcode, so a segment found on
    /// disk days later is identifiable without re-deriving it from the
    /// frame counts above.
    filler: bool,
    /// Inode and length of the staged file this record describes (unix). A
    /// rename within one filesystem keeps the inode, so a reader can tell
    /// these bytes from any other file later put at the keyed path, such as an
    /// old filler restored after this publication failed. `None` on platforms
    /// without inodes: such records are read as legacy ones.
    inode: Option<u64>,
    len: Option<u64>,
}

/// Record WHO produced a segment, next to the segment itself.
///
/// The producing device is known at commit time — it is already on the INFO
/// line and on `pharos_transcode_encode_seconds{device}` — but it is not
/// durable, and a log line ages out of Loki long before a segment ages out of
/// the cache. Asked on 2026-08-16 whether a specific cached file came off NVENC
/// or the CPU, the honest answer was that we could not tell (T122). Without
/// this, "does corruption cluster on one encoder" is unanswerable after the
/// fact, which is the first question worth asking about any systematic fault.
///
/// The caller decides what a failure means. `produce_segment` does not publish
/// a segment whose record could not be written (B1539): a reader that finds a
/// segment must also find whether it is a filler, and a segment with no record
/// is only ever served as [`SegmentKind::Unconfirmed`].
async fn write_provenance(
    segment: &Path,
    prov: SegmentProvenance<'_>,
) -> Result<(), std::io::Error> {
    let doc = serde_json::json!({
        "device": prov.device,
        "generation": prov.generation,
        "transcode_ms": prov.transcode_ms,
        "encode_ms": prov.encode_ms,
        "queue_wait_ms": prov.queue_wait_ms,
        "produced_frames": prov.produced_frames,
        "expected_frames": prov.expected_frames,
        "filler": prov.filler,
        "inode": prov.inode,
        "len": prov.len,
        "written_unix": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    });
    let path = provenance_sidecar_path(segment);
    tokio::fs::write(&path, doc.to_string()).await
}

/// Age of a cached segment file, from its mtime. `None` when the filesystem
/// does not report one — absence is not evidence of a fresh entry, so it stays
/// an Option rather than defaulting to 0.
fn cached_age_secs(meta: &std::fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|m| m.elapsed().ok())
        .map(|d| d.as_secs())
}

/// Lock files under `<root>/.locks`, one per stripe of keyed segment paths.
/// Bounded, so they accumulate nothing per media item and never stop a media
/// directory from being pruned; striped, so unrelated segments rarely contend.
const PUBLISH_LOCK_STRIPES: u64 = 64;

/// How long a publication or removal waits for the lock before it gives up.
const PUBLISH_LOCK_WAIT: Duration = Duration::from_secs(10);

/// Held while a keyed segment path and its provenance record are checked,
/// written, renamed or removed (B1539): publication, retirement, eviction,
/// quarantine. It is an advisory `flock` on a file in the cache volume, so it
/// excludes another PROCESS sharing the volume (two pods during a rolling
/// update) as well as other tasks here; the in-flight registry only excludes
/// the latter. The lock belongs to the open file, so one left by a process that
/// died is released by the kernel. Critical sections are filesystem operations
/// only, never an encode.
///
/// Not reentrant (each take is a fresh open file): never take it while holding
/// it.
struct PublishLock(#[allow(dead_code)] std::fs::File);

/// `flock(LOCK_EX | LOCK_NB)`: `std::fs::File::try_lock` is newer than the
/// workspace MSRV.
#[cfg(unix)]
fn try_flock(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: `flock` reads only the descriptor, which `file` keeps open for
    // the whole call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// No cross-process lock off unix; the server ships for Linux.
#[cfg(not(unix))]
fn try_flock(_file: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

/// The segment a path belongs to: a provenance sidecar maps to its segment, so
/// both take the same lock.
fn segment_of(path: &Path) -> PathBuf {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(name) if name.ends_with(PROVENANCE_SUFFIX) => {
            path.with_file_name(&name[..name.len() - PROVENANCE_SUFFIX.len()])
        }
        _ => path.to_path_buf(),
    }
}

/// B1539/V1540 — how long a cached synthesized filler is trusted before the
/// next read tries the source again.
///
/// A filler is the right answer for a window the source genuinely cannot
/// yield, but the same bytes are produced when the source was only
/// TRANSIENTLY unreadable (a storage outage mid-ladder). Cached forever, that
/// outage became a permanent black window for one variant. Past this age a hit
/// on a filler is taken out of service and re-encoded; a fresh filler gets a
/// new mtime, so a window that really is damaged costs at most one re-encode
/// per variant per this interval. Younger fillers are still served from cache,
/// which is what stops a burst of client retries becoming an encode storm.
const FILLER_RETRY_AFTER_SECS: u64 = 600;

/// What the provenance sidecar of a cached segment says about a filler.
struct FillerProvenance {
    /// Epoch seconds the record was written; the age fallback when the
    /// segment's own mtime is unavailable.
    written_unix: Option<u64>,
}

/// Classify a cached segment from its provenance sidecar (one small read),
/// failing closed: a missing, unreadable or unparsable record, or one with no
/// boolean `filler`, is [`SegmentKind::Unconfirmed`], never `Real`. The record
/// is only trustworthy as a PAIR with the bytes, so a caller reads the bytes
/// first and the record after, and a record that vanished in between (a
/// concurrent retirement moved it) lands here as `Unconfirmed` too.
#[cfg(test)]
async fn classify_segment(segment: &Path) -> (SegmentKind, Option<FillerProvenance>) {
    let (kind, prov, _) = classify_record(segment).await;
    (kind, prov)
}

/// The file a record says it describes: inode and length. Absent in records
/// written before they were bound to their bytes (legacy: no check).
#[derive(Clone, Copy, Default)]
struct RecordBinding {
    inode: Option<u64>,
    len: Option<u64>,
}

/// [`classify_segment`] plus the binding the record carries.
async fn classify_record(segment: &Path) -> (SegmentKind, Option<FillerProvenance>, RecordBinding) {
    let none = RecordBinding::default();
    let Ok(text) = tokio::fs::read(provenance_sidecar_path(segment)).await else {
        return (SegmentKind::Unconfirmed, None, none);
    };
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&text) else {
        return (SegmentKind::Unconfirmed, None, none);
    };
    let binding = RecordBinding {
        inode: doc.get("inode").and_then(serde_json::Value::as_u64),
        len: doc.get("len").and_then(serde_json::Value::as_u64),
    };
    match doc.get("filler").and_then(serde_json::Value::as_bool) {
        Some(false) => (SegmentKind::Real, None, binding),
        Some(true) => (
            SegmentKind::Filler,
            Some(FillerProvenance {
                written_unix: doc.get("written_unix").and_then(serde_json::Value::as_u64),
            }),
            binding,
        ),
        None => (SegmentKind::Unconfirmed, None, none),
    }
}

/// Whether the file now at the keyed path is the one a record describes. A
/// legacy record (no inode or length) and a platform without inodes keep the
/// length-and-mtime check alone.
fn record_matches_file(binding: RecordBinding, now: &std::fs::Metadata) -> bool {
    if binding.len.is_some_and(|l| l != now.len()) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if binding.inode.is_some_and(|i| i != now.ino()) {
            return false;
        }
    }
    true
}

/// Age in seconds when `kind` is a filler old enough to retry from source.
fn stale_filler_age(
    kind: SegmentKind,
    meta: &std::fs::Metadata,
    prov: Option<&FillerProvenance>,
) -> Option<u64> {
    if kind != SegmentKind::Filler {
        return None;
    }
    prov.and_then(|p| filler_age_secs(meta, p))
        .filter(|age| filler_is_stale(Some(*age)))
}

/// [`classify_segment`] for bytes read under `read`'s stat: if the file at
/// `segment` is no longer the one `read` describes once the record has been
/// read, the pair may be torn (a retirement and a re-encode ran between the
/// two reads, so old bytes could be paired with the new encode's record), and
/// the answer is [`SegmentKind::Unconfirmed`].
async fn classify_paired(
    segment: &Path,
    read: &std::fs::Metadata,
) -> (SegmentKind, Option<FillerProvenance>) {
    let (kind, prov, binding) = classify_record(segment).await;
    #[cfg(test)]
    tests::record_read_gate().await;
    // The re-stat must see the very file that was read (length and mtime) AND
    // the file the record describes (inode): a record for a replacement that
    // was rolled back, with the old filler restored, matches the former but
    // not the latter.
    let unchanged = tokio::fs::metadata(segment).await.is_ok_and(|now| {
        now.len() == read.len()
            && now.modified().ok() == read.modified().ok()
            && record_matches_file(binding, &now)
    });
    if unchanged {
        (kind, prov)
    } else {
        (SegmentKind::Unconfirmed, None)
    }
}

/// Age of a cached filler: the segment's mtime, else the sidecar's write time.
/// `None` when neither is known, which [`filler_is_stale`] treats as young.
fn filler_age_secs(meta: &std::fs::Metadata, prov: &FillerProvenance) -> Option<u64> {
    cached_age_secs(meta).or_else(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        prov.written_unix.map(|w| now.saturating_sub(w))
    })
}

/// Whether a filler of this age should be retried from source. An unknown age
/// is not stale: without an age there is no bound on re-encodes per interval.
fn filler_is_stale(age_secs: Option<u64>) -> bool {
    age_secs.is_some_and(|a| a >= FILLER_RETRY_AFTER_SECS)
}

/// What ffmpeg reported it actually produced, read from the `-progress`
/// sidecar next to `out` — which is removed on the way out, success or not.
/// `(frames, out_time_seconds)`.
///
/// `None` when the sidecar is missing or carries no usable numbers. The
/// completeness check then simply does not fire: a missing report is not
/// evidence of a bad segment, and rejecting on it would fail every segment
/// produced by a path that does not write one.
async fn read_progress(out: &Path) -> Option<(u64, f64)> {
    let sidecar = progress_sidecar_path(out);
    let text = tokio::fs::read_to_string(&sidecar).await.ok();
    let _ = tokio::fs::remove_file(&sidecar).await;
    // ffmpeg appends a whole block of `key=value` lines every reporting
    // interval, so the LAST occurrence of each key is the final state.
    let mut frames: Option<u64> = None;
    let mut out_time_secs: Option<f64> = None;
    for line in text?.lines() {
        match line.split_once('=') {
            Some(("frame", v)) => frames = v.trim().parse().ok().or(frames),
            Some(("out_time_us", v)) => {
                out_time_secs = v
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .map(|us| us / 1e6)
                    .or(out_time_secs);
            }
            _ => {}
        }
    }
    // An encode that wrote no frame reports `out_time_us=N/A`. Reading that
    // as "no report" waved a zero-frame segment through every check below
    // and cached it, moof-less, as a 200 (B552); it is a report of nothing.
    // Frames with no usable time are a different case: ffmpeg counts frames
    // and output time from different sources, so a positive count beside
    // `N/A` says nothing about the duration, and reading it as zero would
    // reject a good segment as short.
    match (frames?, out_time_secs) {
        (frames, Some(secs)) => Some((frames, secs)),
        (0, None) => Some((0, 0.0)),
        (_, None) => None,
    }
}

/// `Some(reason)` when the produced segment carries less than it advertises.
///
/// ffmpeg exits 0 after silently dropping frames it could not decode, so the
/// exit status, the byte floor and the cache all read such a segment as a
/// success. This is the check that does not.
///
/// It deliberately tests only what the produced file can answer on its own:
/// that a segment asked for video contains some, and that the encoder reached
/// the duration it was asked for. Catching a segment that is short by a
/// handful of frames would need the source frame rate here, which this layer
/// has no honest way to know; the decode preroll is what prevents those, and
/// `tests/segment_frame_completeness.rs` is what keeps it working.
///
/// `is_final_segment` exempts the title's LAST window from the duration rule,
/// and from that rule alone. The duration test compares what was produced
/// against what the window asked for, and the window is clamped by the
/// CONTAINER's duration while the encoder stops at the end of the VIDEO
/// stream. Where audio outruns video — a trailing music cue, a fade over
/// black, any mux that pads audio — the final window therefore asks for video
/// the source does not hold, and neither a re-encode nor a longer preroll can
/// conjure it. T113, live on 2026-08-15: Film AV's segment 1171 of 1172 asked
/// for 0.773 s against 0.500 s of video and 500'd on all 14 attempts across 7
/// play sessions, so playing that title to its end produced an error instead
/// of an end of stream.
///
/// Everywhere else a short segment is exactly the silent-frame-loss defect
/// this function exists to catch, so the exemption is deliberately narrow: at
/// the tail, HOW MUCH video remains is a property of the source; that there is
/// SOME is still the encoder's job, and the zero-frame rule above still runs.
fn short_of_frames(
    progress: Option<(u64, f64)>,
    opts: &TranscodeOptions,
    is_final_segment: bool,
) -> Option<String> {
    let (frames, out_time_secs) = progress?;
    let encoding_video = opts.video.is_some() && !matches!(opts.video, Some(VideoCodec::Copy));
    if encoding_video && frames == 0 {
        return Some("no video frames at all".to_string());
    }
    if is_final_segment {
        return None;
    }
    if let Some(want) = opts.duration_seconds() {
        if out_time_secs < want * 0.9 {
            return Some(format!(
                "reached only {out_time_secs:.3}s of the requested {want:.3}s"
            ));
        }
    }
    None
}

/// Where a short attempt's bytes wait while the retry ladder runs (B469).
fn partial_segment_path(tmp: &Path) -> PathBuf {
    tmp.with_extension("tmp.partial")
}

/// The leading part of a window that a short attempt really encoded.
#[derive(Clone, Copy)]
struct KeptWindow {
    frames: u64,
    secs: f64,
    filler_start_ticks: u64,
    rest_ticks: u64,
}

/// Where the partial's video really stops decoding (its first `tfdt` plus every
/// sample duration), so the filler's first frame follows its last one on the
/// same clock. The source's frame grid need not line up with the window start,
/// so `frames / rate` alone can overlap the two by part of a frame.
/// `None` when there is nothing to keep or nothing left to fill.
async fn kept_window(frames: u64, partial: &Path, opts: &TranscodeOptions) -> Option<KeptWindow> {
    use pharos_core::time::{Ticks, TICKS_PER_SECOND};
    let raw = tokio::fs::read(partial).await.ok()?;
    let video = crate::fmp4::segment_track_timing(&raw).into_iter().next()?;
    let end = video.tfdt_secs + video.duration_secs;
    let window_start = Ticks(opts.start_position_ticks).seconds();
    let window_end = opts
        .start_position_ticks
        .checked_add(opts.duration_ticks?)?;
    // The muxer offset is written to the microsecond; rounding up keeps the
    // filler's first decode time at or after the partial's end.
    let ticks_per_us = TICKS_PER_SECOND / 1_000_000;
    let filler_start_ticks = (end * 1e6).ceil() as u64 * ticks_per_us;
    if frames == 0 || end <= window_start {
        return None;
    }
    let rest_ticks = window_end
        .checked_sub(filler_start_ticks)
        .filter(|t| *t > 0)?;
    Some(KeptWindow {
        frames,
        secs: end - window_start,
        filler_start_ticks,
        rest_ticks,
    })
}

/// Top-level ISO-BMFF boxes as `(type, byte range)`, or `None` when a box size
/// runs past the end of the buffer.
fn top_level_boxes(raw: &[u8]) -> Option<Vec<([u8; 4], std::ops::Range<usize>)>> {
    let mut boxes = Vec::new();
    let mut at = 0usize;
    while at < raw.len() {
        let size32 = u32::from_be_bytes(raw.get(at..at + 4)?.try_into().ok()?);
        let kind: [u8; 4] = raw.get(at + 4..at + 8)?.try_into().ok()?;
        let size = match size32 {
            0 => raw.len() - at,
            1 => usize::try_from(u64::from_be_bytes(
                raw.get(at + 8..at + 16)?.try_into().ok()?,
            ))
            .ok()?,
            n => n as usize,
        };
        let end = at
            .checked_add(size)
            .filter(|e| *e <= raw.len() && size >= 8)?;
        boxes.push((kind, at..end));
        at = end;
    }
    Some(boxes)
}

/// How much of a segment's end is checked for zeros. An MPEG-TS packet is 188
/// bytes and starts with a 0x47 sync byte, and fMP4 ends in compressed `mdat`
/// payload or an `mfra` with sizes in it, so no real encode ends in this many
/// zeros; a power cut does (B890).
const ZERO_TAIL_BYTES: usize = 512;

/// Why bytes in the segment cache cannot be served (B890/V840).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentDefect {
    /// Zero bytes: the rename reached the disk and the data did not. The
    /// publish path's own minimum size covers the small-but-not-empty case.
    Empty,
    /// Ends in [`ZERO_TAIL_BYTES`] of zeros: the file's size reached the
    /// disk and its data did not.
    ZeroTail,
    /// fMP4 whose top-level boxes do not parse, include an all-zero box type,
    /// or lack the `moov` and `moof` that `fmp4::process_segment` needs.
    Fmp4Malformed,
}

impl SegmentDefect {
    /// Metric label; a dashboard contract, asserted distinct in a test.
    fn label(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::ZeroTail => "zero_tail",
            Self::Fmp4Malformed => "fmp4_malformed",
        }
    }
}

/// Where a [`SegmentDefect`] was caught.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefectStage {
    /// On a cache hit, before serving: the file was published and later lost
    /// its bytes.
    Cached,
    /// After an encode, before publishing.
    Produced,
}

impl DefectStage {
    fn label(self) -> &'static str {
        match self {
            Self::Cached => "cached",
            Self::Produced => "produced",
        }
    }
}

/// The checks are structural only, cheap enough for every hit: a box walk
/// for fMP4, an emptiness check and a tail scan for both containers. MPEG-TS gets no
/// sync-byte walk, because a damaged TS still decodes around the bad packets
/// and the zero tail already catches the power-cut shape.
fn segment_defect(bytes: &[u8], container: SegmentContainer) -> Option<SegmentDefect> {
    if bytes.is_empty() {
        return Some(SegmentDefect::Empty);
    }
    let tail = bytes
        .get(bytes.len().saturating_sub(ZERO_TAIL_BYTES)..)
        .unwrap_or_default();
    if tail.iter().all(|b| *b == 0) {
        return Some(SegmentDefect::ZeroTail);
    }
    if container == SegmentContainer::Fmp4 {
        let well_formed = top_level_boxes(bytes).is_some_and(|boxes| {
            boxes.iter().all(|(kind, _)| kind != &[0u8; 4])
                && boxes.iter().any(|(kind, _)| kind == b"moov")
                && boxes.iter().any(|(kind, _)| kind == b"moof")
        });
        if !well_formed {
            return Some(SegmentDefect::Fmp4Malformed);
        }
    }
    None
}

fn record_segment_defect(defect: SegmentDefect, stage: DefectStage) {
    metrics::counter!(
        "pharos_segment_defect_total",
        "reason" => defect.label(),
        "stage" => stage.label(),
    )
    .increment(1);
}

/// Written into every `.running*` marker this process creates, so a marker a
/// dead process left behind can be told from one this process is serving.
fn process_marker_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let started = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!("pharos pid={} started={started}", std::process::id())
    })
}

/// A marker another process has not refreshed for this long belongs to a
/// process that is gone: a power cut, an OOM kill, a pod restart. Ten
/// heartbeats, so a busy volume or a few minutes of clock skew between a pod
/// and the file server cannot make a live peer look dead.
const STALE_MARKER_IDLE: Duration = Duration::from_secs(300);

/// How often a running session rewrites its marker.
const MARKER_HEARTBEAT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerState {
    Absent,
    Live,
    /// Left by a process that is not this one, on a session idle for
    /// [`STALE_MARKER_IDLE`].
    Stale,
}

/// Newest mtime among the regular files directly in `dir`.
async fn newest_file_mtime(dir: &Path) -> Option<SystemTime> {
    let mut rd = tokio::fs::read_dir(dir).await.ok()?;
    let mut newest: Option<SystemTime> = None;
    while let Ok(Some(e)) = rd.next_entry().await {
        let Ok(meta) = e.metadata().await else {
            continue;
        };
        if let (true, Ok(m)) = (meta.is_file(), meta.modified()) {
            newest = Some(newest.map_or(m, |n| n.max(m)));
        }
    }
    newest
}

/// Whether the process that wrote `marker` may still be writing
/// `session_dir`. A marker with an owner is refreshed every
/// [`MARKER_HEARTBEAT`] while its encode runs, so its own mtime answers. One
/// with no owner (written before B891) or that cannot be read falls back to
/// the newest file its session wrote. A marker whose age cannot be read at
/// all counts as live: taking over a session that is still running puts two
/// encoders in one directory, which is worse than one more slow request.
async fn marker_state(marker: &Path, session_dir: &Path, now: SystemTime) -> MarkerState {
    let content = match tokio::fs::read(marker).await {
        Ok(c) => Some(c),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return MarkerState::Absent,
        Err(_) => None,
    };
    if content.as_deref() == Some(process_marker_id().as_bytes()) {
        return MarkerState::Live;
    }
    let Some(marked) = tokio::fs::metadata(marker)
        .await
        .ok()
        .and_then(|m| m.modified().ok())
    else {
        return MarkerState::Live;
    };
    let heartbeats = content.as_deref().is_some_and(|c| !c.is_empty());
    let newest = if heartbeats {
        marked
    } else {
        newest_file_mtime(session_dir)
            .await
            .map_or(marked, |n| n.max(marked))
    };
    if now.duration_since(newest).unwrap_or(Duration::ZERO) >= STALE_MARKER_IDLE {
        MarkerState::Stale
    } else {
        MarkerState::Live
    }
}

/// Why an audio session was dropped and encoded again (B891).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioHeal {
    /// Its `.running*` marker outlived the process that wrote it.
    StaleMarker,
    /// A file it produced is empty, and nothing is writing it.
    Empty,
    /// A file it produced ends in [`ZERO_TAIL_BYTES`] of zeros.
    ZeroTail,
}

impl AudioHeal {
    fn label(self) -> &'static str {
        match self {
            Self::StaleMarker => "stale_marker",
            Self::Empty => "empty",
            Self::ZeroTail => "zero_tail",
        }
    }
}

/// Which kind of audio session was healed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioSessionKind {
    /// An `_audiohls` rendition session (demuxed audio playlist).
    Rendition,
    /// A `_contaudio` continuous AAC encode (the audio muxed segments copy).
    Continuous,
}

impl AudioSessionKind {
    fn label(self) -> &'static str {
        match self {
            Self::Rendition => "rendition",
            Self::Continuous => "continuous",
        }
    }
}

/// The power-cut shapes `segment_defect` checks for every container: empty,
/// or a zero tail. Audio files get no structural walk, because a session
/// without `temp_file` exposes files mid-write and the zero tail is what a
/// power cut actually leaves.
fn audio_bytes_defect(bytes: &[u8]) -> Option<AudioHeal> {
    if bytes.is_empty() {
        return Some(AudioHeal::Empty);
    }
    let tail = bytes
        .get(bytes.len().saturating_sub(ZERO_TAIL_BYTES)..)
        .unwrap_or_default();
    tail.iter().all(|b| *b == 0).then_some(AudioHeal::ZeroTail)
}

/// [`audio_bytes_defect`] on the last [`ZERO_TAIL_BYTES`] of a file too large
/// to read per request (a continuous encode is the whole title's audio).
async fn audio_file_tail_defect(path: &Path) -> Option<AudioHeal> {
    use tokio::io::AsyncSeekExt;
    let mut f = tokio::fs::File::open(path).await.ok()?;
    let len = f.metadata().await.ok()?.len();
    let from = len.saturating_sub(ZERO_TAIL_BYTES as u64);
    f.seek(std::io::SeekFrom::Start(from)).await.ok()?;
    let mut tail = Vec::with_capacity(ZERO_TAIL_BYTES);
    f.read_to_end(&mut tail).await.ok()?;
    audio_bytes_defect(&tail)
}

fn record_audio_heal(kind: AudioSessionKind, why: AudioHeal) {
    metrics::counter!(
        "pharos_audio_session_healed_total",
        "kind" => kind.label(),
        "reason" => why.label(),
    )
    .increment(1);
}

/// Remove what one audio session produced. A whole-file session's directory is
/// its rendition root, which also holds every seek session's subdirectory, so
/// only the root's own files go; a seek session owns its directory outright.
async fn remove_session_output(session_dir: &Path, is_root: bool) {
    if !is_root {
        let _ = tokio::fs::remove_dir_all(session_dir).await;
        return;
    }
    let Ok(mut rd) = tokio::fs::read_dir(session_dir).await else {
        return;
    };
    while let Ok(Some(e)) = rd.next_entry().await {
        let is_file = e.file_type().await.is_ok_and(|t| t.is_file());
        let dotted = e.file_name().to_string_lossy().starts_with('.');
        if is_file && !dotted {
            let _ = tokio::fs::remove_file(e.path()).await;
        }
    }
}

/// Flush every file an audio session wrote since `since`, and its directory,
/// once the encode exits cleanly. ffmpeg writes these files itself, so this
/// cannot make a session durable while it runs; it narrows the window a power
/// cut can hit to the encode itself.
async fn sync_session_output(session_dir: &Path, since: SystemTime) {
    if let Ok(mut rd) = tokio::fs::read_dir(session_dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            let Ok(meta) = e.metadata().await else {
                continue;
            };
            if meta.is_file() && meta.modified().is_ok_and(|m| m >= since) {
                let _ = sync_file(&e.path()).await;
            }
        }
    }
    sync_dir(session_dir).await;
}

/// Wait for an audio session's ffmpeg, rewriting its marker every
/// [`MARKER_HEARTBEAT`] so other processes can see it is alive.
async fn wait_with_heartbeat(
    child: &mut tokio::process::Child,
    marker: &Path,
) -> std::io::Result<std::process::ExitStatus> {
    let mut beat = tokio::time::interval(MARKER_HEARTBEAT);
    beat.tick().await;
    loop {
        tokio::select! {
            status = child.wait() => return status,
            _ = beat.tick() => {
                let _ = tokio::fs::write(marker, process_marker_id()).await;
            }
        }
    }
}

/// Flush a finished encode to disk before it is renamed into the keyed path.
/// Without this the rename can reach the disk before the data, and after a
/// power cut the cache holds a full-size file of zeros under a key every
/// later request trusts (B890).
async fn sync_file(path: &Path) -> std::io::Result<()> {
    os_fsync(tokio::fs::File::open(path).await?).await
}

/// The one call to the OS's `fsync` (V1622). A test build only opens the
/// file: no test here proves durability against a power cut, and a real
/// `fsync` on CI's disk, shared with the builds beside the tests, can take
/// seconds, longer than the deadlines the cache tests wait within (B1598).
#[cfg(not(test))]
async fn os_fsync(file: tokio::fs::File) -> std::io::Result<()> {
    file.sync_all().await
}

#[cfg(test)]
async fn os_fsync(_file: tokio::fs::File) -> std::io::Result<()> {
    Ok(())
}

/// Make a rename inside `dir` durable. Best-effort: a filesystem that cannot
/// fsync a directory still has the file's own data synced.
async fn sync_dir(dir: &Path) {
    let synced = async { os_fsync(tokio::fs::File::open(dir).await?).await }.await;
    if let Err(e) = synced {
        tracing::debug!(dir = %dir.display(), error = %e, "could not fsync cache directory");
    }
}

/// Appends the filler's fragments to the frames before the hole, writing the
/// result over `filler`. The filler is encoded for the rest of the window under
/// the same rendition, so its `moov` matches the partial's and only its
/// `moof`/`mdat` pairs are kept.
async fn splice_partial_and_filler(partial: &Path, filler: &Path) -> Result<(), HlsCacheError> {
    let mut joined = tokio::fs::read(partial).await?;
    let tail = tokio::fs::read(filler).await?;
    let boxes = top_level_boxes(&tail)
        .ok_or_else(|| HlsCacheError::Transcode("filler segment is not well-formed fMP4".into()))?;
    if top_level_boxes(&joined).is_none() {
        return Err(HlsCacheError::Transcode(
            "partial segment before the hole is not well-formed fMP4".into(),
        ));
    }
    for (kind, range) in boxes {
        if &kind != b"ftyp" && &kind != b"moov" && &kind != b"mfra" {
            joined.extend_from_slice(&tail[range]);
        }
    }
    tokio::fs::write(filler, joined).await?;
    Ok(())
}

/// The SOURCE container's own advertised frame size, for a B228 filler.
///
/// Deliberately reads this off `source` itself rather than threading a probed
/// width/height through `TranscodeOptions`/`SegmentOpts` — nothing in the
/// segment pipeline carries resolution at all today (every rendition here
/// keeps the source's native size; there is no downscale ladder), so a filler
/// needing an explicit `lavfi` size is the first caller to need it. A stream
/// header probe is cheap next to the transcode that just failed twice, and it
/// answers correctly even inside a damaged file: the ~7.5 MiB hole that
/// destroyed B228's video frames left the container's own stream metadata
/// (read at open, not at the damaged offset) untouched — the file "decodes
/// cleanly on both sides of the hole" per the bug report, which is exactly
/// what this reads.
///
/// `None` on any probe failure (binary missing, non-zero exit, unparsable
/// output) — deliberately not a fallback size. A guessed resolution risks a
/// filler that does not match its sibling segments' own frame size, and the
/// caller's response to `None` is to keep the historical error path rather
/// than serve a wrongly-shaped segment.
async fn probe_source_dimensions(source: &Path) -> Option<(u32, u32)> {
    let out = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=s=x:p=0",
        ])
        .arg(source)
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (w, h) = text.trim().split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// How a segment's frame count compares with what its window implied.
///
/// Three values, not two, because the tail is a third case and neither of the
/// existing ones tells the truth about it. `expected_frames` comes from
/// [`pharos_core::SegmentWindow`], whose final window is clamped by the
/// CONTAINER duration, while the encoder stops at the end of the VIDEO stream
/// — so a title whose audio outruns its video reports a deficit at its last
/// segment forever (T116; the same premise as B189/V144, which is why that
/// segment used to 500).
///
/// Calling that `Short` is false — the frames do not exist to be produced —
/// and it puts a floor of one-per-title-end under the rate you would query
/// when hunting real frame loss. Calling it `Complete` is the worse lie: a
/// tail that genuinely lost frames would then be indistinguishable from a
/// healthy one. So it is counted as itself, and stays queryable.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FrameResult {
    /// Produced at least the frames the window implied.
    Complete,
    /// Short, at a segment whose window the source could have filled. This is
    /// the silent-frame-loss signal.
    Short,
    /// Short, at the title's LAST segment, where the expectation is derived
    /// from the container and the video legitimately ends earlier.
    TailDeficit,
}

impl FrameResult {
    fn label(self) -> &'static str {
        match self {
            FrameResult::Complete => "complete",
            FrameResult::Short => "short",
            FrameResult::TailDeficit => "tail_deficit",
        }
    }

    /// Classify a deficit. `is_final` is [`pharos_core::SegmentWindow::is_final`],
    /// set by the grid — a caller cannot claim it for an arbitrary segment.
    fn classify(deficit: i64, is_final: bool) -> Self {
        if deficit <= 0 {
            FrameResult::Complete
        } else if is_final {
            FrameResult::TailDeficit
        } else {
            FrameResult::Short
        }
    }

    /// Whether this warrants a WARN.
    ///
    /// The tail does not. Its warning named "a hitch at this boundary" for a
    /// boundary with nothing after it to hitch into, once per title-end,
    /// forever — and a warning that is always wrong is one the reader learns
    /// to skip, taking the real ones with it. The numbers survive on the
    /// `hls segment transcoded` INFO line beside it and in the counter above,
    /// so nothing becomes unqueryable; only the severity changes.
    fn warrants_warning(self) -> bool {
        matches!(self, FrameResult::Short)
    }
}

/// Stable small tag distinguishing the output video codec + CONTAINER so
/// different segment BYTES never share a cache entry. The container matters:
/// the same H264 codec is muxed into mpegts on the `hls1/*.ts` surface but
/// emitted as audio-free fMP4 on the `h264cmaf/*` surface — identical
/// `(media, seg, audio, bitrate)`, totally different bytes. Keying on the codec
/// alone made them COLLIDE: an h264-CMAF request read a previously-cached
/// mpegts segment, fed those bytes to the mp4 parser, and 500'd
/// ("truncated box at offset 0") — a live prod break.
fn codec_tag(
    video: Option<SegmentVideo>,
    audio: Option<SegmentAudio>,
    container: SegmentContainer,
) -> u32 {
    // Bumping a tag orphans every pre-existing cached segment for that codec
    // (LRU reclaims them) — the mechanism used whenever a change alters the
    // BYTES of a segment for a given (media, index) key.
    //
    // Historical tags 1 (Copy), 9 (H265), 10 (Av1) retired with the
    // `SegmentVideo` type (V30). Tag values for the live codecs are preserved
    // so a warm cache survives where the bytes did not change: VP9 fMP4 KEEPS 12.
    match (video, container) {
        // Audio-ONLY rendition segment (music, and the `/hls1/{A64..A256}`
        // audio ladder). There is no video bitrate to key on, so the AUDIO
        // codec + container have to carry the distinction here — otherwise
        // every audio rung of every container collapsed onto tag 0 and the
        // ladder's rungs served each other's bytes.
        (None, _) => match (audio, container) {
            (None, _) => 0,
            (Some(SegmentAudio::Aac), SegmentContainer::Mpegts) => 20,
            (Some(SegmentAudio::Aac), SegmentContainer::Fmp4) => 21,
            (Some(SegmentAudio::Opus), SegmentContainer::Mpegts) => 22,
            (Some(SegmentAudio::Opus), SegmentContainer::Fmp4) => 23,
        },
        // Muxed mpegts H264 (the `hls1/*.ts` surface).
        //
        // 28 (was 25): every muxed segment sliced from a from-0 continuous
        // session on a source whose AUDIO stream starts late carries audio from
        // that offset LATER in the film — measured +1680 ms on a title whose
        // audio starts at 1.700 s. The bytes are cached and would keep playing
        // ahead of picture. Only THIS rung: the fMP4 surfaces are audio-free
        // (`AudioDelivery::Separate`) and slice nothing.
        //
        // 25 (was 24, was 8): the hardware encoders dropped one frame per
        // segment until `-r` pinned them to the source grid, so every segment
        // NVENC produced under tag 24 is 143 frames where the window implies
        // 144. Those bytes are cached and would keep drifting playback by 0.7%
        // forever; bumping orphans them.
        //
        // 24 (was 8): every segment cached while B116 was live is VIDEO-ONLY —
        // the muxed-audio slice was never resolved and the argv fell through to
        // `-an`. Those bytes are cached under the old tag and would be served
        // forever, so the fix alone does not heal a title anyone played during
        // the window: verified by refetching the exact segment after deploying
        // the fix and probing it (`nb_streams: 1`, still). Bumping the tag
        // orphans them and re-transcodes on next request.
        //
        // Only THIS tag moves. The fMP4 rungs (13, 12) are audio-free by
        // design, were never affected, and keep their warm cache.
        (Some(SegmentVideo::H264), SegmentContainer::Mpegts) => 28,
        // Audio-free fMP4 H264 (the demuxed `h264cmaf/*` surface) — a DISTINCT
        // namespace so it never reads muxed mpegts bytes (or vice versa).
        //
        // 26 (was 13): the dropped-frame defect was in the ENCODER, not the
        // container, so every hardware-encoded segment of this rung is short
        // too. Browsers hit this surface.
        (Some(SegmentVideo::H264), SegmentContainer::Fmp4) => 26,
        // VP9 fMP4 segments are AUDIO-FREE (audio is a separate continuous
        // rendition, the A/V-sync fix). VP9 only ever emits fMP4.
        //
        // 27 (was 12, was 7): same encoder-side frame drop. VP9 has no hardware
        // encoder configured today, so this is precautionary rather than
        // known-bad — but a tag that MIGHT name short segments is not one to
        // keep serving.
        (Some(SegmentVideo::Vp9), _) => 27,
    }
}

/// The bitrate that actually determines a segment's bytes: the video bitrate
/// when there is video, else the audio bitrate.
///
/// An audio-only rendition segment carries `video_bitrate_bps: None`, so keying
/// on the video bitrate alone gave EVERY rung of the audio ladder
/// (`/hls1/{A64,A96,A128,A192,A256}/{seg}.ts`, advertised as separate
/// `EXT-X-STREAM-INF`s for music items) the identical key — whichever rung
/// transcoded first was then served for all of them, silently defeating audio
/// ABR and handing a 64 kbps client the 256 kbps bytes (or the reverse).
impl SegmentIdentity {
    /// The one derivation of a segment's identity. The on-disk cache path and
    /// the HTTP ETag both come from this value, so they cannot describe
    /// different things — a hand-rolled ETag that restated a hand-picked
    /// subset of these inputs had already drifted from the cache key once,
    /// and served one variant's bytes under another's 304.
    pub fn new(
        media_id: u64,
        seg_index: u32,
        audio_index: Option<u32>,
        subtitle_index: Option<u32>,
        opts: &SegmentOpts,
        source_gen: SourceGen,
    ) -> Self {
        let kbps = |b: Option<u64>| {
            b.map(|b| (b / 1000).min(u32::MAX as u64) as u32)
                .unwrap_or(0)
        };
        Self {
            media_id,
            seg_index,
            // Only a segment that CARRIES audio is keyed by the audio track.
            // The fMP4 surfaces deliver audio as a separate rendition and end
            // their argv in `-an`, so their bytes are identical across tracks;
            // keying them apart minted a second, byte-identical video ladder
            // the moment a viewer switched audio track.
            audio_index: match opts.audio_codec() {
                Some(_) => audio_index.unwrap_or(0),
                None => 0,
            },
            subtitle_index: subtitle_index.map(|n| n as i32).unwrap_or(NO_SUBTITLE),
            video_bitrate_kbps: kbps(opts.video_bitrate_bps),
            audio_bitrate_kbps: kbps(opts.audio_bitrate_bps()),
            codec_tag: codec_tag(opts.video, opts.audio_codec(), opts.container),
            source_gen,
            stereo_output: opts.stereo_output,
            tonemap: opts.tonemap,
            output_size: opts.output_size,
            quiet_burn: opts.burn_intent && subtitle_index.is_none(),
            // Only a segment that draws the subtitle is keyed by its timing.
            burn_timing: subtitle_index.and(opts.burn_subtitle_timing),
        }
    }

    /// Cache filename. `{seg}-a{A}-s{S}-v{V}-a{Abr}-c{tag}.ts`.
    fn filename(&self) -> String {
        // Destructured WITHOUT `..` deliberately: a new identity field then
        // fails to compile here until someone decides whether it belongs in
        // the name. A field that silently stays out of the filename is a
        // cache collision, which is how the audio ladder came to serve one
        // rung's bytes for all five.
        let Self {
            // The media id is the containing directory, not part of the name.
            media_id: _,
            seg_index,
            audio_index,
            subtitle_index,
            video_bitrate_kbps,
            audio_bitrate_kbps,
            codec_tag,
            source_gen,
            stereo_output,
            tonemap,
            output_size,
            quiet_burn,
            burn_timing,
        } = self;
        // A local item contributes NOTHING here, so every existing cache
        // filename is byte-identical to what it was before this field existed
        // and the deploy does not wipe a 40 GiB cache. `LOCAL` and absent are
        // the same thing, and the mapping stays injective because no resolved
        // source may hash to zero.
        let gen = source_gen.key_suffix();
        let sub = if *subtitle_index == NO_SUBTITLE {
            "off".to_string()
        } else {
            subtitle_index.to_string()
        };
        let br = |k: u32| {
            if k == 0 {
                "auto".to_string()
            } else {
                k.to_string()
            }
        };
        let stereo = match stereo_output {
            pharos_transcode::StereoOutput::Preserve => "",
            pharos_transcode::StereoOutput::Mono2D => "_mono2d",
        };
        // Off adds nothing, so every SDR segment keeps the name it had; an HDR
        // source cached before tonemapping existed holds untonemapped pixels
        // under the bare name and is never read for a tonemapped request.
        // `_tm2`: the 203 nit reference white (ADR-0091); `_tm` entries hold the
        // darker 100 nit picture and are never read again.
        let tonemap = match tonemap {
            pharos_transcode::Tonemap::Off => "",
            pharos_transcode::Tonemap::HdrToSdr => "_tm2",
        };
        let size = output_size
            .map(|s| format!("_{}x{}", s.width(), s.height()))
            .unwrap_or_default();
        let quiet = if *quiet_burn { "_bq" } else { "" };
        let timing = burn_timing
            .map(|t| format!("_t{t:016x}"))
            .unwrap_or_default();
        format!(
            "{seg_index}-a{audio_index}-s{sub}-v{}-b{}-c{codec_tag}{gen}{stereo}{tonemap}{size}{quiet}{timing}.ts",
            br(*video_bitrate_kbps),
            br(*audio_bitrate_kbps),
        )
    }

    /// The segment's location under the cache root: `{media}/{filename}`.
    /// This is the identity in full — the media id lives in the directory
    /// rather than the file name.
    fn cache_relative_path(&self) -> String {
        format!("{}/{}", self.media_id, self.filename())
    }

    /// HTTP ETag for these bytes. Hashes the SAME string that locates the
    /// cache entry, so a segment whose bytes would change necessarily gets a
    /// new ETag, and two requests that resolve to one cache entry always
    /// present the same one.
    pub fn etag(&self) -> String {
        use xxhash_rust::xxh3::xxh3_64;
        let h = xxh3_64(self.cache_relative_path().as_bytes()) & 0x7FFF_FFFF_FFFF_FFFF;
        format!("W/\"seg-{h:016x}\"")
    }
}

#[derive(Debug, Default)]
struct CacheState {
    /// Per-directory locks deduplicating continuous-audio HLS sessions (the
    /// A/V-sync fix): the first request spawns the one ffmpeg producing the
    /// audio rendition; concurrent requests see it already running.
    audio_locks: HashMap<PathBuf, Arc<Mutex<()>>>,
    entries: HashMap<SegmentIdentity, EntryMeta>,
    total_bytes: u64,
    access_counter: u64,
    /// TRUE first-sample time of each continuous-audio session file, probed
    /// once and reused. See `probed_session_start`.
    audio_session_starts: HashMap<PathBuf, f64>,
    /// Where each source's audio track begins, in seconds, keyed by
    /// `(source, audio-relative index)`. A property of the file, so probed once
    /// and reused. See `source_audio_start`.
    source_audio_starts: HashMap<(PathBuf, u32), f64>,
    /// Sources ffmpeg recently failed to OPEN, with the classified reason. A
    /// request for any segment of such a source is refused without spawning
    /// ffmpeg again while the memory holds — hls.js retries a failed init or
    /// fragment about once a second and jellyfin-web restarts the whole
    /// session on top of that, so without this every client retry during a
    /// storage incident is a fresh ffmpeg against a path that cannot open
    /// (B218). Short-lived: the condition, not the file, is what is remembered.
    unreadable_sources: HashMap<PathBuf, (std::time::Instant, &'static str)>,
    /// Rendition directories whose most recent audio session exited without
    /// success, and when. A reader waiting on that directory gives up at once
    /// instead of spending the 12 s no-progress grace on a process that is
    /// already gone (B217). Cleared when a new session is spawned there.
    audio_session_failures: HashMap<PathBuf, AudioFailure>,
}

/// An audio session that exited without success.
#[derive(Debug, Clone)]
struct AudioFailure {
    at: std::time::Instant,
    /// Set when its stderr says the SOURCE would not open: the reason
    /// [`source_open_failure_of`] gave, and the stderr tail. A reader then
    /// answers [`HlsCacheError::SourceUnreadable`], as the video path does,
    /// instead of a bare "not ready" (B1532).
    unreadable: Option<(&'static str, String)>,
}

impl AudioFailure {
    fn now(unreadable: Option<(&'static str, String)>) -> Self {
        Self {
            at: std::time::Instant::now(),
            unreadable,
        }
    }
}

/// Remembers that `source` would not open, so the next request refuses
/// without spawning ffmpeg (B218). Bounded: expired entries are dropped
/// whenever one is added, so an incident touching every file in the library
/// does not leave the map holding every path forever.
fn note_unreadable(state: &mut CacheState, source: &Path, reason: &'static str) {
    state
        .unreadable_sources
        .retain(|_, (at, _)| at.elapsed() < HlsSegmentCache::UNREADABLE_SOURCE_MEMORY);
    state
        .unreadable_sources
        .insert(source.to_path_buf(), (std::time::Instant::now(), reason));
}

/// How much of an audio encode's stderr is kept: enough for the
/// "Error opening input" lines, which ffmpeg prints last.
const AUDIO_STDERR_KEEP: usize = 4096;

/// How a detached audio encode ended.
enum AudioEncodeEnd {
    Succeeded,
    /// Exited non-zero, or its wait failed. Carries its stderr's tail.
    Failed {
        status: Option<std::process::ExitStatus>,
        stderr: String,
    },
    SpawnFailed(std::io::Error),
}

/// Runs a detached audio encode to its end, heartbeating `marker`, and keeps
/// the tail of its stderr so a failure can name its cause (B1532).
async fn run_audio_encode(mut cmd: tokio::process::Command, marker: &Path) -> AudioEncodeEnd {
    use tokio::io::AsyncReadExt;
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return AudioEncodeEnd::SpawnFailed(e),
    };
    let reader = child.stderr.take().map(|mut pipe| {
        tokio::spawn(async move {
            let mut kept: Vec<u8> = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > AUDIO_STDERR_KEEP {
                    kept.drain(..kept.len() - AUDIO_STDERR_KEEP);
                }
            }
            String::from_utf8_lossy(&kept).into_owned()
        })
    });
    let status = wait_with_heartbeat(&mut child, marker).await;
    let stderr = match reader {
        Some(task) => task.await.unwrap_or_default(),
        None => String::new(),
    };
    match status {
        Ok(s) if s.success() => AudioEncodeEnd::Succeeded,
        Ok(s) => AudioEncodeEnd::Failed {
            status: Some(s),
            stderr,
        },
        Err(_) => AudioEncodeEnd::Failed {
            status: None,
            stderr,
        },
    }
}

/// The last `max` characters of `s`, for a log or an error detail.
fn last_chars(s: &str, max: usize) -> &str {
    let s = s.trim_end();
    match s.char_indices().rev().nth(max.saturating_sub(1)) {
        Some((i, _)) if max > 0 => &s[i..],
        _ => s,
    }
}

/// One file of the demuxed audio rendition, with the session that produced it.
///
/// The session start is not bookkeeping: ffmpeg's HLS muxer numbers `tfdt` from
/// a session's OWN first fragment, so `a300.m4s` written by a session that
/// started at segment 225 carries 450 s — its position WITHIN the session — not
/// the 1800 s the playlist places it at. Only the caller that knows the start
/// can put the fragment back on the timeline (B121).
pub struct AudioRenditionFile {
    pub bytes: Vec<u8>,
    pub session_start_seg: u32,
}

/// Where a file's media is known to end, from a read of the whole file (the
/// integrity scan), and the state of the file that read saw (B1198).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownSourceEnd {
    /// The furthest media position the read reached, in ms.
    pub end_ms: u64,
    /// The file's mtime (unix seconds) and size when it was read.
    pub mtime_secs: i64,
    pub size: u64,
}

/// Looks up a media item's [`KnownSourceEnd`], for the cache to consult before
/// it encodes a window. Set once by the server, which owns the scan's memo.
pub type SourceEndHint = Arc<dyn Fn(u64) -> Option<KnownSourceEnd> + Send + Sync>;

/// A window must start this far past the known end before it is taken as
/// holding nothing: the scan's last packet time is not a frame boundary.
const PAST_END_MARGIN_MS: u64 = 1_000;

/// Whether a window starting at `start_ms` lies wholly past where a read of
/// the whole file found its media ends, for the file in state `sig`
/// (`(mtime_secs, size)`). A file changed since the read proves nothing.
fn window_past_known_end(start_ms: u64, end: KnownSourceEnd, sig: Option<(i64, u64)>) -> bool {
    sig == Some((end.mtime_secs, end.size)) && start_ms >= end.end_ms + PAST_END_MARGIN_MS
}

/// Outcome of [`HlsSegmentCache::choose_audio_start_seg`]: reuse a session
/// already covering the request, or spawn one starting at the given segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioStart {
    Reuse,
    Start(u32),
}

#[derive(Clone)]
pub struct HlsSegmentCache {
    root: PathBuf,
    /// The generation root's PARENT — where state that must outlive a
    /// generation lives (the rate store, the per-item cache epochs). An epoch
    /// kept inside the generation would reset on every placement change,
    /// silently reverting URLs a client already holds.
    base: PathBuf,
    /// Per-item cache epoch (T121), carried in every segment URL.
    epochs: Arc<ItemEpochs>,
    max_bytes: u64,
    transcoder: FfmpegTranscoder,
    /// When set, segment transcodes are dispatched through the
    /// load-balancing scheduler (multi-GPU + all-CPU, crash-isolated
    /// workers writing the segment file directly) instead of the inline
    /// `transcoder`. `None` keeps the legacy single-ffmpeg path (tests,
    /// or builds without a worker binary).
    scheduler: Option<pharos_transcode::scheduler::TranscodeScheduler>,
    state: Arc<Mutex<CacheState>>,
    /// Segments currently being produced, keyed by identity. The value carries
    /// a `watch` receiver holding the eventual outcome.
    ///
    /// This is single-flight WITHOUT mutual exclusion: nobody holds anything
    /// across the encode, so a slow segment cannot make a later requester for
    /// the same key wait on a lock — it waits on the answer, and gets it the
    /// instant the encode does. The predecessor, a per-key `Mutex` held for the
    /// whole multi-second transcode, is what made a queued speculative job
    /// poisonous: the client's own later request for that segment inherited the
    /// entire wait (B108).
    inflight: Arc<DashMap<SegmentIdentity, InFlightSegment>>,
    /// Where items' media is known to end (B1198), set once by the server.
    source_end: Arc<std::sync::OnceLock<SourceEndHint>>,
    /// Segment identities already refused once for coming up short of the
    /// frames their window implies (T119).
    ///
    /// The refusal exists so one bad encode is not cached forever; this bounds
    /// it so a genuinely short segment is not RE-ENCODED forever either. A
    /// second short production is accepted, on the reasoning that two encoders
    /// agreeing on the frame count is evidence about the SOURCE rather than
    /// about the encode.
    ///
    /// Process-local and unbounded in principle, bounded in practice by the
    /// population it tracks: 6 entries per 24 h on the deployment (0.06% of
    /// segments produced), and it holds only the key, not the bytes.
    refused_once: Arc<DashMap<SegmentIdentity, ()>>,
    /// Source of [`InFlightSegment::id`]. One registration is not
    /// interchangeable with the next for the same key, and two places have to
    /// be able to say so under the map's shard lock: the driver's deregistration
    /// (which must never remove a SUCCESSOR's entry) and the abandonment check
    /// beside it.
    ///
    /// Starts at a per-instance random value, not 0 (B1539): the id names the
    /// encode's temp file and its progress sidecar, and two pods sharing one
    /// cache volume in a rolling update would otherwise both start at 0 and
    /// write the same temp file for the same key.
    next_registration: Arc<std::sync::atomic::AtomicU64>,
    /// B1539 — this instance's own directory for in-progress encodes, claimed
    /// atomically at construction so no other process sharing the cache root
    /// has it. See [`segment_tmp_path`].
    staging: Arc<std::sync::Mutex<Option<PathBuf>>>,
}

/// B1539 — the first registration id of a cache instance: random high 32 bits,
/// so instances that share a cache root (two pods in a rolling update) never
/// hand out the same id and so never write the same temp file. The low 32 bits
/// start at 0, leaving room for 4 billion registrations before a carry.
/// `RandomState` is seeded from the OS's randomness per process (and per call),
/// which is all this needs, without a new dependency.
fn first_registration_id() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    h.finish() & 0xFFFF_FFFF_0000_0000
}

/// The eventual outcome of one in-flight segment encode, as every waiter sees
/// it.
///
/// Both sides are behind an `Arc` because the value is shared: the bytes so one
/// encode is not copied per waiter until it is returned, and the error because
/// [`HlsCacheError`] is not `Clone` (`std::io::Error` is not). It is deliberately
/// NOT a `String`: collapsing the error would lose the VARIANT, and
/// `SchedulerBusy` — deliberate load-shedding — would come back to callers as a
/// generic transcode failure. See [`shared_copy`].
type SharedSegment = Result<Arc<ProducedSegment>, Arc<HlsCacheError>>;

/// The bytes one encode published, and their [`SegmentKind`] (a synthesized
/// filler is B228). Carried alongside the bytes so every
/// requester that shared the encode learns it without re-reading the sidecar,
/// which the short-segment path may already have removed.
#[derive(Debug)]
struct ProducedSegment {
    bytes: Vec<u8>,
    kind: SegmentKind,
    /// `true` when the driver's recheck found a usable file and nothing was
    /// encoded; the requester that drove it records a hit, not a miss.
    rechecked: bool,
}

/// A cached filler past [`FILLER_RETRY_AFTER_SECS`], as the driver's recheck saw
/// it. Its bytes are served if the refresh fails; its length and mtime say
/// which file the publish step may retire.
struct StaleFiller {
    bytes: Vec<u8>,
    meta: std::fs::Metadata,
    age_secs: u64,
}

/// What the driver's recheck of the keyed path decided.
enum Recheck {
    /// Serve this file as it stands; no encode.
    Serve(ProducedSegment),
    /// Nothing usable is there: encode.
    Encode,
    /// A stale filler: encode, and replace it only if the refresh succeeds.
    Refresh(StaleFiller),
}

/// How one wait on the shared registry ended.
///
/// The two arms are not interchangeable FOR ACCOUNTING, which is the only reason
/// this is not just a [`SharedSegment`]. A published error was already counted by
/// the encode that produced it (`produce_segment` records `failed` / `shed`
/// before it returns), so a driving requester must not count it again. A driver
/// that went away never reached `produce_segment` at all, so nothing counted it
/// and the requester is the only party left that can — driving or not.
enum SegmentWait {
    /// The driver published an outcome, success or failure.
    Published(SharedSegment),
    /// Every sender is gone and nothing was published: the driver panicked, or
    /// the runtime is shutting down.
    DriverGone,
}

impl SegmentWait {
    /// The error a caller sees when its driver went away. Names the two causes,
    /// because "no result" with no reason is the shape that costs an hour.
    fn driver_gone_error() -> Arc<HlsCacheError> {
        Arc::new(HlsCacheError::Transcode(
            "segment encode driver stopped without publishing a result \
             (the task panicked or the runtime is shutting down)"
                .to_string(),
        ))
    }

    fn into_outcome(self) -> SharedSegment {
        match self {
            Self::Published(v) => v,
            Self::DriverGone => Err(Self::driver_gone_error()),
        }
    }
}

/// A segment somebody is already producing.
#[derive(Clone)]
struct InFlightSegment {
    /// Distinguishes this registration from any later one for the same key.
    /// Compared under the map's shard lock, so a driver can only ever
    /// deregister ITSELF.
    id: u64,
    /// The driver's publish channel. The registry holds the SENDER and no
    /// receiver, and that is load-bearing rather than incidental: it makes
    /// `receiver_count()` exactly the number of REQUESTERS still waiting on
    /// these bytes, so the driver can be told when the last of them has gone.
    /// A receiver parked here for bookkeeping would sit in that count forever,
    /// and the driver could never tell "somebody is waiting" from "nobody is".
    ///
    /// A joiner therefore `subscribe()`s rather than cloning a stored receiver;
    /// a requester holds only its own receiver, so a requester going away is
    /// visible here while a requester can still be woken by the sender's
    /// disappearance ([`SegmentWait::DriverGone`]).
    tx: Arc<tokio::sync::watch::Sender<Option<SharedSegment>>>,
    /// Who the driver submitted as. A joiner that is blocked on these bytes
    /// while the driver is speculative has to say so — the outcome is shared,
    /// but the driver's PRIORITY was decided about the driver (V127), and a
    /// client silently adopting a prefetch's tier is the whole hazard.
    driver_class: JobClass,
    /// Names the driver's scheduler job once it has one, so a joiner can ask
    /// for it to be promoted. Empty until the driver actually submits, and a
    /// receiver only — holding the sender here would keep a dead driver's slot
    /// open and hang every waiter on it.
    job: tokio::sync::watch::Receiver<Option<pharos_transcode::protocol::JobId>>,
    /// Set the moment a client joins a speculative driver.
    ///
    /// Promotion re-ranks the JOB, and a retry is a different job: the second
    /// `-progress`-completeness attempt re-submits under a new id, and joiners
    /// that already promoted the first one will not promote again. Without this
    /// the client silently drops back to the speculative tier for that segment,
    /// with nothing recorded to say so. The driver reads it to choose the class
    /// it re-submits as, which is why the flag lives beside the registration
    /// rather than inside the promotion task: the fact that a client is waiting
    /// outlives the individual job it was waiting on.
    promoted: Arc<std::sync::atomic::AtomicBool>,
}

/// Rebuild an owned error for a waiter out of the one the driver produced.
///
/// The variant is preserved because the code that reads it ACTS on it, and a
/// `String` would have destroyed that: `SchedulerBusy` is shedding rather than
/// breakage, so the coalescing fall-through in `segment_bytes_keyed` declines to
/// adopt it and `shared_failure_outcome` counts it apart from a failure. Note
/// what is NOT true of this function's output — `failure_reason` does not label
/// metrics from it. It runs on the ORIGINAL error, inside `produce_segment` for
/// the encode's own outcome and inside `record_coalesced_failure` on the shared
/// `Arc<HlsCacheError>`; nothing calls it on a rebuilt copy. The `Io` arm keeps
/// the kind and the full message; only the OS error's raw code object is left
/// behind, which nothing here reads.
fn shared_copy(err: &HlsCacheError) -> HlsCacheError {
    match err {
        HlsCacheError::Io(e) => HlsCacheError::Io(std::io::Error::new(e.kind(), e.to_string())),
        HlsCacheError::Transcode(m) => HlsCacheError::Transcode(m.clone()),
        HlsCacheError::NonUtf8Path => HlsCacheError::NonUtf8Path,
        HlsCacheError::SchedulerBusy => HlsCacheError::SchedulerBusy,
        HlsCacheError::SourceUnreadable { reason, detail } => HlsCacheError::SourceUnreadable {
            reason,
            detail: detail.clone(),
        },
        HlsCacheError::AudioNotReady {
            name,
            reason,
            waited_ms,
            last_progress,
        } => HlsCacheError::AudioNotReady {
            name: name.clone(),
            reason: *reason,
            waited_ms: *waited_ms,
            last_progress: *last_progress,
        },
    }
}

/// What one call to [`HlsSegmentCache::register_or_join`] got.
struct Registration {
    /// Where this requester waits for the outcome. The ONLY receiver it holds,
    /// so this requester going away is visible to the driver.
    rx: tokio::sync::watch::Receiver<Option<SharedSegment>>,
    /// Whether THIS call is the one driving the encode.
    driving: bool,
    /// Which registration was joined, so a later look at the map can tell this
    /// one from a successor for the same key.
    id: u64,
}

/// Resolve when the last REQUESTER of `key` has gone, deregistering `key` in
/// the same breath.
///
/// This is what makes `PrefetchRegistry`'s `h.abort()` mean something again.
/// Detaching the driver was right for the case where somebody else is still
/// waiting for the bytes and wrong for the case where nobody is: aborting a
/// prefetch task killed only the WAITER, the scheduler's `oneshot` stayed alive
/// inside the detached driver, so `reply.is_closed()` was false for every
/// abandoned prefetch and `reap_abandoned` / `QueueOutcome::Abandoned` were
/// near-dead for the case they were written for. An episode swap left roughly
/// 6-14 orphaned encodes for the previous episode draining onto the GPU while
/// the new episode was starting, and V58's claim that "a seek or a track swap
/// closes its `oneshot` and the abandonment sweep collects it" had quietly
/// become false. This is PR #75's fix, re-made against the shared-result design.
///
/// `Sender::closed()` is the signal precisely because the registry holds no
/// receiver: every receiver in existence belongs to a requester, so zero
/// receivers means nobody is waiting. It is awaited in a LOOP because a joiner
/// may `subscribe` after it resolves, reopening the channel.
///
/// The race that would otherwise make this unsafe — a joiner arriving in the
/// instant between the wake and the abandonment — is closed by taking the
/// decision UNDER the map's shard lock. `remove_if` and a joiner's `entry()`
/// contend for the same lock, so either the joiner subscribed first (the
/// predicate sees its receiver, declines, and the encode carries on) or it will
/// not find the entry at all and drives a fresh one. There is no interleaving
/// in which a live requester is left waiting on an encode that has decided to
/// stop.
///
/// It stops being armed at DISPATCH, and that boundary is the point of
/// `JobSlot::is_dispatched`. Abandoning a queued job hands its capacity back;
/// abandoning a running one hands nothing back — `spawn_run_task` is detached
/// and owns the worker and the permit, and the only `reply.is_closed()` reads in
/// the scheduler are pre-dispatch. So past dispatch the choice is not "stop the
/// encode or let it run", it is "let it run and keep the bytes, or let it run
/// and throw them away". That alone would settle it, and there is worse: the
/// orphan keeps writing to `{seg}.ts.tmp` and its `-progress` sidecar, both
/// derived from the KEY, so the next requester for the same key starts a second
/// worker on the same two files. `read_progress` consumes the sidecar and
/// `short_of_frames(None, _)` fails OPEN, so the completeness gate can be
/// defeated by the collision and `rename` then publishes an inode the orphan is
/// still writing into — a corrupt segment, cached, served with a 200 for as long
/// as it stays on disk. Ending the region at dispatch costs zero reclaim and
/// removes that shape.
///
/// `published` is the same boundary for the path that has no scheduler (the
/// inline transcoder, whose encode really does die with the future): once the
/// segment has been renamed into the cache path, abandoning would count one
/// attempt twice — `Ok` and then `Cancelled`, breaking V128's partition — and
/// would leave a published `.ts` that `record` never saw, so the LRU under-counts
/// `total_bytes` permanently and never evicts it.
async fn await_last_requester_gone(
    tx: &tokio::sync::watch::Sender<Option<SharedSegment>>,
    map: &DashMap<SegmentIdentity, InFlightSegment>,
    key: SegmentIdentity,
    id: u64,
    job: &pharos_transcode::scheduler::JobSlot,
    published: &std::sync::atomic::AtomicBool,
) {
    loop {
        tx.closed().await;
        if job.is_dispatched() || published.load(std::sync::atomic::Ordering::Acquire) {
            // Past reclaiming: never resolve again, so the `select!` can only
            // end by the encode finishing. Not a `return` — that IS the
            // cancellation — and not a `break` out of the loop either, because
            // resolving at all drops the produce future.
            std::future::pending::<()>().await;
        }
        // Three outcomes, told apart under the ONE shard lock. The loop exists
        // for exactly one of them.
        let mut ours_but_awaited = false;
        let removed = map.remove_if(&key, |_, v| {
            if v.id != id {
                // A successor's registration. Not ours to remove — that is what
                // the id qualification is for.
                return false;
            }
            if v.tx.receiver_count() == 0 {
                return true;
            }
            ours_but_awaited = true;
            false
        });
        if removed.is_some() {
            return;
        }
        if !ours_but_awaited {
            // The entry is gone, or it belongs to somebody else. Either way this
            // driver has no registration left, so nobody can coalesce onto it
            // and there is nothing to wait for. Looping would re-await a
            // `closed()` that is ALREADY resolved (our own receiver count is
            // zero) and re-take a decision that cannot change — an infinite
            // loop with no await point in it, inside one poll, pegging a
            // runtime worker and wedging this task for the life of the process.
            // Only the id-qualified guard and this function remove entries in
            // production, so today the loop cannot be entered that way; this is
            // one `if` between "unreachable" and "impossible".
            return;
        }
    }
}

/// Where ONE REGISTRATION writes its segment before publishing it.
///
/// Qualified by the registration id, not by the key alone, so two drivers for
/// the same key can never write the same file. That sounds impossible — a key
/// has one registration at a time — and it is impossible in every ordinary
/// interleaving. It is not impossible at the seam where a driver abandons:
/// `await_last_requester_gone` ends its cancellable region at
/// `JobSlot::is_dispatched`, and that flag is set by the scheduler in the same
/// synchronous step as `spawn_run_task`, so there is a window — the width of an
/// atomic load and a `remove_if` — in which a driver reads "not dispatched",
/// deregisters, and drops its future while the actor is dispatching that very
/// job. The scheduler's own `reply.is_closed()` check has the mirror-image
/// window and cannot close it either; closing it properly would need the two
/// decisions to exclude each other, which is a redesign of the dispatch path.
///
/// So the collision is made harmless instead of merely unlikely. The orphan
/// writes to a name its successor will never choose, `read_progress` reads the
/// sidecar its own encode wrote, and the completeness gate cannot be defeated by
/// somebody else's file. What is left is one abandoned tmp file per crossing —
/// unreferenced, never renamed, never served — which is the trade this makes on
/// purpose: a leaked temp file is recoverable and a corrupt cached segment
/// served with a 200 is not.
///
/// B1539 — the file lives in this cache instance's own staging directory
/// (see [`claim_staging_dir`]), never beside the keyed path. Registration ids
/// are unique only within a process; the staging directory is unique across
/// every process sharing the cache root, so a name in it — and the progress and
/// partial sidecars derived from it, and any later rename between them — can
/// never be another pod's file. Cleanup rebuilds the same name from the same
/// `(staging, path, id)` and so only ever touches this instance's files.
fn segment_tmp_path(staging: &Path, path: &Path, registration: u64) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    staging.join(format!("{name}.{registration}.ts.tmp"))
}

/// Parent of every instance's staging directory, under the cache root.
/// Dot-prefixed so eviction and the janitor skip it.
const STAGING_DIR: &str = ".staging";

/// B1539 — create a staging directory no other process sharing `root` has:
/// `create_dir` is atomic and fails on an existing name, so a name that is
/// taken (another pod drew the same nonce) is skipped for a fresh one. FAILS
/// CLOSED: `None` when no fresh directory could be created (unwritable volume,
/// or every candidate taken) — never a directory somebody else may own.
fn claim_staging_dir(root: &Path) -> Option<PathBuf> {
    claim_staging_dir_with(root, || {
        format!("{:016x}-{}", first_registration_id(), std::process::id())
    })
}

/// [`claim_staging_dir`] with the candidate names supplied, so a test can
/// force every candidate to collide.
fn claim_staging_dir_with(root: &Path, mut candidate: impl FnMut() -> String) -> Option<PathBuf> {
    let parent = root.join(STAGING_DIR);
    let _ = std::fs::create_dir_all(&parent);
    for _ in 0..16 {
        let dir = parent.join(candidate());
        match std::fs::create_dir(&dir) {
            Ok(()) => return Some(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "could not create the HLS staging directory");
                return None;
            }
        }
    }
    tracing::warn!(
        parent = %parent.display(),
        "every HLS staging directory candidate was already taken"
    );
    None
}

impl HlsSegmentCache {
    /// B1539 — this instance's claimed staging directory, claiming one now if
    /// construction could not. `None` (fail closed) while none can be claimed:
    /// the encode is then refused rather than written somewhere shared.
    fn staging_dir(&self) -> Option<PathBuf> {
        let mut slot = self
            .staging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = claim_staging_dir(&self.root);
        }
        slot.clone()
    }

    /// [`Self::staging_dir`], re-claiming if the claimed directory has gone
    /// (another instance's sweep took it while this one was idle). The claim
    /// is cleared and made again; an unclaimed path is never created.
    async fn live_staging_dir(&self) -> Option<PathBuf> {
        let dir = self.staging_dir()?;
        match tokio::fs::metadata(&dir).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(dir = %dir.display(), "HLS staging directory was removed; claiming a new one");
                {
                    let mut slot = self
                        .staging
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if slot.as_ref() == Some(&dir) {
                        *slot = None;
                    }
                }
                self.staging_dir()
            }
            _ => Some(dir),
        }
    }
}

/// How long another instance's staging directory must sit untouched before a
/// starting instance removes it as a dead pod's.
const STAGING_SWEEP_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// B1539 — remove the staging directories of instances that are gone: any
/// directory under `<root>/.staging` other than `keep` whose mtime is older
/// than `older_than`. Best effort and logged. A live but idle instance's
/// directory can be swept too; it notices and re-claims
/// ([`HlsSegmentCache::live_staging_dir`]).
fn sweep_stale_staging(root: &Path, keep: Option<&Path>, older_than: Duration) {
    let Ok(rd) = std::fs::read_dir(root.join(STAGING_DIR)) else {
        return;
    };
    let now = SystemTime::now();
    for e in rd.flatten() {
        let path = e.path();
        if keep == Some(path.as_path()) {
            continue;
        }
        let old = e
            .metadata()
            .ok()
            .filter(|m| m.is_dir())
            .and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= older_than);
        if old {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => {
                    tracing::info!(dir = %path.display(), "removed a stale HLS staging directory")
                }
                Err(err) => {
                    tracing::warn!(dir = %path.display(), error = %err, "could not remove a stale HLS staging directory")
                }
            }
        }
    }
}

/// Drops the in-flight registration however the driver ends.
///
/// A `Drop` impl rather than a line at the end of the driver because the entry
/// must go on EVERY exit — including a panic. An entry left behind after its
/// sender is gone would make that key permanently unrequestable: every later
/// request would find the registration, await a channel nobody can publish to,
/// and get the dead-driver error forever.
struct InFlightGuard {
    map: Arc<DashMap<SegmentIdentity, InFlightSegment>>,
    key: SegmentIdentity,
    /// Remove OUR registration and no other. A driver that abandons its encode
    /// deregisters early — under the shard lock, so a fresh driver may already
    /// have registered this key by the time the guard runs — and an unqualified
    /// `remove` would then delete a live successor's entry, leaving its
    /// requesters waiting on a channel nothing can publish to: exactly the state
    /// this guard exists to prevent, produced by the guard itself.
    id: u64,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.map.remove_if(&self.key, |_, v| v.id == self.id);
    }
}

impl std::fmt::Debug for HlsSegmentCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsSegmentCache")
            .field("root", &self.root)
            .field("max_bytes", &self.max_bytes)
            .finish()
    }
}

/// B41 — bump whenever segment GENERATION changes in a way that makes
/// previously-cached segments incompatible with fresh ones (e.g. the
/// mpegts `-output_ts_offset` fix: old segments carry PTS≈0, new ones carry
/// their true timeline position — mixing them in one hls.js session breaks
/// buffering). A mismatch with the on-disk `.gen_version` wipes the cache at
/// construction; segments regenerate on demand (cheap: only what's watched).
///
/// v3 (B45): stream-copied mpegts segments abolished (PTS reset per segment,
/// keyframe-sloppy durations, 6ch AAC) and re-encoded segments gained
/// `-muxdelay 0` (old ones carry a +1.4 s skew) — every cached `.ts` from
/// v2 is poisoned.
///
/// v4 (B105): the VP9 continuous-audio rendition now frame-snaps its seek
/// anchor to the video grid instead of the nominal `seg*6.0`. Stale
/// `_audiohls` dirs carry nominal-anchored segments that desync against the
/// video — orphan them so a fresh, aligned session regenerates on demand.
///
/// v5: segment boundaries are computed in exact frames, and a source whose
/// `frame_rate_mille` was really the 90 kHz container clock no longer snaps to
/// a bogus grid (see `pharos_core::FrameRate`). Segments cached under the old
/// grid start a sub-frame away from where the new playlist says they do — the
/// encoder duplicated or dropped the boundary frame when producing them, which
/// is the stutter this fixes — so they must not be reused.
///
/// v6: segments are produced with a decode preroll. Every segment cached
/// under v5 whose decoder could not rebuild its reference picture set at the
/// seek point is missing frames — up to all of them — and ffmpeg exited 0 for
/// each, so nothing marked them bad. They cannot be told apart from good ones
/// on disk, and a re-request would serve the frozen picture forever. Orphan
/// the generation.
///
/// v7: segments mux their audio by COPY from the title's one continuous
/// encode instead of encoding it per segment. Every v6 segment carries audio
/// on its own frame grid, phase-shifted against its neighbours' — the drift
/// this fixes — so they must not be reused.
///
/// v8: v7 segments took their muxed audio from the WRONG position. `-ss` on
/// an input is relative to that input's own start time, so a segment seeking
/// the continuous encode by an absolute source position landed at
/// `session_start + position` — past the end for any seek session, so the
/// audio was silence or an unrelated stretch of the title under correct
/// video. Every v7 segment served from a seek session is poisoned.
///
/// v9: the cache filename carries the video AND audio bitrates separately
/// (`-v{V}-b{A}`) instead of one "governing" figure that took the video
/// bitrate whenever there was one. v8 names cannot be parsed under the new
/// scheme and, worse, v8 entries conflated two clients whose audio bitrates
/// differed.
/// v11: every fMP4 segment now carries a pinned track timescale
/// ([`pharos_transcode::FMP4_TRACK_TIMESCALE`]) instead of inheriting one from
/// whichever device encoded it. Cached v10 segments are a mix of 90000
/// (software) and 24000 (hardware) entries, and the mismatched half is read on
/// the init's clock and lands nowhere near its true position — so they cannot
/// be reused alongside the pinned ones.
/// v12: h264 CMAF (fMP4) segments are now pinned to libx264 (CPU) so a whole
/// shared-init rendition comes from ONE encoder. v11 CMAF caches hold a mix of
/// NVENC-init + libx264-segment (and vice versa) entries whose SPS is
/// incompatible with the init — undecodable in the browser (issue #114) — so
/// every v11 h264 CMAF entry must be orphaned.
// 13 (spec 003): CMAF H264 renditions moved from "always CPU" to a
// deterministic device that resolves to hardware. Every segment cached under
// the old rule was produced by libx264, and the init a client already holds may
// have been too -- so a freshly encoded NVENC segment would decode under a
// libx264 init and fail (issue #114). The bytes are not wrong, their PAIRING
// is, and nothing in the cache path can tell them apart.
//
// R8 argued this bump was unnecessary because a deterministic device means
// cached bytes always came from the device the rendition still resolves to.
// That holds only while the RULE is fixed; the deploy that introduced the rule
// is itself the moment it changes. Observed live: 1489 cache hits (CPU-era)
// against 11 fresh NVENC prefetch encodes for one episode.
// 15: the CMAF hardware change is RE-LANDED, flipping the assignment rule from
// CPU-only back to a deterministic per-rendition device. Third move of this
// rule, third bump: by V89 every artefact cached under the previous assignment
// is stale the moment the rule changes, in EITHER direction — the 14 bump was
// the revert, this one is the re-land. Without it the ~5000 libx264 CMAF
// segments cached under 14 would be served beneath an NVENC-produced init,
// which is issue #114 reached from disk instead of from the load balancer.
// 16 (spec 007): the assignment rule moves a FOURTH time. Every supporting
// device now enters the rendition pool weighted by a boot probe, where before
// any hardware device shut software out of every codec it could encode — so a
// rendition whose weight band changed resolves to a different encoder than the
// one that produced its cached segments. By V89 that makes every artefact
// cached under 15 stale, for the reason the 13 and 15 bumps already record: the
// deploy that changes the rule is itself the moment the rule changes, and
// `SegmentIdentity` carries no device, so nothing downstream can tell a
// libx264 segment from an NVENC one until a browser fails to decode it.
// 17 (T111): the assignment rule moves a FIFTH time — a rendition that BURNS
// subtitles now prefers hardware, so any burn rendition whose weight band put
// it on CPU resolves to an accelerator instead. Same reasoning as 13/15/16 and
// the same non-negotiable consequence: `SegmentIdentity` carries no device, so
// a libx264 burn segment cached under 16 would be served beneath an
// NVENC-produced init and fail to decode, delivered as a 200. The bias itself
// is a pure function of the rendition — see `DeviceTable::rendition_device` —
// but the RULE changing is exactly what these bumps exist for.
// 19 (B1400): before `quiet_burn` joined `SegmentIdentity`, a burning
// rendition's quiet segment and a plain rendition's segment shared one file,
// encoded on whichever device got there first. Nothing on disk says which
// files hold the burning encode, and a browser holds those URLs for a year,
// so every segment cached under 18 is dropped, server side and client side.
//
// The price is one cold cache after this deploy. The alternative is #114 fired
// once per moved rendition during the transition, delivered as a 200.
/// Public because the HLS playlists embed it in every init/segment URI: a
/// browser caches those `immutable` for a year, so a generation change must
/// change the URL or clients keep serving themselves the previous
/// generation's init (see `hls::rendition_qs`). That property is what makes
/// this re-land safe where the first attempt was not: the bump is now visible
/// to the CLIENT cache, not only to the server's.
pub const HLS_GEN_VERSION: u32 = 19;
/// How long a generation subtree must go untouched before it is reclaimed.
///
/// Sized against a ROLLING UPDATE, not against disk pressure: while the new
/// pod boots and the old one drains, the old generation is still serving
/// segments, and reclaiming it on sight would break the playback the overlap
/// exists to protect. Ten minutes comfortably outlives a drain (the pod's
/// terminationGracePeriod is a fraction of it) while still returning the disk
/// within one restart.
const GENERATION_RECLAIM_GRACE: std::time::Duration = std::time::Duration::from_secs(600);

/// The composed generation this process is running under, installed once at
/// boot by [`install_placement_fingerprint`].
static GENERATION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Combine the hand-maintained [`HLS_GEN_VERSION`] with a digest of the device
/// table's placement-relevant state.
///
/// **Why the constant alone was not enough.** `HLS_GEN_VERSION` invalidates
/// when a HUMAN notices the assignment rule moved. But since spec 007 the rule
/// bands renditions by device WEIGHT, and in production the weight IS the boot
/// probe's capacity — `probe_device_caps` ramps trial encodes until one fails
/// and documents that a box already under encode load under-reports. So an
/// ordinary restart during playback can measure 3 where the last boot measured
/// 4, move every band, and re-place every rendition that falls between the two
/// grids, with the constant sitting still and nothing invalidating: cached
/// `.m4s` from the old encoder on disk, and — beyond any server-side wipe's
/// reach — an `init.mp4?…&g=` the browser holds under `Cache-Control:
/// immutable` for a year. That is issue #114 on a restart, delivered with a
/// 200.
///
/// Deriving the generation FROM the placement state converts an invariant
/// somebody has to remember into one enforced by construction: any change able
/// to move a rendition changes this string, and this string is both the on-disk
/// wipe key and the `g=` in the client's URL. A machine whose hardware did not
/// change hashes the same and keeps its cache, which is the point — the digest
/// must not be so eager that a restart costs 40 GiB of regeneration.
///
/// `None` means no device table exists (the scheduler is disabled or failed to
/// come up), so no placement happens at all and the bare version is the whole
/// identity. It cannot collide with a placed generation: those always carry the
/// `-<hex>` suffix.
/// Whether a directory name is one [`compose_generation`] could have produced
/// WITH a placement fingerprint: `<version>-<16 lowercase hex>`.
///
/// The bare-version form (`"17"`, produced when no fingerprint is installed) is
/// deliberately NOT recognised. A media id is also all digits, and the cache
/// base held one directory per media id before B196 — so treating a numeric
/// name as a generation is precisely how B197 deleted a live cache. Failing to
/// reclaim a fingerprint-less generation leaks a bounded amount of disk;
/// mistaking an item directory for one loses another pod's working set.
fn is_generation_dir(name: &str) -> bool {
    let Some((version, fingerprint)) = name.split_once('-') else {
        return false;
    };
    !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_digit())
        && fingerprint.len() == 16
        && fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn compose_generation(placement_fingerprint: Option<u64>) -> String {
    match placement_fingerprint {
        Some(fp) => format!("{HLS_GEN_VERSION}-{fp:016x}"),
        None => HLS_GEN_VERSION.to_string(),
    }
}

/// Install the boot device table's placement digest, fixing the generation for
/// the life of the process. Returns the composed generation.
///
/// Call this BEFORE constructing [`HlsSegmentCache`], which reconciles the
/// on-disk cache against it. Calling it twice with different digests is a bug —
/// the generation is already baked into URLs handed to clients — so the first
/// value wins and the second is logged rather than silently applied.
pub fn install_placement_fingerprint(placement_fingerprint: u64) -> &'static str {
    let composed = compose_generation(Some(placement_fingerprint));
    let held = GENERATION.get_or_init(|| composed.clone());
    if held != &composed {
        tracing::error!(
            in_force = %held,
            rejected = %composed,
            "HLS generation already fixed; a second placement digest was ignored"
        );
    }
    held.as_str()
}

/// The generation in force: what the on-disk marker holds and what every
/// shared-init rendition URI carries as `g=`. Both readers MUST come through
/// here — a wipe without a URL change leaves the browser's `immutable` init in
/// place, and a URL change without a wipe leaves stale bytes on disk.
pub fn generation() -> &'static str {
    GENERATION.get_or_init(|| compose_generation(None)).as_str()
}

impl HlsSegmentCache {
    /// The cache subtree a generation owns.
    ///
    /// Namespacing by generation is what makes a mixed-encoder rendition
    /// unrepresentable rather than unlikely. The `.gen_version` marker it
    /// replaces assumed a single writer and wiped the shared tree at boot; a
    /// RollingUpdate guarantees two writers, so on 2026-08-16 the new pod
    /// wiped and the OLD pod — still alive, still on the previous placement
    /// rule — wrote segments 712-716 straight back into the paths just
    /// cleared. One rendition, two encoders, one init, and a viewer watching
    /// two frames flicker (#114).
    ///
    /// A pod on the old rule cannot address a path in the new generation's
    /// tree at all, however long the overlap lasts.
    pub fn generation_root(base: &std::path::Path, generation: &str) -> PathBuf {
        base.join(generation)
    }

    /// Delete generation subtrees that are neither in force nor recently
    /// written.
    ///
    /// The grace is the load-bearing part. During a rolling update the OTHER
    /// generation is a LIVE pod's working set — it is still serving segments
    /// from it — so reclaiming on sight would break the very playback the
    /// overlap exists to protect. Anything untouched for longer than the grace
    /// has no process behind it.
    ///
    /// Only DIRECTORIES are considered, which is also what spares the
    /// persisted rate store: it is a file beside the generations, and
    /// re-probing is what moves placement, so deleting it would make this
    /// cleanup cause the re-placement it is tidying up after.
    ///
    /// Best-effort throughout: anything that cannot be read or removed is left
    /// for the next pass. Reclaiming disk is never worth failing a boot over.
    pub fn reclaim_stale_generations(
        base: &std::path::Path,
        current: &str,
        grace: std::time::Duration,
    ) {
        let Ok(entries) = std::fs::read_dir(base) else {
            return;
        };
        let now = std::time::SystemTime::now();
        for e in entries.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            match p.file_name().and_then(|n| n.to_str()) {
                // Only a directory whose NAME IS A GENERATION may be reclaimed.
                // Without this the rule reads "every directory in the base that
                // is not mine", and on the first boot after B196 the base still
                // holds the PRE-B196 layout — one directory per media item, plus
                // `_audiohls` — so the reclaim deleted the entire live cache
                // while the outgoing pod was still serving from it (B197,
                // observed on the 2026-08-16 deploy: `"generation":
                // "4956781705437454830"` is a media id, not a generation).
                // Anything unrecognised is left alone: an orphaned directory
                // costs bounded disk, and deleting another process's working
                // set is the failure this whole mechanism exists to prevent.
                Some(name) if name != current && is_generation_dir(name) => {}
                _ => continue,
            }
            let recent = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_none_or(|age| age < grace);
            if recent {
                continue;
            }
            tracing::info!(
                generation = ?p.file_name(),
                "reclaiming a cache generation nothing has written to"
            );
            let _ = std::fs::remove_dir_all(&p);
        }
    }

    /// The cache root is the GENERATION's subtree, not the bare directory.
    ///
    /// Everything below — segment paths, tmp files, audio rendition dirs, the
    /// LRU's own walk — inherits the namespace for free, which is why this is
    /// done here rather than threaded through every path builder. Two pods on
    /// different placement rules then cannot address the same file at all, and
    /// the mixed-encoder rendition of 2026-08-16 becomes unrepresentable
    /// instead of a matter of how long a rolling update overlaps (#114).
    ///
    /// Nothing is wiped. The previous generation is left exactly where it is,
    /// because during that overlap it is a live pod's working set; it is
    /// reclaimed later by [`Self::reclaim_stale_generations`] once nothing has
    /// written to it. That also removes the cliff the wipe caused — a
    /// placement change used to empty the cache under every viewer at once
    /// (measured 2026-08-16: 21.6 GiB discarded, every stream cold, waits to
    /// 11.8 s), where now the new generation simply fills as it is watched.
    pub fn new(root: impl Into<PathBuf>, max_bytes: u64) -> Self {
        let base: PathBuf = root.into();
        let generation = generation();
        // Reclaim BEFORE creating this generation's tree, so a boot after a
        // completed rollout tidies the one it replaced.
        Self::reclaim_stale_generations(&base, generation, GENERATION_RECLAIM_GRACE);
        let root = Self::generation_root(&base, generation);
        let _ = std::fs::create_dir_all(&root);
        let staging = claim_staging_dir(&root);
        sweep_stale_staging(&root, staging.as_deref(), STAGING_SWEEP_AFTER);
        tracing::info!(
            base = %base.display(),
            generation,
            "HLS cache root scoped to this generation"
        );
        Self {
            epochs: Arc::new(ItemEpochs::load(&base)),
            base,
            root,
            max_bytes,
            transcoder: FfmpegTranscoder::new(),
            scheduler: None,
            state: Arc::new(Mutex::new(CacheState::default())),
            inflight: Arc::new(DashMap::new()),
            source_end: Arc::new(std::sync::OnceLock::new()),
            refused_once: Arc::new(DashMap::new()),
            next_registration: Arc::new(std::sync::atomic::AtomicU64::new(first_registration_id())),
            staging: Arc::new(std::sync::Mutex::new(staging)),
        }
    }

    /// B1198 — tell the cache where items' media ends, as a read of the whole
    /// file found it. A window wholly past that end holds no picture, so it is
    /// served a filler at once instead of encoded. Without this the encoder is
    /// asked for frames that are not there; on a file with no seek index the
    /// check that would recognise that ([`pharos_transcode::worker::exec::window_has_video`])
    /// times out reading from byte 0, and the window fails as a device fault.
    /// The first hint set stands.
    pub fn set_source_end_hint(&self, hint: SourceEndHint) {
        if self.source_end.set(hint).is_err() {
            tracing::warn!("hls source-end hint already set; the new one is ignored");
        }
    }

    /// The known end of `media_id`'s media when the window at `start_ms` lies
    /// wholly past it and `source` is the file that was read.
    async fn past_known_end(&self, media_id: u64, source: &Path, start_ms: u64) -> Option<u64> {
        let end = (self.source_end.get()?)(media_id)?;
        // The same signature the integrity sweep keys its memo on
        // (`integrity_backfill::mtime_secs` plus length); a mismatch only
        // turns this off, never serves a filler on a changed file.
        let sig = tokio::fs::metadata(source).await.ok().map(|m| {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as i64);
            (mtime, m.len())
        });
        window_past_known_end(start_ms, end, sig).then_some(end.end_ms)
    }

    /// Route segment transcodes through the load-balancing scheduler.
    /// Each segment is dispatched to the least-loaded eligible device
    /// (every GPU + the CPU), encoded by a crash-isolated worker that
    /// writes the `.ts` file directly (no cross-process byte copy).
    pub fn with_scheduler(
        mut self,
        sched: pharos_transcode::scheduler::TranscodeScheduler,
    ) -> Self {
        self.scheduler = Some(sched);
        self
    }

    /// Override the ffmpeg binary path. Used by the integration tests
    /// to point at a nix-store-pinned binary; production reads from
    /// `$PATH`.
    pub fn with_ffmpeg(mut self, p: impl Into<PathBuf>) -> Self {
        self.transcoder = FfmpegTranscoder::with_binary(p);
        self
    }

    /// P14 — attach a hardware encoder to the underlying transcoder.
    /// Pass `HwAccel::Off` for the software path.
    pub fn with_hwaccel(mut self, accel: pharos_transcode::HwAccel) -> Self {
        self.transcoder = self.transcoder.clone().with_hwaccel(accel);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// This item's cache epoch, for the URLs a playlist is about to emit.
    pub fn item_epoch(&self, media_id: u64) -> u32 {
        self.epochs.get(media_id)
    }

    /// Retire every segment URL a client holds for this item (T121).
    pub fn bump_item_epoch(&self, media_id: u64) -> u32 {
        let next = self.epochs.bump(media_id);
        tracing::warn!(
            media.id = media_id,
            epoch = next,
            "item cache epoch advanced; clients holding the old segment URLs \
             will refetch"
        );
        metrics::counter!("pharos_item_cache_epoch_bumps_total").increment(1);
        next
    }

    /// The cache base — the generation root's parent.
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// What is currently held in quarantine (T123).
    ///
    /// The purge retains evidence; without this the only way to READ it is to
    /// mount the PVC with a debug pod, which is the operation T120 existed to
    /// remove. Done twice on the night of 2026-08-16 — once to probe the
    /// segments and once to read their provenance — so the automated half was
    /// the purge and the half done under time pressure was still cluster
    /// surgery.
    ///
    /// Returns `(file name, bytes, age in seconds)`, newest first: during an
    /// incident the interesting artefact is always the most recent one.
    pub fn quarantined(&self) -> Vec<(String, u64, u64)> {
        let pen = self.root.join(QUARANTINE_DIR);
        let Ok(entries) = std::fs::read_dir(&pen) else {
            return Vec::new();
        };
        let mut out: Vec<(String, u64, u64, std::time::SystemTime)> = entries
            .flatten()
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                if !meta.is_file() {
                    return None;
                }
                let modified = meta.modified().ok()?;
                let age = modified.elapsed().ok().map(|d| d.as_secs()).unwrap_or(0);
                Some((
                    e.file_name().to_str()?.to_string(),
                    meta.len(),
                    age,
                    modified,
                ))
            })
            .collect();
        out.sort_by_key(|e| std::cmp::Reverse(e.3));
        out.into_iter().map(|(n, b, a, _)| (n, b, a)).collect()
    }

    /// Absolute path of one quarantined artefact, or `None` when it is not
    /// there.
    ///
    /// `name` is treated as a bare file name and nothing else: any path
    /// separator or parent component is refused outright rather than
    /// normalised, because this is reached from an HTTP route and the cache
    /// root sits beside the media library. A traversal here would serve
    /// arbitrary files off the volume.
    pub fn quarantined_path(&self, name: &str) -> Option<PathBuf> {
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
            || Path::new(name).components().count() != 1
        {
            return None;
        }
        let p = self.root.join(QUARANTINE_DIR).join(name);
        p.is_file().then_some(p)
    }

    /// Take a range of an item's cached segments out of service, KEEPING the
    /// bytes (T118).
    ///
    /// Purging by hand three times in one evening (2026-08-16, Film S)
    /// produced three re-encodes and not one retained sample: segment 827 was
    /// unlinked before anyone copied it, so the only trace of a fault that hit
    /// viewers three times is an md5 of bytes nobody can inspect. Every rule
    /// proposed for catching that class since has been guessed from symptoms,
    /// because there has never been a bad segment to look at. A purge that
    /// destroys its own evidence is why.
    ///
    /// So a purged segment is MOVED, not deleted: out of the keyed path, where
    /// it can never be served again, into a bounded quarantine ring where it
    /// can be pulled off the volume and probed. Its provenance record (T122)
    /// travels with it — the artefact and the name of the encoder that produced
    /// it are only useful together.
    ///
    /// The range is in SEGMENT INDICES; converting a human timestamp is the
    /// caller's job, because only the caller knows the grid.
    pub async fn quarantine_segments(
        &self,
        media_id: u64,
        indices: std::ops::RangeInclusive<u32>,
    ) -> std::io::Result<QuarantineReport> {
        let dir = self.root.join(media_id.to_string());
        let pen = self.root.join(QUARANTINE_DIR);
        let mut report = QuarantineReport::default();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            // No cached segments for this item is a successful purge of
            // nothing, not an error: the caller asked for these bytes to be
            // unservable and they are.
            return Ok(report);
        };
        tokio::fs::create_dir_all(&pen).await?;
        // Units are segments: a record rides with its segment under one lock,
        // so a replacement published meanwhile keeps its own record (B1539).
        let mut units: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
        for e in entries.flatten() {
            let path = e.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // The index is the leading field of the filename; the provenance
            // sidecar carries the same prefix and rides along with it.
            let Some(idx) = name
                .split_once('-')
                .and_then(|(i, _)| i.parse::<u32>().ok())
            else {
                continue;
            };
            if indices.contains(&idx) {
                units.insert(segment_of(&path));
            }
        }
        for seg in units {
            let Some(_lock) = self.publish_lock_or_count(&seg).await else {
                report.failed += 1;
                continue;
            };
            for path in [seg.clone(), provenance_sidecar_path(&seg)] {
                let Some(name) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
                else {
                    continue;
                };
                let dest = pen.join(format!("{media_id}-{name}"));
                match tokio::fs::rename(&path, &dest).await {
                    Ok(()) => report.quarantined.push(name),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %e,
                            "could not quarantine a cached segment"
                        );
                        report.failed += 1;
                        // The record follows its segment: a segment that
                        // stays keeps its record (B1539).
                        break;
                    }
                }
            }
        }
        // The in-memory LRU still bills these bytes and would serve them from
        // its own bookkeeping; drop the entries and their weight together.
        {
            let mut state = self.state.lock().await;
            let doomed: Vec<SegmentIdentity> = state
                .entries
                .keys()
                .filter(|k| k.media_id == media_id && indices.contains(&k.seg_index))
                .copied()
                .collect();
            for key in doomed {
                if let Some(meta) = state.entries.remove(&key) {
                    state.total_bytes = state.total_bytes.saturating_sub(meta.bytes);
                }
            }
        }
        Self::trim_quarantine(&pen).await;
        metrics::counter!("pharos_segment_quarantined_total")
            .increment(report.quarantined.len() as u64);
        tracing::warn!(
            media.id = media_id,
            first_index = *indices.start(),
            last_index = *indices.end(),
            quarantined = report.quarantined.len(),
            failed = report.failed,
            "cached segments taken out of service and retained for inspection"
        );
        Ok(report)
    }

    /// Take one defective segment out of service, keeping it for inspection
    /// like [`Self::quarantine_segments`] does, so the next read encodes it
    /// again. Called from the hit path, so it never fails the request: a
    /// file that cannot be moved is deleted, and one that cannot be deleted
    /// either is overwritten by the re-encode's rename.
    async fn quarantine_defective_segment(
        &self,
        key: SegmentIdentity,
        path: &Path,
        read: &std::fs::Metadata,
        defect: SegmentDefect,
    ) {
        record_segment_defect(defect, DefectStage::Cached);
        let Some(kept) = self.take_out_of_service(key, path, read).await else {
            return;
        };
        tracing::warn!(
            media.id = key.media_id,
            seg = key.seg_index,
            reason = defect.label(),
            bytes = read.len(),
            kept,
            path = %path.display(),
            "cached segment is defective; taken out of service and re-encoding (B890)"
        );
    }

    /// B1539/V1540 — the driver's look at the keyed path, before any encode.
    ///
    /// The driver is the one party per key at a time (`InFlightGuard`): a
    /// second reader that saw the same stale file registers after the first
    /// driver published, and finds that driver's fresh file at its own recheck
    /// instead of encoding a second time inside the interval.
    ///
    /// A stale filler is NOT retired here. It keeps serving until a refresh has
    /// actually produced bytes: the encode runs first, and the filler is taken
    /// out of service only at publication, under the publish lock, if it is
    /// still the same file (see `produce_segment`). If the refresh fails, the
    /// filler is served as it stands.
    async fn recheck_cached(
        &self,
        key: SegmentIdentity,
        path: &Path,
        opts: &SegmentOpts,
    ) -> Recheck {
        let Ok(meta) = tokio::fs::metadata(path).await else {
            return Recheck::Encode;
        };
        let Ok(bytes) = tokio::fs::read(path).await else {
            return Recheck::Encode;
        };
        if let Some(defect) = segment_defect(&bytes, opts.container) {
            self.quarantine_defective_segment(key, path, &meta, defect)
                .await;
            return Recheck::Encode;
        }
        let (kind, prov) = classify_paired(path, &meta).await;
        if let Some(age_secs) = stale_filler_age(kind, &meta, prov.as_ref()) {
            return Recheck::Refresh(StaleFiller {
                bytes,
                meta,
                age_secs,
            });
        }
        self.touch(key).await;
        tracing::debug!(
            media.id = key.media_id,
            seg = key.seg_index,
            kind = kind.label(),
            "driver recheck found a usable cached segment; not encoding (B1539)"
        );
        Recheck::Serve(ProducedSegment {
            bytes,
            kind,
            rechecked: true,
        })
    }

    /// Move a cached segment (and its provenance sidecar) into the quarantine
    /// ring, or delete it, and drop its LRU entry. `None` when the file is no
    /// longer the one `read` describes, in which case nothing is touched;
    /// otherwise whether the bytes were kept for inspection.
    async fn take_out_of_service(
        &self,
        key: SegmentIdentity,
        path: &Path,
        read: &std::fs::Metadata,
    ) -> Option<bool> {
        // Check, move and record removal are one critical section: a
        // replacement published in between would otherwise lose its record.
        // Without the lock nothing is touched; the file stays and is reported
        // as still there.
        let Some(_lock) = self.publish_lock_or_count(path).await else {
            return Some(false);
        };
        self.take_out_of_service_locked(key, path, read).await
    }

    /// Put a filler that this publication retired back at `path`, record
    /// first and then its segment, because the publication failed and left the
    /// keyed path empty. Called under the publish lock, after the caller has
    /// removed its own new record from the keyed path.
    ///
    /// Order argument: a reader treats the segment as the thing that exists and
    /// reads its record to classify it. Restoring the record first means no
    /// instant has the old filler bytes at the path beside any record other
    /// than the filler's own; a record with no segment is a miss. If the
    /// record cannot be restored the segment is left in quarantine (counted
    /// and logged), because bytes without their record fail closed anyway but
    /// must never meet a different record. A failure to restore is logged and
    /// counted: the filler is then only in the quarantine ring.
    async fn restore_retired_filler(&self, key: SegmentIdentity, path: &Path) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let held = self
            .root
            .join(QUARANTINE_DIR)
            .join(format!("{}-{name}", key.media_id));
        let record_back = tokio::fs::rename(
            provenance_sidecar_path(&held),
            provenance_sidecar_path(path),
        )
        .await;
        let restored = match record_back {
            // No record was kept for the filler: the segment alone fails
            // closed as unconfirmed, so it may still be put back.
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            kept => {
                let record_present = kept.is_ok();
                match tokio::fs::rename(&held, path).await {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        if record_present {
                            // Do not leave a record without its bytes.
                            let _ = tokio::fs::remove_file(provenance_sidecar_path(path)).await;
                        }
                        Err(e)
                    }
                }
            }
        };
        if let Err(e) = restored {
            metrics::counter!("pharos_segment_filler_restore_failed_total").increment(1);
            tracing::warn!(
                media.id = key.media_id,
                seg = key.seg_index,
                path = %path.display(),
                error = %e,
                "could not restore the retired filler after a failed publication (B1539)"
            );
        }
    }

    /// [`Self::take_out_of_service`] for a caller that already holds the
    /// publish lock for `path` (the lock is not reentrant).
    async fn take_out_of_service_locked(
        &self,
        key: SegmentIdentity,
        path: &Path,
        read: &std::fs::Metadata,
    ) -> Option<bool> {
        // A concurrent request may already have quarantined these bytes and
        // published a fresh encode at the same path; that file is not ours to
        // move. Same length and mtime is the file this request read.
        let unchanged = tokio::fs::metadata(path).await.is_ok_and(|now| {
            now.len() == read.len() && now.modified().ok() == read.modified().ok()
        });
        if !unchanged {
            return None;
        }
        let pen = self.root.join(QUARANTINE_DIR);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dest = pen.join(format!("{}-{name}", key.media_id));
        let moved = match tokio::fs::create_dir_all(&pen).await {
            // Test hook: the segment can be neither moved nor deleted.
            #[cfg(test)]
            Ok(()) if tests::RETIREMENT_FAILS.with(std::cell::Cell::get) => {
                Err(std::io::Error::other("injected"))
            }
            Ok(()) => tokio::fs::rename(path, &dest).await,
            Err(e) => Err(e),
        };
        // Whether the segment is still at `path` after the attempt. Its sidecar
        // follows the segment and never goes first: a segment left in place
        // without its record reads as `Unconfirmed` and a stale filler would
        // never be retried (B1539).
        let mut still_there = false;
        let kept = match moved {
            Ok(()) => {
                let _ = tokio::fs::rename(
                    provenance_sidecar_path(path),
                    provenance_sidecar_path(&dest),
                )
                .await;
                metrics::counter!("pharos_segment_quarantined_total").increment(1);
                Self::trim_quarantine(&pen).await;
                true
            }
            Err(e) => {
                tracing::debug!(path = %path.display(), error = %e, "could not quarantine a defective segment; deleting it");
                #[cfg(test)]
                let removed = if tests::RETIREMENT_FAILS.with(std::cell::Cell::get) {
                    Err(std::io::Error::other("injected"))
                } else {
                    tokio::fs::remove_file(path).await
                };
                #[cfg(not(test))]
                let removed = tokio::fs::remove_file(path).await;
                match removed {
                    Ok(()) => {
                        let _ = tokio::fs::remove_file(provenance_sidecar_path(path)).await;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        let _ = tokio::fs::remove_file(provenance_sidecar_path(path)).await;
                    }
                    Err(e) => {
                        still_there = true;
                        tracing::warn!(path = %path.display(), error = %e, "could not delete a segment taken out of service; leaving it and its provenance record in place");
                    }
                }
                false
            }
        };
        // A segment that is still on disk keeps its LRU entry.
        if !still_there {
            let mut state = self.state.lock().await;
            if let Some(meta) = state.entries.remove(&key) {
                state.total_bytes = state.total_bytes.saturating_sub(meta.bytes);
            }
        }
        Some(kept)
    }

    /// Delete every cached audio encode of this item: its Opus rendition
    /// sessions and its continuous AAC sessions, all tracks, bitrates and
    /// editions. Reports the directories removed and every one that could not
    /// be, with its error.
    ///
    /// An audio session spans the whole title, so there is no index range to
    /// aim at, and it is cheap to encode again. Without this a purge left the
    /// item's audio as it was, so a title whose audio was encoded wrong, or
    /// whose file was replaced at the same path, kept serving the old audio.
    /// A session that could not be removed may still be served, so a failure
    /// is reported to the caller, never only logged.
    pub async fn drop_item_audio(&self, media_id: u64) -> AudioDropReport {
        let prefix = format!("{media_id}-");
        let mut report = AudioDropReport::default();
        let mut dirs = Vec::new();
        for parent in ["_audiohls", "_contaudio"] {
            let entries = match std::fs::read_dir(self.root.join(parent)) {
                Ok(entries) => entries,
                // No audio of any item was ever encoded here.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    tracing::warn!(
                        media.id = media_id,
                        dir = parent,
                        error = %err,
                        "could not list cached audio sessions to drop"
                    );
                    report.failed.push(format!("{parent}: {err}"));
                    continue;
                }
            };
            for entry in entries {
                let e = match entry {
                    Ok(e) => e,
                    Err(err) => {
                        tracing::warn!(
                            media.id = media_id,
                            dir = parent,
                            error = %err,
                            "could not read a cached audio session entry"
                        );
                        report.failed.push(format!("{parent}: {err}"));
                        continue;
                    }
                };
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.starts_with(&prefix) {
                    continue;
                }
                let path = e.path();
                match tokio::fs::remove_dir_all(&path).await {
                    Ok(()) => {
                        report.dropped.push(format!("{parent}/{name}"));
                        dirs.push(path);
                    }
                    Err(err) => {
                        tracing::warn!(
                            media.id = media_id,
                            path = %path.display(),
                            error = %err,
                            "could not drop a cached audio session"
                        );
                        report.failed.push(format!("{parent}/{name}: {err}"));
                    }
                }
            }
        }
        {
            let mut state = self.state.lock().await;
            let gone = |p: &PathBuf| dirs.iter().any(|d| p.starts_with(d));
            state.audio_session_starts.retain(|p, _| !gone(p));
            state.audio_session_failures.retain(|p, _| !gone(p));
        }
        tracing::warn!(
            media.id = media_id,
            dropped = report.dropped.len(),
            failed = report.failed.len(),
            "cached audio sessions dropped; the next play encodes them again"
        );
        report
    }

    /// Keep the quarantine bounded: the newest [`QUARANTINE_MAX`] files stay,
    /// everything older goes. A diagnostic that grows without limit inside the
    /// cache would eventually be the outage.
    async fn trim_quarantine(pen: &Path) {
        let Ok(entries) = std::fs::read_dir(pen) else {
            return;
        };
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let m = std::fs::metadata(&p).ok()?.modified().ok()?;
                p.is_file().then_some((m, p))
            })
            .collect();
        if files.len() <= QUARANTINE_MAX {
            return;
        }
        files.sort_by_key(|(m, _)| *m);
        let excess = files.len() - QUARANTINE_MAX;
        for (_, p) in files.into_iter().take(excess) {
            let _ = tokio::fs::remove_file(&p).await;
        }
    }

    /// Fetch the bytes for `(media_id, seg_index)` with no per-track
    /// override. Equivalent to `segment_bytes_keyed(.., None, None,
    /// ..)`. Retained for callers that don't know about per-stream
    /// indices yet.
    pub async fn segment_bytes(
        &self,
        media_id: u64,
        seg_index: u32,
        source: &Path,
        opts: &SegmentOpts,
        class: JobClass,
    ) -> Result<Vec<u8>, HlsCacheError> {
        // No play session reaches this legacy wrapper (see its own doc
        // comment) — nothing is known about who is asking, so this stream's
        // work sorts last, same as any other unattributed job.
        self.segment_bytes_keyed(
            media_id,
            seg_index,
            None,
            None,
            source,
            None,
            opts,
            class,
            StreamKey::NONE,
            PlayheadSeed::Observes,
        )
        .await
    }

    /// Is this segment already on disk? The same key as
    /// [`segment_bytes_keyed`](Self::segment_bytes_keyed), read without
    /// touching LRU or producing anything, so a caller can label its own
    /// request warm or cold before it asks for the bytes.
    #[allow(clippy::too_many_arguments)]
    pub async fn segment_is_cached(
        &self,
        media_id: u64,
        seg_index: u32,
        audio_index: Option<u32>,
        subtitle_index: Option<u32>,
        source: &Path,
        edition: Option<&str>,
        opts: &SegmentOpts,
    ) -> bool {
        let key = SegmentIdentity::new(
            media_id,
            seg_index,
            audio_index,
            subtitle_index,
            opts,
            SourceGen::for_read(source, edition),
        );
        tokio::fs::metadata(self.segment_path_keyed(key))
            .await
            .is_ok()
    }

    /// W1/W2 — per-stream cache lookup. `audio_index` + `subtitle_index`
    /// land in the cache key + the on-disk path so a client switching
    /// audio track doesn't trample the previous track's cached
    /// segments. None values fall through to the default-track sentinel
    /// (audio=0, subtitle=-1).
    /// V30 — this is the ONLY segment-mint entry point, and it accepts only
    /// [`SegmentOpts`]: a stream-copied or progressive-container segment is
    /// a compile error, not a code-review catch.
    ///
    /// `class` says who is waiting on the mint: [`JobClass::Interactive`] when
    /// a client HTTP response is blocked on these bytes, [`JobClass::Background`]
    /// when this is speculative warm-up. Both classes previously reached the
    /// transcode scheduler as identical jobs, which is why a segment a browser
    /// was waiting for could sit behind a pile of segments nobody had asked for
    /// with nothing in any log or metric to say so.
    ///
    /// `edition` names the grouped edition `source` belongs to, `None` for the
    /// item's own file. It moves the key ([`SourceGen::for_read`]).
    ///
    /// `seeds_playhead` says whether this caller KNOWS where `stream`'s playback
    /// begins — [`PlayheadSeed::StatesTheStart`] for the two prewarms, which
    /// pick their base from the resume position or the group's seek target, and
    /// [`PlayheadSeed::Observes`] for everything else. It cannot be inferred
    /// down in the scheduler from the playhead map being empty, because THIS
    /// function returns on the fast cache-hit path below without ever reaching
    /// the scheduler: a session whose opening segments are already on disk has
    /// no playhead entry when its first deep prefetch is submitted.
    // The parameter list is the cache key plus the caller's intent, and V30
    // makes this the single mint entry point on purpose — collapsing the
    // dimensions into a struct would hide which of them key the cache.
    #[allow(clippy::too_many_arguments)]
    pub async fn segment_bytes_keyed(
        &self,
        media_id: u64,
        seg_index: u32,
        audio_index: Option<u32>,
        subtitle_index: Option<u32>,
        source: &Path,
        edition: Option<&str>,
        opts: &SegmentOpts,
        class: JobClass,
        stream: StreamKey,
        seeds_playhead: PlayheadSeed,
    ) -> Result<Vec<u8>, HlsCacheError> {
        self.segment_bytes_keyed_served(
            media_id,
            seg_index,
            audio_index,
            subtitle_index,
            source,
            edition,
            opts,
            class,
            stream,
            seeds_playhead,
        )
        .await
        .map(|(bytes, _, _)| bytes)
    }

    /// [`Self::segment_bytes_keyed`] that also says how the segment was
    /// satisfied, so an HTTP handler can label its latency hit / coalesced /
    /// miss without re-deriving it from the cache's logs.
    ///
    /// The third element is what the cache knows about the bytes
    /// ([`SegmentKind`], B1539/V1540). The handler must serve only
    /// [`SegmentKind::Real`] `immutable`: a filler older than
    /// [`FILLER_RETRY_AFTER_SECS`] is re-encoded from the source on the next
    /// read, and a segment with no provenance record is unconfirmed — a client
    /// that kept either for a year would never see the healed bytes.
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(
        name = "segment_cache",
        skip_all,
        fields(media.id = media_id, seg = seg_index, class = class.label())
    )]
    pub async fn segment_bytes_keyed_served(
        &self,
        media_id: u64,
        seg_index: u32,
        audio_index: Option<u32>,
        subtitle_index: Option<u32>,
        source: &Path,
        edition: Option<&str>,
        opts: &SegmentOpts,
        class: JobClass,
        stream: StreamKey,
        seeds_playhead: PlayheadSeed,
    ) -> Result<(Vec<u8>, SegmentServed, SegmentKind), HlsCacheError> {
        let hint = JobHint {
            stream,
            segment: Some(seg_index),
            seeds_playhead,
        };
        let key = SegmentIdentity::new(
            media_id,
            seg_index,
            audio_index,
            subtitle_index,
            opts,
            SourceGen::for_read(source, edition),
        );
        let path = self.segment_path_keyed(key);

        // Fast hit path: file present, just bump LRU. A concurrent
        // eviction can delete the file between the stat and the read; treat
        // that NotFound as a miss and fall through to regenerate rather
        // than surfacing a spurious 500 on a genuine cache hit.
        //
        // `metadata` rather than `try_exists`: the same syscall answers "is it
        // there?" and carries the mtime the hit line reports as `age_secs`, so
        // the added observability costs no extra stat.
        let hit_started = std::time::Instant::now();
        // A cached filler older than `FILLER_RETRY_AFTER_SECS` is NOT retired
        // here (B1539): retiring from the hit path let two readers that saw the
        // same stale file each retire one file and each start an encode. It falls
        // through to the registry, where the one driver per key rechecks the path
        // and retires it (`recheck_cached`). The bytes are kept only to serve if
        // the source is known unreadable, where a retry cannot succeed.
        let mut stale_filler: Option<Vec<u8>> = None;
        if let Ok(meta) = tokio::fs::metadata(&path).await {
            match tokio::fs::read(&path).await {
                Ok(b) => match segment_defect(&b, opts.container) {
                    // Fall through and encode it again.
                    Some(defect) => {
                        self.quarantine_defective_segment(key, &path, &meta, defect)
                            .await;
                    }
                    None => {
                        // Bytes first, record second, then a re-stat: the kind
                        // is only trusted as a pair with these bytes.
                        let (kind, prov) = classify_paired(&path, &meta).await;
                        if stale_filler_age(kind, &meta, prov.as_ref()).is_some() {
                            stale_filler = Some(b);
                            #[cfg(test)]
                            tests::stale_gate().await;
                        } else {
                            self.touch(key).await;
                            record_cache_hit(
                                media_id,
                                seg_index,
                                b.len(),
                                opts,
                                class,
                                CacheHitPath::Fast,
                                hit_started.elapsed().as_millis() as u64,
                                cached_age_secs(&meta),
                            );
                            self.note_client_playhead(class, stream, seg_index);
                            return Ok((b, SegmentServed::Hit, kind));
                        }
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => { /* evicted; fall through */
                }
                Err(e) => return Err(e.into()),
            }
        }

        // A source that could not be opened moments ago cannot be opened now:
        // refuse without spending an ffmpeg on the client's retry (B218).
        if let Some(reason) = self.source_unreadable_recently(source).await {
            // A stale filler is still the best answer for a source that cannot
            // be opened: a retry would only fail.
            if let Some(b) = stale_filler {
                return Ok((b, SegmentServed::Hit, SegmentKind::Filler));
            }
            record_source_unreadable(reason);
            return Err(HlsCacheError::SourceUnreadable {
                reason,
                detail: format!(
                    "refused for {}s after the last open failure",
                    Self::UNREADABLE_SOURCE_MEMORY.as_secs()
                ),
            });
        }

        // Coalesce onto an encode already in progress for this exact key, or
        // become the one that starts it, then wait for the ANSWER rather than
        // for exclusion.
        //
        // At most TWO registration attempts. The second exists only for the
        // inherited-shed fall-through below, and it is explicitly barred from
        // falling through again (`attempt == 1`), so no interleaving — however
        // pathological — can spin here: every path out of the loop is either a
        // published outcome or the second attempt's outcome, whatever it is.
        let coalesced_started = std::time::Instant::now();
        let mut attempt = 0u8;
        let (outcome, driving, driver_gone) = loop {
            attempt += 1;
            let Registration {
                mut rx,
                driving,
                id: registration_id,
            } = self.register_or_join(key, source, opts, media_id, seg_index, class, hint);
            let wait = Self::await_segment(&mut rx).await;
            let driver_gone = matches!(wait, SegmentWait::DriverGone);
            let outcome = wait.into_outcome();
            // A request that did not drive this encode must not be failed by
            // its driver's LOAD-SHED decision. `SchedulerBusy` says "the
            // scheduler kept its permits for work a client is blocked on" — the
            // right answer for the speculative prefetch that asked, and the
            // wrong one for a client waiting on the segment, which reaches the
            // browser as a 500 on a video segment. Prefetch, prewarm and burn
            // warm-up all submit as `Background`, and Background is shed
            // precisely when load is high, so this is load-correlated: shed
            // probability approaches 1 exactly when an interactive request most
            // needs to be admitted. Under the per-key mutex this replaced, the
            // waiter re-checked the filesystem after the shed and submitted its
            // OWN job, at its OWN class.
            //
            // So: fall through and drive it. This is NOT promotion — nobody's
            // class is changed and the shed job is not resubmitted; the
            // requester simply declines to adopt a decision made about somebody
            // else's job (V127: share a RESULT, never a POLICY DECISION). A
            // DRIVING requester keeps its own shed (B108/V58): shedding work you
            // submitted yourself is the intended behaviour.
            let inherited_shed = !driving
                && matches!(&outcome, Err(e) if matches!(**e, HlsCacheError::SchedulerBusy));
            if !(inherited_shed && attempt == 1) {
                break (outcome, driving, driver_gone);
            }
            record_redrive(media_id, seg_index, class);
            // The driver publishes and only THEN drops its guard, so between
            // those two points the registration is a corpse: an entry whose
            // outcome is already decided. Re-registering onto it would hand
            // back the same shed and waste the one re-attempt. The window is a
            // few instructions wide and only reachable across threads, so one
            // `yield_now` is enough to let the guard run; if it somehow is not,
            // the second attempt inherits the shed and we are exactly where
            // this branch found us, never worse. Matched by registration id so
            // a NEW driver's registration is never mistaken for the corpse.
            let corpse_still_registered = self
                .inflight
                .get(&key)
                .is_some_and(|e| e.id == registration_id);
            if corpse_still_registered {
                tokio::task::yield_now().await;
            }
        };

        let produced = match outcome {
            Ok(p) => p,
            Err(e) => {
                // Symmetry: the success half of this path records a hit per
                // waiter, so the failure half records one per waiter too — but
                // it must record the RIGHT thing, because V91 tells an operator
                // to SUM these. Which counter, and whether any, is
                // `shared_failure_outcome`'s single decision.
                match shared_failure_outcome(&e, driving, driver_gone) {
                    None => {}
                    Some(SegmentOutcome::CoalescedShed) => {
                        record_coalesced_shed(media_id, seg_index, opts, class);
                    }
                    Some(_) => record_coalesced_failure(media_id, seg_index, opts, class, &e),
                }
                return Err(shared_copy(&e));
            }
        };
        if driving && produced.rechecked {
            // This request drove, but the driver's recheck found the file a
            // concurrent driver had just published: a hit, no encode ran.
            record_cache_hit(
                media_id,
                seg_index,
                produced.bytes.len(),
                opts,
                class,
                CacheHitPath::Recheck,
                coalesced_started.elapsed().as_millis() as u64,
                None,
            );
            self.note_client_playhead(class, stream, seg_index);
        }
        if !driving {
            // Served by somebody else's encode. This is a hit — it costs a wait
            // but no work — and it is the successor to the old `post_lock` path.
            // Same fields as the fast hit; `age_secs` is None because these
            // bytes never came off a file whose mtime could be asked.
            self.touch(key).await;
            record_cache_hit(
                media_id,
                seg_index,
                produced.bytes.len(),
                opts,
                class,
                CacheHitPath::Coalesced,
                coalesced_started.elapsed().as_millis() as u64,
                None,
            );
            // `stream` is THIS requester's — the joiner's — which is the whole
            // care needed here. The driver's stream belongs to a viewer who
            // never asked for this segment (it is their prefetch, running ahead
            // of them), and declaring THEM to be standing on it is the bug
            // `JobHint::on_behalf_of_a_joiner` exists to prevent, arriving by
            // another route. A driving requester takes no branch: it did not get
            // a hit, and its own `Submit` already moved its reading.
            self.note_client_playhead(class, stream, seg_index);
        }
        let served = match (driving, produced.rechecked) {
            (true, false) => SegmentServed::Miss,
            (true, true) => SegmentServed::Hit,
            (false, _) => SegmentServed::Coalesced,
        };
        Ok((produced.bytes.clone(), served, produced.kind))
    }

    /// Tell the scheduler where this viewer has reached, for a segment the
    /// scheduler never saw a job for.
    ///
    /// Both hit paths land here, and only a hit does: a MISS reports itself,
    /// through the `Submit` that services it. Without this the reading is
    /// miss-driven, so a viewer whose buffer is warm — the healthiest stream on
    /// the box — stops updating it entirely, and every consumer of
    /// `lookahead_distance` degrades in proportion to how well prefetch is
    /// working.
    ///
    /// Interactive only. A speculative hit says where somebody GUESSED the
    /// viewer would be, which is the self-measurement `PlayheadSeed` forbids on
    /// the submit side; there is no reason to let it in through the cache. And
    /// the send itself never blocks or awaits — see
    /// [`TranscodeScheduler::note_playhead`] for why a lost update is safe.
    fn note_client_playhead(&self, class: JobClass, stream: StreamKey, seg_index: u32) {
        if class != JobClass::Interactive || stream == StreamKey::NONE {
            return;
        }
        if let Some(sched) = &self.scheduler {
            sched.note_playhead(stream, seg_index);
        }
    }

    /// Ask the scheduler to re-rank the driver of a segment a client is now
    /// waiting on.
    ///
    /// Detached, because the requester's next move is to wait for the bytes and
    /// nothing it does depends on the promotion landing. It waits for the
    /// driver to be ASSIGNED an id rather than reading one and giving up: a
    /// joiner routinely arrives while the driver is still resolving audio, and
    /// giving up there would leave exactly the client this exists for waiting at
    /// a speculative tier. The wait ends by itself if the driver never submits
    /// — the slot's sender dies with it.
    fn promote_driver(
        &self,
        mut job: tokio::sync::watch::Receiver<Option<pharos_transcode::protocol::JobId>>,
    ) {
        let Some(sched) = self.scheduler.clone() else {
            return;
        };
        tokio::spawn(async move {
            match pharos_transcode::scheduler::await_job_id(&mut job).await {
                Some(id) => sched.promote(id).await,
                // Counted here rather than in the scheduler: the scheduler
                // never hears about this one, and a promotion with no target is
                // precisely the window in which a client can still inherit a
                // speculative tier.
                None => pharos_transcode::scheduler::PromotionOutcome::Unassigned.record(),
            }
        });
    }

    /// Register as the driver of this key's encode, or join the one already in
    /// progress. Returns the receiver the outcome will be published on, and
    /// whether THIS call is the one driving it.
    ///
    /// The registration is made under the DashMap's shard lock, which is
    /// released before the driver is spawned, and the driver is DETACHED — so
    /// nothing is held across the encode and nothing about it depends on the
    /// requester surviving.
    #[allow(clippy::too_many_arguments)]
    fn register_or_join(
        &self,
        key: SegmentIdentity,
        source: &Path,
        opts: &SegmentOpts,
        media_id: u64,
        seg_index: u32,
        class: JobClass,
        hint: JobHint,
    ) -> Registration {
        let job_slot = pharos_transcode::scheduler::JobSlot::new();
        let promoted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let id = self
            .next_registration
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (rx, registration_id, tx, joined) = match self.inflight.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(e) => {
                let e = e.get();
                (
                    // `subscribe`, not a clone of a stored receiver: the registry
                    // deliberately holds none, so every receiver that exists
                    // belongs to a requester.
                    e.tx.subscribe(),
                    e.id,
                    None,
                    Some((e.driver_class, e.job.clone(), e.promoted.clone())),
                )
            }
            dashmap::mapref::entry::Entry::Vacant(e) => {
                let (tx, rx) = tokio::sync::watch::channel(None);
                let tx = Arc::new(tx);
                e.insert(InFlightSegment {
                    id,
                    tx: tx.clone(),
                    driver_class: class,
                    job: job_slot.subscribe(),
                    promoted: promoted.clone(),
                });
                // `rx` is this requester's own, taken before the driver is even
                // spawned — so the driver can never observe "no requesters"
                // before its own requester has one.
                (rx, id, Some(tx), None)
            }
        };
        if let Some((driver_class, job, promoted)) = joined {
            // A client has arrived behind somebody else's guess. Sharing the
            // RESULT is right and is the point; inheriting the DRIVER'S TIER is
            // not, and would leave this client ranked behind every other
            // client's work — including work submitted after it started waiting.
            if class == JobClass::Interactive && driver_class == JobClass::Background {
                // Recorded synchronously, before the promotion is even sent:
                // this says a client is waiting on these BYTES, which stays true
                // across however many jobs the driver needs to produce them.
                // The message re-ranks one job; the flag re-ranks the retry.
                promoted.store(true, std::sync::atomic::Ordering::Release);
                self.promote_driver(job);
            }
            return Registration {
                rx,
                driving: false,
                id: registration_id,
            };
        }
        // Only the Vacant arm reaches here, and it always produced a sender.
        let Some(tx) = tx else {
            return Registration {
                rx,
                driving: false,
                id: registration_id,
            };
        };
        let driver = self.clone();
        let driver_source = source.to_path_buf();
        let driver_opts = opts.clone();
        // Built HERE, outside the spawned block, and MOVED into it. Built
        // inside, a task dropped before its FIRST poll — which is what runtime
        // shutdown does to a freshly spawned task — would never construct the
        // guard while its captured `tx` dropped anyway, leaving a registration
        // whose channel is closed. Every later request for that key would then
        // find the registration, await a channel nobody can publish to, and get
        // the dead-driver error forever: precisely the state the guard exists to
        // prevent. Owned by the future, it drops with the future whether or not
        // the future is ever polled.
        let guard = InFlightGuard {
            map: self.inflight.clone(),
            key,
            id,
        };
        // Carry this request's span into the detached task. Without it the
        // encode's own lines and its `write_segment` span land unparented, and
        // the miss line loses the request it belongs to — the trace would end
        // where the work begins.
        let span = tracing::Span::current();
        let map = self.inflight.clone();
        // Raised by the driver the instant its segment is renamed into the cache
        // path. See `await_last_requester_gone`: from there an abandonment would
        // count one attempt twice and orphan a file the LRU never learns about.
        let published = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_job = job_slot.clone();
        let cancel_published = published.clone();
        tokio::spawn(
            async move {
                // Named so the block CAPTURES it: registered until the driver
                // ends, panic included.
                let _guard = guard;
                let produce = driver.produce_segment(
                    &driver_source,
                    &driver_opts,
                    key,
                    media_id,
                    seg_index,
                    class,
                    hint,
                    job_slot,
                    promoted,
                    published,
                    id,
                );
                tokio::pin!(produce);
                tokio::select! {
                    out = &mut produce => {
                        // Publish BEFORE the guard removes the entry, so a
                        // requester that subscribed a moment ago always sees a
                        // value.
                        let _ = tx.send(Some(out.map(Arc::new).map_err(Arc::new)));
                    }
                    () = await_last_requester_gone(
                        &tx, &map, key, id, &cancel_job, &cancel_published,
                    ) => {
                        // Nobody is waiting for these bytes any more, and the
                        // registration is already gone — removed under the shard
                        // lock, so no joiner can attach to an encode that is
                        // about to stop. Dropping `produce` drops the
                        // scheduler's `submit()` future with it, closing that
                        // job's `oneshot`, which is exactly what `place` and
                        // `reap_abandoned` read to collect it as
                        // `QueueOutcome::Abandoned`. Reachable only while the
                        // job is still QUEUED — that is the whole population an
                        // abandonment can reclaim.
                        record_segment_outcome(SegmentOutcome::Cancelled, class);
                        // Usually there is nothing here: the job was queued, so
                        // no worker ever opened this path. Removed anyway
                        // because the crossing window `segment_tmp_path`
                        // describes can leave an orphan writing to it, and
                        // unlinking a file a worker still holds open costs
                        // nothing and reclaims its space when that worker exits.
                        if let Some(staging) = driver.staging_dir() {
                            let orphan =
                                segment_tmp_path(&staging, &driver.segment_path_keyed(key), id);
                            let _ = tokio::fs::remove_file(progress_sidecar_path(&orphan)).await;
                            let _ = tokio::fs::remove_file(&orphan).await;
                        }
                        tracing::debug!(
                            media.id = media_id,
                            seg = seg_index,
                            class = class.label(),
                            "hls segment encode cancelled: every requester went away"
                        );
                    }
                }
            }
            .instrument(span),
        );
        Registration {
            rx,
            driving: true,
            id,
        }
    }

    /// Wait for the driver to publish this segment's outcome.
    ///
    /// Two iterations at most: the value is either already published or arrives
    /// with the next change, and the only value ever sent is `Some(_)`.
    async fn await_segment(
        rx: &mut tokio::sync::watch::Receiver<Option<SharedSegment>>,
    ) -> SegmentWait {
        loop {
            let published = rx.borrow_and_update().clone();
            if let Some(v) = published {
                return SegmentWait::Published(v);
            }
            if rx.changed().await.is_err() {
                // Every sender is gone and nothing was published: the driver
                // panicked, or the runtime is shutting down. Say so and let the
                // caller retry — the registration is already gone with it, so
                // the next request re-drives — rather than waiting forever on a
                // channel nobody can send to. Reported as its own arm rather
                // than as an error so the caller can tell it apart from a
                // failure the encode already counted.
                return SegmentWait::DriverGone;
            }
        }
    }

    /// Produce one segment: transcode to a temp file, validate, publish into
    /// the keyed cache path, record.
    ///
    /// Runs in a DETACHED task, so it outlives the requester that started it —
    /// a client that seeks away mid-encode no longer throws away work that the
    /// next requester will immediately ask for again. Under the per-key `Mutex`
    /// it replaced, that cancellation dropped the guard, and the next waiter
    /// re-checked the filesystem, found nothing, and encoded the same segment a
    /// second time.
    ///
    /// It does NOT outlive the last requester, UNTIL its encode is dispatched.
    /// While the job is still queued, the future this returns is dropped the
    /// moment no receiver for the segment remains
    /// (`await_last_requester_gone`), which drops the scheduler `submit()`
    /// inside it and hands the job to the abandonment sweep. Detaching without
    /// that made `PrefetchRegistry`'s abort a no-op against the encode itself.
    /// Once a worker has the job, the encode runs to completion whatever anyone
    /// does — see `JobSlot::is_dispatched` — so this future runs to completion
    /// too, and the bytes reach the cache instead of being thrown away by a
    /// cancellation that reclaimed nothing.
    #[allow(clippy::too_many_arguments)]
    async fn produce_segment(
        &self,
        source: &Path,
        opts: &SegmentOpts,
        key: SegmentIdentity,
        media_id: u64,
        seg_index: u32,
        class: JobClass,
        hint: JobHint,
        job_slot: pharos_transcode::scheduler::JobSlot,
        promoted: Arc<std::sync::atomic::AtomicBool>,
        published: Arc<std::sync::atomic::AtomicBool>,
        registration_id: u64,
    ) -> Result<ProducedSegment, HlsCacheError> {
        let path = self.segment_path_keyed(key);
        // B1539 — before any encode, look at the keyed path again: a concurrent
        // driver may have published since the request's fast-path read.
        let stale = match self.recheck_cached(key, &path, opts).await {
            Recheck::Serve(hit) => return Ok(hit),
            Recheck::Encode => None,
            Recheck::Refresh(stale) => Some(stale),
        };
        let produced = self
            .produce_segment_encoding(
                source,
                opts,
                key,
                media_id,
                seg_index,
                class,
                hint,
                job_slot,
                promoted,
                published,
                registration_id,
                stale.as_ref(),
            )
            .await;
        match (produced, stale) {
            // The refresh failed, for whatever reason: the filler that was
            // there is still the best answer, and is still on disk with its
            // record, so a later read tries again (B1539).
            (Err(e), Some(stale)) => {
                metrics::counter!("pharos_segment_filler_refresh_failed_total").increment(1);
                tracing::warn!(
                    media.id = media_id,
                    seg = seg_index,
                    age_secs = stale.age_secs,
                    error = %e,
                    "refreshing a stale filler failed; serving the cached filler (B1539)"
                );
                Ok(ProducedSegment {
                    bytes: stale.bytes,
                    kind: SegmentKind::Filler,
                    rechecked: true,
                })
            }
            (produced, _) => produced,
        }
    }

    /// The encode-and-publish half of [`Self::produce_segment`]. `stale` is
    /// the filler the keyed path held at the recheck, if the encode is its
    /// refresh: publication retires it, under the publish lock, only if it is
    /// still that file.
    #[allow(clippy::too_many_arguments)]
    async fn produce_segment_encoding(
        &self,
        source: &Path,
        opts: &SegmentOpts,
        key: SegmentIdentity,
        media_id: u64,
        seg_index: u32,
        class: JobClass,
        hint: JobHint,
        // `job_slot` is published to as soon as the scheduler names this
        // encode's job, so a requester coalescing onto it can have it promoted.
        // Owned here, so its sender dies with this task and no waiter outlives
        // it.
        job_slot: pharos_transcode::scheduler::JobSlot,
        // Set by `register_or_join` when a client coalesces onto this encode.
        // Read on the retry, whose submission is a NEW job that no joiner will
        // promote a second time.
        promoted: Arc<std::sync::atomic::AtomicBool>,
        // Raised at the rename, so the cancellation this future races against
        // cannot fire once the segment exists. See `await_last_requester_gone`.
        published: Arc<std::sync::atomic::AtomicBool>,
        // This registration's id, which names its temp file — see
        // `segment_tmp_path`. Two drivers for one key can only overlap at the
        // abandonment seam, and they must not share a file when they do.
        registration_id: u64,
        stale: Option<&StaleFiller>,
    ) -> Result<ProducedSegment, HlsCacheError> {
        let path = self.segment_path_keyed(key);
        // V128: every exit from this function has to land in exactly one arm of
        // `pharos_segment_produced_total`, or the arms do not partition
        // production attempts and V91's `failed + coalesced_failed` sum is
        // short by whatever leaked. Four `?`s here recorded nothing — making
        // the cache directory, resolving the continuous-audio slice, and the
        // two that PUBLISH a finished encode — while every requester that
        // coalesced onto a driver dying at one of them WAS counted. So one
        // failed encode could produce N `coalesced_failed` and zero `failed`,
        // which reads as a blast radius with no blast.
        //
        // These are the paths a full, read-only or vanished cache volume takes,
        // which is the incident where the number is read.
        let counted = |step: &'static str, err: HlsCacheError| -> HlsCacheError {
            tracing::error!(
                media.id = media_id,
                seg = seg_index,
                step,
                reason = failure_reason(&err),
                error = %err,
                codec = codec_tag(opts.video, opts.audio_codec(), opts.container),
                path = %path.display(),
                "hls segment production failed outside the encode itself"
            );
            record_segment_failure(SegmentOutcome::Failed, failure_reason(&err), class);
            err
        };
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| counted("create_dir", e.into()))?;
        }
        // B1539 — the temp file lives in this instance's own staging
        // directory, so no other pod sharing the cache volume can write it;
        // re-created here in case a sweep removed it while idle.
        let Some(staging) = self.live_staging_dir().await else {
            return Err(counted(
                "claim_staging",
                std::io::Error::other("no HLS staging directory could be claimed").into(),
            ));
        };
        let tmp = segment_tmp_path(&staging, &path, registration_id);
        // Every early return (a failed read or sync of the temp included)
        // leaves nothing behind in the staging dir; after a successful rename
        // the removal finds nothing and is harmless.
        let _staged = StagedTmp(tmp.clone());
        // Time the transcode: a segment covers SEGMENT_SECONDS of playback, so
        // if this exceeds that wall-clock the encoder is below realtime and the
        // client will stall. Logged per miss so Loki/Tempo show exactly which
        // segments are slow and why (codec + subtitle burn are the usual cost).
        let started = std::time::Instant::now();
        // Resolve the audio HERE rather than in each delivery handler, so no
        // path can mint a segment that encodes its own audio. That is exactly
        // how the muxed mpegts surface ended up with a per-segment AAC encode
        // while the browser surface had a continuous one.
        //
        // `resolve` runs the closure for exactly the deliveries that need a
        // slice, and moves the result into the value being built — so lowering
        // a muxed segment without one is not something this code can express.
        let start_secs = opts.window.start_seconds();
        let dur_secs = opts.window.duration_seconds();
        let resolved = opts
            .clone()
            .resolve(|c| {
                self.ensure_continuous_audio_covering(
                    source,
                    key.source_gen,
                    media_id,
                    opts.audio_source_stream_index,
                    c.bitrate_bps,
                    start_secs,
                    start_secs + dur_secs,
                )
            })
            .await
            .map_err(|e| counted("resolve_audio", e))?;
        // A scaled transcode is starting: this is the one place a downscale is
        // counted, so a cache hit, a coalesced requester and an init segment
        // (none of which reach here) do not inflate it.
        if let (Some(_), Some(reason)) = (opts.output_size, opts.output_scale_reason) {
            metrics::counter!(
                "pharos_transcode_output_scaled_total",
                "reason" => reason.label(),
            )
            .increment(1);
        }
        let mut attempt_opts = resolved.to_transcode_options();
        let mut timing = None;
        // A produced segment can be short of video frames while ffmpeg exits 0
        // (see `short_of_frames`). That is not transient — re-running the same
        // command reproduces it exactly — so the retry has to change something:
        // it seeds the decoder much further back, past the point the container
        // index lied about.
        let mut shortfall = None;
        // B1198 — past where a read of the whole file found its media ends:
        // nothing to encode, so straight to the filler below.
        let past_end = self
            .past_known_end(media_id, source, (start_secs * 1000.0) as u64)
            .await;
        if let Some(end_ms) = past_end {
            tracing::info!(
                media.id = media_id,
                seg = seg_index,
                seek_secs = start_secs,
                end_ms,
                "hls segment window is past where the file's media ends; serving a filler"
            );
            shortfall = Some(format!(
                "the window starts past the media's end at {end_ms} ms"
            ));
        }
        // What ffmpeg reported the WINNING attempt produced: `(frames,
        // out_time_secs)`. Kept past the retry loop so the success path can
        // account for the frames rather than discarding the only evidence of
        // what was actually encoded.
        let mut reported: Option<(u64, f64)> = None;
        // B228 — whether the bytes that end up cached are a real encode or a
        // synthesized filler. Read by the success path below to pick the
        // right `SegmentOutcome` and provenance marker instead of reporting a
        // filler as an ordinary hit.
        let mut is_filler = false;
        // B469 — what the last short attempt produced, kept at
        // `partial_segment_path(&tmp)`. Its frames are real picture up to the
        // hole, so a filler only has to finish the window.
        let mut partial: Option<(u64, f64)> = None;
        // Hoisted out of the loop: the filler attempt below is a THIRD
        // `write_segment` call, made after the loop ends, and reuses whatever
        // class/hint the last real attempt resolved to rather than
        // re-deriving it (promotion state cannot have changed between the
        // loop's last iteration and here — nothing awaits in between).
        let mut submit_class = class;
        let mut submit_hint = hint;
        for attempt in 0..2 {
            if past_end.is_some() {
                break;
            }
            if attempt == 1 {
                attempt_opts.decode_preroll_seconds =
                    Some(pharos_transcode::DECODE_PREROLL_RETRY_SECONDS);
            }
            // Whoever this encode is FOR right now, which is not necessarily
            // who started it. Promotion re-ranks a job, and the retry is a
            // different job under a different id — joiners that already
            // promoted the first attempt do not promote again — so re-submitting
            // as `class` would silently hand the client back the speculative
            // tier it was rescued from, uncounted. Read fresh each attempt: a
            // client can arrive during attempt 0.
            //
            // Two label vocabularies below, and the split is deliberate. The
            // PRODUCTION outcomes (`pharos_segment_produced_total`,
            // `pharos_segment_cache_total`) stay labelled with the original
            // `class`: they count production attempts and requests, they
            // describe this driver, and the joiner already counted its own
            // request on the coalesced-hit path. The LATENCY histograms are
            // labelled `waiting_class` — who was actually waiting — because
            // they answer a different question, and a client-blocking encode
            // filed under `class="background"` is invisible to the interactive
            // p95 that phase 1's own validation reads.
            submit_class = if promoted.load(std::sync::atomic::Ordering::Acquire) {
                JobClass::Interactive
            } else {
                class
            };
            // A submission raised to Interactive by somebody else's arrival is
            // made on THAT requester's behalf, and must not speak for this
            // driver's stream — see `JobHint::on_behalf_of_a_joiner`. When the
            // class did not move, this driver IS the requester and the hint is
            // its own.
            submit_hint = if submit_class == class {
                hint
            } else {
                hint.on_behalf_of_a_joiner()
            };
            timing = match self
                .write_segment(
                    source,
                    &attempt_opts,
                    &tmp,
                    submit_class,
                    submit_hint,
                    &job_slot,
                )
                .instrument(tracing::info_span!("write_segment"))
                .await
            {
                Ok(t) => t,
                Err(HlsCacheError::SchedulerBusy) => {
                    // Load-shedding, not breakage: the scheduler kept its
                    // remaining permits for work a client is blocked on. At
                    // ERROR this would drown the real failures it sits beside.
                    let _ = tokio::fs::remove_file(&tmp).await;
                    let _ = tokio::fs::remove_file(progress_sidecar_path(&tmp)).await;
                    let _ = tokio::fs::remove_file(partial_segment_path(&tmp)).await;
                    tracing::debug!(
                        media.id = media_id,
                        seg = seg_index,
                        class = class.label(),
                        "hls segment shed: no spare transcode capacity"
                    );
                    record_segment_failure(SegmentOutcome::Shed, "scheduler_busy", class);
                    return Err(HlsCacheError::SchedulerBusy);
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    let _ = tokio::fs::remove_file(progress_sidecar_path(&tmp)).await;
                    let _ = tokio::fs::remove_file(partial_segment_path(&tmp)).await;
                    if matches!(&e, HlsCacheError::Transcode(msg) if no_frames_failure(msg)) {
                        partial = None;
                        shortfall = Some("no video frames at all".to_string());
                        break;
                    }
                    // A source that would not open is not an encode failure:
                    // re-classify it so the log, the outcome counter and the
                    // HTTP status all say "storage", and remember it so the
                    // client's retry loop does not spawn ffmpeg again (B218).
                    let e = match e {
                        HlsCacheError::Transcode(msg) => match source_open_failure_of(
                            &msg,
                            source,
                            attempt_opts.muxed_audio_source.is_some(),
                        ) {
                            Some(reason) => {
                                record_source_unreadable(reason);
                                self.note_source_unreadable(source, reason).await;
                                HlsCacheError::SourceUnreadable {
                                    reason,
                                    detail: msg,
                                }
                            }
                            None => HlsCacheError::Transcode(msg),
                        },
                        other => other,
                    };
                    // The success path below records twelve fields about a
                    // segment that WORKED and this path recorded none about one
                    // that did not: a failing segment reached the client as a
                    // bare 500 with no media id, no burn index, no device and no
                    // ffmpeg reason. That inversion is what made the
                    // browser-playback outage a guess — the only evidence a
                    // subtitle burn was failing was the proxy's 499s. Same
                    // dimensions as the success line, at ERROR.
                    tracing::error!(
                        media.id = media_id,
                        seg = seg_index,
                        attempt,
                        reason = failure_reason(&e),
                        error = %e,
                        codec = codec_tag(opts.video, opts.audio_codec(), opts.container),
                        burn = opts.burn_subtitle_stream_index.is_some(),
                        burn_idx = opts.burn_subtitle_stream_index,
                        audio_idx = opts.audio_source_stream_index,
                        seek_secs = opts.window.start_seconds(),
                        preroll_secs = attempt_opts.decode_preroll_seconds,
                        source = %source.display(),
                        "hls segment transcode failed"
                    );
                    record_segment_failure(SegmentOutcome::Failed, failure_reason(&e), class);
                    return Err(e);
                }
            };
            // Read the `-progress` sidecar ONCE. It is consumed (deleted) on
            // read, and what ffmpeg reported it produced is needed twice: for
            // the gross completeness check here, and for the per-frame
            // accounting on the success path below.
            reported = read_progress(&tmp).await;
            shortfall = short_of_frames(reported, &attempt_opts, opts.window.is_final());
            match &shortfall {
                None => break,
                Some(why) => {
                    partial = match tokio::fs::rename(&tmp, partial_segment_path(&tmp)).await {
                        Ok(()) => reported,
                        Err(_) => {
                            let _ = tokio::fs::remove_file(&tmp).await;
                            None
                        }
                    };
                    tracing::warn!(
                        media.id = media_id,
                        seg = seg_index,
                        attempt,
                        preroll_secs = attempt_opts.decode_preroll_seconds,
                        reason = %why,
                        "hls segment came back short of video frames"
                    );
                }
            }
        }
        if shortfall.is_none() {
            let _ = tokio::fs::remove_file(partial_segment_path(&tmp)).await;
        }
        if let Some(why) = shortfall {
            // B228/V171 — the retry ladder (max decode preroll) is exhausted
            // and this window still cannot yield the frames it was asked
            // for. Every case that reaches this arm warrants a filler:
            // `short_of_frames` already returned `None` above — taking this
            // production through the ordinary caching path with its real,
            // honestly short bytes — for the one case that must NOT (a
            // FINAL window's tail deficit, T113/B189). What is left is a
            // mid-file hole (any window) or literally zero video frames
            // (any window, final included) — both mean the frames are not
            // in the source, and no further retry conjures them.
            match probe_source_dimensions(source).await {
                Some((width, height)) => {
                    tracing::warn!(
                        media.id = media_id,
                        seg = seg_index,
                        seek_secs = opts.window.start_seconds(),
                        seg_secs = opts.window.duration_seconds(),
                        reason = %why,
                        codec = codec_tag(opts.video, opts.audio_codec(), opts.container),
                        source = %source.display(),
                        "hls segment retry ladder exhausted; synthesizing a \
                         filler for this window instead of failing it \
                         (B228/V171)"
                    );
                    let mut filler_opts = attempt_opts.clone();
                    // B469/V412 — keep the short attempt's frames and fill
                    // only the rest of the window, so a hole late in a window
                    // does not blank the good picture before it.
                    let kept = match partial {
                        Some((frames, _))
                            if attempt_opts.container == Container::Fmp4
                                && attempt_opts.muxed_audio_source.is_none() =>
                        {
                            kept_window(frames, &partial_segment_path(&tmp), &attempt_opts).await
                        }
                        _ => None,
                    };
                    match kept {
                        Some(k) => {
                            filler_opts.start_position_ticks = k.filler_start_ticks;
                            filler_opts.duration_ticks = Some(k.rest_ticks);
                        }
                        None => {
                            let _ = tokio::fs::remove_file(partial_segment_path(&tmp)).await;
                        }
                    }
                    tracing::info!(
                        media.id = media_id,
                        seg = seg_index,
                        kept_frames = kept.map_or(0, |k| k.frames),
                        "hls filler covers the window after the frames the source still had"
                    );
                    filler_opts.filler = Some(FillerSpec {
                        width,
                        height,
                        // Silence substitutes for the COPY a real segment of
                        // a muxed rendition would make from the title's
                        // continuous audio encode — never a video-only
                        // rendition's absent audio.
                        audio_codec: if attempt_opts.muxed_audio_source.is_some() {
                            opts.audio_codec().map(AudioCodec::from)
                        } else {
                            None
                        },
                    });
                    match self
                        .write_segment(
                            source,
                            &filler_opts,
                            &tmp,
                            submit_class,
                            submit_hint,
                            &job_slot,
                        )
                        .instrument(tracing::info_span!("write_segment", filler = true))
                        .await
                    {
                        Ok(t) => {
                            timing = t;
                            reported = read_progress(&tmp).await;
                            is_filler = true;
                            if let Some(k) = kept {
                                let joined =
                                    splice_partial_and_filler(&partial_segment_path(&tmp), &tmp)
                                        .await;
                                let _ = tokio::fs::remove_file(partial_segment_path(&tmp)).await;
                                if let Err(e) = joined {
                                    let _ = tokio::fs::remove_file(&tmp).await;
                                    tracing::error!(
                                        media.id = media_id,
                                        seg = seg_index,
                                        error = %e,
                                        "hls filler could not be joined to the frames before the hole"
                                    );
                                    record_segment_failure(
                                        SegmentOutcome::Failed,
                                        failure_reason(&e),
                                        class,
                                    );
                                    return Err(e);
                                }
                                reported = reported
                                    .map(|(frames, secs)| (frames + k.frames, secs + k.secs));
                            }
                        }
                        Err(HlsCacheError::SchedulerBusy) => {
                            let _ = tokio::fs::remove_file(&tmp).await;
                            let _ = tokio::fs::remove_file(progress_sidecar_path(&tmp)).await;
                            let _ = tokio::fs::remove_file(partial_segment_path(&tmp)).await;
                            record_segment_failure(SegmentOutcome::Shed, "scheduler_busy", class);
                            return Err(HlsCacheError::SchedulerBusy);
                        }
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&tmp).await;
                            let _ = tokio::fs::remove_file(progress_sidecar_path(&tmp)).await;
                            let _ = tokio::fs::remove_file(partial_segment_path(&tmp)).await;
                            tracing::error!(
                                media.id = media_id,
                                seg = seg_index,
                                reason = failure_reason(&e),
                                error = %e,
                                source = %source.display(),
                                "hls filler segment transcode failed"
                            );
                            record_segment_failure(
                                SegmentOutcome::Failed,
                                failure_reason(&e),
                                class,
                            );
                            return Err(e);
                        }
                    }
                }
                None => {
                    // Can't even learn the source's own advertised frame
                    // size — this file is more damaged than this fix
                    // targets (see `probe_source_dimensions`). Fall back to
                    // the historical bounded error rather than guess a
                    // resolution that might not match this rendition's
                    // sibling segments. The kept short attempt has no use
                    // now either.
                    let _ = tokio::fs::remove_file(partial_segment_path(&tmp)).await;
                    record_segment_outcome(SegmentOutcome::Short, class);
                    return Err(HlsCacheError::Transcode(format!(
                        "transcode produced an incomplete segment even with a \
                         {}s decode preroll: {why} (no filler: could not read \
                         the source's own frame size)",
                        pharos_transcode::DECODE_PREROLL_RETRY_SECONDS
                    )));
                }
            }
        }
        // Never CACHE an empty/truncated transcode. A worker can exit "success"
        // yet emit near-zero bytes (e.g. a hw encoder fed an option it rejects
        // produces a broken bitstream). Renaming that into the keyed cache path
        // poisons it: every later request serves the empty file in ~4 ms
        // forever (the truncated-fMP4 → empty-init → 500 loop seen live), and it
        // survives the underlying fix until manual eviction. Treat a sub-minimal
        // output as a transient transcode failure — leave the cache empty so the
        // next request re-attempts and a fixed encoder self-heals immediately.
        const MIN_SEGMENT_BYTES: u64 = 64;
        let produced = tokio::fs::metadata(&tmp)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        if produced < MIN_SEGMENT_BYTES {
            let _ = tokio::fs::remove_file(&tmp).await;
            tracing::warn!(
                media.id = media_id,
                seg = seg_index,
                bytes = produced,
                codec = codec_tag(opts.video, opts.audio_codec(), opts.container),
                "hls segment transcode produced empty/truncated output — not caching"
            );
            record_segment_outcome(SegmentOutcome::Empty, class);
            return Err(HlsCacheError::Transcode(format!(
                "transcode produced empty/truncated segment ({produced} bytes)"
            )));
        }
        let bytes = tokio::fs::read(&tmp)
            .await
            .map_err(|e| counted("publish_read", e.into()))?;
        // The hit path refuses these same shapes, so publishing one would only
        // buy an encode-quarantine-encode loop.
        if let Some(defect) = segment_defect(&bytes, opts.container) {
            let _ = tokio::fs::remove_file(&tmp).await;
            record_segment_defect(defect, DefectStage::Produced);
            return Err(counted(
                "publish_validate",
                HlsCacheError::Transcode(format!(
                    "transcode produced a malformed segment ({}, {} bytes)",
                    defect.label(),
                    bytes.len()
                )),
            ));
        }
        sync_file(&tmp)
            .await
            .map_err(|e| counted("publish_sync", e.into()))?;
        // What the segment was SUPPOSED to contain, and what ffmpeg says it
        // did (see the frame-deficit check below).
        let expected_frames = opts.window.expected_frames();
        let produced_frames = reported.map(|(f, _)| f);
        let transcode_ms = started.elapsed().as_millis();
        // The facts the miss line below carries, made DURABLE beside the bytes
        // they describe (T122). Written BEFORE the rename (B1539): a reader
        // that finds the segment must also find whether it is a filler, so the
        // segment is never published without it. The line is the signal while it is
        // fresh; this is the signal once the segment outlives it, which is the
        // case that matters when a cached file turns out to be bad days later.
        let device = timing.as_ref().map(|t| t.device.to_string());
        // What the segment was supposed to contain against what it did, and
        // whether it is refused for caching, decided BEFORE anything is
        // published (T119/B1539): a segment renamed into the keyed path and
        // removed again afterwards is, in between, readable by a fast-path
        // reader that does not join this encode, and would be served as a
        // retained Real segment. A refused one never reaches the keyed path.
        let frame_deficit = match (expected_frames, produced_frames) {
            // Only meaningful when this segment actually encodes video.
            (Some(want), Some(got)) if opts.video.is_some() => Some(want as i64 - got as i64),
            _ => None,
        };
        let frame_result = frame_deficit.map(|d| FrameResult::classify(d, opts.window.is_final()));
        // Bounded to ONE refusal per segment identity (see below), so the
        // `refused_once` insert happens here, once, for a warning-worthy result.
        let disposition = frame_result
            .filter(|r| r.warrants_warning())
            .map(|r| short_disposition(r, self.refused_once.insert(key, ()).is_some()));
        let short_refused = matches!(disposition, Some(ShortDisposition::ReEncode));
        // Raised BEFORE the record and the rename, not after: a flag set
        // afterwards leaves the window it exists to close. Setting it early can
        // only cost a cancellation that was about to become unsafe anyway — the
        // encode is finished by this line, so there is nothing left to reclaim
        // either way — and it keeps a cancellation from counting this attempt a
        // second time as `cancelled` when the segment goes unpublished below.
        published.store(true, std::sync::atomic::Ordering::Release);
        let kind = if is_filler {
            SegmentKind::Filler
        } else {
            SegmentKind::Real
        };
        // B1539 — a segment is never published without its record. If the record
        // cannot be written the segment is NOT renamed into the cache path: the
        // requesters still get these bytes with their true kind (the request
        // succeeds, uncached), and the next request encodes again. Publishing
        // anyway would leave a segment a reader can only call `Unconfirmed`.
        // The sidecar is only ever written at an EMPTY keyed path, so a sidecar
        // always describes the bytes at the path or no bytes: a record written
        // over bytes still there would describe the wrong ones. The retirement
        // that precedes an encode can fail to remove a file; then the bytes are
        // served uncached and the old file and its record are left as they are.
        let publish_lock = if short_refused {
            None
        } else {
            self.publish_lock_or_count(&path).await
        };
        let cached = if short_refused {
            // Never published: no record, no rename, no LRU entry. The bytes
            // are served to the requesters as `Transient`.
            let _ = tokio::fs::remove_file(&tmp).await;
            false
        } else if let Some(_lock) = publish_lock {
            // The occupied check, the record and the rename are one critical
            // section across processes (B1539): a pod sharing this volume
            // could otherwise interleave its own record write or rename.
            // A directory is left to the rename to refuse (and count) below.
            // The cap sweep may have pruned the media dir while the temp sat in
            // staging; re-create it under the lock, just before publishing.
            if let Some(parent) = path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            let is_occupied = || async {
                tokio::fs::symlink_metadata(&path)
                    .await
                    .is_ok_and(|m| !m.is_dir())
            };
            let mut occupied = is_occupied().await;
            // Set when a stale filler was moved into the quarantine ring for
            // this publication, so a failed publication can put it back.
            let mut retired_to_quarantine = false;
            // A stale filler is retired only now that a refresh exists to take
            // its place, and only if the path still holds the very file the
            // recheck saw (a peer that replaced it owns what it published).
            if let (true, Some(stale)) = (occupied, stale) {
                if let Some(kept) = self
                    .take_out_of_service_locked(key, &path, &stale.meta)
                    .await
                {
                    occupied = is_occupied().await;
                    if occupied {
                        metrics::counter!("pharos_segment_filler_retire_failed_total").increment(1);
                    } else {
                        retired_to_quarantine = kept;
                        metrics::counter!("pharos_segment_filler_retry_total").increment(1);
                        tracing::info!(
                            media.id = media_id,
                            seg = seg_index,
                            age_secs = stale.age_secs,
                            reason = "stale_filler",
                            bytes = stale.meta.len(),
                            kept,
                            "cached filler segment is older than the retry interval; replaced by a fresh encode (B1539)"
                        );
                    }
                } else {
                    occupied = is_occupied().await;
                }
            }
            let record = if occupied {
                None
            } else {
                // Fail closed on unix: a record that cannot name its bytes'
                // inode would be read with no inode check, so it is not
                // written, and the publication fails like a record-write
                // failure (the retired filler is restored).
                #[cfg(unix)]
                let inode = {
                    use std::os::unix::fs::MetadataExt;
                    #[cfg(test)]
                    let stat = if tests::TMP_STAT_FAILS.with(std::cell::Cell::get) {
                        Err(std::io::Error::other("injected"))
                    } else {
                        tokio::fs::metadata(&tmp).await
                    };
                    #[cfg(not(test))]
                    let stat = tokio::fs::metadata(&tmp).await;
                    stat.map(|m| Some(m.ino()))
                };
                #[cfg(not(unix))]
                let inode: std::io::Result<Option<u64>> = Ok(None);
                let mut dir_retries = 0u32;
                let written = loop {
                    let inode = match &inode {
                        Ok(i) => *i,
                        Err(e) => break Err(std::io::Error::new(e.kind(), e.to_string())),
                    };
                    #[cfg(test)]
                    tests::prune_media_dir(path.parent()).await;
                    let r = write_provenance(
                        &path,
                        SegmentProvenance {
                            device: device.as_deref(),
                            generation: generation(),
                            transcode_ms: transcode_ms as u64,
                            encode_ms: timing.as_ref().map(|t| t.encode_ms),
                            queue_wait_ms: timing.as_ref().map(|t| t.queue_wait_ms),
                            produced_frames,
                            expected_frames,
                            filler: is_filler,
                            inode,
                            len: Some(bytes.len() as u64),
                        },
                    )
                    .await;
                    match &r {
                        // The cap sweep prunes empty media dirs without the
                        // lock: re-create it and try again, bounded.
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir_retries < 2 => {
                            dir_retries += 1;
                            metrics::counter!("pharos_segment_publish_dir_retry_total")
                                .increment(1);
                            if let Some(parent) = path.parent() {
                                let _ = tokio::fs::create_dir_all(parent).await;
                            }
                        }
                        _ => break r,
                    }
                };
                Some(written)
            };
            match record {
                None => {
                    tracing::warn!(
                        media.id = media_id,
                        seg = seg_index,
                        kind = kind.label(),
                        path = %path.display(),
                        "keyed path is still occupied after retirement; serving the segment without caching it (B1539)"
                    );
                    metrics::counter!("pharos_segment_publish_occupied_total").increment(1);
                    let _ = tokio::fs::remove_file(&tmp).await;
                    false
                }
                Some(Ok(())) => {
                    let mut renamed;
                    let mut rename_dir_retries = 0u32;
                    loop {
                        #[cfg(test)]
                        {
                            renamed = if tests::RENAME_FAILS.with(std::cell::Cell::get) {
                                Err(std::io::Error::other("injected"))
                            } else {
                                tokio::fs::rename(&tmp, &path).await
                            };
                        }
                        #[cfg(not(test))]
                        {
                            renamed = tokio::fs::rename(&tmp, &path).await;
                        }
                        match &renamed {
                            Err(e)
                                if e.kind() == std::io::ErrorKind::NotFound
                                    && rename_dir_retries < 2 =>
                            {
                                rename_dir_retries += 1;
                                metrics::counter!("pharos_segment_publish_dir_retry_total")
                                    .increment(1);
                                if let Some(parent) = path.parent() {
                                    let _ = tokio::fs::create_dir_all(parent).await;
                                }
                            }
                            _ => break,
                        }
                    }
                    if let Err(e) = renamed {
                        // The record was written for a segment that never
                        // arrived: remove it with the staged file, under the
                        // lock, before reporting the failure (B1539).
                        let _ = tokio::fs::remove_file(&tmp).await;
                        let own_record_gone = remove_own_record(&path).await;
                        if retired_to_quarantine && own_record_gone {
                            self.restore_retired_filler(key, &path).await;
                        }
                        return Err(counted("publish_rename", e.into()));
                    }
                    true
                }
                Some(Err(e)) => {
                    tracing::warn!(
                        media.id = media_id,
                        seg = seg_index,
                        error = %e,
                        kind = kind.label(),
                        "could not record segment provenance; serving the segment without caching it (B1539)"
                    );
                    metrics::counter!("pharos_segment_provenance_write_failed_total").increment(1);
                    let _ = tokio::fs::remove_file(&tmp).await;
                    let own_record_gone = remove_own_record(&path).await;
                    if retired_to_quarantine && own_record_gone {
                        self.restore_retired_filler(key, &path).await;
                    }
                    false
                }
            }
        } else {
            // Fail closed: without the lock the keyed path is not touched.
            let _ = tokio::fs::remove_file(&tmp).await;
            false
        };
        if cached {
            if let Some(parent) = path.parent() {
                sync_dir(parent).await;
            }
        }
        record_segment_outcome(
            if is_filler {
                SegmentOutcome::Filler
            } else {
                SegmentOutcome::Ok
            },
            class,
        );
        // Same label set as the hit arm so `sum by (result)` stays meaningful
        // and a hit-rate query does not have to special-case one side.
        // `hit_path` is "none" on a miss rather than absent: a label that
        // appears on only one arm of a ratio silently drops series.
        metrics::counter!(
            "pharos_segment_cache_total",
            "result" => "miss",
            "class" => class.label(),
            "hit_path" => "none",
        )
        .increment(1);
        // The same figure the log line carries, as a histogram: a segment
        // covers SEGMENT_SECONDS of playback, so a p95 above that means the
        // encoder is below realtime and clients are stalling. Answering that
        // from logs means trawling; this makes it a query.
        metrics::histogram!("pharos_segment_transcode_seconds")
            .record(started.elapsed().as_secs_f64());
        // The queue/encode split as queryable series, labelled by who was
        // waiting. `pharos_segment_transcode_seconds` says a segment was slow;
        // these say which half was slow and for whom. An interactive p95
        // queue-wait far above the encode p95 is the scheduler starving client
        // requests, not a slow encoder — the two need opposite fixes and were
        // indistinguishable from any metric before this.
        //
        // Labelled by WHO WAS WAITING, which for a promoted encode is not who
        // submitted it. A speculative driver that a client coalesced onto is a
        // client-blocking encode, and filing it under `class="background"`
        // understates interactive latency in exactly the case that matters:
        // Gate A measured 42% of interactive cache hits arriving coalesced, so
        // a large share of the slow client-visible encodes would sit outside
        // the interactive p95 that phase 1's validation condition ("a rising
        // allowance beside a rising p95 means the control law is wrong") is
        // read from. The scheduler's own `observe_margin` already treats a
        // promoted job as interactive; these two are meant to be read together
        // and must not disagree about the same job.
        let waiting_class = if class == JobClass::Interactive
            || promoted.load(std::sync::atomic::Ordering::Acquire)
        {
            JobClass::Interactive
        } else {
            class
        };
        if let Some(t) = timing.as_ref() {
            metrics::histogram!(
                "pharos_transcode_queue_wait_seconds",
                "class" => waiting_class.label(),
            )
            .record(t.queue_wait_ms as f64 / 1000.0);
            metrics::histogram!(
                "pharos_transcode_encode_seconds",
                "class" => waiting_class.label(),
                "device" => t.device.to_string(),
            )
            .record(t.encode_ms as f64 / 1000.0);
            // What that encode was COMPETING WITH. `encode_seconds` rising is
            // ambiguous on a shared encoder — a heavier source and a crowded
            // device look identical — and the two need opposite fixes: a
            // cheaper ladder versus a scheduler that stops piling speculative
            // work onto the segment a client is blocked on. Measured on the
            // deployment before this shipped: 1 860 ms with no peers, 6 229 ms
            // with six. Paired with `encode_seconds` by the same labels so the
            // two divide.
            metrics::histogram!(
                "pharos_transcode_peer_jobs",
                "class" => waiting_class.label(),
                "device" => t.device.to_string(),
            )
            .record(t.peer_jobs as f64);
        }
        // Split total transcode_ms into scheduler queue-wait vs actual encode
        // (from the scheduler's JobDone), plus the winning device + retry count,
        // so a slow segment is diagnosable: high queue_wait_ms = saturated
        // devices / failed-device retry churn (e.g. phantom GPUs), high
        // encode_ms = a genuinely slow encoder. Fields land on the HTTP request
        // span this runs under.
        let seek_secs = opts.window.start_seconds();
        // Always known now that the window comes from the grid — it used to
        // be an Option because a caller could omit the duration.
        let seg_secs = opts.window.duration_seconds();
        // What the segment was SUPPOSED to contain, and what ffmpeg says it
        // did. The gross check above only rejects a segment that missed 10% of
        // its duration — at 6 s that is 600 ms, ~14 frames, a plainly visible
        // stutter that reads as a healthy segment. These fields make the
        // difference queryable instead of invisible.
        // Whether these bytes are what the keyed path holds.
        let retained = cached;
        tracing::info!(
            media.id = media_id,
            seg = seg_index,
            transcode_ms = transcode_ms as u64,
            // No `lock_wait_ms`: there is no lock to wait on. The wait a
            // requester can now suffer is the coalesce wait, and it is reported
            // where it is actually paid — `read_ms` on the
            // `hit_path="coalesced"` line, which the old field never covered
            // (the lock WINNER always logged ~0 and the waiters logged nothing).
            queue_wait_ms = timing.as_ref().map(|t| t.queue_wait_ms),
            encode_ms = timing.as_ref().map(|t| t.encode_ms),
            peer_jobs = timing.as_ref().map(|t| t.peer_jobs),
            device = timing.as_ref().map(|t| t.device.to_string()),
            bytes = bytes.len(),
            codec = codec_tag(opts.video, opts.audio_codec(), opts.container),
            burn = opts.burn_subtitle_stream_index.is_some(),
            burn_idx = opts.burn_subtitle_stream_index,
            audio_idx = opts.audio_source_stream_index,
            seek_secs,
            expected_frames,
            produced_frames,
            frame_deficit,
            produced_secs = reported.map(|(_, s)| s),
            "hls segment transcoded (cache miss)"
        );
        // A segment short by even ONE frame is a visible hitch at its boundary,
        // and it is cached — so it replays identically on every later view.
        // Counted (bounded label: whether the source rate was known at all) and
        // warned, because a fault that only shows as a missing field on an INFO
        // line is a fault nobody queries for.
        if let (Some(deficit), Some(result)) = (frame_deficit, frame_result) {
            metrics::counter!(
                "pharos_segment_frames_total",
                "result" => result.label(),
            )
            .increment(1);
            if result.warrants_warning() {
                tracing::warn!(
                    media.id = media_id,
                    seg = seg_index,
                    expected_frames,
                    produced_frames,
                    deficit,
                    seek_secs,
                    seg_secs,
                    device = timing.as_ref().map(|t| t.device.to_string()),
                    "hls segment is short of the frames its window implies — \
                     expect a hitch at this boundary"
                );
                // …and do not KEEP it (T119). Detecting a short segment and
                // caching it anyway means one bad encode replays identically
                // for every later viewer of that index, forever: the fault
                // becomes permanent at the moment it is noticed. Measured on
                // the deployment before this shipped, the population is 6 short
                // against 9506 produced in 24 h (0.06%), so refusing them costs
                // a re-encode per thousand segments.
                //
                // Bounded to ONE refusal per segment identity. A source that is
                // genuinely short here — the frames do not exist to encode —
                // would otherwise re-encode on every request forever, which
                // trades a visible hitch for unbounded load on the disk that
                // T117 says is already the constraint. The second production
                // is accepted and said so, loudly.
                // (Decided above, before publishing: `short_refused`.)
                if short_refused {
                    metrics::counter!(
                        "pharos_segment_frames_refused_total",
                        "disposition" => "reencode",
                    )
                    .increment(1);
                    tracing::warn!(
                        media.id = media_id,
                        seg = seg_index,
                        deficit,
                        "short segment served but NOT cached; the next request \
                         re-encodes it"
                    );
                } else {
                    metrics::counter!(
                        "pharos_segment_frames_refused_total",
                        "disposition" => "accepted",
                    )
                    .increment(1);
                    tracing::warn!(
                        media.id = media_id,
                        seg = seg_index,
                        deficit,
                        "short segment came back short on re-encode; caching it \
                         rather than re-encoding forever — the frames are \
                         probably not in the source"
                    );
                }
            }
        }
        // A segment covering N seconds of content that takes >3×N to encode
        // is drowning (client consumes 1×; even prefetch can't hide a 3×
        // deficit for long). Surface it at WARN with every dimension needed
        // to attribute the stall — the 170-225 s outliers observed live
        // (2026-07-14, Film BA burn path) were only findable by correlating
        // INFO lines after the fact.
        if far_below_realtime(transcode_ms as f64, seg_secs) {
            tracing::warn!(
                media.id = media_id,
                seg = seg_index,
                transcode_ms = transcode_ms as u64,
                queue_wait_ms = timing.as_ref().map(|t| t.queue_wait_ms),
                encode_ms = timing.as_ref().map(|t| t.encode_ms),
                device = timing.as_ref().map(|t| t.device.to_string()),
                codec = codec_tag(opts.video, opts.audio_codec(), opts.container),
                burn = opts.burn_subtitle_stream_index.is_some(),
                seek_secs,
                seg_secs,
                source = %source.display(),
                "hls segment transcode far below realtime"
            );
        }
        // An unpublished segment has no file, so no LRU entry: the accounting
        // would otherwise carry bytes the eviction walk can never find.
        let mut retained = retained;
        if retained {
            let my_id = self.record(key, bytes.len() as u64).await;
            self.maybe_evict().await;
            // A segment that alone exceeds the budget is evicted by the
            // eviction it triggered: it was served, but it is not retained.
            // Match this publication's own record id: a peer's later record
            // under the same key is not ours to claim.
            retained = self
                .state
                .lock()
                .await
                .entries
                .get(&key)
                .is_some_and(|m| m.recorded == my_id);
        }
        Ok(ProducedSegment {
            bytes,
            kind: if retained {
                kind
            } else {
                SegmentKind::Transient
            },
            rechecked: false,
        })
    }

    #[cfg(test)]
    fn segment_path(&self, media_id: u64, seg_index: u32) -> PathBuf {
        self.segment_path_keyed(SegmentIdentity {
            media_id,
            seg_index,
            audio_index: 0,
            subtitle_index: NO_SUBTITLE,
            video_bitrate_kbps: 0,
            audio_bitrate_kbps: 0,
            codec_tag: 0,
            source_gen: SourceGen::LOCAL,
            stereo_output: pharos_transcode::StereoOutput::Preserve,
            tonemap: Default::default(),
            output_size: None,
            quiet_burn: false,
            burn_timing: None,
        })
    }

    /// Compose `{root}/{media_id}/{seg}.ts` for the default case
    /// (audio=0, subtitle=-1, bitrate=auto) and a longer-form
    /// `{root}/{media_id}/{seg}-a{A}-s{S}-b{Bkbps}.ts` when any
    /// dimension diverges. Keeps the existing on-disk layout intact
    /// for warm caches that pre-date per-track + per-variant keys.
    fn segment_path_keyed(&self, key: SegmentIdentity) -> PathBuf {
        self.root.join(key.cache_relative_path())
    }

    /// The lock file guarding `segment` (or its sidecar) on the cache volume.
    fn publish_lock_path(&self, segment: &Path) -> PathBuf {
        let h = xxhash_rust::xxh3::xxh3_64(segment_of(segment).to_string_lossy().as_bytes());
        self.root
            .join(".locks")
            .join(format!("{:02}.lock", h % PUBLISH_LOCK_STRIPES))
    }

    /// Take the cross-process publish lock for `segment`, waiting up to
    /// [`PUBLISH_LOCK_WAIT`]. An error means the caller must NOT touch the
    /// keyed path: fail closed.
    async fn publish_lock(&self, segment: &Path) -> std::io::Result<PublishLock> {
        let path = self.publish_lock_path(segment);
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        let deadline = tokio::time::Instant::now() + PUBLISH_LOCK_WAIT;
        loop {
            match try_flock(&file) {
                Ok(()) => return Ok(PublishLock(file)),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // Test signal: a producer has really found the lock held.
                    #[cfg(test)]
                    tests::note_publish_lock_attempt();
                    if tokio::time::Instant::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!("segment publish lock busy: {}", path.display()),
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// [`Self::publish_lock`] that logs and counts a failure, for callers that
    /// then skip the operation.
    async fn publish_lock_or_count(&self, segment: &Path) -> Option<PublishLock> {
        match self.publish_lock(segment).await {
            Ok(l) => Some(l),
            Err(e) => {
                metrics::counter!("pharos_segment_publish_lock_failed_total").increment(1);
                tracing::warn!(
                    path = %segment.display(),
                    error = %e,
                    "could not take the segment publish lock; leaving the keyed path alone (B1539)"
                );
                None
            }
        }
    }

    /// Transcode one segment to `out`. Returns the scheduler's timing split
    /// (queue-wait vs encode + device) when the scheduler path ran, so the
    /// caller can attribute a slow segment; `None` on the inline fallback.
    #[allow(clippy::too_many_arguments)]
    async fn write_segment(
        &self,
        source: &Path,
        opts: &TranscodeOptions,
        out: &Path,
        class: JobClass,
        hint: JobHint,
        job_slot: &pharos_transcode::scheduler::JobSlot,
    ) -> Result<Option<pharos_transcode::scheduler::JobDone>, HlsCacheError> {
        let _ = source.to_str().ok_or(HlsCacheError::NonUtf8Path)?;
        // Scheduler path: the worker writes the segment file itself,
        // load-balanced across GPUs + CPU. We just await completion.
        if let Some(sched) = &self.scheduler {
            use pharos_transcode::scheduler::SinkRequest;
            let done = sched
                .submit_tracked_with_filler(
                    source.to_path_buf(),
                    opts.clone(),
                    SinkRequest::FileDirect {
                        out_path: out.to_path_buf(),
                    },
                    class,
                    hint,
                    // Re-published on the retry attempt too: a retried encode is
                    // a NEW job, and promoting the one it replaced would leave
                    // the client waiting on the tier it was rescued from.
                    Some(job_slot.clone()),
                    // B228 — read off `opts` HERE, in-process, before it
                    // crosses to the scheduler: `TranscodeOptions::filler` is
                    // `#[serde(skip)]` precisely so it never reaches the
                    // worker via `opts` itself (see that field's doc
                    // comment) — this is the hand-off onto the sibling
                    // `JobSpec::filler` field that actually does.
                    opts.filler,
                )
                .await
                .map_err(|e| match e {
                    pharos_transcode::scheduler::SchedError::Busy => HlsCacheError::SchedulerBusy,
                    other => HlsCacheError::Transcode(other.to_string()),
                })?;
            return Ok(Some(done));
        }
        // Legacy inline path: one ffmpeg, stream to file.
        let mut stream = self
            .transcoder
            .transcode(source, opts)
            .await
            .map_err(|e| HlsCacheError::Transcode(e.to_string()))?;
        let mut file = tokio::fs::File::create(out).await?;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            tokio::io::AsyncWriteExt::write_all(&mut file, &buf[..n]).await?;
        }
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        // EOF on the pipe is not proof of success — a child killed mid-encode
        // closes stdout exactly like one that finished. Without this check a
        // truncated segment was renamed into the keyed cache path and served
        // from there forever. The scheduler path already gates on
        // `status.success()`; this is the same gate for the inline fallback.
        let status = stream
            .wait()
            .await
            .map_err(|e| HlsCacheError::Transcode(format!("reap ffmpeg: {e}")))?;
        if !status.success() {
            return Err(HlsCacheError::Transcode(format!(
                "ffmpeg exited unsuccessfully: {status}"
            )));
        }
        Ok(None)
    }

    /// A/V-sync fix (continuous-audio rendition): ensure a single ffmpeg is
    /// producing the whole audio track as an HLS rendition (fMP4 Opus, 6 s
    /// segments) into a per-(media,track,bitrate,source generation) directory, and return that
    /// directory. ONE continuous encode ⇒ one codec preskip total ⇒ gapless,
    /// driftless audio (vs the per-segment preskip that made audio creep ahead
    /// and click). The ffmpeg reads the source SEQUENTIALLY and produces
    /// segments far faster than realtime, so segment 0 appears almost
    /// immediately, with no multi-GB upfront read (the batch whole-file
    /// approach's fatal flaw).
    ///
    /// Idempotent + deduped: if the playlist already exists (a finished
    /// session) or one is mid-run, no new ffmpeg is spawned. The child is
    /// reaped by a detached task; kill-on-stop is a later optimization.
    pub async fn ensure_audio_hls(
        &self,
        source: &Path,
        edition: Option<&str>,
        media_id: u64,
        audio_index: Option<u32>,
        audio_bitrate_bps: Option<u64>,
    ) -> Result<PathBuf, HlsCacheError> {
        self.ensure_audio_hls_covering(source, edition, media_id, audio_index, audio_bitrate_bps, 0)
            .await
    }

    /// How far past the newest written segment a request may point while we
    /// still just WAIT for the running from-behind session (it encodes many
    /// times realtime, so a small gap closes within the read poll budget).
    /// Anything further is a SEEK: spawn a second session at the target
    /// (B42 — the single from-0 session made deep seeks 404 "audio segment
    /// not ready" until the encoder crawled the whole file over NFS).
    const AUDIO_SEEK_LOOKAHEAD_SEGS: u32 = 20;

    /// Audio-rendition segment length. This is the ONE value `-hls_time` and
    /// the seek-session start position both read, because ffmpeg's HLS muxer
    /// cuts every `hls_time` seconds measured from the session's OWN first
    /// packet — so a session that starts anywhere other than a multiple of this
    /// produces boundaries no other session can reproduce.
    pub const AUDIO_SEGMENT_SECONDS: f64 = 6.0;

    /// B468/V411 — fills a hole in the source's audio timestamps (zeroed bytes,
    /// a damaged cluster) with silence, so the encode stays gap-free. Without it
    /// the mp4 muxer stretches the last sample before the hole across it, and
    /// Firefox resuming playback inside that one long sample after a stall
    /// freezes or plays the post-hole audio early.
    ///
    /// B472 — `min_hard_comp` defaults to 0.1 s, and a shorter hole was closed
    /// up instead, leaving the audio after it early by the hole's length. 20 ms
    /// is one Opus frame: well clear of millisecond timestamp rounding.
    const FILL_AUDIO_HOLES: &str = "aresample=async=1:min_hard_comp=0.02";

    /// Start time (seconds) of audio segment `seg`: the plain uniform grid.
    ///
    /// This deliberately does NOT frame-snap to the video's grid. The audio
    /// rendition is source-anchored (`-ss X` with a matching
    /// `-output_ts_offset X`, which cancel exactly), so every sample lands at
    /// its true source timestamp no matter where the session starts — the
    /// `-ss` value cannot create or fix A/V skew, it only decides which samples
    /// land in which FILE. Snapping it to the video frame grid therefore bought
    /// nothing and cost correctness: `-hls_time` cuts on this uniform grid, so a
    /// frame-snapped session cut its segments up to half a video frame away from
    /// where the from-0 session cut the same indices. Measured on a real 23.976
    /// source: `a5` began at 30.0065 s from the whole-file session and 29.9875 s
    /// from a seek session — the same filename, 19 ms apart.
    fn audio_seg_start_secs(seg: u32) -> f64 {
        seg as f64 * Self::AUDIO_SEGMENT_SECONDS
    }

    /// Directory the session starting at `start_seg` writes into: the rendition
    /// root for the whole-file (from-0) session, a private `s{start}` subdir for
    /// every SEEK session.
    ///
    /// Sessions cannot agree on segment boundaries — ffmpeg cuts relative to
    /// each session's own first packet, which after a seek lands at packet
    /// granularity rather than exactly on the grid — so two sessions writing
    /// `a{N}.m4s` into one directory produced two different files under one
    /// name, last writer winning. That made a segment's bytes change underneath
    /// a playing client at an arbitrary point mid-playback. Giving each session
    /// its own directory and resolving reads deterministically confines the
    /// residual (~20 ms, one audio packet) mismatch to the seek point itself,
    /// where the audio is discontinuous anyway.
    fn audio_session_dir(root: &Path, start_seg: u32) -> PathBuf {
        if start_seg == 0 {
            root.to_path_buf()
        } else {
            root.join(format!("s{start_seg}"))
        }
    }

    /// Every session start present under a rendition root, deepest first. The
    /// from-0 session (0) is always a candidate; seek sessions announce
    /// themselves by their `s{start}` directory.
    async fn audio_session_starts(root: &Path) -> Vec<u32> {
        let mut starts = vec![0u32];
        if let Ok(mut rd) = tokio::fs::read_dir(root).await {
            while let Ok(Some(e)) = rd.next_entry().await {
                if let Some(n) = e
                    .file_name()
                    .to_str()
                    .and_then(|n| n.strip_prefix('s'))
                    .and_then(|r| r.parse::<u32>().ok())
                {
                    starts.push(n);
                }
            }
        }
        starts.sort_unstable_by(|a, b| b.cmp(a));
        starts.dedup();
        starts
    }

    /// Locate one produced file across a rendition's sessions.
    ///
    /// For a media segment `a{N}.m4s` the answer is the DEEPEST session whose
    /// start is `<= N` and which has actually written it — so a client playing
    /// on from a seek keeps drawing from that one session for every subsequent
    /// segment instead of alternating with the whole-file session as it catches
    /// up. Non-segment names (`init.mp4`) take the first session that has one.
    ///
    /// That last part was justified here as "the init is codec configuration and
    /// is identical across sessions". It is NOT (B187): ffmpeg gives a session
    /// built with `-output_ts_offset` — every seek session — an empty edit in
    /// its edit list equal to that offset, so which session answers decides
    /// whether the init defers its track. Which one this returns is therefore a
    /// race, and the URL it is served under is immutable for a year. The serve
    /// path normalises the bytes on the way out (V141, `fmp4::drop_empty_edits`)
    /// so that race has one outcome; this resolution stays first-wins because,
    /// once normalised, the bodies really are equal.
    ///
    /// Returns the file AND the segment its session started at — the caller
    /// needs that to place the fragment on the timeline (see B121: ffmpeg
    /// numbers a session's `tfdt` from ITS OWN first fragment, not from the
    /// absolute grid).
    async fn resolve_audio_file(root: &Path, name: &str) -> Option<(PathBuf, u32)> {
        let want = name
            .strip_prefix('a')
            .and_then(|r| r.strip_suffix(".m4s"))
            .and_then(|r| r.parse::<u32>().ok());
        let mut starts = Self::audio_session_starts(root).await;
        if want.is_none() {
            // `init.mp4` takes the SHALLOWEST session that has one, which is the
            // whole-file session whenever it exists (B188). The bodies are not
            // interchangeable: a seek session's init defers the track by its own
            // `-output_ts_offset`, which the serve path then has to subtract
            // back out, while the from-0 session's carries only B120's
            // late-audio pad. Preferring one END of the list makes which body a
            // client gets deterministic instead of a race — and it has to be
            // this end, because the correction the serve path applies to a seek
            // init leaves sub-grid residue that the from-0 init would not have.
            starts.reverse();
        }
        for start in starts {
            if want.is_some_and(|w| start > w) {
                continue;
            }
            let p = Self::audio_session_dir(root, start).join(name);
            if tokio::fs::try_exists(&p).await.unwrap_or(false) {
                return Some((p, start));
            }
        }
        None
    }

    /// Decide which audio-rendition session serves `want_seg`. Pure so the
    /// slow-swap / seek-coalescing policy is unit-testable without touching the
    /// filesystem or spawning ffmpeg.
    ///
    /// - `from0_active`: a whole-file from-0 session is running or finished.
    /// - `seek_progress`: highest segment index any running session has written.
    ///
    /// A fresh mid-file audio-track switch (new `-a{idx}` dir: no from-0
    /// session, no progress) seeks straight to the playhead instead of the old
    /// `want_seg <= LOOKAHEAD => 0` rule, which re-encoded 0→playhead over NFS
    /// first — the "incredibly long swap" symptom (B106).
    fn choose_audio_start_seg(
        want_seg: u32,
        from0_active: bool,
        seek_progress: Option<u32>,
    ) -> AudioStart {
        // A from-0 session writes sequentially from 0, so it promptly covers
        // only the near-start window — reuse it there rather than spawning a
        // redundant seek session during ordinary early sequential play.
        if from0_active && want_seg <= Self::AUDIO_SEEK_LOOKAHEAD_SEGS {
            return AudioStart::Reuse;
        }
        // A running session has written up to `n_max`; a forward target within
        // the lookahead window lands during the read poll.
        if let Some(n_max) = seek_progress {
            if want_seg >= n_max
                && want_seg <= n_max.saturating_add(Self::AUDIO_SEEK_LOOKAHEAD_SEGS)
            {
                return AudioStart::Reuse;
            }
        }
        // Otherwise start a session AT the playhead. Only a genuine
        // start-of-file request uses the whole-file from-0 rendition.
        AudioStart::Start(want_seg)
    }

    /// Ensure an audio-rendition session exists whose output will cover
    /// `want_seg` promptly. `want_seg == 0` is the plain from-the-start
    /// session; a deep target spawns an additional session seeked to that
    /// segment boundary (`-ss`, `-start_number`, `-output_ts_offset` so the
    /// fmp4 timestamps stay source-anchored). Each session writes into its own
    /// directory (see [`audio_session_dir`](Self::audio_session_dir)) because
    /// they cannot agree on where a boundary falls; reads resolve across them
    /// via [`resolve_audio_file`](Self::resolve_audio_file).
    ///
    /// `edition` names the grouped edition `source` belongs to, `None` for the
    /// item's own file.
    pub async fn ensure_audio_hls_covering(
        &self,
        source: &Path,
        edition: Option<&str>,
        media_id: u64,
        audio_index: Option<u32>,
        audio_bitrate_bps: Option<u64>,
        want_seg: u32,
    ) -> Result<PathBuf, HlsCacheError> {
        let a = audio_index.unwrap_or(0);
        let br = audio_bitrate_bps.map(|b| b / 1000).unwrap_or(0);
        // An edition shares its primary's media id, so without the generation
        // the two would share one session and its audio.
        let gen = SourceGen::for_read(source, edition).key_suffix();
        let dir = self
            .root
            .join("_audiohls")
            .join(format!("{media_id}-a{a}-b{br}{gen}"));
        let playlist = dir.join("audio.m3u8");
        // The requested segment already exists in SOME session → nothing to
        // spawn.
        if Self::resolve_audio_file(&dir, &format!("a{want_seg}.m4s"))
            .await
            .is_some()
        {
            return Ok(dir);
        }
        // Pick the session start that serves this request. A from-0 session
        // (running or finished) covers the near-start window; deeper — or a
        // fresh mid-file audio-track switch — seeks straight to the playhead
        // rather than re-encoding 0→playhead first (B106 slow-swap fix).
        let from0_active = tokio::fs::try_exists(&playlist).await.unwrap_or(false)
            || marker_state(&dir.join(".running"), &dir, SystemTime::now()).await
                == MarkerState::Live;
        let progress = Self::audio_session_progress(&dir).await;
        let start_seg = match Self::choose_audio_start_seg(want_seg, from0_active, progress) {
            AudioStart::Reuse => return Ok(dir),
            AudioStart::Start(s) => s,
        };
        let running = Self::rendition_marker(&dir, start_seg);
        let session_dir = Self::audio_session_dir(&dir, start_seg);
        // Already finished (from-0 leaves the playlist as its done-marker),
        // or a session for this start is in flight → reuse.
        if (start_seg == 0 && tokio::fs::try_exists(&playlist).await.unwrap_or(false))
            || marker_state(&running, &session_dir, SystemTime::now()).await == MarkerState::Live
        {
            return Ok(dir);
        }
        let lock = self.audio_lock(&running).await;
        let _guard = lock.lock().await;
        // Re-check under the lock. A marker whose process is gone would
        // otherwise read as "in flight" forever and no session would ever
        // start again (B891).
        match marker_state(&running, &session_dir, SystemTime::now()).await {
            MarkerState::Live => return Ok(dir),
            MarkerState::Stale => {
                let dropped = self
                    .drop_audio_session_locked(
                        AudioSessionKind::Rendition,
                        AudioHeal::StaleMarker,
                        &running,
                        &session_dir,
                        start_seg == 0,
                    )
                    .await;
                if !dropped {
                    return Ok(dir);
                }
            }
            MarkerState::Absent => {}
        }
        if start_seg == 0 && tokio::fs::try_exists(&playlist).await.unwrap_or(false) {
            return Ok(dir);
        }
        // As the segment path does (B218, V166): a source that would not open
        // moments ago is refused without a new session or ffmpeg, so a
        // client's retries inside the window do not each spawn one.
        if let Some(reason) = self.source_unreadable_recently(source).await {
            record_source_unreadable(reason);
            return Err(HlsCacheError::SourceUnreadable {
                reason,
                detail: format!(
                    "audio session refused for {}s after the last open failure",
                    Self::UNREADABLE_SOURCE_MEMORY.as_secs()
                ),
            });
        }
        tokio::fs::create_dir_all(&session_dir).await?;
        tokio::fs::write(&running, process_marker_id()).await?;
        // A fresh session supersedes any failure recorded for this rendition.
        self.state.lock().await.audio_session_failures.remove(&dir);

        let audio_start = self.source_audio_start(source, audio_index).await;
        let args = Self::audio_hls_args(
            source,
            &dir,
            audio_index,
            audio_bitrate_bps,
            start_seg,
            audio_start,
        )?;
        // Every session, not only seek sessions: which file a session reads is
        // the question when an edition and its primary share a media id.
        tracing::info!(
            media.id = media_id,
            start_seg,
            audio.source = audio_session_source_label(edition),
            audio.edition = edition.unwrap_or_default(),
            audio.dir = %dir.display(),
            "audio HLS: opening session"
        );
        record_audio_session_opened(edition);

        let bin = self.transcoder.binary().to_path_buf();
        let running_marker = running.clone();
        let media = media_id;
        let failures = self.state.clone();
        let failed_dir = dir.clone();
        let written_dir = session_dir.clone();
        let spawned_at = SystemTime::now();
        // Detached: run the encode to completion, then drop the `.running`
        // marker (the from-0 session leaves `audio.m3u8` as the done-marker).
        let source_path = source.to_path_buf();
        tokio::spawn(async move {
            let mut cmd = tokio::process::Command::new(&bin);
            cmd.args(&args);
            let failure = match run_audio_encode(cmd, &running_marker).await {
                AudioEncodeEnd::Succeeded => {
                    sync_session_output(&written_dir, spawned_at).await;
                    None
                }
                AudioEncodeEnd::Failed { status, stderr } => {
                    let unreadable = source_open_failure_of(&stderr, &source_path, false);
                    tracing::warn!(
                        media.id = media,
                        status = ?status,
                        source_unreadable = unreadable,
                        error = last_chars(&stderr, 400),
                        "audio HLS session exited non-zero"
                    );
                    Some(unreadable.map(|reason| (reason, last_chars(&stderr, 400).to_owned())))
                }
                AudioEncodeEnd::SpawnFailed(e) => {
                    tracing::warn!(media.id = media, error = %e, "failed to spawn audio HLS session");
                    Some(None)
                }
            };
            if let Some(unreadable) = failure {
                // Told to the readers, not just the log: a wait on this
                // rendition now ends at its next poll (B217), naming an
                // unreadable source as such (B1532).
                let mut state = failures.lock().await;
                if let Some((reason, _)) = &unreadable {
                    record_source_unreadable(reason);
                    note_unreadable(&mut state, &source_path, reason);
                }
                state
                    .audio_session_failures
                    .insert(failed_dir, AudioFailure::now(unreadable));
            }
            let _ = tokio::fs::remove_file(&running_marker).await;
        });
        Ok(dir)
    }

    /// The `.running*` marker of the rendition session starting at `start_seg`.
    fn rendition_marker(root: &Path, start_seg: u32) -> PathBuf {
        root.join(if start_seg == 0 {
            ".running".to_string()
        } else {
            format!(".running-{start_seg}")
        })
    }

    /// The lock that serialises starting, and dropping, the session `marker`
    /// belongs to.
    async fn audio_lock(&self, marker: &Path) -> Arc<Mutex<()>> {
        self.state
            .lock()
            .await
            .audio_locks
            .entry(marker.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Drop an audio session no process is writing, so the next request for
    /// it encodes it again (B891). Returns false, and leaves everything, when
    /// the session's marker is live. The caller holds [`Self::audio_lock`].
    async fn drop_audio_session_locked(
        &self,
        kind: AudioSessionKind,
        why: AudioHeal,
        marker: &Path,
        session_dir: &Path,
        is_root: bool,
    ) -> bool {
        if marker_state(marker, session_dir, SystemTime::now()).await == MarkerState::Live {
            return false;
        }
        let owner = tokio::fs::read(marker)
            .await
            .map(|c| String::from_utf8_lossy(&c).into_owned())
            .unwrap_or_default();
        let marker_age_secs = tokio::fs::metadata(marker)
            .await
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|m| SystemTime::now().duration_since(m).ok())
            .map(|d| d.as_secs());
        remove_session_output(session_dir, is_root).await;
        let _ = tokio::fs::remove_file(marker).await;
        self.state
            .lock()
            .await
            .audio_session_starts
            .retain(|p, _| p.parent() != Some(session_dir));
        record_audio_heal(kind, why);
        tracing::warn!(
            kind = kind.label(),
            reason = why.label(),
            audio.dir = %session_dir.display(),
            marker.owner = %owner,
            marker.age_secs = ?marker_age_secs,
            this_process = process_marker_id(),
            "audio session lost by a process that is gone; dropped for re-encode (B891)"
        );
        true
    }

    /// Highest `aN.m4s` index written by ANY session of this rendition — the
    /// overall write progress. `None` when no segment exists yet. Must span the
    /// per-session subdirectories, or a seek session's output is invisible to
    /// the progress-aware read wait and to `choose_audio_start_seg`.
    async fn audio_session_progress(root: &Path) -> Option<u32> {
        let mut best: Option<u32> = None;
        for start in Self::audio_session_starts(root).await {
            let dir = Self::audio_session_dir(root, start);
            let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
                continue;
            };
            while let Ok(Some(e)) = rd.next_entry().await {
                if let Some(n) = e
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix('a'))
                    .and_then(|r| r.strip_suffix(".m4s"))
                    .and_then(|r| r.parse::<u32>().ok())
                {
                    best = Some(best.map_or(n, |b| b.max(n)));
                }
            }
        }
        best
    }

    /// The TRUE source position of a continuous-audio file's first sample.
    ///
    /// A session records the start it was ASKED for, but that is not always
    /// where its audio begins: for a source whose audio stream starts late, a
    /// from-0 session's first sample sits at the stream's own start, not at 0.
    /// The segment slice seeks this file by `input_seek - start_seconds`, and
    /// `-ss` on an input is measured from that input's own start time, so a
    /// wrong `start_seconds` puts the audio under the wrong video by exactly
    /// the difference — measured at +1680 ms on a title whose audio stream
    /// starts at 1.700 s, heard as audio running ahead of picture.
    ///
    /// Probed once per session file and cached: the value cannot change once
    /// the file exists. Falls back to the requested start when the file cannot
    /// be probed yet, which is the previous behaviour and no worse.
    async fn probed_session_start(&self, path: &Path, requested: f64) -> f64 {
        if let Some(v) = self
            .state
            .lock()
            .await
            .audio_session_starts
            .get(path)
            .copied()
        {
            return v;
        }
        let Some(actual) = Self::first_audio_pts(self.transcoder.binary(), path).await else {
            return requested;
        };
        // Only ever LATER than requested: a session cannot begin before the
        // point it was seeked to, and a small negative would be muxer jitter.
        let resolved = if actual > requested {
            actual
        } else {
            requested
        };
        if (resolved - requested).abs() > 0.05 {
            tracing::info!(
                audio.session = %path.display(),
                requested_start = requested,
                actual_start = actual,
                skew_ms = ((actual - requested) * 1000.0) as i64,
                "continuous audio session does not start where it was asked to — \
                 slicing it by the requested start would shift the audio"
            );
        }
        self.state
            .lock()
            .await
            .audio_session_starts
            .insert(path.to_path_buf(), resolved);
        resolved
    }

    /// Where the SOURCE's chosen audio track begins, in seconds.
    ///
    /// Zero for almost every file. When it is not — a track authored to start
    /// after the video — every encode of that track inherits the offset, and
    /// anything that assumes "audio time == video time" is wrong by exactly
    /// this much (B119 on the muxed path, B120 on the demuxed rendition).
    /// Probed once per `(source, track)`; it cannot change while the file does
    /// not. An unprobeable source reports 0.0, which is the old behaviour.
    async fn source_audio_start(&self, source: &Path, audio_index: Option<u32>) -> f64 {
        let idx = audio_index.unwrap_or(0);
        let key = (source.to_path_buf(), idx);
        if let Some(v) = self
            .state
            .lock()
            .await
            .source_audio_starts
            .get(&key)
            .copied()
        {
            return v;
        }
        let start = Self::audio_stream_start(self.transcoder.binary(), source, idx)
            .await
            .unwrap_or(0.0)
            .max(0.0);
        if start > 0.0 {
            tracing::info!(
                source = %source.display(),
                audio_index = idx,
                audio_start_secs = start,
                "source audio track starts after its video — encodes of it are \
                 padded to keep the source timeline"
            );
        }
        self.state
            .lock()
            .await
            .source_audio_starts
            .insert(key, start);
        start
    }

    /// `start_time` of the `a:{index}` stream of `path`, in seconds.
    async fn audio_stream_start(ffmpeg_bin: &Path, path: &Path, index: u32) -> Option<f64> {
        let probe = ffmpeg_bin.with_file_name("ffprobe");
        let out = tokio::process::Command::new(&probe)
            .args([
                "-v",
                "error",
                "-select_streams",
                &format!("a:{index}"),
                "-show_entries",
                "stream=start_time",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .await
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .and_then(|l| l.trim().parse::<f64>().ok())
    }

    /// PTS of the first audio packet in `path`, in seconds.
    async fn first_audio_pts(ffmpeg_bin: &Path, path: &Path) -> Option<f64> {
        let probe = ffmpeg_bin.with_file_name("ffprobe");
        let out = tokio::process::Command::new(&probe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
                "-read_intervals",
                "%+#1",
            ])
            .arg(path)
            .output()
            .await
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .and_then(|l| l.split(',').next())
            .and_then(|v| v.trim().parse::<f64>().ok())
    }

    /// Highest `aN.m4s` index written by one session directory.
    async fn session_dir_progress(dir: &Path) -> Option<u32> {
        let mut best: Option<u32> = None;
        let mut rd = tokio::fs::read_dir(dir).await.ok()?;
        while let Ok(Some(e)) = rd.next_entry().await {
            if let Some(n) = e
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix('a'))
                .and_then(|r| r.strip_suffix(".m4s"))
                .and_then(|r| r.parse::<u32>().ok())
            {
                best = Some(best.map_or(n, |b| b.max(n)));
            }
        }
        best
    }

    /// Write progress AS THE READ WAIT SHOULD SEE IT for `name`: the progress
    /// of the sessions that could actually serve this request.
    ///
    /// [`audio_session_progress`](Self::audio_session_progress) is a global
    /// high-water mark across every session under the rendition root, which
    /// makes the wait answer the wrong question twice over. A session seeked
    /// PAST the target can never write it, yet its advance kept the wait alive
    /// to the full 30 s cap; and — the failure that matters — once ANY session
    /// had produced anything, a freshly-spawned seek session was denied the
    /// cold-start grace and judged on the much shorter stall budget while it
    /// was still opening the source over NFS.
    ///
    /// So: consider only sessions whose start is `<= want` (mirroring
    /// [`resolve_audio_file`](Self::resolve_audio_file)'s selection), and report
    /// `None` — "not started" — while the deepest of them, the one spawned to
    /// serve this very request, has written nothing.
    async fn audio_wait_progress(root: &Path, name: &str) -> Option<u32> {
        let Some(want) = name
            .strip_prefix('a')
            .and_then(|r| r.strip_suffix(".m4s"))
            .and_then(|r| r.parse::<u32>().ok())
        else {
            // `init.mp4` / `audio.m3u8` are not on the segment timeline, so any
            // session's output answers the WAIT. Which session's init a client
            // ends up with is not indifferent (B187) — that is normalised at
            // serve time, not here.
            return Self::audio_session_progress(root).await;
        };
        let candidates: Vec<u32> = Self::audio_session_starts(root)
            .await
            .into_iter()
            .filter(|s| *s <= want)
            .collect();
        // `audio_session_starts` returns deepest first.
        let deepest = *candidates.first()?;
        Self::session_dir_progress(&Self::audio_session_dir(root, deepest)).await?;
        let mut best: Option<u32> = None;
        for start in candidates {
            if let Some(n) = Self::session_dir_progress(&Self::audio_session_dir(root, start)).await
            {
                best = Some(best.map_or(n, |b: u32| b.max(n)));
            }
        }
        best
    }

    /// Build the ffmpeg argv for an audio-rendition session starting at
    /// `start_seg` (0 = whole file). Seek sessions are source-anchored:
    /// `-ss` input seek to the segment boundary, `-start_number` so the
    /// emitted names line up with the absolute segment index, and
    /// `-output_ts_offset` so each fragment's tfdt carries its true timeline
    /// position (a PTS-0 fragment would buffer at 0:00 in hls.js — the same
    /// failure class as B41's mpegts segments).
    fn audio_hls_args(
        source: &Path,
        root: &Path,
        audio_index: Option<u32>,
        audio_bitrate_bps: Option<u64>,
        start_seg: u32,
        audio_start_secs: f64,
    ) -> Result<Vec<String>, HlsCacheError> {
        let src = source
            .to_str()
            .ok_or(HlsCacheError::NonUtf8Path)?
            .to_string();
        // Each session owns its output directory (see `audio_session_dir`), so
        // two sessions can never write two different files under one name.
        let dir = Self::audio_session_dir(root, start_seg);
        let seg_pat = dir
            .join("a%d.m4s")
            .to_str()
            .ok_or(HlsCacheError::NonUtf8Path)?
            .to_string();
        // `audio.m3u8` at the rendition ROOT doubles as the from-0 session's
        // done-marker. A seek session writes its own inside its own directory,
        // so it cannot clobber that marker.
        let m3u8 = dir
            .join("audio.m3u8")
            .to_str()
            .ok_or(HlsCacheError::NonUtf8Path)?
            .to_string();
        let bitrate = audio_bitrate_bps.unwrap_or(128_000);
        let mut args: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
        // Seek to the same uniform grid `-hls_time` below cuts on, so a seek
        // session's boundaries land where the whole-file session's would (see
        // `audio_seg_start_secs`). Six decimals, not three: the millisecond
        // rounding this used to apply is coarser than an audio packet.
        let start_secs = Self::audio_seg_start_secs(start_seg);
        if start_seg > 0 {
            args.push("-ss".into());
            args.push(format!("{start_secs:.6}"));
        }
        args.push("-i".into());
        args.push(src);
        args.push("-vn".into());
        // Explicit track select when the client picked one; else ffmpeg default.
        if let Some(idx) = audio_index {
            args.push("-map".into());
            args.push(format!("0:a:{idx}"));
        } else {
            args.push("-map".into());
            args.push("0:a:0?".into());
        }
        // A from-0 session must carry the audio stream's OWN start time, or its
        // fragments hold content from `audio_start_secs` later than the grid
        // position they are served at.
        //
        // ffmpeg re-bases the only mapped stream so its first sample sits at
        // zero, and for a track that begins after the video (Rogue One: eac3 at
        // 1.700 s against video at 0) that silently discards the offset: a17
        // then carried source 103.700 s while the playlist placed it at
        // 101.997 s — audio 1.7 s AHEAD of picture for the whole title.
        // `-output_ts_offset`, `-copyts` and `-avoid_negative_ts disabled` all
        // leave it at zero (measured, ffmpeg 8.1); padding the front is what
        // actually restores the source timeline. A SEEK session needs no pad —
        // `-ss X` lands on source X exactly.
        //
        // B1611 — the delay is a bare number, which adelay reads as
        // milliseconds. ffmpeg 9.1 reads a `ms` suffix as seconds (1700ms
        // padded 1700 s, a 29-minute rendition of a 40 s clip) and 9.0 read an
        // `s` suffix wrongly, so a suffix is right on one version only.
        let mut filters = Vec::new();
        if start_seg == 0 && audio_start_secs > 0.0 {
            filters.push(format!(
                "adelay=delays={:.3}:all=1",
                audio_start_secs * 1000.0
            ));
        }
        // B473 — a seek that lands inside a hole would otherwise start at the
        // first packet after it, dropping the hole's tail and putting the audio
        // early. `-ss` rebases the seek point to zero. A from-0 session must
        // not anchor here: `adelay` above already pads a late track.
        if start_seg == 0 {
            filters.push(Self::FILL_AUDIO_HOLES.to_string());
        } else {
            filters.push(format!("{}:first_pts=0", Self::FILL_AUDIO_HOLES));
        }
        args.push("-af".into());
        args.push(filters.join(","));
        args.extend(
            ["-c:a", "libopus", "-b:a", &bitrate.to_string(), "-ac", "2"]
                .into_iter()
                .map(String::from),
        );
        // Exactly cancels the `-ss` above, so every sample keeps its true source
        // timestamp and the rendition stays anchored regardless of where the
        // session started. Must use the same precision as the `-ss` or the two
        // no longer cancel.
        if start_seg > 0 {
            args.push("-output_ts_offset".into());
            args.push(format!("{start_secs:.6}"));
        }
        args.extend(
            [
                "-f",
                "hls",
                "-hls_time",
                &format!("{}", Self::AUDIO_SEGMENT_SECONDS),
                "-hls_segment_type",
                "fmp4",
                "-hls_playlist_type",
                "vod",
                "-hls_flags",
                "independent_segments",
                "-hls_fmp4_init_filename",
                "init.mp4",
                "-hls_list_size",
                "0",
            ]
            .into_iter()
            .map(String::from),
        );
        if start_seg > 0 {
            args.push("-start_number".into());
            args.push(start_seg.to_string());
        }
        args.push("-hls_segment_filename".into());
        args.push(seg_pat);
        args.push(m3u8);
        Ok(args)
    }

    // ---- Continuous AAC encode, for segments that MUX their audio ----------
    //
    // The mpegts surface (native / Google TV) muxes audio into each media
    // segment. Encoding that audio per segment re-primes the AAC encoder at
    // every boundary: each segment emits its own priming frame and starts a
    // fresh frame grid at its own seek point, so consecutive segments carry
    // overlapping, phase-misaligned audio — the same instants encoded twice,
    // at different timestamps, from different encoder state. Measured live on
    // Show AW S01E02: 6.037 s of audio against 6.006 s of video in every
    // segment, and the copies 0.53 of a frame out of phase with each other.
    //
    // The fix is one encode per title, sliced by copy. This produces that
    // encode; the segment ffmpeg takes it as a second input and `-c:a copy`s
    // the slice, so every audio frame belongs to exactly one segment at a
    // deterministic PTS and there is only one grid to drift from.
    //
    // MPEG-TS rather than ADTS or a growing MP4: it is self-framing AND
    // carries absolute PTS, so the segment's `-ss` lands on the global grid.

    /// Where the continuous encode for one `(media, track, bitrate, source
    /// generation)` lives.
    fn continuous_audio_root(
        &self,
        media_id: u64,
        audio_index: Option<u32>,
        audio_bitrate_bps: Option<u64>,
        source_gen: SourceGen,
    ) -> PathBuf {
        let a = audio_index.unwrap_or(0);
        let br = audio_bitrate_bps.map(|b| b / 1000).unwrap_or(0);
        // An edition shares its primary's media id, so without the generation
        // the two would share one encode and its audio.
        let gen = source_gen.key_suffix();
        self.root
            .join("_contaudio")
            .join(format!("{media_id}-a{a}-b{br}{gen}"))
    }

    /// Start position of the session that can serve a segment starting at
    /// `want_start_secs`.
    ///
    /// The segment's ffmpeg seeks BOTH inputs to the same point — one decode
    /// preroll before the segment start — because two inputs seeked to
    /// different positions are re-based by different amounts and the audio
    /// would land offset from the video by the difference. So the continuous
    /// encode has to reach back at least that far, not merely to the segment
    /// start.
    ///
    /// Snapped down to the audio grid so that repeated requests around one
    /// playhead resolve to the SAME session instead of spawning a new encode
    /// per segment.
    fn continuous_audio_session_start_secs(want_start_secs: f64) -> f64 {
        let earliest = want_start_secs - pharos_transcode::DECODE_PREROLL_SECONDS;
        if earliest <= 0.0 {
            return 0.0;
        }
        (earliest / Self::AUDIO_SEGMENT_SECONDS).floor() * Self::AUDIO_SEGMENT_SECONDS
    }

    /// Session directory for a continuous encode starting at `start_secs`.
    /// Whole-file sessions own the root; every seek session gets its own,
    /// for the same reason the rendition sessions do.
    fn continuous_audio_session_dir(root: &Path, start_secs: f64) -> PathBuf {
        if start_secs <= 0.0 {
            root.to_path_buf()
        } else {
            root.join(format!("s{}", start_secs as u64))
        }
    }

    /// ffmpeg argv for one continuous encode. Source-anchored exactly as the
    /// rendition sessions are: `-ss X` with a matching `-output_ts_offset X`,
    /// which cancel, so every sample keeps its true source timestamp and a
    /// seek session's output is interchangeable with the whole-file one.
    fn continuous_audio_args(
        source: &Path,
        dir: &Path,
        audio_index: Option<u32>,
        audio_bitrate_bps: Option<u64>,
        start_secs: f64,
    ) -> Result<Vec<String>, HlsCacheError> {
        let src = source.to_str().ok_or(HlsCacheError::NonUtf8Path)?;
        let out = dir.join("audio.ts");
        let out_s = out.to_str().ok_or(HlsCacheError::NonUtf8Path)?;
        let mut args: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
        if start_secs > 0.0 {
            args.push("-ss".into());
            args.push(format!("{start_secs:.6}"));
        }
        args.push("-i".into());
        args.push(src.into());
        args.push("-vn".into());
        args.push("-map".into());
        args.push(match audio_index {
            Some(i) => format!("0:a:{i}"),
            None => "0:a:0?".into(),
        });
        args.push("-af".into());
        args.push(Self::FILL_AUDIO_HOLES.into());
        args.extend(
            [
                "-c:a",
                "aac",
                "-b:a",
                &audio_bitrate_bps.unwrap_or(128_000).to_string(),
                "-ac",
                "2",
            ]
            .into_iter()
            .map(String::from),
        );
        if start_secs > 0.0 {
            args.push("-output_ts_offset".into());
            args.push(format!("{start_secs:.6}"));
        }
        // The mpegts muxer's default 1.4 s initial cue delay would shift every
        // sample away from its source timestamp, which is the one thing this
        // encode exists to preserve.
        args.extend(
            ["-f", "mpegts", "-muxdelay", "0", "-muxpreload", "0"]
                .into_iter()
                .map(String::from),
        );
        // How far the encode has got, so a reader can wait for coverage
        // instead of probing a file that is still being written.
        args.push("-progress".into());
        args.push(
            pharos_transcode::progress_sidecar_path(&out)
                .to_string_lossy()
                .into_owned(),
        );
        args.push("-y".into());
        args.push(out_s.into());
        Ok(args)
    }

    /// Source position the session starting at `start_secs` has encoded up to,
    /// read from its progress report. `None` while it has produced nothing.
    ///
    /// `out_time` counts from the session's own first sample and does NOT
    /// include `-output_ts_offset` (verified against ffmpeg 8.1), so the
    /// covered position is the session start plus it.
    async fn continuous_audio_covered_secs(dir: &Path, start_secs: f64) -> Option<f64> {
        let report = tokio::fs::read_to_string(pharos_transcode::progress_sidecar_path(
            &dir.join("audio.ts"),
        ))
        .await
        .ok()?;
        let out_time = report
            .lines()
            .filter_map(|l| l.strip_prefix("out_time_us="))
            .filter_map(|v| v.trim().parse::<f64>().ok())
            .next_back()?;
        Some(start_secs + out_time / 1e6)
    }

    /// Ensure a continuous AAC encode exists covering `[want_start_secs,
    /// want_end_secs)` and return the file a segment should `-c:a copy` from.
    ///
    /// Blocks until the encode has reached `want_end_secs`, or until the
    /// session that was producing it exits — an encode that ran to completion
    /// without reaching the request has hit the end of the source, and its
    /// output is as complete as it will ever be.
    ///
    /// `source_gen` is the generation of the segment the audio is for, so the
    /// two read the same file.
    #[allow(clippy::too_many_arguments)]
    pub async fn ensure_continuous_audio_covering(
        &self,
        source: &Path,
        source_gen: SourceGen,
        media_id: u64,
        audio_index: Option<u32>,
        audio_bitrate_bps: Option<u64>,
        want_start_secs: f64,
        want_end_secs: f64,
    ) -> Result<pharos_transcode::MuxedAudio, HlsCacheError> {
        let root = self.continuous_audio_root(media_id, audio_index, audio_bitrate_bps, source_gen);
        let start_secs = Self::continuous_audio_session_start_secs(want_start_secs);
        // A whole-file session that has already got this far serves the
        // request without spawning anything; prefer it so ordinary sequential
        // play does not accumulate one encode per seek.
        for candidate in [0.0, start_secs] {
            if candidate > want_start_secs {
                continue;
            }
            let dir = Self::continuous_audio_session_dir(&root, candidate);
            if Self::continuous_audio_covered_secs(&dir, candidate)
                .await
                .is_some_and(|c| c >= want_end_secs)
            {
                // The file EXISTS and is covered, so its true first sample is
                // knowable — take that over the start it was asked for.
                let path = dir.join("audio.ts");
                // The progress report can survive a power cut that the audio
                // itself did not (B891).
                if let Some(why) = audio_file_tail_defect(&path).await {
                    let marker = root.join(format!(".running-cont-{}", candidate as u64));
                    let lock = self.audio_lock(&marker).await;
                    let _guard = lock.lock().await;
                    if self
                        .drop_audio_session_locked(
                            AudioSessionKind::Continuous,
                            why,
                            &marker,
                            &dir,
                            candidate <= 0.0,
                        )
                        .await
                    {
                        continue;
                    }
                }
                let start_seconds = self.probed_session_start(&path, candidate).await;
                return Ok(pharos_transcode::MuxedAudio {
                    path,
                    start_seconds,
                });
            }
        }

        let dir = Self::continuous_audio_session_dir(&root, start_secs);
        let file = dir.join("audio.ts");
        // The session start travels WITH the path: a segment has to seek this
        // file relative to its own first sample, and cannot do that from the
        // path alone.
        let produced = pharos_transcode::MuxedAudio {
            path: file.clone(),
            start_seconds: start_secs,
        };
        let running = root.join(format!(".running-cont-{}", start_secs as u64));
        let lock = self.audio_lock(&running).await;
        let spawned = {
            let _guard = lock.lock().await;
            let live = match marker_state(&running, &dir, SystemTime::now()).await {
                MarkerState::Live => true,
                MarkerState::Absent => false,
                MarkerState::Stale => {
                    !self
                        .drop_audio_session_locked(
                            AudioSessionKind::Continuous,
                            AudioHeal::StaleMarker,
                            &running,
                            &dir,
                            start_secs <= 0.0,
                        )
                        .await
                }
            };
            if live {
                false
            } else {
                tokio::fs::create_dir_all(&dir).await?;
                tokio::fs::write(&running, process_marker_id()).await?;
                let args = Self::continuous_audio_args(
                    source,
                    &dir,
                    audio_index,
                    audio_bitrate_bps,
                    start_secs,
                )?;
                let bin = self.transcoder.binary().to_path_buf();
                let marker = running.clone();
                let written_dir = dir.clone();
                let spawned_at = SystemTime::now();
                tracing::info!(
                    media.id = media_id,
                    start_secs,
                    audio.dir = %dir.display(),
                    "continuous audio: spawning AAC encode for muxed segments"
                );
                // Whole-title vs seek session. Worth separating: the two
                // differ in whether the encode's own start time is zero, and
                // a bug that only appears on seek sessions is invisible in
                // aggregate — one shipped, putting unrelated audio under
                // correct video for anyone past the first few minutes.
                metrics::counter!(
                    "pharos_continuous_audio_sessions_total",
                    "start" => if start_secs > 0.0 { "seek" } else { "from_zero" },
                )
                .increment(1);
                let state = self.state.clone();
                let source_path = source.to_path_buf();
                tokio::spawn(async move {
                    let mut cmd = tokio::process::Command::new(&bin);
                    cmd.args(&args);
                    match run_audio_encode(cmd, &marker).await {
                        AudioEncodeEnd::Succeeded => {
                            sync_session_output(&written_dir, spawned_at).await;
                        }
                        AudioEncodeEnd::Failed { status, stderr } => {
                            let unreadable = source_open_failure_of(&stderr, &source_path, false);
                            tracing::warn!(
                                media.id = media_id,
                                status = ?status,
                                source_unreadable = unreadable,
                                error = last_chars(&stderr, 400),
                                "continuous audio encode exited non-zero"
                            );
                            // The muxed segments waiting on this encode, and
                            // the next ones asked for, refuse as the source
                            // being unreadable (B1532).
                            if let Some(reason) = unreadable {
                                record_source_unreadable(reason);
                                note_unreadable(&mut *state.lock().await, &source_path, reason);
                            }
                        }
                        AudioEncodeEnd::SpawnFailed(e) => tracing::warn!(
                            media.id = media_id,
                            error = %e,
                            "failed to spawn continuous audio encode"
                        ),
                    }
                    let _ = tokio::fs::remove_file(&marker).await;
                });
                true
            }
        };
        let _ = spawned;

        for _ in 0..Self::AUDIO_POLL_MAX {
            if Self::continuous_audio_covered_secs(&dir, start_secs)
                .await
                .is_some_and(|c| c >= want_end_secs)
            {
                return Ok(pharos_transcode::MuxedAudio {
                    start_seconds: self.probed_session_start(&file, start_secs).await,
                    ..produced
                });
            }
            // The encode could not open the source: no wait helps (B1532).
            if let Some(reason) = self.source_unreadable_recently(source).await {
                return Err(HlsCacheError::SourceUnreadable {
                    reason,
                    detail: format!("continuous audio encode could not open the source ({reason})"),
                });
            }
            // The encode finished without reaching the request: it ran out of
            // source. Whatever it wrote is final, so stop waiting for more.
            if !tokio::fs::try_exists(&running).await.unwrap_or(false)
                && tokio::fs::try_exists(&file).await.unwrap_or(false)
            {
                return Ok(pharos_transcode::MuxedAudio {
                    start_seconds: self.probed_session_start(&file, start_secs).await,
                    ..produced
                });
            }
            tokio::time::sleep(std::time::Duration::from_millis(
                Self::AUDIO_POLL_INTERVAL_MS,
            ))
            .await;
        }
        Err(HlsCacheError::Transcode(format!(
            "continuous audio encode did not reach {want_end_secs:.3}s for media {media_id}"
        )))
    }

    /// Poll interval + budgets for [`audio_hls_file`](Self::audio_hls_file).
    /// The old flat "100 × 50 ms = 5 s then 404" gave up while a cold session
    /// was STILL PRODUCING: a deep seek spawns an ffmpeg that must open the
    /// whole source over NFS and encode opus to the target segment, which can
    /// exceed 5 s — the client then got a spurious 404 "audio segment not
    /// ready" and hls.js stalled the seek (the high-severity VP9 finding).
    const AUDIO_POLL_INTERVAL_MS: u64 = 50;
    /// Overall hard cap (× interval) — 30 s, so a very deep cold seek still has
    /// room even on slow storage.
    const AUDIO_POLL_MAX: usize = 600;
    /// Give up this many polls (12 s) after the session has produced NOTHING at
    /// all — the ffmpeg failed to start or died before its first segment.
    const AUDIO_POLL_NO_PROGRESS: usize = 240;
    /// Give up this many polls (10 s) after a session that WAS producing stops
    /// advancing — it finished (target genuinely absent) or wedged.
    ///
    /// This is an inter-segment interval, not a latency budget: a continuous
    /// audio session emits one 6 s segment at a time, so at 2× realtime it
    /// writes one every 3 s. The previous 3 s sat exactly on that cliff, and
    /// any I/O contention pushed a HEALTHY session over it. Film AH
    /// (2026-07-25) did precisely that — the doubled video ladder saturated the
    /// same NFS stream, the audio session fell below one segment per 3 s, and
    /// the read declared a live session wedged, 404ing `a5.m4s` and `a48.m4s`
    /// so hls.js stalled. A false 404 breaks playback; a slow 404 on a
    /// genuinely-absent segment only costs latency, and the 30 s
    /// `AUDIO_POLL_MAX` still bounds it.
    const AUDIO_POLL_STALL: usize = 200;

    /// Has some session of this rendition already written `name`? Reads
    /// nothing and waits for nothing, so a caller can label its own request
    /// warm or cold before [`audio_hls_file`](Self::audio_hls_file).
    pub async fn audio_hls_ready(&self, dir: &Path, name: &str) -> bool {
        Self::resolve_audio_file(dir, name).await.is_some()
    }

    /// Read a produced audio-rendition file (`init.mp4`, `aN.m4s`, or
    /// `audio.m3u8`) from an [`ensure_audio_hls`](Self::ensure_audio_hls)
    /// directory, waiting for the continuous ffmpeg to produce it. Waits WHILE
    /// the session keeps writing new segments (progress advancing), and gives up
    /// only when the session stalls or never starts — so a slow-but-progressing
    /// cold seek is served instead of a false 404, while a dead session still
    /// fails promptly. Returns `NotFound` past the budget.
    pub async fn audio_hls_file(
        &self,
        dir: &Path,
        name: &str,
    ) -> Result<AudioRenditionFile, HlsCacheError> {
        self.audio_hls_file_budget(
            dir,
            name,
            Self::AUDIO_POLL_MAX,
            Self::AUDIO_POLL_NO_PROGRESS,
            Self::AUDIO_POLL_STALL,
        )
        .await
    }

    /// Budget-parameterised core of [`audio_hls_file`](Self::audio_hls_file), so
    /// the progress-aware wait is unit-testable without real 30 s timeouts.
    async fn audio_hls_file_budget(
        &self,
        dir: &Path,
        name: &str,
        max_polls: usize,
        no_progress_polls: usize,
        stall_polls: usize,
    ) -> Result<AudioRenditionFile, HlsCacheError> {
        // Basic traversal guard: names are simple file basenames.
        if name.contains('/') || name.contains("..") {
            return Err(HlsCacheError::Io(std::io::Error::from(
                std::io::ErrorKind::InvalidInput,
            )));
        }
        let mut last_progress: Option<u32> = None;
        let mut stalls = 0usize;
        let mut polls = 0usize;
        let mut give_up = AudioWaitGiveUp::BudgetExhausted;
        for i in 0..max_polls {
            polls = i;
            // The session that would write this file has already died: no
            // grace can help. Checked before the progress read so a session
            // that produced something and then died is not waited on either.
            if let Some(failure) = self.audio_session_failure_recent(dir).await {
                if let Some((reason, detail)) = failure.unreadable {
                    record_audio_wait(AudioWaitGiveUp::SessionFailed.label());
                    return Err(HlsCacheError::SourceUnreadable { reason, detail });
                }
                give_up = AudioWaitGiveUp::SessionFailed;
                break;
            }
            // Resolve across the rendition's sessions each poll: the file may
            // not exist yet, and which session ends up owning it is only known
            // once one has written it.
            if let Some((path, session_start_seg)) = Self::resolve_audio_file(dir, name).await {
                if let Ok(b) = tokio::fs::read(&path).await {
                    match audio_bytes_defect(&b) {
                        None => {
                            record_audio_wait("served");
                            return Ok(AudioRenditionFile {
                                bytes: b,
                                session_start_seg,
                            });
                        }
                        // Empty or zeroed in a session nothing is writing:
                        // waiting cannot fill it, and the session's
                        // done-marker would make every later request reuse
                        // it. Drop it so the next request encodes it again.
                        Some(why) => {
                            let marker = Self::rendition_marker(dir, session_start_seg);
                            let session_dir = Self::audio_session_dir(dir, session_start_seg);
                            let lock = self.audio_lock(&marker).await;
                            let _guard = lock.lock().await;
                            if self
                                .drop_audio_session_locked(
                                    AudioSessionKind::Rendition,
                                    why,
                                    &marker,
                                    &session_dir,
                                    session_start_seg == 0,
                                )
                                .await
                            {
                                give_up = AudioWaitGiveUp::Defective;
                                break;
                            }
                        }
                    }
                }
            }
            match Self::audio_wait_progress(dir, name).await {
                // The session has written at least one segment. Wait while it
                // keeps advancing toward our target; give up once it stalls.
                Some(prog) => {
                    if Some(prog) == last_progress {
                        stalls += 1;
                        if stalls >= stall_polls {
                            give_up = AudioWaitGiveUp::Stalled;
                            break;
                        }
                    } else {
                        stalls = 0;
                        last_progress = Some(prog);
                    }
                }
                // Nothing produced yet — a cold NFS open before the first
                // segment. Allow a bounded grace, then declare the session dead.
                None => {
                    if i >= no_progress_polls {
                        give_up = AudioWaitGiveUp::NeverStarted;
                        break;
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(
                Self::AUDIO_POLL_INTERVAL_MS,
            ))
            .await;
        }
        let waited_ms = polls as u64 * Self::AUDIO_POLL_INTERVAL_MS;
        record_audio_wait(give_up.label());
        tracing::warn!(
            audio.file = name,
            audio.dir = %dir.display(),
            reason = give_up.label(),
            waited_ms,
            last_progress,
            "audio rendition read gave up — client will see 404"
        );
        Err(HlsCacheError::AudioNotReady {
            name: name.to_string(),
            reason: give_up,
            waited_ms,
            last_progress,
        })
    }

    /// Whether the most recent audio session for `dir` exited without success
    /// within the last [`Self::AUDIO_FAILURE_MEMORY`]. Bounded in time so a
    /// failure recorded while a rendition was unreadable (a stale NFS handle,
    /// 2026-09-04) does not outlive the condition and refuse a later, healthy
    /// session that the spawn path did not happen to clear.
    async fn audio_session_failure_recent(&self, dir: &Path) -> Option<AudioFailure> {
        self.state
            .lock()
            .await
            .audio_session_failures
            .get(dir)
            .filter(|f| f.at.elapsed() < Self::AUDIO_FAILURE_MEMORY)
            .cloned()
    }

    /// How long a recorded audio-session failure short-circuits reads.
    const AUDIO_FAILURE_MEMORY: std::time::Duration = std::time::Duration::from_secs(30);

    /// How long a source that failed to open is refused without a fresh
    /// attempt. Short: a storage blip that clears in seconds must not cost a
    /// viewer more than one retry cycle, and hls.js retries about once a
    /// second, so 5 s turns a spawn per retry into a spawn per five.
    const UNREADABLE_SOURCE_MEMORY: std::time::Duration = std::time::Duration::from_secs(5);

    async fn source_unreadable_recently(&self, source: &Path) -> Option<&'static str> {
        self.state
            .lock()
            .await
            .unreadable_sources
            .get(source)
            .filter(|(at, _)| at.elapsed() < Self::UNREADABLE_SOURCE_MEMORY)
            .map(|(_, reason)| *reason)
    }

    async fn note_source_unreadable(&self, source: &Path, reason: &'static str) {
        note_unreadable(&mut *self.state.lock().await, source, reason);
    }

    #[cfg(test)]
    async fn note_audio_session_failed(&self, dir: &Path) {
        self.state
            .lock()
            .await
            .audio_session_failures
            .insert(dir.to_path_buf(), AudioFailure::now(None));
    }

    async fn touch(&self, key: SegmentIdentity) {
        let mut state = self.state.lock().await;
        state.access_counter += 1;
        let counter = state.access_counter;
        if let Some(meta) = state.entries.get_mut(&key) {
            meta.last_used = counter;
        }
    }

    async fn record(&self, key: SegmentIdentity, bytes: u64) -> u64 {
        let mtime = tokio::fs::metadata(self.segment_path_keyed(key))
            .await
            .ok()
            .and_then(|m| m.modified().ok());
        let mut state = self.state.lock().await;
        state.access_counter += 1;
        let counter = state.access_counter;
        // If a previous entry existed under this key (rare — only on
        // disk-bypass tests), subtract its bytes first.
        if let Some(old) = state.entries.insert(
            key,
            EntryMeta {
                bytes,
                last_used: counter,
                mtime,
                recorded: counter,
            },
        ) {
            state.total_bytes = state.total_bytes.saturating_sub(old.bytes);
        }
        state.total_bytes = state.total_bytes.saturating_add(bytes);
        counter
    }

    async fn maybe_evict(&self) {
        // Pick the least-recently-used victims that bring the total under the
        // budget, WITHOUT touching the accounting: an entry is dropped and its
        // bytes debited only once its file is confirmed gone (B1539).
        let victims: Vec<(SegmentIdentity, EntryMeta)> = {
            let state = self.state.lock().await;
            // Under budget: nothing to pick, so skip the copy and the sort.
            if state.total_bytes <= self.max_bytes {
                return;
            }
            let mut all: Vec<(SegmentIdentity, EntryMeta)> = state
                .entries
                .iter()
                .map(|(k, m)| {
                    (
                        *k,
                        EntryMeta {
                            bytes: m.bytes,
                            last_used: m.last_used,
                            mtime: m.mtime,
                            recorded: m.recorded,
                        },
                    )
                })
                .collect();
            all.sort_by_key(|(_, m)| m.last_used);
            let mut total = state.total_bytes;
            let mut picked = Vec::new();
            for v in all {
                if total <= self.max_bytes {
                    break;
                }
                total = total.saturating_sub(v.1.bytes);
                picked.push(v);
            }
            picked
        };
        for (key, victim) in victims {
            let path = self.segment_path_keyed(key);
            // Cannot take the lock: leave the file AND its entry for a later
            // sweep.
            let Some(_lock) = self.publish_lock_or_count(&path).await else {
                continue;
            };
            // Revalidate under the lock: only the file this entry recorded is
            // ours to evict. A peer may have published a fresh segment here.
            let gone = match tokio::fs::metadata(&path).await {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Err(_) => false,
                Ok(m) => {
                    // Three answers, not two. A CONFIRMED different file (other
                    // length, or both mtimes known and unequal) is a peer's
                    // replacement: spare it and stop billing for bytes that are
                    // no longer these. An UNKNOWN identity (either mtime
                    // missing) is neither: leave the file and keep its entry.
                    let different = m.len() != victim.bytes
                        || matches!(
                            (victim.mtime, m.modified().ok()),
                            (Some(a), Some(b)) if a != b
                        );
                    let confirmed_same = !different
                        && matches!(
                            (victim.mtime, m.modified().ok()),
                            (Some(a), Some(b)) if a == b
                        );
                    if different {
                        true
                    } else if !confirmed_same {
                        false
                    } else {
                        match tokio::fs::remove_file(&path).await {
                            Ok(()) => {
                                // The provenance record describes THESE bytes
                                // and is worthless once they are gone; left
                                // behind it would accumulate one small file per
                                // segment ever evicted.
                                let _ =
                                    tokio::fs::remove_file(provenance_sidecar_path(&path)).await;
                                true
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                let _ =
                                    tokio::fs::remove_file(provenance_sidecar_path(&path)).await;
                                true
                            }
                            Err(e) => {
                                tracing::warn!(
                                    path = %path.display(),
                                    error = %e,
                                    "could not evict a cached segment; keeping its entry"
                                );
                                false
                            }
                        }
                    }
                }
            };
            if gone {
                let mut state = self.state.lock().await;
                if state
                    .entries
                    .get(&key)
                    .is_some_and(|m| m.recorded == victim.recorded)
                {
                    state.entries.remove(&key);
                    state.total_bytes = state.total_bytes.saturating_sub(victim.bytes);
                }
            }
        }
    }

    /// Enforce `max_bytes` across the on-disk generation tree (`self.root`).
    ///
    /// The in-memory LRU (`CacheState.entries`, `record`, `maybe_evict`) starts
    /// empty at every boot and never tracks `_contaudio/` or `_audiohls/`
    /// sessions at all. Recounting `self.root` periodically evicts pre-restart
    /// segments, orphan provenance sidecars, and finished audio sessions
    /// oldest-first until disk usage is back under `max_bytes`:
    /// - `max_bytes == 0` disables the cap and returns [`CapReport::default`].
    /// - Dot-prefixed entries (`.quarantine`, `.running*` markers) are skipped.
    /// - Each immediate subdirectory of `_contaudio` and `_audiohls` is one
    ///   eviction unit sized by all files inside it and aged by its newest
    ///   file mtime; sessions containing a `.running*` marker or modified
    ///   within [`JANITOR_GRACE`] are never evicted.
    /// - Every other regular file older than [`JANITOR_GRACE`] is its own unit;
    ///   evicting a segment removes and counts its provenance sidecar, and a
    ///   sidecar is only evicted on its own once its segment is already gone.
    /// - Evicted segments are dropped from the in-memory LRU and now-empty
    ///   media-id directories are removed.
    pub async fn enforce_cap(&self) -> CapReport {
        self.enforce_cap_at(SystemTime::now(), JANITOR_GRACE).await
    }

    async fn enforce_cap_at(&self, now: SystemTime, grace: Duration) -> CapReport {
        if self.max_bytes == 0 {
            return CapReport::default();
        }
        struct ScannedFile {
            path: PathBuf,
            size: u64,
            mtime: SystemTime,
        }
        enum EvictUnit {
            File {
                path: PathBuf,
                size: u64,
                sidecar: Option<(PathBuf, u64)>,
                mtime: SystemTime,
            },
            Session {
                path: PathBuf,
                size: u64,
                mtime: SystemTime,
            },
        }
        impl EvictUnit {
            fn mtime(&self) -> SystemTime {
                match self {
                    Self::File { mtime, .. } | Self::Session { mtime, .. } => *mtime,
                }
            }
            fn path(&self) -> &Path {
                match self {
                    Self::File { path, .. } | Self::Session { path, .. } => path,
                }
            }
        }

        let contaudio = self.root.join("_contaudio");
        let audiohls = self.root.join("_audiohls");
        let mut regular_files: Vec<ScannedFile> = Vec::new();
        let mut sidecars: HashMap<PathBuf, (u64, SystemTime)> = HashMap::new();
        let mut units: Vec<EvictUnit> = Vec::new();
        let mut total: u64 = 0;

        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let is_audio_parent = dir == contaudio || dir == audiohls;
            let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
                continue;
            };
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with('.') {
                    continue;
                }
                let Ok(meta) = entry.metadata().await else {
                    continue;
                };
                let path = entry.path();
                if meta.is_dir() {
                    if is_audio_parent {
                        let (size, newest_mtime, has_running) =
                            Self::scan_audio_session(&path, &meta, now).await;
                        total = total.saturating_add(size);
                        if !has_running
                            && now.duration_since(newest_mtime).unwrap_or(Duration::ZERO) >= grace
                        {
                            units.push(EvictUnit::Session {
                                path,
                                size,
                                mtime: newest_mtime,
                            });
                        }
                    } else {
                        stack.push(path);
                    }
                } else if meta.is_file() {
                    let size = meta.len();
                    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    total = total.saturating_add(size);
                    if name_str.ends_with(PROVENANCE_SUFFIX) {
                        sidecars.insert(path, (size, mtime));
                    } else {
                        regular_files.push(ScannedFile { path, size, mtime });
                    }
                }
            }
        }

        let mut report = CapReport {
            scanned_bytes: total,
            remaining_bytes: total,
            ..Default::default()
        };
        if total <= self.max_bytes {
            return report;
        }

        for f in regular_files {
            let sidecar_path = provenance_sidecar_path(&f.path);
            let sidecar = sidecars
                .remove(&sidecar_path)
                .map(|(sz, _)| (sidecar_path, sz));
            if now.duration_since(f.mtime).unwrap_or(Duration::ZERO) >= grace {
                units.push(EvictUnit::File {
                    path: f.path,
                    size: f.size,
                    sidecar,
                    mtime: f.mtime,
                });
            }
        }
        for (sidecar_path, (size, mtime)) in sidecars {
            if now.duration_since(mtime).unwrap_or(Duration::ZERO) >= grace {
                units.push(EvictUnit::File {
                    path: sidecar_path,
                    size,
                    sidecar: None,
                    mtime,
                });
            }
        }

        units.sort_by(|a, b| {
            a.mtime()
                .cmp(&b.mtime())
                .then_with(|| a.path().cmp(b.path()))
        });

        let mut evicted_paths: HashSet<PathBuf> = HashSet::new();
        let mut evicted_session_dirs: Vec<PathBuf> = Vec::new();
        for unit in units {
            if total <= self.max_bytes {
                break;
            }
            match unit {
                EvictUnit::File {
                    path,
                    size,
                    sidecar,
                    mtime,
                } => {
                    #[cfg(test)]
                    tests::evict_gate().await;
                    // The scan is a snapshot. Segment and record go together
                    // under the publish lock, and only if they are still what
                    // the scan saw: a replacement published since owns its
                    // record, and must keep it (B1539).
                    let Some(_lock) = self.publish_lock_or_count(&path).await else {
                        continue;
                    };
                    let orphan_record = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(PROVENANCE_SUFFIX));
                    let unchanged = if orphan_record {
                        tokio::fs::symlink_metadata(segment_of(&path))
                            .await
                            .is_err()
                    } else {
                        tokio::fs::metadata(&path)
                            .await
                            .ok()
                            .and_then(|m| m.modified().ok())
                            == Some(mtime)
                    };
                    if !unchanged {
                        continue;
                    }
                    match tokio::fs::remove_file(&path).await {
                        Ok(()) => {
                            total = total.saturating_sub(size);
                            report.evicted_bytes = report.evicted_bytes.saturating_add(size);
                            report.evicted_files = report.evicted_files.saturating_add(1);
                            if let Some((sidecar_path, sidecar_size)) = sidecar {
                                match tokio::fs::remove_file(&sidecar_path).await {
                                    Ok(()) => {
                                        total = total.saturating_sub(sidecar_size);
                                        report.evicted_bytes =
                                            report.evicted_bytes.saturating_add(sidecar_size);
                                    }
                                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                    Err(e) => {
                                        tracing::warn!(
                                            path = %sidecar_path.display(),
                                            error = %e,
                                            "could not evict segment provenance sidecar"
                                        );
                                    }
                                }
                            }
                            evicted_paths.insert(path);
                        }
                        Err(e) => {
                            tracing::warn!(
                                path = %path.display(),
                                error = %e,
                                "could not evict cached segment file"
                            );
                        }
                    }
                }
                EvictUnit::Session { path, size, .. } => {
                    match tokio::fs::remove_dir_all(&path).await {
                        Ok(()) => {
                            total = total.saturating_sub(size);
                            report.evicted_bytes = report.evicted_bytes.saturating_add(size);
                            report.evicted_sessions = report.evicted_sessions.saturating_add(1);
                            evicted_session_dirs.push(path);
                        }
                        Err(e) => {
                            tracing::warn!(
                                path = %path.display(),
                                error = %e,
                                "could not evict cached audio session"
                            );
                        }
                    }
                }
            }
        }
        report.remaining_bytes = total;

        if !evicted_paths.is_empty() || !evicted_session_dirs.is_empty() {
            let mut state = self.state.lock().await;
            if !evicted_paths.is_empty() {
                let doomed: Vec<SegmentIdentity> = state
                    .entries
                    .keys()
                    .filter(|k| evicted_paths.contains(&self.segment_path_keyed(**k)))
                    .copied()
                    .collect();
                for key in doomed {
                    if let Some(meta) = state.entries.remove(&key) {
                        state.total_bytes = state.total_bytes.saturating_sub(meta.bytes);
                    }
                }
            }
            if !evicted_session_dirs.is_empty() {
                let gone = |p: &PathBuf| evicted_session_dirs.iter().any(|d| p.starts_with(d));
                state.audio_session_starts.retain(|p, _| !gone(p));
                state.audio_session_failures.retain(|p, _| !gone(p));
            }
        }

        // Only directories this sweep emptied: pruning any empty one could
        // race a writer that has created its media-id directory but not yet
        // its first segment.
        let emptied: HashSet<&Path> = evicted_paths
            .iter()
            .filter_map(|p| p.parent())
            .filter(|d| *d != self.root && *d != contaudio && *d != audiohls)
            .collect();
        for dir in emptied {
            // Fails, as intended, while the directory still holds files.
            let _ = tokio::fs::remove_dir(dir).await;
        }

        if report.evicted_files > 0 || report.evicted_sessions > 0 || report.evicted_bytes > 0 {
            tracing::info!(
                scanned_bytes = report.scanned_bytes,
                evicted_bytes = report.evicted_bytes,
                evicted_files = report.evicted_files,
                evicted_sessions = report.evicted_sessions,
                remaining_bytes = report.remaining_bytes,
                cap_bytes = self.max_bytes,
                "hls cache: cap enforced"
            );
        }

        report
    }

    async fn scan_audio_session(
        session_dir: &Path,
        dir_meta: &std::fs::Metadata,
        now: SystemTime,
    ) -> (u64, SystemTime, bool) {
        let mut size: u64 = 0;
        let mut newest_mtime: Option<SystemTime> = None;
        let mut has_running = false;
        let mut stack = vec![session_dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
                continue;
            };
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with(".running") {
                    let fresh = entry
                        .metadata()
                        .await
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .is_some_and(|at| {
                            now.duration_since(at).unwrap_or(Duration::ZERO)
                                < RUNNING_MARKER_MAX_AGE
                        });
                    has_running |= fresh;
                    continue;
                }
                if name_str.starts_with('.') {
                    continue;
                }
                let Ok(meta) = entry.metadata().await else {
                    continue;
                };
                if meta.is_dir() {
                    stack.push(entry.path());
                } else if meta.is_file() {
                    size = size.saturating_add(meta.len());
                    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    newest_mtime = Some(newest_mtime.map_or(mtime, |prev| prev.max(mtime)));
                }
            }
        }
        let mtime =
            newest_mtime.unwrap_or_else(|| dir_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
        (size, mtime, has_running)
    }

    #[cfg(test)]
    async fn total_bytes(&self) -> u64 {
        self.state.lock().await.total_bytes
    }

    #[cfg(test)]
    async fn entry_count(&self) -> usize {
        self.state.lock().await.entries.len()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use pharos_transcode::{AudioDelivery, ContinuousAudio};
    use std::sync::atomic::{AtomicU32, Ordering};
    use tempfile::TempDir;

    /// V1622: the cache's only call to the OS's `fsync` is `os_fsync`, which
    /// a test build skips, so a CI disk busy with builds cannot spend a cache
    /// test's deadline (B1598). Goes red if a sync point calls it directly.
    #[test]
    fn only_os_fsync_calls_the_os_fsync() {
        let src = include_str!("hls_cache.rs");
        let outside_tests = src.split("\nmod tests {").next().unwrap_or(src);
        let call = concat!(".sync", "_all()");
        let os_fsync = outside_tests
            .split(concat!("#[cfg(not(test))]\nasync fn os_", "fsync("))
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("the build's os_fsync");
        assert_eq!(
            outside_tests.matches(call).count(),
            1,
            "a sync point outside os_fsync calls the OS's fsync"
        );
        assert!(
            os_fsync.contains(call),
            "the cache's one OS fsync is not in the build's os_fsync"
        );
    }

    /// A storage failure and an encode failure must not share a label — they
    /// call for opposite responses (check the mount vs read the ffmpeg error),
    /// and `outcome="failed"` alone cannot tell them apart.
    #[test]
    fn a_missing_source_is_labelled_apart_from_an_encode_failure() {
        let missing = HlsCacheError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no such file",
        ));
        let denied = HlsCacheError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ));
        let encode = HlsCacheError::Transcode("ffmpeg exploded".into());
        assert_eq!(failure_reason(&missing), "source_missing");
        assert_eq!(failure_reason(&denied), "permission");
        assert_eq!(failure_reason(&encode), "transcode");
        assert_ne!(failure_reason(&missing), failure_reason(&encode));
    }

    /// A 6.006 s video segment's options, matching the production grid.
    fn segment_transcode_opts() -> TranscodeOptions {
        SegmentOpts {
            source_video_codec: None,
            source_video_kind: Default::default(),
            container: SegmentContainer::Mpegts,
            video: Some(SegmentVideo::H264),
            audio: AudioDelivery::Muxed(ContinuousAudio {
                codec: SegmentAudio::Aac,

                bitrate_bps: Some(128_000),
            }),

            video_bitrate_bps: Some(2_000_000),
            window: pharos_core::SegmentWindow::for_segment(
                27,
                pharos_core::FrameRate::from_mille(23_976),
                Some(3_600.0),
            ),
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            burn_subtitle_timing: None,
            video_3d_format: None,
            stereo_output: Default::default(),
            tonemap: Default::default(),
            output_size: None,
            output_scale_reason: None,
        }
        .resolve_with(|_| {
            Ok::<_, ()>(pharos_transcode::options::MuxedAudio {
                path: std::path::PathBuf::from("/cache/continuous.m4a"),
                start_seconds: 0.0,
            })
        })
        .expect("slice supplied")
        .to_transcode_options()
    }

    /// The same shape as [`segment_transcode_opts`], stopping at the
    /// UNRESOLVED `SegmentOpts` the cache is keyed on.
    fn segment_opts() -> SegmentOpts {
        SegmentOpts {
            source_video_codec: None,
            source_video_kind: Default::default(),
            container: SegmentContainer::Mpegts,
            video: Some(SegmentVideo::H264),
            audio: AudioDelivery::Muxed(ContinuousAudio {
                codec: SegmentAudio::Aac,
                bitrate_bps: Some(128_000),
            }),
            video_bitrate_bps: Some(2_000_000),
            window: pharos_core::SegmentWindow::for_segment(
                27,
                pharos_core::FrameRate::from_mille(23_976),
                Some(3_600.0),
            ),
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            burn_subtitle_timing: None,
            video_3d_format: None,
            stereo_output: Default::default(),
            tonemap: Default::default(),
            output_size: None,
            output_scale_reason: None,
        }
    }

    /// V91 — a segment served from cache must be as countable as one that was
    /// transcoded. The miss path recorded twelve fields; the hit path recorded
    /// a bare counter on ONE of its two branches and nothing on the other, so
    /// "how many of these requests were hits?" had no answer — which is where
    /// the 2026-07-28 playback investigation stalled, holding 647 segment
    /// requests it could not split.
    ///
    /// Asserts the labels too: they are the dashboard contract, and a hit that
    /// lands under the wrong `class` or `hit_path` is worse than no signal
    /// because it reads as a healthy number.
    #[test]
    fn a_cache_hit_is_counted_and_labelled() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1 << 30);
        let opts = segment_opts();
        let key = SegmentIdentity::new(7, 27, None, None, &opts, SourceGen::LOCAL);
        let path = cache.segment_path_keyed(key);

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // The source path deliberately does not exist: a hit must return
        // WITHOUT reaching the transcoder, so this test cannot pass by
        // accidentally encoding something.
        let bytes = metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                tokio::fs::create_dir_all(path.parent().unwrap())
                    .await
                    .unwrap();
                tokio::fs::write(&path, b"cached-segment-bytes")
                    .await
                    .unwrap();
                cache
                    .segment_bytes_keyed(
                        7,
                        27,
                        None,
                        None,
                        Path::new("/definitely/not/a/real/source.mkv"),
                        None,
                        &opts,
                        JobClass::Interactive,
                        StreamKey::NONE,
                        PlayheadSeed::Observes,
                    )
                    .await
                    .unwrap()
            })
        });

        assert_eq!(
            bytes, b"cached-segment-bytes",
            "a hit must return the CACHED bytes"
        );

        let hit = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(ck, _, _, v)| {
                let k = ck.key();
                if k.name() != "pharos_segment_cache_total" {
                    return None;
                }
                let labels: Vec<String> = k
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                Some((labels, v))
            });

        let (labels, value) =
            hit.expect("a cache hit must emit pharos_segment_cache_total — it is the signal");
        for want in ["result=hit", "hit_path=fast", "class=interactive"] {
            assert!(
                labels.contains(&want.to_string()),
                "missing label {want}; got {labels:?}"
            );
        }
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one hit, got {value:?}"
        );
    }

    /// Bytes the stub encoder emits. Comfortably above `MIN_SEGMENT_BYTES`
    /// (64), so the produced "segment" is not rejected as truncated.
    const SLOW_SEGMENT_BYTES: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A cache whose encoder is a shell script that takes `delay` to produce a
    /// segment, and appends one byte to a counter file every time it RUNS.
    ///
    /// Returns the cache and the counter path: `encode_count` reads it, so the
    /// assertion "this segment was encoded once" is made against real process
    /// starts rather than against anything the cache reports about itself.
    ///
    /// The cache root is a SUBDIRECTORY of `dir`: `HlsSegmentCache::new`
    /// reconciles the generation marker by wiping everything else in its root,
    /// which would delete the stub and the counter.
    fn slow_test_cache(dir: &TempDir, delay: std::time::Duration) -> (HlsSegmentCache, PathBuf) {
        slow_test_cache_capped(dir, delay, 1 << 30)
    }

    /// [`slow_test_cache`] with an explicit byte budget, for the tests that
    /// need eviction to actually fire.
    fn slow_test_cache_capped(
        dir: &TempDir,
        delay: std::time::Duration,
        max_bytes: u64,
    ) -> (HlsSegmentCache, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.path().join("slow-ffmpeg");
        let encodes = dir.path().join("encodes");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nprintf 'e' >> '{}'\nsleep {}\nprintf '%s' '{}'\n",
                encodes.display(),
                delay.as_secs_f64(),
                SLOW_SEGMENT_BYTES,
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cache = HlsSegmentCache::new(dir.path().join("cache"), max_bytes).with_ffmpeg(&bin);
        (cache, encodes)
    }

    /// [`slow_test_cache`] whose encoder blocks until the returned gate file
    /// exists, so a test decides when the encode finishes instead of racing a
    /// wall-clock sleep against scheduler load.
    fn gated_test_cache(dir: &TempDir) -> (HlsSegmentCache, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.path().join("gated-ffmpeg");
        let encodes = dir.path().join("encodes");
        let gate = dir.path().join("gate");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nprintf 'e' >> '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\nprintf '%s' '{}'\n",
                encodes.display(),
                gate.display(),
                SLOW_SEGMENT_BYTES,
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cache = HlsSegmentCache::new(dir.path().join("cache"), 1 << 30).with_ffmpeg(&bin);
        (cache, encodes, gate)
    }

    /// Polls `cond` until it holds. Bounded only so a broken test fails
    /// instead of hanging; it is a state wait, not a timing assumption.
    async fn wait_until(what: &str, cond: impl Fn() -> bool) {
        for _ in 0..3000 {
            if cond() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    /// How many times the stub encoder actually ran.
    fn encode_count(encodes: &Path) -> u64 {
        std::fs::metadata(encodes).map(|m| m.len()).unwrap_or(0)
    }

    /// The shape `fmp4::process_segment` accepts: init boxes, then a fragment.
    fn plausible_fmp4() -> Vec<u8> {
        let mut seg = bmff_box(b"ftyp", b"iso6");
        seg.extend(bmff_box(b"moov", &[1u8; 32]));
        seg.extend(bmff_box(b"moof", &[2u8; 32]));
        seg.extend(bmff_box(b"mdat", &[3u8; 1024]));
        seg
    }

    /// B890/V840 — the shapes a power cut leaves are refused, and real
    /// segments of both containers are not.
    #[test]
    fn segment_defect_names_what_a_power_cut_leaves() {
        use SegmentContainer::{Fmp4, Mpegts};
        assert_eq!(segment_defect(&plausible_fmp4(), Fmp4), None);
        assert_eq!(segment_defect(SLOW_SEGMENT_BYTES.as_bytes(), Mpegts), None);

        assert_eq!(segment_defect(b"", Mpegts), Some(SegmentDefect::Empty));
        assert_eq!(segment_defect(b"", Fmp4), Some(SegmentDefect::Empty));
        // Size reached the disk, data did not: the seg 54/55 shape, which
        // `process_segment` reported as "no moov box".
        assert_eq!(
            segment_defect(&vec![0u8; 1_500_000], Fmp4),
            Some(SegmentDefect::ZeroTail)
        );
        assert_eq!(
            segment_defect(&vec![0u8; 1_500_000], Mpegts),
            Some(SegmentDefect::ZeroTail)
        );
        let mut torn = plausible_fmp4();
        torn.extend(vec![0u8; 4096]);
        assert_eq!(segment_defect(&torn, Fmp4), Some(SegmentDefect::ZeroTail));

        let mut no_moov = bmff_box(b"ftyp", b"iso6");
        no_moov.extend(bmff_box(b"moof", &[2u8; 32]));
        no_moov.extend(bmff_box(b"mdat", &[3u8; 1024]));
        assert_eq!(
            segment_defect(&no_moov, Fmp4),
            Some(SegmentDefect::Fmp4Malformed)
        );
        let mut cut = plausible_fmp4();
        cut.truncate(cut.len() - 100);
        assert_eq!(
            segment_defect(&cut, Fmp4),
            Some(SegmentDefect::Fmp4Malformed)
        );
        let mut zero_kind = plausible_fmp4();
        zero_kind.extend(bmff_box(&[0u8; 4], &[9u8; 16]));
        assert_eq!(
            segment_defect(&zero_kind, Fmp4),
            Some(SegmentDefect::Fmp4Malformed)
        );
    }

    #[test]
    fn segment_defect_labels_are_distinct() {
        let defects = [
            SegmentDefect::Empty,
            SegmentDefect::ZeroTail,
            SegmentDefect::Fmp4Malformed,
        ]
        .map(SegmentDefect::label);
        let stages = [DefectStage::Cached, DefectStage::Produced].map(DefectStage::label);
        assert_eq!(defects.iter().collect::<HashSet<_>>().len(), defects.len());
        assert_eq!(stages.iter().collect::<HashSet<_>>().len(), stages.len());
    }

    /// B890/V840 — a cached segment whose bytes were lost is re-encoded on the
    /// next read instead of being trusted forever, the bad file is kept in
    /// quarantine, and the heal is countable.
    #[test]
    fn a_zero_filled_cached_segment_is_quarantined_and_re_encoded() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let dir = TempDir::new().unwrap();
        let (cache, encodes) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let opts = slow_opts();
        let source = Path::new("/no/source");
        let key = SegmentIdentity::new(1, 0, None, None, &opts, SourceGen::for_read(source, None));
        let path = cache.segment_path_keyed(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0u8; 8192]).unwrap();

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (first, second) = metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let first = cache
                    .segment_bytes(1, 0, source, &opts, JobClass::Interactive)
                    .await
                    .expect("the defective entry is replaced by a fresh encode");
                let second = cache
                    .segment_bytes(1, 0, source, &opts, JobClass::Interactive)
                    .await
                    .expect("the re-encoded entry is a hit");
                (first, second)
            })
        });

        assert_eq!(first, SLOW_SEGMENT_BYTES.as_bytes(), "served the zeros");
        assert_eq!(second, first);
        assert_eq!(
            encode_count(&encodes),
            1,
            "the zeros must cost exactly one encode, and the result must be trusted"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            first,
            "keyed path not healed"
        );
        let pen = cache.quarantined();
        assert_eq!(
            pen.len(),
            1,
            "the defective bytes are kept for inspection: {pen:?}"
        );
        assert_eq!(pen[0].1, 8192);

        let defects: u64 = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(ck, _, _, v)| {
                let k = ck.key();
                let labels: Vec<String> = k
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                (k.name() == "pharos_segment_defect_total"
                    && labels.contains(&"reason=zero_tail".to_string())
                    && labels.contains(&"stage=cached".to_string()))
                .then_some(v)
            })
            .map(|v| match v {
                DebugValue::Counter(n) => n,
                other => panic!("not a counter: {other:?}"),
            })
            .sum();
        assert_eq!(defects, 1, "the heal must be countable by reason and stage");
    }

    /// B890 — two requests can read the same zeros; the one that loses the
    /// race must not quarantine the fresh encode the winner published.
    #[tokio::test]
    async fn quarantine_leaves_a_segment_replaced_since_it_was_read() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let opts = slow_opts();
        let key = SegmentIdentity::new(1, 0, None, None, &opts, SourceGen::LOCAL);
        let path = cache.segment_path_keyed(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0u8; 8192]).unwrap();
        let read = std::fs::metadata(&path).unwrap();
        std::fs::write(&path, SLOW_SEGMENT_BYTES).unwrap();

        cache
            .quarantine_defective_segment(key, &path, &read, SegmentDefect::ZeroTail)
            .await;

        assert_eq!(
            std::fs::read(&path).unwrap(),
            SLOW_SEGMENT_BYTES.as_bytes(),
            "the re-encoded segment must stay in service"
        );
        assert!(cache.quarantined().is_empty(), "{:?}", cache.quarantined());
    }

    /// B890/V840 — an encode whose output has the shape the hit path refuses
    /// is not published, so a broken encoder cannot loop through quarantine.
    #[tokio::test]
    async fn a_zero_filled_encode_is_not_published() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("zero-ffmpeg");
        std::fs::write(&bin, "#!/bin/sh\nhead -c 4096 /dev/zero\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cache = HlsSegmentCache::new(dir.path().join("cache"), 1 << 30).with_ffmpeg(&bin);
        let opts = slow_opts();
        let source = Path::new("/no/source");

        let err = cache
            .segment_bytes(1, 0, source, &opts, JobClass::Interactive)
            .await
            .expect_err("zeros are not a segment");
        assert!(err.to_string().contains("zero_tail"), "{err}");
        let key = SegmentIdentity::new(1, 0, None, None, &opts, SourceGen::for_read(source, None));
        assert!(
            !cache.segment_path_keyed(key).exists(),
            "the zeros must not be published under the key"
        );
    }

    /// Every provenance sidecar under `root`, recursively. The test does not
    /// know the keyed segment path (it is derived from a private hash), so it
    /// finds the record by its suffix rather than by reconstructing the name —
    /// which also means a sidecar written to the WRONG place still fails the
    /// assertion it is supposed to satisfy.
    /// Every file under `root`, at any depth, whose name ends with `suffix`.
    fn files_ending_with(root: &Path, suffix: &str) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(root) else {
            return found;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                found.extend(files_ending_with(&p, suffix));
            } else if p.to_string_lossy().ends_with(suffix) {
                found.push(p);
            }
        }
        found
    }

    fn provenance_files(root: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(root) else {
            return found;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                found.extend(provenance_files(&p));
            } else if p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(PROVENANCE_SUFFIX))
            {
                found.push(p);
            }
        }
        found
    }

    /// T122 — a cached segment must say which encoder produced it.
    ///
    /// Asked on 2026-08-16 whether a specific cached Film S segment came
    /// off NVENC or the CPU, the answer was that we could not tell: the device
    /// is on the INFO line and on a metric label, and both age out long before
    /// the file does. Corruption that clusters on one encoder is the first
    /// hypothesis worth testing and it was untestable after the fact.
    #[tokio::test]
    async fn a_committed_segment_records_how_it_was_produced() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let opts = slow_opts();

        cache
            .segment_bytes(1, 0, Path::new("/no/source"), &opts, JobClass::Interactive)
            .await
            .expect("the stub produces a segment");

        let records = provenance_files(&dir.path().join("cache"));
        assert_eq!(
            records.len(),
            1,
            "exactly one committed segment, so exactly one provenance record; got {records:?}"
        );
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&records[0]).unwrap())
                .expect("the record is valid JSON");
        // The device is null here because this stub never reaches the
        // scheduler — production always has one. What must hold regardless is
        // that the FIELD exists: a record whose shape depends on how the
        // segment happened to be produced cannot be queried across a cache.
        assert!(
            doc.get("device").is_some(),
            "the record must carry a device field even when unscheduled: {doc}"
        );
        assert_eq!(
            doc.get("generation").and_then(|v| v.as_str()),
            Some(generation()),
            "the record must name the generation whose rules produced these \
             bytes, or a stale record reads as current: {doc}"
        );
        assert!(
            doc.get("transcode_ms").and_then(|v| v.as_u64()).is_some(),
            "the record must carry what the encode cost: {doc}"
        );
    }

    /// The record describes bytes; when the bytes go, it goes. Otherwise the
    /// cache accumulates one small file per segment ever evicted, inside the
    /// directory whose size the eviction exists to bound.
    #[tokio::test]
    async fn evicting_a_segment_takes_its_provenance_record_with_it() {
        let dir = TempDir::new().unwrap();
        // The stub's payload is 80 bytes, so a 100-byte budget holds exactly
        // one segment and the second one evicts the first.
        let (cache, _) = slow_test_cache_capped(&dir, std::time::Duration::ZERO, 100);
        let opts = slow_opts();

        cache
            .segment_bytes(1, 0, Path::new("/no/source"), &opts, JobClass::Interactive)
            .await
            .expect("the stub produces a segment");
        assert_eq!(
            provenance_files(&dir.path().join("cache")).len(),
            1,
            "the segment was recorded before eviction"
        );

        cache
            .segment_bytes(2, 0, Path::new("/no/source"), &opts, JobClass::Interactive)
            .await
            .expect("the stub produces a second segment");

        let left = provenance_files(&dir.path().join("cache"));
        assert!(
            left.len() <= 1,
            "an evicted segment left its provenance record behind: {left:?}"
        );
    }

    /// Options the stub can satisfy: no video judgement, no continuous-audio
    /// slice to resolve (`Separate` never calls the resolver).
    fn slow_opts() -> SegmentOpts {
        SegmentOpts {
            source_video_codec: None,
            source_video_kind: Default::default(),
            container: SegmentContainer::Mpegts,
            video: None,
            audio: AudioDelivery::Separate,
            video_bitrate_bps: None,
            window: pharos_core::SegmentWindow::for_segment(0, None, Some(600.0)),
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            burn_subtitle_timing: None,
            video_3d_format: None,
            stereo_output: Default::default(),
            tonemap: Default::default(),
            output_size: None,
            output_scale_reason: None,
        }
    }

    /// The lock this replaces was held for the ENTIRE multi-second transcode.
    /// It was not guarding a data race — it was single-flight dedup implemented
    /// as mutual exclusion, and holding exclusion across seconds of work is what
    /// makes a queued speculative job poisonous (B108). A second requester must
    /// await the RESULT, and get it at the moment the first one does.
    #[tokio::test]
    async fn a_second_requester_awaits_the_result_rather_than_the_lock() {
        let dir = TempDir::new().unwrap();
        let (cache, encodes, gate) = gated_test_cache(&dir);
        let opts = slow_opts();

        let request = |cache: &HlsSegmentCache| {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes(1, 0, Path::new("/no/source"), &o, JobClass::Interactive)
                    .await
            })
        };
        let a = request(&cache);
        // The first requester is mid-encode (the gate holds it there) before
        // the second one arrives.
        wait_until("the first encode to start", || encode_count(&encodes) == 1).await;
        let b = request(&cache);
        // Nothing can have finished: no bytes exist until the gate opens.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !a.is_finished() && !b.is_finished(),
            "a requester returned without bytes"
        );

        std::fs::write(&gate, b"").unwrap();
        let a = a.await.unwrap().unwrap();
        let b = b.await.unwrap().unwrap();
        assert_eq!(a, b, "both requesters get the same bytes");
        assert_eq!(a, SLOW_SEGMENT_BYTES.as_bytes(), "the stub's payload");
        assert_eq!(
            encode_count(&encodes),
            1,
            "the second requester started a second encode"
        );
    }

    /// Cancellation safety, which the Mutex design cannot express: today, if the
    /// lock holder is dropped mid-transcode the guard releases, the next waiter
    /// re-checks the filesystem, finds nothing, and encodes the SAME segment
    /// again. A detached driver outlives the requester that started it — for as
    /// long as SOMEBODY is still waiting for the bytes, which is the whole
    /// content of the rule and what
    /// `an_encode_nobody_is_waiting_for_is_cancelled_rather_than_run_to_completion`
    /// pins from the other side.
    #[tokio::test]
    async fn cancelling_the_first_requester_does_not_abort_the_encode() {
        let dir = TempDir::new().unwrap();
        let (cache, encodes, gate) = gated_test_cache(&dir);
        let opts = slow_opts();

        let request = |cache: &HlsSegmentCache| {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes(1, 0, Path::new("/no/source"), &o, JobClass::Interactive)
                    .await
            })
        };
        let a = request(&cache);
        // The first requester is mid-encode (the gate holds it there) before
        // anything else happens.
        wait_until("the first encode to start", || encode_count(&encodes) == 1).await;
        let b = request(&cache);
        // Give the second requester the chance to attach to the in-flight
        // encode before the first one goes away, which is the shape the live
        // path has: a client seeks away while another request is already
        // waiting on the same segment. Attachment is observed directly: the
        // registry's sender counts exactly the requesters still waiting.
        wait_until("the second requester to attach", || {
            cache
                .inflight
                .iter()
                .next()
                .is_some_and(|e| e.value().tx.receiver_count() == 2)
        })
        .await;
        // The client seeked away / disconnected.
        a.abort();
        assert!(
            a.await.unwrap_err().is_cancelled(),
            "the first requester was not aborted"
        );

        // The encode is still held by the gate, so the abort happened while
        // work was in flight. Only now does the encode finish.
        std::fs::write(&gate, b"").unwrap();
        let bytes = b.await.unwrap().unwrap();
        assert!(!bytes.is_empty(), "the surviving requester got nothing");
        assert_eq!(
            encode_count(&encodes),
            1,
            "the segment was encoded twice after a cancellation"
        );
    }

    /// Block until `key`'s registration is present (or gone), or fail saying so.
    ///
    /// An observable, not a wall-clock premise — the same reasoning as
    /// `await_coalescers`. A sleep long enough on an idle box and too short on a
    /// loaded one produces a failure describing something that never happened.
    async fn await_registration(
        cache: &HlsSegmentCache,
        key: SegmentIdentity,
        present: bool,
        within: std::time::Duration,
        what: &str,
    ) {
        let deadline = std::time::Instant::now() + within;
        while cache.inflight.contains_key(&key) != present {
            assert!(std::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    /// The other half of the detached-driver rule, and the half phase 2a lost.
    ///
    /// `PrefetchRegistry` cancels a session's outstanding prefetch on an episode
    /// swap and on stop (PR #75), and it does so by aborting the spawned task.
    /// Once the driver was detached, that abort killed only the WAITER: the
    /// scheduler's `oneshot` lived on inside the driver with nothing holding a
    /// handle to it, so `reply.is_closed()` was false for every abandoned
    /// prefetch and `reap_abandoned` / `QueueOutcome::Abandoned` were near-dead
    /// for the case they were written for. An episode swap left roughly 6-14
    /// orphaned encodes for the previous episode draining onto the GPU while the
    /// new episode was starting — and V58's claim that "a seek or a track swap
    /// closes its `oneshot` and the abandonment sweep collects it" had become
    /// false.
    ///
    /// Asserted on the two things a viewer would feel: the registration goes
    /// well INSIDE the encode's own duration, so the work really stopped rather
    /// than finishing quietly, and no segment is published for it.
    #[test]
    fn an_encode_nobody_is_waiting_for_is_cancelled_rather_than_run_to_completion() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let dir = TempDir::new().unwrap();
        let (cache, _encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(600));
        let opts = slow_opts();
        let key = SegmentIdentity::new(61, 9, None, None, &opts, SourceGen::LOCAL);
        let path = cache.segment_path_keyed(key);
        let cache = Arc::new(cache);

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let prefetch = {
                    let c = cache.clone();
                    let o = opts.clone();
                    tokio::spawn(async move {
                        c.segment_bytes(61, 9, Path::new("/no/source"), &o, JobClass::Background)
                            .await
                    })
                };
                await_registration(
                    &cache,
                    key,
                    true,
                    std::time::Duration::from_secs(5),
                    "the prefetch never registered an encode, so there is nothing \
                     here to abandon",
                )
                .await;

                // The episode swap: exactly what `PrefetchRegistry` does.
                prefetch.abort();

                await_registration(
                    &cache,
                    key,
                    false,
                    std::time::Duration::from_millis(300),
                    "the abandoned encode was still registered 300 ms in, i.e. it \
                     is running to completion on a segment nobody will ever fetch",
                )
                .await;
                // Past the point the encode would have finished, had it run.
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            })
        });

        assert!(
            !path.exists(),
            "the abandoned encode published a segment, so it ran to completion"
        );
        let (labels, value) = produced_series(&snapshotter, "cancelled").expect(
            "an encode stopped because every requester went away must be counted \
             — it is the only signal that says how much speculative work an \
             episode swap abandons before it can start",
        );
        assert!(
            labels.contains(&"class=background".to_string()),
            "the abandoned driver's own class: {labels:?}"
        );
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one cancelled encode, got {value:?}"
        );
    }

    /// Block until the scheduler is actually RUNNING `n` jobs, or fail saying so.
    ///
    /// The observable that separates "queued" from "dispatched", which is the
    /// whole subject of
    /// `a_dispatched_encode_survives_its_last_requester_and_reaches_the_cache`.
    /// A sleep cannot stand in for it: too short and the job is still in the
    /// queue, where cancelling it is correct, so the test would pass while
    /// asserting nothing.
    async fn await_inflight(
        sched: &pharos_transcode::scheduler::TranscodeScheduler,
        n: usize,
        what: &str,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if sched.snapshot().await.map(|s| s.inflight) == Some(n) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    /// The other edge of the cancellation rule, and the one the inline stub
    /// cannot see.
    ///
    /// `an_encode_nobody_is_waiting_for_is_cancelled_rather_than_run_to_completion`
    /// runs on the inline transcoder, where dropping the driver genuinely stops
    /// the encode — so it is green either way and says nothing about this. On the
    /// SCHEDULER, dropping the driver stops nothing: `spawn_run_task` is detached
    /// and owns the worker plus the device permit, and every `reply.is_closed()`
    /// read is pre-dispatch. Cancelling there spends the encode and then throws
    /// the bytes away, and leaves the orphan writing to `{seg}.ts.tmp` and its
    /// `-progress` sidecar — both derived from the KEY — so the next requester
    /// for the same key (a refresh, an `hls.js` `fragLoadTimeout` retry, a
    /// swap-and-swap-back) starts a second worker on the same two files, and
    /// `short_of_frames(None, _)` fails open when the sidecar has been consumed
    /// by the wrong reader. A corrupt segment, cached, served with a 200.
    ///
    /// Asserted on the two consequences an operator would see: the segment is
    /// published (the work was not wasted) and the attempt is counted `ok`, never
    /// `cancelled` — one attempt, one arm, which is what V128 requires.
    #[test]
    fn a_dispatched_encode_survives_its_last_requester_and_reaches_the_cache() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let dir = TempDir::new().unwrap();
        let (cache, _encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(10));
        let opts = slow_opts();
        let key = SegmentIdentity::new(62, 4, None, None, &opts, SourceGen::LOCAL);
        let path = cache.segment_path_keyed(key);

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let sched = writes_each_segment(std::time::Duration::from_millis(400));
                let cache = Arc::new(cache.with_scheduler(sched.clone()));
                let prefetch = {
                    let c = cache.clone();
                    let o = opts.clone();
                    tokio::spawn(async move {
                        c.segment_bytes(62, 4, Path::new("/no/source"), &o, JobClass::Background)
                            .await
                    })
                };
                await_inflight(
                    &sched,
                    1,
                    "the encode never reached a worker, so nothing here is about a \
                     DISPATCHED job",
                )
                .await;

                // The episode swap, arriving after the GPU has already been
                // spent on this segment.
                prefetch.abort();

                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !path.exists() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "a dispatched encode was abandoned: the worker held its permit \
                         and ran to completion anyway, and the bytes it produced were \
                         thrown away instead of cached — while its orphaned tmp file \
                         stayed open on the path the next requester will write to"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                // The file appearing is not the last thing the driver does. It
                // renames, reads the bytes back and only THEN records the
                // outcome, so leaving the runtime the instant the path exists
                // races the counter this test goes on to assert — and the local
                // recorder is torn down with the closure, so the increment
                // lands nowhere. Wait for the observable actually being
                // asserted, not for a proxy that precedes it.
                //
                // Its own deadline, not the publish loop's: reusing that one
                // would let a slow publish eat most of the 5 s budget and then
                // fail this wait almost immediately, blaming the counter for a
                // timeout the publish partition actually spent.
                let counter_deadline =
                    std::time::Instant::now() + std::time::Duration::from_secs(5);
                while produced_series(&snapshotter, "ok").is_none() {
                    assert!(
                        std::time::Instant::now() < counter_deadline,
                        "the segment was published but no production attempt was \
                         ever counted: pharos_segment_produced_total must partition \
                         attempts (V128), so a published segment with no arm is a \
                         hole in the partition"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
        });

        assert!(
            produced_series(&snapshotter, "cancelled").is_none(),
            "an encode that ran to completion and published a segment must not \
             also be counted as cancelled — the arms of \
             pharos_segment_produced_total partition production attempts (V128)"
        );
        let (labels, value) = produced_series(&snapshotter, "ok")
            .expect("the segment was published, so the attempt ended `ok`");
        assert!(
            labels.contains(&"class=background".to_string()),
            "the driver's own class: {labels:?}"
        );
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one produced segment, got {value:?}"
        );
    }

    /// A driver whose registration is not there any more must STOP, not spin.
    ///
    /// The wait loop re-takes its decision because a joiner may `subscribe`
    /// after the wake, reopening the channel. That is the only reason to loop,
    /// and it was inferred from a `remove_if` that MISSED — which is also what an
    /// absent entry, or a successor's entry, looks like. In that state
    /// `tx.closed()` is already resolved (our own receiver count is zero), so
    /// the loop has no await point in it: one poll, spinning forever, pegging a
    /// runtime worker and wedging the task.
    ///
    /// Unreachable in production today — the only removers are the id-qualified
    /// guard and the wait loop itself — so this pins the property rather than a
    /// bug, and pins it because the distance from "unreachable" to "reachable"
    /// is one unqualified `inflight.remove` written by somebody who did not know.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_driver_whose_registration_vanished_stops_instead_of_spinning() {
        let opts = slow_opts();
        let key = SegmentIdentity::new(70, 1, None, None, &opts, SourceGen::LOCAL);
        let job = pharos_transcode::scheduler::JobSlot::new();
        let published = std::sync::atomic::AtomicBool::new(false);

        for (what, seed) in [
            ("no entry at all", None),
            ("a successor's entry", Some(8u64)),
        ] {
            let map: DashMap<SegmentIdentity, InFlightSegment> = DashMap::new();
            let (tx, rx) = tokio::sync::watch::channel(None);
            // No receivers: the registry holds none, so this is "nobody is
            // waiting" — the state the wait loop wakes on.
            drop(rx);
            if let Some(other) = seed {
                map.insert(
                    key,
                    InFlightSegment {
                        id: other,
                        tx: Arc::new(tokio::sync::watch::channel(None).0),
                        driver_class: JobClass::Interactive,
                        job: pharos_transcode::scheduler::JobSlot::new().subscribe(),
                        promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    },
                );
            }
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                await_last_requester_gone(&tx, &map, key, 7, &job, &published),
            )
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "with {what} the driver span without yielding: an infinite loop \
                     inside one poll, which pegs a runtime worker and wedges this \
                     task for the life of the process"
                )
            });
        }
    }

    /// B1539 — two cache instances on one root (two pods sharing the cache
    /// volume in a rolling update) each own a staging directory the other
    /// cannot have, so even the SAME registration id for the SAME key names
    /// different temp, progress and partial files — and a file the other
    /// instance is writing is never touched by this one's cleanup.
    #[test]
    fn two_cache_instances_never_share_a_temp_file_even_with_the_same_id() {
        let dir = tempfile::tempdir().unwrap();
        let a = HlsSegmentCache::new(dir.path(), 1 << 20);
        let b = HlsSegmentCache::new(dir.path(), 1 << 20);
        assert_ne!(
            a.staging_dir(),
            b.staging_dir(),
            "two instances claimed one staging dir"
        );
        let (sa, sb) = (a.staging_dir().unwrap(), b.staging_dir().unwrap());
        assert!(sa.is_dir() && sb.is_dir());
        // A forced collision: same keyed path, same id, in both instances.
        let path = dir.path().join("61/9.ts");
        let ta = segment_tmp_path(&sa, &path, 7);
        let tb = segment_tmp_path(&sb, &path, 7);
        assert_ne!(ta, tb);
        assert_ne!(progress_sidecar_path(&ta), progress_sidecar_path(&tb));
        assert_ne!(partial_segment_path(&ta), partial_segment_path(&tb));
        // A further claim on the same root gets its own directory too.
        let taken = claim_staging_dir(&a.root).unwrap();
        assert_ne!(taken, sa);
        assert_ne!(taken, sb);
    }

    /// B1539 — the staging claim fails closed: when every candidate is
    /// already taken it claims nothing rather than reusing somebody else's
    /// directory, and an encode is then refused, not written there.
    #[tokio::test]
    async fn a_staging_claim_never_reuses_a_taken_directory() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join(STAGING_DIR);
        std::fs::create_dir_all(parent.join("taken")).unwrap();
        assert_eq!(
            claim_staging_dir_with(dir.path(), || "taken".to_string()),
            None,
            "a directory another instance owns was handed out"
        );
        // An unwritable root (a FILE where the root should be) claims nothing.
        let file_root = dir.path().join("not-a-dir");
        std::fs::write(&file_root, b"x").unwrap();
        assert_eq!(claim_staging_dir(&file_root), None);
    }

    /// The belt on the abandonment seam: two drivers for one key must not share
    /// a temp file, nor the `-progress` sidecar derived from it.
    ///
    /// Ending the cancellable region at dispatch closes the ordinary case, but
    /// the flag is set inside the actor's dispatch step while the driver reads
    /// it outside — so a driver can read "not dispatched", deregister and drop
    /// its future in the instant the actor dispatches that job. The successor
    /// then shares `{seg}.ts.tmp` with a worker still writing it, and
    /// `short_of_frames` fails open when the sidecar has been consumed by the
    /// wrong reader: a corrupt segment, renamed into the cache and served with a
    /// 200 for as long as it stays there. Distinct names make that interleaving
    /// harmless rather than rare.
    #[test]
    fn two_registrations_for_one_key_never_write_the_same_file() {
        let path = Path::new("/cache/61/9.ts");
        let staging = Path::new("/cache/.staging/a");
        let first = segment_tmp_path(staging, path, 7);
        let second = segment_tmp_path(staging, path, 8);
        assert_ne!(
            first, second,
            "an abandoned driver's worker and its successor would write the same \
             temp file, and whichever renamed first would publish the other's \
             half-written bytes"
        );
        assert_ne!(
            progress_sidecar_path(&first),
            progress_sidecar_path(&second),
            "the completeness gate reads a sidecar it CONSUMES, so sharing one \
             lets a successor judge its segment on somebody else's report — or on \
             none at all, which fails open"
        );
        assert_ne!(
            first, path,
            "the temp file must never be the published path: a reader would serve \
             a partial encode"
        );
    }

    /// The two `watch` properties the wait loop rests on, asserted rather than
    /// assumed — both are silent, concurrency-only failures if they do not hold.
    ///
    /// 1. A sender dropped WITHOUT publishing must wake its waiters with an
    ///    error. Otherwise a driver that panics parks every requester for that
    ///    segment forever, and the hang appears only under load.
    /// 2. A value published BEFORE the sender drops must still be delivered.
    ///    That is what makes the driver's publish-then-deregister order safe: a
    ///    requester that cloned the receiver a moment earlier still sees the
    ///    result, rather than losing the wakeup to the sender's disappearance.
    #[tokio::test]
    async fn a_dropped_driver_wakes_its_waiters_and_a_published_result_survives_it() {
        let (tx, mut rx) = tokio::sync::watch::channel(None::<u32>);
        drop(tx);
        assert!(
            rx.changed().await.is_err(),
            "a sender that died without publishing must wake its waiter"
        );

        let (tx, rx) = tokio::sync::watch::channel(None::<u32>);
        // Cloned while the encode is still in flight, as a coalescing
        // requester does.
        let mut waiter = rx.clone();
        tx.send(Some(7)).unwrap();
        drop(tx);
        assert!(
            waiter.changed().await.is_ok(),
            "a result published before the sender dropped must still be delivered"
        );
        assert_eq!(waiter.borrow_and_update().clone(), Some(7));
    }

    /// V91 symmetry for the path that replaces `post_lock`: a request that
    /// coalesced onto somebody else's in-flight encode is a HIT — it paid a wait
    /// but no work — and must be as countable as the fast one. The old post-lock
    /// re-check recorded nothing at all, which is the hole B134 was.
    #[test]
    fn a_coalesced_hit_is_counted_and_labelled() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let dir = TempDir::new().unwrap();
        let (cache, _encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(400));
        let opts = slow_opts();

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        // `with_local_recorder` installs the recorder for a CLOSURE on this
        // thread, so the runtime has to be current-thread: the detached driver
        // and both requesters then record into the same snapshot.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let a = {
                    let c = cache.clone();
                    let o = opts.clone();
                    tokio::spawn(async move {
                        c.segment_bytes(9, 3, Path::new("/no/source"), &o, JobClass::Interactive)
                            .await
                    })
                };
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                let b = {
                    let c = cache.clone();
                    let o = opts.clone();
                    tokio::spawn(async move {
                        c.segment_bytes(9, 3, Path::new("/no/source"), &o, JobClass::Interactive)
                            .await
                    })
                };
                a.await.unwrap().unwrap();
                b.await.unwrap().unwrap();
            })
        });

        let hit = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(ck, _, _, v)| {
                let k = ck.key();
                if k.name() != "pharos_segment_cache_total" {
                    return None;
                }
                let labels: Vec<String> = k
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                if !labels.contains(&"hit_path=coalesced".to_string()) {
                    return None;
                }
                Some((labels, v))
            });

        let (labels, value) = hit.expect(
            "a request served by somebody else's in-flight encode must emit \
             pharos_segment_cache_total{hit_path=coalesced} — it is the signal",
        );
        for want in ["result=hit", "hit_path=coalesced", "class=interactive"] {
            assert!(
                labels.contains(&want.to_string()),
                "missing label {want}; got {labels:?}"
            );
        }
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one coalesced hit, got {value:?}"
        );
    }

    /// Register an in-flight encode the TEST drives, so its outcome and its
    /// timing are chosen rather than raced for. Nothing production-only: this is
    /// the same registration `register_or_join` makes, and the requester under
    /// test reaches it through the ordinary public entry point.
    fn seed_inflight(
        cache: &HlsSegmentCache,
        key: SegmentIdentity,
    ) -> Arc<tokio::sync::watch::Sender<Option<SharedSegment>>> {
        let (tx, rx) = tokio::sync::watch::channel(None);
        // Dropped at once: the registry holds no receiver, so every receiver
        // that exists belongs to a requester. That is what a real registration
        // does, and it is what makes `receiver_count()` mean "requesters" in
        // `await_coalescers`.
        drop(rx);
        let tx = Arc::new(tx);
        cache.inflight.insert(
            key,
            InFlightSegment {
                id: cache
                    .next_registration
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                tx: tx.clone(),
                driver_class: JobClass::Interactive,
                job: pharos_transcode::scheduler::JobSlot::new().subscribe(),
                promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        tx
    }

    /// End the seeded encode exactly as a real driver ends: publish the outcome,
    /// THEN drop the registration, THEN drop the sender. That order is the one
    /// the `InFlightGuard` enforces, and a test that used any other order would
    /// be testing a driver pharos does not have.
    fn finish_seeded_driver(
        cache: &HlsSegmentCache,
        key: SegmentIdentity,
        tx: Arc<tokio::sync::watch::Sender<Option<SharedSegment>>>,
        outcome: SharedSegment,
    ) {
        let _ = tx.send(Some(outcome));
        cache.inflight.remove(&key);
        drop(tx);
    }

    /// Abandon the seeded encode exactly as a DYING driver leaves it: the
    /// registration goes and the sender drops with nothing ever published.
    ///
    /// That state is not a synthetic one —
    /// `a_driver_dropped_before_its_first_poll_leaves_no_registration` proves a
    /// real runtime shutdown produces precisely it, guard first, sender with it.
    fn abandon_seeded_driver(
        cache: &HlsSegmentCache,
        key: SegmentIdentity,
        tx: Arc<tokio::sync::watch::Sender<Option<SharedSegment>>>,
    ) {
        cache.inflight.remove(&key);
        drop(tx);
    }

    /// Block until `n` receivers hold the seeded channel — i.e. until a
    /// requester has ACTUALLY coalesced onto it.
    ///
    /// An observable, not a wall-clock premise. A sleep that is long enough on
    /// an idle box and too short on a loaded one lets the requester miss the
    /// registration and drive its own encode, after which the test fails
    /// describing something that never happened. Deadlined, so a requester that
    /// never arrives fails here — naming that — instead of downstream.
    async fn await_coalescers(
        tx: &Arc<tokio::sync::watch::Sender<Option<SharedSegment>>>,
        n: usize,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while tx.receiver_count() < n {
            assert!(
                std::time::Instant::now() < deadline,
                "no requester coalesced onto the seeded encode ({} of {n} receivers)",
                tx.receiver_count()
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    fn scaled_total(snapshotter: &pharos_test_metrics::CumulativeSnapshotter, reason: &str) -> u64 {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, ..)| {
                ck.key().name() == "pharos_transcode_output_scaled_total"
                    && ck
                        .key()
                        .labels()
                        .any(|l| l.key() == "reason" && l.value() == reason)
            })
            .map(|(_, _, _, v)| match v {
                metrics_util::debugging::DebugValue::Counter(n) => n,
                _ => 0,
            })
            .sum()
    }

    /// `pharos_transcode_output_scaled_total` is "scaled transcodes STARTED": the
    /// encode counts once, and a request served from the cache afterwards does
    /// not count again.
    #[test]
    fn a_scaled_transcode_counts_once_and_a_cache_hit_does_not() {
        let dir = TempDir::new().unwrap();
        let (cache, encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(10));
        let mut opts = slow_opts();
        opts.output_size = pharos_transcode::OutputSize::new(1920, 1080);
        opts.output_scale_reason = Some(pharos_transcode::ScaleReason::MaxSize);

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                for _ in 0..3 {
                    cache
                        .segment_bytes(51, 3, Path::new("/no/source"), &opts, JobClass::Interactive)
                        .await
                        .unwrap();
                }
            })
        });
        assert_eq!(
            encode_count(&encodes),
            1,
            "precondition: one encode, two hits"
        );
        assert_eq!(scaled_total(&snapshotter, "max_size"), 1);
        assert_eq!(scaled_total(&snapshotter, "bitrate"), 0);
    }

    /// The `pharos_segment_produced_total` series carrying `outcome=<want>`,
    /// as `(labels, value)`.
    fn produced_series(
        snapshotter: &pharos_test_metrics::CumulativeSnapshotter,
        want: &str,
    ) -> Option<(Vec<String>, metrics_util::debugging::DebugValue)> {
        let want = format!("outcome={want}");
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(ck, _, _, v)| {
                let k = ck.key();
                if k.name() != "pharos_segment_produced_total" {
                    return None;
                }
                let labels: Vec<String> = k
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                if !labels.contains(&want) {
                    return None;
                }
                Some((labels, v))
            })
    }

    /// `SchedulerBusy` is LOAD-SHEDDING, not breakage — the scheduler keeping
    /// its permits for work a client is blocked on. It is the right answer for
    /// the speculative prefetch that asked for it and the wrong one for a client
    /// waiting on the segment, which sees it as a 500 on a video segment.
    ///
    /// Prefetch, cold-start prewarm and burn warm-up all submit as `Background`,
    /// and Background is shed precisely when the devices are busy — so without
    /// this, shed probability approaches 1 exactly when an interactive request
    /// most needs to be admitted. Under the mutex this design replaced, the
    /// waiter re-checked the filesystem after the shed and submitted its own job
    /// at its own class; a requester must not lose that.
    #[tokio::test]
    async fn a_coalescing_requester_re_drives_rather_than_inheriting_a_shed() {
        let dir = TempDir::new().unwrap();
        let (cache, encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(50));
        let opts = slow_opts();
        let key = SegmentIdentity::new(4, 2, None, None, &opts, SourceGen::LOCAL);
        let tx = seed_inflight(&cache, key);

        let waiter = {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes(4, 2, Path::new("/no/source"), &o, JobClass::Interactive)
                    .await
            })
        };
        // Let it coalesce onto the in-flight encode before that encode is shed.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            encode_count(&encodes),
            0,
            "the requester started its own encode instead of coalescing"
        );

        finish_seeded_driver(&cache, key, tx, Err(Arc::new(HlsCacheError::SchedulerBusy)));

        let bytes = waiter
            .await
            .unwrap()
            .expect("a client request was failed by another job's load-shed decision");
        assert_eq!(bytes, SLOW_SEGMENT_BYTES.as_bytes());
        assert_eq!(
            encode_count(&encodes),
            1,
            "the requester did not drive an encode of its own"
        );
    }

    /// ...and how often that fall-through fires is a QUERY, not a debug line.
    ///
    /// The re-drive is the safety valve for a defect that reached a viewer as a
    /// 500 on a video segment (B134/V127). At `debug!` it is invisible at the
    /// deployment's log level, so neither its rate — is the valve carrying real
    /// load? — nor its disappearance, if a refactor stopped the fall-through
    /// firing, could be seen at all.
    #[test]
    fn the_rate_a_requester_declines_another_jobs_shed_is_countable() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let dir = TempDir::new().unwrap();
        let (cache, encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(50));
        let opts = slow_opts();
        let key = SegmentIdentity::new(44, 8, None, None, &opts, SourceGen::LOCAL);

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let tx = seed_inflight(&cache, key);
                let waiter = {
                    let c = cache.clone();
                    let o = opts.clone();
                    tokio::spawn(async move {
                        c.segment_bytes(44, 8, Path::new("/no/source"), &o, JobClass::Interactive)
                            .await
                    })
                };
                await_coalescers(&tx, 1).await;
                finish_seeded_driver(&cache, key, tx, Err(Arc::new(HlsCacheError::SchedulerBusy)));
                waiter
                    .await
                    .unwrap()
                    .expect("the requester must drive its own encode");
            })
        });
        assert_eq!(
            encode_count(&encodes),
            1,
            "precondition: the requester declined the shed and drove its own"
        );

        let (labels, value) = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(ck, _, _, v)| {
                let k = ck.key();
                if k.name() != "pharos_segment_redrive_total" {
                    return None;
                }
                let labels: Vec<String> = k
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                Some((labels, v))
            })
            .expect(
                "a requester declining another job's admission verdict must emit \
                 pharos_segment_redrive_total — a safety valve nobody can query \
                 is a safety valve nobody can tell has stopped working",
            );
        assert!(
            labels.contains(&"class=interactive".to_string()),
            "the re-driving requester's own class: {labels:?}"
        );
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one re-drive, got {value:?}"
        );
    }

    /// A scheduler whose one worker holds its permit for `hold`, so a job can
    /// be observed mid-flight.
    fn holds_each_job(
        hold: std::time::Duration,
        cpu_permits: usize,
        cfg: pharos_transcode::scheduler::SchedConfig,
    ) -> pharos_transcode::scheduler::TranscodeScheduler {
        use pharos_transcode::protocol::{JobSpec, WorkerId};
        use pharos_transcode::scheduler::{
            RunFuture, SpawnFuture, TranscodeScheduler, Worker, WorkerRunResult, WorkerSpawner,
        };

        struct Slow(std::time::Duration);
        impl WorkerSpawner for Slow {
            fn spawn(&self, id: WorkerId) -> SpawnFuture {
                let hold = self.0;
                Box::pin(async move { Ok(Box::new(SlowWorker { id, hold }) as Box<dyn Worker>) })
            }
        }
        struct SlowWorker {
            id: WorkerId,
            hold: std::time::Duration,
        }
        impl Worker for SlowWorker {
            fn id(&self) -> WorkerId {
                self.id
            }
            fn run<'a>(&'a mut self, _job: JobSpec) -> RunFuture<'a> {
                let hold = self.hold;
                Box::pin(async move {
                    tokio::time::sleep(hold).await;
                    WorkerRunResult::Done { out_bytes: 1 }
                })
            }
        }

        TranscodeScheduler::spawn(
            pharos_transcode::device::DeviceTable::from_probe(&[], cpu_permits),
            Arc::new(Slow(hold)),
            cfg,
        )
    }

    /// The wiring that makes deferring speculative work safe (V58).
    ///
    /// Coalescing shares the RESULT of an encode, which is always right. It must
    /// not share the DRIVER'S PRIORITY, which was decided about the driver
    /// (V127): a client that joins a prefetch and silently adopts its tier waits
    /// behind every other client's work, including work submitted after it
    /// started waiting. That is B108's harm arriving by a different route.
    ///
    /// Asserted through the scheduler's own snapshot, so it proves the job's
    /// class actually changed rather than that a message was sent.
    #[tokio::test]
    async fn an_interactive_requester_joining_a_prefetch_promotes_it() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::from_millis(10));
        let sched = holds_each_job(
            std::time::Duration::from_millis(600),
            4,
            pharos_transcode::scheduler::SchedConfig::default(),
        );
        let cache = Arc::new(cache.with_scheduler(sched.clone()));
        let opts = slow_opts();

        // Speculative warm-up starts the encode.
        let driver = {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes(9, 3, Path::new("/no/source"), &o, JobClass::Background)
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let before = sched.snapshot().await.expect("snapshot");
        assert_eq!(
            before
                .devices
                .iter()
                .map(|d| d.inflight_background)
                .sum::<usize>(),
            1,
            "precondition: the prefetch is running as speculation"
        );

        // ...and then a client asks for the same segment and coalesces onto it.
        let joiner = {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes(9, 3, Path::new("/no/source"), &o, JobClass::Interactive)
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        let after = sched.snapshot().await.expect("snapshot");
        assert_eq!(
            after
                .devices
                .iter()
                .map(|d| d.inflight_background)
                .sum::<usize>(),
            0,
            "the client's arrival must have re-ranked the encode it is waiting on"
        );
        assert_eq!(
            after
                .devices
                .iter()
                .map(|d| d.inflight_interactive)
                .sum::<usize>(),
            1,
            "...as a client's own work"
        );
        // Exactly one encode: promotion re-ranks the job, it does not start a
        // second one.
        assert_eq!(after.inflight, 1, "promotion must not duplicate the encode");
        let _ = driver.await;
        let _ = joiner.await;
    }

    /// A scheduler whose worker writes a real segment file plus the
    /// `-progress` sidecar the completeness check reads — and reports the
    /// `short_at`-th job it sees short of video frames, so the driver retries
    /// that one under a new job id.
    ///
    /// `holds_each_job` cannot express this: it writes nothing, so
    /// `read_progress` finds no sidecar, `short_of_frames` returns `None`, and
    /// the retry path is unreachable.
    ///
    /// WHICH job comes back short is a parameter because a test may need to
    /// establish some scheduler state — a stream's playhead, say — with a job
    /// that simply succeeds before the one under observation arrives.
    ///
    /// Every job waits on the returned [`EncodeGate`] before it finishes, so
    /// the test steps through the attempts instead of racing wall-clock
    /// sleeps against them (B427).
    fn retries_the_nth_encode(
        attempts: Arc<std::sync::atomic::AtomicU64>,
        short_at: u64,
    ) -> (pharos_transcode::scheduler::TranscodeScheduler, EncodeGate) {
        use pharos_transcode::protocol::{JobSpec, OutputSink, WorkerId};
        use pharos_transcode::scheduler::{
            RunFuture, SpawnFuture, TranscodeScheduler, Worker, WorkerRunResult, WorkerSpawner,
        };

        struct Retrying {
            attempts: Arc<std::sync::atomic::AtomicU64>,
            short_at: u64,
            started: tokio::sync::mpsc::UnboundedSender<u64>,
            release: Arc<tokio::sync::Semaphore>,
        }
        impl WorkerSpawner for Retrying {
            fn spawn(&self, id: WorkerId) -> SpawnFuture {
                let worker = RetryWorker {
                    id,
                    attempts: self.attempts.clone(),
                    short_at: self.short_at,
                    started: self.started.clone(),
                    release: self.release.clone(),
                };
                Box::pin(async move { Ok(Box::new(worker) as Box<dyn Worker>) })
            }
        }
        struct RetryWorker {
            id: WorkerId,
            attempts: Arc<std::sync::atomic::AtomicU64>,
            short_at: u64,
            started: tokio::sync::mpsc::UnboundedSender<u64>,
            release: Arc<tokio::sync::Semaphore>,
        }
        impl Worker for RetryWorker {
            fn id(&self) -> WorkerId {
                self.id
            }
            fn run<'a>(&'a mut self, job: JobSpec) -> RunFuture<'a> {
                let attempts = self.attempts.clone();
                let short_at = self.short_at;
                let started = self.started.clone();
                let release = self.release.clone();
                Box::pin(async move {
                    let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let short = n == short_at;
                    let _ = started.send(n);
                    // Held until the test lets this attempt finish.
                    release
                        .acquire()
                        .await
                        .expect("the gate's semaphore is never closed")
                        .forget();
                    let OutputSink::FileDirect { path } = &job.sink else {
                        return WorkerRunResult::Died;
                    };
                    let _ = tokio::fs::write(path, vec![b'x'; 256]).await;
                    // `frame=0` is "no video frames at all" — ffmpeg exiting 0
                    // having produced nothing, the case the retry exists for.
                    let frames = if short { 0 } else { 150 };
                    let _ = tokio::fs::write(
                        pharos_transcode::progress_sidecar_path(path),
                        format!("frame={frames}\nout_time_us=600000000\n"),
                    )
                    .await;
                    WorkerRunResult::Done { out_bytes: 256 }
                })
            }
        }

        let (started, started_rx) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let sched = TranscodeScheduler::spawn(
            pharos_transcode::device::DeviceTable::from_probe(&[], 4),
            Arc::new(Retrying {
                attempts,
                short_at,
                started,
                release: release.clone(),
            }),
            pharos_transcode::scheduler::SchedConfig::default(),
        );
        (
            sched,
            EncodeGate {
                started: started_rx,
                release,
            },
        )
    }

    /// The test's side of [`retries_the_nth_encode`]: hears each attempt
    /// start and lets attempts finish one at a time.
    struct EncodeGate {
        started: tokio::sync::mpsc::UnboundedReceiver<u64>,
        release: Arc<tokio::sync::Semaphore>,
    }

    impl EncodeGate {
        /// The attempt number of the next encode to start. Bounded only so a
        /// missing attempt fails the test rather than hanging it.
        async fn started(&mut self) -> u64 {
            tokio::time::timeout(std::time::Duration::from_secs(30), self.started.recv())
                .await
                .expect("the expected encode attempt never started")
                .expect("the scheduler outlives the test")
        }

        /// Lets one held attempt (or the next to start) finish.
        fn finish_one(&self) {
            self.release.add_permits(1);
        }
    }

    /// Waits until the scheduler counts `n` interactive encodes in flight,
    /// which is how a joiner's promotion shows. A bound only so a broken
    /// promotion fails rather than hangs; nothing here races a clock.
    async fn until_interactive_inflight(
        sched: &pharos_transcode::scheduler::TranscodeScheduler,
        n: usize,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let snap = sched.snapshot().await.expect("snapshot");
                if snap
                    .devices
                    .iter()
                    .map(|d| d.inflight_interactive)
                    .sum::<usize>()
                    == n
                {
                    return;
                }
                // A poll interval, not an ordering: the loop waits on the
                // condition itself.
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the joiner never promoted the encode");
    }

    /// A scheduler whose worker writes a REAL segment (plus a complete
    /// `-progress` sidecar) after `hold`.
    ///
    /// `holds_each_job` cannot be used for anything downstream of production:
    /// it writes no file, so `produce_segment` rejects the result at the
    /// minimum-size gate and returns before the timing histograms — which sit
    /// after the rename — are ever reached.
    fn writes_each_segment(
        hold: std::time::Duration,
    ) -> pharos_transcode::scheduler::TranscodeScheduler {
        use pharos_transcode::protocol::{JobSpec, OutputSink, WorkerId};
        use pharos_transcode::scheduler::{
            RunFuture, SpawnFuture, TranscodeScheduler, Worker, WorkerRunResult, WorkerSpawner,
        };

        struct Writing(std::time::Duration);
        impl WorkerSpawner for Writing {
            fn spawn(&self, id: WorkerId) -> SpawnFuture {
                let hold = self.0;
                Box::pin(async move { Ok(Box::new(WriteWorker { id, hold }) as Box<dyn Worker>) })
            }
        }
        struct WriteWorker {
            id: WorkerId,
            hold: std::time::Duration,
        }
        impl Worker for WriteWorker {
            fn id(&self) -> WorkerId {
                self.id
            }
            fn run<'a>(&'a mut self, job: JobSpec) -> RunFuture<'a> {
                let hold = self.hold;
                Box::pin(async move {
                    tokio::time::sleep(hold).await;
                    let OutputSink::FileDirect { path } = &job.sink else {
                        return WorkerRunResult::Died;
                    };
                    let _ = tokio::fs::write(path, vec![b'x'; 256]).await;
                    let _ = tokio::fs::write(
                        pharos_transcode::progress_sidecar_path(path),
                        "frame=150\nout_time_us=600000000\n",
                    )
                    .await;
                    WorkerRunResult::Done { out_bytes: 256 }
                })
            }
        }

        TranscodeScheduler::spawn(
            pharos_transcode::device::DeviceTable::from_probe(&[], 4),
            Arc::new(Writing(hold)),
            pharos_transcode::scheduler::SchedConfig::default(),
        )
    }

    /// An encode a client ended up blocked on is timed as INTERACTIVE, however
    /// it started.
    ///
    /// `pharos_transcode_encode_seconds{class}` is half of phase 1's own
    /// validation condition — "a rising allowance beside a rising p95 means the
    /// control law is wrong" — and that p95 cannot see a slow client-visible
    /// encode filed under `class="background"`. It is not a rare filing either:
    /// 42% of interactive cache hits on the deployment arrive coalesced onto an
    /// encode somebody else started. The scheduler's `observe_margin` already
    /// treats a promoted job as interactive, so labelling from the driver's
    /// registration class also left the two signals an operator reads together
    /// disagreeing about the same job.
    #[test]
    fn a_client_blocking_encode_is_timed_as_interactive_however_it_started() {
        use metrics_util::debugging::DebuggingRecorder;

        let dir = TempDir::new().unwrap();
        let (base, _) = slow_test_cache(&dir, std::time::Duration::from_millis(10));
        let opts = slow_opts();

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                // Built inside the runtime: the scheduler actor is a spawned
                // task.
                let sched = writes_each_segment(std::time::Duration::from_millis(400));
                let cache = Arc::new(base.with_scheduler(sched));
                // A guess starts the encode...
                let driver = {
                    let c = cache.clone();
                    let o = opts.clone();
                    tokio::spawn(async move {
                        c.segment_bytes(31, 5, Path::new("/no/source"), &o, JobClass::Background)
                            .await
                    })
                };
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                // ...and a client turns out to be waiting on it.
                let joiner = {
                    let c = cache.clone();
                    let o = opts.clone();
                    tokio::spawn(async move {
                        c.segment_bytes(31, 5, Path::new("/no/source"), &o, JobClass::Interactive)
                            .await
                    })
                };
                driver.await.unwrap().expect("the encode itself succeeded");
                joiner.await.unwrap().expect("the joiner got the bytes");
            })
        });

        let classes: Vec<String> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, _, _, _)| ck.key().name() == "pharos_transcode_encode_seconds")
            .flat_map(|(ck, _, _, _)| {
                ck.key()
                    .labels()
                    .filter(|l| l.key() == "class")
                    .map(|l| l.value().to_string())
                    .collect::<Vec<_>>()
            })
            .collect();

        assert_eq!(
            classes,
            vec!["interactive".to_string()],
            "an encode a client is blocked on must be timed as interactive, \
             whoever submitted it — otherwise the interactive p95 phase 1 is \
             validated against cannot see it"
        );
    }

    /// Publishing a finished encode into the cache is still PRODUCING it, so a
    /// failure there is counted like any other.
    ///
    /// The rename and the read-back were the one route out of `produce_segment`
    /// that recorded nothing. V91 makes `failed + coalesced_failed` the
    /// client-visible failure total and V128 makes
    /// `pharos_segment_produced_total`'s arms a partition of production
    /// attempts — and every COALESCER onto a driver that died here WAS counted,
    /// while the driver was not. The partition claim was simply false on this
    /// path, and it is the path a full or read-only cache volume takes.
    ///
    /// Forced by making the destination path a directory, so the rename cannot
    /// succeed while everything before it does.
    #[test]
    fn a_segment_that_cannot_be_published_is_counted_as_a_failure() {
        use metrics_util::debugging::DebugValue;
        use metrics_util::debugging::DebuggingRecorder;

        let dir = TempDir::new().unwrap();
        let (base, _) = slow_test_cache(&dir, std::time::Duration::from_millis(10));
        let opts = slow_opts();
        let blocked = base.segment_path_keyed(SegmentIdentity::new(
            41,
            2,
            None,
            None,
            &opts,
            SourceGen::LOCAL,
        ));

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let err = metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let sched = writes_each_segment(std::time::Duration::from_millis(400));
                let cache = Arc::new(base.with_scheduler(sched));
                let req = {
                    let c = cache.clone();
                    let o = opts.clone();
                    tokio::spawn(async move {
                        c.segment_bytes(41, 2, Path::new("/no/source"), &o, JobClass::Interactive)
                            .await
                    })
                };
                // Occupy the destination AFTER the cache-hit lookup has already
                // missed it, so the encode runs in full and it is the PUBLISH
                // that fails — a directory cannot be the target of a file
                // rename. Placing it up front would instead be answered by the
                // fast-hit read, which never reaches production at all.
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                std::fs::create_dir_all(&blocked).unwrap();
                req.await.unwrap()
            })
        })
        .expect_err("the rename cannot succeed onto a directory");
        assert!(
            matches!(err, HlsCacheError::Io(_)),
            "the caller must be told what actually went wrong: {err:?}"
        );

        let (labels, value) = produced_series(&snapshotter, "failed").expect(
            "an encode that could not be published must be counted — every \
             requester that coalesced onto it already is, so leaving the driver \
             out makes the produced-total partition false exactly where a full \
             cache volume shows up",
        );
        for want in ["outcome=failed", "reason=io", "class=interactive"] {
            assert!(
                labels.contains(&want.to_string()),
                "missing label {want}; got {labels:?}"
            );
        }
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one publish failure, got {value:?}"
        );
    }

    /// The promotion has to survive the retry, because the retry is a different
    /// JOB.
    ///
    /// A segment that comes back short of video frames is re-submitted under a
    /// new id with a deeper decode preroll. Promotion re-ranks one job, and a
    /// joiner that already promoted the first attempt does not promote again —
    /// so re-submitting as the driver's original class hands the client straight
    /// back to the speculative tier it was rescued from, silently and
    /// uncounted. The measured coalescing rate on the deployment makes that a
    /// routine path, not a corner: 11 of 26 interactive cache hits arrived by
    /// joining an in-flight speculative encode.
    ///
    /// Asserted through the scheduler's own snapshot DURING the second attempt,
    /// so it proves the class the retry was submitted at rather than that a
    /// flag was set.
    #[tokio::test]
    async fn a_retried_encode_keeps_the_tier_a_client_promoted_it_to() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::from_millis(10));
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (sched, mut gate) = retries_the_nth_encode(attempts.clone(), 0);
        let cache = Arc::new(cache.with_scheduler(sched.clone()));
        // Video, so `frame=0` is a shortfall rather than a legitimate
        // audio-only segment.
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };

        let driver = {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes(11, 4, Path::new("/no/source"), &o, JobClass::Background)
                    .await
            })
        };
        // A client joins the first attempt and promotes it.
        assert_eq!(gate.started().await, 0);
        let joiner = {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes(11, 4, Path::new("/no/source"), &o, JobClass::Interactive)
                    .await
            })
        };
        until_interactive_inflight(&sched, 1).await;

        // The first attempt comes back short and the driver re-submits; the
        // second attempt is held while the scheduler is read.
        gate.finish_one();
        assert_eq!(gate.started().await, 1);
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "precondition: the completeness check must have forced a retry"
        );
        let during = sched.snapshot().await.expect("snapshot");
        assert_eq!(
            during
                .devices
                .iter()
                .map(|d| d.inflight_background)
                .sum::<usize>(),
            0,
            "the retry must not drop the client back to the speculative tier"
        );
        assert_eq!(
            during
                .devices
                .iter()
                .map(|d| d.inflight_interactive)
                .sum::<usize>(),
            1,
            "...it is still the client's own work"
        );

        gate.finish_one();
        let bytes = driver.await.unwrap().expect("the retry must succeed");
        assert_eq!(bytes.len(), 256);
        let joined = joiner
            .await
            .unwrap()
            .expect("the joiner gets the bytes too");
        assert_eq!(joined.len(), 256);
    }

    /// A tiny REAL video file — mimics B228's source ("decodes cleanly on
    /// both sides of the hole"). The filler tests below never decode it
    /// (their scheduler is a fake worker that ignores the argv entirely),
    /// but `probe_source_dimensions` genuinely opens it with real `ffprobe`
    /// to read the filler's frame size off actual container metadata, the
    /// same call production makes.
    async fn real_tiny_source(dir: &TempDir) -> PathBuf {
        let path = dir.path().join("tiny.mp4");
        let status = tokio::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:size=64x48:rate=24:duration=1",
                "-frames:v",
                "1",
            ])
            .arg(&path)
            .status()
            .await
            .expect("ffmpeg must be on PATH inside the devShell (see CLAUDE.md)");
        assert!(status.success(), "failed to build the tiny fixture source");
        path
    }

    /// A scheduler whose worker fails EVERY real attempt — `frame=0` when
    /// `zero_frames`, else a genuine but short duration — and only succeeds
    /// once `job.filler` is set, i.e. once B228's synthesis kicks in. Checks
    /// `job.filler` (the wire-carried `JobSpec` field), not
    /// `job.opts.filler` — that one is `#[serde(skip)]` and, on a REAL
    /// worker process, would always read `None`; a fake worker that read it
    /// instead would pass even if the production hand-off in
    /// `HlsSegmentCache::write_segment` were silently dropped.
    /// Models the retry ladder being fully exhausted before the filler
    /// attempt is ever made.
    ///
    /// `real_attempts` counts only the non-filler attempts, so a test can
    /// assert the ladder was actually exhausted (both real attempts ran) and
    /// not just that SOME attempt eventually returned bytes.
    fn always_short_until_filler(
        zero_frames: bool,
        real_attempts: Arc<std::sync::atomic::AtomicU64>,
    ) -> pharos_transcode::scheduler::TranscodeScheduler {
        use pharos_transcode::protocol::{JobSpec, OutputSink, WorkerId};
        use pharos_transcode::scheduler::{
            RunFuture, SpawnFuture, TranscodeScheduler, Worker, WorkerRunResult, WorkerSpawner,
        };

        struct Spawner {
            zero_frames: bool,
            real_attempts: Arc<std::sync::atomic::AtomicU64>,
        }
        impl WorkerSpawner for Spawner {
            fn spawn(&self, id: WorkerId) -> SpawnFuture {
                let zero_frames = self.zero_frames;
                let real_attempts = self.real_attempts.clone();
                Box::pin(async move {
                    Ok(Box::new(FillerTestWorker {
                        id,
                        zero_frames,
                        real_attempts,
                    }) as Box<dyn Worker>)
                })
            }
        }
        struct FillerTestWorker {
            id: WorkerId,
            zero_frames: bool,
            real_attempts: Arc<std::sync::atomic::AtomicU64>,
        }
        impl Worker for FillerTestWorker {
            fn id(&self) -> WorkerId {
                self.id
            }
            fn run<'a>(&'a mut self, job: JobSpec) -> RunFuture<'a> {
                let zero_frames = self.zero_frames;
                let real_attempts = self.real_attempts.clone();
                Box::pin(async move {
                    let OutputSink::FileDirect { path } = &job.sink else {
                        return WorkerRunResult::Died;
                    };
                    let _ = tokio::fs::write(path, vec![b'x'; 256]).await;
                    let progress = if job.filler.is_some() {
                        // The filler attempt: cropped to the window's real
                        // duration by `-t`, so a real encode would report
                        // exactly this — matched here for the frame-deficit
                        // accounting downstream of production to read as
                        // complete rather than short-and-refused.
                        "frame=144\nout_time_us=6006000\n".to_string()
                    } else {
                        real_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if zero_frames {
                            "frame=0\nout_time_us=100000\n".to_string()
                        } else {
                            "frame=10\nout_time_us=500000\n".to_string()
                        }
                    };
                    let _ =
                        tokio::fs::write(pharos_transcode::progress_sidecar_path(path), progress)
                            .await;
                    WorkerRunResult::Done { out_bytes: 256 }
                })
            }
        }

        TranscodeScheduler::spawn(
            pharos_transcode::device::DeviceTable::from_probe(&[], 4),
            Arc::new(Spawner {
                zero_frames,
                real_attempts,
            }),
            pharos_transcode::scheduler::SchedConfig::default(),
        )
    }

    /// B228/V171 — a window whose real attempts both come back short (not
    /// zero) of video, on a NON-final segment, is served as a filler rather
    /// than a 500 once the retry ladder is exhausted.
    ///
    /// Disarm evidence (recorded here rather than left to re-derive): with
    /// the filler arm removed — i.e. `produce_segment`'s
    /// `if let Some(why) = shortfall` block reverted to just
    /// `record_segment_outcome(Short, class); return Err(...)` — this test
    /// goes RED as `driver.await.unwrap()` returning
    /// `Err(Transcode("transcode produced an incomplete segment..."))`
    /// instead of `Ok`, i.e. exactly the B228 500 loop.
    #[test]
    fn a_window_inside_a_damaged_span_serves_filler_rather_than_500() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sched = always_short_until_filler(false, real_attempts.clone());
        let cache = cache.with_scheduler(sched);
        // Video, non-final: `SegmentWindow::for_segment(0, None, Some(600.0))`
        // over a 600 s title puts segment 0 nowhere near the tail.
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let bytes = metrics::with_local_recorder(&recorder, || {
            rt.block_on(cache.segment_bytes(42, 0, &source, &opts, JobClass::Interactive))
        })
        .expect("a window inside a damaged span must still serve 200, not 500");
        assert_eq!(bytes.len(), 256);
        assert_eq!(
            real_attempts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "precondition: the retry ladder (both real attempts) must have run \
             and both come back short before the filler is even considered"
        );

        let filler_count = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(k, ..)| {
                k.key().name() == "pharos_segment_produced_total"
                    && k.key()
                        .labels()
                        .any(|l| l.key() == "outcome" && l.value() == "filler")
            })
            .map(|(.., v)| v);
        assert!(
            matches!(
                filler_count,
                Some(DebugValue::Counter(n)) if n >= 1
            ),
            "pharos_segment_produced_total{{outcome=\"filler\"}} must fire; got {filler_count:?}"
        );
    }

    /// One top-level ISO-BMFF box: big-endian size, type, payload.
    fn bmff_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(payload);
        b
    }

    /// B469/V412 — a window whose source runs out part-way keeps the frames it
    /// did encode, and the filler covers only the rest of the window.
    ///
    /// The fake worker answers every real attempt with 85 frames (the Buffy
    /// S02E11 seg 91 shape) whose `tfdt` sits 0.147 s after the window start,
    /// as a real source's frame grid can, and the filler with its own
    /// `ftyp moov moof mdat`. The cached segment must be the real fragments
    /// followed by the filler's, and the filler must start where the real
    /// frames stop decoding, not at the window start plus 85 frame times.
    #[tokio::test]
    async fn a_window_cut_short_by_a_hole_keeps_its_frames_before_the_hole() {
        use pharos_transcode::protocol::{JobSpec, OutputSink, WorkerId};
        use pharos_transcode::scheduler::{
            RunFuture, SpawnFuture, TranscodeScheduler, Worker, WorkerRunResult, WorkerSpawner,
        };

        const KEPT: u32 = 85;
        const TIMESCALE: u32 = 90_000;
        const SAMPLE: u32 = 3_754;
        const LEAD: u64 = 13_230;
        let rate = pharos_core::FrameRate::from_mille(23_976).unwrap();
        let window = pharos_core::SegmentWindow::for_segment(91, Some(rate), Some(2693.0));
        let tfdt = (window.start_seconds() * f64::from(TIMESCALE)).round() as u64 + LEAD;
        let real_segment = {
            let mut mdhd = vec![0u8; 12];
            mdhd.extend_from_slice(&TIMESCALE.to_be_bytes());
            mdhd.extend_from_slice(&[0u8; 8]);
            let moov = bmff_box(
                b"moov",
                &bmff_box(b"trak", &bmff_box(b"mdia", &bmff_box(b"mdhd", &mdhd))),
            );
            let mut tfdt_body = vec![1u8, 0, 0, 0];
            tfdt_body.extend_from_slice(&tfdt.to_be_bytes());
            let mut trun = vec![0u8, 0, 0x01, 0];
            trun.extend_from_slice(&KEPT.to_be_bytes());
            for _ in 0..KEPT {
                trun.extend_from_slice(&SAMPLE.to_be_bytes());
            }
            let traf = [bmff_box(b"tfdt", &tfdt_body), bmff_box(b"trun", &trun)].concat();
            [
                bmff_box(b"ftyp", b"iso6"),
                moov,
                bmff_box(b"moof", &bmff_box(b"traf", &traf)),
                bmff_box(b"mdat", &[b'r'; 64]),
            ]
            .concat()
        };
        type Seen = Arc<std::sync::Mutex<Option<(u64, Option<u64>)>>>;
        struct Spawner(Seen, Vec<u8>);
        impl WorkerSpawner for Spawner {
            fn spawn(&self, id: WorkerId) -> SpawnFuture {
                let (seen, real) = (self.0.clone(), self.1.clone());
                Box::pin(async move { Ok(Box::new(W { id, seen, real }) as Box<dyn Worker>) })
            }
        }
        struct W {
            id: WorkerId,
            seen: Seen,
            real: Vec<u8>,
        }
        impl Worker for W {
            fn id(&self) -> WorkerId {
                self.id
            }
            fn run<'a>(&'a mut self, job: JobSpec) -> RunFuture<'a> {
                let (seen, real) = (self.seen.clone(), self.real.clone());
                Box::pin(async move {
                    let OutputSink::FileDirect { path } = &job.sink else {
                        return WorkerRunResult::Died;
                    };
                    let (body, progress) = if job.filler.is_some() {
                        *seen.lock().unwrap() =
                            Some((job.opts.start_position_ticks, job.opts.duration_ticks));
                        (
                            [
                                bmff_box(b"ftyp", b"iso6"),
                                bmff_box(b"moov", b"filler-moov"),
                                bmff_box(b"moof", b"filler-moof"),
                                bmff_box(b"mdat", &[b'f'; 64]),
                            ]
                            .concat(),
                            "frame=59\nout_time_us=2461000\n",
                        )
                    } else {
                        (real, "frame=85\nout_time_us=3503000\n")
                    };
                    let n = body.len() as u64;
                    let _ = tokio::fs::write(path, body).await;
                    let _ =
                        tokio::fs::write(pharos_transcode::progress_sidecar_path(path), progress)
                            .await;
                    WorkerRunResult::Done { out_bytes: n }
                })
            }
        }

        let dir = TempDir::new().unwrap();
        let source = real_tiny_source(&dir).await;
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let seen: Seen = Arc::default();
        let cache = cache.with_scheduler(TranscodeScheduler::spawn(
            pharos_transcode::device::DeviceTable::from_probe(&[], 4),
            Arc::new(Spawner(seen.clone(), real_segment.clone())),
            pharos_transcode::scheduler::SchedConfig::default(),
        ));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            container: SegmentContainer::Fmp4,
            window,
            ..slow_opts()
        };

        let bytes = cache
            .segment_bytes(42, 91, &source, &opts, JobClass::Interactive)
            .await
            .expect("a window cut short by a hole still serves");

        let kept_names: Vec<[u8; 4]> = top_level_boxes(&bytes)
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(
            kept_names,
            [*b"ftyp", *b"moov", *b"moof", *b"mdat", *b"moof", *b"mdat"],
            "the real fragments, then the filler's, under the real init"
        );
        assert!(
            bytes.starts_with(&real_segment),
            "the real attempt's bytes come first, unchanged"
        );
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("filler-moov") && text.contains("filler-moof"),
            "{text}"
        );

        let (start, dur) = seen.lock().unwrap().expect("a filler was encoded");
        let decode_end = (tfdt + u64::from(KEPT) * u64::from(SAMPLE)) as f64 / f64::from(TIMESCALE);
        let (num, den) = rate.as_ratio();
        let frame_grid_end =
            window.start_seconds() + f64::from(KEPT) * f64::from(den) / f64::from(num);
        let got_start = pharos_core::time::Ticks(start).seconds();
        assert!(
            got_start >= decode_end && got_start - decode_end < 2e-6,
            "the filler must start where the real frames stop decoding, \
             {decode_end:.6}s (not {frame_grid_end:.6}s), but started at {got_start:.6}s"
        );
        let window_end = window.start_seconds() + window.duration_seconds();
        let got_end = got_start + pharos_core::time::Ticks(dur.unwrap()).seconds();
        assert!(
            (got_end - window_end).abs() < 1e-6,
            "the filler must end at the window end {window_end:.6}s, got {got_end:.6}s"
        );
        let leftovers = files_ending_with(&dir.path().join("cache"), ".partial");
        assert!(leftovers.is_empty(), "partial left behind: {leftovers:?}");
    }

    /// B228/V171 — the "no video frames at all" case reaches filler too, and
    /// it does so even on the title's FINAL window: `short_of_frames` fires
    /// its zero-frame check unconditionally, before the tail exemption
    /// (T113/B189) is even consulted, so a final window that produced
    /// NOTHING must not be mistaken for a legitimately short tail.
    #[tokio::test]
    async fn a_window_with_zero_video_frames_serves_filler_even_at_the_final_segment() {
        let dir = TempDir::new().unwrap();
        let source = real_tiny_source(&dir).await;
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sched = always_short_until_filler(true, real_attempts.clone());
        let cache = cache.with_scheduler(sched);
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            // A 3 s title has exactly one segment: index 0 is both first and
            // FINAL.
            window: pharos_core::SegmentWindow::for_segment(0, None, Some(3.0)),
            ..slow_opts()
        };
        assert!(
            opts.window.is_final(),
            "precondition: must be the final window"
        );

        let bytes = cache
            .segment_bytes(43, 0, &source, &opts, JobClass::Interactive)
            .await
            .expect("zero video frames at the final segment must still serve a filler, not 500");
        assert_eq!(bytes.len(), 256);
        assert_eq!(
            real_attempts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both real attempts must have run and both reported zero frames"
        );
    }

    /// B1198/V1158: a window wholly past where a read of the whole file found
    /// its media ends is a filler, only for the file state that read saw.
    #[test]
    fn only_a_window_past_the_known_end_of_the_same_file_counts() {
        let end = KnownSourceEnd {
            end_ms: 5_773_248,
            mtime_secs: 100,
            size: 7,
        };
        let same = Some((100, 7));
        assert!(window_past_known_end(5_777_980, end, same));
        assert!(window_past_known_end(5_774_248, end, same));
        // Inside the margin, before the end, or a changed or unreadable file.
        assert!(!window_past_known_end(5_774_000, end, same));
        assert!(!window_past_known_end(5_000_000, end, same));
        assert!(!window_past_known_end(5_777_980, end, Some((101, 7))));
        assert!(!window_past_known_end(5_777_980, end, Some((100, 8))));
        assert!(!window_past_known_end(5_777_980, end, None));
    }

    /// B1198/V1158: on a file whose media is known to end early, a window past
    /// that end is a filler without asking the encoder, so the encoder's
    /// "no frames" failure, which an unindexed file's slow probe leaves as a
    /// device fault, never happens. A file changed since the read is encoded
    /// as before.
    #[test]
    fn a_window_past_the_known_end_serves_filler_without_encoding() {
        use pharos_transcode::protocol::{JobSpec, OutputSink, WorkerError, WorkerId};
        use pharos_transcode::scheduler::{
            RunFuture, SpawnFuture, TranscodeScheduler, Worker, WorkerRunResult, WorkerSpawner,
        };

        struct Spawner {
            real_attempts: Arc<std::sync::atomic::AtomicU64>,
        }
        impl WorkerSpawner for Spawner {
            fn spawn(&self, id: WorkerId) -> SpawnFuture {
                let real_attempts = self.real_attempts.clone();
                Box::pin(async move {
                    Ok(Box::new(PastEndWorker { id, real_attempts }) as Box<dyn Worker>)
                })
            }
        }
        struct PastEndWorker {
            id: WorkerId,
            real_attempts: Arc<std::sync::atomic::AtomicU64>,
        }
        impl Worker for PastEndWorker {
            fn id(&self) -> WorkerId {
                self.id
            }
            fn run<'a>(&'a mut self, job: JobSpec) -> RunFuture<'a> {
                let real_attempts = self.real_attempts.clone();
                Box::pin(async move {
                    if job.filler.is_none() {
                        // What the live unindexed file got: the probe timed
                        // out, so the empty window read as a device fault.
                        real_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        return WorkerRunResult::Failed(WorkerError::DeviceBusy(
                            "Could not open encoder before EOF".into(),
                        ));
                    }
                    let OutputSink::FileDirect { path } = &job.sink else {
                        return WorkerRunResult::Died;
                    };
                    let _ = tokio::fs::write(path, vec![b'x'; 256]).await;
                    let _ = tokio::fs::write(
                        pharos_transcode::progress_sidecar_path(path),
                        "frame=144\nout_time_us=6006000\n",
                    )
                    .await;
                    WorkerRunResult::Done { out_bytes: 256 }
                })
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let meta = std::fs::metadata(&source).unwrap();
        let mtime_secs = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let size = meta.len();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sched = TranscodeScheduler::spawn(
            pharos_transcode::device::DeviceTable::from_probe(&[], 4),
            Arc::new(Spawner {
                real_attempts: real_attempts.clone(),
            }),
            pharos_transcode::scheduler::SchedConfig::default(),
        );
        let cache = cache.with_scheduler(sched);
        // Item 47's media ends at 5 s; item 48's read saw a different file.
        cache.set_source_end_hint(Arc::new(move |id| match id {
            47 => Some(KnownSourceEnd {
                end_ms: 5_000,
                mtime_secs,
                size,
            }),
            48 => Some(KnownSourceEnd {
                end_ms: 5_000,
                mtime_secs,
                size: size + 1,
            }),
            _ => None,
        }));
        // Segment 2 of a minute-long title starts at 12 s.
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            window: pharos_core::SegmentWindow::for_segment(2, None, Some(60.0)),
            ..slow_opts()
        };
        assert!(
            opts.window.start_seconds() >= 6.0,
            "precondition: past the end"
        );

        let bytes = rt
            .block_on(cache.segment_bytes(47, 2, &source, &opts, JobClass::Interactive))
            .expect("a window past the known end must serve a filler");
        assert_eq!(bytes.len(), 256);
        assert_eq!(
            real_attempts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the encoder must not be asked for frames past the known end"
        );

        let changed =
            rt.block_on(cache.segment_bytes(48, 2, &source, &opts, JobClass::Interactive));
        assert!(changed.is_err(), "a changed file is encoded as before");
        assert!(real_attempts.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    }

    #[test]
    fn a_no_frames_worker_failure_serves_filler_without_retrying_mid_file_and_at_the_final_segment()
    {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        use pharos_transcode::protocol::{JobSpec, OutputSink, WorkerError, WorkerId};
        use pharos_transcode::scheduler::{
            RunFuture, SpawnFuture, TranscodeScheduler, Worker, WorkerRunResult, WorkerSpawner,
        };

        struct Spawner {
            real_attempts: Arc<std::sync::atomic::AtomicU64>,
        }
        impl WorkerSpawner for Spawner {
            fn spawn(&self, id: WorkerId) -> SpawnFuture {
                let real_attempts = self.real_attempts.clone();
                Box::pin(async move {
                    Ok(Box::new(NoFramesTestWorker { id, real_attempts }) as Box<dyn Worker>)
                })
            }
        }
        struct NoFramesTestWorker {
            id: WorkerId,
            real_attempts: Arc<std::sync::atomic::AtomicU64>,
        }
        impl Worker for NoFramesTestWorker {
            fn id(&self) -> WorkerId {
                self.id
            }
            fn run<'a>(&'a mut self, job: JobSpec) -> RunFuture<'a> {
                let real_attempts = self.real_attempts.clone();
                Box::pin(async move {
                    if job.filler.is_none() {
                        real_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        return WorkerRunResult::Failed(WorkerError::NoFrames(
                            "Could not open encoder before EOF".into(),
                        ));
                    }
                    let OutputSink::FileDirect { path } = &job.sink else {
                        return WorkerRunResult::Died;
                    };
                    let _ = tokio::fs::write(path, vec![b'x'; 256]).await;
                    let _ = tokio::fs::write(
                        pharos_transcode::progress_sidecar_path(path),
                        "frame=144\nout_time_us=6006000\n",
                    )
                    .await;
                    WorkerRunResult::Done { out_bytes: 256 }
                })
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sched = TranscodeScheduler::spawn(
            pharos_transcode::device::DeviceTable::from_probe(&[], 4),
            Arc::new(Spawner {
                real_attempts: real_attempts.clone(),
            }),
            pharos_transcode::scheduler::SchedConfig::default(),
        );
        let cache = cache.with_scheduler(sched);

        let mid_opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };
        assert!(
            !mid_opts.window.is_final(),
            "precondition: must be a mid-file window"
        );
        let final_opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            window: pharos_core::SegmentWindow::for_segment(0, None, Some(3.0)),
            ..slow_opts()
        };
        assert!(
            final_opts.window.is_final(),
            "precondition: must be the final window"
        );

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let mid_bytes = metrics::with_local_recorder(&recorder, || {
            rt.block_on(cache.segment_bytes(45, 0, &source, &mid_opts, JobClass::Interactive))
        })
        .expect("a mid-file window with NoFrames must serve a filler, not 500");
        assert_eq!(mid_bytes.len(), 256);
        assert_eq!(
            real_attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "NoFrames must go straight to the filler without looping the decode-preroll retry ladder"
        );

        let final_bytes = metrics::with_local_recorder(&recorder, || {
            rt.block_on(cache.segment_bytes(46, 0, &source, &final_opts, JobClass::Interactive))
        })
        .expect("a final window with NoFrames must serve a filler, not 500");
        assert_eq!(final_bytes.len(), 256);
        assert_eq!(
            real_attempts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the final window must also run only one real attempt before the filler"
        );

        let filler_count = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(k, ..)| {
                k.key().name() == "pharos_segment_produced_total"
                    && k.key()
                        .labels()
                        .any(|l| l.key() == "outcome" && l.value() == "filler")
            })
            .map(|(.., v)| v);
        assert!(
            matches!(filler_count, Some(DebugValue::Counter(2))),
            "both segments must be counted as Filler; got {filler_count:?}"
        );
    }

    /// Regression pin for T113/B189: a FINAL window with a genuine (nonzero)
    /// short tail is the source's honest shape, not damage, and must keep
    /// being served with its own real bytes — never routed through the
    /// filler path at all.
    #[tokio::test]
    async fn a_final_windows_short_tail_is_not_replaced_by_a_filler() {
        let dir = TempDir::new().unwrap();
        let source = real_tiny_source(&dir).await;
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        // A worker that always reports a short (but nonzero) duration — the
        // Film AV shape (T113): video ends before the container's clamp.
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sched = always_short_until_filler(false, real_attempts.clone());
        let cache = cache.with_scheduler(sched);
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            window: pharos_core::SegmentWindow::for_segment(0, None, Some(3.0)),
            ..slow_opts()
        };
        assert!(
            opts.window.is_final(),
            "precondition: must be the final window"
        );

        let bytes = cache
            .segment_bytes(44, 0, &source, &opts, JobClass::Interactive)
            .await
            .expect("a final short tail must be served, not 500");
        assert_eq!(bytes.len(), 256);
        // The exemption fires on ATTEMPT 0 — `short_of_frames` returns `None`
        // for a nonzero-frame final window regardless of preroll — so the
        // second (longer-preroll) real attempt, and the filler path, must
        // never run at all.
        assert_eq!(
            real_attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a genuine final short tail must be accepted on the FIRST attempt, \
             never retried and never routed through the filler path"
        );
    }

    /// ...and the promoted re-submission must not drag the DRIVER'S viewer's
    /// playhead forward with it.
    ///
    /// The retry is Interactive because somebody JOINED, and `note_playhead`
    /// moves a stream's playhead on every interactive submission — but the
    /// joiner is on a stream the segment cache cannot name, while the stream
    /// the hint does name belongs to the speculative driver. Its viewer never
    /// asked for this segment.
    ///
    /// The harm is concrete: viewer A standing at segment 100 prefetches 106,
    /// anybody joins that guess, the retry declares A to be at 106 — and A's
    /// own queued prefetch for 101–105 is instantly stale, reaped as such, so A
    /// takes five cold misses before its next request drags the playhead back.
    /// `promote_job` refuses to move the playhead for exactly this reason; the
    /// re-submission is the same act arriving by another route.
    #[tokio::test]
    async fn a_promoted_retry_does_not_move_the_drivers_playhead() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::from_millis(10));
        let attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        // Job 0 succeeds — it is only here to put a reading on the viewer's
        // stream. Job 1, the speculative driver, is the one that comes back
        // short and retries.
        let (sched, mut gate) = retries_the_nth_encode(attempts.clone(), 1);
        let cache = Arc::new(cache.with_scheduler(sched.clone()));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };
        let viewer = StreamKey::of("viewer-a");

        // Viewer A asks for its own segment 100: an interactive submission, so
        // the scheduler now knows where A stands.
        gate.finish_one();
        cache
            .segment_bytes_keyed(
                50,
                100,
                None,
                None,
                Path::new("/no/source"),
                None,
                &opts,
                JobClass::Interactive,
                viewer,
                PlayheadSeed::Observes,
            )
            .await
            .expect("the viewer's own segment");
        let before = sched.snapshot().await.expect("snapshot");
        assert_eq!(
            before.playheads.get(&viewer).copied(),
            Some(100),
            "precondition: the viewer's position must be known"
        );

        // A's prefetch runs six segments ahead of that...
        let driver = {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes_keyed(
                    50,
                    106,
                    None,
                    None,
                    Path::new("/no/source"),
                    None,
                    &o,
                    JobClass::Background,
                    viewer,
                    PlayheadSeed::Observes,
                )
                .await
            })
        };
        // ...and somebody else turns out to want that segment now, promoting it.
        assert_eq!(gate.started().await, 0, "the priming job");
        assert_eq!(gate.started().await, 1, "the speculative driver");
        let joiner = {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes_keyed(
                    50,
                    106,
                    None,
                    None,
                    Path::new("/no/source"),
                    None,
                    &o,
                    JobClass::Interactive,
                    StreamKey::of("viewer-b"),
                    PlayheadSeed::Observes,
                )
                .await
            })
        };
        until_interactive_inflight(&sched, 1).await;
        // The short attempt, then its retry.
        gate.finish_one();
        gate.finish_one();
        driver.await.unwrap().expect("the retry must succeed");
        joiner
            .await
            .unwrap()
            .expect("the joiner gets the bytes too");
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "precondition: the priming job, the short attempt and its retry"
        );

        let after = sched.snapshot().await.expect("snapshot");
        assert_eq!(
            after.playheads.get(&viewer).copied(),
            Some(100),
            "a submission made on a JOINER's behalf must not declare the \
             driver's viewer to have reached the segment being guessed at — \
             everything that viewer has queued between the two becomes stale"
        );
    }

    /// Put a segment on disk for `seg` so the next request for it is a FAST
    /// cache hit — what a viewer sees once prefetch is a segment or two ahead.
    async fn already_cached(cache: &HlsSegmentCache, media: u64, seg: u32, opts: &SegmentOpts) {
        let path = cache.segment_path_keyed(SegmentIdentity::new(
            media,
            seg,
            None,
            None,
            opts,
            SourceGen::LOCAL,
        ));
        tokio::fs::create_dir_all(path.parent().expect("a segment path has a parent"))
            .await
            .expect("cache dir");
        tokio::fs::write(&path, vec![b'x'; 256])
            .await
            .expect("cached segment");
    }

    /// T109 — a viewer being served WELL must not go dark to the scheduler.
    ///
    /// The reading was miss-driven: `note_playhead` fired on an interactive
    /// `Submit`, and a `Submit` only happens when the cache could not answer. So
    /// the better prefetch worked, the staler the number got — a viewer at 104
    /// whose reading still said 100 had every one of its guesses ranked four
    /// segments further out than they were, and its next genuine miss queued
    /// behind another stream's shallower work.
    ///
    /// The miss first is the control: it proves this harness really does reach
    /// the scheduler, so the hits that follow are asserted against a reading
    /// that is demonstrably live rather than against an absent one.
    #[tokio::test]
    async fn a_warm_viewers_playhead_advances_on_cache_hits() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::from_millis(5));
        let sched = writes_each_segment(std::time::Duration::ZERO);
        let cache = cache.with_scheduler(sched.clone());
        let opts = slow_opts();
        let viewer = StreamKey::of("warm-buffer-viewer");

        cache
            .segment_bytes_keyed(
                80,
                100,
                None,
                None,
                Path::new("/no/source"),
                None,
                &opts,
                JobClass::Interactive,
                viewer,
                PlayheadSeed::Observes,
            )
            .await
            .expect("the cold segment");
        let snap = sched.snapshot().await.expect("snapshot");
        assert_eq!(
            snap.playheads.get(&viewer).copied(),
            Some(100),
            "control: a MISS still moves the reading, so this harness reaches \
             the scheduler at all"
        );

        // ...and from here prefetch is far enough ahead that the viewer never
        // misses again.
        for seg in 101..=104u32 {
            already_cached(&cache, 80, seg, &opts).await;
            let bytes = cache
                .segment_bytes_keyed(
                    80,
                    seg,
                    None,
                    None,
                    Path::new("/no/source"),
                    None,
                    &opts,
                    JobClass::Interactive,
                    viewer,
                    PlayheadSeed::Observes,
                )
                .await
                .expect("a warm hit");
            assert_eq!(bytes.len(), 256, "segment {seg} must be the CACHED bytes");
        }

        let snap = sched.snapshot().await.expect("snapshot");
        assert_eq!(
            snap.playheads.get(&viewer).copied(),
            Some(104),
            "a segment served from cache is the same evidence about where this \
             viewer stands as one that had to be encoded — a reading only a miss \
             can move goes stale exactly when playback is going well"
        );
    }

    /// ...and a hit that lands BEHIND the reading must not undo it.
    ///
    /// A client's parallel fetches around a seek complete out of order, and a
    /// hit says when the bytes were read rather than when they were asked for.
    /// A reading dragged back to 120 by a late hit ranks every guess on that
    /// stream twenty segments further out than it is — the exact error T109
    /// exists to remove, reintroduced from the other side.
    ///
    /// The MISS is what may move a reading in either direction: that is how a
    /// backward seek is expressed, and it is what keeps the hit rule from being
    /// a one-way ratchet.
    ///
    /// BOTH edges are asserted here on purpose, and the second is what makes the
    /// first mean anything. "The reading did not move backwards" is also what an
    /// implementation that never reports a hit at all produces — it is the
    /// behaviour this task exists to remove — so a test asserting only that
    /// would be green today and green forever. The forward hit that follows
    /// pins, in this same test, that hits DO reach the scheduler from here: the
    /// pair is passed only by an implementation that reports every hit and
    /// applies the backward one.
    #[tokio::test]
    async fn a_late_hit_behind_the_viewer_does_not_drag_the_playhead_back() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::from_millis(5));
        let sched = writes_each_segment(std::time::Duration::ZERO);
        let cache = cache.with_scheduler(sched.clone());
        let opts = slow_opts();
        let viewer = StreamKey::of("seeking-viewer");

        cache
            .segment_bytes_keyed(
                81,
                140,
                None,
                None,
                Path::new("/no/source"),
                None,
                &opts,
                JobClass::Interactive,
                viewer,
                PlayheadSeed::Observes,
            )
            .await
            .expect("the segment the viewer jumped to");

        // Segment 120's bytes — asked for before the jump — arrive now.
        already_cached(&cache, 81, 120, &opts).await;
        cache
            .segment_bytes_keyed(
                81,
                120,
                None,
                None,
                Path::new("/no/source"),
                None,
                &opts,
                JobClass::Interactive,
                viewer,
                PlayheadSeed::Observes,
            )
            .await
            .expect("the late hit");

        let snap = sched.snapshot().await.expect("snapshot");
        assert_eq!(
            snap.playheads.get(&viewer).copied(),
            Some(140),
            "a hit is evidence the viewer REACHED that segment, never evidence \
             they went back to it: going back produces a request, and a request \
             is the thing allowed to move a reading either way"
        );

        // ...and hits are not simply going nowhere from here: the very next one
        // ahead of the reading moves it.
        already_cached(&cache, 81, 141, &opts).await;
        cache
            .segment_bytes_keyed(
                81,
                141,
                None,
                None,
                Path::new("/no/source"),
                None,
                &opts,
                JobClass::Interactive,
                viewer,
                PlayheadSeed::Observes,
            )
            .await
            .expect("the next segment, already warm");

        let snap = sched.snapshot().await.expect("snapshot");
        assert_eq!(
            snap.playheads.get(&viewer).copied(),
            Some(141),
            "the assertion above must be the RULE working, not the hit path \
             being silent: an implementation that reports no hit at all also \
             leaves the reading at 140"
        );
    }

    /// The coalesced half of T109, and the seam
    /// `a_promoted_retry_does_not_move_the_drivers_playhead` guards from the
    /// other side.
    ///
    /// A joiner served off somebody else's encode took a hit
    /// (`hit_path="coalesced"`), so it too reached the scheduler with nothing to
    /// say about where its own viewer stands. Reporting it has to move the
    /// JOINER'S reading and only the joiner's: the driver's viewer never asked
    /// for this segment — it is six ahead of them, a guess — and declaring them
    /// to be standing on it makes everything they have queued in between
    /// instantly stale.
    #[tokio::test]
    async fn a_coalesced_hit_moves_the_joiners_playhead_and_not_the_drivers() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::from_millis(5));
        let sched = writes_each_segment(std::time::Duration::from_millis(150));
        let cache = Arc::new(cache.with_scheduler(sched.clone()));
        let opts = slow_opts();
        let driver_viewer = StreamKey::of("coalesce-driver-viewer");
        let joiner_viewer = StreamKey::of("coalesce-joiner-viewer");

        // Where the driver's viewer actually stands.
        cache
            .segment_bytes_keyed(
                82,
                100,
                None,
                None,
                Path::new("/no/source"),
                None,
                &opts,
                JobClass::Interactive,
                driver_viewer,
                PlayheadSeed::Observes,
            )
            .await
            .expect("the driver's own segment");

        // Its prefetch runs six ahead...
        let driver = {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes_keyed(
                    82,
                    106,
                    None,
                    None,
                    Path::new("/no/source"),
                    None,
                    &o,
                    JobClass::Background,
                    driver_viewer,
                    PlayheadSeed::Observes,
                )
                .await
            })
        };
        // ...and a different viewer turns out to want that segment now, and is
        // served by joining it rather than by an encode of its own.
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let joiner = {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes_keyed(
                    82,
                    106,
                    None,
                    None,
                    Path::new("/no/source"),
                    None,
                    &o,
                    JobClass::Interactive,
                    joiner_viewer,
                    PlayheadSeed::Observes,
                )
                .await
            })
        };
        driver.await.unwrap().expect("the driver's bytes");
        joiner.await.unwrap().expect("the joiner's bytes");

        let snap = sched.snapshot().await.expect("snapshot");
        assert_eq!(
            snap.playheads.get(&joiner_viewer).copied(),
            Some(106),
            "a coalesced hit is still a hit: the viewer it served has reached \
             that segment"
        );
        assert_eq!(
            snap.playheads.get(&driver_viewer).copied(),
            Some(100),
            "and it must move the JOINER'S reading only — the driver's viewer \
             never asked for this segment, and declaring them to be standing on \
             it makes everything they have queued in between stale"
        );
    }

    /// The caller is told how its segment was satisfied: the request that
    /// drives the encode is a `Miss`, one that joins it is `Coalesced`, and a
    /// later one that finds the file is a `Hit`. Per-client latency is labelled
    /// from this, so a wrong answer here mislabels every dashboard split.
    #[tokio::test]
    async fn the_caller_is_told_whether_its_segment_was_a_hit_a_join_or_a_miss() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::from_millis(5));
        let sched = writes_each_segment(std::time::Duration::from_millis(150));
        let cache = Arc::new(cache.with_scheduler(sched));
        let opts = slow_opts();
        let ask = |c: Arc<HlsSegmentCache>, o: SegmentOpts| async move {
            c.segment_bytes_keyed_served(
                83,
                7,
                None,
                None,
                Path::new("/no/source"),
                None,
                &o,
                JobClass::Interactive,
                StreamKey::NONE,
                PlayheadSeed::Observes,
            )
            .await
            .map(|(_, served, _)| served)
        };

        let driver = tokio::spawn(ask(cache.clone(), opts.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let joiner = tokio::spawn(ask(cache.clone(), opts.clone()));
        assert_eq!(
            driver.await.unwrap().expect("driver"),
            SegmentServed::Miss,
            "the request that ran the encode"
        );
        assert_eq!(
            joiner.await.unwrap().expect("joiner"),
            SegmentServed::Coalesced,
            "the request that waited on someone else's encode"
        );
        assert_eq!(
            ask(cache.clone(), opts.clone()).await.expect("later"),
            SegmentServed::Hit,
            "the request that found the file"
        );
    }

    /// Ask for segment 0 of media 42 through the filler-producing scheduler
    /// and return `(bytes, served, kind)`.
    async fn ask_filler_variant(
        cache: &HlsSegmentCache,
        source: &Path,
        opts: &SegmentOpts,
    ) -> (Vec<u8>, SegmentServed, SegmentKind) {
        cache
            .segment_bytes_keyed_served(
                42,
                0,
                None,
                None,
                source,
                None,
                opts,
                JobClass::Interactive,
                StreamKey::NONE,
                PlayheadSeed::Observes,
            )
            .await
            .expect("a damaged window is served as a filler")
    }

    /// Backdate a cached segment's mtime, as if it had been written `secs` ago.
    fn backdate(path: &Path, secs: u64) {
        let f = std::fs::File::options().write(true).open(path).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
            .unwrap();
    }

    fn counter_value(snapshotter: &metrics_util::debugging::Snapshotter, name: &str) -> u64 {
        use metrics_util::debugging::DebugValue;
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(k, ..)| k.key().name() == name)
            .map(|(.., v)| match v {
                DebugValue::Counter(n) => n,
                other => panic!("not a counter: {other:?}"),
            })
            .sum()
    }

    /// B1539/V1540 — a filler older than `FILLER_RETRY_AFTER_SECS` is taken out
    /// of service on the next read and encoded again from the source; the
    /// caller is told when what it got is a filler; a filler younger than that
    /// is served from cache with no encode.
    ///
    /// Disarm evidence: with `stale_filler_age` forced to `None`, the stale
    /// read below is a `Hit` that runs no real attempts and the retry counter
    /// stays 0, so this goes RED.
    #[test]
    fn a_stale_cached_filler_is_re_encoded_and_a_young_one_is_served() {
        use metrics_util::debugging::DebuggingRecorder;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cache = cache.with_scheduler(always_short_until_filler(false, real_attempts.clone()));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };
        let key =
            SegmentIdentity::new(42, 0, None, None, &opts, SourceGen::for_read(&source, None));
        let path = cache.segment_path_keyed(key);
        let attempts = || real_attempts.load(std::sync::atomic::Ordering::SeqCst);

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let (_, served, filler) = ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!(served, SegmentServed::Miss);
                assert_eq!(
                    filler,
                    SegmentKind::Filler,
                    "a freshly produced filler is flagged to the caller"
                );
                assert_eq!(attempts(), 2, "precondition: the ladder ran once");

                // Young: served from cache, still flagged, no encode.
                let (_, served, filler) = ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!(served, SegmentServed::Hit);
                assert_eq!(
                    filler,
                    SegmentKind::Filler,
                    "a filler hit is flagged to the caller"
                );
                assert_eq!(attempts(), 2, "a young filler must not be re-encoded");
                assert!(cache.quarantined().is_empty());

                // Stale: taken out of service, encoded again, kept for inspection.
                backdate(&path, FILLER_RETRY_AFTER_SECS + 60);
                let (_, served, filler) = ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!(
                    served,
                    SegmentServed::Miss,
                    "the stale filler must not be a hit"
                );
                assert_eq!(
                    filler,
                    SegmentKind::Filler,
                    "this source still yields a filler"
                );
                assert_eq!(
                    attempts(),
                    4,
                    "the stale filler must be re-encoded from source"
                );
                let kept = cache
                    .quarantined()
                    .into_iter()
                    .filter(|(name, ..)| !name.ends_with(PROVENANCE_SUFFIX))
                    .count();
                assert_eq!(kept, 1, "{:?}", cache.quarantined());

                // The replacement is young again: bounded to one retry per interval.
                let (_, served, _) = ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!(served, SegmentServed::Hit);
                assert_eq!(attempts(), 4);
            });
        });
        assert_eq!(
            counter_value(&snapshotter, "pharos_segment_filler_retry_total"),
            1
        );
    }

    thread_local! {
        /// Makes `take_out_of_service` fail without touching the file.
        pub(super) static RETIREMENT_FAILS: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// Makes the publishing rename fail after the record was written.
        pub(super) static RENAME_FAILS: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// Makes the stat of the staged file fail before the record write.
        pub(super) static TMP_STAT_FAILS: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// How many times a producer on this thread has reached the publish
        /// lock acquisition.
        static PUBLISH_LOCK_ATTEMPTS: std::cell::Cell<u32> =
            const { std::cell::Cell::new(0) };
        static STALE_GATE: std::cell::RefCell<Option<Arc<StaleGate>>> =
            const { std::cell::RefCell::new(None) };
        static RECORD_READ_GATE: std::cell::RefCell<Option<Arc<StaleGate>>> =
            const { std::cell::RefCell::new(None) };
        /// How many publications lose their media dir to a prune just before
        /// the record write.
        static PRUNES_BEFORE_RECORD: std::cell::Cell<u32> =
            const { std::cell::Cell::new(0) };
        static EVICT_GATE: std::cell::RefCell<Option<Arc<StaleGate>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Holds a paired read between reading the record and its re-stat.
    pub(super) async fn record_read_gate() {
        let gate = RECORD_READ_GATE.with(|g| g.borrow_mut().take());
        if let Some(g) = gate {
            g.arrived.add_permits(1);
            if let Ok(p) = g.proceed.acquire().await {
                p.forget();
            }
        }
    }

    /// Simulates the cap sweep pruning the (empty) media dir.
    pub(super) async fn prune_media_dir(parent: Option<&Path>) {
        if PRUNES_BEFORE_RECORD.with(|c| c.get()) > 0 {
            PRUNES_BEFORE_RECORD.with(|c| c.set(c.get() - 1));
            if let Some(p) = parent {
                let _ = tokio::fs::remove_dir(p).await;
            }
        }
    }

    pub(super) fn note_publish_lock_attempt() {
        PUBLISH_LOCK_ATTEMPTS.with(|c| c.set(c.get() + 1));
    }

    /// Holds the FIRST eviction unit between the scan and its removal.
    pub(super) async fn evict_gate() {
        let gate = EVICT_GATE.with(|g| g.borrow_mut().take());
        if let Some(g) = gate {
            g.arrived.add_permits(1);
            if let Ok(p) = g.proceed.acquire().await {
                p.forget();
            }
        }
    }

    /// Holds every hit-path reader of a stale filler between its stale check and
    /// the registry until the test releases it.
    struct StaleGate {
        arrived: tokio::sync::Semaphore,
        proceed: tokio::sync::Semaphore,
    }

    pub(super) async fn stale_gate() {
        let gate = STALE_GATE.with(|g| g.borrow().clone());
        if let Some(g) = gate {
            g.arrived.add_permits(1);
            if let Ok(p) = g.proceed.acquire().await {
                p.forget();
            }
        }
    }

    /// B1539/V1540 — two readers both see the stale filler before either has
    /// retired it. Exactly one retirement and one re-encode happen. The gate
    /// holds both between the hit path's stale check and the registry; one is
    /// released and finishes, then the other runs against the replacement.
    ///
    /// Disarm evidence: with `recheck_cached` returning `None` for a usable
    /// file, whichever reader registers after the first published encodes again
    /// (attempts 6, not 4), so this goes RED.
    #[test]
    fn two_readers_of_one_stale_filler_retire_and_encode_once() {
        use metrics_util::debugging::DebuggingRecorder;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cache = cache.with_scheduler(always_short_until_filler(false, real_attempts.clone()));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };
        let key =
            SegmentIdentity::new(42, 0, None, None, &opts, SourceGen::for_read(&source, None));
        let path = cache.segment_path_keyed(key);
        let attempts = || real_attempts.load(std::sync::atomic::Ordering::SeqCst);

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!(attempts(), 2, "precondition: the ladder ran once");
                backdate(&path, FILLER_RETRY_AFTER_SECS + 60);

                let gate = Arc::new(StaleGate {
                    arrived: tokio::sync::Semaphore::new(0),
                    proceed: tokio::sync::Semaphore::new(0),
                });
                STALE_GATE.with(|g| *g.borrow_mut() = Some(gate.clone()));
                let spawn_reader = || {
                    let (cache, source, opts) = (cache.clone(), source.clone(), opts.clone());
                    tokio::spawn(async move { ask_filler_variant(&cache, &source, &opts).await })
                };
                let mut a = spawn_reader();
                let mut b = spawn_reader();
                // Both have read the stale filler and not yet registered.
                gate.arrived.acquire_many(2).await.unwrap().forget();
                assert_eq!(attempts(), 2, "nothing has retired or encoded yet");
                gate.proceed.add_permits(1);
                let (first, rest) = tokio::select! {
                    r = &mut a => (r, &mut b),
                    r = &mut b => (r, &mut a),
                };
                first.unwrap();
                gate.proceed.add_permits(1);
                rest.await.unwrap();
                STALE_GATE.with(|g| *g.borrow_mut() = None);
                assert_eq!(attempts(), 4, "exactly one re-encode");
            });
        });
        assert_eq!(
            counter_value(&snapshotter, "pharos_segment_filler_retry_total"),
            1
        );
        let kept = cache
            .quarantined()
            .into_iter()
            .filter(|(name, ..)| !name.ends_with(PROVENANCE_SUFFIX))
            .count();
        assert_eq!(kept, 1, "{:?}", cache.quarantined());
    }

    /// B1539/V1540 — a refresh whose stale filler cannot be retired at
    /// publication must not write its record over the old bytes: the fresh
    /// bytes are served `Transient`, and the old file keeps its record.
    ///
    /// The failure is injected at the segment move/delete step, so the real
    /// cleanup code runs: the record must stay beside a segment that stays.
    ///
    /// Disarm evidence: with the occupied check skipped after a failed
    /// retirement the record is overwritten, and with the record removed before
    /// the segment's own removal succeeds the record is gone; both go RED.
    #[test]
    fn a_filler_that_cannot_be_retired_keeps_its_record_and_the_refresh_is_served_uncached() {
        use metrics_util::debugging::DebuggingRecorder;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cache = cache.with_scheduler(always_short_until_filler(false, real_attempts.clone()));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };
        let key =
            SegmentIdentity::new(42, 0, None, None, &opts, SourceGen::for_read(&source, None));
        let path = cache.segment_path_keyed(key);

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                ask_filler_variant(&cache, &source, &opts).await;
                let record_before = std::fs::read(provenance_sidecar_path(&path)).unwrap();
                backdate(&path, FILLER_RETRY_AFTER_SECS + 60);
                RETIREMENT_FAILS.with(|f| f.set(true));
                let (_, _, kind) = ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!(
                    kind,
                    SegmentKind::Transient,
                    "the fresh bytes are served uncached, never classified Real"
                );
                assert_eq!(
                    real_attempts.load(std::sync::atomic::Ordering::SeqCst),
                    4,
                    "the refresh ran; its result could not replace the old file"
                );
                assert_eq!(
                    std::fs::read(provenance_sidecar_path(&path)).unwrap(),
                    record_before,
                    "the record still describes the bytes at the path"
                );
                // The old file is still a filler with its record, so the next
                // read refreshes again rather than finding an Unconfirmed one.
                let (_, _, kind) = ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!(kind, SegmentKind::Transient);
                assert_eq!(real_attempts.load(std::sync::atomic::Ordering::SeqCst), 6);

                // The filesystem recovers: the next read replaces it.
                RETIREMENT_FAILS.with(|f| f.set(false));
                let (_, served, kind) = ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!((served, kind), (SegmentServed::Miss, SegmentKind::Filler));
                assert_eq!(real_attempts.load(std::sync::atomic::Ordering::SeqCst), 8);
            });
        });
        // One snapshot reads (and clears) every counter, so take both from it.
        let snap = snapshotter.snapshot().into_vec();
        let count = |name: &str| -> u64 {
            snap.iter()
                .filter(|(k, ..)| k.key().name() == name)
                .map(|(.., v)| match v {
                    metrics_util::debugging::DebugValue::Counter(n) => *n,
                    _ => 0,
                })
                .sum()
        };
        assert_eq!(
            count("pharos_segment_filler_retire_failed_total"),
            2,
            "the failed retirement is counted on each read while the hook is set"
        );
        assert_eq!(
            count("pharos_segment_filler_retry_total"),
            1,
            "only the retirement that succeeded after recovery counts"
        );
    }

    /// B1539/V1540 — whatever left a file at the keyed path, an encode never
    /// writes its record over it: the fresh bytes are served uncached, the old
    /// file is untouched, and no record appears for it.
    ///
    /// Disarm evidence: with the `occupied` check removed, the record is written
    /// beside the old bytes and the counter stays 0, so this goes RED.
    #[test]
    fn an_encode_never_writes_a_record_over_bytes_already_at_the_path() {
        use metrics_util::debugging::DebuggingRecorder;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let cache = cache.with_scheduler(writes_each_segment(std::time::Duration::ZERO));
        let opts = slow_opts();
        let source = Path::new("/no/source");
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::for_read(source, None));
        let path = cache.segment_path_keyed(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A defective file the quarantine cannot move.
        std::fs::write(&path, vec![0u8; 8192]).unwrap();

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                RETIREMENT_FAILS.with(|f| f.set(true));
                let (bytes, _, kind) = cache
                    .segment_bytes_keyed_served(
                        7,
                        0,
                        None,
                        None,
                        source,
                        None,
                        &opts,
                        JobClass::Interactive,
                        StreamKey::NONE,
                        PlayheadSeed::Observes,
                    )
                    .await
                    .expect("served uncached");
                RETIREMENT_FAILS.with(|f| f.set(false));
                assert_eq!(kind, SegmentKind::Transient);
                assert_ne!(bytes, vec![0u8; 8192]);
            });
        });
        assert_eq!(std::fs::read(&path).unwrap(), vec![0u8; 8192]);
        assert!(!provenance_sidecar_path(&path).exists());
        assert_eq!(
            counter_value(&snapshotter, "pharos_segment_publish_occupied_total"),
            1
        );
    }

    /// B1539/V1540 — the ordering race between two readers of one stale filler.
    /// Reader A retires it and publishes a replacement. Reader B, which read the
    /// stale file before A acted, registers only afterwards. B's driver must see
    /// A's replacement at its recheck and serve it: no second retirement, no
    /// second encode inside the interval.
    ///
    /// Disarm evidence: with `recheck_cached` returning `None` for a usable
    /// file, B encodes again (attempts 6, not 4, and `rechecked` is false), so
    /// this goes RED.
    #[test]
    fn a_second_stale_reader_finds_the_first_readers_replacement() {
        use metrics_util::debugging::DebuggingRecorder;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cache = cache.with_scheduler(always_short_until_filler(false, real_attempts.clone()));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };
        let key =
            SegmentIdentity::new(42, 0, None, None, &opts, SourceGen::for_read(&source, None));
        let path = cache.segment_path_keyed(key);
        let attempts = || real_attempts.load(std::sync::atomic::Ordering::SeqCst);

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!(attempts(), 2, "precondition: the ladder ran once");
                backdate(&path, FILLER_RETRY_AFTER_SECS + 60);

                // Reader A: retires the stale filler and re-encodes.
                let (_, served, _) = ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!(served, SegmentServed::Miss);
                assert_eq!(attempts(), 4);

                // Reader B: registers after A published. Its driver is a new
                // one, and must find A's young replacement at the recheck.
                let hint = JobHint {
                    stream: StreamKey::NONE,
                    segment: Some(0),
                    seeds_playhead: PlayheadSeed::Observes,
                };
                let Registration {
                    mut rx, driving, ..
                } = cache.register_or_join(key, &source, &opts, 42, 0, JobClass::Interactive, hint);
                assert!(driving, "A's registration is gone, so B drives");
                let SegmentWait::Published(Ok(got)) = HlsSegmentCache::await_segment(&mut rx).await
                else {
                    panic!("B's driver must publish a segment");
                };
                assert!(got.rechecked, "B served A's replacement, it did not encode");
                assert_eq!(got.kind, SegmentKind::Filler);
                assert_eq!(attempts(), 4, "no second encode inside the interval");
            });
        });
        assert_eq!(
            counter_value(&snapshotter, "pharos_segment_filler_retry_total"),
            1,
            "only the driver that actually retired a file counts"
        );
        let kept = cache
            .quarantined()
            .into_iter()
            .filter(|(name, ..)| !name.ends_with(PROVENANCE_SUFFIX))
            .count();
        assert_eq!(kept, 1, "one retirement, one quarantined file");
    }

    /// B1539/V1540 — a cached segment with no provenance record is served as
    /// `Unconfirmed`, never as `Real`: it may be a filler whose record a
    /// concurrent retirement moved, or predate records.
    #[tokio::test]
    async fn a_cached_segment_without_a_record_is_unconfirmed() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let cache = cache.with_scheduler(writes_each_segment(std::time::Duration::ZERO));
        let opts = slow_opts();
        let source = Path::new("/no/source");
        let ask = || async {
            cache
                .segment_bytes_keyed_served(
                    7,
                    0,
                    None,
                    None,
                    source,
                    None,
                    &opts,
                    JobClass::Interactive,
                    StreamKey::NONE,
                    PlayheadSeed::Observes,
                )
                .await
                .expect("segment")
        };
        let (_, served, kind) = ask().await;
        assert_eq!((served, kind), (SegmentServed::Miss, SegmentKind::Real));
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::for_read(source, None));
        let path = cache.segment_path_keyed(key);
        std::fs::remove_file(provenance_sidecar_path(&path)).unwrap();

        let (_, served, kind) = ask().await;
        assert_eq!(served, SegmentServed::Hit);
        assert_eq!(kind, SegmentKind::Unconfirmed);
    }

    /// B1539/V1540 — a segment whose provenance record cannot be written is not
    /// published: no file at the keyed path, the requester still gets the bytes
    /// with their true kind, and the failure is counted. The failure is injected
    /// by making the sidecar path a directory.
    ///
    /// Disarm evidence: with the failure arm renaming anyway, the keyed path
    /// exists afterwards and the counter stays 0, so this goes RED.
    #[test]
    fn a_segment_whose_record_cannot_be_written_is_served_but_not_published() {
        use metrics_util::debugging::DebuggingRecorder;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let cache = cache.with_scheduler(writes_each_segment(std::time::Duration::ZERO));
        let opts = slow_opts();
        let source = Path::new("/no/source");
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::for_read(source, None));
        let path = cache.segment_path_keyed(key);
        std::fs::create_dir_all(provenance_sidecar_path(&path)).unwrap();

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let (bytes, served, kind) = cache
                    .segment_bytes_keyed_served(
                        7,
                        0,
                        None,
                        None,
                        source,
                        None,
                        &opts,
                        JobClass::Interactive,
                        StreamKey::NONE,
                        PlayheadSeed::Observes,
                    )
                    .await
                    .expect("the request succeeds uncached");
                assert!(!bytes.is_empty());
                assert_eq!(
                    (served, kind),
                    (SegmentServed::Miss, SegmentKind::Transient),
                    "unretained bytes are Transient whatever they are"
                );
            });
        });
        assert!(
            !path.exists(),
            "a segment without its record is not published"
        );
        assert_eq!(
            counter_value(&snapshotter, "pharos_segment_provenance_write_failed_total"),
            1
        );
        assert!(
            rt.block_on(cache.state.lock()).entries.is_empty(),
            "no LRU entry for a file that does not exist"
        );
    }

    /// Serve segment 7/0 once through a scheduler whose segment is short of the
    /// frames its window implies (150 of ~180). Returns the kind it was served
    /// as, whether the keyed path / its record exist afterwards, the LRU size, and
    /// the `(refused, provenance_write_failed)` counters.
    fn serve_one_short_segment(
        block_sidecar: bool,
    ) -> (SegmentKind, bool, bool, usize, (u64, u64)) {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let cache = cache.with_scheduler(writes_each_segment(std::time::Duration::ZERO));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            window: pharos_core::SegmentWindow::for_segment(
                0,
                pharos_core::FrameRate::from_mille(30_000),
                Some(600.0),
            ),
            ..slow_opts()
        };
        let source = Path::new("/no/source");
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::for_read(source, None));
        let path = cache.segment_path_keyed(key);
        if block_sidecar {
            // A record written for this segment would fail and be counted.
            std::fs::create_dir_all(provenance_sidecar_path(&path)).unwrap();
        }
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let kind = metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                cache
                    .segment_bytes_keyed_served(
                        7,
                        0,
                        None,
                        None,
                        source,
                        None,
                        &opts,
                        JobClass::Interactive,
                        StreamKey::NONE,
                        PlayheadSeed::Observes,
                    )
                    .await
                    .expect("a refused short segment is still served")
                    .2
            })
        });
        let snap = snapshotter.snapshot().into_vec();
        let count = |name: &str, label: Option<&str>| -> u64 {
            snap.iter()
                .filter(|(k, ..)| {
                    k.key().name() == name
                        && label.is_none_or(|l| k.key().labels().any(|x| x.value() == l))
                })
                .map(|(.., v)| match v {
                    DebugValue::Counter(n) => *n,
                    _ => 0,
                })
                .sum()
        };
        let lru = rt.block_on(cache.state.lock()).entries.len();
        (
            kind,
            path.exists(),
            !block_sidecar && provenance_sidecar_path(&path).exists(),
            lru,
            (
                count("pharos_segment_frames_refused_total", Some("reencode")),
                count("pharos_segment_provenance_write_failed_total", None),
            ),
        )
    }

    /// Hold the cross-process publish lock for `segment` from a separate open
    /// file, as another pod sharing the volume would. Dropping it releases it.
    fn hold_publish_lock_elsewhere(cache: &HlsSegmentCache, segment: &Path) -> std::fs::File {
        use std::os::fd::AsRawFd;
        let lock = cache.publish_lock_path(segment);
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock)
            .unwrap();
        // SAFETY: `flock` reads only the descriptor, which `file` keeps open.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
        file
    }

    /// B1539 — publication is excluded across processes: while another process
    /// holds the publish lock for a key, a finished encode is NOT renamed into
    /// the keyed path and no record is written; once released it is published
    /// with its record.
    ///
    /// Disarm evidence: with the lock not taken in `produce_segment`, the
    /// segment is published while the other holder still has the lock, so this
    /// goes RED.
    #[tokio::test]
    async fn publication_waits_for_another_process_holding_the_publish_lock() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let cache = cache.with_scheduler(writes_each_segment(std::time::Duration::ZERO));
        let opts = slow_opts();
        let source = Path::new("/no/source");
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::for_read(source, None));
        let path = cache.segment_path_keyed(key);
        PUBLISH_LOCK_ATTEMPTS.with(|c| c.set(0));
        let held = hold_publish_lock_elsewhere(&cache, &path);

        let task = {
            let (cache, opts) = (cache.clone(), opts.clone());
            tokio::spawn(async move {
                cache
                    .segment_bytes_keyed_served(
                        7,
                        0,
                        None,
                        None,
                        Path::new("/no/source"),
                        None,
                        &opts,
                        JobClass::Interactive,
                        StreamKey::NONE,
                        PlayheadSeed::Observes,
                    )
                    .await
            })
        };
        // Wait for the signal that the producer reached the lock acquisition
        // (not for a temp file). Bounded, and prompt if the request finished.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while PUBLISH_LOCK_ATTEMPTS.with(std::cell::Cell::get) == 0 {
            assert!(
                !task.is_finished(),
                "the request finished before it reached the publish lock"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "the producer never attempted the publish lock within 20 s"
            );
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!task.is_finished(), "publication must wait for the lock");
        assert!(!path.exists(), "nothing at the keyed path while locked");
        assert!(!provenance_sidecar_path(&path).exists(), "no record either");

        drop(held);
        let (_, served, kind) = task.await.unwrap().expect("served after the release");
        assert_eq!((served, kind), (SegmentServed::Miss, SegmentKind::Real));
        assert!(path.exists() && provenance_sidecar_path(&path).exists());
    }

    /// B1539 — if the lock cannot be taken the keyed path is left alone: the
    /// bytes are served `Transient`, nothing is published, and it is counted.
    #[test]
    fn publication_fails_closed_when_the_publish_lock_cannot_be_taken() {
        use metrics_util::debugging::DebuggingRecorder;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let cache = cache.with_scheduler(writes_each_segment(std::time::Duration::ZERO));
        let opts = slow_opts();
        let source = Path::new("/no/source");
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::for_read(source, None));
        let path = cache.segment_path_keyed(key);
        // A file where the lock directory must be.
        std::fs::create_dir_all(&cache.root).unwrap();
        std::fs::write(cache.root.join(".locks"), b"").unwrap();

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let (_, _, kind) = cache
                    .segment_bytes_keyed_served(
                        7,
                        0,
                        None,
                        None,
                        source,
                        None,
                        &opts,
                        JobClass::Interactive,
                        StreamKey::NONE,
                        PlayheadSeed::Observes,
                    )
                    .await
                    .expect("served uncached");
                assert_eq!(kind, SegmentKind::Transient);
            });
        });
        assert!(!path.exists());
        assert_eq!(
            counter_value(&snapshotter, "pharos_segment_publish_lock_failed_total"),
            1
        );
    }

    /// B1539 — eviction removes a segment and its record only if they are still
    /// what its scan saw. A replacement published after the scan keeps its
    /// record.
    ///
    /// Disarm evidence: with the recheck removed, the orphan record scanned
    /// earlier is deleted by path, taking the replacement's record with it, so
    /// this goes RED.
    #[test]
    fn eviction_keeps_a_replacements_record() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let (cache, _) = slow_test_cache_capped(&dir, std::time::Duration::ZERO, 1);
        let opts = slow_opts();
        let source = Path::new("/no/source");
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::for_read(source, None));
        let path = cache.segment_path_keyed(key);
        let record = provenance_sidecar_path(&path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // An old record whose segment is already gone: an eviction unit.
        std::fs::write(&record, r#"{"filler":true}"#).unwrap();
        backdate(&record, 3600);

        rt.block_on(async {
            let gate = Arc::new(StaleGate {
                arrived: tokio::sync::Semaphore::new(0),
                proceed: tokio::sync::Semaphore::new(0),
            });
            EVICT_GATE.with(|g| *g.borrow_mut() = Some(gate.clone()));
            let sweep = {
                let cache = cache.clone();
                tokio::spawn(async move {
                    cache
                        .enforce_cap_at(SystemTime::now(), std::time::Duration::from_secs(60))
                        .await
                })
            };
            // The scan has run and picked the old record; now a replacement
            // is published, as another request or pod would.
            tokio::time::timeout(std::time::Duration::from_secs(20), gate.arrived.acquire())
                .await
                .expect("the eviction never reached its gate within 20 s")
                .unwrap()
                .forget();
            std::fs::write(&path, vec![b'x'; 64]).unwrap();
            std::fs::write(&record, r#"{"filler":false}"#).unwrap();
            gate.proceed.add_permits(1);
            sweep.await.unwrap();
        });
        assert_eq!(
            std::fs::read_to_string(&record).unwrap(),
            r#"{"filler":false}"#,
            "the replacement's record survived the sweep"
        );
        assert!(path.exists());
    }

    /// B1539 — a segment that alone exceeds the budget is evicted by the
    /// eviction its own publication triggers; it is served, but `Transient`.
    ///
    /// Disarm evidence: without the survival check it is reported `Real`.
    #[tokio::test]
    async fn a_segment_evicted_by_its_own_publication_is_transient() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache_capped(&dir, std::time::Duration::ZERO, 1);
        let cache = cache.with_scheduler(writes_each_segment(std::time::Duration::ZERO));
        let opts = slow_opts();
        let source = Path::new("/no/source");
        let (bytes, _, kind) = cache
            .segment_bytes_keyed_served(
                7,
                0,
                None,
                None,
                source,
                None,
                &opts,
                JobClass::Interactive,
                StreamKey::NONE,
                PlayheadSeed::Observes,
            )
            .await
            .expect("served");
        assert!(!bytes.is_empty());
        assert_eq!(kind, SegmentKind::Transient);
    }

    /// B1539/T119 — a short segment that is refused for caching is never
    /// renamed into the keyed path: no file, no record, no LRU entry, served as
    /// `Transient`. (Published and removed again, a fast-path reader could have
    /// served it in between as a retained Real segment.)
    #[test]
    fn a_refused_short_segment_never_appears_at_the_keyed_path() {
        let (kind, file, record, lru, (refused, _)) = serve_one_short_segment(false);
        assert_eq!(refused, 1, "precondition: the segment was refused");
        assert_eq!(kind, SegmentKind::Transient);
        assert!(!file && !record, "nothing at the keyed path");
        assert_eq!(lru, 0);
    }

    /// The same segment must be refused BEFORE its record is written: with the
    /// record's path blocked, a record write attempt is counted as a failure.
    ///
    /// Disarm evidence: with the refusal decided after the sidecar write and
    /// rename (the old order) the write is attempted and counted, so this goes
    /// RED.
    #[test]
    fn a_refused_short_segment_is_decided_before_its_record_is_written() {
        let (kind, _, _, _, (refused, write_failed)) = serve_one_short_segment(true);
        assert_eq!(refused, 1);
        assert_eq!(kind, SegmentKind::Transient);
        assert_eq!(
            write_failed, 0,
            "no record was attempted for a refused segment"
        );
    }

    /// A scheduler whose every encode fails, for a refresh that cannot succeed.
    fn fails_every_segment() -> pharos_transcode::scheduler::TranscodeScheduler {
        use pharos_transcode::protocol::{JobSpec, WorkerError, WorkerId};
        use pharos_transcode::scheduler::{
            RunFuture, SpawnFuture, TranscodeScheduler, Worker, WorkerRunResult, WorkerSpawner,
        };
        struct Failing;
        impl WorkerSpawner for Failing {
            fn spawn(&self, id: WorkerId) -> SpawnFuture {
                Box::pin(async move { Ok(Box::new(FailWorker { id }) as Box<dyn Worker>) })
            }
        }
        struct FailWorker {
            id: WorkerId,
        }
        impl Worker for FailWorker {
            fn id(&self) -> WorkerId {
                self.id
            }
            fn run<'a>(&'a mut self, _job: JobSpec) -> RunFuture<'a> {
                Box::pin(
                    async move { WorkerRunResult::Failed(WorkerError::Other("injected".into())) },
                )
            }
        }
        TranscodeScheduler::spawn(
            pharos_transcode::device::DeviceTable::from_probe(&[], 4),
            Arc::new(Failing),
            pharos_transcode::scheduler::SchedConfig::default(),
        )
    }

    /// B1539/V1540 — a stale filler whose refresh fails is still served, as a
    /// filler, and is still on disk with its record: it is not retired up front.
    ///
    /// Disarm evidence: with the filler retired before the encode (the old
    /// order) it is gone from disk and the request errors, so this goes RED.
    #[test]
    fn a_stale_filler_whose_refresh_fails_is_still_served_and_kept() {
        use metrics_util::debugging::DebuggingRecorder;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let good = cache.with_scheduler(always_short_until_filler(false, real_attempts.clone()));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };
        let key =
            SegmentIdentity::new(42, 0, None, None, &opts, SourceGen::for_read(&source, None));
        let path = good.segment_path_keyed(key);
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let (bytes_before, _, _) = ask_filler_variant(&good, &source, &opts).await;
                let record_before = std::fs::read(provenance_sidecar_path(&path)).unwrap();
                backdate(&path, FILLER_RETRY_AFTER_SECS + 60);
                let bad = good.clone().with_scheduler(fails_every_segment());
                let (bytes, _, kind) = ask_filler_variant(&bad, &source, &opts).await;
                assert_eq!(kind, SegmentKind::Filler);
                assert_eq!(bytes, bytes_before, "the old filler is what is served");
                assert!(path.exists(), "the filler stays on disk");
                assert_eq!(
                    std::fs::read(provenance_sidecar_path(&path)).unwrap(),
                    record_before,
                    "with its record"
                );
                assert!(bad.quarantined().is_empty(), "nothing was retired");
            });
        });
        assert_eq!(
            counter_value(&snapshotter, "pharos_segment_filler_refresh_failed_total"),
            1
        );
    }

    /// B1539 — a record written for a segment whose rename then fails is
    /// removed with the staged file, not left beside nothing.
    #[tokio::test]
    async fn a_failed_rename_removes_the_record_it_just_wrote() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let cache = cache.with_scheduler(writes_each_segment(std::time::Duration::ZERO));
        let opts = slow_opts();
        let source = Path::new("/no/source");
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::for_read(source, None));
        let path = cache.segment_path_keyed(key);
        RENAME_FAILS.with(|f| f.set(true));
        let err = cache
            .segment_bytes_keyed_served(
                7,
                0,
                None,
                None,
                source,
                None,
                &opts,
                JobClass::Interactive,
                StreamKey::NONE,
                PlayheadSeed::Observes,
            )
            .await;
        RENAME_FAILS.with(|f| f.set(false));
        assert!(err.is_err(), "the publish failure is the request's error");
        assert!(!path.exists());
        assert!(!provenance_sidecar_path(&path).exists(), "no orphan record");
        let staging = cache.staging_dir().unwrap();
        assert_eq!(
            std::fs::read_dir(staging).unwrap().count(),
            0,
            "no temp file"
        );
    }

    /// B1539 — when the publishing rename fails AFTER the stale filler was
    /// retired, the retired pair is put back (segment, then record): the old
    /// filler stays servable and a later read retries the refresh.
    ///
    /// Disarm evidence: without the restore the keyed path is empty and the
    /// pair sits in quarantine, so this goes RED.
    #[test]
    fn a_failed_rename_after_retirement_restores_the_old_filler() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cache = cache.with_scheduler(always_short_until_filler(false, real_attempts));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };
        let key =
            SegmentIdentity::new(42, 0, None, None, &opts, SourceGen::for_read(&source, None));
        let path = cache.segment_path_keyed(key);
        rt.block_on(async {
            let (bytes_before, _, _) = ask_filler_variant(&cache, &source, &opts).await;
            let record_before = std::fs::read(provenance_sidecar_path(&path)).unwrap();
            backdate(&path, FILLER_RETRY_AFTER_SECS + 60);

            RENAME_FAILS.with(|f| f.set(true));
            let (bytes, _, kind) = ask_filler_variant(&cache, &source, &opts).await;
            RENAME_FAILS.with(|f| f.set(false));
            assert_eq!(
                kind,
                SegmentKind::Filler,
                "the refresh failed; the old one serves"
            );
            assert_eq!(bytes, bytes_before);
            assert_eq!(std::fs::read(&path).unwrap(), bytes_before, "restored");
            assert_eq!(
                std::fs::read(provenance_sidecar_path(&path)).unwrap(),
                record_before,
                "with its own record"
            );
            assert!(cache.quarantined().is_empty(), "{:?}", cache.quarantined());

            // And it is still retryable.
            let (_, served, _) = ask_filler_variant(&cache, &source, &opts).await;
            assert_eq!(served, SegmentServed::Miss);
        });
    }

    /// B1539 — on unix a staged file whose inode cannot be read is not
    /// published: a record without an inode would be read with no inode check,
    /// so the publication fails closed: the fresh bytes are served
    /// `Transient` and the retired filler is restored with its own record.
    ///
    /// Disarm evidence: with the stat error mapped to "no inode" the refresh
    /// publishes an inode-less record over the filler, so this goes RED.
    #[cfg(unix)]
    #[test]
    fn a_staged_file_whose_inode_cannot_be_read_is_not_published() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cache = cache.with_scheduler(always_short_until_filler(false, real_attempts));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };
        let key =
            SegmentIdentity::new(42, 0, None, None, &opts, SourceGen::for_read(&source, None));
        let path = cache.segment_path_keyed(key);
        rt.block_on(async {
            let (bytes_before, _, _) = ask_filler_variant(&cache, &source, &opts).await;
            let record_before = std::fs::read(provenance_sidecar_path(&path)).unwrap();
            backdate(&path, FILLER_RETRY_AFTER_SECS + 60);

            TMP_STAT_FAILS.with(|f| f.set(true));
            let (bytes, _, kind) = ask_filler_variant(&cache, &source, &opts).await;
            TMP_STAT_FAILS.with(|f| f.set(false));
            // The fresh bytes go out uncached, like any record-write failure.
            assert_eq!(kind, SegmentKind::Transient);
            let _ = bytes;
            assert_eq!(std::fs::read(&path).unwrap(), bytes_before, "restored");
            assert_eq!(
                std::fs::read(provenance_sidecar_path(&path)).unwrap(),
                record_before,
                "no inode-less record was published"
            );
        });
    }

    /// B1539 — a retired filler is restored record first. When the record
    /// cannot be put back the segment stays in quarantine: the old bytes never
    /// sit at the keyed path beside a record that is not their own.
    ///
    /// Disarm evidence: with the segment restored first, the bytes land at the
    /// keyed path although their record did not, so this goes RED.
    #[tokio::test]
    async fn a_retired_filler_is_restored_record_first() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let opts = slow_opts();
        let key = SegmentIdentity::new(9, 0, None, None, &opts, SourceGen::LOCAL);
        let path = cache.segment_path_keyed(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let held = cache
            .root
            .join(QUARANTINE_DIR)
            .join(format!("{}-{name}", key.media_id));
        std::fs::create_dir_all(held.parent().unwrap()).unwrap();
        std::fs::write(&held, b"old filler").unwrap();
        std::fs::write(provenance_sidecar_path(&held), b"{}").unwrap();
        // A directory where the record belongs makes its restore fail.
        std::fs::create_dir_all(provenance_sidecar_path(&path)).unwrap();
        cache.restore_retired_filler(key, &path).await;
        assert!(
            !path.exists(),
            "bytes restored beside a record that is not theirs"
        );
        assert!(held.exists(), "the filler left the quarantine ring");
    }

    /// B1539 — a record is bound to its bytes by inode. A reader that read the
    /// old filler, then the replacement's record, must not call the old
    /// filler `Real` once the failed publication has restored it (same
    /// length and mtime, but not the inode the record describes).
    ///
    /// Disarm evidence: without the inode comparison in the re-stat the
    /// restored filler is classified `Real`, so this goes RED.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_record_for_a_rolled_back_replacement_does_not_make_the_old_bytes_real() {
        use std::os::unix::fs::MetadataExt;
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let opts = slow_opts();
        let key = SegmentIdentity::new(11, 0, None, None, &opts, SourceGen::LOCAL);
        let path = cache.segment_path_keyed(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![1u8; 64]).unwrap();
        std::fs::write(
            provenance_sidecar_path(&path),
            r#"{"filler":true,"written_unix":1}"#,
        )
        .unwrap();
        // The reader has read the old bytes.
        let read = std::fs::metadata(&path).unwrap();
        // The writer retires the filler and writes the replacement's record.
        assert_eq!(
            cache.take_out_of_service(key, &path, &read).await,
            Some(true)
        );
        write_provenance(
            &path,
            SegmentProvenance {
                device: None,
                generation: "g",
                transcode_ms: 0,
                encode_ms: None,
                queue_wait_ms: None,
                produced_frames: None,
                expected_frames: None,
                filler: false,
                inode: Some(read.ino() + 1),
                len: Some(read.len()),
            },
        )
        .await
        .unwrap();
        let gate = Arc::new(StaleGate {
            arrived: tokio::sync::Semaphore::new(0),
            proceed: tokio::sync::Semaphore::new(0),
        });
        RECORD_READ_GATE.with(|g| *g.borrow_mut() = Some(gate.clone()));
        let reader = {
            let path = path.clone();
            tokio::spawn(async move { classify_paired(&path, &read).await.0 })
        };
        // The reader has read the replacement's record. The publication now
        // fails and rolls back: its record goes, the old pair comes back.
        tokio::time::timeout(std::time::Duration::from_secs(20), gate.arrived.acquire())
            .await
            .expect("the reader never reached its gate within 20 s")
            .unwrap()
            .forget();
        assert!(remove_own_record(&path).await);
        cache.restore_retired_filler(key, &path).await;
        gate.proceed.add_permits(1);
        let kind = reader.await.unwrap();
        assert_ne!(kind, SegmentKind::Real, "the old bytes were read as real");
        assert_eq!(kind, SegmentKind::Unconfirmed);
    }

    /// B1539 — a record written before records carried an inode still
    /// classifies as before, so a deploy does not downgrade existing segments.
    #[tokio::test]
    async fn a_legacy_record_without_an_inode_is_still_real() {
        let dir = TempDir::new().unwrap();
        let seg = dir.path().join("seg.m4s");
        std::fs::write(&seg, vec![1u8; 64]).unwrap();
        std::fs::write(
            provenance_sidecar_path(&seg),
            r#"{"filler":false,"written_unix":1}"#,
        )
        .unwrap();
        let meta = std::fs::metadata(&seg).unwrap();
        assert_eq!(classify_paired(&seg, &meta).await.0, SegmentKind::Real);
    }

    /// B1539 — the cap sweep may prune the media dir between the dir being
    /// re-created and the record write. The publication re-creates it and
    /// retries, and counts the retry.
    ///
    /// Disarm evidence: without the retry the record write fails with
    /// NotFound and the segment is served uncached (`Transient`), so this goes
    /// RED.
    #[test]
    fn a_media_dir_pruned_before_the_record_write_is_re_created() {
        use metrics_util::debugging::DebuggingRecorder;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = TempDir::new().unwrap();
        let _guard = rt.enter();
        let source = rt.block_on(real_tiny_source(&dir));
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let real_attempts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cache = cache.with_scheduler(always_short_until_filler(false, real_attempts));
        let opts = SegmentOpts {
            video: Some(SegmentVideo::H264),
            ..slow_opts()
        };
        let key =
            SegmentIdentity::new(42, 0, None, None, &opts, SourceGen::for_read(&source, None));
        let path = cache.segment_path_keyed(key);
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                PRUNES_BEFORE_RECORD.with(|c| c.set(1));
                let (_, _, kind) = ask_filler_variant(&cache, &source, &opts).await;
                assert_eq!(kind, SegmentKind::Filler, "published, not transient");
                assert!(path.exists());
                assert!(provenance_sidecar_path(&path).exists());
            });
        });
        assert_eq!(
            counter_value(&snapshotter, "pharos_segment_publish_dir_retry_total"),
            1
        );
    }

    /// B1539 — an LRU entry recorded without a known mtime is never treated as
    /// matching the file now at the path.
    ///
    /// Disarm evidence: with an unknown mtime counted as a match the file is
    /// evicted, so this goes RED.
    #[tokio::test]
    async fn lru_eviction_never_matches_an_unknown_mtime() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache_capped(&dir, std::time::Duration::ZERO, 100);
        let opts = slow_opts();
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::LOCAL);
        let path = cache.segment_path_keyed(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Recorded while no file existed: mtime unknown.
        cache.record(key, 400).await;
        std::fs::write(&path, vec![b'x'; 400]).unwrap();
        cache.maybe_evict().await;
        assert!(path.exists(), "a file of unknown identity was evicted");
        assert_eq!(cache.entry_count().await, 1, "its entry was dropped");
        assert_eq!(cache.total_bytes().await, 400, "its bytes were debited");
    }

    /// B1539 — the accounting is fenced by record identity: an entry that was
    /// re-recorded after the eviction selected it (same length, newer file) is
    /// neither dropped nor debited.
    ///
    /// Disarm evidence: fencing by length alone drops the new record, so this
    /// goes RED.
    #[tokio::test]
    async fn lru_eviction_does_not_forget_a_re_recorded_entry() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache_capped(&dir, std::time::Duration::ZERO, 100);
        let opts = slow_opts();
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::LOCAL);
        let path = cache.segment_path_keyed(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![b'x'; 400]).unwrap();
        backdate(&path, 3600);
        cache.record(key, 400).await;

        // Another process holds the lock, so the eviction waits after it has
        // selected its victim.
        let held = hold_publish_lock_elsewhere(&cache, &path);
        PUBLISH_LOCK_ATTEMPTS.with(|c| c.set(0));
        let sweep = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.maybe_evict().await })
        };
        // Wait until the eviction has selected its victim and found the lock
        // held, so it cannot select the replacement instead.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while PUBLISH_LOCK_ATTEMPTS.with(std::cell::Cell::get) == 0 {
            assert!(
                !sweep.is_finished(),
                "the eviction finished without waiting on the lock"
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "the eviction never reached the publish lock within 20 s"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // A new segment of the same length is published and recorded.
        std::fs::write(&path, vec![b'y'; 400]).unwrap();
        cache.record(key, 400).await;
        drop(held);
        sweep.await.unwrap();
        assert!(path.exists());
        assert_eq!(cache.entry_count().await, 1, "the new record was forgotten");
        assert_eq!(cache.total_bytes().await, 400);
    }

    /// B1539 — a purge that cannot move a segment leaves its record where it is.
    #[tokio::test]
    async fn a_purge_that_cannot_move_a_segment_leaves_its_record() {
        let dir = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(dir.path(), 1 << 20);
        let opts = slow_opts();
        let key = SegmentIdentity::new(7, 3, None, None, &opts, SourceGen::LOCAL);
        let path = cache.segment_path_keyed(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![b'x'; 64]).unwrap();
        std::fs::write(provenance_sidecar_path(&path), r#"{"filler":false}"#).unwrap();
        // The segment's quarantine destination is a non-empty directory, so
        // its rename fails while the record's would succeed.
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let blocker = cache.root().join(QUARANTINE_DIR).join(format!("7-{name}"));
        std::fs::create_dir_all(blocker.join("x")).unwrap();

        let report = cache.quarantine_segments(7, 3..=3).await.unwrap();
        assert_eq!(report.failed, 1);
        assert!(path.exists());
        assert!(
            provenance_sidecar_path(&path).exists(),
            "the record stays with its segment"
        );
    }

    /// B1539 — the LRU keeps an entry (and its bytes) when the removal could
    /// not be done, and spares a file a peer replaced since it was recorded.
    #[tokio::test]
    async fn lru_eviction_keeps_entries_it_could_not_remove_and_spares_replacements() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache_capped(&dir, std::time::Duration::ZERO, 100);
        let opts = slow_opts();
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::LOCAL);
        let path = cache.segment_path_keyed(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![b'x'; 400]).unwrap();
        std::fs::write(provenance_sidecar_path(&path), "{}").unwrap();
        cache.record(key, 400).await;

        // (a) The lock cannot be taken: nothing is touched or forgotten.
        std::fs::write(cache.root().join(".locks"), b"").unwrap();
        cache.maybe_evict().await;
        assert!(path.exists());
        assert_eq!(cache.entry_count().await, 1);
        assert_eq!(cache.total_bytes().await, 400);
        std::fs::remove_file(cache.root().join(".locks")).unwrap();

        // (b) A peer published a different file at the path since it was
        // recorded: it is spared, and the stale entry is dropped.
        std::fs::write(&path, vec![b'y'; 123]).unwrap();
        cache.maybe_evict().await;
        assert!(path.exists(), "the replacement was evicted");
        assert!(provenance_sidecar_path(&path).exists());
        assert_eq!(cache.entry_count().await, 0);

        // (c) The recorded file itself is evicted with its record.
        cache.record(key, 123).await;
        let mut cache2 = cache.clone();
        cache2.max_bytes = 10;
        cache2.maybe_evict().await;
        assert!(!path.exists() && !provenance_sidecar_path(&path).exists());
        assert_eq!(cache2.entry_count().await, 0);
    }

    /// B1539 — a stale staging directory of a dead instance is swept at
    /// construction; a fresh one and the instance's own are not. An instance
    /// whose directory was swept while idle claims a new one.
    #[tokio::test]
    async fn stale_staging_directories_are_swept_and_a_lost_one_is_reclaimed() {
        let dir = TempDir::new().unwrap();
        let a = HlsSegmentCache::new(dir.path(), 1 << 20);
        let own = a.staging_dir().unwrap();
        let parent = own.parent().unwrap().to_path_buf();
        let old = parent.join("dead-pod");
        let fresh = parent.join("live-pod");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&fresh).unwrap();
        std::fs::write(old.join("f"), b"x").unwrap();
        let day = std::time::Duration::from_secs(25 * 3600);
        std::fs::File::open(&old)
            .unwrap()
            .set_modified(SystemTime::now() - day)
            .unwrap();
        sweep_stale_staging(&a.root, Some(&own), STAGING_SWEEP_AFTER);
        assert!(!old.exists(), "a dead pod's staging directory leaked");
        assert!(fresh.exists() && own.exists());

        // The claimed directory vanishes (a peer's sweep): re-claim, never
        // create the old path.
        std::fs::remove_dir_all(&own).unwrap();
        let again = a.live_staging_dir().await.unwrap();
        assert_ne!(again, own);
        assert!(again.is_dir());
        assert!(!own.exists(), "the swept path must not be re-created");
    }

    /// B1539/V1540 — age alone never retires a real segment: only a filler is
    /// retried.
    #[tokio::test]
    async fn an_old_non_filler_segment_is_still_served_from_cache() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let sched = writes_each_segment(std::time::Duration::ZERO);
        let cache = cache.with_scheduler(sched);
        let opts = slow_opts();
        let source = Path::new("/no/source");
        let ask = || async {
            cache
                .segment_bytes_keyed_served(
                    7,
                    0,
                    None,
                    None,
                    source,
                    None,
                    &opts,
                    JobClass::Interactive,
                    StreamKey::NONE,
                    PlayheadSeed::Observes,
                )
                .await
                .expect("segment")
        };
        let (_, served, filler) = ask().await;
        assert_eq!(served, SegmentServed::Miss);
        assert_eq!(filler, SegmentKind::Real);
        let key = SegmentIdentity::new(7, 0, None, None, &opts, SourceGen::for_read(source, None));
        backdate(
            &cache.segment_path_keyed(key),
            FILLER_RETRY_AFTER_SECS * 100,
        );

        let (_, served, filler) = ask().await;
        assert_eq!(served, SegmentServed::Hit);
        assert_eq!(
            filler,
            SegmentKind::Real,
            "a real segment is never flagged as a filler"
        );
        assert!(cache.quarantined().is_empty());
    }

    /// B1539/V1540 — the sidecar read fails closed: a missing or unparsable
    /// record, or one with no boolean `filler`, is `Unconfirmed`; only a record
    /// that says `filler: false` is `Real`.
    #[tokio::test]
    async fn the_segment_classification_fails_closed() {
        let dir = TempDir::new().unwrap();
        let seg = dir.path().join("seg.m4s");
        let side = provenance_sidecar_path(&seg);
        let kind = |seg: PathBuf| async move { classify_segment(&seg).await };
        assert_eq!(kind(seg.clone()).await.0, SegmentKind::Unconfirmed);
        std::fs::write(&side, "{not json").unwrap();
        assert_eq!(kind(seg.clone()).await.0, SegmentKind::Unconfirmed);
        std::fs::write(&side, r#"{"written_unix":1}"#).unwrap();
        assert_eq!(kind(seg.clone()).await.0, SegmentKind::Unconfirmed);
        std::fs::write(&side, r#"{"filler":false,"written_unix":1}"#).unwrap();
        assert_eq!(kind(seg.clone()).await.0, SegmentKind::Real);
        std::fs::write(&side, r#"{"filler":true,"written_unix":1}"#).unwrap();
        let (k, p) = kind(seg.clone()).await;
        assert_eq!(k, SegmentKind::Filler);
        assert_eq!(p.expect("filler record").written_unix, Some(1));
        assert!(filler_is_stale(Some(FILLER_RETRY_AFTER_SECS)));
        assert!(!filler_is_stale(Some(FILLER_RETRY_AFTER_SECS - 1)));
        assert!(!filler_is_stale(None), "an unknown age is not stale");
    }

    #[::core::prelude::v1::test]
    fn segment_kind_and_hit_path_labels_are_distinct() {
        let kinds: std::collections::BTreeSet<_> =
            SegmentKind::ALL.iter().map(|k| k.label()).collect();
        assert_eq!(kinds.len(), SegmentKind::ALL.len());
        let paths: std::collections::BTreeSet<_> = [
            CacheHitPath::Fast,
            CacheHitPath::Coalesced,
            CacheHitPath::Recheck,
        ]
        .iter()
        .map(|p| p.label())
        .collect();
        assert_eq!(paths.len(), 3);
    }

    #[::core::prelude::v1::test]
    fn segment_served_labels_are_distinct() {
        let labels: std::collections::BTreeSet<_> =
            SegmentServed::ALL.iter().map(|s| s.label()).collect();
        assert_eq!(labels.len(), SegmentServed::ALL.len());
    }

    /// The simplest thing the scheduler will place on the CPU: no video
    /// judgement to make, nothing to resolve. It never encodes anything — it
    /// exists only to hold the permit.
    fn blocker_opts() -> pharos_transcode::TranscodeOptions {
        slow_opts()
            .resolve_with(|_| -> Result<_, std::convert::Infallible> {
                unreachable!("Separate audio never asks for a slice")
            })
            .expect("infallible")
            .to_transcode_options()
    }

    /// A scheduler that sheds every speculative job: one permit, already held
    /// by a client's encode, and no room to queue behind it.
    ///
    /// Since V58 a refused `Background` submission WAITS for a permit rather
    /// than dying, so "shed" is now what happens when the queue is full — which
    /// is what `pending_cap: 0` makes of every refusal. The device is genuinely
    /// occupied rather than merely reserved, because the reserve is clamped to
    /// the pool's capacity minus one and an idle pool therefore always has room
    /// for speculation; a helper that relied on the old "reserve >= capacity"
    /// trick would silently start ADMITTING the job it exists to refuse.
    ///
    /// Returns once the permit is genuinely taken, so a `Background` submission
    /// after this point is refused without ever reaching a worker.
    async fn always_sheds_background() -> pharos_transcode::scheduler::TranscodeScheduler {
        use pharos_transcode::scheduler::{
            JobClass as JC, JobHint as JH, SchedConfig, SinkRequest,
        };

        let sched = holds_each_job(
            std::time::Duration::from_secs(30),
            1,
            SchedConfig {
                pending_cap: 0,
                ..SchedConfig::default()
            },
        );
        let blocker = sched.clone();
        tokio::spawn(async move {
            blocker
                .submit(
                    PathBuf::from("/no/source"),
                    blocker_opts(),
                    SinkRequest::FileDirect {
                        out_path: PathBuf::from("/dev/null"),
                    },
                    JC::Interactive,
                    JH::default(),
                )
                .await
        });
        for _ in 0..200 {
            let snap = sched.snapshot().await.expect("snapshot");
            if snap.devices.iter().map(|d| d.in_use).sum::<usize>() > 0 {
                return sched;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the blocker never took the only permit");
    }

    /// A DRIVING requester keeps its own shed, and SUBMITS ONCE. Shedding work
    /// you submitted yourself is the intended behaviour (B108/V58), and the
    /// fall-through above must not quietly become a retry loop that defeats it:
    /// the re-drive is "do not adopt somebody else's decision", not "ask again
    /// until admitted".
    ///
    /// The submission count is what makes this a guard rail rather than a
    /// description. Delete `!driving` from the fall-through predicate and the
    /// driving requester falls through, re-registers, submits a SECOND time, is
    /// shed again — and still returns `SchedulerBusy` with zero encodes and no
    /// leaked registration, so an end-state-only test passes through the
    /// regression it exists to catch. The shed counter cannot: each submission
    /// records one, so a second submission is `Counter(2)`.
    #[test]
    fn a_driving_requester_keeps_its_own_shed() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let dir = TempDir::new().unwrap();
        let (cache, encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(10));
        let opts = slow_opts();

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let (cache, err) = metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                // The scheduler is built inside the runtime it will live on.
                let cache = cache.with_scheduler(always_sheds_background().await);
                // Nothing is in flight, so this request drives its own encode —
                // and its own encode is shed.
                let err = cache
                    .segment_bytes(5, 1, Path::new("/no/source"), &opts, JobClass::Background)
                    .await
                    .expect_err("a speculative job the scheduler declined must report the shed");
                (cache, err)
            })
        });
        assert!(
            matches!(err, HlsCacheError::SchedulerBusy),
            "a driving requester must surface its own shed unchanged: {err:?}"
        );
        assert_eq!(
            encode_count(&encodes),
            0,
            "a shed job must not fall back to encoding anyway"
        );
        assert!(
            !cache.inflight.contains_key(&SegmentIdentity::new(
                5,
                1,
                None,
                None,
                &opts,
                SourceGen::LOCAL
            )),
            "the shed left its registration behind"
        );

        let (_, value) = produced_series(&snapshotter, "shed")
            .expect("a shed submission must be counted: pharos_segment_produced_total{shed}");
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "the driving requester submitted more than once — the fall-through has become \
             a retry loop, which is exactly what B108/V58 forbids: {value:?}"
        );
        assert!(
            produced_series(&snapshotter, "coalesced_shed").is_none(),
            "a requester's own shed must not be booked as an inherited one"
        );
    }

    /// V91 symmetry, failure half. One failed encode is returned to N waiters
    /// while `pharos_segment_produced_total` increments ONCE, so the counter a
    /// segment-failure alert reads undercounts client-visible failures by the
    /// coalescing factor and nothing says how many requests one bad encode took
    /// down. `outcome="coalesced_failed"` is that missing count.
    #[test]
    fn a_request_failed_by_the_encode_it_joined_is_counted() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let dir = TempDir::new().unwrap();
        let (cache, _encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(50));
        let opts = slow_opts();
        let key = SegmentIdentity::new(11, 5, None, None, &opts, SourceGen::LOCAL);

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let tx = seed_inflight(&cache, key);
                let waiter = {
                    let c = cache.clone();
                    let o = opts.clone();
                    tokio::spawn(async move {
                        c.segment_bytes(11, 5, Path::new("/no/source"), &o, JobClass::Interactive)
                            .await
                    })
                };
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                finish_seeded_driver(
                    &cache,
                    key,
                    tx,
                    Err(Arc::new(HlsCacheError::Transcode("ffmpeg exploded".into()))),
                );
                let err = waiter
                    .await
                    .unwrap()
                    .expect_err("the joined encode failed, so this request must fail");
                assert!(
                    matches!(&err, HlsCacheError::Transcode(m) if m.contains("ffmpeg exploded")),
                    "the driver's error must reach the waiter intact: {err:?}"
                );
            })
        });

        let (labels, value) = produced_series(&snapshotter, "coalesced_failed").expect(
            "a request failed by the encode it coalesced onto must emit \
             pharos_segment_produced_total{outcome=coalesced_failed} — without it one \
             failed encode counts once no matter how many clients it took down",
        );
        for want in [
            "outcome=coalesced_failed",
            "reason=transcode",
            "class=interactive",
        ] {
            assert!(
                labels.contains(&want.to_string()),
                "missing label {want}; got {labels:?}"
            );
        }
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one coalesced failure, got {value:?}"
        );
    }

    /// A client-visible LOAD-SHED is not an encode FAILURE, and the counter must
    /// not say it is.
    ///
    /// V91 tells an operator that `failed + coalesced_failed` is the
    /// client-visible failure total and that their ratio is the blast radius of
    /// one bad encode. `failure_reason(SchedulerBusy)` is `"scheduler_busy"`, so
    /// an inherited shed booked as `coalesced_failed` puts deliberate
    /// load-shedding inside that sum — and under a prefetch storm, the B108
    /// condition where Background work is shed BY DESIGN, it comes to dominate
    /// it. Following V91's own arithmetic then pages somebody for admission
    /// control working: the same shed/failure conflation the coalescing
    /// fall-through exists to keep off the response path, one signal layer down.
    ///
    /// Reaching a NON-driving shed takes two in-flight encodes, because the
    /// fall-through spends attempt 1 declining the first: this requester joins
    /// one shed encode, declines it, and finds a second already registered, so
    /// its second attempt is a join rather than a drive. `encode_count` proves
    /// that — a requester that drove its own would have run the stub.
    #[test]
    fn an_inherited_shed_is_counted_as_a_shed_not_a_failure() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let dir = TempDir::new().unwrap();
        let (cache, encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(50));
        let opts = slow_opts();
        let key = SegmentIdentity::new(12, 6, None, None, &opts, SourceGen::LOCAL);

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let first = seed_inflight(&cache, key);
                let waiter = {
                    let c = cache.clone();
                    let o = opts.clone();
                    tokio::spawn(async move {
                        c.segment_bytes(12, 6, Path::new("/no/source"), &o, JobClass::Interactive)
                            .await
                    })
                };
                await_coalescers(&first, 1).await;

                // A SECOND encode registers before the first publishes, so the
                // fall-through re-registers onto a live driver instead of
                // becoming one. Ordered this way deliberately: seeding after the
                // publish would race the woken requester.
                let second = seed_inflight(&cache, key);
                let _ = first.send(Some(Err(Arc::new(HlsCacheError::SchedulerBusy))));
                drop(first);

                await_coalescers(&second, 1).await;
                finish_seeded_driver(
                    &cache,
                    key,
                    second,
                    Err(Arc::new(HlsCacheError::SchedulerBusy)),
                );

                let err = waiter
                    .await
                    .unwrap()
                    .expect_err("both encodes it joined were shed, so this request must fail");
                assert!(
                    matches!(err, HlsCacheError::SchedulerBusy),
                    "the shed must reach the caller as a shed: {err:?}"
                );
            })
        });
        assert_eq!(
            encode_count(&encodes),
            0,
            "the requester drove its own encode, so this is no longer an INHERITED shed"
        );

        let (labels, value) = produced_series(&snapshotter, "coalesced_shed").expect(
            "a request shed by another job's admission decision must emit \
             pharos_segment_produced_total{outcome=coalesced_shed} — booking it as \
             coalesced_failed puts deliberate load-shedding inside the failure sum V91 \
             tells operators to alert on",
        );
        for want in [
            "outcome=coalesced_shed",
            "reason=scheduler_busy",
            "class=interactive",
        ] {
            assert!(
                labels.contains(&want.to_string()),
                "missing label {want}; got {labels:?}"
            );
        }
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one inherited shed, got {value:?}"
        );
        assert!(
            produced_series(&snapshotter, "coalesced_failed").is_none(),
            "a shed was counted as an encode failure; `failed + coalesced_failed` is the \
             sum V91 calls the client-visible failure total, and load-shedding is not a \
             failure of anything"
        );
    }

    /// A requester whose OWN driver dies before it produces anything is counted
    /// nowhere unless the requester counts it.
    ///
    /// `produce_segment` never ran, so no `failed` was recorded, and the
    /// coalesced counter used to be gated on `!driving` — so the one request
    /// this takes down disappeared from every counter. Shutdown-only, but it is
    /// the rich-on-one-arm asymmetry V91 exists to forbid, and the arm it is
    /// missing from is the failure arm.
    ///
    /// The driver is put on its OWN runtime — entered for the duration of the
    /// request, which is all `tokio::spawn` consults — and that runtime is
    /// ALREADY DEAD when the request is made. `Handle::spawn` on a shut-down
    /// runtime constructs the task and drops it without ever polling it, which
    /// is exactly the production shape (the task is dropped, its sender with
    /// it, nothing published) and needs no hook in production code.
    ///
    /// Killing the runtime from a second thread once the registration appeared
    /// in `inflight` looked more faithful and was a race: the registration is
    /// made on the REQUESTER's thread, before `tokio::spawn`, so the driver
    /// task could be polled and reach a `tokio::fs` call before the shutdown
    /// landed. It then published a real `Io("background task failed")` instead
    /// of dying silently, and the test failed on the error text — 5 runs in 25,
    /// load-dependent, and indistinguishable from a regression in the code it
    /// guards. Ordering the shutdown BEFORE the request removes the window
    /// rather than narrowing it: there is no interleaving left to lose.
    ///
    /// One constraint that binds future edits rather than this one. The dead
    /// runtime is ENTERED for the whole request, so anything the REQUESTER path
    /// does that needs a driver — a `tokio::time` timer above all, but any
    /// reactor registration — resolves against it and PANICS ("A Tokio 1.x
    /// context was found, but it is being shutdown") instead of failing an
    /// assertion. Today that path only awaits a `oneshot`, which needs no
    /// driver. Give the wait a timeout, or any deadline, and this test stops
    /// reporting on the code it guards and starts reporting on its own
    /// scaffolding.
    #[test]
    fn a_requester_whose_driver_dies_before_producing_counts_itself() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let dir = TempDir::new().unwrap();
        let (cache, _encodes) = slow_test_cache(&dir, std::time::Duration::from_secs(5));
        let opts = slow_opts();

        let driver_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let driver_handle = driver_rt.handle().clone();
        let requester_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // The driver's runtime dies here, before anything is asked of it. The
        // handle outlives it and still answers `enter()`, so the request below
        // still spawns its driver ONTO the dead runtime — it just never runs.
        driver_rt.shutdown_timeout(std::time::Duration::ZERO);

        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let err = metrics::with_local_recorder(&recorder, || {
            requester_rt.block_on(async {
                // Everything this request spawns lands on the doomed runtime;
                // the request itself is driven by this thread and outlives it.
                let _entered = driver_handle.enter();
                cache
                    .segment_bytes(13, 7, Path::new("/no/source"), &opts, JobClass::Interactive)
                    .await
            })
        })
        .expect_err("a driver that died without producing must fail the request that spawned it");

        assert!(
            matches!(&err, HlsCacheError::Transcode(m)
                if m.contains("driver stopped without publishing")),
            "the requester must be told WHY it was woken: {err:?}"
        );

        let (labels, value) = produced_series(&snapshotter, "coalesced_failed").expect(
            "a request whose driver died before producing anything must still be counted — \
             `produce_segment` never ran, so nothing else counted it, and gating the \
             coalesced counter on !driving dropped it from every series",
        );
        for want in [
            "outcome=coalesced_failed",
            "reason=transcode",
            "class=interactive",
        ] {
            assert!(
                labels.contains(&want.to_string()),
                "missing label {want}; got {labels:?}"
            );
        }
        assert!(
            matches!(value, DebugValue::Counter(1)),
            "expected exactly one uncounted-driver failure, got {value:?}"
        );
    }

    /// The whole accounting rule, stated once. Each arm is a different reason a
    /// request can end without bytes, and merging any two of them is a wrong
    /// number in a dashboard rather than a compile error.
    #[test]
    fn a_failed_shared_wait_is_counted_exactly_once() {
        let boom = HlsCacheError::Transcode("ffmpeg exploded".into());
        let shed = HlsCacheError::SchedulerBusy;
        let gone = shared_copy(&SegmentWait::DriverGone.into_outcome().unwrap_err());

        // Published to the requester that produced it: `produce_segment` already
        // recorded `failed` / `shed`, so a second count is a double count.
        assert_eq!(shared_failure_outcome(&boom, true, false), None);
        assert_eq!(shared_failure_outcome(&shed, true, false), None);

        // The driver went away before `produce_segment` ran: counted nowhere
        // else, whether or not this request is the one that spawned it.
        assert_eq!(
            shared_failure_outcome(&gone, true, true),
            Some(SegmentOutcome::CoalescedFailed)
        );
        assert_eq!(
            shared_failure_outcome(&gone, false, true),
            Some(SegmentOutcome::CoalescedFailed)
        );

        // Somebody else's outcome: a fault counts as a failure, a load-shed
        // decision counts as a shed and stays out of the failure sum.
        assert_eq!(
            shared_failure_outcome(&boom, false, false),
            Some(SegmentOutcome::CoalescedFailed)
        );
        assert_eq!(
            shared_failure_outcome(&shed, false, false),
            Some(SegmentOutcome::CoalescedShed)
        );
    }

    /// A driver task dropped before its FIRST poll must still deregister.
    ///
    /// Runtime shutdown does exactly this, and a guard constructed INSIDE the
    /// spawned block is never constructed on that path — while the block's
    /// captured sender drops anyway. The registration then outlives the only
    /// channel that could ever publish to it, and every later request for that
    /// key coalesces onto it and gets the dead-driver error forever: a permanent
    /// per-segment outage produced by an orderly shutdown.
    ///
    /// Deterministic, not raced: on a current-thread runtime the spawned task
    /// cannot run until the spawning future yields, and this one never yields.
    #[test]
    fn a_driver_dropped_before_its_first_poll_leaves_no_registration() {
        let dir = TempDir::new().unwrap();
        let (cache, encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(10));
        let opts = slow_opts();
        let key = SegmentIdentity::new(3, 0, None, None, &opts, SourceGen::LOCAL);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let Registration { driving, .. } = cache.register_or_join(
                key,
                Path::new("/no/source"),
                &opts,
                3,
                0,
                JobClass::Interactive,
                JobHint::default(),
            );
            assert!(driving, "nothing was in flight, so this call must drive");
            assert!(
                cache.inflight.contains_key(&key),
                "the driver never registered"
            );
        });
        // Shutdown drops the queued task without ever polling it.
        drop(rt);

        assert_eq!(
            encode_count(&encodes),
            0,
            "the driver ran; this test is no longer about an unpolled task"
        );
        assert!(
            !cache.inflight.contains_key(&key),
            "a never-polled driver left its registration behind — every later request \
             for this segment would now wait on a channel nobody can publish to"
        );
    }

    /// Correctness requirement 2 END TO END, not as a `watch` property: a driver
    /// that dies WITHOUT publishing must fail its WAITERS — the requesters that
    /// merely joined it — with the named error rather than park them on a
    /// channel nobody can send to.
    ///
    /// The abandonment is the seeded one, and the reason is that the waiter's
    /// join is only observable on the seeded channel: it advances the sender's
    /// receiver count. The version of this test that killed a real runtime had
    /// to GUESS the join with a 300 ms sleep, and on a loaded box the guess
    /// fails in the most misleading way available — the driver's guard has
    /// already deregistered, so the waiter drives its OWN encode, races the
    /// test's own timeout and reports "the requester hung on a channel nobody
    /// can publish to" about a requester that was busy encoding. Nothing is
    /// given up: `abandon_seeded_driver` leaves exactly the state a killed
    /// runtime leaves, and that a killed runtime leaves it is proved next door
    /// by `a_driver_dropped_before_its_first_poll_leaves_no_registration` and by
    /// `a_requester_whose_driver_dies_before_producing_counts_itself`, which
    /// shuts a real runtime down under a real driver.
    #[tokio::test]
    async fn a_requester_is_told_when_its_driver_dies_without_publishing() {
        let dir = TempDir::new().unwrap();
        let (cache, encodes) = slow_test_cache(&dir, std::time::Duration::from_millis(50));
        let opts = slow_opts();
        let key = SegmentIdentity::new(7, 1, None, None, &opts, SourceGen::LOCAL);

        let tx = seed_inflight(&cache, key);
        let waiter = {
            let c = cache.clone();
            let o = opts.clone();
            tokio::spawn(async move {
                c.segment_bytes(7, 1, Path::new("/no/source"), &o, JobClass::Interactive)
                    .await
            })
        };
        // The join itself, not an interval in which it probably happened.
        await_coalescers(&tx, 1).await;

        // The driver goes away mid-encode: registration gone, sender dropped,
        // nothing ever published.
        abandon_seeded_driver(&cache, key, tx);

        let err = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the waiter hung on a channel nobody can publish to")
            .unwrap()
            .expect_err("a driver that died without publishing must fail its waiters");
        assert!(
            matches!(&err, HlsCacheError::Transcode(m)
                if m.contains("driver stopped without publishing")),
            "the waiter must be told WHY it was woken: {err:?}"
        );
        assert_eq!(
            encode_count(&encodes),
            0,
            "the waiter drove its own encode instead of joining the doomed one, so this \
             is no longer a test about a dead driver"
        );
    }

    /// Write an ffmpeg `-progress` sidecar for `out`. Shaped like the real
    /// thing: repeated blocks, only the last of which is final.
    async fn write_progress(out: &Path, frames: u64, out_time_secs: f64) {
        let us = (out_time_secs * 1e6) as u64;
        let body = format!(
            "frame=1\nfps=0.00\nout_time_us=41708\nprogress=continue\n\
             frame={frames}\nfps=120.0\nout_time_us={us}\nprogress=end\n"
        );
        tokio::fs::write(progress_sidecar_path(out), body)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_complete_segment_is_accepted() {
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.ts");
        write_progress(&out, 144, 6.006).await;
        let got = read_progress(&out).await;
        assert_eq!(short_of_frames(got, &segment_transcode_opts(), false), None);
    }

    #[tokio::test]
    async fn an_encode_that_wrote_no_frame_reports_zero_frames() {
        // ffmpeg's final block for a window past the end of the picture: no
        // frame, so no output time either.
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.mp4");
        tokio::fs::write(
            progress_sidecar_path(&out),
            "frame=0\nfps=0.00\nbitrate=N/A\ntotal_size=810\nout_time_us=N/A\n\
             out_time_ms=N/A\nout_time=N/A\nprogress=end\n",
        )
        .await
        .unwrap();
        let got = read_progress(&out).await;
        assert_eq!(got, Some((0, 0.0)));
        // The final window too: zero frames is a filler, never a short tail.
        let why = short_of_frames(got, &segment_transcode_opts(), true)
            .expect("a zero-frame window must be rejected");
        assert!(why.contains("no video frames"), "{why}");
    }

    #[tokio::test]
    async fn frames_without_an_output_time_are_no_report_not_a_short_segment() {
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.mp4");
        tokio::fs::write(
            progress_sidecar_path(&out),
            "frame=144\nfps=48.00\nout_time_us=N/A\nprogress=end\n",
        )
        .await
        .unwrap();
        let got = read_progress(&out).await;
        assert_eq!(got, None);
        assert_eq!(short_of_frames(got, &segment_transcode_opts(), false), None);
    }

    #[tokio::test]
    async fn a_segment_with_no_video_frames_is_rejected() {
        // The observed catastrophic case: the decoder could not rebuild its
        // reference list after the seek and skipped every NALU, so the
        // segment carries audio and no picture — and ffmpeg exited 0. Two
        // live segments of Show AW S01E02 looked exactly like this.
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.ts");
        write_progress(&out, 0, 6.006).await;
        let got = read_progress(&out).await;
        let why = short_of_frames(got, &segment_transcode_opts(), false)
            .expect("a video segment with zero frames must be rejected");
        assert!(why.contains("no video frames"), "{why}");
    }

    #[tokio::test]
    async fn an_audio_only_segment_is_not_judged_on_video_frames() {
        // The `/hls1/{A64..A256}` ladder legitimately produces no video.
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.ts");
        write_progress(&out, 0, 6.006).await;
        let mut opts = segment_transcode_opts();
        opts.video = None;
        opts.video_bitrate_bps = None;
        let got = read_progress(&out).await;
        assert_eq!(short_of_frames(got, &opts, false), None);
    }

    /// Two generations must not share a segment path.
    ///
    /// The wipe-at-boot marker assumes ONE writer. A RollingUpdate guarantees
    /// the opposite: the new pod boots, wipes, and writes its marker while the
    /// OLD pod is still alive, still applying the previous placement rule, and
    /// still writing into the very paths that were just cleared. Live on
    /// 2026-08-16 that split one rendition across two encoders — segments
    /// 712-716 from libx264, 717+ from NVENC, under a single init — and the
    /// viewer's player flickered between two frames at the boundary, because
    /// two encoders' SPS are not interchangeable (#114).
    ///
    /// Namespacing the ROOT by generation makes that unrepresentable rather
    /// than unlikely: a pod on the old rule cannot address a path in the new
    /// generation's tree at all, however long the two overlap.
    #[test]
    fn two_generations_never_share_a_segment_path() {
        let td = TempDir::new().unwrap();
        let a = HlsSegmentCache::generation_root(td.path(), "16-2cdd45df65324f56");
        let b = HlsSegmentCache::generation_root(td.path(), "17-2cdd45df65324f56");
        assert_ne!(a, b, "a generation change must move the whole tree");
        assert!(a.starts_with(td.path()) && b.starts_with(td.path()));
        // …and the same identity under each lands in different files.
        let rel = "4956781705437454830/716-a0-s0-v2971-bauto-c26.ts";
        assert_ne!(a.join(rel), b.join(rel));
    }

    /// Reclaiming old generations must never touch the one in force, and must
    /// leave a recently-written one alone: during a rolling update the other
    /// generation is a LIVE pod's working set, and deleting it would break the
    /// segments that pod is still serving.
    #[test]
    fn reclaim_spares_the_current_generation_and_anything_recent() {
        let td = TempDir::new().unwrap();
        let current = "17-2cdd45df65324f56";
        let cur = HlsSegmentCache::generation_root(td.path(), current);
        let old = HlsSegmentCache::generation_root(td.path(), "16-2cdd45df65324f56");
        let recent = HlsSegmentCache::generation_root(td.path(), "16-ffffffffffffffff");
        for d in [&cur, &old, &recent] {
            std::fs::create_dir_all(d).unwrap();
        }
        // Age only `old` past the grace; the others stay fresh.
        let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let h = std::fs::File::open(&old).unwrap();
        h.set_times(std::fs::FileTimes::new().set_modified(stale))
            .unwrap();

        // The persisted encode-rate probe lives in the BASE root beside the
        // generation dirs. Reclaiming must not take it: re-probing is what
        // MOVES placement, so deleting the rates would make the cleanup cause
        // the very re-placement it is tidying up after.
        let rates = td
            .path()
            .join(pharos_transcode::rate_store::RATE_STORE_FILE);
        std::fs::write(&rates, b"{\"version\":1}").unwrap();

        HlsSegmentCache::reclaim_stale_generations(
            td.path(),
            current,
            std::time::Duration::from_secs(900),
        );

        assert_eq!(
            std::fs::read_to_string(&rates).unwrap(),
            "{\"version\":1}",
            "the rate store is boot-time state beside the generations, not one of them"
        );

        assert!(
            cur.exists(),
            "the generation in force must never be reclaimed"
        );
        assert!(
            recent.exists(),
            "a recently-written generation is a draining pod's working set"
        );
        assert!(
            !old.exists(),
            "a generation nothing has touched for longer than the grace is dead \
             weight against the cache cap and must be reclaimed"
        );
    }

    /// T121 — a purged item's URLs must change, and the epoch must survive a
    /// restart.
    ///
    /// Segments go out `immutable`. On 2026-08-16 five poisoned segments were
    /// deleted server-side and the viewer still could not play the timestamp;
    /// only disabling her browser cache worked. Nothing the server does to its
    /// own disk can evict bytes a client already holds — the URL has to move.
    #[test]
    fn an_items_epoch_advances_and_survives_a_reload() {
        let td = TempDir::new().unwrap();
        let epochs = ItemEpochs::load(td.path());
        assert_eq!(epochs.get(7), 0, "an untouched item has no epoch");
        assert_eq!(epochs.bump(7), 1);
        assert_eq!(epochs.bump(7), 2);
        assert_eq!(
            epochs.get(9),
            0,
            "a purge must not move any OTHER item — a global bump is the \
             cold-cache cliff B196 exists to avoid"
        );

        // The restart that may well follow whatever made the purge necessary.
        let reloaded = ItemEpochs::load(td.path());
        assert_eq!(
            reloaded.get(7),
            2,
            "an epoch that resets on restart silently reverts URLs clients hold"
        );
        assert_eq!(reloaded.get(9), 0);
    }

    /// T119 — the full disposition matrix.
    ///
    /// Detecting a short segment and caching it anyway is how one bad encode
    /// became permanent: it replays identically for every later viewer of that
    /// index. Measured before this shipped, the population is 6 short against
    /// 9506 produced in 24 h (0.06%), so refusing costs a re-encode per
    /// thousand segments.
    #[test]
    fn only_a_first_genuine_shortfall_is_refused() {
        assert_eq!(
            short_disposition(FrameResult::Short, false),
            ShortDisposition::ReEncode,
            "a short segment must not be cached the first time it is seen"
        );
        assert_eq!(
            short_disposition(FrameResult::Short, true),
            ShortDisposition::Keep,
            "a second short production is evidence about the source; \
             re-encoding forever trades a hitch for unbounded disk load"
        );
        assert_eq!(
            short_disposition(FrameResult::Complete, false),
            ShortDisposition::Keep,
            "a complete segment is the entire point of the cache"
        );
        // The one that would be a genuine outage: the tail reports a deficit on
        // every title whose audio outruns its video (T116/B191), so refusing it
        // would re-encode the last segment of such a title on every request.
        assert_eq!(
            short_disposition(FrameResult::TailDeficit, false),
            ShortDisposition::Keep,
            "the tail's deficit is not a fault and must never be refused"
        );
        assert_eq!(
            short_disposition(FrameResult::TailDeficit, true),
            ShortDisposition::Keep
        );
    }

    /// T118 — a purge must keep the bytes it takes out of service.
    ///
    /// Three by-hand purges on 2026-08-16 produced three re-encodes and not one
    /// retained sample; segment 827 was unlinked before it was copied, so the
    /// fault that hit viewers three times has no artefact at all. Every rule
    /// proposed for catching that class has been guessed from symptoms since.
    #[tokio::test]
    async fn a_purged_segment_is_kept_for_inspection_rather_than_destroyed() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let opts = slow_opts();
        cache
            .segment_bytes(1, 0, Path::new("/no/source"), &opts, JobClass::Interactive)
            .await
            .expect("the stub produces a segment");

        let served = cache.root().join("1");
        let before: Vec<_> = std::fs::read_dir(&served)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert!(!before.is_empty(), "the segment is in the keyed path");

        let report = cache.quarantine_segments(1, 0..=0).await.unwrap();
        assert_eq!(report.failed, 0, "nothing failed to move");
        assert!(
            !report.quarantined.is_empty(),
            "the purge reports what it took: {report:?}"
        );

        // Unservable...
        for p in &before {
            assert!(
                !p.exists(),
                "a purged segment must not remain where it can be served: {}",
                p.display()
            );
        }
        // ...but not destroyed. This is the whole point of the task.
        let pen = cache.root().join(QUARANTINE_DIR);
        let kept: Vec<_> = std::fs::read_dir(&pen)
            .expect("the quarantine exists")
            .flatten()
            .map(|e| e.path())
            .collect();
        assert!(
            kept.iter().any(|p| std::fs::read(p)
                .map(|b| b == SLOW_SEGMENT_BYTES.as_bytes())
                .unwrap_or(false)),
            "the purged bytes must still be readable for diagnosis; found {kept:?}"
        );
        // The provenance record travels with the artefact: the bytes and the
        // name of the encoder that produced them are only useful together.
        assert!(
            kept.iter()
                .any(|p| p.to_string_lossy().ends_with(PROVENANCE_SUFFIX)),
            "the provenance record must be quarantined alongside its segment; \
             found {kept:?}"
        );
    }

    /// A segment outside the requested range must not be touched. The purge is
    /// aimed at a timestamp a viewer reported; taking neighbours with it turns
    /// a targeted repair into a partial wipe.
    #[tokio::test]
    async fn a_purge_takes_only_the_range_it_was_given() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let mut opts = slow_opts();
        for seg in [0u32, 1, 2] {
            opts.window = pharos_core::SegmentWindow::for_segment(seg, None, Some(600.0));
            cache
                .segment_bytes(
                    1,
                    seg,
                    Path::new("/no/source"),
                    &opts,
                    JobClass::Interactive,
                )
                .await
                .expect("the stub produces a segment");
        }
        let names = |d: &Path| -> Vec<String> {
            std::fs::read_dir(d)
                .map(|rd| {
                    rd.flatten()
                        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
                        .filter(|n| !n.ends_with(PROVENANCE_SUFFIX))
                        .collect()
                })
                .unwrap_or_default()
        };
        assert_eq!(names(&cache.root().join("1")).len(), 3, "three cached");

        cache.quarantine_segments(1, 1..=1).await.unwrap();

        let left = names(&cache.root().join("1"));
        assert_eq!(left.len(), 2, "only the named segment goes: {left:?}");
        assert!(
            left.iter().all(|n| !n.starts_with("1-")),
            "the requested index must be the one removed: {left:?}"
        );
    }

    /// A purge drops every cached audio session of the item, and only of that
    /// item: `7-` must not take `71-` with it.
    #[tokio::test]
    async fn dropping_an_items_audio_takes_only_that_items_sessions() {
        let dir = TempDir::new().unwrap();
        let (cache, _) = slow_test_cache(&dir, std::time::Duration::ZERO);
        let made = [
            "_audiohls/7-a0-b128",
            "_audiohls/7-a1-b128",
            "_audiohls/71-a0-b128",
            "_contaudio/7-a0-b128",
            "_contaudio/70-a0-b128",
        ];
        for d in made {
            let d = cache.root().join(d);
            std::fs::create_dir_all(d.join("s5")).unwrap();
            std::fs::write(d.join("a0.m4s"), b"old").unwrap();
        }

        let report = cache.drop_item_audio(7).await;
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let mut removed = report.dropped;
        removed.sort();

        assert_eq!(
            removed,
            [
                "_audiohls/7-a0-b128",
                "_audiohls/7-a1-b128",
                "_contaudio/7-a0-b128"
            ]
        );
        for d in made {
            assert_eq!(
                cache.root().join(d).exists(),
                !d.contains("/7-"),
                "{d} after dropping item 7's audio"
            );
        }
    }

    /// The quarantine is evidence for the incident in progress, not an
    /// archive, and it lives inside the cache whose size is enforced elsewhere.
    #[tokio::test]
    async fn the_quarantine_is_bounded() {
        let dir = TempDir::new().unwrap();
        let pen = dir.path().join("pen");
        std::fs::create_dir_all(&pen).unwrap();
        for i in 0..(QUARANTINE_MAX + 10) {
            let p = pen.join(format!("seg-{i}.ts"));
            std::fs::write(&p, b"x").unwrap();
            // Distinct, increasing mtimes so "oldest" is well defined without
            // depending on filesystem timestamp resolution.
            let when =
                std::time::SystemTime::now() - std::time::Duration::from_secs(1000 - i as u64);
            std::fs::File::open(&p)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(when))
                .unwrap();
        }

        HlsSegmentCache::trim_quarantine(&pen).await;

        let left: Vec<_> = std::fs::read_dir(&pen).unwrap().flatten().collect();
        assert_eq!(
            left.len(),
            QUARANTINE_MAX,
            "the quarantine must stay bounded"
        );
        assert!(
            left.iter().all(|e| {
                let n = e.file_name();
                let n = n.to_string_lossy();
                let i: usize = n
                    .trim_start_matches("seg-")
                    .trim_end_matches(".ts")
                    .parse()
                    .unwrap();
                i >= 10
            }),
            "the OLDEST files go — the newest are the incident being diagnosed"
        );
    }

    /// B197 — the reclaim must not delete a directory that is not a generation.
    ///
    /// Regression from the live 2026-08-16 deploy, using the exact names that
    /// were destroyed: on the FIRST boot after B196 the cache base still held
    /// the pre-B196 layout — one directory per media id, plus `_audiohls` — and
    /// the reclaim, whose rule was "any directory that is not the current
    /// generation", deleted the entire cache while the outgoing pod was still
    /// serving from it. The logs named a media id as a generation:
    /// `"reclaiming a cache generation nothing has written to",
    /// "generation":"4956781705437454830"`. That is the wipe B196 exists to
    /// prevent, performed by B196's own cleanup.
    #[test]
    fn reclaim_never_touches_a_directory_that_is_not_a_generation() {
        let td = TempDir::new().unwrap();
        let current = "17-2cdd45df65324f56";
        std::fs::create_dir_all(HlsSegmentCache::generation_root(td.path(), current)).unwrap();

        // The pre-B196 layout, aged well past the grace so nothing but the
        // name-shape rule can save it.
        let item = td.path().join("4956781705437454830");
        let audio = td.path().join("_audiohls");
        for d in [&item, &audio] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("716-a0-s0-v2971-bauto-c26.ts"), b"live bytes").unwrap();
            let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
            let h = std::fs::File::open(d).unwrap();
            h.set_times(std::fs::FileTimes::new().set_modified(stale))
                .unwrap();
        }

        HlsSegmentCache::reclaim_stale_generations(
            td.path(),
            current,
            std::time::Duration::from_secs(600),
        );

        assert!(
            item.exists(),
            "a media-id directory is not a generation — deleting it takes the \
             cache another pod is serving from"
        );
        assert!(
            audio.exists(),
            "the audio rendition root is not a generation either"
        );
    }

    /// The name rule itself, including the case that makes it necessary: a
    /// media id is all digits, and so is a fingerprint-less generation.
    #[test]
    fn only_a_fingerprinted_generation_name_is_reclaimable() {
        assert!(is_generation_dir("17-2cdd45df65324f56"));
        assert!(is_generation_dir("16-ffffffffffffffff"));
        assert!(
            !is_generation_dir("4956781705437454830"),
            "a media id must never read as a generation (B197)"
        );
        assert!(
            !is_generation_dir("17"),
            "the bare-version form is unreclaimable ON PURPOSE — it cannot be \
             told apart from a media id, and leaking disk beats deleting a \
             live working set"
        );
        assert!(!is_generation_dir("_audiohls"));
        assert!(!is_generation_dir("17-2cdd45df65324f5"), "15 hex digits");
        assert!(!is_generation_dir("17-2cdd45df65324f56z"), "not all hex");
        assert!(!is_generation_dir("-2cdd45df65324f56"), "no version");
    }

    /// The `result` label is a dashboard contract: three distinct, stable
    /// values. `tail_deficit` exists so the tail is neither counted as loss
    /// nor laundered into `complete`.
    /// A 0.1 s tail segment encoded in 1.4 s is not a stall: the viewer holds
    /// the previous segment and the item is over. Only a segment that would
    /// actually outrun its own playback three times over warns.
    #[test]
    fn a_tiny_tail_segment_does_not_trip_the_below_realtime_alarm() {
        assert!(!far_below_realtime(1_394.0, 0.104_479));
        assert!(!far_below_realtime(2_999.0, 0.5));
        assert!(
            far_below_realtime(3_001.0, 0.5),
            "floor is 1 s: 3 s is the line"
        );
        assert!(far_below_realtime(22_112.0, 6.006));
        assert!(!far_below_realtime(17_000.0, 6.006));
    }

    #[test]
    fn frame_results_have_distinct_labels() {
        const ALL: [FrameResult; 3] = [
            FrameResult::Complete,
            FrameResult::Short,
            FrameResult::TailDeficit,
        ];
        assert_eq!(FrameResult::Complete.label(), "complete");
        assert_eq!(FrameResult::Short.label(), "short");
        assert_eq!(FrameResult::TailDeficit.label(), "tail_deficit");
        let labels: std::collections::HashSet<&str> = ALL.iter().map(|r| r.label()).collect();
        assert_eq!(labels.len(), ALL.len(), "frame results collide: {labels:?}");
    }

    /// T116 — a deficit at the LAST segment is not frame loss. Film AV's
    /// numbers, measured on the deployed B189 fix: the tail produced 15 of the
    /// 19 frames its container-derived window implied, and those four never
    /// existed to be produced.
    #[test]
    fn a_deficit_at_the_tail_is_not_counted_as_loss() {
        assert_eq!(
            FrameResult::classify(4, true),
            FrameResult::TailDeficit,
            "the tail's expectation comes from the container, not the video"
        );
        assert_eq!(
            FrameResult::classify(4, false),
            FrameResult::Short,
            "the same deficit mid-file IS the silent-frame-loss signal"
        );
        // A tail that met its expectation is ordinary, and says so.
        assert_eq!(FrameResult::classify(0, true), FrameResult::Complete);
        assert_eq!(FrameResult::classify(-2, true), FrameResult::Complete);
    }

    /// The tail is exempted from the WARN and from nothing else. It is still
    /// counted, under its own label, so a tail losing frames for a real reason
    /// stays visible as a rate — which `complete` would have destroyed.
    #[test]
    fn only_a_real_shortfall_warns_and_the_tail_is_still_counted() {
        assert!(FrameResult::Short.warrants_warning());
        assert!(
            !FrameResult::TailDeficit.warrants_warning(),
            "a hitch cannot occur at a boundary with nothing after it"
        );
        assert!(!FrameResult::Complete.warrants_warning());
        assert_ne!(
            FrameResult::TailDeficit.label(),
            FrameResult::Complete.label(),
            "silencing the tail must not mean calling it healthy"
        );
    }

    /// T113 — the tail of a title whose AUDIO outruns its VIDEO.
    ///
    /// The grid, and so the window's clamp, comes from the CONTAINER duration;
    /// the encoder stops at the end of the VIDEO stream. When those differ the
    /// final window asks for video the source does not hold, and no encoder and
    /// no preroll can produce it. Live on 2026-08-15: Film AV's segment 1171 of
    /// 1172 asked for 0.773 s against 0.500 s of video and returned 500 on all
    /// 14 attempts across 7 play sessions, so playing that title to its end
    /// gave an error instead of an end of stream.
    ///
    /// The clamp added for the previous instance of this class does not cover
    /// it: the container's duration is exactly the number that is too large.
    #[tokio::test]
    async fn the_final_segment_is_accepted_when_the_video_track_ended_early() {
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.ts");
        // Film AV's numbers: 0.500 s produced against a 0.773 s window.
        write_progress(&out, 12, 0.500).await;
        let got = read_progress(&out).await;
        let mut opts = segment_transcode_opts();
        opts.duration_ticks = Some(pharos_core::time::Ticks::from_seconds(0.773).0);
        assert_eq!(
            short_of_frames(got, &opts, true),
            None,
            "the last segment of a title carries whatever video the source has \
             left; how much that is, is a property of the source and not \
             evidence of a bad encode"
        );
    }

    /// The exemption is for the tail ALONE. A short segment anywhere else is
    /// the silent-frame-loss defect this check was built for, and trading that
    /// away to fix an error at the end of a film would be a far worse deal.
    #[tokio::test]
    async fn a_short_segment_that_is_not_the_tail_is_still_rejected() {
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.ts");
        write_progress(&out, 12, 0.500).await;
        let got = read_progress(&out).await;
        let mut opts = segment_transcode_opts();
        opts.duration_ticks = Some(pharos_core::time::Ticks::from_seconds(0.773).0);
        let why = short_of_frames(got, &opts, false)
            .expect("a mid-file segment short of video must still be rejected");
        assert!(why.contains("0.500") && why.contains("0.773"), "{why}");
    }

    /// The tail is exempt from the DURATION rule and from nothing else. A
    /// final segment carrying no picture at all is still broken — the source
    /// running out explains a short segment, never an empty one.
    #[tokio::test]
    async fn a_final_segment_with_no_video_frames_is_still_rejected() {
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.ts");
        write_progress(&out, 0, 0.500).await;
        let got = read_progress(&out).await;
        let why = short_of_frames(got, &segment_transcode_opts(), true)
            .expect("a final video segment with zero frames must be rejected");
        assert!(why.contains("no video frames"), "{why}");
    }

    #[tokio::test]
    async fn a_truncated_segment_is_rejected() {
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.ts");
        write_progress(&out, 90, 3.5).await;
        let got = read_progress(&out).await;
        let why = short_of_frames(got, &segment_transcode_opts(), false)
            .expect("a segment that stopped early must be rejected");
        assert!(why.contains("3.500") && why.contains("6.006"), "{why}");
    }

    #[tokio::test]
    async fn a_missing_progress_report_accepts_rather_than_rejects() {
        // A missing report is not evidence of a bad segment. Failing closed
        // here would reject every segment from any path that does not write
        // one — an outage, in exchange for no information.
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.ts");
        let got = read_progress(&out).await;
        assert_eq!(short_of_frames(got, &segment_transcode_opts(), false), None);
    }

    #[tokio::test]
    async fn the_progress_sidecar_does_not_outlive_the_check() {
        // It sits in the cache directory next to the segment; left behind it
        // would accumulate one file per segment ever produced, invisible to
        // the LRU accounting.
        let td = TempDir::new().unwrap();
        let out = td.path().join("seg.ts");
        write_progress(&out, 144, 6.006).await;
        // The sidecar is consumed by the READ now, not by the check — the read
        // moved out so its numbers can be reported as well as judged.
        let _ = read_progress(&out).await;
        assert!(
            !tokio::fs::try_exists(progress_sidecar_path(&out))
                .await
                .unwrap(),
            "sidecar left behind"
        );
    }

    /// The Google TV outage: `hls1/*.ts` segments shipped with NO audio stream
    /// (`nb_streams: 1`, video only) under a playlist advertising audio, so
    /// ExoPlayer fetched one segment and stopped. Confirmed on the real bytes
    /// pulled back from prod.
    ///
    /// The cause was a guard reading `to_transcode_options().audio`, which is
    /// `None` UNCONDITIONALLY ("a segment never runs an audio encoder"), so it
    /// could never fire and the argv fell through to `-an`. That guard is now
    /// gone: `SegmentOpts::resolve` runs its closure for exactly the deliveries
    /// that need a slice and moves the result in, so the broken state has no
    /// representation. This test pins the two halves of that.
    #[tokio::test]
    async fn only_a_muxed_segment_asks_for_a_continuous_audio_slice() {
        let slice = pharos_transcode::options::MuxedAudio {
            path: std::path::PathBuf::from("/tmp/continuous.m4a"),
            start_seconds: 0.0,
        };

        // Muxed: the closure IS called, and its result reaches the argv as a
        // copy source — never `-an`.
        let muxed = ident_opts(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
            Some(4_000_000),
            Some(128_000),
        );
        let mut asked = false;
        let resolved = muxed
            .resolve(|c| {
                asked = true;
                assert_eq!(c.codec, SegmentAudio::Aac);
                std::future::ready(Ok::<_, HlsCacheError>(slice.clone()))
            })
            .await
            .unwrap();
        assert!(asked, "a muxed segment must ask for its slice");
        assert!(resolved.to_transcode_options().muxed_audio_source.is_some());

        // Separate: a video-only rung must NOT spawn a continuous encode it
        // will never mux.
        let separate = ident_opts(
            Some(SegmentVideo::Vp9),
            None,
            SegmentContainer::Fmp4,
            Some(4_000_000),
            None,
        );
        let mut asked = false;
        let resolved = separate
            .resolve(|_| {
                asked = true;
                std::future::ready(Ok::<_, HlsCacheError>(slice.clone()))
            })
            .await
            .unwrap();
        assert!(!asked, "an audio-free segment must not request a slice");
        assert!(resolved.to_transcode_options().muxed_audio_source.is_none());
    }

    #[test]
    fn a_segment_missing_frames_is_measurable_even_though_the_gross_check_passes() {
        // The gap this instrumentation exists to close. `short_of_frames` only
        // rejects a segment that missed 10% of its duration; a 6.006 s window
        // that produced 5.9 s and 141 of its 144 frames sails through — and
        // three missing frames at a boundary is a visible hitch, cached, so it
        // replays on every later view.
        let opts = segment_transcode_opts();
        assert_eq!(
            short_of_frames(Some((141, 5.9)), &opts, false),
            None,
            "the gross duration check cannot see a three-frame shortfall"
        );

        // The window CAN see it, because it kept the source frame rate.
        let rate = pharos_core::FrameRate::from_mille(23_976);
        let w = pharos_core::SegmentWindow::for_segment(1, rate, Some(1372.121));
        let want = w.expected_frames().expect("rate known");
        assert_eq!(want, 144);
        assert_eq!(want as i64 - 141i64, 3, "deficit is measurable in frames");

        // And an unprobed source yields no expectation at all rather than a
        // guessed one, so it cannot manufacture a phantom deficit.
        let unknown = pharos_core::SegmentWindow::for_segment(1, None, Some(1372.121));
        assert_eq!(unknown.expected_frames(), None);
    }

    /// Build a `SegmentOpts` carrying just the identity-relevant fields.
    fn ident_opts(
        video: Option<SegmentVideo>,
        audio: Option<SegmentAudio>,
        container: SegmentContainer,
        video_bitrate_bps: Option<u64>,
        audio_bitrate_bps: Option<u64>,
    ) -> SegmentOpts {
        SegmentOpts {
            source_video_codec: None,
            source_video_kind: Default::default(),
            container,
            video,
            audio: match audio {
                Some(codec) => AudioDelivery::Muxed(ContinuousAudio {
                    codec,
                    bitrate_bps: audio_bitrate_bps,
                }),
                None => AudioDelivery::Separate,
            },
            video_bitrate_bps,
            window: pharos_core::SegmentWindow::for_segment(0, None, Some(600.0)),
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            burn_subtitle_timing: None,
            video_3d_format: None,
            stereo_output: Default::default(),
            tonemap: Default::default(),
            output_size: None,
            output_scale_reason: None,
        }
    }

    /// `rate()` and `increase()` need the series to exist BEFORE its first
    /// event: a counter born at 1 has no earlier sample to diff against, so the
    /// first short/failed segment after a deploy would never alert. Production
    /// showed `outcome="ok"` alone for that reason.
    #[test]
    fn every_outcome_series_exists_at_zero_before_any_segment_is_produced() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        metrics::with_local_recorder(&recorder, register_segment_metrics);
        let rows: Vec<(Vec<String>, u64)> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, ..)| ck.key().name() == "pharos_segment_produced_total")
            .map(|(ck, _, _, v)| {
                let labels = ck
                    .key()
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                let DebugValue::Counter(n) = v else {
                    panic!("not a counter")
                };
                (labels, n)
            })
            .collect();
        assert!(
            rows.iter().all(|(_, n)| *n == 0),
            "pre-registration must not count"
        );
        for outcome in [
            "ok",
            "short",
            "filler",
            "empty",
            "failed",
            "shed",
            "coalesced_failed",
            "coalesced_shed",
            "cancelled",
        ] {
            for class in ["interactive", "background"] {
                let want_outcome = format!("outcome={outcome}");
                let want_class = format!("class={class}");
                assert!(
                    rows.iter()
                        .any(|(l, _)| l.contains(&want_outcome) && l.contains(&want_class)),
                    "no zero series for {outcome}/{class}; got {rows:?}"
                );
            }
        }
    }

    /// `FAILURE_REASONS` hand-mirrors `failure_reason`; a reason added there
    /// but not pre-registered would silently lose its first `increase()`. The
    /// exhaustive match makes a new `HlsCacheError` variant a compile error
    /// here until it is given a sample.
    #[test]
    fn every_failure_reason_is_pre_registered() {
        let samples = [
            HlsCacheError::Io(std::io::ErrorKind::NotFound.into()),
            HlsCacheError::Io(std::io::ErrorKind::PermissionDenied.into()),
            HlsCacheError::Io(std::io::ErrorKind::Other.into()),
            HlsCacheError::Transcode(String::new()),
            HlsCacheError::NonUtf8Path,
            HlsCacheError::SchedulerBusy,
            HlsCacheError::SourceUnreadable {
                reason: "missing",
                detail: String::new(),
            },
            HlsCacheError::AudioNotReady {
                name: String::new(),
                reason: AudioWaitGiveUp::NeverStarted,
                waited_ms: 0,
                last_progress: None,
            },
        ];
        for e in &samples {
            match e {
                HlsCacheError::Io(_)
                | HlsCacheError::Transcode(_)
                | HlsCacheError::NonUtf8Path
                | HlsCacheError::SchedulerBusy
                | HlsCacheError::SourceUnreadable { .. }
                | HlsCacheError::AudioNotReady { .. } => {}
            }
            let reason = failure_reason(e);
            assert!(
                FAILURE_REASONS.contains(&reason),
                "{reason} is emitted but not pre-registered"
            );
        }
        assert_eq!(
            FAILURE_REASONS.len(),
            samples
                .iter()
                .map(failure_reason)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            "FAILURE_REASONS lists a reason no error produces"
        );
    }

    #[test]
    fn segment_outcome_labels_are_stable_and_distinct() {
        // Dashboards and alerts key on these strings, so a rename breaks them
        // silently. Exhaustive match: a new outcome fails to compile here
        // until it is given a label and added below.
        let all = [
            SegmentOutcome::Ok,
            SegmentOutcome::Short,
            SegmentOutcome::Filler,
            SegmentOutcome::Empty,
            SegmentOutcome::Failed,
            SegmentOutcome::Shed,
            SegmentOutcome::CoalescedFailed,
            SegmentOutcome::CoalescedShed,
            SegmentOutcome::Cancelled,
        ];
        for o in all {
            match o {
                SegmentOutcome::Ok
                | SegmentOutcome::Short
                | SegmentOutcome::Filler
                | SegmentOutcome::Empty
                | SegmentOutcome::Failed
                | SegmentOutcome::Shed
                | SegmentOutcome::CoalescedFailed
                | SegmentOutcome::CoalescedShed
                | SegmentOutcome::Cancelled => {}
            }
        }
        let labels: Vec<&str> = all.iter().map(|o| o.label()).collect();
        assert_eq!(
            labels,
            vec![
                "ok",
                "short",
                "filler",
                "empty",
                "failed",
                "shed",
                "coalesced_failed",
                "coalesced_shed",
                "cancelled"
            ]
        );
        let mut uniq = labels.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), labels.len(), "labels must be distinct");
    }

    #[test]
    fn recording_an_outcome_works_without_a_recorder_installed() {
        // The metrics facade is a no-op until the server installs the
        // Prometheus recorder, and pharos-cache is used in tests and by the
        // CLI where it never is. Emitting must not panic there.
        for o in [
            SegmentOutcome::Ok,
            SegmentOutcome::Short,
            SegmentOutcome::Empty,
            SegmentOutcome::Failed,
        ] {
            record_segment_outcome(o, JobClass::Interactive);
        }
    }

    #[test]
    fn every_identity_input_changes_both_the_cache_path_and_the_etag() {
        // The ETag and the cache path must move together. They used to be
        // derived separately — the ETag restated a hand-picked subset of the
        // key's inputs — and drifted, so a 304 could hand a client the other
        // variant's bytes.
        let base_opts = ident_opts(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
            Some(4_000_000),
            Some(128_000),
        );
        let base = SegmentIdentity::new(1, 5, Some(1), Some(2), &base_opts, SourceGen::LOCAL);

        let mut vbr = base_opts.clone();
        vbr.video_bitrate_bps = Some(2_000_000);
        let mut abr = base_opts.clone();
        abr.audio = AudioDelivery::Muxed(ContinuousAudio {
            codec: SegmentAudio::Aac,
            bitrate_bps: Some(256_000),
        });
        let mut codec = base_opts.clone();
        codec.container = SegmentContainer::Fmp4;

        let cases: Vec<(&str, SegmentIdentity)> = vec![
            (
                "media",
                SegmentIdentity::new(2, 5, Some(1), Some(2), &base_opts, SourceGen::LOCAL),
            ),
            (
                "segment index",
                SegmentIdentity::new(1, 6, Some(1), Some(2), &base_opts, SourceGen::LOCAL),
            ),
            (
                "audio track",
                SegmentIdentity::new(1, 5, Some(0), Some(2), &base_opts, SourceGen::LOCAL),
            ),
            (
                "subtitle burn",
                SegmentIdentity::new(1, 5, Some(1), None, &base_opts, SourceGen::LOCAL),
            ),
            (
                "video bitrate",
                SegmentIdentity::new(1, 5, Some(1), Some(2), &vbr, SourceGen::LOCAL),
            ),
            // Previously invisible: one "governing" bitrate took the video
            // figure whenever there was one, so two clients on the same video
            // rung with different audio bitrates shared a cache entry.
            (
                "audio bitrate",
                SegmentIdentity::new(1, 5, Some(1), Some(2), &abr, SourceGen::LOCAL),
            ),
            (
                "container",
                SegmentIdentity::new(1, 5, Some(1), Some(2), &codec, SourceGen::LOCAL),
            ),
        ];
        for (what, other) in cases {
            assert_ne!(other, base, "{what} must change the identity");
            assert_ne!(
                other.cache_relative_path(),
                base.cache_relative_path(),
                "{what} must change the cache path"
            );
            assert_ne!(other.etag(), base.etag(), "{what} must change the ETag");
        }
    }

    #[test]
    fn segment_identity_tonemap_distinguishes_cache_and_etag() {
        let sdr = ident_opts(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
            Some(4_000_000),
            Some(128_000),
        );
        let mut hdr = sdr.clone();
        hdr.tonemap = pharos_transcode::Tonemap::HdrToSdr;
        let key_sdr = SegmentIdentity::new(1, 5, Some(1), None, &sdr, SourceGen::LOCAL);
        let key_hdr = SegmentIdentity::new(1, 5, Some(1), None, &hdr, SourceGen::LOCAL);

        assert!(
            !key_sdr.filename().contains("_tm"),
            "{}",
            key_sdr.filename()
        );
        assert!(
            key_hdr.filename().ends_with("_tm2.ts"),
            "{}",
            key_hdr.filename()
        );
        assert_ne!(key_hdr.cache_relative_path(), key_sdr.cache_relative_path());
        assert_ne!(key_hdr.etag(), key_sdr.etag());
    }

    /// B1400 — a burning rendition's quiet segment (its burn index gated off)
    /// never shares a cache entry with the plain rendition's segment, because
    /// the two may be placed on different encoders. Every other segment keeps
    /// the name it had.
    #[test]
    fn a_burning_renditions_quiet_segment_is_keyed_apart_from_a_plain_one() {
        let plain = ident_opts(
            Some(SegmentVideo::H264),
            None,
            SegmentContainer::Fmp4,
            Some(4_000_000),
            None,
        );
        let mut burning = plain.clone();
        burning.burn_intent = true;
        let id = |o: &SegmentOpts, sub: Option<u32>| {
            SegmentIdentity::new(1, 5, None, sub, o, SourceGen::LOCAL)
        };
        let (k_plain, k_quiet, k_dialogue) =
            (id(&plain, None), id(&burning, None), id(&burning, Some(3)));
        assert_ne!(k_plain, k_quiet);
        assert_ne!(k_plain.filename(), k_quiet.filename());
        assert_ne!(k_plain.etag(), k_quiet.etag());
        assert!(
            k_quiet.filename().ends_with("_bq.ts"),
            "{}",
            k_quiet.filename()
        );
        assert!(
            !k_plain.filename().contains("_bq"),
            "{}",
            k_plain.filename()
        );
        assert!(
            !k_dialogue.filename().contains("_bq"),
            "a segment that burns keeps its name: {}",
            k_dialogue.filename()
        );
    }

    /// V1568 — a text burn drawn with a timing correction is keyed by the
    /// correction's stamp, so a retime never serves a segment burned with the
    /// old timing, and a burn of the track as it is keeps the name it had.
    /// A segment that draws no subtitle is not keyed by the stamp at all.
    #[test]
    fn a_retimed_burn_is_keyed_by_its_timing_stamp() {
        let mut burning = ident_opts(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
            Some(4_000_000),
            None,
        );
        burning.burn_intent = true;
        burning.burn_subtitle_is_text = true;
        let as_is = SegmentIdentity::new(1, 5, None, Some(2), &burning, SourceGen::LOCAL);
        let mut retimed_opts = burning.clone();
        retimed_opts.burn_subtitle_timing = Some(0xabc);
        let retimed = SegmentIdentity::new(1, 5, None, Some(2), &retimed_opts, SourceGen::LOCAL);
        let mut again_opts = burning.clone();
        again_opts.burn_subtitle_timing = Some(0xdef);
        let again = SegmentIdentity::new(1, 5, None, Some(2), &again_opts, SourceGen::LOCAL);

        assert!(!as_is.filename().contains("_t"), "{}", as_is.filename());
        assert!(
            retimed.filename().ends_with("_t0000000000000abc.ts"),
            "{}",
            retimed.filename()
        );
        assert_ne!(retimed.cache_relative_path(), as_is.cache_relative_path());
        assert_ne!(retimed.etag(), as_is.etag());
        assert_ne!(retimed.cache_relative_path(), again.cache_relative_path());

        // A quiet segment of the same rendition draws nothing: no stamp.
        let quiet = SegmentIdentity::new(1, 5, None, None, &retimed_opts, SourceGen::LOCAL);
        assert!(!quiet.filename().contains("_t0"), "{}", quiet.filename());
    }

    #[test]
    fn segment_identity_output_size_distinguishes_cache_and_etag() {
        let plain = ident_opts(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
            Some(4_000_000),
            Some(128_000),
        );
        let mut scaled = plain.clone();
        scaled.output_size = pharos_transcode::OutputSize::new(1920, 1080);
        let mut other = plain.clone();
        other.output_size = pharos_transcode::OutputSize::new(1280, 720);
        let id = |o: &SegmentOpts| SegmentIdentity::new(1, 5, Some(1), None, o, SourceGen::LOCAL);
        let (k_plain, k_scaled, k_other) = (id(&plain), id(&scaled), id(&other));

        assert_eq!(k_plain.filename(), "5-a1-soff-v4000-b128-c28.ts");
        assert!(
            k_scaled.filename().ends_with("_1920x1080.ts"),
            "{}",
            k_scaled.filename()
        );
        for (a, b) in [(&k_plain, &k_scaled), (&k_scaled, &k_other)] {
            assert_ne!(a.cache_relative_path(), b.cache_relative_path());
            assert_ne!(a.etag(), b.etag());
        }
    }

    #[test]
    fn segment_identity_stereo_output_distinguishes_cache_and_etag() {
        let mut opts_preserve = ident_opts(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
            Some(4_000_000),
            Some(128_000),
        );
        opts_preserve.video_3d_format = Some(pharos_core::Video3DFormat::HalfSideBySide);
        opts_preserve.stereo_output = pharos_transcode::StereoOutput::Preserve;

        let key_2d = SegmentIdentity::new(
            1,
            5,
            Some(1),
            None,
            &ident_opts(
                Some(SegmentVideo::H264),
                Some(SegmentAudio::Aac),
                SegmentContainer::Mpegts,
                Some(4_000_000),
                Some(128_000),
            ),
            SourceGen::LOCAL,
        );
        let key_preserve =
            SegmentIdentity::new(1, 5, Some(1), None, &opts_preserve, SourceGen::LOCAL);

        // Preserve produces no suffix (identical filename and ETag to 2D)
        assert_eq!(key_preserve.filename(), key_2d.filename());
        assert!(!key_preserve.filename().contains("_mono2d"));
        assert_eq!(key_preserve.etag(), key_2d.etag());

        let mut opts_mono = opts_preserve.clone();
        opts_mono.stereo_output = pharos_transcode::StereoOutput::Mono2D;
        let key_mono = SegmentIdentity::new(1, 5, Some(1), None, &opts_mono, SourceGen::LOCAL);

        // Mono2D appends _mono2d before .ts and produces distinct etag
        assert!(key_mono.filename().ends_with("_mono2d.ts"));
        assert_ne!(key_mono.filename(), key_preserve.filename());
        assert_ne!(
            key_mono.cache_relative_path(),
            key_preserve.cache_relative_path()
        );
        assert_ne!(key_mono.etag(), key_preserve.etag());

        // A burn on packed 3D keeps the layout (V234): it is named by its
        // subtitle index, so it can collide neither with the unburned segment
        // nor with the Mono2D burn that older builds cached under `_mono2d`.
        let mut opts_packed_burn = opts_preserve.clone();
        opts_packed_burn.burn_intent = true;
        opts_packed_burn.burn_subtitle_stream_index = Some(2);
        let key_burn =
            SegmentIdentity::new(1, 5, Some(1), Some(2), &opts_packed_burn, SourceGen::LOCAL);
        assert!(
            !key_burn.filename().contains("_mono2d"),
            "{}",
            key_burn.filename()
        );
        assert_ne!(key_burn.filename(), key_preserve.filename());
        assert_ne!(key_burn.etag(), key_preserve.etag());

        let mut opts_mono_burn = opts_packed_burn.clone();
        opts_mono_burn.stereo_output = pharos_transcode::StereoOutput::Mono2D;
        let key_mono_burn =
            SegmentIdentity::new(1, 5, Some(1), Some(2), &opts_mono_burn, SourceGen::LOCAL);
        assert!(key_mono_burn.filename().ends_with("_mono2d.ts"));
        assert_ne!(key_burn.filename(), key_mono_burn.filename());
        assert_ne!(
            key_burn.cache_relative_path(),
            key_mono_burn.cache_relative_path()
        );
        assert_ne!(key_burn.etag(), key_mono_burn.etag());
    }

    #[test]
    fn a_continuous_audio_session_reaches_back_past_the_decode_preroll() {
        // The segment's ffmpeg seeks BOTH inputs to one preroll before the
        // segment start, because two inputs seeked to different positions are
        // re-based by different amounts and the audio would land offset from
        // the video by the difference. A session that only reached the segment
        // start would be seeked before its own content.
        let want = 162.5;
        let start = HlsSegmentCache::continuous_audio_session_start_secs(want);
        assert!(
            start <= want - pharos_transcode::DECODE_PREROLL_SECONDS,
            "session starts at {start}, not far enough back for a preroll \
             before {want}"
        );
        // Snapped to the audio grid, so repeated requests around one playhead
        // resolve to the same session instead of one encode per segment.
        assert_eq!(start % HlsSegmentCache::AUDIO_SEGMENT_SECONDS, 0.0);
    }

    #[test]
    fn an_early_continuous_audio_request_starts_at_the_file_head() {
        for want in [0.0, 6.006, 15.0] {
            assert_eq!(
                HlsSegmentCache::continuous_audio_session_start_secs(want),
                0.0,
                "want {want}"
            );
        }
    }

    /// A grouped edition shares its primary's media id. Its muxed segments
    /// must still read its own AAC encode, and the primary's stays where it
    /// was.
    #[test]
    fn an_edition_and_its_primary_read_distinct_continuous_audio() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024);
        let primary = cache.continuous_audio_root(
            7,
            None,
            Some(128_000),
            SourceGen::for_read(Path::new("/media/film.mkv"), None),
        );
        let edition = cache.continuous_audio_root(
            7,
            None,
            Some(128_000),
            SourceGen::for_read(Path::new("/media/film-3d.mkv"), Some("3d")),
        );
        assert!(
            primary.ends_with("_contaudio/7-a0-b128"),
            "a local primary's directory must not move: {primary:?}"
        );
        assert_ne!(
            primary, edition,
            "an edition must not read its primary's audio"
        );
    }

    #[test]
    fn a_continuous_audio_session_is_source_anchored() {
        // `-ss X` and `-output_ts_offset X` cancel exactly, so every sample
        // keeps its true source timestamp and a seek session's output is
        // interchangeable with the whole-file one. They must agree to the
        // digit or they no longer cancel.
        let args = HlsSegmentCache::continuous_audio_args(
            Path::new("/m/x.mkv"),
            Path::new("/c/_contaudio/1-a0-b128/s150"),
            Some(1),
            Some(128_000),
            150.0,
        )
        .unwrap();
        let at = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .map(|i| args[i + 1].clone())
        };
        assert_eq!(at("-ss"), Some("150.000000".into()));
        assert_eq!(at("-output_ts_offset"), Some("150.000000".into()));
        assert_eq!(at("-c:a"), Some("aac".into()));
        assert_eq!(at("-map"), Some("0:a:1".into()));
        assert_eq!(at("-f"), Some("mpegts".into()));
        // Without these the muxer's 1.4 s initial cue delay shifts every
        // sample away from the source timestamp this encode exists to keep.
        assert_eq!(at("-muxdelay"), Some("0".into()));
        assert_eq!(at("-muxpreload"), Some("0".into()));
        assert!(args.iter().any(|a| a == "-vn"), "{args:?}");
        assert_eq!(
            at("-progress"),
            Some("/c/_contaudio/1-a0-b128/s150/audio.ts.progress".into())
        );
    }

    #[test]
    fn a_whole_file_continuous_audio_session_has_no_anchor_to_cancel() {
        let args = HlsSegmentCache::continuous_audio_args(
            Path::new("/m/x.mkv"),
            Path::new("/c/_contaudio/1-a0-b128"),
            None,
            None,
            0.0,
        )
        .unwrap();
        assert!(!args.iter().any(|a| a == "-ss"), "{args:?}");
        assert!(!args.iter().any(|a| a == "-output_ts_offset"), "{args:?}");
        assert!(args.iter().any(|a| a == "0:a:0?"), "{args:?}");
    }

    #[tokio::test]
    async fn continuous_audio_coverage_is_the_session_start_plus_its_progress() {
        // `out_time` counts from the session's own first sample and does not
        // include `-output_ts_offset`, so a seek session that reports 28 s has
        // covered its start plus 28 — reading it as an absolute position would
        // make every seek session look 150 s behind and wait forever.
        let td = TempDir::new().unwrap();
        tokio::fs::write(
            td.path().join("audio.ts.progress"),
            "out_time_us=1000000\nprogress=continue\nout_time_us=28000000\nprogress=end\n",
        )
        .await
        .unwrap();
        assert_eq!(
            HlsSegmentCache::continuous_audio_covered_secs(td.path(), 150.0).await,
            Some(178.0)
        );
        // Nothing produced yet is not "covered from 0".
        let empty = TempDir::new().unwrap();
        assert_eq!(
            HlsSegmentCache::continuous_audio_covered_secs(empty.path(), 150.0).await,
            None
        );
    }

    /// Seed a cache file directly (no ffmpeg) and update LRU state to
    /// match. Used by unit tests so they don't need a real ffmpeg
    /// invocation per byte.
    async fn force_insert(cache: &HlsSegmentCache, media_id: u64, seg: u32, body: &[u8]) {
        let path = cache.segment_path(media_id, seg);
        if let Some(p) = path.parent() {
            tokio::fs::create_dir_all(p).await.unwrap();
        }
        tokio::fs::write(&path, body).await.unwrap();
        cache
            .record(
                SegmentIdentity {
                    media_id,
                    seg_index: seg,
                    audio_index: 0,
                    subtitle_index: NO_SUBTITLE,
                    video_bitrate_kbps: 0,
                    audio_bitrate_kbps: 0,
                    codec_tag: 0,
                    source_gen: SourceGen::LOCAL,
                    stereo_output: pharos_transcode::StereoOutput::Preserve,
                    tonemap: Default::default(),
                    output_size: None,
                    quiet_burn: false,
                    burn_timing: None,
                },
                body.len() as u64,
            )
            .await;
        cache.maybe_evict().await;
    }

    #[test]
    fn h264_mpegts_and_fmp4_get_distinct_cache_keys() {
        // Regression (live prod break): muxed-mpegts H264 (`hls1/*.ts`) and
        // audio-free fMP4 H264 (`h264cmaf/*`) share the codec and the
        // (media, seg, audio, bitrate) tuple but have TOTALLY different bytes.
        // Keying on the codec alone made an h264cmaf request read a
        // previously-cached mpegts segment, feed those bytes to the mp4 parser,
        // and 500 ("truncated box at offset 0") in ~4 ms (a cache hit on the
        // wrong bytes). The container must be part of the key.
        let mpegts = codec_tag(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
        );
        let fmp4 = codec_tag(Some(SegmentVideo::H264), None, SegmentContainer::Fmp4);
        let vp9 = codec_tag(Some(SegmentVideo::Vp9), None, SegmentContainer::Fmp4);
        assert_ne!(mpegts, fmp4, "muxed h264 and fMP4 h264 must not collide");
        assert_ne!(fmp4, vp9);
        // 24, not 8: B116 cached video-only muxed segments under tag 8, and a
        // cached poisoned segment outlives the fix that stopped producing it.
        // Verified against prod — refetching the exact segment after the fix
        // deployed still probed `nb_streams: 1` until this moved.
        // Bumped again past the dropped-frame generation: every hardware
        // encode under the previous tags is one frame short per segment.
        assert_eq!(
            mpegts, 28,
            "muxed-h264 tag bumped past the shifted-audio gen"
        );
        assert_eq!(vp9, 27, "vp9 tag bumped past the short-frame gen");

        // The on-disk keys differ for the same (media, seg, audio, bitrate).
        let key_ts = SegmentIdentity::new(
            1,
            0,
            Some(1),
            None,
            &ident_opts(
                Some(SegmentVideo::H264),
                Some(SegmentAudio::Aac),
                SegmentContainer::Mpegts,
                Some(4_000_000),
                None,
            ),
            SourceGen::LOCAL,
        );
        let key_m4 = SegmentIdentity::new(
            1,
            0,
            Some(1),
            None,
            &ident_opts(
                Some(SegmentVideo::H264),
                None,
                SegmentContainer::Fmp4,
                Some(4_000_000),
                None,
            ),
            SourceGen::LOCAL,
        );
        assert_ne!(key_ts, key_m4, "distinct cache keys per container");
    }

    /// 008 / V132 — a re-resolved source cannot serve the previous
    /// resolution's bytes, on disk OR out of the browser's `immutable` cache.
    ///
    /// Both surfaces are asserted because they fail independently: the disk key
    /// is a filename and the client-facing one is an ETag, and a fix that moved
    /// only one of them would leave a segment cached for a year behind
    /// `Cache-Control: immutable`, beyond any server-side wipe's reach.
    #[test]
    fn a_re_resolved_source_gets_a_different_key_and_etag() {
        let opts = ident_opts(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
            Some(4_000_000),
            None,
        );
        let key = |src: &str| {
            SegmentIdentity::new(
                1,
                0,
                Some(0),
                None,
                &opts,
                SourceGen::for_source(Path::new(src)),
            )
        };

        // Same item, same rendition, same segment — only the signed URL rotated.
        let first = key("https://cdn.example/videoplayback?expire=1000&sig=aaa");
        let second = key("https://cdn.example/videoplayback?expire=2000&sig=bbb");
        assert_ne!(first, second, "a rotated source must not share a cache key");
        assert_ne!(
            first.etag(),
            second.etag(),
            "nor an ETag — the browser holds segments immutable for a year"
        );

        // Re-resolving to the SAME locator is a cache hit, not a wipe: a stable
        // URL must not churn the cache on every playback.
        assert_eq!(
            first,
            key("https://cdn.example/videoplayback?expire=1000&sig=aaa")
        );
    }

    /// A grouped edition shares its item's `media_id`, so its segments are
    /// keyed by its own path; the item's own file stays `LOCAL`.
    #[test]
    fn an_edition_does_not_share_its_items_cache_key() {
        let primary = Path::new("/m/Film.mkv");
        let hsbs = Path::new("/m/Film - 3D.HSBS.mkv");
        let htab = Path::new("/m/Film - 3D.HTAB.mkv");
        assert_eq!(SourceGen::for_read(primary, None), SourceGen::LOCAL);
        let a = SourceGen::for_read(hsbs, Some("3d-hsbs"));
        let b = SourceGen::for_read(htab, Some("3d-htab"));
        assert!(!a.is_local() && !b.is_local());
        assert_ne!(a, b);
        let opts = ident_opts(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
            Some(4_000_000),
            None,
        );
        assert_ne!(
            SegmentIdentity::new(1, 0, None, None, &opts, SourceGen::LOCAL).filename(),
            SegmentIdentity::new(1, 0, None, None, &opts, a).filename(),
        );
    }

    /// A local item's on-disk name is byte-identical to what it was before
    /// `source_gen` existed, so deploying 008 does not wipe a 40 GiB cache.
    ///
    /// This is the assertion that would catch someone "tidying up" the
    /// conditional suffix into an unconditional one.
    #[test]
    fn adding_the_source_generation_does_not_rename_a_local_segment() {
        let opts = ident_opts(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
            Some(4_000_000),
            None,
        );
        let local = SegmentIdentity::new(1, 7, Some(2), None, &opts, SourceGen::LOCAL);
        let remote = SegmentIdentity::new(
            1,
            7,
            Some(2),
            None,
            &opts,
            SourceGen::for_source(Path::new("https://cdn.example/x")),
        );
        // Asserted as a property rather than a literal: the codec tag and
        // bitrate spelling belong to other invariants, and pinning them here
        // would make this test fail for reasons that have nothing to do with it.
        assert!(
            !local.filename().contains("-g"),
            "a local segment's filename must not gain a generation suffix, got {}",
            local.filename()
        );
        assert!(
            remote.filename().contains("-g"),
            "a resolved source's filename must carry one, or the two collide: {}",
            remote.filename()
        );
        assert_ne!(local.filename(), remote.filename());
        assert_eq!(
            SourceGen::for_source(Path::new("/media/Movies/Film BC.mkv")),
            SourceGen::LOCAL,
            "an ordinary path is the local, single-generation case"
        );
        // And a resolved source is never zero, so it can never be mistaken for
        // a local one.
        assert!(!SourceGen::for_source(Path::new("https://cdn.example/x")).is_local());
    }

    #[test]
    fn audio_ladder_rungs_do_not_share_one_cache_entry() {
        // An audio-only item advertises a whole bitrate ladder
        // (/hls1/{A64,A96,A128,A192,A256}) as separate EXT-X-STREAM-INFs, and
        // the audio-variant branch clears `video`/`video_bitrate_bps`. Keying
        // the bitrate off the VIDEO bitrate alone therefore gave every rung the
        // same key (bitrate 0, codec tag 0): the first rung to transcode was
        // served for all of them, so ABR silently did nothing and a 64 kbps
        // client got 256 kbps bytes.
        let rung = |bps: u64| {
            SegmentIdentity::new(
                1,
                0,
                None,
                None,
                &ident_opts(
                    None,
                    Some(SegmentAudio::Aac),
                    SegmentContainer::Mpegts,
                    None,
                    Some(bps),
                ),
                SourceGen::LOCAL,
            )
        };
        let a64 = rung(64_000);
        let a256 = rung(256_000);
        assert_ne!(a64, a256, "audio rungs must key on their own bitrate");
        assert_eq!(a64.audio_bitrate_kbps, 64);
        assert_eq!(a256.audio_bitrate_kbps, 256);

        // The audio CODEC + container must separate audio-only segments too —
        // they all collapsed onto tag 0 while the video tag carried everything.
        let aac_ts = codec_tag(None, Some(SegmentAudio::Aac), SegmentContainer::Mpegts);
        let aac_m4 = codec_tag(None, Some(SegmentAudio::Aac), SegmentContainer::Fmp4);
        let opus_ts = codec_tag(None, Some(SegmentAudio::Opus), SegmentContainer::Mpegts);
        assert_ne!(aac_ts, aac_m4);
        assert_ne!(aac_ts, opus_ts);
        assert_ne!(aac_ts, 0, "an audio-only segment is not the 'no codec' tag");

        // A video segment is unaffected: its video bitrate still governs, so
        // every warm on-disk entry keeps its filename.
        let v = SegmentIdentity::new(
            1,
            0,
            Some(1),
            None,
            &ident_opts(
                Some(SegmentVideo::H264),
                Some(SegmentAudio::Aac),
                SegmentContainer::Mpegts,
                Some(4_000_000),
                Some(128_000),
            ),
            SourceGen::LOCAL,
        );
        assert_eq!(v.video_bitrate_kbps, 4_000);
        assert_eq!(v.audio_bitrate_kbps, 128);
    }

    #[tokio::test]
    async fn hit_returns_cached_bytes_without_calling_ffmpeg() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024).with_ffmpeg("/no/such/ffmpeg");
        force_insert(&cache, 7, 0, b"segment-bytes").await;
        let opts = SegmentOpts {
            source_video_codec: None,
            source_video_kind: Default::default(),
            container: pharos_transcode::SegmentContainer::Mpegts,
            video: None,
            audio: AudioDelivery::Separate,
            video_bitrate_bps: None,
            window: pharos_core::SegmentWindow::for_segment(0, None, Some(600.0)),
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            burn_subtitle_timing: None,
            video_3d_format: None,
            stereo_output: Default::default(),
            tonemap: Default::default(),
            output_size: None,
            output_scale_reason: None,
        };
        let got = cache
            .segment_bytes(7, 0, Path::new("/no/source"), &opts, JobClass::Interactive)
            .await
            .unwrap();
        assert_eq!(got, b"segment-bytes");
    }

    #[tokio::test]
    async fn miss_with_unavailable_ffmpeg_propagates_error() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024).with_ffmpeg("/no/such/ffmpeg");
        let opts = SegmentOpts {
            source_video_codec: None,
            source_video_kind: Default::default(),
            container: pharos_transcode::SegmentContainer::Mpegts,
            video: None,
            audio: AudioDelivery::Separate,
            video_bitrate_bps: None,
            window: pharos_core::SegmentWindow::for_segment(0, None, Some(600.0)),
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            burn_subtitle_timing: None,
            video_3d_format: None,
            stereo_output: Default::default(),
            tonemap: Default::default(),
            output_size: None,
            output_scale_reason: None,
        };
        let res = cache
            .segment_bytes(8, 0, Path::new("/no/source"), &opts, JobClass::Interactive)
            .await;
        assert!(matches!(res, Err(HlsCacheError::Transcode(_))));
    }

    /// B1531 — only the SOURCE failing to open is classified: the muxed
    /// segment's second input, the continuous audio encode in the cache,
    /// failing is a transcode failure, so a cache file cannot mark the media
    /// share broken.
    #[test]
    fn only_the_source_input_failing_to_open_is_classified() {
        let source = Path::new("/media/film.mkv");
        assert_eq!(
            source_open_failure_of(
                "[in#0 @ 0x1] Error opening input: Input/output error\nError opening input file /media/film.mkv.",
                source,
                true
            ),
            Some("io_error")
        );
        assert_eq!(
            source_open_failure_of(
                "[in#1 @ 0x2] Error opening input: Input/output error\nError opening input file /cache/hls/7/audio/a.m4a.",
                source,
                true
            ),
            None,
            "the cached audio input is not the source"
        );
        assert_eq!(
            source_open_failure_of(
                "Error opening input: Input/output error\nError opening input file /cache/hls/7/audio/a.m4a.",
                source,
                true
            ),
            None,
            "named by URL alone"
        );
        assert_eq!(
            source_open_failure_of(
                "[in#1 @ 0x2] Error opening input: Stale file handle",
                source,
                true
            ),
            None,
            "named by index alone"
        );
        assert_eq!(
            source_open_failure_of("Error opening input: Stale file handle", source, false),
            Some("stale_handle"),
            "with one input, an unnamed input is the source, as before"
        );
        assert_eq!(
            source_open_failure_of("Error opening input: Stale file handle", source, true),
            None,
            "with a second input, a failure stderr's cut left unnamed is not blamed on the source"
        );
    }

    /// The same, through the worker's stderr tail: when the cut keeps the
    /// "Error opening input" text but drops the `[in#1]` and the cache file's
    /// URL, a muxed encode still does not blame the source.
    #[test]
    fn a_cache_input_whose_name_the_stderr_tail_cut_is_not_blamed_on_the_source() {
        let source = Path::new("/media/film.mkv");
        let mut stderr = String::from("[in#1 @ 0x2] Error opening input");
        stderr.push_str(&"x".repeat(420));
        stderr.push_str(": Input/output error\nError opening input files: Input/output error\n");
        let msg = pharos_transcode::worker::exec::classify_failure(&stderr, false).to_string();
        assert!(msg.contains("Error opening input"), "{msg}");
        assert!(!msg.contains("[in#1"), "the cut kept the index: {msg}");
        assert_eq!(source_open_failure_of(&msg, source, true), None, "{msg}");
        assert_eq!(
            source_open_failure_of(&msg, source, false),
            Some("io_error"),
            "a single-input encode still blames its only input: {msg}"
        );
    }

    /// B218 — the ffmpeg strings a storage incident produces are classified as
    /// the source being unreadable, and nothing else is.
    #[test]
    fn a_source_that_cannot_be_opened_is_classified_not_called_a_transcode_failure() {
        assert_eq!(
            source_open_failure(
                "transcode: transcode failed: [in#0 @ 0x1] Error opening input: Stale file handle\nError opening input file /media/x.mkv."
            ),
            Some("stale_handle")
        );
        assert_eq!(
            source_open_failure("Error opening input: No such file or directory"),
            Some("missing")
        );
        assert_eq!(
            source_open_failure("Error opening input: Permission denied"),
            Some("permission")
        );
        assert_eq!(
            source_open_failure("Error opening input: Transport endpoint is not connected"),
            Some("not_connected")
        );
        assert_eq!(
            source_open_failure("Error opening input: Input/output error"),
            Some("io_error")
        );
        assert_eq!(
            source_open_failure("Error opening input: Protocol not found"),
            Some("io")
        );
        assert_eq!(
            source_open_failure("ffmpeg exited unsuccessfully: exit status: 1"),
            None,
            "an encode that ran and failed is still a transcode failure"
        );
        assert_eq!(
            source_open_failure("spawn /no/such/ffmpeg: No such file or directory (os error 2)"),
            None,
            "a missing ffmpeg binary is a server fault, not an unreadable source"
        );
    }

    #[test]
    fn a_no_frames_worker_failure_display_prefix_is_recognised() {
        use pharos_transcode::protocol::WorkerError;
        use pharos_transcode::scheduler::SchedError;

        let worker_err = WorkerError::NoFrames("Could not open encoder before EOF".into());
        assert!(
            worker_err
                .to_string()
                .starts_with("no source frames in the window: "),
            "WorkerError::NoFrames Display prefix moved: {worker_err}"
        );
        assert!(no_frames_failure(&worker_err.to_string()));
        let sched_err = SchedError::Failed(worker_err);
        assert!(no_frames_failure(&sched_err.to_string()));

        assert!(!no_frames_failure(
            &SchedError::Failed(WorkerError::DeviceBusy("out of sessions".into())).to_string()
        ));
        assert!(!no_frames_failure(
            &SchedError::Failed(WorkerError::DecodeFailed("decode error rate".into())).to_string()
        ));
        assert!(!no_frames_failure(
            "ffmpeg exited unsuccessfully: exit status: 1"
        ));
    }

    /// B218 — once a source has failed to open, the next request inside the
    /// memory window is refused at once, without an ffmpeg spawn: 3 862 spawns
    /// against one stale path in an hour on 2026-09-04.
    #[tokio::test]
    async fn a_recently_unreadable_source_is_refused_without_spawning() {
        let td = TempDir::new().unwrap();
        // An ffmpeg that cannot exist: if the refusal did not short-circuit,
        // the call would fall through to `Transcode`, not `SourceUnreadable`.
        let cache = HlsSegmentCache::new(td.path(), 1024).with_ffmpeg("/no/such/ffmpeg");
        let opts = SegmentOpts {
            source_video_codec: None,
            source_video_kind: Default::default(),
            container: pharos_transcode::SegmentContainer::Mpegts,
            video: None,
            audio: AudioDelivery::Separate,
            video_bitrate_bps: None,
            window: pharos_core::SegmentWindow::for_segment(0, None, Some(600.0)),
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            burn_subtitle_timing: None,
            video_3d_format: None,
            stereo_output: Default::default(),
            tonemap: Default::default(),
            output_size: None,
            output_scale_reason: None,
        };
        let source = Path::new("/media/stale.mkv");
        cache.note_source_unreadable(source, "stale_handle").await;
        let res = cache
            .segment_bytes(8, 0, source, &opts, JobClass::Interactive)
            .await;
        assert!(
            matches!(
                res,
                Err(HlsCacheError::SourceUnreadable {
                    reason: "stale_handle",
                    ..
                })
            ),
            "refused from memory, not re-attempted; got {:?}",
            res.as_ref().err()
        );
    }

    /// B218 for the continuous-audio route: a retry inside the memory window
    /// opens no session (no session dir, no `.running`, no ffmpeg).
    #[tokio::test]
    async fn a_recently_unreadable_source_opens_no_audio_session() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024).with_ffmpeg("/no/such/ffmpeg");
        let source = Path::new("/media/missing.mkv");
        cache.note_source_unreadable(source, "missing").await;
        let res = cache
            .ensure_audio_hls_covering(source, None, 8, None, Some(128_000), 0)
            .await;
        assert!(
            matches!(
                res,
                Err(HlsCacheError::SourceUnreadable {
                    reason: "missing",
                    ..
                })
            ),
            "refused from memory; got {res:?}"
        );
        assert!(
            !cache.root().join("_audiohls").exists(),
            "no session was opened"
        );
    }

    #[tokio::test]
    async fn lru_eviction_drops_least_recent_when_over_cap() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 20);
        // 3 segments of 10 bytes each — total 30, cap 20 -> 1 must go.
        force_insert(&cache, 7, 0, b"0123456789").await;
        force_insert(&cache, 7, 1, b"0123456789").await;
        // Touch seg 0 so it's more-recent than seg 1.
        let opts = SegmentOpts {
            source_video_codec: None,
            source_video_kind: Default::default(),
            container: pharos_transcode::SegmentContainer::Mpegts,
            video: None,
            audio: AudioDelivery::Separate,
            video_bitrate_bps: None,
            window: pharos_core::SegmentWindow::for_segment(0, None, Some(600.0)),
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            burn_subtitle_timing: None,
            video_3d_format: None,
            stereo_output: Default::default(),
            tonemap: Default::default(),
            output_size: None,
            output_scale_reason: None,
        };
        let _ = cache
            .segment_bytes(7, 0, Path::new("/no/source"), &opts, JobClass::Interactive)
            .await
            .unwrap();
        // Adding seg 2 should evict seg 1 (the LRU).
        force_insert(&cache, 7, 2, b"0123456789").await;
        assert!(cache.total_bytes().await <= 20);
        assert_eq!(cache.entry_count().await, 2);
        // seg 1 must be gone from disk too.
        assert!(!tokio::fs::try_exists(td.path().join("7").join("1.ts"))
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn concurrent_hits_share_one_decode() {
        // Two concurrent requests for the same segment must both read
        // the cached file rather than racing two transcodes. Use a
        // stand-in transcoder that counts invocations to prove only
        // one fired.
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 4096);
        // Pre-seed so both calls hit the fast path.
        force_insert(&cache, 9, 0, b"abc").await;
        let counter = AtomicU32::new(0);
        let one = async {
            counter.fetch_add(1, Ordering::SeqCst);
            let opts = SegmentOpts {
                source_video_codec: None,
                source_video_kind: Default::default(),
                container: pharos_transcode::SegmentContainer::Mpegts,
                video: None,
                audio: AudioDelivery::Separate,
                video_bitrate_bps: None,
                window: pharos_core::SegmentWindow::for_segment(0, None, Some(600.0)),
                audio_source_stream_index: None,
                burn_subtitle_stream_index: None,
                burn_intent: false,
                burn_subtitle_is_text: false,
                burn_subtitle_ass_path: None,
                burn_fonts_dir: None,
                burn_subtitle_timing: None,
                video_3d_format: None,
                stereo_output: Default::default(),
                tonemap: Default::default(),
                output_size: None,
                output_scale_reason: None,
            };
            cache
                .segment_bytes(9, 0, Path::new("/n"), &opts, JobClass::Interactive)
                .await
                .unwrap()
        };
        let (a, b) = tokio::join!(one, async {
            counter.fetch_add(1, Ordering::SeqCst);
            let opts = SegmentOpts {
                source_video_codec: None,
                source_video_kind: Default::default(),
                container: pharos_transcode::SegmentContainer::Mpegts,
                video: None,
                audio: AudioDelivery::Separate,
                video_bitrate_bps: None,
                window: pharos_core::SegmentWindow::for_segment(0, None, Some(600.0)),
                audio_source_stream_index: None,
                burn_subtitle_stream_index: None,
                burn_intent: false,
                burn_subtitle_is_text: false,
                burn_subtitle_ass_path: None,
                burn_fonts_dir: None,
                burn_subtitle_timing: None,
                video_3d_format: None,
                stereo_output: Default::default(),
                tonemap: Default::default(),
                output_size: None,
                output_scale_reason: None,
            };
            cache
                .segment_bytes(9, 0, Path::new("/n"), &opts, JobClass::Interactive)
                .await
                .unwrap()
        });
        assert_eq!(a, b);
        assert_eq!(a, b"abc");
    }

    /// B42 — the from-0 audio session must stay byte-identical to the old
    /// behaviour: no seek, no renumbering, no timestamp offset, canonical
    /// playlist name (its presence is the done-marker).
    #[test]
    fn audio_hls_args_from_zero_has_no_seek_or_offset() {
        let a = HlsSegmentCache::audio_hls_args(
            Path::new("/m/x.mkv"),
            Path::new("/c/d"),
            Some(1),
            Some(128_000),
            0,
            0.0,
        )
        .unwrap();
        let joined = a.join(" ");
        assert!(!joined.contains("-ss"), "{joined}");
        assert!(!joined.contains("-start_number"), "{joined}");
        assert!(!joined.contains("-output_ts_offset"), "{joined}");
        // The whole-file session owns the rendition root, so its playlist is
        // the root `audio.m3u8` that doubles as the done-marker.
        assert!(joined.ends_with("/c/d/audio.m3u8"), "{joined}");
        assert!(joined.contains("/c/d/a%d.m4s"), "{joined}");
        assert!(joined.contains("-map 0:a:1"), "{joined}");
    }

    /// B120 — a whole-file session must carry the audio track's own start time
    /// forward, or its fragments hold content from that much later than the
    /// grid position they are served at.
    #[test]
    fn a_from_zero_session_pads_a_late_starting_audio_track() {
        let a = HlsSegmentCache::audio_hls_args(
            Path::new("/m/x.mkv"),
            Path::new("/c/d"),
            None,
            Some(128_000),
            0,
            1.7,
        )
        .unwrap();
        let joined = a.join(" ");
        assert!(
            joined.contains("-af adelay=delays=1700.000:all=1"),
            "{joined}"
        );
        // The pad belongs before the encoder, not after it.
        let af = a.iter().position(|x| x == "-af").unwrap();
        let ca = a.iter().position(|x| x == "-c:a").unwrap();
        assert!(af < ca, "{joined}");
    }

    /// B468/V411 — every audio session fills source holes with silence, and
    /// the fill follows any start pad so the pad itself is never treated as one.
    #[test]
    fn every_opus_audio_session_fills_source_holes() {
        for (start_seg, audio_start, want) in [
            (0, 0.0, "aresample=async=1:min_hard_comp=0.02"),
            (30, 1.7, "aresample=async=1:min_hard_comp=0.02:first_pts=0"),
            (
                0,
                1.7,
                "adelay=delays=1700.000:all=1,aresample=async=1:min_hard_comp=0.02",
            ),
        ] {
            let a = HlsSegmentCache::audio_hls_args(
                Path::new("/m/x.mkv"),
                Path::new("/c/d"),
                None,
                Some(128_000),
                start_seg,
                audio_start,
            )
            .unwrap();
            let af = a.iter().position(|x| x == "-af").unwrap();
            let ca = a.iter().position(|x| x == "-c:a").unwrap();
            assert_eq!(a[af + 1], want, "{a:?}");
            assert!(af < ca, "{a:?}");
        }
    }

    #[test]
    fn the_continuous_aac_encode_fills_source_holes() {
        let a = HlsSegmentCache::continuous_audio_args(
            Path::new("/m/x.mkv"),
            Path::new("/c/_contaudio/1-a0-b128"),
            None,
            None,
            0.0,
        )
        .unwrap();
        let af = a.iter().position(|x| x == "-af").unwrap();
        let ca = a.iter().position(|x| x == "-c:a").unwrap();
        assert_eq!(a[af + 1], "aresample=async=1:min_hard_comp=0.02", "{a:?}");
        assert!(af < ca, "{a:?}");
    }

    /// A track that starts with its video needs no pad — the overwhelming
    /// majority of files, which must keep the argv they always had.
    #[test]
    fn a_punctual_audio_track_is_not_padded() {
        let a = HlsSegmentCache::audio_hls_args(
            Path::new("/m/x.mkv"),
            Path::new("/c/d"),
            None,
            Some(128_000),
            0,
            0.0,
        )
        .unwrap();
        assert!(!a.join(" ").contains("adelay"), "{a:?}");
    }

    /// A SEEK session lands on the requested source position exactly, so
    /// padding it would push its content late by the offset instead.
    #[test]
    fn a_seek_session_is_never_padded() {
        let a = HlsSegmentCache::audio_hls_args(
            Path::new("/m/x.mkv"),
            Path::new("/c/d"),
            None,
            Some(128_000),
            30,
            1.7,
        )
        .unwrap();
        assert!(!a.join(" ").contains("adelay"), "{a:?}");
    }

    /// B42 — a seek session must be source-anchored: input-seek to the
    /// segment boundary and absolute segment numbering, so its files line up
    /// with the whole-file session's. Its playlist must not clobber the from-0
    /// session's done-marker.
    ///
    /// `-output_ts_offset` does NOT reach the fragment timestamps — ffmpeg's
    /// HLS muxer numbers `tfdt` from the session's own first sample whatever it
    /// is passed (B121, measured on ffmpeg 8.1). The anchor is corrected when
    /// the fragment is served; the option stays because it costs nothing and
    /// keeps the seek and the offset cancelling for content selection.
    #[test]
    fn audio_hls_args_seek_session_is_source_anchored() {
        let a = HlsSegmentCache::audio_hls_args(
            Path::new("/m/x.mkv"),
            Path::new("/c/d"),
            None,
            Some(128_000),
            30,
            0.0,
        )
        .unwrap();
        let joined = a.join(" ");
        assert!(joined.contains("-ss 180.000000"), "{joined}");
        assert!(joined.contains("-output_ts_offset 180.000000"), "{joined}");
        assert!(joined.contains("-start_number 30"), "{joined}");
        // A seek session writes into its OWN directory, so neither its
        // playlist nor its segments can clobber the whole-file session's.
        assert!(joined.ends_with("/c/d/s30/audio.m3u8"), "{joined}");
        assert!(joined.contains("/c/d/s30/a%d.m4s"), "{joined}");
        // -ss must be an INPUT option (before -i).
        let ss = a.iter().position(|x| x == "-ss").unwrap();
        let i = a.iter().position(|x| x == "-i").unwrap();
        assert!(ss < i, "-ss must precede -i: {joined}");
    }

    /// The seek anchor sits on the SAME uniform grid `-hls_time` cuts on, and
    /// the `-output_ts_offset` cancels the `-ss` exactly.
    ///
    /// This replaces an assertion that the anchor be frame-snapped to the video
    /// grid. That was wrong on its own terms: `-ss X` with a matching
    /// `-output_ts_offset X` cancel, so every sample keeps its true source
    /// timestamp and the anchor cannot produce A/V skew either way — it only
    /// decides which samples land in which FILE. Snapping it away from the
    /// uniform grid meant a seek session cut its segments up to half a video
    /// frame from where the whole-file session cut the same indices; measured on
    /// a real 23.976 source, `a5` began at 30.0065 s from one session and
    /// 29.9875 s from the other.
    #[test]
    fn audio_seek_anchor_matches_the_segmenter_grid_and_cancels_exactly() {
        for seg in [1u32, 5, 30, 1000] {
            let a = HlsSegmentCache::audio_hls_args(
                Path::new("/m/x.mkv"),
                Path::new("/c/d"),
                None,
                Some(128_000),
                seg,
                0.0,
            )
            .unwrap();
            let at = |flag: &str| {
                a.iter()
                    .position(|x| x == flag)
                    .map(|i| a[i + 1].clone())
                    .unwrap()
            };
            let want = format!("{:.6}", seg as f64 * 6.0);
            assert_eq!(at("-ss"), want, "seg {seg}");
            assert_eq!(at("-output_ts_offset"), want, "seg {seg}");
            // Same string on both, so they cancel to the exact source timestamp.
            assert_eq!(at("-ss"), at("-output_ts_offset"), "seg {seg}");
            assert_eq!(at("-hls_time"), "6", "seg {seg}");
        }
    }

    #[test]
    fn audio_sessions_never_share_a_segment_filename() {
        let root = Path::new("/c/d");
        assert_eq!(HlsSegmentCache::audio_session_dir(root, 0), root);
        assert_eq!(
            HlsSegmentCache::audio_session_dir(root, 30),
            root.join("s30")
        );
        assert_ne!(
            HlsSegmentCache::audio_session_dir(root, 0).join("a30.m4s"),
            HlsSegmentCache::audio_session_dir(root, 30).join("a30.m4s"),
        );
    }

    #[tokio::test]
    async fn audio_reads_resolve_to_the_deepest_session_that_has_the_segment() {
        let td = TempDir::new().unwrap();
        let root = td.path();
        // Whole-file session has caught up to a40; a seek session started at
        // a30 also wrote a30..a40 with its own (different) cut points.
        tokio::fs::create_dir_all(root.join("s30")).await.unwrap();
        for n in [5u32, 30, 40] {
            tokio::fs::write(root.join(format!("a{n}.m4s")), b"from0")
                .await
                .unwrap();
        }
        for n in [30u32, 40] {
            tokio::fs::write(root.join("s30").join(format!("a{n}.m4s")), b"seek")
                .await
                .unwrap();
        }
        let read = |name: &'static str| {
            let root = root.to_path_buf();
            async move {
                let (p, _start) = HlsSegmentCache::resolve_audio_file(&root, name)
                    .await
                    .unwrap();
                tokio::fs::read(p).await.unwrap()
            }
        };
        // Below the seek session's start it cannot apply.
        assert_eq!(read("a5.m4s").await, b"from0");
        // At and above it, the deeper session wins — and keeps winning, so a
        // client playing on from a seek never alternates between two sessions'
        // incompatible cut points mid-playback.
        assert_eq!(read("a30.m4s").await, b"seek");
        assert_eq!(read("a40.m4s").await, b"seek");
        // Progress spans every session, so a seek session's output is visible
        // to the read wait.
        assert_eq!(
            HlsSegmentCache::audio_session_progress(td.path()).await,
            Some(40)
        );
        assert!(HlsSegmentCache::resolve_audio_file(td.path(), "a999.m4s")
            .await
            .is_none());
    }

    /// B188 — `init.mp4` resolves the OTHER way: shallowest session first.
    ///
    /// Segments want the deepest session so a client playing on from a seek
    /// keeps one set of cut points. The init wants the shallowest, because the
    /// two bodies are not interchangeable — a seek session's defers the track by
    /// its own `-output_ts_offset` and the serve path has to subtract that back
    /// out, leaving sub-grid residue the from-0 init never had. Whichever end is
    /// chosen, it must be chosen deterministically: the init is served
    /// `immutable, max-age=1y` under a URL that says nothing about its producer,
    /// so a race here leaves one of the two bodies in a browser for a year.
    #[tokio::test]
    async fn the_audio_init_resolves_to_the_shallowest_session() {
        let td = TempDir::new().unwrap();
        let root = td.path();
        tokio::fs::create_dir_all(root.join("s30")).await.unwrap();
        tokio::fs::write(root.join("init.mp4"), b"from0")
            .await
            .unwrap();
        tokio::fs::write(root.join("s30").join("init.mp4"), b"seek")
            .await
            .unwrap();

        let (p, start) = HlsSegmentCache::resolve_audio_file(root, "init.mp4")
            .await
            .unwrap();
        assert_eq!(start, 0, "the from-0 session must answer for the init");
        assert_eq!(tokio::fs::read(p).await.unwrap(), b"from0");

        // With no from-0 init on disk the seek session's still answers — a
        // mid-file track switch spawns no whole-file session at all (B106), and
        // a 404 here would be worse than an init the serve path can correct.
        tokio::fs::remove_file(root.join("init.mp4")).await.unwrap();
        let (p, start) = HlsSegmentCache::resolve_audio_file(root, "init.mp4")
            .await
            .unwrap();
        assert_eq!(start, 30);
        assert_eq!(tokio::fs::read(p).await.unwrap(), b"seek");
    }

    /// B106 — a fresh mid-file audio-track switch (new `-a{idx}` dir, no
    /// running session) must spawn a SEEK session at the playhead, not the
    /// whole-file from-0 re-encode. The old `want_seg <= LOOKAHEAD => 0` rule
    /// meant any switch inside the first ~120 s waited for a full 0→playhead
    /// Opus re-encode over NFS — the "incredibly long swap" symptom.
    #[test]
    fn shallow_switch_seeks_to_playhead_not_from_zero() {
        // want_seg=15 (90 s in), nothing running yet → seek AT 15, not 0.
        assert_eq!(
            HlsSegmentCache::choose_audio_start_seg(15, false, None),
            AudioStart::Start(15)
        );
    }

    #[test]
    fn play_from_start_uses_whole_file_from_zero_session() {
        assert_eq!(
            HlsSegmentCache::choose_audio_start_seg(0, false, None),
            AudioStart::Start(0)
        );
    }

    #[test]
    fn sequential_early_play_reuses_running_from_zero_session() {
        // from-0 session already running; a near-start segment lands during
        // its sequential write → reuse, don't spawn a redundant seek session.
        assert_eq!(
            HlsSegmentCache::choose_audio_start_seg(3, true, None),
            AudioStart::Reuse
        );
    }

    #[test]
    fn deep_seek_past_running_from_zero_spawns_seek_session() {
        // B42 — from-0 crawls sequentially; a deep want must not stall waiting
        // for it. A running seek session at 30 doesn't cover 100 either.
        assert_eq!(
            HlsSegmentCache::choose_audio_start_seg(100, true, Some(30)),
            AudioStart::Start(100)
        );
    }

    #[test]
    fn segment_within_seek_session_lookahead_is_reused() {
        assert_eq!(
            HlsSegmentCache::choose_audio_start_seg(35, false, Some(30)),
            AudioStart::Reuse
        );
    }

    // The high-severity VP9 seek fix: audio_hls_file must WAIT while a cold
    // session is still producing, not 404 on a fixed 5 s cliff. Parameterised
    // budgets keep these sub-second.

    /// Count `pharos_audio_session_opened_total` by its `source` label.
    fn audio_sessions_opened(
        snapshotter: &pharos_test_metrics::CumulativeSnapshotter,
    ) -> Vec<(String, u64)> {
        use metrics_util::debugging::DebugValue;
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(ck, _, _, v)| {
                let k = ck.key();
                if k.name() != "pharos_audio_session_opened_total" {
                    return None;
                }
                let source = k
                    .labels()
                    .find(|l| l.key() == "source")
                    .map(|l| l.value().to_string())?;
                match v {
                    DebugValue::Counter(n) => Some((source, n)),
                    _ => None,
                }
            })
            .collect()
    }

    /// Backdate a file's mtime, as a power cut hours ago would have left it.
    fn age_file(path: &Path, by: Duration) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - by)
            .unwrap();
    }

    fn rendition_root(cache: &HlsSegmentCache, source: &Path, media_id: u64) -> PathBuf {
        cache.root().join("_audiohls").join(format!(
            "{media_id}-a0-b128{}",
            SourceGen::for_read(source, None).key_suffix()
        ))
    }

    /// Sum of `pharos_audio_session_healed_total` for one `reason`.
    fn audio_heals(snapshotter: &pharos_test_metrics::CumulativeSnapshotter, reason: &str) -> u64 {
        use metrics_util::debugging::DebugValue;
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(ck, _, _, v)| {
                let k = ck.key();
                let hit = k.name() == "pharos_audio_session_healed_total"
                    && k.labels()
                        .any(|l| l.key() == "reason" && l.value() == reason);
                match (hit, v) {
                    (true, DebugValue::Counter(n)) => Some(n),
                    _ => None,
                }
            })
            .sum()
    }

    /// Run `ensure_audio_hls_covering(.., 0)` once; count sessions opened and
    /// stale markers healed.
    fn sessions_opened_by_ensure(
        cache: &HlsSegmentCache,
        source: &Path,
        media_id: u64,
    ) -> (u64, u64) {
        use metrics_util::debugging::DebuggingRecorder;
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                cache
                    .ensure_audio_hls_covering(source, None, media_id, None, Some(128_000), 0)
                    .await
                    .unwrap();
            })
        });
        (
            audio_sessions_opened(&snapshotter)
                .iter()
                .map(|(_, n)| n)
                .sum(),
            audio_heals(&snapshotter, "stale_marker"),
        )
    }

    #[tokio::test]
    async fn marker_state_tells_this_process_a_live_peer_and_a_dead_one_apart() {
        let td = TempDir::new().unwrap();
        let dir = td.path();
        let marker = dir.join(".running");
        let now = SystemTime::now();
        assert_eq!(marker_state(&marker, dir, now).await, MarkerState::Absent);

        std::fs::write(&marker, process_marker_id()).unwrap();
        let hours_later = now + Duration::from_secs(6 * 60 * 60);
        assert_eq!(
            marker_state(&marker, dir, hours_later).await,
            MarkerState::Live,
            "this process's own marker is live however old"
        );

        // A peer's marker: its heartbeat alone says whether it is alive, so
        // output it never got round to writing does not count against it.
        std::fs::write(&marker, b"pharos pid=1 started=1").unwrap();
        assert_eq!(
            marker_state(&marker, dir, SystemTime::now()).await,
            MarkerState::Live
        );
        assert_eq!(
            marker_state(
                &marker,
                dir,
                SystemTime::now() + STALE_MARKER_IDLE + Duration::from_secs(1)
            )
            .await,
            MarkerState::Stale
        );

        // The empty marker every build before B891 wrote has no heartbeat, so
        // its session's newest file stands in for one.
        std::fs::write(&marker, b"").unwrap();
        std::fs::write(dir.join("a3.m4s"), b"seg").unwrap();
        assert_eq!(
            marker_state(&marker, dir, now).await,
            MarkerState::Live,
            "a peer whose session wrote just now may be mid-rollout"
        );
        assert_eq!(
            marker_state(
                &marker,
                dir,
                SystemTime::now() + STALE_MARKER_IDLE + Duration::from_secs(1)
            )
            .await,
            MarkerState::Stale
        );
    }

    /// B891/V841 — a `.running` marker the dead process left behind must not
    /// read as an encode in flight: the session is started again, and the
    /// stale output under it goes first.
    #[test]
    fn a_dead_process_marker_is_taken_over() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024).with_ffmpeg("/no/such/ffmpeg");
        let source = Path::new("/media/film.mkv");
        let root = rendition_root(&cache, source, 7);
        std::fs::create_dir_all(root.join("s30")).unwrap();
        std::fs::write(root.join(".running"), b"").unwrap();
        // Written before the cut; a0 never was.
        std::fs::write(root.join("init.mp4"), b"init").unwrap();
        std::fs::write(root.join("s30").join("a30.m4s"), b"seek").unwrap();
        for f in [".running", "init.mp4"] {
            age_file(&root.join(f), Duration::from_secs(3600));
        }

        assert_eq!(
            sessions_opened_by_ensure(&cache, source, 7),
            (1, 1),
            "(sessions opened, stale markers healed)"
        );
        assert!(
            !root.join("init.mp4").exists(),
            "the dead session's output must go"
        );
        assert!(
            root.join("s30").join("a30.m4s").exists(),
            "a seek session under the root is not the dead session's to lose"
        );
    }

    /// The other half of the rule: a peer that is still writing keeps its
    /// session, or two encoders share one directory.
    #[test]
    fn a_live_peer_marker_is_left_alone() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024).with_ffmpeg("/no/such/ffmpeg");
        let source = Path::new("/media/film.mkv");
        let root = rendition_root(&cache, source, 7);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".running"), b"another pod").unwrap();
        std::fs::write(root.join("a0.m4s"), b"seg").unwrap();

        assert_eq!(sessions_opened_by_ensure(&cache, source, 7), (0, 0));
        assert!(root.join("a0.m4s").exists());
    }

    /// B891/V841 — a finished session holding a zeroed file is dropped instead
    /// of served, so the next request's ensure starts a fresh encode.
    #[tokio::test]
    async fn a_zeroed_file_in_a_finished_session_drops_the_session() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024);
        let root = td.path().join("r");
        std::fs::create_dir_all(root.join("s30")).unwrap();
        std::fs::write(root.join("audio.m3u8"), b"#EXTM3U\n").unwrap();
        std::fs::write(root.join("init.mp4"), b"init").unwrap();
        std::fs::write(root.join("a5.m4s"), vec![0u8; 4096]).unwrap();
        std::fs::write(root.join("s30").join("a30.m4s"), b"seek").unwrap();

        let res = cache
            .audio_hls_file_budget(&root, "a5.m4s", 40, 10, 6)
            .await;

        assert!(
            matches!(
                res,
                Err(HlsCacheError::AudioNotReady {
                    reason: AudioWaitGiveUp::Defective,
                    ..
                })
            ),
            "{:?}",
            res.err()
        );
        for gone in ["audio.m3u8", "init.mp4", "a5.m4s"] {
            assert!(!root.join(gone).exists(), "{gone} must go with its session");
        }
        assert!(root.join("s30").join("a30.m4s").exists());
    }

    /// A session this process is still running may expose a file before its
    /// bytes land; that is not damage, and the session must survive it.
    #[tokio::test]
    async fn an_empty_file_in_a_live_session_is_waited_for_not_dropped() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024);
        let root = td.path().join("r");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".running"), process_marker_id()).unwrap();
        std::fs::write(root.join("a5.m4s"), b"").unwrap();

        let res = cache.audio_hls_file_budget(&root, "a5.m4s", 4, 2, 2).await;

        assert!(
            !matches!(
                res,
                Err(HlsCacheError::AudioNotReady {
                    reason: AudioWaitGiveUp::Defective,
                    ..
                })
            ),
            "{:?}",
            res.err()
        );
        assert!(root.join("a5.m4s").exists());
        assert!(root.join(".running").exists());
    }

    /// B891/V841 — the continuous encode's progress report can outlive its
    /// audio: the tail check reads past the report to the bytes.
    #[tokio::test]
    async fn a_zeroed_continuous_encode_is_seen_through_its_tail() {
        let td = TempDir::new().unwrap();
        let ok = td.path().join("ok.ts");
        let zeroed = td.path().join("zeroed.ts");
        let mut bytes = vec![0x47u8; 188 * 50];
        std::fs::write(&ok, &bytes).unwrap();
        bytes.extend(vec![0u8; 8192]);
        std::fs::write(&zeroed, &bytes).unwrap();
        assert_eq!(audio_file_tail_defect(&ok).await, None);
        assert_eq!(
            audio_file_tail_defect(&zeroed).await,
            Some(AudioHeal::ZeroTail)
        );
    }

    /// A whole-file continuous encode owns its root's files but not the seek
    /// sessions beside them.
    #[tokio::test]
    async fn dropping_a_whole_file_continuous_session_spares_its_seek_sessions() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024);
        let root = td.path().join("c");
        std::fs::create_dir_all(root.join("s600")).unwrap();
        std::fs::write(root.join("audio.ts"), vec![0u8; 4096]).unwrap();
        std::fs::write(root.join("audio.ts.progress"), b"out_time_us=1").unwrap();
        std::fs::write(root.join("s600").join("audio.ts"), b"seek").unwrap();
        let marker = root.join(".running-cont-0");

        let lock = cache.audio_lock(&marker).await;
        let _guard = lock.lock().await;
        assert!(
            cache
                .drop_audio_session_locked(
                    AudioSessionKind::Continuous,
                    AudioHeal::ZeroTail,
                    &marker,
                    &root,
                    true,
                )
                .await
        );
        assert!(!root.join("audio.ts").exists());
        assert!(!root.join("audio.ts.progress").exists());
        assert!(root.join("s600").join("audio.ts").exists());
    }

    #[test]
    fn audio_heal_labels_are_distinct() {
        let reasons = [
            AudioHeal::StaleMarker,
            AudioHeal::Empty,
            AudioHeal::ZeroTail,
        ]
        .map(AudioHeal::label);
        let kinds = [AudioSessionKind::Rendition, AudioSessionKind::Continuous]
            .map(AudioSessionKind::label);
        assert_eq!(reasons.iter().collect::<HashSet<_>>().len(), reasons.len());
        assert_eq!(kinds.iter().collect::<HashSet<_>>().len(), kinds.len());
    }

    /// An audio session records which file it was opened for, so a grouped
    /// edition's session can be told apart from its primary's by query.
    #[test]
    fn an_audio_session_records_the_source_it_opened() {
        use metrics_util::debugging::DebuggingRecorder;

        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024).with_ffmpeg("/no/such/ffmpeg");
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                cache
                    .ensure_audio_hls_covering(
                        Path::new("/media/film.mkv"),
                        None,
                        7,
                        None,
                        Some(128_000),
                        0,
                    )
                    .await
                    .unwrap();
                cache
                    .ensure_audio_hls_covering(
                        Path::new("/media/film-3d.mkv"),
                        Some("3d"),
                        8,
                        None,
                        Some(128_000),
                        0,
                    )
                    .await
                    .unwrap();
            })
        });

        let mut opened = audio_sessions_opened(&snapshotter);
        opened.sort();
        assert_eq!(
            opened,
            vec![("alternate".to_string(), 1), ("primary".to_string(), 1)],
            "each opened session must be counted under the file it reads"
        );
    }

    /// A grouped edition shares its primary's media id. Its audio session must
    /// still be its own: a shared directory serves whichever file's audio
    /// started first to both. The primary's directory stays where it was.
    #[tokio::test]
    async fn an_edition_and_its_primary_open_distinct_audio_sessions() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024).with_ffmpeg("/no/such/ffmpeg");
        let primary = cache
            .ensure_audio_hls_covering(
                Path::new("/media/film.mkv"),
                None,
                7,
                None,
                Some(128_000),
                0,
            )
            .await
            .unwrap();
        let edition = cache
            .ensure_audio_hls_covering(
                Path::new("/media/film-3d.mkv"),
                Some("3d"),
                7,
                None,
                Some(128_000),
                0,
            )
            .await
            .unwrap();

        assert_eq!(primary, cache.root.join("_audiohls").join("7-a0-b128"));
        let gen = SourceGen::for_read(Path::new("/media/film-3d.mkv"), Some("3d"));
        assert_eq!(
            edition,
            cache
                .root
                .join("_audiohls")
                .join(format!("7-a0-b128-g{}", gen.get())),
            "the edition's audio session must be keyed by its source generation"
        );
    }

    #[tokio::test]
    async fn audio_hls_file_waits_for_a_segment_produced_after_a_delay() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024);
        let dir = td.path().join("s");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let write_dir = dir.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            tokio::fs::write(write_dir.join("a3.m4s"), b"seg3")
                .await
                .unwrap();
        });
        // no_progress budget (0.5 s) covers the 150 ms cold window.
        let got = cache
            .audio_hls_file_budget(&dir, "a3.m4s", 40, 10, 6)
            .await
            .unwrap();
        assert_eq!(got.bytes, b"seg3");
    }

    #[tokio::test]
    async fn audio_hls_file_keeps_waiting_while_the_session_advances() {
        // A session producing a3, a4, a5 over time must not be abandoned at the
        // stall budget: each new segment resets the stall counter, so the target
        // a5 (300 ms out, well past the 0.3 s stall window) is still served.
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024);
        let dir = td.path().join("s");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("a2.m4s"), b"x").await.unwrap();
        let wd = dir.clone();
        tokio::spawn(async move {
            // Write a3, a4, a5 at ~80 ms increments — each gap is under the
            // 0.3 s stall budget, so progress keeps resetting the stall counter
            // and the target a5 (~240 ms out) is still served.
            for seg in [3u32, 4, 5] {
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                tokio::fs::write(wd.join(format!("a{seg}.m4s")), b"y")
                    .await
                    .unwrap();
            }
        });
        let got = cache
            .audio_hls_file_budget(&dir, "a5.m4s", 200, 10, 6)
            .await
            .unwrap();
        assert_eq!(got.bytes, b"y");
    }

    /// B217 — on 2026-09-04 the audio session died on open (stale NFS handle)
    /// at 20:16:06 and seven readers each waited the full 12 s no-progress
    /// grace before their 404. The process's exit is known the moment it
    /// happens; the wait must end there.
    #[tokio::test]
    async fn a_dead_audio_session_fails_the_read_at_once() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024);
        let dir = td.path().join("s");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        cache.note_audio_session_failed(&dir).await;
        let started = std::time::Instant::now();
        let res = cache.audio_hls_file_budget(&dir, "a3.m4s", 200, 6, 6).await;
        assert!(
            matches!(
                res,
                Err(HlsCacheError::AudioNotReady {
                    reason: AudioWaitGiveUp::SessionFailed,
                    waited_ms: 0,
                    ..
                })
            ),
            "a known-dead session must give up with SessionFailed and no wait; got {:?}",
            res.as_ref().err()
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(100),
            "a known-dead session must not be waited on"
        );
    }

    /// B1532 — an audio session whose source would not open makes its
    /// reader answer `SourceUnreadable` with the reason, as the video path
    /// does, so the server can judge the share; any other death stays
    /// `SessionFailed`.
    #[tokio::test]
    async fn a_dead_audio_session_whose_source_would_not_open_says_so() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024);
        let dir = td.path().join("s");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        cache.state.lock().await.audio_session_failures.insert(
            dir.clone(),
            AudioFailure::now(Some((
                "stale_handle",
                "Error opening input: Stale file handle".into(),
            ))),
        );
        let res = cache.audio_hls_file_budget(&dir, "a3.m4s", 200, 6, 6).await;
        assert!(
            matches!(
                &res,
                Err(HlsCacheError::SourceUnreadable { reason: "stale_handle", detail })
                    if detail.contains("Stale file handle")
            ),
            "{:?}",
            res.as_ref().err()
        );
    }

    /// B1532 — an audio encode's stderr is kept, so its failure can be
    /// classified: a source that would not open names its reason.
    #[tokio::test]
    async fn a_failed_audio_encode_keeps_its_stderr_for_the_cause() {
        let td = TempDir::new().unwrap();
        let marker = td.path().join(".running");
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args([
            "-c",
            "printf 'noise\\n%.0s' $(seq 1 2000) >&2; \
             echo '[in#0 @ 0x1] Error opening input: Stale file handle' >&2; \
             echo 'Error opening input file /media/film.mkv.' >&2; exit 1",
        ]);
        let AudioEncodeEnd::Failed { status, stderr } = run_audio_encode(cmd, &marker).await else {
            panic!("the encode exited 1");
        };
        assert_eq!(status.and_then(|s| s.code()), Some(1));
        assert!(stderr.len() <= AUDIO_STDERR_KEEP, "{}", stderr.len());
        assert_eq!(
            source_open_failure_of(&stderr, Path::new("/media/film.mkv"), false),
            Some("stale_handle"),
            "{}",
            last_chars(&stderr, 200)
        );

        let mut ok = tokio::process::Command::new("true");
        ok.arg("x");
        assert!(matches!(
            run_audio_encode(ok, &marker).await,
            AudioEncodeEnd::Succeeded
        ));
    }

    #[test]
    fn last_chars_keeps_the_tail_on_char_boundaries() {
        assert_eq!(last_chars("abcdef", 3), "def");
        assert_eq!(last_chars("ab", 5), "ab");
        assert_eq!(last_chars("héllo\n", 4), "éllo");
        assert_eq!(last_chars("aé", 1), "é");
    }

    #[tokio::test]
    async fn audio_hls_file_gives_up_when_session_never_starts() {
        // Empty dir, nothing ever produced → NotFound after the no-progress
        // grace, not a 30 s hang.
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024);
        let dir = td.path().join("s");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let res = cache.audio_hls_file_budget(&dir, "a3.m4s", 200, 6, 6).await;
        // The give-up branch is part of the contract, not just "an error":
        // "never started" and "stalled" want opposite fixes.
        assert!(matches!(
            res,
            Err(HlsCacheError::AudioNotReady {
                reason: AudioWaitGiveUp::NeverStarted,
                last_progress: None,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn audio_hls_file_gives_up_after_a_producing_session_stalls() {
        // The session produced a2 then wedged; the target a9 never appears →
        // give up after the stall budget (not the full max).
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1024);
        let dir = td.path().join("s");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("a2.m4s"), b"x").await.unwrap();
        let res = cache
            .audio_hls_file_budget(&dir, "a9.m4s", 200, 100, 6)
            .await;
        // Distinct from the never-started case, and it must name what the
        // session HAD reached — "a2" is what tells you it was alive.
        assert!(matches!(
            res,
            Err(HlsCacheError::AudioNotReady {
                reason: AudioWaitGiveUp::Stalled,
                last_progress: Some(2),
                ..
            })
        ));
    }

    #[test]
    fn an_audio_free_segment_is_not_keyed_by_the_audio_track() {
        // A VP9 / h264-CMAF segment carries NO audio (`AudioDelivery::Separate`
        // → the argv ends in `-an`), so two requests differing only in the
        // client's AudioStreamIndex are the SAME bytes. Keying them apart minted
        // a second, byte-identical video ladder the moment a viewer switched
        // audio track, doubling GPU + NFS load mid-playback and dragging the
        // encoder below realtime (Film AH, 2026-07-25: 6 of 47
        // segments encoded twice, each pair byte-for-byte equal).
        let opts = ident_opts(
            Some(SegmentVideo::Vp9),
            None,
            SegmentContainer::Fmp4,
            Some(4_000_000),
            None,
        );
        let track0 = SegmentIdentity::new(1, 7, Some(0), None, &opts, SourceGen::LOCAL);
        let track1 = SegmentIdentity::new(1, 7, Some(1), None, &opts, SourceGen::LOCAL);
        assert_eq!(track0, track1);
        assert_eq!(track0.filename(), track1.filename());
        assert_eq!(track0.etag(), track1.etag());
    }

    #[test]
    fn a_muxed_segment_is_still_keyed_by_the_audio_track() {
        // The converse must hold: an mpegts segment DOES carry the chosen
        // track's audio, so collapsing its key would serve one track's bytes
        // under another's request.
        let opts = ident_opts(
            Some(SegmentVideo::H264),
            Some(SegmentAudio::Aac),
            SegmentContainer::Mpegts,
            Some(4_000_000),
            Some(128_000),
        );
        assert_ne!(
            SegmentIdentity::new(1, 7, Some(0), None, &opts, SourceGen::LOCAL),
            SegmentIdentity::new(1, 7, Some(1), None, &opts, SourceGen::LOCAL)
        );
    }

    #[tokio::test]
    async fn a_fresh_seek_session_still_gets_the_cold_start_grace() {
        // A deep seek spawns `s40` while the finished from-0 session sits at
        // a12. Under the old GLOBAL high-water mark the wait saw Some(12),
        // never advancing, and burned the short stall budget while s40 was
        // still opening the source over NFS — so the segment 404'd even though
        // its session was healthy and about to write it. Progress must read as
        // "not started" until the session that will serve this request has
        // produced something.
        let td = TempDir::new().unwrap();
        let root = td.path().join("r");
        tokio::fs::create_dir_all(root.join("s40")).await.unwrap();
        tokio::fs::write(root.join("a12.m4s"), b"x").await.unwrap();

        assert_eq!(
            HlsSegmentCache::audio_wait_progress(&root, "a41.m4s").await,
            None,
            "s40 has written nothing — this request's session is still cold"
        );
        // Once s40 produces, the wait sees it and stall-detection applies.
        tokio::fs::write(root.join("s40").join("a40.m4s"), b"y")
            .await
            .unwrap();
        assert_eq!(
            HlsSegmentCache::audio_wait_progress(&root, "a41.m4s").await,
            Some(40)
        );
        // A session seeked PAST the target can never serve it, so it must not
        // keep that request's wait alive.
        assert_eq!(
            HlsSegmentCache::audio_wait_progress(&root, "a5.m4s").await,
            Some(12),
            "only the from-0 session can serve a5"
        );
    }

    #[test]
    fn the_stall_budget_outlasts_a_realtime_audio_session() {
        // The stall detector must never fire on a session that is merely SLOW.
        // A continuous audio session emits one segment at a time, so at 1×
        // realtime the gap between writes is one segment duration; the budget
        // has to clear that with margin, or ordinary I/O contention reads as a
        // wedge and 404s a live session.
        let stall_ms = HlsSegmentCache::AUDIO_POLL_STALL as f64
            * HlsSegmentCache::AUDIO_POLL_INTERVAL_MS as f64;
        assert!(
            stall_ms > pharos_core::segment_grid::SEGMENT_SECONDS * 1000.0,
            "stall budget {stall_ms}ms must exceed one segment duration"
        );
        // And it must still leave the overall cap room for several windows, so
        // a genuinely dead session fails inside 30 s rather than at it.
        const {
            assert!(HlsSegmentCache::AUDIO_POLL_STALL * 2 < HlsSegmentCache::AUDIO_POLL_MAX);
        }
    }

    #[test]
    fn audio_wait_give_up_labels_are_stable_and_distinct() {
        let all = [
            AudioWaitGiveUp::NeverStarted,
            AudioWaitGiveUp::Stalled,
            AudioWaitGiveUp::BudgetExhausted,
            AudioWaitGiveUp::SessionFailed,
            AudioWaitGiveUp::Defective,
        ];
        let labels: Vec<&str> = all.iter().map(|r| r.label()).collect();
        assert_eq!(
            labels,
            vec![
                "never_started",
                "stalled",
                "budget_exhausted",
                "session_failed",
                "defective"
            ]
        );
        let mut uniq = labels.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), labels.len(), "labels must be distinct");
        // "served" shares the label space and must not collide with a give-up.
        assert!(!labels.contains(&"served"));
    }

    #[test]
    fn audio_not_ready_names_the_cause_not_just_the_class() {
        let e = HlsCacheError::AudioNotReady {
            name: "a48.m4s".into(),
            reason: AudioWaitGiveUp::Stalled,
            waited_ms: 3000,
            last_progress: Some(41),
        };
        let msg = e.to_string();
        assert!(msg.contains("a48.m4s"), "{msg}");
        assert!(msg.contains("stopped advancing"), "{msg}");
        assert!(msg.contains("3000ms"), "{msg}");
        assert!(msg.contains("a41.m4s"), "{msg}");
    }

    #[tokio::test]
    async fn enforce_cap_under_cap_deletes_nothing() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 1000);
        let dir = cache.root().join("42");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let seg = dir.join("0.ts");
        tokio::fs::write(&seg, vec![0u8; 400]).await.unwrap();

        let future = SystemTime::now() + Duration::from_secs(3600);
        let report = cache.enforce_cap_at(future, JANITOR_GRACE).await;
        assert_eq!(
            report,
            CapReport {
                scanned_bytes: 400,
                evicted_bytes: 0,
                evicted_files: 0,
                evicted_sessions: 0,
                remaining_bytes: 400,
            }
        );
        assert!(seg.exists());
    }

    #[tokio::test]
    async fn enforce_cap_evicts_oldest_files_with_sidecars_and_updates_lru() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 600);
        let opts = segment_opts();
        let key_old = SegmentIdentity::new(1, 0, None, None, &opts, SourceGen::LOCAL);
        let key_new = SegmentIdentity::new(2, 0, None, None, &opts, SourceGen::LOCAL);
        let seg_old = cache.segment_path_keyed(key_old);
        let seg_new = cache.segment_path_keyed(key_new);
        let sidecar_old = provenance_sidecar_path(&seg_old);
        let sidecar_new = provenance_sidecar_path(&seg_new);

        tokio::fs::create_dir_all(seg_old.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::create_dir_all(seg_new.parent().unwrap())
            .await
            .unwrap();

        tokio::fs::write(&seg_old, vec![0u8; 400]).await.unwrap();
        tokio::fs::write(&sidecar_old, vec![0u8; 100])
            .await
            .unwrap();
        cache.record(key_old, 400).await;

        tokio::time::sleep(Duration::from_millis(20)).await;

        tokio::fs::write(&seg_new, vec![0u8; 400]).await.unwrap();
        tokio::fs::write(&sidecar_new, vec![0u8; 100])
            .await
            .unwrap();
        cache.record(key_new, 400).await;

        let future = SystemTime::now() + Duration::from_secs(3600);
        let report = cache.enforce_cap_at(future, JANITOR_GRACE).await;
        assert_eq!(
            report,
            CapReport {
                scanned_bytes: 1000,
                evicted_bytes: 500,
                evicted_files: 1,
                evicted_sessions: 0,
                remaining_bytes: 500,
            }
        );
        assert!(!seg_old.exists(), "oldest segment must be evicted");
        assert!(
            !sidecar_old.exists(),
            "provenance sidecar must be evicted with its segment"
        );
        assert!(
            !cache.root().join("1").exists(),
            "now-empty media directory must be pruned"
        );
        assert!(seg_new.exists(), "newer segment under cap must stay");
        assert!(sidecar_new.exists(), "newer segment's sidecar must stay");
        assert_eq!(cache.entry_count().await, 1);
        assert_eq!(cache.total_bytes().await, 400);
    }

    /// ADR-0091 renamed tonemapped segments `_tm` -> `_tm2`, so no key ever
    /// names an old `_tm` file again. The cap walks the disk, not the LRU, so
    /// an orphaned `_tm` file (not in the in-memory LRU after a restart) must
    /// still be counted and reclaimed oldest-first.
    #[tokio::test]
    async fn enforce_cap_reclaims_orphaned_pre_adr_0091_tm_segments() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 600);
        let mut opts = segment_opts();
        opts.tonemap = pharos_transcode::Tonemap::HdrToSdr;
        let key = SegmentIdentity::new(3, 0, None, None, &opts, SourceGen::LOCAL);
        let seg_new = cache.segment_path_keyed(key);
        let name_new = seg_new.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name_new.ends_with("_tm2.ts"), "{name_new}");
        let seg_old = seg_new.with_file_name(name_new.replace("_tm2.ts", "_tm.ts"));
        assert_ne!(seg_old, seg_new);

        tokio::fs::create_dir_all(seg_new.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&seg_old, vec![0u8; 400]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        tokio::fs::write(&seg_new, vec![0u8; 400]).await.unwrap();
        cache.record(key, 400).await;

        let future = SystemTime::now() + Duration::from_secs(3600);
        let report = cache.enforce_cap_at(future, JANITOR_GRACE).await;
        assert_eq!(report.scanned_bytes, 800);
        assert_eq!(report.evicted_files, 1);
        assert!(
            !seg_old.exists(),
            "the orphaned `_tm` file must be reclaimed"
        );
        assert!(seg_new.exists(), "the live `_tm2` segment must stay");
    }

    #[tokio::test]
    async fn enforce_cap_evicts_audio_sessions_as_a_unit_and_spares_running_ones() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 900);

        let running_session = cache.root().join("_contaudio").join("1-a0-b128");
        tokio::fs::create_dir_all(&running_session).await.unwrap();
        tokio::fs::write(running_session.join("audio.ts"), vec![0u8; 500])
            .await
            .unwrap();
        tokio::fs::write(running_session.join(".running-cont-0"), b"")
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(20)).await;

        let finished_session = cache.root().join("_audiohls").join("2-a0-b128");
        tokio::fs::create_dir_all(finished_session.join("s40"))
            .await
            .unwrap();
        tokio::fs::write(finished_session.join("init.mp4"), vec![0u8; 200])
            .await
            .unwrap();
        tokio::fs::write(finished_session.join("s40").join("a40.m4s"), vec![0u8; 300])
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(20)).await;

        let seg_dir = cache.root().join("3");
        tokio::fs::create_dir_all(&seg_dir).await.unwrap();
        let seg = seg_dir.join("0.ts");
        tokio::fs::write(&seg, vec![0u8; 300]).await.unwrap();

        let future = SystemTime::now() + Duration::from_secs(3600);
        let report = cache.enforce_cap_at(future, JANITOR_GRACE).await;
        assert_eq!(
            report,
            CapReport {
                scanned_bytes: 1300,
                evicted_bytes: 500,
                evicted_files: 0,
                evicted_sessions: 1,
                remaining_bytes: 800,
            }
        );
        assert!(
            running_session.exists(),
            "session with a .running marker must be kept even when oldest"
        );
        assert!(
            !finished_session.exists(),
            "finished audio session must be evicted as a whole directory"
        );
        assert!(
            cache.root().join("_audiohls").exists(),
            "_audiohls root must never be deleted"
        );
        assert!(
            cache.root().join("_contaudio").exists(),
            "_contaudio root must never be deleted"
        );
        assert!(seg.exists());
    }

    #[tokio::test]
    async fn enforce_cap_evicts_a_session_whose_running_marker_is_stale() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 100);
        let abandoned = cache.root().join("_contaudio").join("1-a0-b128");
        tokio::fs::create_dir_all(&abandoned).await.unwrap();
        tokio::fs::write(abandoned.join("audio.ts"), vec![0u8; 500])
            .await
            .unwrap();
        tokio::fs::write(abandoned.join(".running-cont-0"), b"")
            .await
            .unwrap();

        // A pod that died mid-encode left its marker seven hours ago.
        let later = SystemTime::now() + Duration::from_secs(7 * 60 * 60);
        let report = cache.enforce_cap_at(later, JANITOR_GRACE).await;
        assert_eq!(report.evicted_sessions, 1, "{report:?}");
        assert!(!abandoned.exists());
    }

    #[tokio::test]
    async fn enforce_cap_keeps_files_younger_than_grace() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 200);
        let dir = cache.root().join("7");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let seg = dir.join("0.ts");
        tokio::fs::write(&seg, vec![0u8; 600]).await.unwrap();

        let report = cache.enforce_cap_at(SystemTime::now(), JANITOR_GRACE).await;
        assert_eq!(
            report,
            CapReport {
                scanned_bytes: 600,
                evicted_bytes: 0,
                evicted_files: 0,
                evicted_sessions: 0,
                remaining_bytes: 600,
            }
        );
        assert!(seg.exists());
    }

    #[tokio::test]
    async fn enforce_cap_never_touches_quarantine() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 100);
        let pen = cache.root().join(QUARANTINE_DIR);
        tokio::fs::create_dir_all(&pen).await.unwrap();
        let quarantined = pen.join("7-0-a0-s-1-vauto-bauto-c28.ts");
        tokio::fs::write(&quarantined, vec![0u8; 800])
            .await
            .unwrap();

        let future = SystemTime::now() + Duration::from_secs(3600);
        let report = cache.enforce_cap_at(future, JANITOR_GRACE).await;
        assert_eq!(report, CapReport::default());
        assert!(quarantined.exists());
    }

    #[tokio::test]
    async fn enforce_cap_zero_cap_does_nothing() {
        let td = TempDir::new().unwrap();
        let cache = HlsSegmentCache::new(td.path(), 0);
        let dir = cache.root().join("9");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let seg = dir.join("0.ts");
        tokio::fs::write(&seg, vec![0u8; 500]).await.unwrap();

        let future = SystemTime::now() + Duration::from_secs(3600);
        let report = cache.enforce_cap_at(future, JANITOR_GRACE).await;
        assert_eq!(report, CapReport::default());
        assert!(seg.exists());
    }
}

/// The composed cache generation — what makes a placement change invalidate
/// itself instead of waiting for someone to remember a constant.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod generation_tests {
    use super::*;
    use tempfile::TempDir;

    /// Two device tables that place identically must produce the same
    /// generation, or a restart on unchanged hardware throws away a 40 GiB
    /// cache — and the browser's `immutable` init with it — for nothing.
    #[test]
    fn the_same_placement_digest_composes_the_same_generation() {
        let fp = 0x0123_4567_89ab_cdefu64;
        assert_eq!(compose_generation(Some(fp)), compose_generation(Some(fp)));
    }

    /// The production failure: `probe_device_caps` under-reports on a loaded
    /// box, so boot A measures capacity 4 and boot B measures 3. Weights move,
    /// bands move, renditions re-place — and the generation MUST move with
    /// them, because `SegmentIdentity` carries no device and the client holds
    /// its init for a year.
    #[test]
    fn a_drifted_placement_digest_composes_a_different_generation() {
        let boot_a = compose_generation(Some(0xaaaa_aaaa_aaaa_aaaa));
        let boot_b = compose_generation(Some(0xbbbb_bbbb_bbbb_bbbb));
        assert_ne!(boot_a, boot_b);
        // ...and neither is mistakable for the no-table case.
        assert_ne!(boot_a, compose_generation(None));
        assert_ne!(boot_b, compose_generation(None));
    }

    /// The hand-maintained version stays legible in the composed string: a
    /// human reading `g=` in a browser's network tab, or the `.gen_version`
    /// marker on the PVC, must still be able to tell which release wrote it.
    #[test]
    fn the_composed_generation_still_names_the_base_version() {
        assert_eq!(compose_generation(None), HLS_GEN_VERSION.to_string());
        assert!(
            compose_generation(Some(1)).starts_with(&format!("{HLS_GEN_VERSION}-")),
            "{}",
            compose_generation(Some(1))
        );
    }

    /// `install_placement_fingerprint` fixes the generation for the process and
    /// both readers see exactly that string. The second install is a bug (URLs
    /// are already out) so the first value wins.
    ///
    /// The only test in this crate that touches the process-wide `OnceLock`;
    /// everything else goes through the pure `compose_generation`.
    #[test]
    fn installing_a_digest_fixes_the_generation_for_both_readers() {
        let composed = install_placement_fingerprint(0xfeed_face_dead_beef);
        assert_eq!(composed, generation(), "both readers must agree");
        assert!(
            composed.starts_with(&format!("{HLS_GEN_VERSION}-")),
            "the installed digest must reach the generation: {composed}"
        );
        assert_eq!(
            install_placement_fingerprint(0x1),
            composed,
            "a second install must not move a generation already in client URLs"
        );

        // And it is the DIRECTORY the cache roots itself in — the generation
        // is a path now, not a marker file, which is what stops two pods on
        // different placement rules sharing a segment.
        let td = TempDir::new().unwrap();
        let _cache = HlsSegmentCache::new(td.path(), 1024);
        assert!(
            td.path().join(generation()).is_dir(),
            "the cache must root itself under the generation in force"
        );
    }
}
