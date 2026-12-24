//! Forced alignment client and worker for lyric word times (ADR-0066).
//!
//! When `[lyrics].aligner_url` is configured, karaoke requests queue a job
//! to compute word-level timestamps from audio and synced lyric text. Jobs
//! are de-duplicated and processed one at a time by a background task. Answers
//! are cached on disk or in memory.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pharos_core::MediaItem;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::Instrument as _;

use super::eta::Eta;
use super::shadow::{Shadow, Source};
use super::{Lyrics, WordStamp};

/// The aligner generation (ADR-0147): bumped when the aligner's answers
/// change for the same song and lines, so word times cached by an older
/// generation are asked for again. Until the new answer is stored, the older
/// one is still served, and the new lines replace it as they stream (V1470).
/// 2: star tokens stop words smearing across instrumental breaks.
/// 3: lyrics timed for another cut are shifted onto the audio first (B936).
/// 4: answers an older aligner gave under version 3, cached with no offset,
///    are asked for again (B1007).
/// 5: a line's window opens 750 ms before its stamp, not 250 ms, so a stamp
///    tapped late no longer pins its first word late.
const ALIGN_GENERATION: u32 = 5;

/// The oldest generation whose words are still served while a newer one is
/// timed: generation 3 cached answers with no offset (B1007), so its words
/// can sit on another cut of the song.
const OLDEST_SERVED_GENERATION: u32 = 4;

/// The oldest aligner whose answers are kept. Its `aligner_version` goes up
/// with each change to how it times words, and this goes up with
/// [`ALIGN_GENERATION`] when the new generation needs that aligner, so an
/// answer from an older aligner fails the job (retried after `RETRY_AFTER`)
/// instead of being cached as the new generation (V1471).
/// 2: a line's window opens 750 ms before its stamp (B1165).
const MIN_ALIGNER_VERSION: u32 = 2;

/// Time alignment of a whole song can take on CPU; a worker may run up to this
/// long before timing out.
const TIMEOUT: Duration = Duration::from_secs(600);

/// How long the styling job waits for an item's sung lines: an opening and
/// an ending are a few minutes of audio, tens of seconds of CPU (ADR-0066),
/// and a stalled aligner must not hold the styling queue for [`TIMEOUT`].
const SING_TIMEOUT: Duration = Duration::from_secs(120);

/// How long `/healthz` may take before the aligner counts as down.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a song whose alignment failed is left alone, so a file the
/// aligner cannot read is not sent again on every poll.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// The most lines one request may carry; the aligner refuses more.
const MAX_LINES: usize = 500;

/// Whether the aligner takes `lyrics`: synced, not already timed word by
/// word, and at most [`MAX_LINES`] lines.
pub fn alignable(lyrics: &Lyrics) -> bool {
    lyrics.synced()
        && !lyrics.lines.iter().all(|l| !l.words.is_empty())
        && lyrics.lines.len() <= MAX_LINES
}

/// The song's path under the media root, its lines as a job asks for
/// them, and the cache key both are kept under.
struct Keyed {
    rel_path: String,
    job_lines: Vec<(u64, u64, String)>,
    key: String,
    /// The keys older generations kept the same lines under, newest first.
    older: Vec<(u32, String)>,
}

/// One alignment job sent to the background task.
#[derive(Debug)]
struct Job {
    id: u64,
    path: String,
    lines: Vec<(u64, u64, String)>,
    key: String,
    /// The older generation whose words are served until this job's answer
    /// is stored, when there are any.
    replaces: Option<u32>,
    /// The song's length, which the time estimate is per second of.
    duration_ms: u64,
    queued_at: Instant,
    /// The estimate given when the job was queued, if there was one.
    predicted_ms: Option<u64>,
}

/// How far a job's queue-to-done time was from the estimate given when it was
/// queued, in seconds, labelled `direction` (`late` or `early`, since a
/// histogram cannot hold a negative) and `outcome` (`aligned` or `failed`).
const ETA_ERROR_SECONDS: &str = "pharos_lyrics_align_eta_error_seconds";

/// How long a karaoke job waited between queueing and being sent to the
/// aligner, so other users of the aligner can be shown not to delay karaoke
/// (spec 040 FR-022).
const WAIT_SECONDS: &str = "pharos_lyrics_align_wait_seconds";

impl Job {
    /// The estimate given at queueing and the time actually taken, for the
    /// log line; the error between them goes to [`ETA_ERROR_SECONDS`] when
    /// there was an estimate.
    fn observe_eta(&self, outcome: &'static str) -> (Option<u64>, u64) {
        let actual_ms = u64::try_from(self.queued_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Some(predicted_ms) = self.predicted_ms {
            let direction = if actual_ms > predicted_ms {
                "late"
            } else {
                "early"
            };
            metrics::histogram!(ETA_ERROR_SECONDS, "direction" => direction, "outcome" => outcome)
                .record(actual_ms.abs_diff(predicted_ms) as f64 / 1000.0);
        }
        (self.predicted_ms, actual_ms)
    }
}

fn clamp_u32(ms: u64) -> u32 {
    u32::try_from(ms).unwrap_or(u32::MAX)
}

/// The aligner's answer for a song: word stamps per line, and how far it
/// found the song's lyric stamps to be off from the audio (B936).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Aligned {
    pub lines: Vec<Vec<WordStamp>>,
    /// Added to every line's start to land it on the singing; positive when
    /// the lyrics were early.
    pub offset_ms: i64,
    /// Per line, how well its words matched the singing in thousandths of
    /// the mean character probability (aligner 4); empty from an older one.
    pub scores: Vec<Option<u16>>,
    /// Set when the aligner found the song sung to other words than these
    /// lyrics (B1479): its words are then not the song's and are never shown.
    pub mismatch: Option<Heard>,
}

/// What the aligner heard of a song whose lyrics did not match it (B1479),
/// kept so another lyric can be scored against the same transcript.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Heard {
    /// The lyric's text recall in thousandths; `None` when not judged.
    pub text_recall: Option<u16>,
    pub heard_words: usize,
    /// The transcript's text.
    pub text: String,
}

impl Heard {
    /// The text recall as the share from 0 to 1, for a log line.
    pub fn recall(&self) -> Option<f64> {
        self.text_recall.map(|r| f64::from(r) / 1000.0)
    }
}

/// The aligner's `check.fallback` for a lyric that was not what was sung;
/// pharos-align's `Fallback::LyricsMismatch` label.
pub const LYRICS_MISMATCH: &str = "lyrics_mismatch";

impl Aligned {
    /// Move a line start by the song's offset, keeping it at or after zero.
    pub fn shift(&self, start_ms: u64) -> u64 {
        start_ms.saturating_add_signed(self.offset_ms)
    }
}

/// Outcome of looking up aligned word stamps for a song.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// Word timestamps are ready for every line.
    Ready(Aligned),
    /// Alignment is queued or currently in flight, with the milliseconds
    /// the server expects it to take from now, when it can tell.
    Pending(Option<u32>),
    /// In flight with some lines already timed (ADR-0121): those lines'
    /// words and the song's offset, an empty line for each one still to
    /// come, and the estimate as for [`Lookup::Pending`].
    Partial(Option<u32>, Aligned),
    /// An older generation's words while this generation times the song
    /// (ADR-0147, V1470), with each line it has timed so far in place of the
    /// old one, and the estimate as for [`Lookup::Pending`].
    Refreshing(Option<u32>, Aligned),
    /// An older generation's words, served as they are: this generation's
    /// job failed and waits for its retry, or the queue is full (V1470).
    Stale(Aligned),
    /// Alignment cannot be performed or the queue is full.
    Unavailable,
    /// The song was aligned and found sung to other words (B1479, V1468):
    /// there are no word times to show for these lyrics.
    Mismatch(Heard),
    /// The item's saved verdicts cannot be read, so whether these lyrics
    /// were rejected is unknown: no times are shown until they read again.
    VerdictUnknown,
}

impl Lookup {
    /// The `answer` label of `pharos_lyrics_words_total`: a stable string
    /// for dashboards, one per variant.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Ready(_) => "ready",
            Self::Pending(_) => "pending",
            Self::Partial(..) => "partial",
            Self::Refreshing(..) => "refreshing",
            Self::Stale(_) => "stale",
            Self::Unavailable => "unavailable",
            Self::Mismatch(_) => "mismatch",
            Self::VerdictUnknown => "verdict_unknown",
        }
    }
}

/// Disk or in-memory cache of aligned word timestamps.
#[derive(Clone)]
pub struct AlignCache {
    backend: Arc<CacheBackend>,
}

/// Word stamps per line, keyed by item id, with the key they were aligned for.
type Remembered = HashMap<u64, (String, Aligned)>;
/// Mismatch verdicts per item and key, kept apart from the word stamps so
/// another lyric aligned for the item does not erase them (V1468).
type Verdicts = HashMap<(u64, String), Heard>;

enum CacheBackend {
    /// The directory, and the verdicts its file could not take yet: held
    /// here, answered from here and written with the item's next write.
    Disk(PathBuf, Mutex<Verdicts>),
    Memory(Mutex<Remembered>, Mutex<Verdicts>),
}

#[derive(Serialize, Deserialize)]
struct WordsRecord {
    key: String,
    lines: Vec<Vec<WordEntry>>,
    #[serde(default)]
    offset_ms: i64,
    #[serde(default)]
    scores: Vec<Option<u16>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mismatch: Option<Heard>,
}

#[derive(Serialize, Deserialize)]
struct WordEntry {
    at: u32,
    start_ms: u64,
}

impl AlignCache {
    /// Create a cache rooted at `dir`, or an in-memory cache when `None`.
    pub fn new(dir: Option<PathBuf>) -> Self {
        let backend = match dir {
            Some(d) => CacheBackend::Disk(d, Mutex::default()),
            None => CacheBackend::Memory(Mutex::new(HashMap::new()), Mutex::new(HashMap::new())),
        };
        Self {
            backend: Arc::new(backend),
        }
    }

    /// Retrieve cached word stamps for `id` matching `key`, if present; a
    /// lyric found not what was sung answers its verdict with no words, even
    /// after another lyric was aligned for the item.
    pub fn get(&self, id: u64, key: &str) -> Option<Aligned> {
        self.find(id, &[key]).map(|(_, aligned)| aligned)
    }

    /// As [`AlignCache::get`] for the first of `keys` the cache holds an
    /// answer under, with that key's place in `keys`: the item's file is
    /// read once however many keys are asked about.
    pub fn find(&self, id: u64, keys: &[&str]) -> Option<(usize, Aligned)> {
        let words = self.words(id, keys);
        let verdict = self.verdict(id, keys);
        match (words, verdict) {
            (Some((w, aligned)), Some((v, _))) if w <= v => Some((w, aligned)),
            (Some(found), None) => Some(found),
            (_, Some((v, heard))) => Some((
                v,
                Aligned {
                    mismatch: Some(heard),
                    ..Aligned::default()
                },
            )),
            (None, None) => None,
        }
    }

    fn words(&self, id: u64, keys: &[&str]) -> Option<(usize, Aligned)> {
        match &*self.backend {
            CacheBackend::Disk(dir, _) => {
                let path = dir.join(format!("{id}.words.json"));
                let bytes = match std::fs::read(&path) {
                    Ok(b) => b,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                    Err(e) => {
                        tracing::warn!(path = %path.display(), error = %e, "lyrics: words cache read failed");
                        return None;
                    }
                };
                let record: WordsRecord = match serde_json::from_slice(&bytes) {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!(path = %path.display(), error = %e, "lyrics: words cache entry unreadable");
                        return None;
                    }
                };
                let at = keys.iter().position(|k| *k == record.key)?;
                Some((
                    at,
                    Aligned {
                        lines: record
                            .lines
                            .into_iter()
                            .map(|line| {
                                line.into_iter()
                                    .map(|w| WordStamp {
                                        at: w.at,
                                        start_ms: w.start_ms,
                                    })
                                    .collect()
                            })
                            .collect(),
                        offset_ms: record.offset_ms,
                        scores: record.scores,
                        mismatch: record.mismatch,
                    },
                ))
            }
            CacheBackend::Memory(mem, _) => {
                let map = match mem.lock() {
                    Ok(m) => m,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let (entry_key, lines) = map.get(&id)?;
                let at = keys.iter().position(|k| k == entry_key)?;
                Some((at, lines.clone()))
            }
        }
    }

    /// Persist word stamps for `id` under `key`.
    pub fn put(&self, id: u64, key: String, aligned: Aligned) {
        match &aligned.mismatch {
            Some(heard) => self.keep_verdict(id, &key, heard),
            None => self.write_unsaved_verdicts(id),
        }
        match &*self.backend {
            CacheBackend::Disk(dir, _) => {
                let path = dir.join(format!("{id}.words.json"));
                // A rejected lyric's timings are never served, so none are
                // written: a server from before verdicts reads this key and
                // would serve any it found as the song's words.
                let (lines, scores): (&[Vec<WordStamp>], Vec<Option<u16>>) =
                    if aligned.mismatch.is_some() {
                        (&[], Vec::new())
                    } else {
                        (&aligned.lines, aligned.scores.clone())
                    };
                let record = WordsRecord {
                    key,
                    offset_ms: aligned.offset_ms,
                    scores,
                    mismatch: aligned.mismatch.clone(),
                    lines: lines
                        .iter()
                        .map(|line| {
                            line.iter()
                                .map(|w| WordEntry {
                                    at: w.at,
                                    start_ms: w.start_ms,
                                })
                                .collect()
                        })
                        .collect(),
                };
                if let Err(e) = write_record(dir, &path, &record) {
                    tracing::warn!(media.id = id, dir = %dir.display(), error = %e, "lyrics: words cache write failed");
                }
            }
            CacheBackend::Memory(mem, _) => {
                let mut map = match mem.lock() {
                    Ok(m) => m,
                    Err(poisoned) => poisoned.into_inner(),
                };
                map.insert(id, (key, aligned));
            }
        }
    }

    fn verdict(&self, id: u64, keys: &[&str]) -> Option<(usize, Heard)> {
        match &*self.backend {
            CacheBackend::Disk(dir, unsaved) => {
                let mut saved = read_verdicts(&verdicts_path(dir, id));
                let unsaved = lock(unsaved);
                keys.iter().enumerate().find_map(|(at, key)| {
                    saved
                        .remove(*key)
                        .or_else(|| unsaved.get(&(id, (*key).to_string())).cloned())
                        .map(|heard| (at, heard))
                })
            }
            CacheBackend::Memory(_, verdicts) => {
                let map = lock(verdicts);
                keys.iter().enumerate().find_map(|(at, key)| {
                    map.get(&(id, (*key).to_string()))
                        .cloned()
                        .map(|heard| (at, heard))
                })
            }
        }
    }

    /// Whether `id` has a verdicts file that is there but cannot be read
    /// now: what it says of any lyric of the item is unknown.
    pub fn verdicts_unreadable(&self, id: u64) -> bool {
        match &*self.backend {
            CacheBackend::Disk(dir, _) => try_read_verdicts(&verdicts_path(dir, id)).is_err(),
            CacheBackend::Memory(..) => false,
        }
    }

    fn keep_verdict(&self, id: u64, key: &str, heard: &Heard) {
        match &*self.backend {
            CacheBackend::Disk(_, unsaved) => {
                lock(unsaved).insert((id, key.to_string()), heard.clone());
                self.write_unsaved_verdicts(id);
            }
            CacheBackend::Memory(_, verdicts) => {
                let mut map = match verdicts.lock() {
                    Ok(m) => m,
                    Err(poisoned) => poisoned.into_inner(),
                };
                map.insert((id, key.to_string()), heard.clone());
            }
        }
    }
}

impl AlignCache {
    /// Writes the verdicts for `id` its file has not taken yet, keeping
    /// them in memory while the write fails.
    fn write_unsaved_verdicts(&self, id: u64) {
        let CacheBackend::Disk(dir, unsaved) = &*self.backend else {
            return;
        };
        let mut unsaved = lock(unsaved);
        let keys: Vec<String> = unsaved
            .keys()
            .filter(|(i, _)| *i == id)
            .map(|(_, k)| k.clone())
            .collect();
        if keys.is_empty() {
            return;
        }
        let path = verdicts_path(dir, id);
        // An unreadable file may still hold verdicts: writing over it would
        // lose them, so the new ones stay in memory until it reads again.
        let mut all = match try_read_verdicts(&path) {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(
                    media.id = id,
                    path = %path.display(),
                    held = keys.len(),
                    error = %e,
                    "lyrics: mismatch verdicts unreadable; not written over, held in memory until they read"
                );
                return;
            }
        };
        for key in &keys {
            if let Some(heard) = unsaved.get(&(id, key.clone())) {
                all.insert(key.clone(), heard.clone());
            }
        }
        match write_record(dir, &path, &all) {
            Ok(()) => {
                for key in keys {
                    unsaved.remove(&(id, key));
                }
            }
            Err(e) => tracing::warn!(
                media.id = id,
                dir = %dir.display(),
                held = keys.len(),
                error = %e,
                "lyrics: mismatch verdict write failed; held in memory until the next write"
            ),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn verdicts_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id}.mismatches.json"))
}

/// The verdicts kept for one item by key; none when the file is missing or unreadable.
fn read_verdicts(path: &Path) -> HashMap<String, Heard> {
    try_read_verdicts(path).unwrap_or_else(|e| {
        tracing::warn!(path = %path.display(), error = %e, "lyrics: mismatch verdicts unreadable");
        HashMap::new()
    })
}

/// The verdicts kept for one item by key: none when the file is missing,
/// an error when it is there but cannot be read or parsed.
fn try_read_verdicts(path: &Path) -> std::io::Result<HashMap<String, Heard>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e),
    };
    serde_json::from_slice(&bytes).map_err(std::io::Error::other)
}

/// Written via a temporary file and atomically renamed over the destination.
fn write_record(dir: &Path, path: &Path, record: &impl Serialize) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut tmp, &bytes)?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The lines a streaming aligner has timed so far for a song in flight
/// (ADR-0121); `None` for a line not timed yet.
#[derive(Debug, Default)]
struct Partial {
    /// The job's cache key: lines timed for other lyrics are not shown.
    key: String,
    offset_ms: i64,
    lines: Vec<Option<Vec<WordStamp>>>,
    /// When its first line came, for the job's log line.
    first_line_at: Option<Instant>,
}

/// The streamed `/align` answer's type (ADR-0121).
const NDJSON: &str = "application/x-ndjson";

/// The longest streamed event read. The last one carries the whole answer,
/// at most `MAX_LINES` lines of words, far under this; an aligner that sends
/// more without a newline fails the job instead of growing the buffer.
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

/// One event of a streamed `/align` answer. `done` carries the whole answer,
/// read by [`parse_answer`]; an event this server does not know is skipped.
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Offset {
        offset_ms: i64,
        lines: usize,
    },
    Line {
        index: usize,
        words: Vec<ReplyWord>,
    },
    Done,
    Error {
        status: u16,
        error: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct ReplyWord {
    at: u32,
    start_ms: u64,
}

impl From<ReplyWord> for WordStamp {
    fn from(w: ReplyWord) -> Self {
        WordStamp {
            at: w.at,
            start_ms: w.start_ms,
        }
    }
}

/// An aligner's answer, with the request that got it and its traceparent,
/// so the shadow can be sent the very same request.
struct Answered {
    aligned: Aligned,
    sent: Vec<u8>,
    traceparent: Option<String>,
}

/// What an `/align` request asks for beyond its lines; the default is a
/// karaoke request as it has always been sent.
#[derive(Debug, Clone, Copy, Default)]
struct Ask {
    /// `Some(false)`: scores only, no refine stages.
    stages: Option<bool>,
    /// The container's stream index of the audio to decode.
    audio_stream: Option<u32>,
}

#[cfg(test)]
type BeforeQueue = Box<dyn FnOnce(&Aligner) + Send>;

/// Client and background worker for lyric forced alignment.
pub struct Aligner {
    http: Client,
    base: String,
    media_root: PathBuf,
    cache: AlignCache,
    pending: Mutex<HashSet<u64>>,
    /// What a queued song's wait is guessed from.
    eta: Mutex<Eta>,
    /// Zero for the `now_ms` the estimator is given.
    epoch: Instant,
    /// Songs whose last alignment failed, and when to try them again.
    failed: Mutex<HashMap<u64, std::time::Instant>>,
    /// Lines timed so far for the song in flight, by item id (ADR-0121).
    partial: Mutex<HashMap<u64, Partial>>,
    tx: mpsc::Sender<Job>,
    /// Spec 039, R21: sent each stored song for a comparison, when set.
    shadow: Option<Shadow>,
    /// Run by `words_for` between its cache miss and the `pending` lock.
    #[cfg(test)]
    before_queue: Mutex<Option<BeforeQueue>>,
}

impl Aligner {
    /// An aligner at `base` for files under `media_root`, with no worker
    /// behind its queue; for other modules' tests.
    #[cfg(test)]
    pub(crate) fn for_tests(base: String, media_root: PathBuf) -> Aligner {
        Aligner {
            http: crate::http_client::client(),
            base,
            media_root,
            cache: AlignCache::new(None),
            pending: Mutex::new(HashSet::new()),
            eta: Mutex::default(),
            epoch: Instant::now(),
            failed: Mutex::default(),
            partial: Mutex::default(),
            tx: mpsc::channel(1).0,
            shadow: None,
            before_queue: Mutex::default(),
        }
    }

    /// Start the aligner background worker and return a shared handle.
    /// `shadow_url`, when set, gets each song again once its answer is
    /// stored (spec 039, R21).
    pub fn start(
        url: String,
        shadow_url: Option<String>,
        media_root: PathBuf,
        cache_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        let ua = format!(
            "pharos/{} (https://github.com/alisonjenkins/pharos)",
            env!("CARGO_PKG_VERSION")
        );
        let http = crate::http_client::builder()
            .user_agent(ua)
            .timeout(TIMEOUT)
            .build()
            .unwrap_or_else(|_| crate::http_client::client());

        let (tx, mut rx) = mpsc::channel(64);
        let cache = AlignCache::new(cache_dir);
        let base = url.trim_end_matches('/').to_owned();
        let shadow = shadow_url.map(|u| {
            super::shadow::register_series();
            Shadow::new(http.clone(), &u)
        });
        let aligner = Arc::new(Self {
            shadow,
            #[cfg(test)]
            before_queue: Mutex::default(),
            http,
            base,
            media_root,
            cache,
            pending: Mutex::new(HashSet::new()),
            eta: Mutex::default(),
            epoch: Instant::now(),
            failed: Mutex::default(),
            partial: Mutex::default(),
            tx,
        });

        let worker = Arc::clone(&aligner);
        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                // The aligner joins this span's trace through `traceparent`.
                let span =
                    tracing::info_span!("lyrics.align", media.id = job.id, lines = job.lines.len());
                worker.eta_lock().start(job.id, worker.now_ms());
                let outcome = worker.process_job(&job).instrument(span).await;
                match &outcome {
                    Ok(()) => worker
                        .eta_lock()
                        .finish(job.id, worker.now_ms(), job.duration_ms),
                    Err(_) => worker.eta_lock().abort(job.id),
                }
                if let Err(e) = outcome {
                    worker.job_failed(&job, &e);
                }
                // Stored or failed, the song's partial lines are done with.
                worker.partial_lock().remove(&job.id);
                match worker.pending.lock() {
                    Ok(mut p) => {
                        p.remove(&job.id);
                    }
                    Err(p) => {
                        p.into_inner().remove(&job.id);
                    }
                }
            }
        });

        aligner
    }

    fn partial_lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Partial>> {
        self.partial.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// How many lines were timed before the answer, and when the first came
    /// after queueing, for the job's log line.
    fn streamed(&self, job: &Job) -> (usize, Option<u64>) {
        let partial = self.partial_lock();
        let Some(p) = partial.get(&job.id) else {
            return (0, None);
        };
        let first_ms = p.first_line_at.map(|at| {
            u64::try_from(at.saturating_duration_since(job.queued_at).as_millis())
                .unwrap_or(u64::MAX)
        });
        (p.lines.iter().flatten().count(), first_ms)
    }

    /// Applies one event of a streamed answer for item `id`: an offset or a
    /// line goes to the partial answer, `done` is the whole answer, and
    /// `error` the status the song failed with.
    fn event(
        &self,
        (id, key): (u64, &str),
        line: &[u8],
        n_lines: usize,
    ) -> Result<Option<Aligned>, String> {
        let text = std::str::from_utf8(line).map_err(|e| format!("aligner event: {e}"))?;
        let event: Event =
            serde_json::from_str(text).map_err(|e| format!("invalid aligner event: {e}"))?;
        match event {
            Event::Offset { offset_ms, lines } => {
                // Lines for another count are not shown; `done` fails the job.
                if lines == n_lines {
                    self.partial_lock().insert(
                        id,
                        Partial {
                            key: key.to_owned(),
                            offset_ms,
                            lines: std::iter::repeat_with(|| None).take(n_lines).collect(),
                            first_line_at: None,
                        },
                    );
                }
            }
            Event::Line { index, words } => {
                if let Some(p) = self.partial_lock().get_mut(&id) {
                    if let Some(slot) = p.lines.get_mut(index) {
                        *slot = Some(words.into_iter().map(WordStamp::from).collect());
                        p.first_line_at.get_or_insert_with(Instant::now);
                    }
                }
            }
            Event::Done => return parse_answer(text, n_lines).map(Some),
            Event::Error { status, error } => return Err(format!("status {status}: {error}")),
            Event::Other => {}
        }
        Ok(None)
    }

    /// The lines timed so far for item `id` under cache `key`, as an answer
    /// with an empty line for each still to come; `None` before a line is
    /// timed, or when the job in flight was for other lyrics. Words stream
    /// as they are timed, before the text check has run.
    fn partial_for(&self, id: u64, key: &str) -> Option<Aligned> {
        let partial = self.partial_lock();
        let p = partial.get(&id).filter(|p| p.key == key)?;
        p.lines.iter().any(Option::is_some).then(|| Aligned {
            lines: p
                .lines
                .iter()
                .map(|l| l.clone().unwrap_or_default())
                .collect(),
            offset_ms: p.offset_ms,
            scores: Vec::new(),
            mismatch: None,
        })
    }

    fn eta_lock(&self) -> std::sync::MutexGuard<'_, Eta> {
        self.eta.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// A song job failed: log it with its estimate beside the time taken,
    /// as the success path does, and hold it off until the retry time.
    fn job_failed(&self, job: &Job, error: &str) {
        let (predicted_ms, actual_ms) = job.observe_eta("failed");
        let (lines_streamed, first_line_ms) = self.streamed(job);
        tracing::warn!(
            media.id = job.id,
            error = %error,
            eta.predicted_ms = predicted_ms,
            eta.actual_ms = actual_ms,
            lines_streamed,
            first_line_ms,
            generation = ALIGN_GENERATION,
            replaces = job.replaces,
            "lyrics: alignment failed"
        );
        let retry = std::time::Instant::now() + RETRY_AFTER;
        match self.failed.lock() {
            Ok(mut f) => f.insert(job.id, retry),
            Err(f) => f.into_inner().insert(job.id, retry),
        };
    }

    async fn process_job(&self, job: &Job) -> Result<(), String> {
        metrics::histogram!(WAIT_SECONDS).record(job.queued_at.elapsed().as_secs_f64());
        let answered = self
            .request(
                &job.path,
                &job.lines,
                TIMEOUT,
                Some((job.id, &job.key)),
                Ask::default(),
            )
            .await?;
        let offset_ms = answered.aligned.offset_ms;
        let lyrics_mismatch = answered.aligned.mismatch.is_some();
        self.store(job.id, job.key.clone(), answered, Source::Song);
        // Measured once the answer is stored, the point the client can see
        // it and the estimator's own finish.
        let (predicted_ms, actual_ms) = job.observe_eta("aligned");
        // 0 lines streamed: an aligner from before ADR-0121 answered whole.
        let (lines_streamed, first_line_ms) = self.streamed(job);
        tracing::info!(
            media.id = job.id,
            lines = job.lines.len(),
            offset_ms,
            eta.predicted_ms = predicted_ms,
            eta.actual_ms = actual_ms,
            lines_streamed,
            first_line_ms,
            lyrics_mismatch,
            generation = ALIGN_GENERATION,
            replaces = job.replaces,
            "lyrics: aligned"
        );
        Ok(())
    }

    /// Caches the primary's answer, then hands the same request to the
    /// shadow when one is set (spec 039, R21). Stored first: the shadow runs
    /// on its own task and never holds up, changes or replaces the answer.
    fn store(&self, id: u64, key: String, answered: Answered, source: Source) -> Aligned {
        let Answered {
            aligned,
            sent,
            traceparent,
        } = answered;
        self.cache.put(id, key, aligned.clone());
        if let Some(shadow) = &self.shadow {
            drop(shadow.spawn(id, source, sent, aligned.clone(), traceparent));
        }
        aligned
    }

    /// One `POST /align` for `lines` of the media-relative `path`. With
    /// `stream`, an item id, the answer is asked for line by line and each
    /// line is kept for that item as it comes (ADR-0121); an aligner that
    /// answers whole is read as before.
    async fn request(
        &self,
        path: &str,
        lines: &[(u64, u64, String)],
        timeout: Duration,
        stream: Option<(u64, &str)>,
        ask: Ask,
    ) -> Result<Answered, String> {
        #[derive(Serialize)]
        struct AlignRequest<'a> {
            path: &'a str,
            lines: Vec<AlignRequestLine<'a>>,
            // Left out when unset, so a karaoke request is byte-for-byte
            // today's and an aligner from before options still reads it.
            #[serde(skip_serializing_if = "Option::is_none")]
            stages: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            audio_stream: Option<u32>,
        }

        #[derive(Serialize)]
        struct AlignRequestLine<'a> {
            start_ms: u64,
            end_ms: u64,
            text: &'a str,
        }

        let req_lines: Vec<AlignRequestLine<'_>> = lines
            .iter()
            .map(|(start, end, text)| AlignRequestLine {
                start_ms: *start,
                end_ms: *end,
                text,
            })
            .collect();

        let payload = AlignRequest {
            path,
            lines: req_lines,
            stages: ask.stages,
            audio_stream: ask.audio_stream,
        };

        // Bytes, not `.json()`: the shadow is sent the very same request.
        let sent = serde_json::to_vec(&payload).map_err(|e| format!("request body: {e}"))?;
        let url = format!("{}/align", self.base);
        let traceparent = crate::obs::traceparent(&tracing::Span::current());
        let mut request = self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(sent.clone())
            .timeout(timeout);
        if let Some(traceparent) = &traceparent {
            request = request.header("traceparent", traceparent.clone());
        }
        if stream.is_some() {
            request = request.header(
                reqwest::header::ACCEPT,
                format!("{NDJSON}, application/json"),
            );
        }
        let mut resp = request.send().await.map_err(|e| format!("request: {e}"))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(format!("status {status}"));
        }
        let streamed = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with(NDJSON));
        let aligned = match stream.filter(|_| streamed) {
            Some(job) => {
                let too_long = || format!("aligner event over {MAX_EVENT_BYTES} bytes");
                let mut buf = Vec::new();
                let mut done = None;
                while let Some(chunk) = resp.chunk().await.map_err(|e| format!("body: {e}"))? {
                    buf.extend_from_slice(&chunk);
                    while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                        if nl > MAX_EVENT_BYTES {
                            return Err(too_long());
                        }
                        let event: Vec<u8> = buf.drain(..=nl).collect();
                        if let Some(answer) = self.event(job, &event, lines.len())? {
                            done = Some(answer);
                        }
                    }
                    if buf.len() > MAX_EVENT_BYTES {
                        return Err(too_long());
                    }
                }
                done.ok_or_else(|| "aligner stream ended before its answer".to_owned())?
            }
            None => {
                let body = resp.text().await.map_err(|e| format!("body: {e}"))?;
                parse_answer(&body, lines.len())?
            }
        };
        Ok(Answered {
            aligned,
            sent,
            traceparent,
        })
    }

    /// Word stamps for sung subtitle lines of a video, `(start, end, text)`
    /// each (B1212): from the cache, else asked for now and cached. Unlike
    /// [`Self::words_for`] this waits for the answer, for a background job
    /// that has nothing to show until it has one.
    pub async fn sing(
        &self,
        item: &MediaItem,
        lines: &[(u64, u64, String)],
    ) -> Result<Aligned, String> {
        if lines.is_empty() || lines.len() > MAX_LINES {
            return Err(format!(
                "{} lines; the aligner takes 1 to {MAX_LINES}",
                lines.len()
            ));
        }
        let rel = item
            .path
            .strip_prefix(&self.media_root)
            .ok()
            .and_then(|p| p.to_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!(
                    "{} is outside the aligner's media root",
                    item.path.display()
                )
            })?;
        let key = cache_key(&["subtitle"], rel, &item.path, lines);
        if let Some(hit) = self.cache.get(item.id, &key) {
            // No score at all is an aligner from before scores: ask again, so
            // a scoring aligner deployed since is heard. A verdict keeps no
            // words and needs none.
            if hit.mismatch.is_some()
                || (hit.lines.len() == lines.len() && hit.scores.iter().any(Option::is_some))
            {
                return Ok(hit);
            }
        }
        let older = older_keys(&["subtitle"], rel, &item.path, lines);
        match self
            .request(rel, lines, SING_TIMEOUT, None, Ask::default())
            .await
        {
            Ok(answered) => Ok(self.store(item.id, key, answered, Source::Lines)),
            // An older generation's lines still stand while this one cannot
            // time them (V1470).
            Err(e) => match self.stale_lines(item.id, &older, lines.len()) {
                Some((generation, old)) => {
                    tracing::warn!(
                        media.id = item.id,
                        error = %e,
                        generation = ALIGN_GENERATION,
                        served_generation = generation,
                        "lyrics: sung lines not aligned; an older generation's served"
                    );
                    Ok(old)
                }
                None => Err(e),
            },
        }
    }

    /// Scores for subtitle probe lines of a video (spec 040), asked now and
    /// never cached: a check runs once per file, and its decoys would only
    /// fill the cache with text that belongs elsewhere. Scores only: the
    /// refine stages are not asked for (FR-002b), and `audio_stream`, the
    /// container's stream index, names the audio the subtitles belong to
    /// (FR-002a); `None` leaves the file's default to the aligner.
    pub async fn score(
        &self,
        path: &std::path::Path,
        lines: &[(u64, u64, String)],
        audio_stream: Option<u32>,
    ) -> Result<Aligned, String> {
        if lines.is_empty() || lines.len() > MAX_LINES {
            return Err(format!(
                "{} lines; the aligner takes 1 to {MAX_LINES}",
                lines.len()
            ));
        }
        let rel = path
            .strip_prefix(&self.media_root)
            .ok()
            .and_then(|p| p.to_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{} is outside the aligner's media root", path.display()))?;
        let ask = Ask {
            stages: Some(false),
            audio_stream,
        };
        Ok(self
            .request(rel, lines, SING_TIMEOUT, None, ask)
            .await?
            .aligned)
    }

    /// A karaoke song is queued or being aligned (spec 040 FR-016: the
    /// subtitle check sends nothing meanwhile).
    pub fn karaoke_busy(&self) -> bool {
        !self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    }

    /// The aligner answers `/healthz` (spec 040 FR-015a: the check pauses,
    /// rather than spending attempts, while it does not).
    pub async fn healthy(&self) -> bool {
        self.http
            .get(format!("{}/healthz", self.base))
            .timeout(HEALTH_TIMEOUT)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    }

    /// The aligner's answer for `lyrics` of `item` when it found them not
    /// what was sung, read from the cache alone: nothing is queued.
    /// An older generation's verdict counts when this one has no answer: a
    /// verdict is on the lyric, not on how its words were timed (ADR-0147).
    pub fn mismatched(&self, item: &MediaItem, lyrics: &Lyrics) -> Option<Heard> {
        let keyed = self.keyed(item, lyrics)?;
        match self.cache.get(item.id, &keyed.key) {
            Some(aligned) => aligned.mismatch,
            None => self.older_verdict(item.id, &keyed.older),
        }
    }

    /// Whether `lyrics` of `item` may have been rejected in a verdict that
    /// cannot be read now: the item's verdicts file is unreadable and this
    /// generation holds no words of its own for them.
    pub fn verdict_unknown(&self, item: &MediaItem, lyrics: &Lyrics) -> bool {
        let Some(keyed) = self.keyed(item, lyrics) else {
            return false;
        };
        self.unknown_under(item.id, &keyed.key)
    }

    fn unknown_under(&self, id: u64, key: &str) -> bool {
        let timed = self
            .cache
            .get(id, key)
            .is_some_and(|a| a.mismatch.is_none() && !a.lines.is_empty());
        !timed && self.cache.verdicts_unreadable(id)
    }

    /// The newest older generation's mismatch verdict for `id`, when its
    /// answer is one.
    fn older_verdict(&self, id: u64, older: &[(u32, String)]) -> Option<Heard> {
        self.older_answer(id, older)
            .and_then(|(_, aligned)| aligned.mismatch)
    }

    /// What a job for `lyrics` of `item` asks and is cached under; `None`
    /// when the lyrics have no line times. Lyrics that are not
    /// [`alignable`] still have a key: their verdict from before they were
    /// word-timed holds, as the key does not count the words.
    fn keyed(&self, item: &MediaItem, lyrics: &Lyrics) -> Option<Keyed> {
        if !lyrics.synced() {
            return None;
        }
        let rel_path = match item.path.strip_prefix(&self.media_root).ok()?.to_str() {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => return None,
        };

        let mut job_lines = Vec::with_capacity(lyrics.lines.len());
        for (i, line) in lyrics.lines.iter().enumerate() {
            let start_ms = line.start_ms.unwrap_or(0);
            let end_ms = if let Some(next) = lyrics.lines.get(i.saturating_add(1)) {
                next.start_ms
                    .unwrap_or_else(|| start_ms.saturating_add(5_000))
            } else {
                start_ms.saturating_add(5_000)
            };
            let end_ms = end_ms.max(start_ms);
            job_lines.push((start_ms, end_ms, line.text.clone()));
        }
        let key = cache_key(&[], &rel_path, &item.path, &job_lines);
        let older = older_keys(&[], &rel_path, &item.path, &job_lines);
        Some(Keyed {
            rel_path,
            job_lines,
            key,
            older,
        })
    }

    /// The newest older generation's answer for `id` under one of `older`
    /// (ADR-0147), with the generation that gave it.
    fn older_answer(&self, id: u64, older: &[(u32, String)]) -> Option<(u32, Aligned)> {
        let keys: Vec<&str> = older.iter().map(|(_, k)| k.as_str()).collect();
        let (at, aligned) = self.cache.find(id, &keys)?;
        Some((older.get(at)?.0, aligned))
    }

    /// An older generation's answer for a song: its mismatch verdict, or its
    /// words when they fit the `lines` the song would be sent.
    fn stale(&self, id: u64, older: &[(u32, String)], lines: usize) -> Option<(u32, Aligned)> {
        self.older_answer(id, older)
            .filter(|(_, a)| a.mismatch.is_some() || a.lines.len() == lines)
    }

    /// An older generation's words for `lines` sung lines; never a verdict.
    fn stale_lines(
        &self,
        id: u64,
        older: &[(u32, String)],
        lines: usize,
    ) -> Option<(u32, Aligned)> {
        self.older_answer(id, older)
            .filter(|(_, a)| a.mismatch.is_none() && a.lines.len() == lines)
    }

    /// The older generation's words with each line this generation has
    /// timed so far for `id` under `key` in place of the old line. Lines move
    /// with the song's offset, so when the new offset is not the old one
    /// the old words stay whole until the new answer is stored.
    fn refreshed(&self, id: u64, key: &str, old: Aligned) -> Aligned {
        let partial = self.partial_lock();
        let Some(p) = partial
            .get(&id)
            .filter(|p| p.key == key && p.offset_ms == old.offset_ms)
        else {
            return old;
        };
        let mut merged = old;
        for (i, new) in p.lines.iter().enumerate() {
            let Some(words) = new else { continue };
            if let Some(line) = merged.lines.get_mut(i) {
                line.clone_from(words);
            }
            if let Some(score) = merged.scores.get_mut(i) {
                *score = None;
            }
        }
        merged
    }

    /// What the cache already says of `lyrics` under `key`: its mismatch
    /// verdict, or its words when they fit the `lines` it would be sent.
    fn cached(&self, id: u64, key: &str, lyrics: &Lyrics, lines: usize) -> Option<Lookup> {
        let aligned = self.cache.get(id, key)?;
        if let Some(heard) = aligned.mismatch {
            return Some(Lookup::Mismatch(heard));
        }
        (alignable(lyrics) && aligned.lines.len() == lines).then_some(Lookup::Ready(aligned))
    }

    /// Check if word timestamps are ready for `lyrics`, or queue a background job.
    pub fn words_for(&self, item: &MediaItem, lyrics: &Lyrics) -> Lookup {
        let Some(Keyed {
            rel_path,
            job_lines,
            key,
            older,
        }) = self.keyed(item, lyrics)
        else {
            return Lookup::Unavailable;
        };

        if let Some(found) = self.cached(item.id, &key, lyrics, job_lines.len()) {
            return found;
        }
        if self.unknown_under(item.id, &key) {
            return Lookup::VerdictUnknown;
        }
        if !alignable(lyrics) {
            // Word-timed lyrics are never sent, but a verdict from before
            // they were still holds, unless this generation answered: its
            // words outweigh an older verdict (a verdict of its own was
            // returned above).
            if self.cache.get(item.id, &key).is_some() {
                return Lookup::Unavailable;
            }
            return self
                .older_verdict(item.id, &older)
                .map_or(Lookup::Unavailable, Lookup::Mismatch);
        }
        // A verdict is on the lyric, not on how its words were timed, so an
        // older generation's holds without asking again.
        let stale = match self.stale(item.id, &older, job_lines.len()) {
            Some((
                _,
                Aligned {
                    mismatch: Some(heard),
                    ..
                },
            )) => return Lookup::Mismatch(heard),
            other => other,
        };
        #[cfg(test)]
        if let Some(run) = self.before_queue.lock().ok().and_then(|mut f| f.take()) {
            run(self);
        }

        let mut pending = match self.pending.lock() {
            Ok(p) => p,
            Err(poisoned) => poisoned.into_inner(),
        };
        // The worker stores its answer before it leaves `pending`, so one
        // stored since the miss above is seen here.
        if !pending.contains(&item.id) {
            if let Some(found) = self.cached(item.id, &key, lyrics, job_lines.len()) {
                return found;
            }
        }

        if pending.contains(&item.id) {
            let left = self
                .eta_lock()
                .eta_ms(item.id, self.now_ms())
                .map(clamp_u32);
            return match (stale, self.partial_for(item.id, &key)) {
                (Some((_, old)), _) => Lookup::Refreshing(left, self.refreshed(item.id, &key, old)),
                (None, Some(partial)) => Lookup::Partial(left, partial),
                (None, None) => Lookup::Pending(left),
            };
        }
        {
            let mut failed = match self.failed.lock() {
                Ok(f) => f,
                Err(poisoned) => poisoned.into_inner(),
            };
            match failed.get(&item.id) {
                Some(&retry) if std::time::Instant::now() < retry => {
                    return stale.map_or(Lookup::Unavailable, |(_, old)| Lookup::Stale(old));
                }
                Some(_) => {
                    failed.remove(&item.id);
                }
                None => {}
            }
        }

        pending.insert(item.id);
        let duration_ms = item.probe.duration_ms.unwrap_or(0);
        let predicted_ms = {
            let mut eta = self.eta_lock();
            eta.enqueue(item.id, duration_ms);
            eta.eta_ms(item.id, self.now_ms())
        };
        let job = Job {
            id: item.id,
            path: rel_path,
            lines: job_lines,
            key,
            replaces: stale.as_ref().map(|(g, _)| *g),
            duration_ms,
            queued_at: Instant::now(),
            predicted_ms,
        };

        let left = predicted_ms.map(clamp_u32);
        match self.tx.try_send(job) {
            Ok(()) => stale.map_or(Lookup::Pending(left), |(_, old)| {
                Lookup::Refreshing(left, old)
            }),
            Err(_) => {
                pending.remove(&item.id);
                self.eta_lock().forget(item.id);
                stale.map_or(Lookup::Unavailable, |(_, old)| Lookup::Stale(old))
            }
        }
    }
}

/// The cache key for `lines` of the file at `path` (media-relative `rel`)
/// under this generation: the file's size and mtime are in it, so a
/// replaced file aligns again. `tag` keeps one kind of request's answers
/// apart from another's.
fn cache_key(tag: &[&str], rel: &str, path: &Path, lines: &[(u64, u64, String)]) -> String {
    key_for(ALIGN_GENERATION, tag, rel, file_stamp(path), lines)
}

/// The keys older generations, back to [`OLDEST_SERVED_GENERATION`], kept
/// the same lines under, newest first.
fn older_keys(
    tag: &[&str],
    rel: &str,
    path: &Path,
    lines: &[(u64, u64, String)],
) -> Vec<(u32, String)> {
    let stamp = file_stamp(path);
    (OLDEST_SERVED_GENERATION..ALIGN_GENERATION)
        .rev()
        .map(|g| (g, key_for(g, tag, rel, stamp, lines)))
        .collect()
}

/// The file's size and mtime in seconds; zeros when it cannot be read.
fn file_stamp(path: &Path) -> (u64, u64) {
    match std::fs::metadata(path) {
        Ok(m) => {
            let size = m.len();
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            (size, mtime)
        }
        Err(_) => (0, 0),
    }
}

/// The key `generation` keeps `lines` under. Every served generation used
/// this shape, so each one's key can still be worked out.
fn key_for(
    generation: u32,
    tag: &[&str],
    rel: &str,
    (size, mtime): (u64, u64),
    lines: &[(u64, u64, String)],
) -> String {
    let mut parts = vec![serde_json::json!(generation)];
    parts.extend(tag.iter().map(|t| serde_json::json!(t)));
    parts.extend([
        serde_json::json!(rel),
        serde_json::json!(size),
        serde_json::json!(mtime),
        serde_json::json!(lines),
    ]);
    let json_bytes = serde_json::to_vec(&parts).unwrap_or_default();

    let mut hasher = Sha256::new();
    hasher.update(&json_bytes);
    let hash = hasher.finalize();
    let mut key = String::with_capacity(64);
    for byte in hash {
        use std::fmt::Write as _;
        let _ = write!(key, "{byte:02x}");
    }
    key
}

/// Parse the aligner service's JSON response, rejecting line count mismatches.
/// The error names what was wrong, e.g. serde's "missing field `offset_ms`"
/// from an aligner older than the offset search.
pub(super) fn parse_answer(body: &str, n_lines: usize) -> Result<Aligned, String> {
    #[derive(Deserialize)]
    struct Reply {
        lines: Vec<ReplyLine>,
        /// Required: an aligner older than the offset search sends none, and
        /// caching its answer would pin the song's words to a guess of no
        /// offset until ALIGN_GENERATION next changes (B1007). Rejecting it
        /// fails the job, which is retried after `RETRY_AFTER`.
        offset_ms: i64,
        /// Required for the same reason, from an aligner older than B1165.
        aligner_version: u32,
        /// Sent only when the song fell back (B1479).
        #[serde(default)]
        check: Option<ReplyCheck>,
    }

    #[derive(Deserialize)]
    struct ReplyCheck {
        fallback: String,
        #[serde(default)]
        text_recall: Option<f64>,
        heard_words: usize,
        heard: String,
    }

    #[derive(Deserialize)]
    struct ReplyLine {
        words: Vec<ReplyWord>,
        /// From aligner 4 on; `null` for a line with no words.
        #[serde(default)]
        score: Option<f32>,
    }

    let reply: Reply =
        serde_json::from_str(body).map_err(|e| format!("invalid aligner response: {e}"))?;
    if reply.aligner_version < MIN_ALIGNER_VERSION {
        return Err(format!(
            "aligner_version {} is older than {MIN_ALIGNER_VERSION}",
            reply.aligner_version
        ));
    }
    if reply.lines.len() != n_lines {
        return Err(format!(
            "invalid aligner response: {} lines for {n_lines} asked",
            reply.lines.len()
        ));
    }

    let scores = reply
        .lines
        .iter()
        .map(|l| {
            l.score
                .filter(|s| s.is_finite())
                .map(|s| (s.clamp(0.0, 1.0) * 1000.0).round() as u16)
        })
        .collect();
    Ok(Aligned {
        scores,
        lines: reply
            .lines
            .into_iter()
            .map(|l| l.words.into_iter().map(WordStamp::from).collect())
            .collect(),
        offset_ms: reply.offset_ms,
        mismatch: reply
            .check
            .filter(|c| c.fallback == LYRICS_MISMATCH)
            .map(|c| Heard {
                text_recall: c
                    .text_recall
                    .filter(|r| r.is_finite())
                    .map(|r| (r.clamp(0.0, 1.0) * 1000.0).round() as u16),
                heard_words: c.heard_words,
                text: c.heard,
            }),
    })
}

#[cfg(test)]
pub(super) mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::services::lyrics::{LyricLine, Origin};

    fn test_aligner(media_root: PathBuf, cache: AlignCache, tx: mpsc::Sender<Job>) -> Aligner {
        Aligner {
            http: crate::http_client::client(),
            base: "http://127.0.0.1:8790".into(),
            media_root,
            cache,
            pending: Mutex::new(HashSet::new()),
            eta: Mutex::default(),
            epoch: Instant::now(),
            failed: Mutex::default(),
            partial: Mutex::default(),
            tx,
            shadow: None,
            before_queue: Mutex::default(),
        }
    }

    /// An aligner whose cache holds a verdict that `lyrics` of `item`, a
    /// file under `media_root`, were not what was sung.
    pub(in crate::services::lyrics) fn found_not_sung(
        media_root: &Path,
        item: &MediaItem,
        lyrics: &Lyrics,
    ) -> Arc<Aligner> {
        let (tx, mut rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root.to_path_buf(), AlignCache::new(None), tx);
        assert_eq!(aligner.words_for(item, lyrics), Lookup::Pending(None));
        let job = rx.try_recv().unwrap();
        aligner.pending.lock().unwrap().remove(&item.id);
        let aligned = parse_answer(&answer_with_check(LYRICS_MISMATCH), 1).unwrap();
        aligner.cache.put(item.id, job.key, aligned);
        Arc::new(aligner)
    }

    /// An aligner with `lyrics` of `item` in flight, and the key its
    /// events are sent under.
    pub(in crate::services::lyrics) fn in_flight(
        media_root: &Path,
        item: &MediaItem,
        lyrics: &Lyrics,
    ) -> (Arc<Aligner>, String) {
        let (tx, mut rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root.to_path_buf(), AlignCache::new(None), tx);
        assert_eq!(aligner.words_for(item, lyrics), Lookup::Pending(None));
        let job = rx.try_recv().unwrap();
        (Arc::new(aligner), job.key)
    }

    /// An aligner whose cache holds `aligned` for `lyrics` of `item` as the
    /// generation before this one gave it, and its job queue, kept open
    /// while the aligner is used.
    pub(in crate::services::lyrics) fn timed_before(
        media_root: &Path,
        item: &MediaItem,
        lyrics: &Lyrics,
        aligned: Aligned,
    ) -> (Arc<Aligner>, impl Sized) {
        let (tx, rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root.to_path_buf(), AlignCache::new(None), tx);
        let keyed = aligner.keyed(item, lyrics).unwrap();
        let (generation, key) = keyed.older.first().unwrap().clone();
        assert_eq!(generation, ALIGN_GENERATION - 1);
        aligner.cache.put(item.id, key, aligned);
        (Arc::new(aligner), rx)
    }

    /// Leaves `id` as the worker leaves a song whose job failed.
    pub(in crate::services::lyrics) fn failed_for_now(aligner: &Aligner, id: u64) {
        aligner.pending.lock().unwrap().remove(&id);
        let later = Instant::now() + RETRY_AFTER;
        aligner.failed.lock().unwrap().insert(id, later);
    }

    /// Sends `event` for `item` under `key` to an aligner from [`in_flight`].
    pub(in crate::services::lyrics) fn send(
        aligner: &Aligner,
        item: &MediaItem,
        key: &str,
        event: &str,
        n_lines: usize,
    ) {
        aligner
            .event((item.id, key), event.as_bytes(), n_lines)
            .unwrap();
    }

    fn sample_item(path: PathBuf) -> MediaItem {
        MediaItem {
            id: 42,
            path,
            kind: pharos_core::MediaKind::Audio,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_primary_answer_is_stored_before_the_shadow_answers_and_never_replaced() {
        use crate::services::lyrics::shadow::tests::{body, by_path, fake};
        use crate::services::lyrics::shadow::SHADOW_VERSION;
        use metrics_util::debugging::DebuggingRecorder;
        use tokio::sync::oneshot;

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let stamp = |at, start_ms| WordStamp { at, start_ms };
        let primary = Aligned {
            lines: vec![vec![stamp(0, 1000), stamp(3, 1400)]],
            offset_ms: 0,
            scores: vec![None],
            mismatch: None,
        };
        let differing = Aligned {
            lines: vec![vec![stamp(0, 1000), stamp(3, 1600)]],
            offset_ms: 0,
            scores: vec![None],
            mismatch: None,
        };
        let (primary_base, primary_got) = fake(200, body(&primary, 2), None).await;
        let (release, hold) = oneshot::channel();
        let (shadow_base, shadow_got) =
            fake(200, body(&differing, SHADOW_VERSION), Some(hold)).await;
        let cache = AlignCache::new(None);
        let (tx, _rx) = mpsc::channel(1);
        let aligner = Aligner {
            base: primary_base,
            shadow: Some(Shadow::new(crate::http_client::client(), &shadow_base)),
            ..test_aligner(PathBuf::from("/m"), cache.clone(), tx)
        };
        let job = Job {
            id: 42,
            path: "a/song.flac".into(),
            lines: vec![(1000, 2000, "two words".into())],
            key: "k".into(),
            replaces: None,
            duration_ms: 0,
            queued_at: Instant::now(),
            predicted_ms: None,
        };

        // The shadow holds its answer back, and the job still finishes.
        tokio::time::timeout(Duration::from_secs(5), aligner.process_job(&job))
            .await
            .expect("the job waits for no shadow")
            .unwrap();
        assert_eq!(cache.get(42, "k"), Some(primary.clone()));
        assert_eq!(
            shadow_got.await.unwrap(),
            primary_got.await.unwrap(),
            "the shadow is sent the primary's request"
        );

        release.send(()).unwrap();
        let seen = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let seen = by_path(&snapshotter);
                if !seen.is_empty() {
                    break seen;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            cache.get(42, "k"),
            Some(primary),
            "the mismatch replaced nothing"
        );
        assert_eq!(seen, vec![("song".into(), "mismatch".into(), 1)]);
    }

    fn shadow_series(body: &str) -> Vec<&str> {
        use crate::services::lyrics::shadow::SHADOW_TOTAL;
        body.lines()
            .filter(|l| l.starts_with(&format!("{SHADOW_TOTAL}{{")))
            .collect()
    }

    /// `/metrics` from a recorder of its own once `Aligner::start` has run
    /// with `shadow_url`, never the process-global one, so tests sharing a
    /// process cannot see each other's series. `start` registers on the
    /// calling thread, which the local recorder covers.
    fn rendered_after_start(shadow_url: Option<String>) -> String {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _aligner = metrics::with_local_recorder(&recorder, || {
            Aligner::start(
                "http://127.0.0.1:9".into(),
                shadow_url,
                PathBuf::from("/m"),
                None,
            )
        });
        handle.render()
    }

    #[tokio::test]
    async fn every_shadow_series_is_rendered_at_zero_once_a_shadow_is_set() {
        use crate::services::lyrics::shadow::{Outcome, SHADOW_TOTAL};

        let body = rendered_after_start(Some("http://127.0.0.1:9".into()));
        let series = shadow_series(&body);
        assert_eq!(
            series.len(),
            Outcome::ALL.len() * Source::ALL.len(),
            "{series:?}"
        );
        for source in Source::ALL {
            for outcome in Outcome::ALL {
                let line = format!(
                    "{SHADOW_TOTAL}{{outcome=\"{}\",path=\"{}\"}} 0",
                    outcome.label(),
                    source.label()
                );
                assert!(series.contains(&line.as_str()), "{line} not in {series:?}");
            }
        }
    }

    #[tokio::test]
    async fn no_shadow_series_is_rendered_without_a_shadow() {
        let body = rendered_after_start(None);
        assert_eq!(shadow_series(&body), Vec::<&str>::new());
    }

    #[tokio::test]
    async fn sung_subtitle_lines_are_shadowed_too_after_the_answer_is_stored() {
        use crate::services::lyrics::shadow::tests::{body, by_path, fake};
        use crate::services::lyrics::shadow::SHADOW_VERSION;
        use metrics_util::debugging::DebuggingRecorder;
        use tokio::sync::oneshot;

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let stamp = |at, start_ms| WordStamp { at, start_ms };
        let primary = Aligned {
            lines: vec![vec![stamp(0, 1200), stamp(4, 1900)]],
            offset_ms: 0,
            scores: vec![Some(610)],
            mismatch: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let file = media_root.join("episode.mkv");
        std::fs::write(&file, b"x").unwrap();
        let (primary_base, primary_got) = fake(200, body(&primary, 4), None).await;
        let (release, hold) = oneshot::channel();
        let (shadow_base, shadow_got) = fake(200, body(&primary, SHADOW_VERSION), Some(hold)).await;
        let cache = AlignCache::new(None);
        let (tx, _rx) = mpsc::channel(1);
        let aligner = Aligner {
            base: primary_base,
            shadow: Some(Shadow::new(crate::http_client::client(), &shadow_base)),
            ..test_aligner(media_root, cache.clone(), tx)
        };
        let item = MediaItem {
            kind: pharos_core::MediaKind::Episode,
            ..sample_item(file)
        };
        let lines = vec![(1000, 2500, "Run away".to_owned())];

        // The shadow holds its answer back, and sing still answers.
        let sung = tokio::time::timeout(Duration::from_secs(5), aligner.sing(&item, &lines))
            .await
            .expect("sing waits for no shadow")
            .unwrap();
        assert_eq!(sung, primary);
        assert_eq!(
            shadow_got.await.unwrap(),
            primary_got.await.unwrap(),
            "the shadow is sent the primary's request"
        );

        release.send(()).unwrap();
        let seen = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let seen = by_path(&snapshotter);
                if !seen.is_empty() {
                    break seen;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(seen, vec![("lines".into(), "match".into(), 1)]);
    }

    #[test]
    fn words_for_returns_unavailable_for_plain_lyrics() {
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let song_path = media_root.join("song.mp3");
        std::fs::write(&song_path, b"audio").unwrap();

        let (tx, _rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root, AlignCache::new(None), tx);
        let item = sample_item(song_path);

        let plain = Lyrics::from_lines(
            vec![
                LyricLine {
                    start_ms: None,
                    text: "First line".into(),
                    words: Vec::new(),
                },
                LyricLine {
                    start_ms: Some(2000),
                    text: "Second line".into(),
                    words: Vec::new(),
                },
            ],
            Origin::SidecarText,
        )
        .unwrap();

        assert_eq!(aligner.words_for(&item, &plain), Lookup::Unavailable);
    }

    #[test]
    fn words_for_returns_unavailable_when_all_lines_have_words() {
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let song_path = media_root.join("song.mp3");
        std::fs::write(&song_path, b"audio").unwrap();

        let (tx, _rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root, AlignCache::new(None), tx);
        let item = sample_item(song_path);

        let with_words = Lyrics::from_lines(
            vec![
                LyricLine {
                    start_ms: Some(1000),
                    text: "First line".into(),
                    words: vec![WordStamp {
                        at: 0,
                        start_ms: 1000,
                    }],
                },
                LyricLine {
                    start_ms: Some(2000),
                    text: "Second line".into(),
                    words: vec![WordStamp {
                        at: 0,
                        start_ms: 2000,
                    }],
                },
            ],
            Origin::SidecarLrc,
        )
        .unwrap();

        assert_eq!(aligner.words_for(&item, &with_words), Lookup::Unavailable);
    }

    #[test]
    fn words_for_returns_unavailable_for_path_outside_root() {
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let song_path = outside_dir.join("song.mp3");
        std::fs::write(&song_path, b"audio").unwrap();

        let (tx, _rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root, AlignCache::new(None), tx);
        let item = sample_item(song_path);

        let lyrics = Lyrics::from_lines(
            vec![LyricLine {
                start_ms: Some(1000),
                text: "First line".into(),
                words: Vec::new(),
            }],
            Origin::SidecarLrc,
        )
        .unwrap();

        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Unavailable);
    }

    #[test]
    fn words_for_pending_lifecycle_and_cache_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let song_path = media_root.join("song.mp3");
        std::fs::write(&song_path, b"audio").unwrap();

        let (tx, mut rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root, AlignCache::new(None), tx);
        let item = sample_item(song_path);

        let lyrics = Lyrics::from_lines(
            vec![
                LyricLine {
                    start_ms: Some(1000),
                    text: "First line".into(),
                    words: Vec::new(),
                },
                LyricLine {
                    start_ms: Some(3000),
                    text: "Second line".into(),
                    words: Vec::new(),
                },
            ],
            Origin::SidecarLrc,
        )
        .unwrap();

        // 1. First call: Pending, job enqueued.
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));
        let job = rx.try_recv().expect("job received");
        assert_eq!(job.id, item.id);
        assert_eq!(job.path, "song.mp3");
        assert_eq!(job.lines.len(), 2);
        assert_eq!(job.lines[0], (1000, 3000, "First line".into()));
        assert_eq!(job.lines[1], (3000, 8000, "Second line".into()));

        // 2. Second call while pending: still Pending, no second job enqueued.
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));
        assert!(rx.try_recv().is_err());

        // 3. Write cache entry for the key.
        let stamps = vec![
            vec![WordStamp {
                at: 0,
                start_ms: 1000,
            }],
            vec![WordStamp {
                at: 0,
                start_ms: 3000,
            }],
        ];
        let aligned = Aligned {
            lines: stamps,
            offset_ms: 0,
            scores: Vec::new(),
            mismatch: None,
        };
        aligner.cache.put(item.id, job.key.clone(), aligned.clone());

        // 4. Ready returned once cache is written.
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Ready(aligned));

        // Remove from pending as background task would do.
        aligner.pending.lock().unwrap().remove(&item.id);

        // 5. Changed line text yields a different key, triggering Pending again.
        let mut changed_lyrics = lyrics;
        changed_lyrics.lines[0].text = "Changed line".into();
        assert_eq!(
            aligner.words_for(&item, &changed_lyrics),
            Lookup::Pending(None)
        );
        let job2 = rx.try_recv().expect("second job received");
        assert_ne!(job.key, job2.key);
        assert_eq!(job2.lines[0].2, "Changed line");
    }

    #[test]
    fn a_pending_song_is_told_how_long_the_queue_ahead_of_it_will_take() {
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let song_path = media_root.join("song.mp3");
        std::fs::write(&song_path, b"audio").unwrap();
        let (tx, _rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root, AlignCache::new(None), tx);
        {
            // Learned: 500 ms of work per second of audio.
            let mut eta = aligner.eta_lock();
            eta.enqueue(1, 10_000);
            eta.start(1, 0);
            eta.finish(1, 5_000, 10_000);
        }
        let mut item = sample_item(song_path);
        item.probe.duration_ms = Some(20_000);
        let lyrics = Lyrics::from_lines(
            vec![LyricLine {
                start_ms: Some(1000),
                text: "Line one".into(),
                words: Vec::new(),
            }],
            Origin::SidecarLrc,
        )
        .unwrap();

        assert_eq!(
            aligner.words_for(&item, &lyrics),
            Lookup::Pending(Some(10_000))
        );
        assert_eq!(
            aligner.words_for(&item, &lyrics),
            Lookup::Pending(Some(10_000)),
            "asked again while queued"
        );
    }

    fn eta_errors(
        snapshotter: &metrics_util::debugging::Snapshotter,
    ) -> Vec<(String, String, f64)> {
        use metrics_util::debugging::DebugValue;
        let label = |k: &metrics_util::CompositeKey, name: &str| {
            k.key()
                .labels()
                .find(|l| l.key() == name)
                .map(|l| l.value().to_owned())
                .unwrap_or_default()
        };
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(k, ..)| k.key().name() == ETA_ERROR_SECONDS)
            .flat_map(|(k, _, _, v)| match v {
                DebugValue::Histogram(values) => values
                    .into_iter()
                    .map(|x| (label(&k, "direction"), label(&k, "outcome"), x.into_inner()))
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect()
    }

    #[derive(Clone, Default)]
    struct LogBuf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> LogBuf {
            self.clone()
        }
    }

    /// Captures this thread's log lines until the guard drops.
    fn capture_logs() -> (LogBuf, LogGuard) {
        let buf = LogBuf::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let guard = LogGuard {
            _capture: tracing::subscriber::set_default(sub),
            _second: tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
        };
        (buf.clone(), guard)
    }

    /// Keeps the capture subscriber the thread's default, and an inert second
    /// dispatcher alive beside it. With only one live dispatcher, tracing-core
    /// takes a newly registered callsite's interest from the registering
    /// thread's default alone, so a test thread with no subscriber caches
    /// "never" for every thread. With two, registration asks every live
    /// dispatcher, the capture subscriber included.
    struct LogGuard {
        _capture: tracing::subscriber::DefaultGuard,
        _second: tracing::Dispatch,
    }

    /// Recompute every registered callsite's interest now that this thread's
    /// capture subscriber is a dispatcher. A callsite registered before
    /// [`capture_logs`], by a test thread with no subscriber, cached "never",
    /// so the line under test was dropped (2 in 10 plain `cargo test` runs).
    /// Call it right before the code under test, so any registration that
    /// raced `capture_logs` is finished and gets redone with ours.
    fn hear_logs() {
        tracing::callsite::rebuild_interest_cache();
    }

    /// The captured line holding `message`, which must carry both ETA fields.
    fn eta_line(buf: &LogBuf, message: &str) -> String {
        let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let line = log
            .lines()
            .find(|l| l.contains(message))
            .unwrap_or_else(|| panic!("no {message:?} line in {log}"))
            .to_owned();
        assert!(line.contains("eta.predicted_ms=2000"), "{line}");
        assert!(line.contains("eta.actual_ms="), "{line}");
        line
    }

    /// ODD: the estimate's error is on /metrics and in the log line. Disarm
    /// check: with the `histogram!` call in `Job::observe_eta`, or the eta
    /// fields of "lyrics: aligned", commented out, this fails.
    #[tokio::test]
    async fn a_finished_job_reports_how_far_off_its_estimate_was() {
        use crate::services::lyrics::shadow::tests::{body, fake};
        use metrics_util::debugging::DebuggingRecorder;

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (logs, _log_guard) = capture_logs();
        let answer = Aligned {
            lines: vec![vec![WordStamp {
                at: 0,
                start_ms: 1000,
            }]],
            offset_ms: 0,
            scores: vec![None],
            mismatch: None,
        };
        let (base, _got) = fake(200, body(&answer, 2), None).await;
        let (tx, _rx) = mpsc::channel(1);
        let aligner = Aligner {
            base,
            ..test_aligner(PathBuf::from("/m"), AlignCache::new(None), tx)
        };
        let job = Job {
            id: 42,
            path: "a/song.flac".into(),
            lines: vec![(1000, 2000, "Line one".into())],
            key: "k".into(),
            replaces: Some(OLDEST_SERVED_GENERATION),
            duration_ms: 10_000,
            // Queued 5 s ago with 2 s predicted: about 3 s late.
            queued_at: Instant::now().checked_sub(Duration::from_secs(5)).unwrap(),
            predicted_ms: Some(2_000),
        };
        hear_logs();
        aligner.process_job(&job).await.unwrap();

        let seen = eta_errors(&snapshotter);
        assert_eq!(seen.len(), 1, "{seen:?}");
        let (direction, outcome, seconds) = &seen[0];
        assert_eq!((direction.as_str(), outcome.as_str()), ("late", "aligned"));
        assert!((3.0..4.0).contains(seconds), "{seconds}");
        let line = eta_line(&logs, "lyrics: aligned");
        // The generation that replaced another's words, and which (ADR-0147).
        assert!(
            line.contains(&format!("generation={ALIGN_GENERATION}")),
            "{line}"
        );
        assert!(
            line.contains(&format!("replaces={OLDEST_SERVED_GENERATION}")),
            "{line}"
        );
    }

    /// ODD (spec 040 FR-022): the time a job waited before it was sent is on
    /// /metrics. Disarm check: with the `histogram!` call at the top of
    /// `process_job` commented out, this fails.
    #[tokio::test]
    async fn a_sent_job_reports_how_long_it_waited() {
        use crate::services::lyrics::shadow::tests::{body, fake};
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let answer = Aligned {
            lines: vec![vec![WordStamp {
                at: 0,
                start_ms: 1000,
            }]],
            offset_ms: 0,
            scores: vec![None],
            mismatch: None,
        };
        let (base, _got) = fake(200, body(&answer, 2), None).await;
        let (tx, _rx) = mpsc::channel(1);
        let aligner = Aligner {
            base,
            ..test_aligner(PathBuf::from("/m"), AlignCache::new(None), tx)
        };
        let job = Job {
            id: 7,
            path: "a/song.flac".into(),
            lines: vec![(1000, 2000, "Line one".into())],
            key: "k".into(),
            replaces: None,
            duration_ms: 10_000,
            queued_at: Instant::now().checked_sub(Duration::from_secs(3)).unwrap(),
            predicted_ms: None,
        };
        aligner.process_job(&job).await.unwrap();

        let waits: Vec<f64> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(k, ..)| k.key().name() == WAIT_SECONDS)
            .flat_map(|(.., v)| match v {
                DebugValue::Histogram(h) => h.into_iter().map(|x| x.into_inner()).collect(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!((3.0..4.0).contains(&waits[0]), "{waits:?}");
    }

    /// ODD symmetry: a failed job reports its estimate's error under
    /// `outcome="failed"` and logs both ETA fields. Disarm check: with the
    /// eta fields of "lyrics: alignment failed" commented out, this fails.
    #[test]
    fn a_failed_job_reports_how_far_off_its_estimate_was() {
        use metrics_util::debugging::DebuggingRecorder;

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (logs, _log_guard) = capture_logs();
        let (tx, _rx) = mpsc::channel(1);
        let aligner = test_aligner(PathBuf::from("/m"), AlignCache::new(None), tx);
        let job = Job {
            id: 42,
            path: "a/song.flac".into(),
            lines: Vec::new(),
            key: "k".into(),
            replaces: Some(OLDEST_SERVED_GENERATION),
            duration_ms: 10_000,
            // Queued just now with 2 s predicted: about 2 s early.
            queued_at: Instant::now(),
            predicted_ms: Some(2_000),
        };
        hear_logs();
        aligner.job_failed(&job, "aligner said no");

        let seen = eta_errors(&snapshotter);
        assert_eq!(seen.len(), 1, "{seen:?}");
        let (direction, outcome, seconds) = &seen[0];
        assert_eq!((direction.as_str(), outcome.as_str()), ("early", "failed"));
        assert!((1.0..=2.0).contains(seconds), "{seconds}");
        let line = eta_line(&logs, "lyrics: alignment failed");
        assert!(line.contains("aligner said no"), "{line}");
        assert!(
            line.contains(&format!("generation={ALIGN_GENERATION}")),
            "{line}"
        );
        assert!(
            line.contains(&format!("replaces={OLDEST_SERVED_GENERATION}")),
            "{line}"
        );
        assert!(aligner.failed.lock().unwrap().contains_key(&42));
    }

    #[test]
    fn a_job_with_no_estimate_reports_no_error() {
        use metrics_util::debugging::DebuggingRecorder;
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let job = Job {
            id: 1,
            path: "a/song.flac".into(),
            lines: Vec::new(),
            key: "k".into(),
            replaces: None,
            duration_ms: 0,
            queued_at: Instant::now(),
            predicted_ms: None,
        };
        let (predicted, _) = metrics::with_local_recorder(&recorder, || job.observe_eta("failed"));
        assert_eq!(predicted, None);
        assert!(eta_errors(&snapshotter).is_empty());
    }

    #[test]
    fn a_failed_song_is_left_alone_until_the_retry_time() {
        let dir = tempfile::tempdir().unwrap();
        let song_path = dir.path().join("song.mp3");
        std::fs::write(&song_path, b"audio").unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        let aligner = test_aligner(dir.path().to_path_buf(), AlignCache::new(None), tx);
        let item = sample_item(song_path);
        let lyrics = Lyrics::from_lines(
            vec![LyricLine {
                start_ms: Some(1000),
                text: "One line".into(),
                words: Vec::new(),
            }],
            Origin::SidecarLrc,
        )
        .unwrap();
        // As the worker leaves a song whose job failed.
        let later = std::time::Instant::now() + RETRY_AFTER;
        aligner.failed.lock().unwrap().insert(item.id, later);
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Unavailable);
        assert!(rx.try_recv().is_err());
        // Once the time has passed it is asked again.
        let past = std::time::Instant::now();
        aligner.failed.lock().unwrap().insert(item.id, past);
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn more_lines_than_the_aligner_takes_are_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let song_path = dir.path().join("song.mp3");
        std::fs::write(&song_path, b"audio").unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        let aligner = test_aligner(dir.path().to_path_buf(), AlignCache::new(None), tx);
        let item = sample_item(song_path);
        let lines = (0..=MAX_LINES as u64)
            .map(|i| LyricLine {
                start_ms: Some(i * 1000),
                text: "La".into(),
                words: Vec::new(),
            })
            .collect();
        let lyrics = Lyrics::from_lines(lines, Origin::SidecarLrc).unwrap();
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Unavailable);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn cache_round_trip_and_damaged_file() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("align_cache");
        let cache = AlignCache::new(Some(cache_dir.clone()));

        let stamps = vec![
            vec![WordStamp {
                at: 0,
                start_ms: 500,
            }],
            vec![WordStamp {
                at: 3,
                start_ms: 1500,
            }],
        ];

        let aligned = Aligned {
            lines: stamps,
            offset_ms: -3_700,
            scores: vec![Some(712), None],
            mismatch: None,
        };
        assert_eq!(cache.get(10, "key_a"), None);
        cache.put(10, "key_a".into(), aligned.clone());
        assert_eq!(cache.get(10, "key_a"), Some(aligned));
        assert_eq!(cache.get(10, "key_b"), None);
        assert_eq!(cache.get(11, "key_a"), None);

        // Damaged file yields a miss rather than panicking.
        let file_path = cache_dir.join("10.words.json");
        std::fs::write(&file_path, b"corrupted json").unwrap();
        assert_eq!(cache.get(10, "key_a"), None);
    }

    /// Spec 040: probe scores are asked every time, never cached, and the
    /// queue and health reads the check waits on.
    #[tokio::test]
    async fn score_asks_every_time_and_reports_busy_and_health() {
        let (base, hits, bodies) = recording_service(
            r#"{"offset_ms": 120, "aligner_version": 5, "lines": [{"words": [], "score": 0.9}]}"#,
        )
        .await;
        let dir = tempfile::TempDir::new().unwrap();
        let aligner = Aligner::for_tests(base, dir.path().to_path_buf());
        let video = dir.path().join("film.mkv");
        let lines = [(1_000, 3_000, "a line of speech".to_owned())];
        for stream in [Some(2), None] {
            let got = aligner.score(&video, &lines, stream).await.unwrap();
            assert_eq!((got.offset_ms, got.scores.clone()), (120, vec![Some(900)]));
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        // FR-002a/b: scores only, from the named stream; no stream named
        // leaves the field out rather than sending null.
        let sent: Vec<serde_json::Value> = bodies
            .lock()
            .unwrap()
            .iter()
            .map(|b| serde_json::from_str(b).unwrap())
            .collect();
        assert_eq!(sent[0]["stages"], serde_json::json!(false));
        assert_eq!(sent[0]["audio_stream"], serde_json::json!(2));
        assert_eq!(sent[1]["stages"], serde_json::json!(false));
        assert!(sent[1].get("audio_stream").is_none(), "{}", sent[1]);
        let outside = aligner
            .score(std::path::Path::new("/elsewhere/x.mkv"), &lines, None)
            .await;
        assert!(outside
            .unwrap_err()
            .contains("outside the aligner's media root"));
        assert!(aligner.healthy().await);
        assert!(!aligner.karaoke_busy());
        aligner.pending.lock().unwrap().insert(7);
        assert!(aligner.karaoke_busy());
        let down = Aligner::for_tests("http://127.0.0.1:9".into(), dir.path().to_path_buf());
        assert!(!down.healthy().await);
    }

    /// Answers every request with `body`, counting them.
    async fn fake_service(body: &'static str) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let (base, hits, _) = recording_service(body).await;
        (base, hits)
    }

    /// As [`fake_service`], keeping each request's body too.
    async fn recording_service(
        body: &'static str,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<Mutex<Vec<String>>>,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&bodies);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = vec![0u8; 64 * 1024];
                let mut got = Vec::new();
                // Headers, then as much body as Content-Length says.
                loop {
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got);
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if got.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&got);
                if let Some(end) = text.find("\r\n\r\n") {
                    kept.lock().unwrap().push(text[end + 4..].to_owned());
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        (base, hits, bodies)
    }

    #[tokio::test]
    async fn sung_subtitle_lines_are_asked_for_once_then_read_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let file = media_root.join("episode.mkv");
        std::fs::write(&file, b"x").unwrap();
        let (base, hits) = fake_service(
            r#"{"offset_ms": 0, "aligner_version": 4, "lines": [
                {"words": [{"at": 0, "start_ms": 1200}, {"at": 8, "start_ms": 1900}], "score": 0.61}
            ]}"#,
        )
        .await;
        let (tx, _rx) = mpsc::channel(1);
        let mut aligner = test_aligner(media_root, AlignCache::new(None), tx);
        aligner.base = base;
        let item = MediaItem {
            kind: pharos_core::MediaKind::Episode,
            ..sample_item(file)
        };
        let lines = vec![(1000, 2500, "Run away".to_owned())];

        let first = aligner.sing(&item, &lines).await.unwrap();
        assert_eq!(first.scores, [Some(610)]);
        assert_eq!(
            first.lines[0][1],
            WordStamp {
                at: 8,
                start_ms: 1900
            }
        );
        assert_eq!(aligner.sing(&item, &lines).await.unwrap(), first);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let outside = MediaItem {
            path: PathBuf::from("/elsewhere/x.mkv"),
            ..item.clone()
        };
        assert!(aligner.sing(&outside, &lines).await.is_err());
        assert!(aligner.sing(&item, &[]).await.is_err());
    }

    #[tokio::test]
    async fn an_unscored_cached_answer_is_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let file = media_root.join("episode.mkv");
        std::fs::write(&file, b"x").unwrap();
        let (base, hits) = fake_service(
            r#"{"offset_ms": 0, "aligner_version": 3, "lines": [
                {"words": [{"at": 0, "start_ms": 1200}, {"at": 8, "start_ms": 1900}]}
            ]}"#,
        )
        .await;
        let (tx, _rx) = mpsc::channel(1);
        let mut aligner = test_aligner(media_root, AlignCache::new(None), tx);
        aligner.base = base;
        let item = MediaItem {
            kind: pharos_core::MediaKind::Episode,
            ..sample_item(file)
        };
        let lines = vec![(1000, 2500, "Run away".to_owned())];
        assert_eq!(aligner.sing(&item, &lines).await.unwrap().scores, [None]);
        aligner.sing(&item, &lines).await.unwrap();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn line_scores_are_read_in_thousandths_and_absent_from_an_older_aligner() {
        let answer = r#"{"offset_ms": 0, "aligner_version": 4, "lines": [
            {"words": [{"at": 0, "start_ms": 10}, {"at": 3, "start_ms": 90}], "score": 0.4567},
            {"words": [], "score": null}
        ]}"#;
        assert_eq!(parse_answer(answer, 2).unwrap().scores, [Some(457), None]);
        let older = r#"{"offset_ms": 0, "aligner_version": 2, "lines": [{"words": []}]}"#;
        assert_eq!(parse_answer(older, 1).unwrap().scores, [None]);
    }

    #[test]
    fn parse_answer_validates_and_rejects_line_count_mismatch() {
        let valid_json = r#"{
            "offset_ms": 0,
            "aligner_version": 2,
            "lines": [
                {
                    "words": [
                        { "at": 0, "start_ms": 1000 },
                        { "at": 5, "start_ms": 1500 }
                    ]
                },
                {
                    "words": []
                }
            ]
        }"#;

        let parsed = parse_answer(valid_json, 2).expect("parses correctly").lines;
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].len(), 2);
        assert_eq!(
            parsed[0][0],
            WordStamp {
                at: 0,
                start_ms: 1000
            }
        );
        assert_eq!(
            parsed[0][1],
            WordStamp {
                at: 5,
                start_ms: 1500
            }
        );
        assert!(parsed[1].is_empty());

        // Line count mismatch rejected.
        assert_eq!(
            parse_answer(valid_json, 1),
            Err("invalid aligner response: 2 lines for 1 asked".into())
        );
        assert!(parse_answer(valid_json, 3).is_err());

        // Malformed JSON rejected.
        assert!(parse_answer("not json", 2).is_err());
    }
    #[test]
    fn the_aligner_s_offset_is_read_and_moves_line_starts_but_never_below_zero() {
        let body = r#"{"lines": [{"words": []}], "offset_ms": 3700, "aligner_version": 2}"#;
        let late = parse_answer(body, 1).expect("parses");
        assert_eq!(late.offset_ms, 3_700);
        assert_eq!(late.shift(37_420), 41_120);
        let early = Aligned {
            lines: Vec::new(),
            offset_ms: -2_500,
            scores: Vec::new(),
            mismatch: None,
        };
        assert_eq!(early.shift(10_000), 7_500);
        assert_eq!(early.shift(1_000), 0);
    }

    #[test]
    fn an_answer_from_an_aligner_without_the_offset_search_is_not_kept() {
        let old = r#"{"lines": [{"words": [{"at": 0, "start_ms": 5}]}], "aligner_version": 2}"#;
        let err = parse_answer(old, 1).expect_err("no offset_ms");
        assert!(err.contains("missing field `offset_ms`"), "{err}");
    }

    #[test]
    fn an_answer_from_an_aligner_with_the_narrow_window_is_not_kept() {
        let unnamed = r#"{"lines": [{"words": []}], "offset_ms": 0}"#;
        let err = parse_answer(unnamed, 1).expect_err("no aligner_version");
        assert!(err.contains("missing field `aligner_version`"), "{err}");
        let older = r#"{"lines": [{"words": []}], "offset_ms": 0, "aligner_version": 1}"#;
        assert_eq!(
            parse_answer(older, 1).map(|a| a.offset_ms),
            Err("aligner_version 1 is older than 2".into())
        );
    }

    #[test]
    fn a_words_cache_entry_from_before_the_offset_reads_as_no_offset() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("7.words.json"),
            r#"{"key":"k","lines":[[{"at":0,"start_ms":5}]]}"#,
        )
        .unwrap();
        let cache = AlignCache::new(Some(dir.path().to_path_buf()));
        assert_eq!(cache.get(7, "k").map(|a| a.offset_ms), Some(0));
    }

    /// A streaming aligner on an ephemeral port: it answers each request
    /// with `events` as NDJSON chunks, holding back everything after the
    /// first `hold` until `gate` fires.
    async fn fake_stream(
        events: Vec<String>,
        hold: usize,
        gate: tokio::sync::oneshot::Receiver<()>,
        newline: bool,
    ) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 64 * 1024];
            let mut got = Vec::new();
            loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got);
                if let Some(end) = text.find("\r\n\r\n") {
                    let len = text
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if got.len() >= end + 4 + len {
                        assert!(
                            text.to_ascii_lowercase()
                                .contains("accept: application/x-ndjson"),
                            "{text}"
                        );
                        break;
                    }
                }
            }
            let head = "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
            sock.write_all(head.as_bytes()).await.unwrap();
            let end = if newline { "\n" } else { "" };
            let chunk = |e: &str| format!("{:x}\r\n{e}{end}\r\n", e.len() + end.len());
            for e in &events[..hold] {
                sock.write_all(chunk(e).as_bytes()).await.unwrap();
            }
            sock.flush().await.unwrap();
            let _ = gate.await;
            for e in &events[hold..] {
                sock.write_all(chunk(e).as_bytes()).await.unwrap();
            }
            let _ = sock.write_all(b"0\r\n\r\n").await;
        });
        base
    }

    fn two_line_job() -> Job {
        Job {
            id: 7,
            path: "a/song.flac".into(),
            lines: vec![
                (1000, 2000, "Line one".into()),
                (3000, 4000, "Line two".into()),
            ],
            key: "k".into(),
            replaces: None,
            duration_ms: 10_000,
            queued_at: Instant::now(),
            predicted_ms: Some(2_000),
        }
    }

    const DONE: &str = r#"{"event":"done","lines":[{"words":[{"at":0,"start_ms":1100}],"score":0.9},{"words":[{"at":0,"start_ms":3100}],"score":0.8}],"offset_ms":100,"aligner_version":5}"#;

    /// ADR-0121, V1297: each line a streaming aligner times is shown while
    /// the song is still in flight, and only the whole answer is stored.
    /// ODD: the job's log line says how many lines streamed and when the
    /// first came. Disarm check: with the `Event::Line` arm of
    /// `Aligner::event` emptied, or `lines_streamed` dropped from "lyrics:
    /// aligned", this fails.
    #[tokio::test]
    async fn a_streamed_song_shows_each_line_as_it_comes_and_stores_only_the_whole_answer() {
        let (logs, _log_guard) = capture_logs();
        let events = vec![
            r#"{"event":"offset","offset_ms":100,"aligner_version":5,"lines":2}"#.to_owned(),
            r#"{"event":"line","index":0,"words":[{"at":0,"start_ms":1100}],"score":0.9}"#
                .to_owned(),
            r#"{"event":"progress_from_a_newer_aligner"}"#.to_owned(),
            r#"{"event":"line","index":1,"words":[{"at":0,"start_ms":3100}],"score":0.8}"#
                .to_owned(),
            DONE.to_owned(),
        ];
        let (open, gate) = tokio::sync::oneshot::channel();
        let base = fake_stream(events, 3, gate, true).await;
        let (tx, _rx) = mpsc::channel(1);
        let aligner = Arc::new(Aligner {
            base,
            ..test_aligner(PathBuf::from("/m"), AlignCache::new(None), tx)
        });
        let job = two_line_job();
        hear_logs();
        let running = {
            let aligner = Arc::clone(&aligner);
            tokio::spawn(async move { aligner.process_job(&two_line_job()).await })
        };

        let mut partial = None;
        for _ in 0..200 {
            partial = aligner.partial_for(job.id, &job.key);
            if partial.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let partial = partial.expect("the first line is shown before the song is done");
        assert_eq!(partial.offset_ms, 100);
        assert_eq!(
            partial.lines,
            vec![
                vec![WordStamp {
                    at: 0,
                    start_ms: 1100
                }],
                vec![]
            ]
        );
        assert!(
            aligner.cache.get(job.id, "k").is_none(),
            "stored before done"
        );

        open.send(()).unwrap();
        running.await.unwrap().unwrap();
        let stored = aligner.cache.get(job.id, "k").expect("stored when done");
        assert_eq!(stored.lines.len(), 2);
        assert_eq!(stored.scores, vec![Some(900), Some(800)]);
        let line = eta_line(&logs, "lyrics: aligned");
        assert!(line.contains("lines_streamed=2"), "{line}");
        assert!(line.contains("first_line_ms="), "{line}");
    }

    /// ADR-0124: aligner 6 streams today's lines, then sends a line again
    /// once the recogniser has placed it, with an additive `placement`.
    /// The later report replaces the earlier one in what the player shows,
    /// and the whole answer, `placement` and all, is what is stored.
    /// Disarm check: with `Event::Line` keeping a slot's first words, the
    /// partial never shows the corrected line and this fails.
    #[tokio::test]
    async fn a_line_sent_again_replaces_what_was_shown_and_placement_is_accepted() {
        let events = vec![
            r#"{"event":"offset","offset_ms":100,"aligner_version":6,"lines":2}"#.to_owned(),
            r#"{"event":"line","index":0,"words":[{"at":0,"start_ms":1100}],"score":0.9}"#
                .to_owned(),
            r#"{"event":"line","index":1,"words":[{"at":0,"start_ms":3100}],"score":0.8}"#
                .to_owned(),
            r#"{"event":"line","index":0,"words":[{"at":0,"start_ms":1500}],"score":0.95,"placement":"refined"}"#
                .to_owned(),
            r#"{"event":"done","lines":[{"words":[{"at":0,"start_ms":1500}],"score":0.95,"placement":"refined"},{"words":[{"at":0,"start_ms":3100}],"score":0.8,"placement":"kept"}],"offset_ms":100,"aligner_version":6}"#
                .to_owned(),
        ];
        let (open, gate) = tokio::sync::oneshot::channel();
        let base = fake_stream(events, 4, gate, true).await;
        let (tx, _rx) = mpsc::channel(1);
        let aligner = Arc::new(Aligner {
            base,
            ..test_aligner(PathBuf::from("/m"), AlignCache::new(None), tx)
        });
        let job = two_line_job();
        let running = {
            let aligner = Arc::clone(&aligner);
            tokio::spawn(async move { aligner.process_job(&two_line_job()).await })
        };

        let corrected = vec![WordStamp {
            at: 0,
            start_ms: 1500,
        }];
        let mut shown = None;
        for _ in 0..200 {
            shown = aligner
                .partial_for(job.id, &job.key)
                .filter(|p| p.lines.first() == Some(&corrected));
            if shown.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let shown = shown.expect("the corrected line replaces the first report");
        assert_eq!(
            shown.lines[1],
            vec![WordStamp {
                at: 0,
                start_ms: 3100
            }]
        );

        open.send(()).unwrap();
        running.await.unwrap().unwrap();
        let stored = aligner.cache.get(job.id, "k").expect("stored when done");
        assert_eq!(stored.lines[0], corrected);
        assert_eq!(stored.scores, vec![Some(950), Some(800)]);
    }

    /// ADR-0121: a song that fails after some lines streamed fails the job
    /// with the aligner's status, and none of its lines are stored.
    #[tokio::test]
    async fn a_streamed_song_that_fails_part_way_stores_nothing() {
        let events = vec![
            r#"{"event":"offset","offset_ms":0,"aligner_version":5,"lines":2}"#.to_owned(),
            r#"{"event":"line","index":0,"words":[{"at":0,"start_ms":1000}],"score":0.9}"#
                .to_owned(),
            r#"{"event":"error","status":422,"error":"ffmpeg failed: bad frame"}"#.to_owned(),
        ];
        let (open, gate) = tokio::sync::oneshot::channel();
        open.send(()).unwrap();
        let base = fake_stream(events, 0, gate, true).await;
        let (tx, _rx) = mpsc::channel(1);
        let aligner = Aligner {
            base,
            ..test_aligner(PathBuf::from("/m"), AlignCache::new(None), tx)
        };
        let err = aligner.process_job(&two_line_job()).await.unwrap_err();
        assert_eq!(err, "status 422: ffmpeg failed: bad frame");
        assert!(aligner.cache.get(7, "k").is_none());
    }

    /// A stream cut before its `done` event fails the job instead of storing
    /// the lines that came.
    #[tokio::test]
    async fn a_stream_cut_before_its_answer_fails_the_job() {
        let events =
            vec![r#"{"event":"offset","offset_ms":0,"aligner_version":5,"lines":2}"#.to_owned()];
        let (open, gate) = tokio::sync::oneshot::channel();
        open.send(()).unwrap();
        let base = fake_stream(events, 0, gate, true).await;
        let (tx, _rx) = mpsc::channel(1);
        let aligner = Aligner {
            base,
            ..test_aligner(PathBuf::from("/m"), AlignCache::new(None), tx)
        };
        let err = aligner.process_job(&two_line_job()).await.unwrap_err();
        assert_eq!(err, "aligner stream ended before its answer");
        assert!(aligner.cache.get(7, "k").is_none());
    }

    /// V1297: a song in flight with lines timed for its current lyrics is
    /// looked up as `Partial`, and with none yet, or only lines timed for
    /// other lyrics, as `Pending`. Its words stream as they are timed,
    /// before the text check, and a mismatch found then unsyncs it (V1468).
    #[test]
    fn a_song_in_flight_is_partial_once_a_line_is_timed() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("song.flac");
        std::fs::write(&song, b"x").unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let aligner = test_aligner(dir.path().to_path_buf(), AlignCache::new(None), tx);
        let item = sample_item(song);
        let lyrics = Lyrics::from_lines(
            vec![
                LyricLine {
                    start_ms: Some(1000),
                    text: "Line one".into(),
                    words: vec![],
                },
                LyricLine {
                    start_ms: Some(3000),
                    text: "Line two".into(),
                    words: vec![],
                },
            ],
            Origin::SidecarLrc,
        )
        .unwrap();
        aligner.pending.lock().unwrap().insert(item.id);
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));
        // The key words_for asks under: each line ends where the next starts,
        // the last 5 s after its own start.
        let key = cache_key(
            &[],
            "song.flac",
            &item.path,
            &[
                (1000, 3000, "Line one".into()),
                (3000, 8000, "Line two".into()),
            ],
        );

        // Lines timed for other lyrics (an edited sidecar) are not shown.
        for event in [
            &br#"{"event":"offset","offset_ms":50,"aligner_version":5,"lines":2}"#[..],
            br#"{"event":"line","index":0,"words":[{"at":0,"start_ms":1050}],"score":null}"#,
        ] {
            aligner.event((item.id, "older lyrics"), event, 2).unwrap();
        }
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));

        aligner
            .event(
                (item.id, &key),
                br#"{"event":"offset","offset_ms":50,"aligner_version":5,"lines":2}"#,
                2,
            )
            .unwrap();
        // The offset alone shows nothing new: no line has words yet.
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));
        aligner
            .event(
                (item.id, &key),
                br#"{"event":"line","index":1,"words":[{"at":0,"start_ms":3050}],"score":null}"#,
                2,
            )
            .unwrap();
        let Lookup::Partial(None, partial) = aligner.words_for(&item, &lyrics) else {
            panic!("expected a partial answer");
        };
        assert_eq!(partial.offset_ms, 50);
        assert_eq!(
            partial.lines,
            vec![
                vec![],
                vec![WordStamp {
                    at: 0,
                    start_ms: 3050
                }]
            ]
        );
    }

    /// An aligner that streams an event longer than `MAX_EVENT_BYTES` fails
    /// the job, whether or not the event ends in a newline: without one the
    /// buffer would grow, and with one in the chunk that crosses the limit
    /// the event would otherwise be read whole.
    #[tokio::test]
    async fn an_event_too_long_for_one_line_fails_the_job() {
        for newline in [false, true] {
            let events = vec!["x".repeat(MAX_EVENT_BYTES + 1)];
            let (open, gate) = tokio::sync::oneshot::channel();
            open.send(()).unwrap();
            let base = fake_stream(events, 0, gate, newline).await;
            let (tx, _rx) = mpsc::channel(1);
            let aligner = Aligner {
                base,
                ..test_aligner(PathBuf::from("/m"), AlignCache::new(None), tx)
            };
            let err = aligner.process_job(&two_line_job()).await.unwrap_err();
            assert!(err.contains("event over"), "newline {newline}: {err}");
        }
    }

    /// The `answer` labels are a dashboard contract: one per variant, distinct.
    #[test]
    fn each_lookup_has_its_own_answer_label() {
        let aligned = Aligned {
            lines: Vec::new(),
            offset_ms: 0,
            scores: Vec::new(),
            mismatch: None,
        };
        let labels = [
            Lookup::Ready(aligned.clone()).label(),
            Lookup::Pending(None).label(),
            Lookup::Partial(None, aligned.clone()).label(),
            Lookup::Refreshing(None, aligned.clone()).label(),
            Lookup::Stale(aligned).label(),
            Lookup::Unavailable.label(),
            Lookup::Mismatch(Heard::default()).label(),
            Lookup::VerdictUnknown.label(),
        ];
        assert_eq!(
            labels,
            [
                "ready",
                "pending",
                "partial",
                "refreshing",
                "stale",
                "unavailable",
                "mismatch",
                "verdict_unknown"
            ]
        );
    }

    fn answer_with_check(fallback: &str) -> String {
        format!(
            r#"{{"offset_ms": 0, "aligner_version": 5, "lines": [{{"words": []}}],
            "check": {{"fallback": "{fallback}", "text_recall": 0.0812,
            "heard_words": 120, "heard": " the lanterns swing"}}}}"#
        )
    }

    /// B1479: the server reads pharos-align's `Fallback::LyricsMismatch`
    /// label by its string; renaming it there must fail here.
    #[test]
    fn a_lyrics_mismatch_answer_is_read_with_what_was_heard() {
        assert_eq!(LYRICS_MISMATCH, "lyrics_mismatch");
        let got = parse_answer(&answer_with_check("lyrics_mismatch"), 1).unwrap();
        assert_eq!(
            got.mismatch,
            Some(Heard {
                text_recall: Some(81),
                heard_words: 120,
                text: " the lanterns swing".into(),
            })
        );
        assert_eq!(got.mismatch.unwrap().recall(), Some(0.081));
    }

    #[test]
    fn another_fallback_or_no_check_is_no_mismatch() {
        let other = parse_answer(&answer_with_check("low_anchor_share"), 1).unwrap();
        assert_eq!(other.mismatch, None);
        let plain = r#"{"offset_ms": 0, "aligner_version": 5, "lines": [{"words": []}]}"#;
        assert_eq!(parse_answer(plain, 1).unwrap().mismatch, None);
    }

    #[test]
    fn a_mismatch_outlives_the_process_in_the_words_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AlignCache::new(Some(dir.path().to_path_buf()));
        let aligned = parse_answer(&answer_with_check("lyrics_mismatch"), 1).unwrap();
        cache.put(4, "k".into(), aligned.clone());
        // Kept without its timings, which are never served.
        let kept = Aligned {
            lines: Vec::new(),
            scores: Vec::new(),
            ..aligned
        };
        assert_eq!(cache.get(4, "k"), Some(kept));
        std::fs::write(
            dir.path().join("5.words.json"),
            r#"{"key":"k","lines":[[]]}"#,
        )
        .unwrap();
        assert_eq!(cache.get(5, "k").map(|a| a.mismatch), Some(None));
    }

    /// A verdict its file would not take is still answered after another
    /// lyric's words are written for the item, and is written once the
    /// file takes it.
    #[test]
    fn a_verdict_the_disk_refused_is_held_and_written_later() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("4.mismatches.json");
        std::fs::create_dir(&blocker).unwrap();
        let cache = AlignCache::new(Some(dir.path().to_path_buf()));
        let wrong = parse_answer(&answer_with_check("lyrics_mismatch"), 1).unwrap();
        let heard = wrong.mismatch.clone().unwrap();
        cache.put(4, "wrong".into(), wrong);
        let sung = Aligned {
            lines: vec![vec![WordStamp {
                at: 0,
                start_ms: 10,
            }]],
            ..Aligned::default()
        };
        cache.put(4, "sung".into(), sung.clone());
        assert_eq!(cache.get(4, "sung"), Some(sung.clone()));
        assert_eq!(
            cache.get(4, "wrong").and_then(|a| a.mismatch),
            Some(heard.clone())
        );
        let reopened = AlignCache::new(Some(dir.path().to_path_buf()));
        assert_eq!(reopened.get(4, "wrong"), None);

        std::fs::remove_dir(&blocker).unwrap();
        cache.put(4, "sung".into(), sung);
        let reopened = AlignCache::new(Some(dir.path().to_path_buf()));
        assert_eq!(
            reopened.get(4, "wrong").and_then(|a| a.mismatch),
            Some(heard)
        );
    }

    /// A rejected lyric's timings are not written to its words record, so a
    /// server from before verdicts, which reads the same key and ignores
    /// the verdict, finds no words to serve. Disarm check: with the lines
    /// written, the raw record holds them and this fails.
    #[test]
    fn a_mismatch_record_on_disk_keeps_no_timings() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AlignCache::new(Some(dir.path().to_path_buf()));
        let wrong = parse_answer(&answer_with_check("lyrics_mismatch"), 1).unwrap();
        assert!(!wrong.lines.is_empty());
        let heard = wrong.mismatch.clone().unwrap();
        cache.put(4, "wrong".into(), wrong);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("4.words.json")).unwrap())
                .unwrap();
        assert_eq!(raw["key"], "wrong");
        assert_eq!(raw["lines"], serde_json::json!([]));
        assert_eq!(raw["scores"], serde_json::json!([]));
        let got = cache.get(4, "wrong").unwrap();
        assert_eq!(got.mismatch, Some(heard));
        assert!(got.lines.is_empty());
    }

    /// A verdicts file that is there but cannot be read is not written over:
    /// a new verdict is held in memory and both are saved once it reads.
    /// Disarm check: with the unreadable file read as empty, the garbage is
    /// replaced and the first assertion fails.
    #[test]
    fn an_unreadable_verdicts_file_is_not_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("4.mismatches.json");
        let cache = AlignCache::new(Some(dir.path().to_path_buf()));
        let old = parse_answer(&answer_with_check("lyrics_mismatch"), 1).unwrap();
        let old_heard = old.mismatch.clone().unwrap();
        cache.put(4, "old".into(), old);
        let saved = std::fs::read(&path).unwrap();

        std::fs::write(&path, b"{ not json").unwrap();
        let new = parse_answer(&answer_with_check("lyrics_mismatch"), 1).unwrap();
        let new_heard = new.mismatch.clone().unwrap();
        cache.put(4, "new".into(), new);
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
        assert_eq!(
            cache.get(4, "new").and_then(|a| a.mismatch),
            Some(new_heard.clone())
        );

        std::fs::write(&path, saved).unwrap();
        cache.write_unsaved_verdicts(4);
        let reopened = AlignCache::new(Some(dir.path().to_path_buf()));
        assert_eq!(
            reopened.get(4, "old").and_then(|a| a.mismatch),
            Some(old_heard)
        );
        assert_eq!(
            reopened.get(4, "new").and_then(|a| a.mismatch),
            Some(new_heard)
        );
    }

    /// V1468: a lyric found not what was sung stays so after another lyric
    /// is aligned for the same item, on disk and in memory.
    #[test]
    fn a_mismatch_outlives_another_lyric_aligned_for_the_item() {
        let dir = tempfile::tempdir().unwrap();
        for cache in [
            AlignCache::new(Some(dir.path().to_path_buf())),
            AlignCache::new(None),
        ] {
            let wrong = parse_answer(&answer_with_check("lyrics_mismatch"), 1).unwrap();
            let heard = wrong.mismatch.clone().unwrap();
            cache.put(4, "wrong".into(), wrong);
            let sung = Aligned {
                lines: vec![vec![WordStamp {
                    at: 0,
                    start_ms: 10,
                }]],
                ..Aligned::default()
            };
            cache.put(4, "sung".into(), sung.clone());
            assert_eq!(cache.get(4, "sung"), Some(sung));
            assert_eq!(cache.get(4, "wrong").and_then(|a| a.mismatch), Some(heard));
            assert_eq!(cache.get(5, "wrong"), None);
        }
    }

    /// V1468: a lyric found not to be what was sung is still a mismatch
    /// once every line is word-timed (a sidecar given its own words), as
    /// its text and line times are unchanged; a fully word-timed lyric with
    /// no verdict is still never queued. Disarm check: with `keyed`
    /// refusing lyrics that are not `alignable`, this fails.
    #[test]
    fn a_mismatch_holds_once_the_lyric_is_word_timed_and_none_is_queued() {
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let song_path = media_root.join("song.mp3");
        std::fs::write(&song_path, b"audio").unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root, AlignCache::new(None), tx);
        let item = sample_item(song_path);
        let line = |text: &str, start_ms| LyricLine {
            start_ms: Some(start_ms),
            text: text.into(),
            words: Vec::new(),
        };
        let lyrics =
            Lyrics::from_lines(vec![line("grey gulls wheel", 1000)], Origin::SidecarLrc).unwrap();
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));
        let job = rx.try_recv().unwrap();
        aligner.pending.lock().unwrap().remove(&item.id);
        let aligned = parse_answer(&answer_with_check("lyrics_mismatch"), 1).unwrap();
        let heard = aligned.mismatch.clone().unwrap();
        aligner.cache.put(item.id, job.key, aligned);

        let mut word_timed = lyrics.clone();
        for l in &mut word_timed.lines {
            l.words = vec![WordStamp {
                at: 0,
                start_ms: l.start_ms.unwrap(),
            }];
        }
        assert!(!alignable(&word_timed));
        assert_eq!(
            aligner.words_for(&item, &word_timed),
            Lookup::Mismatch(heard.clone())
        );
        assert_eq!(aligner.mismatched(&item, &word_timed), Some(heard));

        let mut other = word_timed.clone();
        other.lines[0].text = "the lanterns swing".into();
        assert_eq!(aligner.words_for(&item, &other), Lookup::Unavailable);
        assert_eq!(aligner.mismatched(&item, &other), None);
        assert!(rx.try_recv().is_err(), "nothing queued");
    }

    /// A verdict the worker stores after `words_for` missed the cache, but
    /// before it took the `pending` lock, is still honoured: the song is
    /// not queued again. Disarm check: without the recheck under the lock,
    /// this queues a second job.
    #[test]
    fn a_verdict_stored_between_the_miss_and_the_queue_is_honoured() {
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let song_path = media_root.join("song.mp3");
        std::fs::write(&song_path, b"audio").unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root, AlignCache::new(None), tx);
        let item = sample_item(song_path);
        let lyrics = Lyrics::from_lines(
            vec![LyricLine {
                start_ms: Some(1000),
                text: "grey gulls wheel".into(),
                words: Vec::new(),
            }],
            Origin::Online,
        )
        .unwrap();
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));
        let job = rx.try_recv().unwrap();
        let aligned = parse_answer(&answer_with_check("lyrics_mismatch"), 1).unwrap();
        let heard = aligned.mismatch.clone().unwrap();

        // The worker stores its verdict and leaves `pending` while this
        // lookup sits between its cache miss and the `pending` lock.
        let (id, key) = (item.id, job.key);
        *aligner.before_queue.lock().unwrap() = Some(Box::new(move |a: &Aligner| {
            a.cache.put(id, key, aligned);
            a.pending.lock().unwrap().remove(&id);
        }));
        assert_eq!(
            aligner.words_for(&item, &lyrics),
            Lookup::Mismatch(heard.clone())
        );
        assert!(rx.try_recv().is_err(), "nothing queued again");
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Mismatch(heard));
    }

    /// V1468: words aligned to lyrics that were not what was sung are never
    /// served as the song's word times, and the song is not queued again.
    #[test]
    fn a_cached_mismatch_is_never_ready_and_never_queued_again() {
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        std::fs::create_dir_all(&media_root).unwrap();
        let song_path = media_root.join("song.mp3");
        std::fs::write(&song_path, b"audio").unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        let aligner = test_aligner(media_root, AlignCache::new(None), tx);
        let item = sample_item(song_path);
        let lyrics = Lyrics::from_lines(
            vec![LyricLine {
                start_ms: Some(1000),
                text: "grey gulls wheel".into(),
                words: Vec::new(),
            }],
            Origin::Online,
        )
        .unwrap();

        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));
        let job = rx.try_recv().unwrap();
        aligner.pending.lock().unwrap().remove(&item.id);
        let aligned = parse_answer(&answer_with_check("lyrics_mismatch"), 1).unwrap();
        let heard = aligned.mismatch.clone().unwrap();
        aligner.cache.put(item.id, job.key, aligned);

        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Mismatch(heard));
        assert!(rx.try_recv().is_err());
    }

    /// An aligner, its job queue, a song, its lyrics and the lines a job
    /// for it asks for.
    type TwoLineSong = (
        Aligner,
        mpsc::Receiver<Job>,
        MediaItem,
        Lyrics,
        Vec<(u64, u64, String)>,
    );

    /// A song of two lines under `dir`, an aligner whose cache is `cache`,
    /// and the lines a job for it asks for.
    fn two_line_song(dir: &Path, cache: AlignCache) -> TwoLineSong {
        let song = dir.join("song.flac");
        std::fs::write(&song, b"x").unwrap();
        let (tx, rx) = mpsc::channel(1);
        let aligner = test_aligner(dir.to_path_buf(), cache, tx);
        let lyrics = Lyrics::from_lines(
            vec![
                LyricLine {
                    start_ms: Some(1000),
                    text: "Line one".into(),
                    words: vec![],
                },
                LyricLine {
                    start_ms: Some(3000),
                    text: "Line two".into(),
                    words: vec![],
                },
            ],
            Origin::SidecarLrc,
        )
        .unwrap();
        let lines = vec![
            (1000, 3000, "Line one".into()),
            (3000, 8000, "Line two".into()),
        ];
        (aligner, rx, sample_item(song), lyrics, lines)
    }

    fn words_at(starts: &[u64], offset_ms: i64) -> Aligned {
        Aligned {
            lines: starts
                .iter()
                .map(|&start_ms| vec![WordStamp { at: 0, start_ms }])
                .collect(),
            offset_ms,
            scores: starts.iter().map(|_| Some(500)).collect(),
            mismatch: None,
        }
    }

    /// Puts `aligned` in the cache as generation `generation` gave it.
    fn cache_as(
        aligner: &Aligner,
        item: &MediaItem,
        lines: &[(u64, u64, String)],
        generation: u32,
        aligned: Aligned,
    ) {
        let key = key_for(generation, &[], "song.flac", file_stamp(&item.path), lines);
        aligner.cache.put(item.id, key, aligned);
    }

    #[test]
    fn an_older_generation_key_is_the_key_that_generation_wrote() {
        // As the cache key was built when generation 4 was current.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("song.flac");
        std::fs::write(&path, b"x").unwrap();
        let lines: Vec<(u64, u64, String)> = vec![(1000, 3000, "Line one".into())];
        let (size, mtime) = file_stamp(&path);
        let bytes =
            serde_json::to_vec(&serde_json::json!([4, "song.flac", size, mtime, &lines])).unwrap();
        let written: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let older = older_keys(&[], "song.flac", &path, &lines);
        assert!(older.contains(&(4, written)), "{older:?}");
        assert_eq!(older.first().map(|(g, _)| *g), Some(ALIGN_GENERATION - 1));
        assert!(older.iter().all(|(g, _)| *g >= OLDEST_SERVED_GENERATION));
    }

    #[test]
    fn an_older_generation_s_words_are_served_and_replaced_line_by_line() {
        let dir = tempfile::tempdir().unwrap();
        let (aligner, mut rx, item, lyrics, lines) =
            two_line_song(dir.path(), AlignCache::new(None));
        let old = words_at(&[1100, 3100], 0);
        cache_as(&aligner, &item, &lines, ALIGN_GENERATION - 1, old.clone());

        // Queued for this generation, the old words shown meanwhile (V1470).
        assert_eq!(
            aligner.words_for(&item, &lyrics),
            Lookup::Refreshing(None, old.clone())
        );
        let job = rx.try_recv().expect("the song is timed again");
        assert_eq!(job.replaces, Some(ALIGN_GENERATION - 1));
        assert_eq!(job.key, cache_key(&[], "song.flac", &item.path, &lines));

        // A line this generation has timed takes the old one's place.
        for event in [
            &br#"{"event":"offset","offset_ms":0,"aligner_version":5,"lines":2}"#[..],
            br#"{"event":"line","index":1,"words":[{"at":0,"start_ms":2900}],"score":null}"#,
        ] {
            aligner.event((item.id, &job.key), event, 2).unwrap();
        }
        let Lookup::Refreshing(None, shown) = aligner.words_for(&item, &lyrics) else {
            panic!("expected the old words with the new line");
        };
        assert_eq!(shown.lines, words_at(&[1100, 2900], 0).lines);
        assert_eq!(shown.scores, vec![Some(500), None]);
        assert!(rx.try_recv().is_err(), "one job per song");

        // This generation's answer replaces the old one whole.
        let new = words_at(&[1050, 2900], 0);
        aligner.cache.put(item.id, job.key, new.clone());
        aligner.pending.lock().unwrap().remove(&item.id);
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Ready(new));
    }

    #[test]
    fn old_words_stay_whole_while_the_new_offset_moves_the_lines() {
        let dir = tempfile::tempdir().unwrap();
        let (aligner, mut rx, item, lyrics, lines) =
            two_line_song(dir.path(), AlignCache::new(None));
        let old = words_at(&[1100, 3100], 0);
        cache_as(&aligner, &item, &lines, ALIGN_GENERATION - 1, old.clone());
        assert!(matches!(
            aligner.words_for(&item, &lyrics),
            Lookup::Refreshing(..)
        ));
        let job = rx.try_recv().unwrap();
        for event in [
            &br#"{"event":"offset","offset_ms":400,"aligner_version":5,"lines":2}"#[..],
            br#"{"event":"line","index":0,"words":[{"at":0,"start_ms":1500}],"score":null}"#,
        ] {
            aligner.event((item.id, &job.key), event, 2).unwrap();
        }
        assert_eq!(
            aligner.words_for(&item, &lyrics),
            Lookup::Refreshing(None, old)
        );
    }

    #[test]
    fn an_older_generation_s_words_stand_when_this_one_cannot_time_the_song() {
        let dir = tempfile::tempdir().unwrap();
        let (aligner, mut rx, item, lyrics, lines) =
            two_line_song(dir.path(), AlignCache::new(None));
        let old = words_at(&[1100, 3100], 0);
        cache_as(&aligner, &item, &lines, ALIGN_GENERATION - 1, old.clone());

        // Failed and waiting for its retry.
        let later = std::time::Instant::now() + RETRY_AFTER;
        aligner.failed.lock().unwrap().insert(item.id, later);
        assert_eq!(
            aligner.words_for(&item, &lyrics),
            Lookup::Stale(old.clone())
        );
        assert!(rx.try_recv().is_err());

        // The queue is full.
        aligner.failed.lock().unwrap().clear();
        let (tx, _full) = mpsc::channel(1);
        tx.try_send(two_line_job()).unwrap();
        let aligner = Aligner { tx, ..aligner };
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Stale(old));
        assert!(aligner.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn words_older_than_the_oldest_served_generation_are_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let (aligner, mut rx, item, lyrics, lines) =
            two_line_song(dir.path(), AlignCache::new(None));
        cache_as(
            &aligner,
            &item,
            &lines,
            OLDEST_SERVED_GENERATION - 1,
            words_at(&[1100, 3100], 0),
        );
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));
        assert_eq!(rx.try_recv().unwrap().replaces, None);
    }

    #[test]
    fn an_older_generation_s_words_for_other_lines_are_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let (aligner, _rx, item, lyrics, lines) = two_line_song(dir.path(), AlignCache::new(None));
        cache_as(
            &aligner,
            &item,
            &lines,
            ALIGN_GENERATION - 1,
            words_at(&[1100], 0),
        );
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Pending(None));
    }

    #[test]
    fn an_older_generation_s_verdict_holds_without_timing_the_song_again() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AlignCache::new(Some(dir.path().join("cache")));
        let (aligner, mut rx, item, lyrics, lines) = two_line_song(dir.path(), cache);
        let heard = Heard {
            text_recall: Some(81),
            heard_words: 120,
            text: "the lanterns swing".into(),
        };
        let verdict = Aligned {
            mismatch: Some(heard.clone()),
            ..Aligned::default()
        };
        cache_as(&aligner, &item, &lines, ALIGN_GENERATION - 1, verdict);
        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::Mismatch(heard));
        assert!(rx.try_recv().is_err());
    }

    /// An older generation's verdict holds for a lines-only ask and for
    /// lyrics that became word-timed, and is never queued. Disarm check:
    /// with only the current key read, both assertions of a verdict fail.
    #[test]
    fn an_older_generation_s_verdict_holds_on_every_serving_path() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AlignCache::new(Some(dir.path().join("cache")));
        let (aligner, mut rx, item, lyrics, lines) = two_line_song(dir.path(), cache);
        let heard = Heard {
            text_recall: Some(81),
            heard_words: 120,
            text: "the lanterns swing".into(),
        };
        let verdict = Aligned {
            mismatch: Some(heard.clone()),
            ..Aligned::default()
        };
        cache_as(&aligner, &item, &lines, ALIGN_GENERATION - 1, verdict);
        assert_eq!(aligner.mismatched(&item, &lyrics), Some(heard.clone()));

        let mut timed = lyrics.clone();
        for line in &mut timed.lines {
            line.words = vec![WordStamp {
                at: 0,
                start_ms: line.start_ms.unwrap_or(0),
            }];
        }
        assert!(!alignable(&timed));
        assert_eq!(aligner.words_for(&item, &timed), Lookup::Mismatch(heard));
        assert!(rx.try_recv().is_err(), "word-timed lyrics are never queued");
    }

    /// While the item's verdicts file cannot be read, a lyric with no words
    /// of its own under this generation is served with no times and not
    /// queued; once the file reads, it is timed as usual. Disarm check:
    /// without the unreadable check, words_for queues the song (Pending).
    #[test]
    fn an_unreadable_verdicts_file_withholds_times_until_it_reads() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let cache = AlignCache::new(Some(cache_dir.clone()));
        let (aligner, mut rx, item, lyrics, lines) = two_line_song(dir.path(), cache);
        std::fs::create_dir_all(&cache_dir).unwrap();
        let verdicts = cache_dir.join(format!("{}.mismatches.json", item.id));
        std::fs::write(&verdicts, b"{ not json").unwrap();

        assert_eq!(aligner.words_for(&item, &lyrics), Lookup::VerdictUnknown);
        assert!(aligner.verdict_unknown(&item, &lyrics));
        assert!(rx.try_recv().is_err(), "nothing is queued");

        std::fs::write(&verdicts, b"{}").unwrap();
        assert!(!aligner.verdict_unknown(&item, &lyrics));
        std::fs::write(&verdicts, b"{ not json").unwrap();

        // This generation's own words for the lyric are served as before.
        cache_as(
            &aligner,
            &item,
            &lines,
            ALIGN_GENERATION,
            words_at(&[1100, 3100], 0),
        );
        assert!(!aligner.verdict_unknown(&item, &lyrics));
        assert!(matches!(
            aligner.words_for(&item, &lyrics),
            Lookup::Ready(_)
        ));
    }

    /// A newer generation's own answer outweighs an older verdict.
    #[test]
    fn this_generation_s_words_outweigh_an_older_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let (aligner, _rx, item, lyrics, lines) = two_line_song(dir.path(), AlignCache::new(None));
        let verdict = Aligned {
            mismatch: Some(Heard::default()),
            ..Aligned::default()
        };
        cache_as(&aligner, &item, &lines, ALIGN_GENERATION - 1, verdict);
        cache_as(
            &aligner,
            &item,
            &lines,
            ALIGN_GENERATION,
            words_at(&[1100, 3100], 0),
        );
        assert_eq!(aligner.mismatched(&item, &lyrics), None);

        // Word-timed lyrics too: the lyric keeps its own times. Disarm
        // check: without the current-answer check this is a Mismatch.
        let mut timed = lyrics.clone();
        for line in &mut timed.lines {
            line.words = vec![WordStamp {
                at: 0,
                start_ms: line.start_ms.unwrap_or(0),
            }];
        }
        assert_eq!(aligner.words_for(&item, &timed), Lookup::Unavailable);
    }

    #[test]
    fn the_disk_cache_serves_an_older_generation_s_words() {
        let dir = tempfile::tempdir().unwrap();
        let cache = AlignCache::new(Some(dir.path().join("cache")));
        let (aligner, _rx, item, lyrics, lines) = two_line_song(dir.path(), cache);
        let old = words_at(&[1100, 3100], 0);
        cache_as(&aligner, &item, &lines, ALIGN_GENERATION - 1, old.clone());
        assert_eq!(
            aligner.words_for(&item, &lyrics),
            Lookup::Refreshing(None, old)
        );
    }

    #[tokio::test]
    async fn sung_lines_fall_back_to_an_older_generation_when_the_aligner_fails() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("song.flac");
        std::fs::write(&song, b"x").unwrap();
        // Nothing listens on the aligner's address.
        let aligner = Aligner::for_tests("http://127.0.0.1:9".into(), dir.path().to_path_buf());
        let item = sample_item(song);
        let lines: Vec<(u64, u64, String)> = vec![(1000, 3000, "Line one".into())];
        let old = words_at(&[1100], 0);
        let key = key_for(
            ALIGN_GENERATION - 1,
            &["subtitle"],
            "song.flac",
            file_stamp(&item.path),
            &lines,
        );
        aligner.cache.put(item.id, key, old.clone());
        assert_eq!(aligner.sing(&item, &lines).await, Ok(old));

        let other: Vec<(u64, u64, String)> = vec![(1000, 3000, "Other".into())];
        assert!(aligner.sing(&item, &other).await.is_err());
    }
}
