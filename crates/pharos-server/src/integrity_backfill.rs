//! Library integrity sweep — read every file end to end, once, and say which
//! ones are rotten before a viewer finds out.
//!
//! # The gap this closes
//!
//! Nothing in pharos ever read a media file past its header. The scan probes —
//! `avformat_open_input`, which reads enough to answer codec, resolution and
//! duration — and a file whose header is intact but whose body has a hole of
//! null bytes in it answers every one of those questions correctly. It enters
//! the library indistinguishable from a healthy file. The damage surfaces later,
//! mid-episode, as a player that stalls or a client that dies, and the first
//! diagnostic anyone has is a crash report.
//!
//! That is how it went: the Google TV app died 2.8 s into one episode, and the
//! cause turned out to be a zeroed region at byte 8,461,332 breaking the H.264
//! stream. Scanning that season found three of its 26 episodes damaged. The
//! bytes had been unreadable for as long as they had been on disk; nothing had
//! ever looked at them.
//!
//! # Shape
//!
//! A slow, self-terminating sweep in the mould of [`crate::segment_backfill`]:
//! walk the library, skip anything already scanned in its current state, and
//! read the rest one at a time through the libav worker pool behind a `bg_io`
//! permit, so it stands down whenever someone is watching something (V34).
//!
//! The work is *whole-file*, which is the expensive part and not negotiable: a
//! head-only sample reports "clean" for a file that breaks two-thirds of the
//! way through, and a health check that confidently passes a broken file is
//! worse than none. The cost is bounded by memoisation instead — see
//! [`crate::integrity_memo`]. A library is read once, not once per pass.
//!
//! # Books
//!
//! Books are read too, but not through libav: an archive or PDF has no stream
//! to demux. [`pharos_scanner::book::integrity`] walks every entry or page and
//! its verdict is folded into the same [`IntegrityReport`] — parts read become
//! `packets`, broken parts `read_errors` — so one memo, one damaged list and
//! one metric cover every kind of media. A format nothing here can verify (rar
//! comics, DRM-locked Kindle files) is `not_checkable`: remembered for the
//! life of the process so it is not re-opened every pass, and never recorded
//! as clean.
//!
//! # Re-checking on request
//!
//! An admin can ask for one file to be read again ([`crate::integrity_sweep::IntegritySweep::request`]).
//! The request wakes the sweep, jumps the queue, and ignores the memo for that
//! file, while the old verdict stays listed until the new one replaces it.
//!
//! # Signals
//!
//! ```text
//! pharos_media_integrity_total{verdict,kind}
//!     verdict: clean | damaged | short | unreadable | not_checkable | error
//!     kind:    movie | episode | audio | book
//! pharos_media_integrity_seconds          per-file scan duration
//! pharos_media_damaged_files              gauge: files currently known damaged
//! ```
//!
//! # Sound
//!
//! A song or audiobook whose container is clean is also listened to (spec
//! 050, [`pharos_transcode::sound_check`]): decoded end to end and searched
//! for gaps and clicks the encoder was given as sound, as a rip from a
//! scratched CD is. Its answer rides on the same verdict (`sound`), so a
//! damaged one is listed as `damaged_sound`. A verdict without a current
//! sound check is listened to without demuxing again (V1557).
//!
//! ```text
//! pharos_sound_check_total{outcome}         clean | damaged | error | failed
//! pharos_sound_check_findings_total{shape}  gap | click
//! pharos_sound_check_seconds                per-file check duration
//! ```
//!
//! `verdict="damaged"` moving off zero is the alert. The matching log line
//! carries the path, the position of the first fault and the demuxer's own
//! words for it, because "damaged" alone is another round of guessing.

use crate::bg_io::BgPermit;
use crate::integrity_memo::IntegrityMemo;
use crate::integrity_sweep::{
    book_report, count_verdict, needs_seek_index_check, needs_sound_check, pass_order, reader_for,
    scannable, wants_sound_check, Found, IntegritySweep, Reader,
};
use crate::state::Stores;
use pharos_core::{MediaItem, MediaStore};
use pharos_scanner::book::integrity::BookCheck;
use pharos_transcode::integrity::IntegrityReport;
use pharos_transcode::sound_check::{check_sound, SoundError, SoundReport, SOUND_CHECK_VERSION};
use pharos_transcode::worker::LibavWorkerPool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// Delay before the first pass so boot I/O settles. Longer than the other
/// sweeps': this one is the heaviest reader in the process and has no reason
/// to be competing with a server that has just come up.
const WARMUP: Duration = Duration::from_secs(300);

/// Interval between passes. A pass over a fully-scanned library is a handful
/// of hash lookups and costs nothing, so this only governs how soon newly
/// added or replaced files get read.
const PASS_INTERVAL: Duration = Duration::from_secs(3600);

/// Files read per pass. The first pass over an unscanned library is a full
/// read of every file in it — hours of NFS traffic — and it must be resumable:
/// the memo is written at the end of each pass, so a cap turns "one enormous
/// uninterruptible sweep whose progress is lost on restart" into a sequence of
/// passes that each bank their results.
const MAX_PER_PASS: usize = 200;

/// The longest the sweep waits on one book. A 512 MiB PDF (the check's size
/// cap) inflates in well under a minute; ten is room for a slow NFS read, not
/// for a decompression bomb.
const BOOK_CHECK_TIMEOUT: Duration = Duration::from_secs(600);

/// The longest one sound check may run. A song decodes in about a second
/// and a 20-hour audiobook in minutes; a file that takes longer is recorded as
/// not checked rather than retried every pass.
const SOUND_CHECK_TIMEOUT: Duration = Duration::from_secs(2 * 3600);

struct Ctx {
    /// Background-work leadership (T85). Gates the sweep so replicas do not
    /// duplicate it.
    bg_leader: Arc<std::sync::atomic::AtomicBool>,
    stores: Stores,
    bg_io: Arc<Semaphore>,
    pool: LibavWorkerPool,
    memo: Arc<IntegrityMemo>,
    sweep: Arc<IntegritySweep>,
}

/// Spawn the integrity sweep. Fire-and-forget: a failure aborts only this
/// sweep (logged), never the server.
pub fn spawn(
    stores: Stores,
    bg_leader: Arc<std::sync::atomic::AtomicBool>,
    bg_io: Arc<Semaphore>,
    pool: LibavWorkerPool,
    memo: Arc<IntegrityMemo>,
    sweep: Arc<IntegritySweep>,
) {
    tracing::info!(
        memo = %memo.path().display(),
        already_scanned = memo.len(),
        "integrity sweep: spawning whole-file container check"
    );
    tokio::spawn(run_sweep(Ctx {
        stores,
        bg_leader,
        bg_io,
        pool,
        memo,
        sweep,
    }));
}

/// Await background-work leadership. Local copy rather than a dependency on
/// another background module; mirrors `AppState::wait_until_bg_leader`.
async fn wait_until_bg_leader(flag: &std::sync::atomic::AtomicBool) {
    while !flag.load(std::sync::atomic::Ordering::Relaxed) {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

async fn run_sweep(ctx: Ctx) {
    tokio::time::sleep(WARMUP).await;
    // T85 — one replica sweeps, not all of them. This loop lists the WHOLE
    // library and does heavy per-item work (the integrity sweep reads every file end to end), so a second replica
    // running it duplicates the most expensive background I/O in the system
    // against the same shared storage. Unlike the trickplay priority worker
    // there is no per-viewer component here to keep un-gated: every item this
    // touches is bulk work nobody is waiting on.
    wait_until_bg_leader(&ctx.bg_leader).await;
    loop {
        match ctx.stores.list().await {
            Ok(items) => run_pass(&ctx, &items).await,
            Err(e) => tracing::warn!(error = %e, "integrity sweep: item list failed"),
        }
        // A re-check request cuts the wait short; `Notify` keeps the wake-up
        // if it lands while a pass is still running.
        tokio::select! {
            () = tokio::time::sleep(PASS_INTERVAL) => {}
            () = ctx.sweep.woken() => {}
        }
    }
}

/// What one file's read produced.
enum Outcome {
    Report(IntegrityReport),
    NotCheckable(String),
}

/// Read one file end to end with the reader its kind needs.
async fn scan_one(ctx: &Ctx, it: &MediaItem) -> Result<Outcome, String> {
    if reader_for(it.kind) == Reader::Book {
        let path = it.path.clone();
        let task =
            tokio::task::spawn_blocking(move || pharos_scanner::book::integrity::check(&path));
        // A blocking read cannot be cancelled, but the sweep and its permit
        // must not wait on it forever. Past the bound the thread finishes on
        // its own, and the file is not checkable in this state: retrying it
        // every pass would strand another thread each time.
        let Ok(joined) = tokio::time::timeout(BOOK_CHECK_TIMEOUT, task).await else {
            return Ok(Outcome::NotCheckable(format!(
                "book check took over {}s",
                BOOK_CHECK_TIMEOUT.as_secs()
            )));
        };
        let checked = match joined {
            Ok(opened) => opened.map_err(|e| format!("book could not be opened: {e}"))?,
            // A reader that panics on this file will panic on every pass; record it once.
            Err(e) if e.is_panic() => {
                return Ok(Outcome::NotCheckable(format!("book reader panicked: {e}")));
            }
            Err(e) => return Err(format!("book check task failed: {e}")),
        };
        return Ok(match checked {
            BookCheck::Checked(b) => Outcome::Report(book_report(b)),
            BookCheck::NotCheckable(why) => Outcome::NotCheckable(why),
        });
    }
    ctx.pool
        .integrity(it.path.clone())
        .await
        .map(Outcome::Report)
        .map_err(|e| e.to_string())
}

async fn run_pass(ctx: &Ctx, items: &[MediaItem]) {
    let mut scanned = 0usize;
    let mut damaged_this_pass = 0usize;
    // Set when a sound check could not even start (no ffmpeg): that holds
    // for every file, so the rest of the pass neither retries it nor lets
    // failed retries use up the pass cap ahead of files still unread.
    let mut sound_down = false;

    let queued = ctx.sweep.queued_ids();
    // A requested id that is no longer in the library has nothing to read.
    for id in &queued {
        if !items.iter().any(|it| it.id == *id) {
            ctx.sweep.done(*id);
        }
    }

    for (it, requested) in pass_order(items, &queued) {
        if !requested && scanned >= MAX_PER_PASS {
            tracing::info!(
                cap = MAX_PER_PASS,
                "integrity sweep: pass cap reached; remaining files continue next pass"
            );
            break;
        }
        if !scannable(it) {
            ctx.sweep.done(it.id);
            continue;
        }
        let sig = tokio::fs::metadata(&it.path)
            .await
            .ok()
            .map(|m| (mtime_secs(&m), m.len()));
        let container_current =
            ctx.memo.is_scanned(it.id, sig) && !needs_seek_index_check(&ctx.memo, it, sig);
        let sound_due = needs_sound_check(&ctx.memo, it, sig);
        if !requested
            && ((container_current && !sound_due) || ctx.sweep.is_not_checkable(it.id, sig))
        {
            continue;
        }
        // The container verdict stands; only the sound is new (V1557). One
        // decode, no second demux.
        if !requested && container_current && sound_due {
            if sound_down {
                continue;
            }
            let Some(mut report) = ctx.memo.get(it.id, sig).map(|e| e.report) else {
                continue;
            };
            scanned += 1;
            match listen(ctx, it).await {
                Some(sound) => {
                    if sound.is_damaged() {
                        damaged_this_pass += 1;
                    }
                    report.attach_sound(sound);
                    count_verdict(report.label(), it.kind);
                    ctx.sweep
                        .settle(&ctx.memo, it.id, sig, Found::Report(report));
                }
                None => sound_down = true,
            }
            continue;
        }
        // The sound this file had in this state, kept if this visit's sound
        // check gives no answer, so a re-check that cannot listen does not
        // turn a damaged-sound verdict clean.
        let prior_sound = ctx.memo.get(it.id, sig).and_then(|e| e.report.sound);

        let started = Instant::now();
        // Hold the gate only for the read itself. This is a whole-file demux
        // over NFS: the regulator parks all but `BG_IO_BUSY` permits while a
        // client streams, so the sweep ducks out of the way of playback rather
        // than competing with it.
        let outcome = {
            let _permit = BgPermit::acquire(&ctx.bg_io).await;
            scan_one(ctx, it).await
        };
        let kind = it.kind.as_str();
        let elapsed = started.elapsed();
        metrics::histogram!("pharos_media_integrity_seconds").record(elapsed.as_secs_f64());
        scanned += 1;

        match outcome {
            Ok(Outcome::NotCheckable(why)) => {
                count_verdict("not_checkable", it.kind);
                tracing::info!(
                    item = %it.id,
                    path = %it.path.display(),
                    kind,
                    reason = %why,
                    "integrity sweep: file cannot be verified; not counted as clean",
                );
                ctx.sweep.settle(&ctx.memo, it.id, sig, Found::NotCheckable);
            }
            Ok(Outcome::Report(mut report)) => {
                if wants_sound_check(it, &report) {
                    let heard = if sound_down {
                        None
                    } else {
                        listen(ctx, it).await
                    };
                    sound_down |= heard.is_none();
                    if let Some(sound) = heard.or(prior_sound.map(|b| still_due(*b))) {
                        report.attach_sound(sound);
                    }
                }
                count_verdict(report.label(), it.kind);
                if report.is_damaged() {
                    damaged_this_pass += 1;
                    // The failure path states as much as the success path
                    // would, and then some: a bare "damaged" is what sent the
                    // last investigation to a crash dump.
                    tracing::warn!(
                        item = %it.id,
                        path = %it.path.display(),
                        kind,
                        verdict = report.label(),
                        first_fault_ms = report.first_fault_ms,
                        first_fault = report.first_fault.as_deref().unwrap_or("unspecified"),
                        demux_errors = report.demux_errors,
                        corrupt_packets = report.corrupt_packets,
                        read_errors = report.read_errors,
                        scanned_ms = report.scanned_ms,
                        declared_ms = report.declared_ms,
                        seek_index = ?report.seek_index,
                        summary = %report.summary(),
                        elapsed_s = elapsed.as_secs_f64(),
                        "integrity sweep: damaged media file",
                    );
                } else {
                    tracing::debug!(
                        item = %it.id,
                        path = %it.path.display(),
                        packets = report.packets,
                        elapsed_s = elapsed.as_secs_f64(),
                        "integrity sweep: clean",
                    );
                }
                ctx.sweep
                    .settle(&ctx.memo, it.id, sig, Found::Report(report));
            }
            Err(e) => {
                // The scan itself failed — a worker died, timed out, or the
                // file could not be opened at all. Deliberately NOT recorded:
                // an infrastructure failure is not a verdict about the file,
                // and writing one would mark a healthy file unexamined-forever
                // on a single transient fault.
                count_verdict("error", it.kind);
                tracing::warn!(
                    item = %it.id,
                    path = %it.path.display(),
                    kind,
                    error = %e,
                    "integrity sweep: scan failed; will retry next pass",
                );
            }
        }
        // Only a request this pass took ends here. One made while this file
        // was already being read asks about bytes that may have changed since
        // the read began, so it stays for the next pass. A failed read ends
        // the request too: the admin sees the old verdict without the pending
        // flag, and the log line above says why, rather than a row that stays
        // Queued while the same fault repeats every pass.
        if requested {
            ctx.sweep.done(it.id);
        }
    }

    if scanned == 0 {
        return;
    }
    let known_damaged = ctx.memo.damaged().len();
    metrics::gauge!("pharos_media_damaged_files").set(known_damaged as f64);
    if let Err(e) = ctx.memo.save() {
        tracing::warn!(error = %e, "integrity sweep: memo save failed; this pass will repeat");
    }
    tracing::info!(
        scanned,
        damaged = damaged_this_pass,
        known_damaged,
        total_recorded = ctx.memo.len(),
        "integrity sweep: pass complete",
    );
}

/// A sound report kept because this visit's check gave no answer: it still
/// says what was heard (a damaged verdict stays listed), but carries no
/// current version, so `needs_sound_check` keeps it due and the next pass
/// listens again.
fn still_due(mut kept: SoundReport) -> SoundReport {
    kept.version = 0;
    kept
}

/// Listen to one song or audiobook (spec 050) behind the background-I/O gate.
/// `None` when the check gave no answer about the file (ffmpeg would not
/// start): nothing is recorded, and the next pass asks again.
async fn listen(ctx: &Ctx, it: &MediaItem) -> Option<SoundReport> {
    let started = Instant::now();
    let answer = {
        let _permit = BgPermit::acquire(&ctx.bg_io).await;
        let ffmpeg = pharos_transcode::worker::exec::ffmpeg_bin();
        check_sound(&ffmpeg, &it.path, SOUND_CHECK_TIMEOUT).await
    };
    let elapsed = started.elapsed();
    metrics::histogram!("pharos_sound_check_seconds").record(elapsed.as_secs_f64());
    let report = match answer {
        Ok(r) => r,
        // Too long to finish is a fact about this file in this state:
        // recorded as not checked so it is not retried every pass.
        Err(SoundError::TimedOut { secs }) => SoundReport {
            version: SOUND_CHECK_VERSION,
            error: Some(format!("the sound check took over {secs}s")),
            ..Default::default()
        },
        Err(e) => {
            metrics::counter!("pharos_sound_check_total", "outcome" => "failed").increment(1);
            tracing::warn!(
                item = %it.id,
                path = %it.path.display(),
                error = %e,
                "sound check: no answer; will retry next pass",
            );
            return None;
        }
    };
    log_sound(it, &report, elapsed);
    Some(report)
}

/// Count and log one sound check's answer. Each side says as much as the
/// other: the clean line names how much was heard, the damaged line every
/// measured value that crossed a threshold (ODD symmetry).
fn log_sound(it: &MediaItem, report: &SoundReport, elapsed: Duration) {
    metrics::counter!("pharos_sound_check_total", "outcome" => report.label()).increment(1);
    for (shape, n) in [
        (pharos_transcode::sound_check::SoundShape::Gap, report.gaps),
        (
            pharos_transcode::sound_check::SoundShape::Click,
            report.clicks,
        ),
    ] {
        if n > 0 {
            metrics::counter!("pharos_sound_check_findings_total", "shape" => shape.label())
                .increment(n);
        }
    }
    match report.label() {
        "damaged" => {
            let first = report.findings.first();
            tracing::warn!(
                item = %it.id,
                path = %it.path.display(),
                gaps = report.gaps,
                clicks = report.clicks,
                onsets = report.onsets,
                first_ms = first.map(|f| f.start_ms),
                first_shape = first.map(|f| f.shape.label()),
                first_detail = first.map(|f| f.detail.as_str()),
                decoded_ms = report.decoded_ms,
                elapsed_s = elapsed.as_secs_f64(),
                "sound check: damaged sound",
            );
        }
        "error" => tracing::info!(
            item = %it.id,
            path = %it.path.display(),
            decoded_ms = report.decoded_ms,
            error = report.error.as_deref().unwrap_or("unspecified"),
            elapsed_s = elapsed.as_secs_f64(),
            "sound check: could not listen to the whole file; not counted as damaged",
        ),
        _ => tracing::debug!(
            item = %it.id,
            path = %it.path.display(),
            decoded_ms = report.decoded_ms,
            onsets = report.onsets,
            elapsed_s = elapsed.as_secs_f64(),
            "sound check: clean",
        ),
    }
}

/// Seconds since the epoch, matching the scanner's own signature convention.
fn mtime_secs(m: &std::fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod leader_gate_tests {
    use super::*;

    /// T85 — this sweep lists the WHOLE library and does heavy per-item work,
    /// so a replica that is not the background leader must not run it: two
    /// replicas would duplicate the most expensive background I/O in the
    /// system against the same shared storage.
    #[tokio::test]
    async fn the_sweep_waits_for_background_leadership() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let flag = Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        let waiting = tokio::spawn(async move { wait_until_bg_leader(&f).await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "a follower must not sweep");
        flag.store(true, Ordering::Relaxed);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("election must release the gate")
            .expect("the waiter must not panic");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod sound_signal_tests {
    use super::*;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use pharos_transcode::sound_check::{SoundFinding, SoundShape};

    /// CodeRabbit on #1584: a re-check whose sound check gave no answer
    /// keeps the damaged verdict it had, and the file stays due, even when
    /// the kept report was at the current version.
    #[test]
    fn a_failed_recheck_keeps_damaged_sound_and_stays_due() {
        use crate::integrity_memo::IntegrityMemo;
        let memo = IntegrityMemo::load("/nonexistent/m.json", 1);
        let sig = Some((1, 2));
        let song = MediaItem {
            id: 1,
            kind: pharos_core::MediaKind::Audio,
            path: "/music/a/01.mp3".into(),
            ..Default::default()
        };
        let heard = SoundReport {
            version: SOUND_CHECK_VERSION,
            gaps: 1,
            findings: vec![SoundFinding {
                shape: SoundShape::Gap,
                start_ms: 43_763,
                len_ms: 151,
                detail: "sound cuts out for 151 ms".into(),
            }],
            ..Default::default()
        };
        let mut report = IntegrityReport {
            complete: true,
            ..Default::default()
        };
        report.attach_sound(still_due(heard));
        memo.record(1, sig, report);
        let entry = memo.get(1, sig).unwrap();
        assert_eq!(entry.report.label(), "damaged_sound", "still listed");
        assert!(
            crate::integrity_sweep::needs_sound_check(&memo, &song, sig),
            "and listened to again next pass"
        );
    }

    /// Spec 050 FR-008: every sound check is counted under its outcome and
    /// each finding under its shape, clean ones included (ODD symmetry).
    /// Disarm check: with `log_sound` a no-op both counters are absent.
    #[test]
    fn each_answer_is_counted_by_outcome_and_each_finding_by_shape() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let song = MediaItem {
            id: 1,
            kind: pharos_core::MediaKind::Audio,
            path: "/music/a/01.mp3".into(),
            ..Default::default()
        };
        let damaged = SoundReport {
            version: SOUND_CHECK_VERSION,
            gaps: 2,
            clicks: 1,
            findings: vec![SoundFinding {
                shape: SoundShape::Gap,
                start_ms: 43_763,
                len_ms: 151,
                detail: "sound cuts out for 151 ms".into(),
            }],
            ..Default::default()
        };
        let clean = SoundReport {
            version: SOUND_CHECK_VERSION,
            decoded_ms: 1_000,
            ..Default::default()
        };
        let error = SoundReport {
            version: SOUND_CHECK_VERSION,
            error: Some("Invalid data found when processing input".into()),
            ..Default::default()
        };
        metrics::with_local_recorder(&recorder, || {
            log_sound(&song, &damaged, Duration::from_millis(300));
            log_sound(&song, &clean, Duration::from_millis(300));
            log_sound(&song, &clean, Duration::from_millis(300));
            log_sound(&song, &error, Duration::from_millis(1));
        });
        let snap = snapshotter.snapshot().into_vec();
        let count = |name: &str, label: &str, value: &str| -> u64 {
            snap.iter()
                .filter(|(k, ..)| {
                    k.key().name() == name
                        && k.key()
                            .labels()
                            .any(|l| l.key() == label && l.value() == value)
                })
                .map(|(.., v)| match v {
                    DebugValue::Counter(n) => *n,
                    _ => 0,
                })
                .sum()
        };
        assert_eq!(count("pharos_sound_check_total", "outcome", "damaged"), 1);
        assert_eq!(count("pharos_sound_check_total", "outcome", "clean"), 2);
        assert_eq!(count("pharos_sound_check_total", "outcome", "error"), 1);
        assert_eq!(
            count("pharos_sound_check_findings_total", "shape", "gap"),
            2
        );
        assert_eq!(
            count("pharos_sound_check_findings_total", "shape", "click"),
            1
        );
    }
}
