//! Sound check: decode a song or audiobook end to end and listen for damage
//! that is part of the sound itself (spec 050, ADR-0164).
//!
//! # The gap this closes
//!
//! The integrity sweep demuxes ([`crate::integrity`]) and the deep check
//! decodes ([`crate::deep_check`]). Both ask whether the *file* is intact. A
//! rip from a scratched CD passes both: the disc read went wrong before the
//! encoder saw the sound, so the encoder wrote a perfectly valid file of the
//! damaged samples. On the reported case (an MP3 ripped without verification)
//! the demux, a full decode and a decode at warning level are all silent, while
//! the sound cuts out twice near 44 s and clicks at 47 s.
//!
//! # What is looked for
//!
//! Two shapes, chosen on that file and checked for false alarms against a
//! sample of a real library (songs from many artists, the rest of the damaged
//! disc, and spoken audiobooks):
//!
//! * **gap**: the sound drops below [`QUIET_DB`] for [`MIN_GAP_MS`] to
//!   [`MAX_GAP_MS`] while the [`CONTEXT_MS`] either side is loud
//!   ([`CONTEXT_DB`]) *and* the sound right at both edges is still loud
//!   ([`EDGE_DB`] over [`EDGE_MS`]). Music that stops dies away first, and a
//!   fade, the silence between tracks or a pause in speech is quiet on at least
//!   one side; a dropout is cut out of loud sound with no decay.
//! * **click**: one step between samples (second difference) over
//!   [`CLICK_RATIO`] times the median step of its ~23 ms block and over
//!   [`CLICK_MIN_STEP`], on a sample that is not clipped, in sound that is
//!   *settled*: the [`SETTLE_MS`] after it is no more than [`ONSET_DB`]
//!   louder than the [`SETTLE_MS`] before it. The damaged file's click is over
//!   40 000 times its block in loud, steady music (about 4 dB louder after).
//!   The first version's bar of 4 000 also caught the start of words in
//!   spoken books and the first note out of a quiet bar (B1553): those reach
//!   about 20 000 times, but always as an onset, at least 10 dB louder after.
//!
//! These are deliberately conservative: a list of damaged files that cries
//! wolf is soon ignored. A click buried in loud, busy music is not found.
//!
//! # Cost
//!
//! `ffmpeg` decodes on one thread at the lowest CPU priority and streams
//! 32-bit float PCM through a pipe; this module reads it in 64 KiB chunks on a
//! dedicated thread at the same priority. Memory is a few KiB of state
//! whatever the file's length: a ring of short-window energies a little over
//! [`MAX_GAP_MS`] long, and one click block per channel.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

/// Raise whenever what counts as damage changes. Every song and audiobook
/// whose recorded sound check carries another version is checked again; no
/// video or book is (V1557).
pub const SOUND_CHECK_VERSION: u32 = 2;

/// A short window's energy below this is "no sound".
pub const QUIET_DB: f64 = -60.0;
/// A gap shorter than this is not counted (one MP3 frame is 26 ms).
pub const MIN_GAP_MS: u64 = 20;
/// A quiet stretch longer than this is a pause, not a dropout.
pub const MAX_GAP_MS: u64 = 2_000;
/// How much sound either side of a gap must be loud.
pub const CONTEXT_MS: u64 = 100;
/// The loudness that sound must reach, as RMS dBFS.
pub const CONTEXT_DB: f64 = -20.0;
/// The sound right at a gap's edges, which must not have died away.
pub const EDGE_MS: u64 = 10;
/// The loudness at the edges, as RMS dBFS.
pub const EDGE_DB: f64 = -28.0;
/// How many times sharper than its block's median step a click must be.
pub const CLICK_RATIO: f64 = 8_000.0;
/// How many times the click must exceed the block's
/// [`ISOLATION_RANK`]-th largest step.
pub const CLICK_ISOLATION: f64 = 3.0;
/// Rank of the step a click is compared with for isolation.
pub const ISOLATION_RANK: usize = 16;
/// How much sound either side of a click is compared, to tell a click from
/// an onset (V1563).
pub const SETTLE_MS: u64 = 50;
/// A sharp step after which the sound is more than this much louder than
/// before it is the start of a word or a note, not a click (V1563).
pub const ONSET_DB: f64 = 8.0;
/// The smallest step (second difference, full scale 1.0) that is a click.
pub const CLICK_MIN_STEP: f32 = 0.05;
/// A sample at or above this magnitude is clipped; a step there is the
/// master's clipping, not a click.
pub const CLIP_LEVEL: f32 = 0.99;
/// A sample below this magnitude (-80 dBFS) is silence for the click rule.
pub const SILENT_LEVEL: f32 = 1e-4;
/// A click this close to a gap's edges is that gap's own cut, not a second
/// finding.
pub const GAP_CLICK_MARGIN_MS: u64 = 15;
/// Findings kept per file. The counts go on past it.
pub const MAX_FINDINGS: usize = 50;

/// The kind of damage a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SoundShape {
    Gap,
    Click,
}

impl SoundShape {
    /// Stable metric label and wire word (V1558).
    pub fn label(self) -> &'static str {
        match self {
            SoundShape::Gap => "gap",
            SoundShape::Click => "click",
        }
    }
}

/// One place where the sound is damaged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundFinding {
    pub shape: SoundShape,
    pub start_ms: u64,
    /// How long it lasts; 0 for a click.
    pub len_ms: u64,
    /// The measured values that crossed the thresholds, in words.
    pub detail: String,
}

/// What the sound check found in one file. Carried on the file's integrity
/// verdict, so one memo and one damaged list cover it (ADR-0164).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundReport {
    /// [`SOUND_CHECK_VERSION`] when the check ran.
    pub version: u32,
    /// How much sound was decoded, in ms.
    pub decoded_ms: u64,
    pub gaps: u64,
    pub clicks: u64,
    /// Steps sharp enough to be clicks that were onsets instead, the sound
    /// after them more than [`ONSET_DB`] louder (V1563), counted per step and
    /// channel, also beside a click that was kept. Not damage; kept so a
    /// clean verdict says what it set aside.
    #[serde(default)]
    pub onsets: u64,
    /// In media order, at most [`MAX_FINDINGS`].
    pub findings: Vec<SoundFinding>,
    /// Why the decode stopped early, in ffmpeg's words, when it did. Such a
    /// report is not damaged sound: a file that does not decode is the
    /// container check's to judge (FR-007).
    pub error: Option<String>,
}

impl SoundReport {
    pub fn is_damaged(&self) -> bool {
        self.gaps > 0 || self.clicks > 0
    }

    /// Stable metric label for the check's outcome.
    pub fn label(&self) -> &'static str {
        if self.error.is_some() {
            "error"
        } else if self.is_damaged() {
            "damaged"
        } else {
            "clean"
        }
    }

    /// One line naming the first finding, for logs and the admin page.
    pub fn summary(&self) -> String {
        let Some(first) = self.findings.first() else {
            return match &self.error {
                Some(e) => format!("sound check stopped at {} ms: {e}", self.decoded_ms),
                None => format!("clean sound ({} ms decoded)", self.decoded_ms),
            };
        };
        format!(
            "{} gap(s), {} click(s); first at {} ms: {}",
            self.gaps, self.clicks, first.start_ms, first.detail
        )
    }
}

fn db(mean_square: f64) -> f64 {
    10.0 * mean_square.max(1e-24).log10()
}

/// A step sharp enough to be a click, waiting for [`SETTLE_MS`] of sound
/// after it.
struct Candidate {
    sample: u64,
    channel: usize,
    peak: f32,
    ratio: f64,
    isolation: f64,
}

/// Every step of one click block sharp enough to be a click, on either
/// channel. At most [`ISOLATION_RANK`] - 1 per channel can pass the isolation
/// test, so this stays small.
struct BlockCandidates {
    /// The window after which the last of them has [`SETTLE_MS`] of sound.
    due_w: u64,
    steps: Vec<Candidate>,
}

/// Streaming analyser over interleaved stereo `f32` PCM.
pub struct Analyser {
    rate: u32,
    win: usize,
    ctx_w: u64,
    edge_w: u64,
    min_gap_w: u64,
    max_gap_w: u64,
    // Gap state.
    acc: f64,
    acc_n: usize,
    idx: u64,
    ring: Vec<f64>,
    quiet_from: Option<u64>,
    pending: VecDeque<(u64, u64)>,
    settle_w: u64,
    // Clicks waiting for the sound after them (V1563).
    clicks_due: VecDeque<BlockCandidates>,
    // Per-channel window energies, for the click rule's onset test: an onset
    // on one channel must not hide a click on the other.
    acc_ch: [f64; 2],
    ring_ch: [Vec<f64>; 2],
    // Click state, per channel.
    block: usize,
    prev: [[f32; 2]; 2],
    steps: [Vec<f32>; 2],
    near: [Vec<f32>; 2],
    scratch: Vec<f32>,
    block_idx: u64,
    frames: u64,
    report: SoundReport,
}

impl Analyser {
    pub fn new(rate: u32) -> Self {
        let rate = rate.max(8_000);
        let ms_to_samples = |ms: u64| (rate as u64 * ms / 1_000) as usize;
        // ~5.8 ms windows and ~23 ms click blocks at any rate.
        let win = (rate as usize * 256 / 44_100).max(32);
        let block = (rate as usize * 1_024 / 44_100).max(128);
        let to_w = |ms: u64| (ms_to_samples(ms) as u64).div_ceil(win as u64).max(1);
        let ctx_w = to_w(CONTEXT_MS);
        let max_gap_w = to_w(MAX_GAP_MS);
        let ring = vec![0.0; (max_gap_w + 2 * ctx_w + 8) as usize];
        Self {
            rate,
            win,
            ctx_w,
            edge_w: to_w(EDGE_MS),
            min_gap_w: to_w(MIN_GAP_MS),
            max_gap_w,
            acc: 0.0,
            acc_n: 0,
            idx: 0,
            ring_ch: [ring.clone(), ring.clone()],
            acc_ch: [0.0; 2],
            ring,
            quiet_from: None,
            pending: VecDeque::new(),
            settle_w: to_w(SETTLE_MS),
            clicks_due: VecDeque::new(),
            block,
            prev: [[0.0; 2]; 2],
            steps: [Vec::with_capacity(block), Vec::with_capacity(block)],
            near: [Vec::with_capacity(block), Vec::with_capacity(block)],
            scratch: Vec::with_capacity(block),
            block_idx: 0,
            frames: 0,
            report: SoundReport {
                version: SOUND_CHECK_VERSION,
                ..Default::default()
            },
        }
    }

    fn ms_of_window(&self, w: u64) -> u64 {
        w * self.win as u64 * 1_000 / self.rate as u64
    }

    fn ring_mean(&self, from: u64, to: u64) -> f64 {
        if to <= from {
            return 0.0;
        }
        let n = self.ring.len() as u64;
        let sum: f64 = (from..to)
            .map(|w| self.ring.get((w % n) as usize).copied().unwrap_or(0.0))
            .sum();
        sum / (to - from) as f64
    }

    fn ring_ch_mean(&self, c: usize, from: u64, to: u64) -> f64 {
        let Some(ring) = self.ring_ch.get(c) else {
            return 0.0;
        };
        if to <= from {
            return 0.0;
        }
        let n = ring.len() as u64;
        let sum: f64 = (from..to)
            .map(|w| ring.get((w % n) as usize).copied().unwrap_or(0.0))
            .sum();
        sum / (to - from) as f64
    }

    fn ring_max(&self, from: u64, to: u64) -> f64 {
        let n = self.ring.len() as u64;
        (from..to)
            .map(|w| self.ring.get((w % n) as usize).copied().unwrap_or(0.0))
            .fold(0.0, f64::max)
    }

    fn note(&mut self, f: SoundFinding) {
        match f.shape {
            SoundShape::Gap => self.report.gaps += 1,
            SoundShape::Click => self.report.clicks += 1,
        }
        if self.report.findings.len() < MAX_FINDINGS {
            self.report.findings.push(f);
        }
    }

    /// Feed interleaved stereo frames.
    pub fn push(&mut self, samples: &[f32]) {
        for frame in samples.as_chunks::<2>().0 {
            let (l, r) = (frame[0], frame[1]);
            self.frames += 1;
            let (l2, r2) = (l as f64 * l as f64, r as f64 * r as f64);
            self.acc += (l2 + r2) / 2.0;
            self.acc_ch[0] += l2;
            self.acc_ch[1] += r2;
            self.acc_n += 1;
            if self.acc_n == self.win {
                let ms = self.acc / self.win as f64;
                let ch = self.acc_ch.map(|a| a / self.win as f64);
                self.acc = 0.0;
                self.acc_ch = [0.0; 2];
                self.acc_n = 0;
                self.window(ms, ch);
            }
            for (c, x) in [l, r].into_iter().enumerate() {
                let [p2, p1] = self.prev[c];
                if self.frames > 2 {
                    self.steps[c].push((p2 - 2.0 * p1 + x).abs());
                    self.near[c].push(p1.abs().max(p2.abs()).max(x.abs()));
                }
                self.prev[c] = [p1, x];
            }
            if self.steps[0].len() == self.block {
                self.click_block();
            }
        }
    }

    fn window(&mut self, ms: f64, ch: [f64; 2]) {
        let n = self.ring.len() as u64;
        let at = (self.idx % n) as usize;
        if let Some(slot) = self.ring.get_mut(at) {
            *slot = ms;
        }
        for (ring, v) in self.ring_ch.iter_mut().zip(ch) {
            if let Some(slot) = ring.get_mut(at) {
                *slot = v;
            }
        }
        let quiet = db(ms) < QUIET_DB;
        match (quiet, self.quiet_from) {
            (true, None) => self.quiet_from = Some(self.idx),
            (false, Some(s0)) => {
                self.quiet_from = None;
                let len = self.idx - s0;
                if len >= self.min_gap_w && len <= self.max_gap_w && s0 >= self.ctx_w {
                    self.pending.push_back((s0, self.idx));
                }
            }
            _ => {}
        }
        while let Some(&(s0, e0)) = self.pending.front() {
            if self.idx + 1 < e0 + self.ctx_w {
                break;
            }
            self.pending.pop_front();
            self.judge_gap(s0, e0);
        }
        while let Some(b) = self.clicks_due.front() {
            if self.idx < b.due_w {
                break;
            }
            if let Some(b) = self.clicks_due.pop_front() {
                self.judge_clicks(b, self.idx + 1);
            }
        }
        self.idx += 1;
    }

    /// A sharp step is a click only in settled sound: an onset (a word or a
    /// note starting out of quieter sound) is sharp by nature (V1563). Each
    /// step is judged on its own channel's level, and every sharp step of the
    /// block is judged, so an onset does not hide a click beside it. A block
    /// gives at most one finding. `end` is the first window not yet heard; a
    /// step with no window heard before or after it (the file's first or
    /// last few ms) is judged as settled.
    fn judge_clicks(&mut self, b: BlockCandidates, end: u64) {
        let mut best: Option<(usize, f64, f64)> = None;
        let mut on = [false; 2];
        for (k, c) in b.steps.iter().enumerate() {
            let w = c.sample / self.win as u64;
            let after_to = (w + 1 + self.settle_w).min(end);
            // A side with no window heard (the file's first or last few ms)
            // gives no evidence of an onset: it takes the other side's level.
            let before = (w > 0)
                .then(|| db(self.ring_ch_mean(c.channel, w.saturating_sub(self.settle_w), w)));
            let after =
                (after_to > w + 1).then(|| db(self.ring_ch_mean(c.channel, w + 1, after_to)));
            let (before, after) = match (before, after) {
                (Some(b), Some(a)) => (b, a),
                (Some(b), None) => (b, b),
                (None, Some(a)) => (a, a),
                (None, None) => (0.0, 0.0),
            };
            if after - before > ONSET_DB {
                self.report.onsets += 1;
                tracing::trace!(
                    at_ms = c.sample * 1_000 / self.rate as u64,
                    channel = c.channel,
                    ratio = c.ratio,
                    before_db = before,
                    after_db = after,
                    onset_db = ONSET_DB,
                    verdict = "onset",
                    "sound check: sharp step set aside: the sound after it is louder by more than the onset limit",
                );
                continue;
            }
            if let Some(slot) = on.get_mut(c.channel) {
                *slot = true;
            }
            if best.is_none_or(|(bk, _, _)| b.steps.get(bk).is_some_and(|x| c.ratio > x.ratio)) {
                best = Some((k, before, after));
            }
        }
        let Some((k, before, after)) = best else {
            return;
        };
        let Some(c) = b.steps.get(k) else {
            return;
        };
        let channel = match on {
            [true, true] => "both channels",
            [true, false] => "the left channel",
            _ => "the right channel",
        };
        let (sample, peak, ratio, isolation) = (c.sample, c.peak, c.ratio, c.isolation);
        self.note(SoundFinding {
            shape: SoundShape::Click,
            start_ms: sample * 1_000 / self.rate as u64,
            len_ms: 0,
            detail: format!(
                "click {ratio:.0} times sharper than the sound around it \
                 (step {peak:.2}, {isolation:.1} times its block's {ISOLATION_RANK}th step) \
                 on {channel}, in steady sound ({before:.0} dB before, {after:.0} dB after)"
            ),
        });
    }

    fn judge_gap(&mut self, s0: u64, e0: u64) {
        let before = db(self.ring_mean(s0 - self.ctx_w, s0));
        let after = db(self.ring_mean(e0, e0 + self.ctx_w));
        let edge_b = db(self.ring_mean(s0.saturating_sub(self.edge_w), s0));
        let edge_a = db(self.ring_mean(e0, e0 + self.edge_w));
        if before > CONTEXT_DB && after > CONTEXT_DB && edge_b > EDGE_DB && edge_a > EDGE_DB {
            let inside = db(self.ring_max(s0, e0));
            let start_ms = self.ms_of_window(s0);
            let len_ms = self.ms_of_window(e0) - start_ms;
            let (lo, hi) = (
                start_ms.saturating_sub(GAP_CLICK_MARGIN_MS),
                start_ms + len_ms + GAP_CLICK_MARGIN_MS,
            );
            let before_n = self.report.findings.len();
            self.report.findings.retain(|f| {
                !(f.shape == SoundShape::Click && f.start_ms >= lo && f.start_ms <= hi)
            });
            let absorbed = (before_n - self.report.findings.len()) as u64;
            self.report.clicks = self.report.clicks.saturating_sub(absorbed);
            self.note(SoundFinding {
                shape: SoundShape::Gap,
                start_ms,
                len_ms,
                detail: format!(
                    "sound cuts out for {len_ms} ms (down to {inside:.0} dB, from {before:.0} dB, \
                     back at {after:.0} dB; edges {edge_b:.0}/{edge_a:.0} dB)"
                ),
            });
        }
    }

    fn click_block(&mut self) {
        let mut found = Vec::new();
        for c in 0..2 {
            let (Some(steps), Some(near)) = (self.steps.get(c), self.near.get(c)) else {
                continue;
            };
            // A click needs sound around it to stand out from. In a block
            // that is partly digital silence the median step is nothing, so
            // the first sample of the next word would score as a click; the
            // edges of a dropout are the gap rule's to judge.
            let silent = near.iter().filter(|v| **v < SILENT_LEVEL).count();
            if silent * 4 > near.len() {
                continue;
            }
            self.scratch.clear();
            self.scratch.extend_from_slice(steps);
            let len = self.scratch.len();
            if len <= ISOLATION_RANK {
                continue;
            }
            let median = *self
                .scratch
                .select_nth_unstable_by(len / 2, f32::total_cmp)
                .1;
            // The step ranked ISOLATION_RANK from the top: a click is a few
            // samples, a drum's attack or a consonant is many.
            let runner_up = *self
                .scratch
                .select_nth_unstable_by(len - ISOLATION_RANK, f32::total_cmp)
                .1;
            for (at, &peak) in steps.iter().enumerate() {
                if peak <= CLICK_MIN_STEP {
                    continue;
                }
                let ratio = peak as f64 / (median as f64).max(1e-12);
                let isolation = peak as f64 / (runner_up as f64).max(1e-12);
                if ratio <= CLICK_RATIO || isolation <= CLICK_ISOLATION {
                    continue;
                }
                let lo = at.saturating_sub(2);
                let clipped = near
                    .get(lo..(at + 3).min(near.len()))
                    .is_some_and(|s| s.iter().any(|v| *v >= CLIP_LEVEL));
                if clipped {
                    continue;
                }
                found.push(Candidate {
                    sample: self.block_idx * self.block as u64 + at as u64 + 1,
                    channel: c,
                    peak,
                    ratio,
                    isolation,
                });
            }
        }
        if let Some(last) = found.iter().map(|c| c.sample).max() {
            self.clicks_due.push_back(BlockCandidates {
                due_w: last / self.win as u64 + self.settle_w,
                steps: found,
            });
        }
        for c in 0..2 {
            self.steps[c].clear();
            self.near[c].clear();
        }
        self.block_idx += 1;
    }

    /// End of the stream. A gap still waiting for the sound after it is the
    /// end of the file, not a dropout.
    pub fn finish(mut self) -> SoundReport {
        while let Some(b) = self.clicks_due.pop_front() {
            self.judge_clicks(b, self.idx);
        }
        self.report.decoded_ms = self.frames * 1_000 / self.rate as u64;
        self.report.findings.sort_by_key(|f| f.start_ms);
        self.report
    }
}

/// Why a check gave no answer about the file. Not recorded: a spawn failure or
/// a timeout says nothing about the sound.
#[derive(Debug, thiserror::Error)]
pub enum SoundError {
    #[error("could not start {bin}: {source}")]
    Spawn { bin: String, source: std::io::Error },
    #[error("the sound check took over {secs}s and was stopped")]
    TimedOut { secs: u64 },
    #[error("sound check thread failed: {0}")]
    Thread(String),
}

/// The lowest CPU priority there is.
#[cfg(unix)]
const NICENESS: libc::c_int = 19;

/// Most bytes of ffmpeg's stderr kept for the report.
const STDERR_KEEP: usize = 2_048;

/// Decode the first audio stream of `path` with `ffmpeg` and listen to it.
///
/// A file that will not decode is still an answer: its report carries the
/// decoder's words in `error` and no findings.
pub async fn check_sound(
    ffmpeg: &str,
    path: &Path,
    timeout: Duration,
) -> Result<SoundReport, SoundError> {
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-nostats",
        "-v",
        "error",
        "-threads",
        "1",
        "-i",
    ])
    .arg(path)
    .args([
        "-map",
        "0:a:0",
        "-vn",
        "-sn",
        "-dn",
        "-ac",
        "2",
        "-c:a",
        "pcm_f32le",
        "-f",
        "wav",
        "pipe:1",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setpriority is a single async-signal-safe syscall that
        // touches no memory of the parent.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpriority(libc::PRIO_PROCESS as _, 0, NICENESS);
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().map_err(|source| SoundError::Spawn {
        bin: ffmpeg.to_string(),
        source,
    })?;
    let pid = child.id();
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(SoundError::Thread("ffmpeg pipes missing".into()));
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("sound-check".into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            // SAFETY: setpriority on this thread alone (a Linux thread is its
            // own scheduling entity); the thread is ours and ends with the check.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS as _, 0, NICENESS);
            }
            let err_reader = std::thread::spawn(move || {
                let mut kept = Vec::new();
                let _ = stderr.take(64 * 1024).read_to_end(&mut kept);
                kept.truncate(STDERR_KEEP);
                String::from_utf8_lossy(&kept).trim().to_string()
            });
            let read = analyse_wav(stdout);
            let status = child.wait();
            let err_text = err_reader.join().unwrap_or_default();
            let _ = tx.send((read, status, err_text));
        })
        .map_err(|e| SoundError::Thread(e.to_string()))?;

    let Ok(joined) = tokio::time::timeout(timeout, rx).await else {
        // SAFETY: signal delivery to the child we spawned; its pid stays ours
        // until the reading thread waits on it.
        #[cfg(unix)]
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        return Err(SoundError::TimedOut {
            secs: timeout.as_secs(),
        });
    };
    let (read, status, err_text) = joined.map_err(|e| SoundError::Thread(e.to_string()))?;
    let mut report = match read {
        Ok(r) => r,
        // No sound at all usually means ffmpeg refused the file; its own
        // words say why, where ours would only say the stream was empty.
        Err(e) => SoundReport {
            version: SOUND_CHECK_VERSION,
            error: Some(if err_text.is_empty() {
                e
            } else {
                err_text.clone()
            }),
            ..Default::default()
        },
    };
    let failed = !status.as_ref().is_ok_and(|s| s.success());
    if (failed || report.decoded_ms == 0) && report.error.is_none() {
        let why = if err_text.is_empty() {
            match status {
                Ok(s) => format!("ffmpeg exited with {s}"),
                Err(e) => format!("waiting for ffmpeg failed: {e}"),
            }
        } else {
            err_text
        };
        report.error = Some(why);
    }
    if report.error.is_some() {
        // A partial decode's findings are kept for the log, but the verdict
        // is "could not check", never "damaged" (FR-007).
        report.gaps = 0;
        report.clicks = 0;
        report.findings.clear();
    }
    Ok(report)
}

/// Read a WAV stream of 32-bit float PCM (as `ffmpeg -f wav` writes to a
/// pipe, with an unknown data size) and analyse it.
pub fn analyse_wav(mut r: impl Read) -> Result<SoundReport, String> {
    let mut head = [0u8; 12];
    r.read_exact(&mut head)
        .map_err(|e| format!("no WAV header: {e}"))?;
    if head.get(0..4) != Some(b"RIFF") || head.get(8..12) != Some(b"WAVE") {
        return Err("not a WAV stream".into());
    }
    let mut rate = None;
    let mut channels = 0u16;
    loop {
        let mut ch = [0u8; 8];
        r.read_exact(&mut ch)
            .map_err(|e| format!("WAV stream ended before its data: {e}"))?;
        let size = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]);
        if &ch[0..4] == b"data" {
            break;
        }
        let mut body = vec![0u8; size.min(1 << 16) as usize + (size as usize & 1)];
        r.read_exact(&mut body)
            .map_err(|e| format!("WAV chunk cut short: {e}"))?;
        if &ch[0..4] == b"fmt " && body.len() >= 16 {
            channels = u16::from_le_bytes([body[2], body[3]]);
            rate = Some(u32::from_le_bytes([body[4], body[5], body[6], body[7]]));
            let bits = u16::from_le_bytes([body[14], body[15]]);
            if bits != 32 {
                return Err(format!("expected 32-bit float samples, got {bits}-bit"));
            }
        }
    }
    let rate = rate.ok_or("WAV stream has no format chunk")?;
    if channels != 2 {
        return Err(format!("expected 2 channels, got {channels}"));
    }
    let mut a = Analyser::new(rate);
    let mut buf = vec![0u8; 64 * 1024];
    let mut carry = 0usize;
    let mut samples: Vec<f32> = Vec::with_capacity(buf.len() / 4);
    loop {
        let n = match r.read(buf.get_mut(carry..).unwrap_or_default()) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("reading decoded sound failed: {e}")),
        };
        let have = carry + n;
        let whole = have - have % 8;
        samples.clear();
        samples.extend(
            buf.get(..whole)
                .unwrap_or_default()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        );
        a.push(&samples);
        buf.copy_within(whole..have, 0);
        carry = have - whole;
    }
    Ok(a.finish())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const SR: u32 = 44_100;

    /// Deterministic noise, so a test does not depend on a crate or a seed.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
        }
    }

    /// A loud, busy "song": two tones and some noise, 10 s.
    fn song(secs: f32) -> Vec<f32> {
        let mut rng = Lcg(7);
        let n = (secs * SR as f32) as usize;
        let mut out = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f32 / SR as f32;
            let s = 0.3 * (2.0 * std::f32::consts::PI * 220.0 * t).sin()
                + 0.2 * (2.0 * std::f32::consts::PI * 331.0 * t).sin()
                + 0.05 * rng.next();
            out.push(s);
            out.push(s * 0.9);
        }
        out
    }

    fn run(x: &[f32]) -> SoundReport {
        let mut a = Analyser::new(SR);
        // Odd chunk sizes, as a pipe delivers them.
        for c in x.chunks(2 * 777) {
            a.push(c);
        }
        a.finish()
    }

    fn zero(x: &mut [f32], from_s: f32, ms: u32) {
        let s = (from_s * SR as f32) as usize * 2;
        let n = (SR as usize * ms as usize / 1_000) * 2;
        x[s..s + n].iter_mut().for_each(|v| *v = 0.0);
    }

    #[test]
    fn busy_clean_music_has_no_finding() {
        let r = run(&song(10.0));
        assert!(!r.is_damaged(), "{r:?}");
        assert_eq!(r.label(), "clean");
        assert_eq!(r.decoded_ms, 10_000);
    }

    /// The reported shape: the sound is cut out of loud music for ~150 ms.
    #[test]
    fn a_dropout_in_loud_music_is_a_gap_where_it_is() {
        let mut x = song(10.0);
        zero(&mut x, 4.0, 150);
        let r = run(&x);
        assert_eq!(r.gaps, 1, "{r:?}");
        let f = &r.findings[0];
        assert_eq!(f.shape, SoundShape::Gap);
        assert!(f.start_ms.abs_diff(4_000) < 20, "{f:?}");
        assert!(f.len_ms.abs_diff(150) < 20, "{f:?}");
        assert!(f.detail.contains("ms"), "the reason names the values");
        assert_eq!(r.label(), "damaged");
    }

    #[test]
    fn a_dropout_shorter_than_the_floor_is_not_counted() {
        let mut x = song(10.0);
        zero(&mut x, 4.0, 8);
        assert_eq!(run(&x).gaps, 0);
    }

    /// Music that stops dies away: the edge before the silence is quiet.
    #[test]
    fn a_stop_that_decays_is_not_a_gap() {
        let mut x = song(10.0);
        let s = 4 * SR as usize;
        let decay = SR as usize / 5;
        for i in 0..decay {
            let g = (1.0 - i as f32 / decay as f32).powi(4);
            x[(s + i) * 2] *= g;
            x[(s + i) * 2 + 1] *= g;
        }
        zero(&mut x, 4.2, 500);
        assert_eq!(run(&x).gaps, 0);
    }

    /// The silence between two tracks, or a long pause in a book.
    #[test]
    fn silence_longer_than_two_seconds_is_a_pause() {
        let mut x = song(10.0);
        zero(&mut x, 3.0, 2_500);
        assert_eq!(run(&x).gaps, 0);
    }

    /// Speech: bursts with smooth envelopes and pauses between them.
    #[test]
    fn speech_with_pauses_has_no_finding() {
        let mut rng = Lcg(3);
        let mut x = Vec::new();
        for word in 0..40 {
            let len = SR as usize * (150 + (word % 5) * 60) / 1_000;
            for i in 0..len {
                let env = (std::f32::consts::PI * i as f32 / len as f32).sin();
                let t = i as f32 / SR as f32;
                let s =
                    env * (0.3 * (2.0 * std::f32::consts::PI * 180.0 * t).sin() + 0.1 * rng.next());
                x.push(s);
                x.push(s);
            }
            let pause = SR as usize * (80 + (word % 3) * 200) / 1_000;
            x.extend(std::iter::repeat_n(0.0, pause * 2));
        }
        let r = run(&x);
        assert!(!r.is_damaged(), "{r:?}");
    }

    #[test]
    fn a_click_in_smooth_sound_is_found_on_both_channels() {
        let n = 6 * SR as usize;
        let mut x = Vec::with_capacity(n * 2);
        for i in 0..n {
            let s = 0.2 * (2.0 * std::f32::consts::PI * 80.0 * i as f32 / SR as f32).sin();
            x.push(s);
            x.push(s);
        }
        let at = 3 * SR as usize;
        for c in 0..2 {
            x[at * 2 + c] += 0.4;
        }
        let r = run(&x);
        assert_eq!(r.clicks, 1, "{r:?}");
        let f = &r.findings[0];
        assert_eq!(f.shape, SoundShape::Click);
        assert!(f.start_ms.abs_diff(3_000) <= 1, "{f:?}");
        assert!(f.detail.contains("both channels"), "{f:?}");
        assert!(
            f.detail.contains("dB before"),
            "names the settled sound: {f:?}"
        );
    }

    /// A word starting out of a quiet room: its first sample is as sharp as
    /// a click, but the sound after it is far louder than before (B1553).
    #[test]
    fn a_sharp_onset_out_of_quiet_is_not_a_click() {
        let n = 6 * SR as usize;
        // Late in a click block, so the block's median step is the room's.
        let at = 129 * 1_024 + 2 + 900;
        let mut x = Vec::with_capacity(n * 2);
        for i in 0..n {
            // A quiet room: a low hum far below the voice.
            let mut s = 0.002 * (2.0 * std::f32::consts::PI * 50.0 * i as f32 / SR as f32).sin();
            if i >= at {
                let t = (i - at) as f32 / SR as f32;
                // Starts at its crest: one jump from the room tone.
                s += 0.25 * (2.0 * std::f32::consts::PI * 180.0 * t).cos();
            }
            x.push(s);
            x.push(s);
        }
        let r = run(&x);
        assert_eq!(r.clicks, 0, "{r:?}");
        assert!(r.onsets >= 1, "the step is set aside, and says so: {r:?}");
        assert!(!r.is_damaged());
    }

    /// A voice starting on one channel must not hide a click on the other,
    /// even when the voice's step is the sharper of the two (V1563).
    #[test]
    fn an_onset_on_one_channel_does_not_hide_a_click_on_the_other() {
        let n = 6 * SR as usize;
        let at = 129 * 1_024 + 2 + 600;
        let mut x = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f32 / SR as f32;
            let mut l = 0.002 * (2.0 * std::f32::consts::PI * 50.0 * t).sin();
            if i >= at {
                let u = (i - at) as f32 / SR as f32;
                l += 0.4 * (2.0 * std::f32::consts::PI * 180.0 * u).cos();
            }
            let mut r = 0.03 * (2.0 * std::f32::consts::PI * 80.0 * t).sin();
            if i == at + 200 {
                r += 0.2;
            }
            x.push(l);
            x.push(r);
        }
        let r = run(&x);
        assert_eq!(r.clicks, 1, "{r:?}");
        let f = &r.findings[0];
        assert!(f.detail.contains("the right channel"), "{f:?}");
        let want_ms = (at as u64 + 200) * 1_000 / SR as u64;
        assert!(f.start_ms.abs_diff(want_ms) <= 1, "{f:?}");
    }

    /// The file's last few ms have no sound after them to be an onset into.
    #[test]
    fn a_click_in_the_last_window_is_still_found() {
        let n = 3 * SR as usize;
        let mut x = Vec::with_capacity(n * 2);
        for i in 0..n {
            let s = 0.2 * (2.0 * std::f32::consts::PI * 80.0 * i as f32 / SR as f32).sin();
            x.push(s);
            x.push(s);
        }
        // Whole click blocks only, so the analyser sees the last one.
        let blocks = (n - 2) / 1_024;
        let end = blocks * 1_024 + 2;
        x.truncate(end * 2);
        let at = end - 25;
        for c in 0..2 {
            x[at * 2 + c] += 0.4;
        }
        let r = run(&x);
        assert_eq!(r.clicks, 1, "{r:?}");
    }

    /// The file's first few ms have no sound before them to be an onset out
    /// of: missing sound is not silence.
    #[test]
    fn a_click_in_the_first_window_is_still_found() {
        let n = 3 * SR as usize;
        let mut x = Vec::with_capacity(n * 2);
        for i in 0..n {
            let s = 0.2 * (2.0 * std::f32::consts::PI * 80.0 * i as f32 / SR as f32).sin();
            x.push(s);
            x.push(s);
        }
        for c in 0..2 {
            x[100 * 2 + c] += 0.4;
        }
        let r = run(&x);
        assert_eq!(r.clicks, 1, "{r:?}");
        assert_eq!(r.onsets, 0, "{r:?}");
    }

    /// An onset set aside beside a click that is kept still counts.
    #[test]
    fn an_onset_beside_a_kept_click_is_counted() {
        let n = 6 * SR as usize;
        let at = 129 * 1_024 + 2 + 600;
        let mut x = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f32 / SR as f32;
            let mut l = 0.002 * (2.0 * std::f32::consts::PI * 50.0 * t).sin();
            if i >= at {
                let u = (i - at) as f32 / SR as f32;
                l += 0.4 * (2.0 * std::f32::consts::PI * 180.0 * u).cos();
            }
            let mut r = 0.03 * (2.0 * std::f32::consts::PI * 80.0 * t).sin();
            if i == at + 200 {
                r += 0.2;
            }
            x.push(l);
            x.push(r);
        }
        let r = run(&x);
        assert_eq!(r.clicks, 1, "{r:?}");
        assert!(r.onsets >= 1, "{r:?}");
    }

    /// Drum hits: sharp attacks in otherwise quiet sound.
    #[test]
    fn drum_hits_are_not_clicks() {
        let mut rng = Lcg(11);
        let n = 8 * SR as usize;
        let mut x = vec![0.0f32; n * 2];
        for i in 0..n {
            let s = 0.05 * (2.0 * std::f32::consts::PI * 110.0 * i as f32 / SR as f32).sin();
            x[i * 2] = s;
            x[i * 2 + 1] = s;
        }
        // A recorded drum: band-limited (one-pole low-pass, ~5 kHz), with an
        // attack of a millisecond or two, not one sample.
        let mut lp = 0.0f32;
        for beat in 0..16 {
            let start = beat * SR as usize / 2;
            for k in 0..(SR as usize / 10) {
                let attack = (k as f32 / 66.0).min(1.0);
                let env = attack * (-(k as f32) / 600.0).exp();
                lp += 0.5 * (rng.next() - lp);
                let s = env * 0.6 * lp;
                x[(start + k) * 2] += s;
                x[(start + k) * 2 + 1] += s;
            }
        }
        let r = run(&x);
        assert_eq!(r.clicks, 0, "{r:?}");
    }

    /// A master clipped flat at full scale has sharp corners everywhere.
    #[test]
    fn clipping_is_not_a_click() {
        let mut x = song(6.0);
        x.iter_mut().for_each(|v| *v = (*v * 4.0).clamp(-1.0, 1.0));
        assert_eq!(run(&x).clicks, 0);
    }

    #[test]
    fn findings_stop_at_the_cap_but_the_count_goes_on() {
        let mut x = song(60.0);
        for k in 0..60 {
            zero(&mut x, 0.5 + k as f32 * 0.9, 100);
        }
        let r = run(&x);
        assert!(r.gaps >= 55, "{}", r.gaps);
        assert_eq!(r.findings.len(), MAX_FINDINGS);
    }

    #[test]
    fn labels_are_distinct_and_stable() {
        assert_eq!(SoundShape::Gap.label(), "gap");
        assert_eq!(SoundShape::Click.label(), "click");
        let clean = SoundReport::default();
        let damaged = SoundReport {
            gaps: 1,
            ..Default::default()
        };
        let error = SoundReport {
            error: Some("x".into()),
            ..Default::default()
        };
        assert_eq!(
            [clean.label(), damaged.label(), error.label()],
            ["clean", "damaged", "error"]
        );
    }

    fn wav(x: &[f32], rate: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF\xff\xff\xff\xffWAVE");
        b.extend_from_slice(b"fmt \x10\x00\x00\x00");
        b.extend_from_slice(&3u16.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&(rate * 8).to_le_bytes());
        b.extend_from_slice(&8u16.to_le_bytes());
        b.extend_from_slice(&32u16.to_le_bytes());
        b.extend_from_slice(b"LIST\x04\x00\x00\x00INFO");
        b.extend_from_slice(b"data\xff\xff\xff\xff");
        for v in x {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b
    }

    #[test]
    fn a_wav_stream_is_read_through_its_chunks() {
        let mut x = song(6.0);
        zero(&mut x, 2.0, 200);
        let r = analyse_wav(std::io::Cursor::new(wav(&x, SR))).unwrap();
        assert_eq!(r.gaps, 1, "{r:?}");
        assert_eq!(r.decoded_ms, 6_000);
    }

    #[test]
    fn a_stream_that_is_not_wav_is_an_error() {
        assert!(analyse_wav(std::io::Cursor::new(b"not a wav file at all".to_vec())).is_err());
    }

    fn have_ffmpeg() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    /// End to end through a lossy encode, as a CD rip would be: the dropout
    /// survives the MP3 encoder smeared at its edges, and is still found.
    #[tokio::test]
    async fn a_dropout_survives_an_mp3_encode_and_is_found() {
        if !have_ffmpeg() {
            eprintln!("skipping: no ffmpeg on PATH");
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let mut x = song(10.0);
        zero(&mut x, 5.0, 150);
        let src = dir.path().join("in.wav");
        std::fs::write(&src, wav(&x, SR)).unwrap();
        let mp3 = dir.path().join("rip.mp3");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&src)
            .args(["-c:a", "libmp3lame", "-b:a", "192k"])
            .arg(&mp3)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("skipping: this ffmpeg cannot encode MP3");
            return;
        }
        let r = check_sound("ffmpeg", &mp3, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(r.error, None);
        assert_eq!(r.gaps, 1, "{r:?}");
        assert!(r.findings[0].start_ms.abs_diff(5_000) < 60, "{r:?}");
        assert!(r.decoded_ms >= 9_900, "{r:?}");

        let clean = dir.path().join("clean.mp3");
        std::fs::write(&src, wav(&song(10.0), SR)).unwrap();
        std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&src)
            .args(["-c:a", "libmp3lame", "-b:a", "192k"])
            .arg(&clean)
            .status()
            .unwrap();
        let r = check_sound("ffmpeg", &clean, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(!r.is_damaged(), "{r:?}");
    }

    #[tokio::test]
    async fn a_file_that_will_not_decode_is_an_error_not_damage() {
        if !have_ffmpeg() {
            eprintln!("skipping: no ffmpeg on PATH");
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let bad = dir.path().join("bad.mp3");
        std::fs::write(&bad, b"this is not audio").unwrap();
        let r = check_sound("ffmpeg", &bad, Duration::from_secs(30))
            .await
            .unwrap();
        assert!(r.error.is_some(), "{r:?}");
        assert!(!r.is_damaged());
        assert_eq!(r.label(), "error");
    }

    #[tokio::test]
    async fn a_missing_binary_is_no_answer() {
        let err = check_sound(
            "/nonexistent/ffmpeg",
            Path::new("/x.mp3"),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SoundError::Spawn { .. }), "{err}");
    }
}
