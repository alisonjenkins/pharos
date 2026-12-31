//! Decides which playback-progress reports reach the database.
//!
//! A playing client reports its position every ~10 s, and each report used to
//! be a database write. `POST /Sessions/Playing/Progress` is the busiest route
//! in production and its latency tail was those writes stalling. Nothing is
//! lost by writing less often: the resume position only has to be right when
//! someone resumes, and a position 15 s stale is invisible.
//!
//! This keeps, per `(user, item, play session)`, when the row was last written
//! and the newest report not yet written. A report is written at once when
//! the write is the first for the session, the pause state flipped, the
//! position jumped (a seek), or the interval has elapsed; otherwise it is held
//! as `pending`. `take_due` (a background tick) writes a held report once it
//! is an interval old, so a client that goes silent without sending Stopped
//! still has its last position stored within about two intervals. `take_all`
//! drains everything for shutdown.
//!
//! The state is per process. A crash or SIGKILL loses at most the held report
//! of each live session, i.e. up to one interval of progress.
//!
//! Only the database write is deferred. Session registry updates and socket
//! fan-out stay on the request path.
//!
//! Remove from Continue watching (051 FR-401) [`ProgressCoalescer::fence`]s
//! an item: what is held for it is dropped, and a report a flush took before
//! the fence is not written after it, so a report from before the Remove
//! cannot put the title back.

use pharos_core::{MediaId, PlaybackProgress, UserDataStore, UserId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Default seconds between writes of one session's position: above the ~10 s
/// report cadence so a steady client is written every other report, short
/// enough that the lost tail of a crash is invisible on resume.
pub const DEFAULT_INTERVAL_SECS: u64 = 15;

/// Jellyfin position ticks per second (100 ns units).
const TICKS_PER_SEC: u64 = 10_000_000;

/// A forward step larger than `FORWARD_SLACK_FACTOR` times the wall time since
/// the previous report, plus `SEEK_SLACK`, is a seek. 2x covers a client
/// playing at double speed.
const FORWARD_SLACK_FACTOR: u64 = 2;
/// Tolerance on top of expected motion, for report jitter and buffering.
const SEEK_SLACK: Duration = Duration::from_secs(5);
/// Playing backwards by more than this is a seek, not jitter.
const BACKWARD_SLACK: Duration = Duration::from_secs(2);

/// Tracked sessions above which new ones are written through untracked: the
/// bound never drops a held report, it only stops coalescing.
const DEFAULT_MAX_ENTRIES: usize = 10_000;
/// A session with nothing held and no report for this long is forgotten.
const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(30 * 60);
/// One held-report write is given up on after this long, so one stalled
/// connection cannot hold the rest of a flush hostage.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Held reports written at the same time by a flush.
const FLUSH_CONCURRENCY: usize = 8;
/// The shutdown flush stops after this long. Chart default: the pod gets 60 s
/// to stop, of which `drainGraceSecs` (10) and actix's graceful stop (30) run
/// before the flush; 10 s keeps the sum under it.
pub const SHUTDOWN_FLUSH_DEADLINE: Duration = Duration::from_secs(10);
/// A full table is swept for idle sessions at most this often.
const MIN_SWEEP_GAP: Duration = Duration::from_secs(1);
/// Longest `PlaySessionId` kept verbatim in a tracking key. The id is chosen
/// by the client; a longer one is replaced by a fixed-size digest so the
/// table's memory is bounded by its entry count, not by request content.
const MAX_SESSION_KEY_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProgressKey {
    pub user: UserId,
    pub item: MediaId,
    /// The client's `PlaySessionId`; empty when it sent none.
    pub session: String,
}

impl ProgressKey {
    /// Build a key from the client's `PlaySessionId` (`None` when absent). An
    /// id over `MAX_SESSION_KEY_BYTES` becomes `#` and a 64-bit digest of it.
    /// A collision only merges the coalescing of two sessions of one user and
    /// item, which costs at most an extra or a missed early write.
    pub fn new(user: UserId, item: MediaId, session: Option<&str>) -> Self {
        use std::hash::{Hash, Hasher};
        let session = session.unwrap_or_default();
        let session = if session.len() > MAX_SESSION_KEY_BYTES {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            session.hash(&mut h);
            format!("#{:016x}", h.finish())
        } else {
            session.to_owned()
        };
        Self {
            user,
            item,
            session,
        }
    }
}

/// Why a report is being written now. A bounded label set for metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistReason {
    /// First report seen for this session.
    First,
    /// The write interval has elapsed.
    Interval,
    /// The client paused or resumed.
    PauseChange,
    /// The position jumped.
    Seek,
    /// Not tracked: coalescing is off or the tracking table is full.
    Uncoalesced,
}

impl PersistReason {
    pub fn label(self) -> &'static str {
        match self {
            PersistReason::First => "first",
            PersistReason::Interval => "interval",
            PersistReason::PauseChange => "pause_change",
            PersistReason::Seek => "seek",
            PersistReason::Uncoalesced => "uncoalesced",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Write it now; call [`ProgressCoalescer::persisted`] once it landed.
    Persist(PersistReason),
    /// Held; a later report, the background tick or shutdown will write it.
    Coalesce,
}

#[derive(Debug)]
struct Entry {
    last_persist: Instant,
    last_seen: Instant,
    last_position_ticks: u64,
    last_paused: bool,
    pending: Option<PlaybackProgress>,
}

#[derive(Debug)]
pub struct ProgressCoalescer {
    interval: Duration,
    max_entries: usize,
    idle_ttl: Duration,
    entries: Mutex<HashMap<ProgressKey, Entry>>,
    /// When the table was last swept for idle sessions. Only touched while
    /// `entries` is locked.
    last_sweep: Mutex<Option<Instant>>,
    /// When each (user, item) was last fenced. Only touched while `entries`
    /// is locked.
    fences: Mutex<HashMap<(UserId, MediaId), Instant>>,
    /// Reports taken before a fence whose write did not land while that
    /// fence is still provisional (its Remove has not answered): its commit
    /// drops them, its rollback puts them back. Only touched while `entries`
    /// is locked.
    parked: Mutex<ParkedReports>,
    /// Held while a taken report of one (user, item) is checked against its
    /// fence and written, and while a fence and its write run, so neither
    /// lands between the other's check and write.
    gates: crate::services::user_data::WriteLocks,
}

impl ProgressCoalescer {
    /// `interval` of zero turns coalescing off: every report is written.
    pub fn new(interval: Duration) -> Self {
        Self::with_limits(interval, DEFAULT_MAX_ENTRIES, DEFAULT_IDLE_TTL)
    }

    pub fn with_limits(interval: Duration, max_entries: usize, idle_ttl: Duration) -> Self {
        Self {
            interval,
            max_entries,
            idle_ttl,
            entries: Mutex::new(HashMap::new()),
            last_sweep: Mutex::new(None),
            fences: Mutex::new(HashMap::new()),
            parked: Mutex::new(HashMap::new()),
            gates: Default::default(),
        }
    }

    /// Forget idle sessions. `rate_limited` skips the pass when one ran in
    /// the last `MIN_SWEEP_GAP`, so a full table does not cost every new
    /// session an O(n) scan under the lock. Returns whether it swept.
    fn sweep(
        &self,
        entries: &mut HashMap<ProgressKey, Entry>,
        now: Instant,
        rate_limited: bool,
    ) -> bool {
        let mut last = self
            .last_sweep
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if rate_limited && last.is_some_and(|t| now.saturating_duration_since(t) < MIN_SWEEP_GAP) {
            return false;
        }
        *last = Some(now);
        sweep_idle(entries, now, self.idle_ttl);
        self.fences
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, at| now.saturating_duration_since(*at) < self.idle_ttl);
        true
    }

    /// How often [`flush_due`] should run, or `None` when nothing is ever
    /// held. A third of the interval bounds the lag on top of it to ~33%.
    pub fn flush_period(&self) -> Option<Duration> {
        if self.interval.is_zero() {
            None
        } else {
            Some((self.interval / 3).max(Duration::from_secs(1)))
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ProgressKey, Entry>> {
        // The map holds plain data; a panic elsewhere cannot leave it torn.
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Decide what to do with one report. The report is remembered either way.
    pub fn admit(
        &self,
        key: &ProgressKey,
        now: Instant,
        is_paused: bool,
        progress: PlaybackProgress,
    ) -> Decision {
        if self.interval.is_zero() {
            return Decision::Persist(PersistReason::Uncoalesced);
        }
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(key) else {
            if entries.len() >= self.max_entries {
                self.sweep(&mut entries, now, true);
                if entries.len() >= self.max_entries {
                    return Decision::Persist(PersistReason::Uncoalesced);
                }
            }
            entries.insert(
                key.clone(),
                Entry {
                    last_persist: now,
                    last_seen: now,
                    last_position_ticks: progress.position_ticks,
                    last_paused: is_paused,
                    pending: None,
                },
            );
            return Decision::Persist(PersistReason::First);
        };

        let reason = if is_paused != entry.last_paused {
            Some(PersistReason::PauseChange)
        } else if is_seek(entry, now, progress.position_ticks) {
            Some(PersistReason::Seek)
        } else if now.saturating_duration_since(entry.last_persist) >= self.interval {
            Some(PersistReason::Interval)
        } else {
            None
        };
        entry.last_seen = now;
        entry.last_position_ticks = progress.position_ticks;
        entry.last_paused = is_paused;
        match reason {
            Some(r) => {
                // The caller writes this one now. Holding it too would let
                // the background tick write it a second time; a caller whose
                // write fails hands it back with `hold`. It also supersedes
                // anything older that was held.
                entry.pending = None;
                Decision::Persist(r)
            }
            None => {
                entry.pending = Some(progress);
                Decision::Coalesce
            }
        }
    }

    /// `written` reached the database. A newer report that arrived while the
    /// write was in flight stays held.
    pub fn persisted(&self, key: &ProgressKey, now: Instant, written: &PlaybackProgress) {
        if let Some(entry) = self.lock().get_mut(key) {
            entry.last_persist = now;
            if entry.pending.as_ref() == Some(written) {
                entry.pending = None;
            }
        }
    }

    /// The session ended (Stopped). Drops what is held: the stop writes the
    /// final state itself, and a held older position must not follow it.
    pub fn forget(&self, key: &ProgressKey) {
        self.lock().remove(key);
    }

    /// Held reports that are at least an interval old, removed from the hold.
    /// Also forgets sessions that have been silent for the idle TTL with
    /// nothing held. A caller whose write fails hands the report back with
    /// [`ProgressCoalescer::hold`].
    pub fn take_due(&self, now: Instant) -> Vec<(ProgressKey, PlaybackProgress)> {
        self.take_due_marked(now).0
    }

    /// [`Self::take_due`], with when the take happened, read under the same
    /// lock a [`Self::fence`] reads its time under: a fence after the take
    /// is then always later than this mark. `now` stays the due-time cutoff.
    fn take_due_marked(&self, now: Instant) -> (Vec<(ProgressKey, PlaybackProgress)>, Instant) {
        let mut entries = self.lock();
        let mark = Instant::now();
        let mut due = Vec::new();
        for (key, entry) in entries.iter_mut() {
            if entry.pending.is_some()
                && now.saturating_duration_since(entry.last_persist) >= self.interval
            {
                if let Some(p) = entry.pending.take() {
                    due.push((key.clone(), p));
                }
            }
        }
        self.sweep(&mut entries, now, false);
        (due, mark)
    }

    /// Every held report, for shutdown.
    pub fn take_all(&self) -> Vec<(ProgressKey, PlaybackProgress)> {
        self.take_all_marked().0
    }

    /// [`Self::take_all`] with its mark, as [`Self::take_due_marked`].
    fn take_all_marked(&self) -> (Vec<(ProgressKey, PlaybackProgress)>, Instant) {
        let mut entries = self.lock();
        let mark = Instant::now();
        let all = entries
            .iter_mut()
            .filter_map(|(key, entry)| entry.pending.take().map(|p| (key.clone(), p)))
            .collect();
        (all, mark)
    }

    /// Put a report back after a failed write, unless a newer one arrived.
    pub fn hold(&self, key: &ProgressKey, progress: PlaybackProgress) {
        if let Some(entry) = self.lock().get_mut(key) {
            entry.pending.get_or_insert(progress);
        }
    }

    /// Stops what was reported for `user`'s `item` up to now from reaching
    /// the database (051 FR-401, B1569): the held reports of every session
    /// on it are set aside, and a write of one taken or admitted before this
    /// call skips it. Reports admitted after it are newer playback and go
    /// through as usual. The fence holds the item's gate until it is
    /// dropped: [`Fence::commit`] it once the Remove it is for has landed;
    /// dropped uncommitted (the Remove failed), it puts back what it set
    /// aside and lifts itself.
    pub async fn fence(&self, user: UserId, item: MediaId) -> Fence<'_> {
        let gate = self.gates.lock(user, item).await;
        let mut entries = self.lock();
        // Read under `entries`, as a take's mark is, so the two order.
        let now = Instant::now();
        let mut set_aside = Vec::new();
        for (key, entry) in entries.iter_mut() {
            if key.user == user && key.item == item {
                if let Some(p) = entry.pending.take() {
                    set_aside.push((key.clone(), p));
                }
            }
        }
        let mut fences = self.fences.lock().unwrap_or_else(PoisonError::into_inner);
        if fences.len() >= self.max_entries {
            fences.retain(|_, at| now.saturating_duration_since(*at) < self.idle_ttl);
        }
        let previous = fences.insert((user, item), now);
        drop(fences);
        self.parked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((user, item), Vec::new());
        drop(entries);
        Fence {
            coalescer: self,
            user,
            item,
            at: now,
            previous,
            set_aside,
            committed: false,
            _gate: gate,
        }
    }

    /// The item's gate, held by a live report's write (and by a fence and a
    /// flush), so a Remove never lands between a report's check against the
    /// fence and its write.
    pub async fn gate(&self, user: UserId, item: MediaId) -> tokio::sync::OwnedMutexGuard<()> {
        self.gates.lock(user, item).await
    }

    /// Whether a report of `key` admitted at `admitted` was fenced since: a
    /// live report whose write had not begun when the Remove came.
    pub fn fenced_after(&self, key: &ProgressKey, admitted: Instant) -> bool {
        self.fenced_since(key, admitted)
    }

    /// [`Self::hold`] for a live report admitted at `admitted` whose write
    /// failed, unless its item was fenced since.
    pub fn hold_admitted(&self, key: &ProgressKey, progress: PlaybackProgress, admitted: Instant) {
        self.hold_taken(key, progress, admitted);
    }

    /// Whether a report of `key` taken out of the hold at `taken` was fenced
    /// since.
    fn fenced_since(&self, key: &ProgressKey, taken: Instant) -> bool {
        let _entries = self.lock();
        self.fenced_locked(key, taken)
    }

    /// [`Self::fenced_since`] with `entries` already locked by the caller.
    fn fenced_locked(&self, key: &ProgressKey, taken: Instant) -> bool {
        self.fences
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(key.user, key.item))
            .is_some_and(|at| *at >= taken)
    }

    /// [`Self::hold`] for a report taken at `taken` whose write did not
    /// land, unless its item was fenced since: put back then, the next flush
    /// would write a report from before the Remove. While that fence's Remove
    /// has not answered it is parked with the fence instead, so a Remove
    /// that then fails gives it back (CR #1618).
    fn hold_taken(&self, key: &ProgressKey, progress: PlaybackProgress, taken: Instant) {
        let mut entries = self.lock();
        if self.fenced_locked(key, taken) {
            if let Some(parked) = self
                .parked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_mut(&(key.user, key.item))
            {
                parked.push((key.clone(), progress, taken));
            }
            return;
        }
        if let Some(entry) = entries.get_mut(key) {
            entry.pending.get_or_insert(progress);
        }
    }

    /// Sessions currently tracked.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Per provisional fence, the reports parked with it.
/// Each keeps when it was taken, so a rollback can check it against the
/// fence it restores.
type ParkedReports = HashMap<(UserId, MediaId), Vec<(ProgressKey, PlaybackProgress, Instant)>>;

/// A Remove's hold on one item's progress: see [`ProgressCoalescer::fence`].
#[must_use = "dropped uncommitted, a fence lifts itself"]
pub struct Fence<'a> {
    coalescer: &'a ProgressCoalescer,
    user: UserId,
    item: MediaId,
    at: Instant,
    previous: Option<Instant>,
    set_aside: Vec<(ProgressKey, PlaybackProgress)>,
    committed: bool,
    _gate: tokio::sync::OwnedMutexGuard<()>,
}

impl Fence<'_> {
    /// The Remove landed: what was set aside is dropped for good. Answers
    /// how many reports that was.
    pub fn commit(mut self) -> usize {
        self.committed = true;
        let parked = {
            let _entries = self.coalescer.lock();
            self.coalescer
                .parked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&(self.user, self.item))
                .map_or(0, |p| p.len())
        };
        let dropped = self.set_aside.len() + parked;
        if dropped > 0 {
            metrics::counter!("pharos_progress_writes_total", "outcome" => "dropped_fenced", "reason" => "held")
                .increment(dropped as u64);
        }
        dropped
    }
}

impl Drop for Fence<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // The Remove did not land: nothing it fenced may be lost.
        let mut entries = self.coalescer.lock();
        {
            let mut fences = self
                .coalescer
                .fences
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let key = (self.user, self.item);
            if fences.get(&key) == Some(&self.at) {
                match self.previous {
                    Some(at) => fences.insert(key, at),
                    None => fences.remove(&key),
                };
            }
        }
        let parked = self
            .coalescer
            .parked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(self.user, self.item))
            .unwrap_or_default();
        // A parked report taken before an earlier fence that landed stays
        // out: put back, the next flush would take it afresh and write a
        // place that earlier Remove cleared (CR #1618).
        let parked: Vec<_> = parked
            .into_iter()
            .filter(|(key, _, taken)| !self.coalescer.fenced_locked(key, *taken))
            .map(|(key, progress, _)| (key, progress))
            .collect();
        // What was set aside was held at the fence, newer than what a flush
        // had already taken, so it goes back first and wins.
        for (key, progress) in self.set_aside.drain(..).chain(parked) {
            if let Some(entry) = entries.get_mut(&key) {
                entry.pending.get_or_insert(progress);
            }
        }
    }
}

/// Write the held reports that are an interval old. A session that went
/// silent without a Stopped (a crashed player, a closed tab) would otherwise
/// keep its last held position out of the database. A failed write is handed
/// back to be retried on the next tick. Returns how many were written.
pub async fn flush_due<S: UserDataStore>(
    coalescer: &ProgressCoalescer,
    store: &S,
    now: Instant,
) -> usize {
    let written = AtomicUsize::new(0);
    let (due, taken_at) = coalescer.take_due_marked(now);
    write_held(coalescer, store, due, now, taken_at, "tick", &written).await;
    written.into_inner()
}

/// Write every held report, for shutdown, within [`SHUTDOWN_FLUSH_DEADLINE`].
/// Returns how many were written.
pub async fn flush_all<S: UserDataStore>(coalescer: &ProgressCoalescer, store: &S) -> usize {
    flush_all_within(coalescer, store, SHUTDOWN_FLUSH_DEADLINE)
        .await
        .written
}

/// What a shutdown flush did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlushOutcome {
    pub written: usize,
    /// Reports still unwritten when the deadline hit or a write failed.
    pub abandoned: usize,
}

/// Write every held report, giving up after `deadline` so a stalled database
/// cannot keep the pod from exiting before SIGKILL. Writes run a few at a time
/// and each is bounded by [`WRITE_TIMEOUT`]. What did not make it is counted
/// in `abandoned`.
pub async fn flush_all_within<S: UserDataStore>(
    coalescer: &ProgressCoalescer,
    store: &S,
    deadline: Duration,
) -> FlushOutcome {
    let written = AtomicUsize::new(0);
    let (held, taken_at) = coalescer.take_all_marked();
    let now = Instant::now();
    let flush = write_held(coalescer, store, held, now, taken_at, "shutdown", &written);
    if tokio::time::timeout(deadline, flush).await.is_err() {
        tracing::warn!(
            ?deadline,
            "shutdown flush of held playback progress hit its deadline"
        );
    }
    // Cancelled and failed writes were put back by `Taken`.
    FlushOutcome {
        written: written.into_inner(),
        abandoned: coalescer.take_all().len(),
    }
}

/// A report that was not written now, for `pharos_progress_writes_total`.
pub fn count_held() {
    metrics::counter!("pharos_progress_writes_total", "outcome" => "coalesced", "reason" => "held")
        .increment(1);
}

/// A report a Remove from Continue watching fenced (B1569), never written.
pub fn count_fenced(reason: &'static str) {
    metrics::counter!("pharos_progress_writes_total", "outcome" => "dropped_fenced", "reason" => reason)
        .increment(1);
}

/// A report under the minimum resume point (spec 038 FR-107), never written.
pub fn count_below_minimum() {
    metrics::counter!("pharos_progress_writes_total", "outcome" => "skipped", "reason" => "below_minimum")
        .increment(1);
}

/// One database write of a progress report, timed and counted.
/// `pharos_progress_writes_total{outcome,reason}` splits the reports into
/// written (and why), held and failed; `pharos_progress_persist_seconds` is
/// the write's latency, the tail the route's p99 came from.
///
/// `held` marks a report written late (the background tick, shutdown): the
/// store then drops it when the row already holds something at least as new.
/// A live report is dropped only when the row holds a play more than
/// `LIVE_WRITE_SKEW_SECS` newer (ADR-0167). Either way a dropped write is
/// counted as `dropped_stale` rather than `persisted`.
pub async fn persist<S: UserDataStore>(
    store: &S,
    key: &ProgressKey,
    progress: PlaybackProgress,
    reason: &'static str,
    held: bool,
) -> pharos_core::DomainResult<pharos_core::UserItemData> {
    let started = Instant::now();
    let sent = PlaybackProgress {
        only_if_newer: held,
        ..progress
    };
    let result = store
        .record_playback_progress(key.user, key.item, sent)
        .await;
    metrics::histogram!("pharos_progress_persist_seconds").record(started.elapsed().as_secs_f64());
    let outcome = match &result {
        Err(_) => "failed",
        // The store returns the stored row when it drops the report.
        Ok(row)
            if row.last_played_at != progress.at
                || row.last_played_position_ticks != progress.position_ticks =>
        {
            "dropped_stale"
        }
        Ok(_) => "persisted",
    };
    metrics::counter!("pharos_progress_writes_total", "outcome" => outcome, "reason" => reason)
        .increment(1);
    result
}

/// A report taken out of the hold that has not been written yet. Dropping it
/// without [`Taken::written`] (the write failed, timed out, or the whole
/// flush was cancelled mid-way) puts the report back in the hold, so a taken
/// report is never lost between `take_due`/`take_all` and the database.
struct Taken<'a> {
    coalescer: &'a ProgressCoalescer,
    key: ProgressKey,
    progress: PlaybackProgress,
    /// When it left the hold, to tell a fence that came after it.
    taken_at: Instant,
    done: bool,
}

impl Taken<'_> {
    fn mark_written(&mut self) {
        self.done = true;
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.coalescer
                .hold_taken(&self.key, self.progress, self.taken_at);
        }
    }
}

async fn write_held<S: UserDataStore>(
    coalescer: &ProgressCoalescer,
    store: &S,
    held: Vec<(ProgressKey, PlaybackProgress)>,
    now: Instant,
    taken_at: Instant,
    reason: &'static str,
    written: &AtomicUsize,
) {
    use futures_util::StreamExt;
    // Every report is wrapped before the first await, so cancelling this
    // future drops the not yet started ones as well and they go back too.
    let batch: Vec<Taken<'_>> = held
        .into_iter()
        .map(|(key, progress)| Taken {
            coalescer,
            key,
            progress,
            taken_at,
            done: false,
        })
        .collect();
    futures_util::stream::iter(batch)
        .for_each_concurrent(FLUSH_CONCURRENCY, |mut taken| async move {
            // The wait for the item's gate counts against the write's time
            // too: a live write stalled on one item must not hold up the
            // flush of everyone else's (CR).
            let (key, progress, taken_at) = (taken.key.clone(), taken.progress, taken.taken_at);
            let gated = async {
                let _gate = coalescer.gates.lock(key.user, key.item).await;
                if coalescer.fenced_since(&key, taken_at) {
                    return None;
                }
                Some(persist(store, &key, progress, reason, true).await)
            };
            match tokio::time::timeout(WRITE_TIMEOUT, gated).await {
                Ok(None) => {
                    // Taken before a Remove cleared the item: written now
                    // it would put the title back on Continue watching.
                    taken.mark_written();
                    count_fenced(reason);
                    tracing::info!(item = taken.key.item, reason, "held playback progress dropped, the item was removed from Continue watching after it was taken");
                }
                Ok(Some(Ok(_))) => {
                    coalescer.persisted(&taken.key, now, &taken.progress);
                    taken.mark_written();
                    written.fetch_add(1, Ordering::Relaxed);
                }
                Ok(Some(Err(e))) => {
                    tracing::warn!(error = %e, item = taken.key.item, "held playback progress not written");
                }
                Err(_) => {
                    metrics::counter!(
                        "pharos_progress_writes_total",
                        "outcome" => "failed",
                        "reason" => reason
                    )
                    .increment(1);
                    tracing::warn!(item = taken.key.item, "held playback progress write timed out");
                }
            }
        })
        .await;
}

fn sweep_idle(entries: &mut HashMap<ProgressKey, Entry>, now: Instant, idle_ttl: Duration) {
    entries.retain(|_, e| {
        e.pending.is_some() || now.saturating_duration_since(e.last_seen) < idle_ttl
    });
}

fn ticks(d: Duration) -> u64 {
    u64::try_from(d.as_millis())
        .unwrap_or(u64::MAX)
        .saturating_mul(TICKS_PER_SEC / 1000)
}

/// Did the position move by more than playback explains since the previous
/// report? Unpaused playback advances about 1x (up to 2x), paused not at all.
fn is_seek(entry: &Entry, now: Instant, position_ticks: u64) -> bool {
    if position_ticks.saturating_add(ticks(BACKWARD_SLACK)) < entry.last_position_ticks {
        return true;
    }
    let elapsed = ticks(now.saturating_duration_since(entry.last_seen));
    let allowed = if entry.last_paused {
        0
    } else {
        elapsed.saturating_mul(FORWARD_SLACK_FACTOR)
    }
    .saturating_add(ticks(SEEK_SLACK));
    position_ticks.saturating_sub(entry.last_position_ticks) > allowed
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    const SEC: u64 = TICKS_PER_SEC;

    fn key(session: &str) -> ProgressKey {
        ProgressKey {
            user: UserId(uuid::Uuid::from_u128(1)),
            item: 7,
            session: session.into(),
        }
    }

    fn report(position_secs: u64, at: i64) -> PlaybackProgress {
        PlaybackProgress {
            position_ticks: position_secs * SEC,
            at,
            audio_stream_index: None,
            subtitle_stream_index: None,
            only_if_newer: false,
        }
    }

    fn coalescer() -> (ProgressCoalescer, Instant) {
        (
            ProgressCoalescer::new(Duration::from_secs(15)),
            Instant::now(),
        )
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    /// Admit a report and, when told to write, confirm the write.
    fn tick(
        c: &ProgressCoalescer,
        k: &ProgressKey,
        t: Instant,
        secs: u64,
        paused: bool,
    ) -> Decision {
        let d = c.admit(k, t, paused, report(secs, secs as i64));
        if matches!(d, Decision::Persist(_)) {
            c.persisted(k, t, &report(secs, secs as i64));
        }
        d
    }

    #[test]
    fn first_report_is_written_and_the_next_one_inside_the_interval_is_held() {
        let (c, t0) = coalescer();
        let k = key("s");
        assert_eq!(
            tick(&c, &k, t0, 100, false),
            Decision::Persist(PersistReason::First)
        );
        assert_eq!(tick(&c, &k, at(t0, 10), 110, false), Decision::Coalesce);
    }

    #[test]
    fn the_interval_elapsing_writes_the_held_report() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, false);
        tick(&c, &k, at(t0, 10), 110, false);
        assert_eq!(
            tick(&c, &k, at(t0, 20), 120, false),
            Decision::Persist(PersistReason::Interval)
        );
        assert_eq!(tick(&c, &k, at(t0, 30), 130, false), Decision::Coalesce);
    }

    #[test]
    fn pausing_and_resuming_each_write_at_once() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, false);
        assert_eq!(
            tick(&c, &k, at(t0, 2), 102, true),
            Decision::Persist(PersistReason::PauseChange)
        );
        assert_eq!(tick(&c, &k, at(t0, 4), 102, true), Decision::Coalesce);
        assert_eq!(
            tick(&c, &k, at(t0, 6), 102, false),
            Decision::Persist(PersistReason::PauseChange)
        );
    }

    #[test]
    fn a_position_jump_writes_at_once_in_either_direction() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, false);
        assert_eq!(
            tick(&c, &k, at(t0, 2), 3_000, false),
            Decision::Persist(PersistReason::Seek)
        );
        assert_eq!(
            tick(&c, &k, at(t0, 4), 50, false),
            Decision::Persist(PersistReason::Seek)
        );
    }

    #[test]
    fn ordinary_and_double_speed_playback_is_not_a_seek() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, false);
        assert_eq!(tick(&c, &k, at(t0, 10), 110, false), Decision::Coalesce);
        assert_eq!(tick(&c, &k, at(t0, 11), 116, false), Decision::Coalesce);
    }

    #[test]
    fn a_move_while_paused_is_a_seek() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, true);
        assert_eq!(
            tick(&c, &k, at(t0, 3), 160, true),
            Decision::Persist(PersistReason::Seek)
        );
    }

    #[test]
    fn sessions_are_tracked_independently() {
        let (c, t0) = coalescer();
        tick(&c, &key("a"), t0, 100, false);
        assert_eq!(
            tick(&c, &key("b"), at(t0, 1), 100, false),
            Decision::Persist(PersistReason::First)
        );
    }

    #[test]
    fn zero_interval_writes_every_report_and_tracks_nothing() {
        let c = ProgressCoalescer::new(Duration::ZERO);
        let t0 = Instant::now();
        let k = key("s");
        for i in 0..3 {
            assert_eq!(
                c.admit(&k, at(t0, i), false, report(i, 0)),
                Decision::Persist(PersistReason::Uncoalesced)
            );
        }
        assert!(c.is_empty());
    }

    #[test]
    fn held_report_comes_due_after_an_interval_and_only_once() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, false);
        tick(&c, &k, at(t0, 10), 110, false);
        assert!(c.take_due(at(t0, 14)).is_empty(), "not an interval old yet");
        let due = c.take_due(at(t0, 15));
        assert_eq!(due, vec![(k.clone(), report(110, 110))]);
        assert!(c.take_due(at(t0, 40)).is_empty(), "already taken");
    }

    #[test]
    fn a_failed_write_can_be_handed_back_but_never_over_a_newer_report() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, false);
        tick(&c, &k, at(t0, 10), 110, false);
        let (key_due, p) = c.take_due(at(t0, 15)).remove(0);
        c.hold(&key_due, p);
        assert_eq!(c.take_all(), vec![(k.clone(), report(110, 110))]);

        tick(&c, &k, at(t0, 20), 120, false);
        c.admit(&k, at(t0, 21), false, report(121, 121));
        c.hold(&k, report(110, 110));
        assert_eq!(c.take_all(), vec![(k, report(121, 121))]);
    }

    #[test]
    fn a_report_written_now_is_not_also_left_for_the_tick() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, false);
        // Held, then the interval elapses: this report is written by its
        // request and supersedes the held one.
        c.admit(&k, at(t0, 10), false, report(110, 110));
        assert_eq!(
            c.admit(&k, at(t0, 20), false, report(120, 120)),
            Decision::Persist(PersistReason::Interval)
        );
        assert!(
            c.take_due(at(t0, 40)).is_empty(),
            "the tick must not write the same report again"
        );
        assert!(c.take_all().is_empty());
    }

    #[test]
    fn a_report_whose_write_failed_is_held_for_the_tick() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, false);
        let p = report(120, 120);
        assert_eq!(
            c.admit(&k, at(t0, 20), false, p),
            Decision::Persist(PersistReason::Interval)
        );
        // The write failed: nothing was confirmed, the caller hands it back.
        c.hold(&k, p);
        assert_eq!(c.take_due(at(t0, 40)), vec![(k, p)]);
    }

    #[test]
    fn confirming_an_older_write_does_not_clear_a_newer_held_report() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, false);
        let older = report(110, 110);
        c.admit(&k, at(t0, 10), false, older);
        c.admit(&k, at(t0, 11), false, report(111, 111));
        c.persisted(&k, at(t0, 12), &older);
        assert_eq!(c.take_all(), vec![(k, report(111, 111))]);
    }

    #[test]
    fn flush_period_is_a_third_of_the_interval_and_absent_when_off() {
        assert_eq!(
            ProgressCoalescer::new(Duration::from_secs(15)).flush_period(),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            ProgressCoalescer::new(Duration::from_secs(1)).flush_period(),
            Some(Duration::from_secs(1))
        );
        assert_eq!(ProgressCoalescer::new(Duration::ZERO).flush_period(), None);
    }

    #[test]
    fn forgetting_a_session_drops_what_was_held() {
        let (c, t0) = coalescer();
        let k = key("s");
        tick(&c, &k, t0, 100, false);
        tick(&c, &k, at(t0, 10), 110, false);
        c.forget(&k);
        assert!(c.take_all().is_empty());
        assert_eq!(
            tick(&c, &k, at(t0, 20), 120, false),
            Decision::Persist(PersistReason::First)
        );
    }

    /// B1569 (CR): a fence whose Remove failed loses nothing. Dropped
    /// uncommitted it puts back what it set aside and lifts itself; a
    /// committed one keeps both.
    /// Disarm check: with `Fence`'s drop not putting reports back, the
    /// held report is gone after the failed Remove.
    #[tokio::test]
    async fn a_fence_whose_remove_failed_puts_everything_back() {
        let (c, t0) = coalescer();
        let k = key("a");
        tick(&c, &k, t0, 100, false);
        tick(&c, &k, at(t0, 10), 110, false);
        let before = Instant::now();
        drop(c.fence(k.user, k.item).await);
        assert!(!c.fenced_after(&k, before), "the fence is lifted");
        assert_eq!(c.take_all(), vec![(k.clone(), report(110, 110))]);

        tick(&c, &k, at(t0, 12), 112, false);
        let before = Instant::now();
        assert_eq!(c.fence(k.user, k.item).await.commit(), 1);
        assert!(c.fenced_after(&k, before));
        assert!(c.take_all().is_empty());
    }

    /// B1569 (CR): a live report admitted before a Remove whose write then
    /// fails is not put back for the tick, and a take's mark orders before a
    /// later fence; a report admitted after the fence is held as usual.
    /// Disarm check: with `hold_admitted` ignoring the fence, the failed
    /// pre-Remove report is held again.
    #[tokio::test]
    async fn a_report_from_before_a_remove_is_not_held_again() {
        let (c, t0) = coalescer();
        let k = key("a");
        tick(&c, &k, t0, 100, false);
        let admitted = Instant::now();
        let (_, mark) = c.take_due_marked(at(t0, 30));
        c.fence(k.user, k.item).await.commit();
        assert!(
            c.fenced_after(&k, mark),
            "a take before the fence is fenced"
        );
        c.hold_admitted(&k, report(105, 105), admitted);
        assert!(c.take_all().is_empty());
        let later = Instant::now();
        c.hold_admitted(&k, report(106, 106), later);
        assert_eq!(c.take_all().len(), 1);
    }

    /// A flush took a report, then a Remove fenced the item, and the
    /// flush's write gave up on the gate (CR #1618): the report waits with
    /// the fence. The Remove failing puts it back; one landing drops it.
    /// Disarm check: with `hold_taken` discarding a fenced report as before,
    /// the failed Remove loses it.
    #[tokio::test]
    async fn a_report_a_flush_gave_up_on_waits_for_the_fence() {
        let (c, t0) = coalescer();
        let k = key("a");
        tick(&c, &k, t0, 100, false);
        tick(&c, &k, at(t0, 10), 110, false);
        let (taken, mark) = c.take_due_marked(at(t0, 30));
        assert_eq!(taken.len(), 1);
        let fence = c.fence(k.user, k.item).await;
        c.hold_taken(&k, taken[0].1, mark);
        drop(fence);
        assert_eq!(c.take_all(), taken, "the failed Remove gave it back");

        c.hold(&k, taken[0].1);
        let (taken, mark) = c.take_due_marked(at(t0, 60));
        let fence = c.fence(k.user, k.item).await;
        c.hold_taken(&k, taken[0].1, mark);
        assert_eq!(fence.commit(), 1, "the landed Remove dropped it");
        assert!(c.take_all().is_empty());
        c.hold_taken(&k, report(120, 120), mark);
        assert!(c.take_all().is_empty(), "a committed fence parks nothing");
    }

    /// A report taken before Remove A landed, parked behind Remove B that
    /// then failed (CR #1618): B's rollback puts back A's fence and the
    /// report stays out, as A cleared what it would write. Disarm check:
    /// with the rollback restoring every parked report, it comes back.
    #[tokio::test]
    async fn a_failed_remove_does_not_bring_back_what_an_earlier_one_fenced() {
        let (c, t0) = coalescer();
        let k = key("a");
        tick(&c, &k, t0, 100, false);
        tick(&c, &k, at(t0, 10), 110, false);
        let (taken, mark) = c.take_due_marked(at(t0, 30));
        assert_eq!(taken.len(), 1);
        c.fence(k.user, k.item).await.commit();
        let b = c.fence(k.user, k.item).await;
        c.hold_taken(&k, taken[0].1, mark);
        drop(b);
        assert!(c.take_all().is_empty(), "Remove A's fence still holds it");
        assert!(c.fenced_after(&k, mark));
    }

    #[test]
    fn take_all_drains_every_session() {
        let (c, t0) = coalescer();
        for s in ["a", "b", "c"] {
            tick(&c, &key(s), t0, 100, false);
            tick(&c, &key(s), at(t0, 10), 110, false);
        }
        assert_eq!(c.take_all().len(), 3);
        assert!(c.take_all().is_empty());
    }

    #[test]
    fn a_full_table_writes_through_instead_of_dropping_held_reports() {
        let c =
            ProgressCoalescer::with_limits(Duration::from_secs(15), 2, Duration::from_secs(600));
        let t0 = Instant::now();
        tick(&c, &key("a"), t0, 100, false);
        tick(&c, &key("a"), at(t0, 10), 110, false);
        tick(&c, &key("b"), t0, 100, false);
        assert_eq!(
            c.admit(&key("c"), at(t0, 11), false, report(5, 5)),
            Decision::Persist(PersistReason::Uncoalesced)
        );
        assert_eq!(c.len(), 2, "the table did not grow past its bound");
        assert_eq!(c.take_all(), vec![(key("a"), report(110, 110))]);
    }

    #[test]
    fn idle_sessions_with_nothing_held_make_room() {
        let c =
            ProgressCoalescer::with_limits(Duration::from_secs(15), 1, Duration::from_secs(600));
        let t0 = Instant::now();
        tick(&c, &key("a"), t0, 100, false);
        assert_eq!(
            tick(&c, &key("b"), at(t0, 601), 100, false),
            Decision::Persist(PersistReason::First)
        );
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn an_oversized_session_id_is_replaced_by_a_fixed_size_digest() {
        let user = UserId(uuid::Uuid::from_u128(1));
        let long_a = "a".repeat(100_000);
        let long_b = "b".repeat(100_000);
        let ka = ProgressKey::new(user, 7, Some(&long_a));
        assert!(ka.session.len() <= 17, "bounded, got {}", ka.session.len());
        assert_eq!(ka, ProgressKey::new(user, 7, Some(&long_a)), "stable");
        assert_ne!(ka, ProgressKey::new(user, 7, Some(&long_b)));
        let at_limit = "c".repeat(MAX_SESSION_KEY_BYTES);
        assert_eq!(
            ProgressKey::new(user, 7, Some(&at_limit)).session,
            at_limit,
            "an id within the limit is kept verbatim"
        );
        assert_eq!(ProgressKey::new(user, 7, None).session, "");
    }

    #[test]
    fn a_full_table_is_swept_at_most_once_a_second() {
        // Idle after 100 ms, so a session can be idle again right after a sweep.
        let c =
            ProgressCoalescer::with_limits(Duration::from_secs(15), 1, Duration::from_millis(100));
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        tick(&c, &key("a"), t0, 100, false);
        // The first full-table admit sweeps: a is idle, so x gets its room.
        assert_eq!(
            tick(&c, &key("x"), ms(200), 100, false),
            Decision::Persist(PersistReason::First)
        );
        // x is idle by now, but a sweep ran 300 ms ago: no second scan, the
        // new session is written through untracked.
        assert_eq!(
            c.admit(&key("y"), ms(500), false, report(1, 1)),
            Decision::Persist(PersistReason::Uncoalesced)
        );
        assert_eq!(c.len(), 1);
        // Once the gap has passed the sweep runs again and frees x.
        assert_eq!(
            tick(&c, &key("z"), ms(1_300), 100, false),
            Decision::Persist(PersistReason::First)
        );
    }

    #[test]
    fn persist_reason_labels_are_distinct() {
        let all = [
            PersistReason::First,
            PersistReason::Interval,
            PersistReason::PauseChange,
            PersistReason::Seek,
            PersistReason::Uncoalesced,
        ];
        let labels: std::collections::HashSet<_> = all.iter().map(|r| r.label()).collect();
        assert_eq!(labels.len(), all.len());
    }
}
