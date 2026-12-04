//! pharos-transcode — ffmpeg subprocess wrapper producing a byte stream
//! the HTTP layer can pipe to the client.
//!
//! V6: a crashed ffmpeg child must never bring the server down. The
//! `TranscodeStream` returned here propagates failures as `Err` items
//! on the stream; the calling handler decides whether to close the
//! response or retry. `Drop` kills the child so abandoned transcodes
//! don't leak processes.
//!
//! V12: the public API takes a plain `Path` + `TranscodeOptions` —
//! no IO traits leak into core. Transcoder swap (e.g. a future GPU-
//! accelerated impl) happens at the wiring layer.

pub mod admission;
pub mod audio_features;
pub mod backend;
pub mod burned_text;
pub mod capability;
pub mod copy_fmp4;
pub mod copy_surface;
pub mod deep_check;
pub mod device;
pub mod fingerprint;
pub mod hwaccel;
pub mod integrity;
#[cfg(unix)]
pub mod libav;
pub mod options;
pub mod output_size;
pub mod picture_area;
#[cfg(unix)]
pub mod probe;
pub mod protocol;
pub mod rate_store;
pub mod resident_preflight;
pub mod scheduler;
pub mod segment;
pub mod sound_check;
pub mod stage_timing;
pub mod subtitle_signals;
pub mod subwin;
#[cfg(unix)]
pub mod worker;

#[cfg(feature = "backend-lib")]
pub use backend::LibBackend;
#[cfg(feature = "backend-spawn")]
pub use backend::SpawnBackend;
pub use backend::{BackendError, FfmpegBackend, ProbeJson, SubtitleFormat, WaveformPoint};
pub use capability::{EncodeAccel, RelCost, ServerEncodeCapabilities, VideoEncodeCap};
pub use hwaccel::HwAccel;
pub use options::{
    per_eye_layout, stereo_mono_filter, AudioCodec, Container, FillerSpec, MuxedAudio, Output3D,
    RenditionKey, SourceCodec, StereoOutput, Tonemap, TonemapOutput, TranscodeOptions, VideoCodec,
};
pub use output_size::{OutputSize, ScaleReason, SizeLimits};
pub use segment::{
    AudioDelivery, ContinuousAudio, SegmentAudio, SegmentContainer, SegmentOpts, SegmentVideo,
};

use bytes::Bytes;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::AsyncRead;
use tokio::process::{Child, ChildStdout, Command};
use tokio_util::io::ReaderStream;
use tracing::instrument;

#[derive(Debug, thiserror::Error)]
pub enum TranscodeError {
    #[error("spawn ffmpeg: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("ffmpeg stdout not captured")]
    NoStdout,
    #[error("invalid path: not utf-8")]
    NonUtf8Path,
}

#[derive(Debug, Clone)]
pub struct FfmpegTranscoder {
    ffmpeg_bin: PathBuf,
    hwaccel: HwAccel,
}

impl Default for FfmpegTranscoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FfmpegTranscoder {
    pub fn new() -> Self {
        Self {
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            hwaccel: HwAccel::Off,
        }
    }

    pub fn with_binary(p: impl Into<PathBuf>) -> Self {
        Self {
            ffmpeg_bin: p.into(),
            hwaccel: HwAccel::Off,
        }
    }

    /// P14 — attach a hardware encoder. `HwAccel::Off` keeps the
    /// software libx264/libx265 path; anything else swaps the `-c:v`
    /// to the matching platform encoder for h264 / hevc targets.
    pub fn with_hwaccel(mut self, accel: HwAccel) -> Self {
        self.hwaccel = accel;
        self
    }

    pub fn hwaccel(&self) -> HwAccel {
        self.hwaccel
    }

    pub fn binary(&self) -> &Path {
        &self.ffmpeg_bin
    }

    /// Spawn an ffmpeg transcode and return a stream of its stdout bytes.
    /// The returned `TranscodeStream` owns the child; dropping it sends
    /// `SIGKILL` to the subprocess.
    #[instrument(skip(self), fields(ffmpeg = %self.ffmpeg_bin.display(), input = %input.display()))]
    pub async fn transcode(
        &self,
        input: &Path,
        opts: &TranscodeOptions,
    ) -> Result<TranscodeStream, TranscodeError> {
        let input_str = input.to_str().ok_or(TranscodeError::NonUtf8Path)?;
        let args = build_args_for_device(
            input_str,
            opts,
            hwaccel_to_device(self.hwaccel),
            "pipe:1",
            crate::DecodeOffload::Allowed,
            // This legacy inline path never reaches the scheduler/worker
            // boundary `TranscodeOptions::filler` is skipped across, so
            // reading it straight off `opts` here is the one place that is
            // still correct — see that field's doc comment.
            opts.filler,
        );
        let mut cmd = Command::new(&self.ffmpeg_bin);
        cmd.args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(TranscodeError::Spawn)?;
        let stdout = child.stdout.take().ok_or(TranscodeError::NoStdout)?;
        Ok(TranscodeStream::new(child, stdout))
    }
}

/// Owned byte stream over a running ffmpeg child. Implements `AsyncRead`
/// (forwarding to the child's stdout). The owned `KillGuard` ensures
/// dropping the stream kills the subprocess (V6).
pub struct TranscodeStream {
    _kill_guard: KillGuard,
    stdout: ChildStdout,
}

impl TranscodeStream {
    fn new(child: Child, stdout: ChildStdout) -> Self {
        Self {
            _kill_guard: KillGuard(Some(child)),
            stdout,
        }
    }

    /// Reap the ffmpeg child and return its exit status.
    ///
    /// EOF on stdout is NOT success: a child that dies mid-encode — OOM-killed,
    /// signalled, or exiting non-zero after a decode error — closes the pipe
    /// exactly like one that finished, so a reader that stops at EOF cannot
    /// tell a complete segment from a truncated one. A caller that persists the
    /// bytes (the segment cache) must check this before treating the output as
    /// a finished segment, or it caches a truncated file under a key it will
    /// then serve forever.
    ///
    /// Call after draining stdout to EOF; the child has already exited or is
    /// about to, so this does not block meaningfully.
    pub async fn wait(self) -> std::io::Result<std::process::ExitStatus> {
        let Self {
            mut _kill_guard,
            stdout,
        } = self;
        // Drop the read end first so the child is never blocked writing into a
        // full pipe while we wait for it.
        drop(stdout);
        match _kill_guard.0.take() {
            Some(mut child) => child.wait().await,
            // Already reaped — nothing left to report.
            None => Err(std::io::Error::other("transcode child already reaped")),
        }
    }

    /// Wrap stdout in a `ReaderStream` to feed HTTP frameworks that
    /// expect `Stream<Item = io::Result<Bytes>>`. The kill guard is
    /// moved into the stream so the subprocess outlives the consumer
    /// for exactly as long as the stream itself lives.
    pub fn into_stream(self) -> impl futures_core::Stream<Item = std::io::Result<Bytes>> {
        let Self {
            _kill_guard: guard,
            stdout,
        } = self;
        OwningStream {
            _child: guard,
            inner: ReaderStream::new(stdout),
        }
    }
}

impl AsyncRead for TranscodeStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let stdout = unsafe { &mut self.get_unchecked_mut().stdout };
        Pin::new(stdout).poll_read(cx, buf)
    }
}

struct OwningStream<S> {
    _child: KillGuard,
    inner: S,
}

struct KillGuard(Option<Child>);

impl Drop for KillGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.start_kill();
        }
    }
}

impl<S> futures_core::Stream for OwningStream<S>
where
    S: futures_core::Stream + Unpin,
{
    type Item = S::Item;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

/// Escape a filesystem path for use as an ffmpeg filtergraph option value —
/// the `subtitles=filename=…` argument of the text-burn chain.
///
/// ffmpeg parses a filter option value through TWO independent levels: the
/// filtergraph tokenizer (splits filters on `,`/`;`, options on `:`, pads on
/// `[`/`]`) AND the per-option value parser (which itself treats `'` as a quote
/// and `\` as an escape). A SINGLE level of escaping is therefore not enough:
/// an apostrophe in a real path (`Ocean's.mkv`) survives level 1, then the
/// option parser reads it as an opening quote and swallows the remainder of the
/// argument — `:si=N` included — while dropping the quote character itself
/// (verified live: the file `it's a.mkv` opened as `its a.mkv:si=0`). So each
/// special is escaped twice: once for the option-value layer, then again for
/// the filtergraph layer. Verified empirically in `tests/it_analysis/subtitle_burn_ass.rs`
/// / the Task-7 spike against a path holding a space, `[`, `]`, `,`, and `'`
/// (which produces e.g. `it\\\'s` and `\[x\]\,1`, both of which ffmpeg 8.1
/// accepts and opens correctly).
fn ffmpeg_filter_escape(path: &str) -> String {
    fn escape_layer(s: &str, specials: &[char]) -> String {
        let mut out = String::with_capacity(s.len() + 8);
        for c in s.chars() {
            if specials.contains(&c) {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }
    // Level 2 — the option-value parser: backslash, quote, and the `:` that
    // ends the option value.
    let l2 = escape_layer(path, &['\\', '\'', ':']);
    // Level 1 — the filtergraph tokenizer: backslash, quote, and the graph
    // delimiters. This re-escapes the backslashes level 2 introduced so they
    // survive to reach the option parser.
    escape_layer(&l2, &['\\', '\'', '[', ']', ',', ';'])
}

/// Emit the video filter arguments. Three shapes (a burn on packed 3D that
/// keeps its layout is a fourth, V234: the frame is split into its two eyes,
/// each eye gets its own copy of the subtitle, and `hstack`/`vstack` rejoins
/// them, always as a `-filter_complex` that owns the maps):
///
/// - No burn — a plain `-vf` chain (or nothing when the chain is empty).
/// - IMAGE subtitle burn (B40) — a `-filter_complex` overlaying the bitmap
///   subtitle stream onto the video before the rest of the chain:
///   `[0:v:0][0:s:N]overlay=eof_action=pass[,rest][vout]`. `overlay` is the
///   only ffmpeg path that renders bitmap subs (PGS/VOBSUB/DVB); libass'
///   `subtitles=` is text-only and aborts a PGS burn with "Only text based
///   subtitles are currently supported" (Film BA's PGS track 500'd every
///   segment). A `-filter_complex` disables default stream selection, so the
///   video (`[vout]`) and audio maps are emitted here.
/// - TEXT/ASS subtitle burn (Task 7) — a plain `-vf subtitles=filename=…:si=N`
///   chain. libass rasterizes the text/ASS events and auto-loads the source's
///   embedded attachment fonts. Because the `subtitles` filter opens a SECOND
///   demuxer at t=0 and renders by frame PTS, a mid-file segment (input-seek
///   `-ss START` before `-i`) needs its frame PTS lifted to ABSOLUTE time or
///   the wrong (from-zero) cue renders. `setpts=PTS+START/TB … setpts=PTS-…`
///   brackets the filter so it sees absolute PTS (correct cue) while the OUTPUT
///   stays zero-based — leaving `-t DUR` and the muxer's `-output_ts_offset`
///   timing untouched (`-copyts` instead would make output PTS absolute and
///   collapse `-t` to ~0 frames — verified in `tests/it_analysis/subtitle_burn_ass.rs`). A
///   plain `-vf` (single input) keeps ffmpeg default stream selection, so NO
///   maps are emitted here; the caller's normal audio-map path handles an
///   explicit audio track.
///
/// The `si=N` and `[0:s:N]` indices share the same subtitle-relative meaning.
// A private arg-marshalling helper for the burn filter chain; the parameters
// are all distinct scalars threaded straight from `TranscodeOptions`, so a
// wrapper struct would only add indirection.
#[allow(clippy::too_many_arguments)]
fn push_video_filters(
    a: &mut Vec<String>,
    vf_parts: &[String],
    burn_subtitle_stream_index: Option<u32>,
    burn_is_text: bool,
    input: &str,
    start_seconds: Option<f64>,
    audio_source_stream_index: Option<u32>,
    burn_ass_path: Option<&Path>,
    burn_fonts_dir: Option<&Path>,
    // The segment's audio is copied from a second input, so the image-burn
    // graph must map it from there rather than from the source.
    muxed_audio: bool,
    mono_filter: Option<&str>,
    per_eye: Option<pharos_core::Video3DFormat>,
    // HDR to SDR mapping (`Tonemap::filters`). It runs on the decoded frames,
    // before any subtitle is drawn, so libass colours are not pushed through
    // the PQ curve. The per-eye 3D burn graphs run it on the whole frame ahead
    // of the split, so neither eye's subtitle copy sees it either.
    tonemap: Option<&str>,
    // Output downscale (`OutputSize::software_filter`). Runs first on the
    // decoded frame, ahead of the tonemap and the subtitle burn, so both work
    // on the small frame and libass draws at output size. A BITMAP burn is the
    // exception: its overlay is positioned in source pixels, so the scale
    // follows it instead.
    scale: Option<&str>,
) {
    let layout = per_eye.and_then(per_eye_layout);
    let image_burn = burn_subtitle_stream_index.is_some() && !burn_is_text;
    let owned_tail: Vec<String>;
    let (head_scale, vf_parts): (Option<&str>, &[String]) = match (scale, image_burn) {
        (Some(sc), true) => {
            owned_tail = std::iter::once(sc.to_string())
                .chain(vf_parts.iter().cloned())
                .collect();
            (None, owned_tail.as_slice())
        }
        (sc, false) => (sc, vf_parts),
        (None, true) => (None, vf_parts),
    };
    // Per-eye graphs run the head once on the whole frame ahead of the split.
    let tonemap_owned: Option<String> = match (head_scale, tonemap) {
        (Some(sc), Some(t)) if layout.is_some() => Some(format!("{sc},{t}")),
        (Some(sc), None) if layout.is_some() => Some(sc.to_string()),
        _ => tonemap.map(str::to_string),
    };
    let tonemap = tonemap_owned.as_deref();
    let pre_joined: Option<String> = match (layout.is_some(), mono_filter, tonemap, head_scale) {
        (false, m, t, sc) => {
            let parts: Vec<&str> = [sc, m, t].into_iter().flatten().collect();
            (!parts.is_empty()).then(|| parts.join(","))
        }
        _ => mono_filter.map(str::to_string),
    };
    let mono_filter = pre_joined.as_deref();
    match (burn_subtitle_stream_index, burn_is_text) {
        (Some(si), true) => {
            // Prefer the small pre-extracted `.ass` sidecar: ffmpeg's
            // `subtitles` filter opens a SECOND demuxer on `filename=` at init —
            // ONCE PER SEGMENT — and reads the WHOLE container to gather subtitle
            // packets + embedded fonts, so pointing it at the multi-GB NFS source
            // re-demuxes the entire file every 6 s segment (the documented
            // whole-file-demux stutter). The sidecar is a single-track `.ass`
            // (NO `si=`) whose events keep the source's ABSOLUTE times, so the
            // `setpts` sandwich below is unchanged. `:fontsdir=` hands libass the
            // extracted embedded fonts. When no sidecar was produced, fall back
            // to `filename=<source>:si=N` so a burn degrades (slower) not breaks.
            let subtitles = match burn_ass_path {
                Some(ass) => {
                    let esc = ffmpeg_filter_escape(&ass.to_string_lossy());
                    let mut s = format!("subtitles=filename={esc}");
                    if let Some(dir) = burn_fonts_dir {
                        let fesc = ffmpeg_filter_escape(&dir.to_string_lossy());
                        s.push_str(&format!(":fontsdir={fesc}"));
                    }
                    s
                }
                None => {
                    let esc = ffmpeg_filter_escape(input);
                    format!("subtitles=filename={esc}:si={si}")
                }
            };
            if let Some(l) = layout {
                // V234 — one copy of the subtitle per eye. The seek sandwich
                // wraps the whole graph: both branches come off one split, so
                // they share the same shifted clock.
                let start = start_seconds.filter(|s| *s > 0.0);
                let mut graph = String::from("[0:v:0]");
                if let Some(t) = tonemap {
                    graph.push_str(t);
                    graph.push(',');
                }
                if let Some(start) = start {
                    graph.push_str(&format!("setpts=PTS+{start:.6}/TB,"));
                }
                graph.push_str("split=2[e0][e1]");
                for (i, crop) in l.eye_crops.iter().enumerate() {
                    let mut eye = vec![(*crop).to_string()];
                    eye.extend(l.unsqueeze.map(str::to_string));
                    eye.push(subtitles.clone());
                    eye.extend(l.squeeze.map(str::to_string));
                    graph.push_str(&format!(";[e{i}]{}[o{i}]", eye.join(",")));
                }
                graph.push_str(&format!(";[o0][o1]{}", l.stack));
                if let Some(start) = start {
                    graph.push_str(&format!(",setpts=PTS-{start:.6}/TB"));
                }
                push_filter_complex(a, graph, vf_parts, muxed_audio, audio_source_stream_index);
                return;
            }
            let mut chain: Vec<String> = Vec::new();
            if let Some(mf) = mono_filter {
                chain.push(mf.to_string());
            }
            match start_seconds {
                Some(start) if start > 0.0 => {
                    chain.push(format!("setpts=PTS+{start:.6}/TB"));
                    chain.push(subtitles);
                    chain.push(format!("setpts=PTS-{start:.6}/TB"));
                }
                _ => chain.push(subtitles),
            }
            // Any hardware-upload / format filters (VAAPI: format=nv12,hwupload)
            // chain AFTER the software rasterization.
            chain.extend(vf_parts.iter().cloned());
            a.push("-vf".into());
            a.push(chain.join(","));
        }
        (Some(si), false) => {
            let mut graph = String::new();
            if let Some(l) = layout {
                // V234 — the bitmap track is copied once per eye, each copy
                // overlaid on its own (unsqueezed) eye.
                let tonemap_head = tonemap.map(|t| format!("{t},")).unwrap_or_default();
                graph.push_str(&format!(
                    "[0:v:0]{tonemap_head}split=2[e0][e1];[0:s:{si}]split=2[s0][s1]"
                ));
                for (i, crop) in l.eye_crops.iter().enumerate() {
                    let mut eye = vec![(*crop).to_string()];
                    eye.extend(l.unsqueeze.map(str::to_string));
                    graph.push_str(&format!(
                        ";[e{i}]{}[b{i}];[b{i}][s{i}]overlay=eof_action=pass",
                        eye.join(",")
                    ));
                    if let Some(sq) = l.squeeze {
                        graph.push(',');
                        graph.push_str(sq);
                    }
                    graph.push_str(&format!("[o{i}]"));
                }
                graph.push_str(&format!(";[o0][o1]{}", l.stack));
                push_filter_complex(a, graph, vf_parts, muxed_audio, audio_source_stream_index);
                return;
            }
            let overlay_in = if let Some(mf) = mono_filter {
                graph.push_str(&format!("[0:v:0]{mf}[v0];[v0]"));
                "[0:s:"
            } else {
                "[0:v:0][0:s:"
            };
            graph.push_str(&format!("{overlay_in}{si}]overlay=eof_action=pass"));
            push_filter_complex(a, graph, vf_parts, muxed_audio, audio_source_stream_index);
        }
        (None, _) => {
            let mut chain: Vec<String> = Vec::new();
            if let Some(mf) = mono_filter {
                chain.push(mf.to_string());
            }
            chain.extend(vf_parts.iter().cloned());
            if !chain.is_empty() {
                a.push("-vf".into());
                a.push(chain.join(","));
            }
        }
    }
}

/// Emits a burn `-filter_complex` ending in `[vout]`, with `vf_parts` (VAAPI
/// upload etc.) chained once after the graph, plus the video and audio maps a
/// `-filter_complex` makes mandatory.
fn push_filter_complex(
    a: &mut Vec<String>,
    mut graph: String,
    vf_parts: &[String],
    muxed_audio: bool,
    audio_source_stream_index: Option<u32>,
) {
    if !vf_parts.is_empty() {
        graph.push(',');
        graph.push_str(&vf_parts.join(","));
    }
    graph.push_str("[vout]");
    a.push("-filter_complex".into());
    a.push(graph);
    a.push("-map".into());
    a.push("[vout]".into());
    a.push("-map".into());
    a.push(match (muxed_audio, audio_source_stream_index) {
        (true, _) => "1:a:0".into(),
        (false, Some(i)) => format!("0:a:{i}"),
        (false, None) => "0:a:0?".into(),
    });
}

#[cfg(test)]
fn build_args(input: &str, opts: &TranscodeOptions) -> Vec<String> {
    build_args_for_device(
        input,
        opts,
        crate::protocol::DeviceId::Cpu,
        "pipe:1",
        crate::DecodeOffload::Allowed,
        None,
    )
}

/// Map a legacy `HwAccel` selection to a concrete `DeviceId` (GPU
/// ordinal 0). `Off`/`Auto` → CPU (software).
fn hwaccel_to_device(h: HwAccel) -> crate::protocol::DeviceId {
    match h {
        HwAccel::Off | HwAccel::Auto => crate::protocol::DeviceId::Cpu,
        a => crate::protocol::DeviceId::hw(a, 0),
    }
}

/// How far BEFORE a mid-file start position the decoder is seeded, in
/// seconds, before the surplus is trimmed back off on the output side.
///
/// A segment is an independent `ffmpeg -ss START -t DUR` run whose decoder
/// starts cold at `START`. ffmpeg seeks to the nearest point the container
/// index advertises as a random-access point; when that index is wrong, the
/// HEVC decoder cannot reconstruct the reference picture set there
/// ("Could not find ref with POC -41" / "Error constructing the frame RPS")
/// and silently discards frames until it reaches a genuine recovery point —
/// while still exiting 0.
///
/// 10 s restored every short segment measured on the source that surfaced
/// this (9 of 43 sampled segments short, two with no video at all). This is
/// deliberately larger than that: the same file's widest gap between real
/// recovery points is 26.4 s, so a value tuned to the examples in hand would
/// be tuned to a sample, not to the source. Segments that still come up
/// short are caught downstream rather than served.
pub const DECODE_PREROLL_SECONDS: f64 = 15.0;

/// The preroll used to re-attempt a segment that came back short of frames:
/// the default did not reach a point the decoder could genuinely start from.
/// Sized past the widest gap between real recovery points measured on the
/// source that surfaced this (26.4 s).
pub const DECODE_PREROLL_RETRY_SECONDS: f64 = 45.0;

/// The media timescale every fragmented-MP4 HLS segment is muxed on.
///
/// A rendition's segments are decoded under ONE shared init segment, so the
/// `mdhd` timescale in that init is the divisor the player applies to EVERY
/// segment's `tfdt` and sample durations. The timescale therefore cannot be
/// allowed to vary per segment — and left to itself it does: the software
/// encoder's `-enc_time_base 1:90000` yields a 90000 track while a hardware
/// encode pinned with `-r 24000/1001` yields 24000. The scheduler load-balances
/// one session's segments across both, so the segments that landed on the other
/// device are read on the wrong clock and stretch by the ratio (measured live:
/// 90000/24000 = 3.75x, a segment at 42 s claiming 157 s).
///
/// 90000 is the MPEG 90 kHz clock the mpegts segments already use, and it
/// divides no frame rate exactly — timestamps round to under 3 µs.
pub const FMP4_TRACK_TIMESCALE: u32 = 90_000;

/// B228 — frame rate for a filler window's `lavfi` `color` source when
/// `TranscodeOptions::source_frame_rate` is unknown. 24000/1001 (23.976 fps)
/// is the most common film/TV cadence in this library; an unknown rate is
/// rare (it comes off `SegmentWindow::rate()`, itself sourced from the
/// probed container) and any reasonable constant frame rate here still
/// produces a segment of the requested WALL-CLOCK duration — `-t` crops it —
/// so this only ever affects how many (identical, black) frames that
/// duration is divided into.
const FILLER_FALLBACK_RATE: &str = "24000/1001";

/// Sample rate for a filler window's `anullsrc` silence. 48 kHz is the
/// standard rate every target codec here (AAC/Opus) accepts natively, so it
/// needs no resampling and never mismatches a real segment's own rate — nothing
/// downstream keys audio timing off the SOURCE rate the way video keys off
/// `source_frame_rate`.
const FILLER_AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;

/// Channel layout for a filler window's `anullsrc` silence. Stereo, matching
/// the downmix every AAC/Opus segment encode already forces (see the `-ac 2`
/// note beside the real `match opts.audio` block below) — a filler must not
/// carry MORE channels than the real encode it substitutes for.
const FILLER_AUDIO_CHANNEL_LAYOUT: &str = "stereo";

/// Where ffmpeg is told to write its machine-readable progress report for a
/// file output — `frame=` and `out_time_us=`, which say how much the encoder
/// actually produced. A decoder that silently drops frames still exits 0, so
/// this is the only in-band signal that a segment came up short.
pub fn progress_sidecar_path(output: &Path) -> PathBuf {
    let mut s = output.as_os_str().to_os_string();
    s.push(".progress");
    PathBuf::from(s)
}

/// Whether a job's SOURCE DECODE runs on the GPU — and when it does not, why.
///
/// pharos chose hardware ENCODERS long before it emitted `-hwaccel`, so a
/// "GPU transcode" still carried every frame of source decode on the CPU. The
/// flag now exists, but a deployment serving everything from software decode
/// looks exactly like one doing GPU decode: the only thing recorded was the
/// DEVICE a job ran on, and a job on `Nvenc:0` may still decode in software.
/// Measured on the deployment, NVENC's median encode was 2932 ms against the
/// CPU's 3555 ms — a gap far too small for an offloaded decode, and no signal
/// existed that could say whether the flag had engaged.
///
/// This is the ONE place that decides it. [`ffmpeg_transcode_args`] emits
/// `-hwaccel` from this verdict and the scheduler reports the same value, so
/// "what ffmpeg was told" and "what the dashboard says" cannot drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeAccel {
    /// Decoding on the GPU, via this ffmpeg `-hwaccel` name.
    Gpu { name: &'static str },
    /// Nothing to accelerate: `-c:v copy` decodes no frames, and an audio-only
    /// job has no video decoder at all.
    NoVideoDecode,
    /// The scheduler placed this job on the CPU, so there is no device to
    /// decode on. The interesting case — it means capacity, cooldown or a
    /// transient failure pushed a decode that COULD have been offloaded onto
    /// software.
    SoftwareDevice,
    /// A hardware device whose accel carries no decode side (`HwAccel::Off` /
    /// `Auto` have no `-hwaccel` name).
    NoDecoderForAccel,
    /// The device is real and has a decoder, but nothing proved it can decode
    /// THIS source codec — so the decode stays in software.
    ///
    /// The interesting failure this prevents: a 10-bit AV1 file placed on a
    /// GTX 1070, whose Pascal silicon has H.264/HEVC/VP9 decode blocks and no
    /// AV1 one. See [`DecodeOffload`].
    NotProvenDecodable,
}

/// A downscaled NVENC job whose frames can stay on the GPU: NVDEC decodes to
/// cuda frames, `scale_cuda` shrinks them, NVENC reads them there. Only a plain
/// H.264/HEVC re-encode qualifies: the tonemap, subtitle burn and 3D crop
/// filters all need system-memory frames.
fn cuda_scale_applies(opts: &TranscodeOptions, device: crate::protocol::DeviceId) -> bool {
    use crate::protocol::DeviceId;
    matches!(
        device,
        DeviceId::Hw {
            accel: HwAccel::Nvenc,
            ..
        }
    ) && opts.output_size.is_some()
        && matches!(opts.video, Some(VideoCodec::H264 | VideoCodec::H265))
        && opts.tonemap.is_off()
        && opts.burn_subtitle_stream_index.is_none()
        && opts.active_stereo_mono_filter().is_none()
        && opts.per_eye_burn_format().is_none()
}

impl DecodeAccel {
    /// The verdict for `opts` placed on `device`, given whether the caller
    /// established that this device can decode this source (`offload`).
    pub fn of(
        opts: &TranscodeOptions,
        device: crate::protocol::DeviceId,
        offload: DecodeOffload,
    ) -> Self {
        use crate::protocol::DeviceId;
        if opts.video.is_none() || matches!(opts.video, Some(VideoCodec::Copy)) {
            return Self::NoVideoDecode;
        }
        if !matches!(device, DeviceId::Hw { .. }) {
            return Self::SoftwareDevice;
        }
        // The hardware gate is load-bearing, not decoration. Measured against
        // ffmpeg 8.1: with the device missing, ffmpeg reports `Device creation
        // failed` and exits 255 rather than falling back, so emitting
        // `-hwaccel` speculatively would break every transcode on a box
        // without the device.
        //
        // This used to continue: "with the device present but the codec
        // unsupported by its decoder it falls back to software and exits 0 —
        // which is why an odd codec on a real GPU is safe." That was written
        // down as a measurement and it is FALSE. On 2026-08-01 a 10-bit AV1
        // source on a real, healthy GTX 1070 produced `hwaccel initialisation
        // returned error`, a decode error rate of 1.0, and a job that failed —
        // no software fallback, no exit 0. The claim was probably measured on
        // VAAPI, where the fallback does happen; it does not generalise to
        // NVDEC, and nothing here was ever codec-aware enough to notice.
        //
        // So the safety now comes from evidence rather than from that
        // assertion: `offload` carries a boot-time trial decode's answer for
        // this exact (source codec, device) pair.
        if matches!(offload, DecodeOffload::Denied) {
            return Self::NotProvenDecodable;
        }
        // CPU crop / setsar in stereo_mono_filter cannot consume GPU-resident
        // cuda frames when hwaccel is active; fall back to software decode (B240).
        // The output downscale is a CPU `scale` for the same reason, unless it
        // can run as `scale_cuda` on the frames NVDEC already holds.
        if (opts.active_stereo_mono_filter().is_some()
            || opts.per_eye_burn_format().is_some()
            || (opts.output_size.is_some() && !cuda_scale_applies(opts, device)))
            && matches!(
                device,
                DeviceId::Hw {
                    accel: HwAccel::Nvenc,
                    ..
                }
            )
        {
            return Self::NoDecoderForAccel;
        }
        // The tonemap chain is zscale/tonemap on system-memory frames, and the
        // same CPU-filter hazard as B240 applies to every encoder, not only
        // NVENC; software decode is the only decode all of them agree on.
        if !opts.tonemap.is_off() {
            return Self::NoDecoderForAccel;
        }
        match device.hwaccel().decoder_hwaccel() {
            Some(name) => Self::Gpu { name },
            None => Self::NoDecoderForAccel,
        }
    }

    /// The verdict for a job that will run `pipeline`. The GPU tonemap route
    /// decodes on Vulkan whatever [`DecodeAccel::of`] says for the CPU chain
    /// (which refuses a tonemap job), so what is reported must follow the
    /// argv: `gpu:vulkan`, label `gpu`. Every other pipeline is
    /// [`DecodeAccel::of`] unchanged.
    pub fn for_pipeline(
        opts: &TranscodeOptions,
        device: crate::protocol::DeviceId,
        offload: DecodeOffload,
        pipeline: VaapiPipeline,
        has_filler: bool,
    ) -> Self {
        if pipeline == VaapiPipeline::GpuTonemap
            && gpu_tonemap_argv_applies(opts, device, offload, has_filler)
        {
            return Self::Gpu { name: "vulkan" };
        }
        Self::of(opts, device, offload)
    }

    /// Whether source decode is offloaded.
    pub fn is_gpu(self) -> bool {
        matches!(self, Self::Gpu { .. })
    }

    /// Stable, bounded label for a metric/log field. A dashboard and its
    /// alerts key on these strings — renaming one breaks them silently, so
    /// they are asserted distinct in a test.
    pub fn label(self) -> &'static str {
        match self {
            Self::Gpu { .. } => "gpu",
            Self::NoVideoDecode => "no_video_decode",
            Self::SoftwareDevice => "software_device",
            Self::NoDecoderForAccel => "no_decoder_for_accel",
            Self::NotProvenDecodable => "not_proven_decodable",
        }
    }
}

/// Whether a job may offload its SOURCE DECODE to the device it was placed on.
///
/// A named type, not a `bool`, because it is decided in one process and
/// consumed in another. The server holds the boot-time decode probe
/// ([`probe::probe_decodable_codecs`]) and the device table it answered into;
/// the transcode worker is a separate process with no capability table of its
/// own, and no way to re-derive this. It therefore travels on [`protocol::JobSpec`]
/// alongside the device, and every argv builder takes it explicitly so that
/// "nobody decided" is a compile error rather than a silent `Allowed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DecodeOffload {
    /// A trial decode proved this device handles this source codec.
    Allowed,
    /// It did not — or the source codec is unknown, or nobody asked. Decode in
    /// software; the encoder still runs on the device.
    Denied,
}

/// Which ffmpeg pipeline a VAAPI job runs.
///
/// `Hybrid` is the shipped one: decode on the GPU, download frames to system
/// memory, run CPU filters, `hwupload`, encode on the GPU. `Resident` keeps
/// decoded frames on the GPU as VAAPI surfaces from decoder to encoder. Like
/// [`DecodeOffload`] it is decided by the scheduler and travels on
/// [`protocol::JobSpec`], because the worker cannot re-derive it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum VaapiPipeline {
    #[default]
    Hybrid,
    Resident,
    /// HDR to SDR on the GPU (ADR-0072): Vulkan decode, libplacebo tonemap, a
    /// readback, then the VAAPI encode. Only an HDR job that
    /// [`gpu_tonemap_argv_applies`] takes it; every other job gets the hybrid
    /// argv whatever this says.
    GpuTonemap,
}

impl VaapiPipeline {
    pub fn label(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid",
            Self::Resident => "resident",
            Self::GpuTonemap => "gpu_tonemap",
        }
    }
}

/// Whether the GPU tonemap argv can express this job. Burn-in (libass,
/// `overlay`) and the 3D per-eye / mono filters are CPU filters that cannot
/// take Vulkan frames, so those jobs keep the CPU chain; a filler window
/// decodes nothing; shared-init fMP4 needs one encoder pipeline for every
/// segment. The route decodes on Vulkan, so it also needs the same evidence
/// gate as every other hardware decode (`offload`): a device whose trial did
/// not prove HEVC decode must not get one by the back door. The scheduler asks
/// this before choosing the route and the argv builder re-checks it, so a
/// caller cannot request an argv the job cannot run.
pub(crate) fn gpu_tonemap_argv_applies(
    opts: &TranscodeOptions,
    device: crate::protocol::DeviceId,
    offload: DecodeOffload,
    has_filler: bool,
) -> bool {
    use crate::protocol::DeviceId;
    matches!(
        device,
        DeviceId::Hw {
            accel: HwAccel::Vaapi,
            ..
        }
    ) && matches!(offload, DecodeOffload::Allowed)
        && matches!(opts.video, Some(VideoCodec::H264 | VideoCodec::H265))
        && !has_filler
        && !crate::device::shared_init_fmp4(opts)
        && !opts.tonemap.is_off()
        && opts.burn_subtitle_stream_index.is_none()
        && !opts.burn_intent
        && opts.active_stereo_mono_filter().is_none()
        && opts.per_eye_burn_format().is_none()
}

/// The part of the resident decision that depends only on the job's shape, not
/// on config or the source's pixels. Shared by the verdict and by the argv
/// builder, which re-checks it so a caller cannot ask for a resident argv the
/// job cannot run: burn-in needs CPU filters (libass, `overlay`), and a
/// software decode has no VAAPI surfaces to keep.
fn resident_argv_applies(
    opts: &TranscodeOptions,
    device: crate::protocol::DeviceId,
    offload: DecodeOffload,
    has_filler: bool,
) -> bool {
    use crate::protocol::DeviceId;
    matches!(
        device,
        DeviceId::Hw {
            accel: HwAccel::Vaapi,
            ..
        }
    ) && matches!(opts.video, Some(VideoCodec::H264 | VideoCodec::H265))
        && !has_filler
        && !crate::device::shared_init_fmp4(opts)
        && opts.tonemap.is_off()
        && opts.burn_subtitle_stream_index.is_none()
        && !opts.burn_intent
        && matches!(
            DecodeAccel::of(opts, device, offload),
            DecodeAccel::Gpu { name: "vaapi" }
        )
}

/// Why a job did or did not take the resident pipeline. The labels are bounded
/// and stable (`pharos_transcode_vaapi_pipeline_total{verdict}`): a dashboard
/// answering "why is nothing running resident" keys on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResidentVerdict {
    Resident,
    /// `server.transcode_vaapi_gpu_resident` is off.
    Disabled,
    NotVaapi,
    /// Target is not H.264/HEVC, or this is a stream copy.
    TargetCodec,
    /// A subtitle is burned in, or the rendition burns (CPU filters).
    BurnSubtitles,
    /// Synthetic filler window: nothing to decode.
    Filler,
    /// Shared-init fMP4 rendition: one encoder must produce every segment.
    SharedInitFmp4,
    /// Source decode is not offloaded to this VAAPI device.
    DecodeNotOffloaded,
    /// Not plain 8-bit SDR with even dimensions, or not known to be.
    SourceNotPlain,
    /// A live stream: it has no retry, so it keeps the proven path.
    LiveStream,
}

impl ResidentVerdict {
    #[allow(clippy::too_many_arguments)]
    pub fn of(
        enabled: bool,
        opts: &TranscodeOptions,
        device: crate::protocol::DeviceId,
        offload: DecodeOffload,
        has_filler: bool,
        file_sink: bool,
    ) -> Self {
        use crate::protocol::DeviceId;
        if !enabled {
            return Self::Disabled;
        }
        if !matches!(
            device,
            DeviceId::Hw {
                accel: HwAccel::Vaapi,
                ..
            }
        ) {
            return Self::NotVaapi;
        }
        if !matches!(opts.video, Some(VideoCodec::H264 | VideoCodec::H265)) {
            return Self::TargetCodec;
        }
        if has_filler {
            return Self::Filler;
        }
        // Every segment of a shared-init fMP4 rendition decodes under seg0's
        // avcC, so one encoder must produce all of them (spec 003). Resident
        // and hybrid are different ffmpeg pipelines, and a runtime fallback or
        // a config flip would mix them mid-rendition. Until a real-VAAPI test
        // proves their parameter sets interchangeable, fMP4 stays hybrid.
        if crate::device::shared_init_fmp4(opts) {
            return Self::SharedInitFmp4;
        }
        if opts.burn_subtitle_stream_index.is_some() || opts.burn_intent {
            return Self::BurnSubtitles;
        }
        if !resident_argv_applies(opts, device, offload, has_filler) {
            return Self::DecodeNotOffloaded;
        }
        if opts.source_video_kind != options::SourceVideoKind::Plain8BitSdr {
            return Self::SourceNotPlain;
        }
        if !file_sink {
            return Self::LiveStream;
        }
        Self::Resident
    }

    pub fn pipeline(self) -> VaapiPipeline {
        if self == Self::Resident {
            VaapiPipeline::Resident
        } else {
            VaapiPipeline::Hybrid
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Resident => "resident",
            Self::Disabled => "disabled",
            Self::NotVaapi => "not_vaapi",
            Self::TargetCodec => "target_codec",
            Self::BurnSubtitles => "burn_subtitles",
            Self::Filler => "filler",
            Self::SharedInitFmp4 => "shared_init_fmp4",
            Self::DecodeNotOffloaded => "decode_not_offloaded",
            Self::SourceNotPlain => "source_not_plain",
            Self::LiveStream => "live_stream",
        }
    }
}

impl std::fmt::Display for DecodeAccel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // Carry the offending value, not just the class: "gpu" alone does
            // not say WHICH accel decoded, and that is the first thing asked.
            Self::Gpu { name } => write!(f, "gpu:{name}"),
            other => f.write_str(other.label()),
        }
    }
}

/// Build the ffmpeg argv for a transcode whose output goes to `output`
/// (`"pipe:1"` for streaming, or a file path for the worker's
/// `FileDirect` sink) on a concrete `device`. Exposed so the
/// out-of-process worker reuses the exact same negotiated argument logic
/// as the in-process transcoder.
#[allow(clippy::too_many_arguments)]
pub fn ffmpeg_transcode_args(
    input: &str,
    opts: &TranscodeOptions,
    device: crate::protocol::DeviceId,
    output: &str,
    offload: DecodeOffload,
    filler: Option<options::FillerSpec>,
) -> Vec<String> {
    ffmpeg_transcode_args_pipeline(
        input,
        opts,
        device,
        output,
        offload,
        filler,
        VaapiPipeline::Hybrid,
    )
}

/// [`ffmpeg_transcode_args`] with an explicit VAAPI pipeline. `pipeline` only
/// matters for a job that [`ResidentVerdict`] would let take the resident path;
/// for every other job the argv is identical whatever it says.
#[allow(clippy::too_many_arguments)]
pub fn ffmpeg_transcode_args_pipeline(
    input: &str,
    opts: &TranscodeOptions,
    device: crate::protocol::DeviceId,
    output: &str,
    offload: DecodeOffload,
    filler: Option<options::FillerSpec>,
    pipeline: VaapiPipeline,
) -> Vec<String> {
    build_args_for_pipeline(input, opts, device, output, offload, filler, pipeline)
}

fn build_args_for_device(
    input: &str,
    opts: &TranscodeOptions,
    device: crate::protocol::DeviceId,
    output: &str,
    offload: DecodeOffload,
    filler: Option<options::FillerSpec>,
) -> Vec<String> {
    build_args_for_pipeline(
        input,
        opts,
        device,
        output,
        offload,
        filler,
        VaapiPipeline::Hybrid,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_args_for_pipeline(
    input: &str,
    opts: &TranscodeOptions,
    device: crate::protocol::DeviceId,
    output: &str,
    offload: DecodeOffload,
    // B228 — same shape as `offload`: decided by the process holding the
    // retry history (the segment cache), travels beside the device on
    // `protocol::JobSpec::filler` rather than inside `opts`
    // (`TranscodeOptions::filler` exists purely for the caller's own
    // convenience before that hand-off — see its doc comment for why it must
    // never be read here instead of this parameter).
    filler: Option<options::FillerSpec>,
    pipeline: VaapiPipeline,
) -> Vec<String> {
    use crate::protocol::DeviceId;
    let preroll_seconds = opts
        .decode_preroll_seconds
        .unwrap_or(DECODE_PREROLL_SECONDS);
    let hwaccel = device.hwaccel();
    // B228 — a filler window is fully synthetic: nothing here is decoded, so
    // every source-shaped fact (burn, the muxed-audio copy input, the
    // per-track audio index) makes no sense against black lavfi frames.
    // Strip them from a CLONE before the encoder-selection logic below runs
    // unmodified — that logic is what has to match the failed real attempt
    // bit-for-bit, or the shared init breaks (V153/#114). The clone is local
    // to this function; the caller's `TranscodeOptions` (and therefore
    // `RenditionKey`) never sees it.
    let opts_owned;
    let opts: &TranscodeOptions = if let Some(f) = filler {
        let mut o = opts.clone();
        o.burn_subtitle_stream_index = None;
        o.muxed_audio_source = None;
        o.audio_source_stream_index = None;
        // `to_transcode_options` always lowers a real HLS segment's `audio`
        // to `None` (the codec lives in `muxed_audio_source`/copy instead —
        // see that field's comment) — but a filler segment has no copy
        // source, so its audio is an actual `anullsrc` ENCODE and needs the
        // codec named here for the `match opts.audio` block below to fire.
        o.audio = f.audio_codec;
        opts_owned = o;
        &opts_owned
    } else {
        opts
    };
    let mut a: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
    ];
    let resident = pipeline == VaapiPipeline::Resident
        && resident_argv_applies(opts, device, offload, filler.is_some());
    let gpu_tonemap = pipeline == VaapiPipeline::GpuTonemap
        && gpu_tonemap_argv_applies(opts, device, offload, filler.is_some());
    // VAAPI: select the render node BEFORE `-i` so the `hwupload` filter
    // resolves the default device. Each GPU is a distinct render node. The
    // resident pipeline has no `hwupload`: `-hwaccel_device` below names it.
    if gpu_tonemap {
        // Vulkan is derived from the VAAPI device so both name the same GPU;
        // `-filter_hw_device vk` feeds the Vulkan filter graph.
        if let Some(node) = device.vaapi_render_node() {
            a.push("-init_hw_device".into());
            a.push(format!("vaapi=va:{node}"));
            a.push("-init_hw_device".into());
            a.push("vulkan=vk@va".into());
            a.push("-filter_hw_device".into());
            a.push("vk".into());
        }
    } else if !resident {
        if let Some(node) = device.vaapi_render_node() {
            a.push("-vaapi_device".into());
            a.push(node);
        }
    }
    // A real decode: `-c:v copy` decodes nothing and an audio-only job has no
    // video decoder. Shares its definition with `DecodeAccel::of`, which is
    // the ONE place the GPU-decode question is answered.
    //
    // A filler window decodes NOTHING — there is no real input to seed a
    // decoder from — so it is never GPU-decode-eligible regardless of what
    // `DecodeAccel::of` would answer for a real segment of this rendition.
    let decoding_video = filler.is_none()
        && !matches!(
            DecodeAccel::of(opts, device, offload),
            DecodeAccel::NoVideoDecode
        );
    // Decode on the GPU as well as encode there — see [`DecodeAccel`], so what
    // the scheduler reports and what ffmpeg is actually told cannot drift.
    if gpu_tonemap {
        for arg in [
            "-hwaccel",
            "vulkan",
            "-hwaccel_output_format",
            "vulkan",
            "-hwaccel_device",
            "vk",
        ] {
            a.push(arg.into());
        }
    } else if filler.is_none() {
        if let DecodeAccel::Gpu { name } = DecodeAccel::of(opts, device, offload) {
            a.push("-hwaccel".into());
            a.push(name.into());
            if name == "cuda" && cuda_scale_applies(opts, device) {
                // `scale_cuda` needs the frames to stay in cuda memory.
                a.push("-hwaccel_output_format".into());
                a.push("cuda".into());
            }
            if resident {
                // Keep decoded frames on the GPU as VAAPI surfaces; the
                // encoder reads them there, so nothing is downloaded or
                // re-uploaded.
                a.push("-hwaccel_output_format".into());
                a.push("vaapi".into());
                if let Some(node) = device.vaapi_render_node() {
                    a.push("-hwaccel_device".into());
                    a.push(node);
                }
            }
            // Decode on the SAME GPU that will encode. Without this a multi-GPU
            // box decodes on device 0 and encodes on device N, adding a
            // cross-device copy of every frame.
            if name == "cuda" {
                if let Some(idx) = device.index() {
                    a.push("-hwaccel_device".into());
                    a.push(idx.to_string());
                }
            }
        }
    }
    // B40 — image-subtitle burn-in rides `overlay` on the SAME single input
    // (`[0:v:0][0:s:N]overlay`), so input seeking (`-ss` before `-i`) moves
    // video and subtitle streams together and stays fast. The old text
    // `subtitles=` filter needed an output-side seek (it demuxed the file
    // from 0 — tens of seconds per segment deep into a movie) AND could not
    // render image subs at all: every PGS burn 500'd with "Only text based
    // subtitles are currently supported" while the guards upstream only ever
    // request burn for image subs.
    // Only the IMAGE burn rides an `overlay` filter_complex that owns the
    // video + audio maps. A TEXT/ASS burn (`burn_subtitle_is_text`) uses a
    // plain `-vf subtitles=` chain that keeps ffmpeg's default stream
    // selection, so it must NOT take the map-skip path below — it falls through
    // to the normal audio-map handling like any other re-encode.
    // A per-eye TEXT burn (V234) is also a `-filter_complex`: the frame is split
    // into two branches, so it owns the maps the same way.
    let burning_image_subs = opts.video.is_some()
        && !matches!(opts.video, Some(VideoCodec::Copy))
        && opts.burn_subtitle_stream_index.is_some()
        && (!opts.burn_subtitle_is_text || opts.per_eye_burn_format().is_some());
    // Bound DECODER threads for a real video transcode (input-side
    // `-threads`, before `-i`). ffmpeg otherwise frame-threads the decoder
    // across every logical core PER JOB, so N concurrent segment encodes
    // spawn N×cores decode threads and thrash each other — the same
    // oversubscription the encoder-side cap below prevents. A 4-thread
    // decode of 1080p 10-bit HEVC still runs well above realtime, and the
    // scheduler's permit budget (cores / threads-per-encode) only holds if
    // each job's total footprint actually stays near that many cores.
    // Copy/remux does no decode → skip; audio-only decode is trivial. A
    // filler decodes nothing either (see `decoding_video` above).
    if filler.is_none() && opts.video.is_some() && !matches!(opts.video, Some(VideoCodec::Copy)) {
        a.push("-threads".into());
        a.push(sw_encode_threads().to_string());
    }
    // Six decimals (microseconds), not three. A segment boundary is computed as
    // an exact frame index and the segments are kept from dropping the boundary
    // frame by a HALF-FRAME margin — 20.8 ms at 23.976 fps, but only 1.04 ms at
    // 480 fps. Millisecond-quantising the seek and duration here threw away the
    // frame-exact grid and spent up to 1 ms of that margin on rounding alone,
    // which is most of it at high frame rates. Microseconds are far below any
    // real frame duration, so the margin is now spent only on the thing it
    // exists for.
    let start = opts.start_position_seconds();
    // Split the seek in two: land the DECODER early enough to have rebuilt a
    // valid reference list by `start`, then discard the surplus on the output
    // side so the encoder still sees exactly `[start, start+dur)`.
    //
    // Without this, ffmpeg seeks straight to `start` — to whatever the
    // container index claims is the nearest random-access point — and a
    // decoder that cannot reconstruct its reference picture set there drops
    // frames until it finds a real recovery point, exiting 0 either way. See
    // `DECODE_PREROLL_SECONDS`.
    //
    // Only for a real decode: `-c:v copy` has no reference list to prime, and
    // trimming its output would cost work for nothing.
    let (input_seek, decode_trim) = match start {
        Some(s) if decoding_video && preroll_seconds > 0.0 => {
            // Nothing precedes t=0, so an early segment simply decodes from
            // the file's head — a genuine random-access point by construction.
            let seek = (s - preroll_seconds).max(0.0);
            (seek, s - seek)
        }
        Some(s) => (s, 0.0),
        None => (0.0, 0.0),
    };
    match filler {
        Some(f) => {
            // B228 — no seek, no real input: `-t` below (unchanged) crops
            // these infinite lavfi sources to exactly the window's duration,
            // and `-output_ts_offset` (unchanged, computed from `start`
            // above) still anchors the result to this window's true position
            // on the shared timeline — a filler tiles into its playlist slot
            // exactly like a real segment would.
            a.push("-f".into());
            a.push("lavfi".into());
            a.push("-i".into());
            // Matches this rendition's OWN frame size and rate — never
            // guessed: `f.width`/`f.height` were read off the source
            // container's own stream metadata (still intact; only the
            // FRAME DATA in this window's span is the damaged part), and the
            // rate is the same `source_frame_rate` a real segment of this
            // rendition pins its encoder to below.
            let rate = opts
                .source_frame_rate
                .map(|r| {
                    let (num, den) = r.as_ratio();
                    format!("{num}/{den}")
                })
                .unwrap_or_else(|| FILLER_FALLBACK_RATE.to_string());
            let (fw, fh) = opts
                .output_size
                .map(|s| (s.width(), s.height()))
                .unwrap_or((f.width, f.height));
            a.push(format!("color=c=black:size={fw}x{fh}:rate={rate}"));
            if f.audio_codec.is_some() {
                // Silence, not a copy of the continuous encode: the design
                // deliberately trades the partial real audio this window
                // might have had for one uniform mechanism (B228).
                a.push("-f".into());
                a.push("lavfi".into());
                a.push("-i".into());
                a.push(format!(
                    "anullsrc=r={FILLER_AUDIO_SAMPLE_RATE_HZ}:cl={FILLER_AUDIO_CHANNEL_LAYOUT}"
                ));
            }
        }
        None => {
            if input_seek > 0.0 {
                a.push("-ss".into());
                a.push(format!("{input_seek:.6}"));
            }
            a.push("-i".into());
            a.push(input.to_string());
        }
    }
    // The title's one continuous audio encode, as a SECOND input to copy the
    // slice from. Seeked to the same point as the source: ffmpeg re-bases each
    // input's timestamps by that input's own seek position, so two inputs
    // seeked differently would put the audio out by the difference. It needs
    // no preroll of its own — nothing is decoded from it.
    if let Some(muxed) = &opts.muxed_audio_source {
        // RELATIVE to this file's own first sample, not the absolute source
        // position. `-ss` on an input is measured from that input's start
        // time, so seeking a continuous encode that begins at 1320 s by an
        // absolute 1335 s lands at 2655 s — past the end for any seek
        // session. The result is correct video with silence or an unrelated
        // stretch of the title under it, which is what shipped.
        //
        // The cache guarantees the session starts at or before this point, so
        // the clamp is a backstop, not a routine case: a negative value would
        // mean the audio does not cover the segment at all.
        let rel = (input_seek - muxed.start_seconds).max(0.0);
        if rel > 0.0 {
            a.push("-ss".into());
            a.push(format!("{rel:.6}"));
        }
        a.push("-i".into());
        a.push(muxed.path.to_string_lossy().into_owned());
    }
    if decode_trim > 0.0 {
        // OUTPUT-side `-ss`: decode and throw away, then re-base the kept
        // frames to zero. `-t` below measures from that re-based origin, and
        // the muxer's `-output_ts_offset` still anchors to `start`.
        a.push("-ss".into());
        a.push(format!("{decode_trim:.6}"));
    }
    if let Some(dur) = opts.duration_seconds() {
        a.push("-t".into());
        a.push(format!("{dur:.6}"));
    }
    // W1 — when the caller specifies an audio stream, route the video + the
    // chosen audio track explicitly. Map only the PRIMARY video (`0:v:0`), not
    // ALL video (`0:v?`): a source with a second video stream — an embedded
    // cover-art / attached-picture poster, common in anime releases — would
    // otherwise have BOTH mapped, and libvpx/x264 fails encoding the poster
    // ("[vf#0:1] Error sending frames to consumers: Invalid argument", -22),
    // so "at least one stream received no packets" and the whole segment 500s.
    // ffmpeg's default stream selection (taken when no audio index is given)
    // already picks a single primary video and excludes attached pictures,
    // which is why default playback works; this branch must match it. The `?`
    // keeps the map optional so an audio-only source still transcodes. `0:v:0`
    // also aligns with the probe, which advertises the first video as THE
    // video track. (B6 — surfaced once B4 made the audio index actually reach
    // the segment; before that the index was dropped and this path never ran.)
    if burning_image_subs {
        // B40 — the overlay filter_complex below owns the video map
        // (`-map [vout]`); adding `0:v:0?` here would map the source video a
        // second time. (Text-sub burn uses `-vf` + default selection, so it is
        // deliberately excluded from `burning_image_subs` and handled here.)
    } else if opts.muxed_audio_source.is_some() {
        // Two inputs, so ffmpeg's default stream selection would pick the
        // "best" audio across BOTH and could take the source's. The audio
        // always comes from input 1 here; the track choice was already made
        // when the continuous encode was produced.
        if opts.video.is_some() {
            a.push("-map".into());
            a.push("0:v:0?".into());
        }
        a.push("-map".into());
        a.push("1:a:0".into());
    } else if let Some(audio_idx) = opts.audio_source_stream_index {
        a.push("-map".into());
        a.push("0:v:0?".into());
        a.push("-map".into());
        a.push(format!("0:a:{audio_idx}"));
    }
    match opts.video {
        Some(VideoCodec::Copy) => {
            a.push("-c:v".into());
            a.push("copy".into());
        }
        Some(c) => {
            // Software filter chain that must run before any hardware
            // upload. Burn-in is NOT part of this chain: it needs a second
            // filter input (the subtitle stream) and therefore a
            // `-filter_complex`, emitted by `push_video_filters` below.
            let mut vf_parts: Vec<String> = Vec::new();
            let is_vaapi = matches!(
                device,
                DeviceId::Hw {
                    accel: HwAccel::Vaapi,
                    ..
                }
            );
            // A filler window is synthetic, so there is nothing to map.
            let tonemap_vf = if filler.is_some() || gpu_tonemap {
                None
            } else {
                opts.tonemap.filters(
                    if is_vaapi && matches!(c, VideoCodec::H264 | VideoCodec::H265) {
                        options::TonemapOutput::Nv12
                    } else {
                        options::TonemapOutput::Yuv420p
                    },
                )
            };
            // The GPU tonemap route scales inside libplacebo, and a filler is
            // generated at the output size already.
            let cuda_scale = filler.is_none()
                && cuda_scale_applies(opts, device)
                && matches!(
                    DecodeAccel::of(opts, device, offload),
                    DecodeAccel::Gpu { .. }
                );
            let scale_vf = if filler.is_some() || gpu_tonemap {
                None
            } else if cuda_scale {
                opts.output_size.map(|s| s.cuda_filter())
            } else {
                opts.output_size.map(|s| s.software_filter())
            };
            if is_vaapi && matches!(c, VideoCodec::H264 | VideoCodec::H265) {
                // VAAPI: upload frames to the GPU, then encode. The
                // upload filter chains after any software filters.
                // The resident pipeline runs no filter: a plain 8-bit 4:2:0
                // source decodes to NV12 surfaces, which h264_vaapi/hevc_vaapi
                // take as they are.
                if resident {
                    // Frames stay on the GPU, so the scale does too.
                    if let Some(size) = opts.output_size {
                        a.push("-vf".into());
                        a.push(size.vaapi_filter());
                    }
                } else {
                    if gpu_tonemap {
                        // Ends in `hwupload`: the frame is VAAPI again.
                        vf_parts.extend(opts.tonemap.gpu_filters(opts.output_size));
                    } else {
                        // The tonemap chain already ends in nv12.
                        if tonemap_vf.is_none() {
                            vf_parts.push("format=nv12".into());
                        }
                        vf_parts.push("hwupload".into());
                    }
                    push_video_filters(
                        &mut a,
                        &vf_parts,
                        opts.burn_subtitle_stream_index,
                        opts.burn_subtitle_is_text,
                        input,
                        // The point ffmpeg actually seeked to — the filter sees
                        // PTS re-based to THERE, not to the segment start.
                        Some(input_seek),
                        opts.audio_source_stream_index,
                        opts.burn_subtitle_ass_path.as_deref(),
                        opts.burn_fonts_dir.as_deref(),
                        opts.muxed_audio_source.is_some(),
                        opts.active_stereo_mono_filter(),
                        opts.per_eye_burn_format(),
                        tonemap_vf.as_deref(),
                        scale_vf.as_deref(),
                    );
                }
                a.push("-c:v".into());
                a.push(
                    if matches!(c, VideoCodec::H265) {
                        "hevc_vaapi"
                    } else {
                        "h264_vaapi"
                    }
                    .into(),
                );
                if let Some(b) = opts.video_bitrate_bps {
                    a.push("-b:v".into());
                    a.push(format!("{b}"));
                }
            } else {
                // NVENC / QSV / VideoToolbox / software: pick the encoder
                // name (hw-mapped or software default).
                let encoder = match c {
                    VideoCodec::H264 => hwaccel.h264_encoder().unwrap_or(c.ffmpeg_codec()),
                    VideoCodec::H265 => hwaccel.hevc_encoder().unwrap_or(c.ffmpeg_codec()),
                    _ => c.ffmpeg_codec(),
                };
                push_video_filters(
                    &mut a,
                    &vf_parts,
                    opts.burn_subtitle_stream_index,
                    opts.burn_subtitle_is_text,
                    input,
                    // The point ffmpeg actually seeked to — the filter sees
                    // PTS re-based to THERE, not to the segment start.
                    Some(input_seek),
                    opts.audio_source_stream_index,
                    opts.burn_subtitle_ass_path.as_deref(),
                    opts.burn_fonts_dir.as_deref(),
                    opts.muxed_audio_source.is_some(),
                    opts.active_stereo_mono_filter(),
                    opts.per_eye_burn_format(),
                    tonemap_vf.as_deref(),
                    scale_vf.as_deref(),
                );
                a.push("-c:v".into());
                a.push(encoder.into());
                // Force broadly-decodable 8-bit 4:2:0 output. A 10-bit
                // (yuv420p10le) or 4:4:4 source would otherwise carry its
                // pixel format into the H.264/HEVC stream, which most
                // clients — and the headless test chromium — can't decode.
                // ffmpeg inserts an auto-convert before the software /
                // NVENC / QSV / VideoToolbox encoder. VAAPI handles this
                // via the `format=nv12` filter above, so it's scoped to
                // the non-VAAPI encoders here.
                // The cuda scale already emits NV12 and a `-pix_fmt` would
                // force a download to system memory.
                if !cuda_scale {
                    a.push("-pix_fmt".into());
                    a.push("yuv420p".into());
                }
                // NVENC GPU ordinal selection on a multi-GPU box. Only the
                // NVENC h264/hevc encoders accept `-gpu`; appending it for a
                // software codec (libvpx-vp9, which never runs on NVENC)
                // aborts ffmpeg with "Option gpu not found" → a 0-byte stream.
                if matches!(c, VideoCodec::H264 | VideoCodec::H265)
                    && matches!(
                        device,
                        DeviceId::Hw {
                            accel: HwAccel::Nvenc,
                            ..
                        }
                    )
                {
                    if let Some(idx) = device.index() {
                        a.push("-gpu".into());
                        a.push(idx.to_string());
                    }
                }
                if let Some(b) = opts.video_bitrate_bps {
                    a.push("-b:v".into());
                    a.push(format!("{b}"));
                }
                // Software x264/x265: default preset is `medium` — a
                // quality-first offline setting ~3-5× slower than realtime
                // needs, and it auto-threads across EVERY logical core per
                // job, so concurrent segment encodes (live + prefetch +
                // other viewers) all fight for all cores and each slows
                // below realtime (measured: 3.5-12 s per 6 s segment on the
                // 16-core box → player starves → "video hangs"). Match the
                // VP9 path's discipline — and Jellyfin's own default
                // (`veryfast`): speed-first preset + a bounded thread
                // footprint so `cores / threads` encodes genuinely run in
                // parallel, each at several× realtime. Scoped to the
                // software encoders ONLY: NVENC/QSV/VAAPI/VideoToolbox use
                // different preset vocabularies (`veryfast` aborts NVENC)
                // and manage their own parallelism on-device.
                if encoder == "libx264" || encoder == "libx265" {
                    a.push("-preset".into());
                    a.push("veryfast".into());
                    a.push("-threads".into());
                    a.push(sw_encode_threads().to_string());
                }
                // libvpx (VP9) defaults to a glacial good-quality multi-pass
                // encode — unusable for a live progressive transcode. Force
                // realtime + multithreaded row encoding so it keeps pace with
                // playback. Only the software libvpx encoder needs this (the
                // H.264/HEVC hw + x264 paths pace fine).
                if matches!(c, VideoCodec::Vp9) && encoder == "libvpx-vp9" {
                    // Benchmarked (scratchpad/vp9bench) for pharos's per-segment
                    // realtime transcode on a CPU-only box wanting several
                    // concurrent streams. A 6 s segment encodes in ~0.4-0.7 s, so
                    // the goal is not single-stream speed (already 10×+ realtime)
                    // but keeping the CPU footprint small so N concurrent streams
                    // don't oversubscribe the cores.
                    a.push("-deadline".into());
                    a.push("realtime".into());
                    // cpu-used 8 = fastest realtime. At streaming bitrates its
                    // SSIM matches cpu-used 7 within noise (0.9501 vs 0.9488),
                    // for less CPU — so max speed, no quality cost.
                    a.push("-cpu-used".into());
                    a.push("8".into());
                    a.push("-row-mt".into());
                    a.push("1".into());
                    // tile-columns 2 (up to 4 cols) parallelises enough for
                    // realtime while keeping FEWER tile boundaries than the old
                    // `4` — measured SSIM 0.9501 vs 0.9499 AND ~10% smaller, so
                    // it's actually higher quality-per-bit. Pairs with ~4 threads.
                    a.push("-tile-columns".into());
                    a.push("2".into());
                    // No `-frame-parallel`: deprecated in modern libvpx, measured
                    // zero speed benefit here, and it weakens inter-frame
                    // prediction (bigger files) + risks decoder-compat quirks.
                    a.push("-lag-in-frames".into());
                    a.push("0".into());
                    a.push("-threads".into());
                    a.push(sw_encode_threads().to_string());
                }
            }
        }
        None => {
            a.push("-vn".into());
        }
    }
    match opts.audio {
        // Sliced out of the title's one continuous encode: copy the packets,
        // never re-encode them. Re-encoding here is exactly the defect this
        // input exists to remove — it would re-prime the codec and start a
        // fresh frame grid at this segment's seek point. Bitrate and channel
        // layout were settled when the continuous encode was produced.
        _ if opts.muxed_audio_source.is_some() => {
            a.push("-c:a".into());
            a.push("copy".into());
        }
        Some(AudioCodec::Copy) => {
            a.push("-c:a".into());
            a.push("copy".into());
        }
        Some(c) => {
            a.push("-c:a".into());
            a.push(c.ffmpeg_codec().into());
            if let Some(b) = opts.audio_bitrate_bps {
                a.push("-b:a".into());
                a.push(format!("{b}"));
            }
            // libopus rejects a 5.1(side) source under the default mapping
            // family (-1) — "Invalid channel layout … for specified mapping
            // family -1" aborts the whole encode. Downmix to stereo: it's the
            // browser-safe layout for a progressive VP9/WebM stream anyway, and
            // avoids opus's finicky multichannel mapping entirely.
            // B45 — AAC gets the same stereo downmix: re-encoding a 5.1
            // source otherwise keeps 6 channels, and multichannel AAC is
            // undecodable in Firefox's MSE (fatal bufferAppendError on the
            // FIRST segment — playback never starts; Chrome tolerates it).
            if matches!(c, AudioCodec::Opus | AudioCodec::Aac) {
                a.push("-ac".into());
                a.push("2".into());
            }
        }
        None => {
            a.push("-an".into());
        }
    }
    // Never mux a subtitle into the transcoded AV container. pharos delivers
    // subtitles out-of-band (Stream.js / WebVTT / MediaAttachments), but
    // ffmpeg's default stream selection otherwise grabs a source subtitle and
    // writes it as a `mov_text` track — a spurious third track in every fMP4
    // segment that bloats the stream and can confuse hls.js's timeline. Burn-in
    // is unaffected: it reads the file directly via the `subtitles` filter, not
    // a mapped output stream.
    a.push("-sn".into());
    // ...and never carry the source's CHAPTERS either. `-sn` does not cover
    // them: chapters are not a stream on the input side, so ffmpeg copies them
    // by default and the mp4 muxer materialises them as a QuickTime chapter
    // track — `codec_tag=text`, `handler_name=SubtitleHandler`, which ffprobe
    // reports as a `bin_data` DATA stream. That is a second track in the init
    // segment's `moov` of every fMP4 rung, video-only rungs included, and
    // hls.js's transmux worker throws an internal exception on a track it
    // cannot classify, then refetches the same fragment forever (17 requests
    // for one segment, all served 200, measured live).
    a.push("-map_chapters".into());
    a.push("-1".into());
    // fMP4 HLS segments are independent per-segment encodes that must tile on
    // ONE shared timeline (hls.js concatenates them under a single init
    // segment). Anchor each segment's timestamps to the SOURCE clock instead
    // of letting the muxer zero-base them — see the fMP4 muxer block below
    // for the mux-side half. `-enc_time_base 1:90000` stops libvpx/libx264
    // from quantizing timestamps to whole frame durations (the default
    // 1/framerate timebase rounds the zero-based first-frame pts to frame
    // index 0 or 1 semi-randomly per segment, gapping/duping the boundary
    // frame by ±1 frame). Encoder option → only when actually encoding video.
    //
    // SOFTWARE ENCODERS ONLY. The hardware encoders (h264_nvenc et al.) reject
    // an externally-forced encoder time_base and emit a broken/empty bitstream
    // (`Invalid NAL unit size` → a truncated fMP4 → an empty init segment →
    // 500), observed live when the demuxed-h264 fMP4 rung first routed browsers
    // onto NVENC. The mux-side `-output_ts_offset` (below) already anchors each
    // segment's tfdt to its true source position, so a hw encode's default
    // frame-rate timebase still tiles correctly; only the ±1-frame boundary
    // nicety is lost on the hw path, which is acceptable. VP9 always runs on the
    // software libvpx encoder (no hardware VP9 here), so it keeps the flag.
    let fmp4_segment = matches!(opts.container, Container::Fmp4);
    let software_video = matches!(hwaccel, HwAccel::Off);
    // EVERY segment container needs this, not just fMP4: an mpegts segment is
    // tiled onto the same shared timeline and suffers the same ±1-frame
    // boundary dup/drop when the encoder quantizes the zero-based first-frame
    // pts to its default 1/framerate timebase.
    let encoding_segment_video = opts.container.is_hls_segment()
        && opts.video.is_some()
        && !matches!(opts.video, Some(VideoCodec::Copy));
    if encoding_segment_video && software_video {
        a.push("-enc_time_base".into());
        a.push("1:90000".into());
    } else if encoding_segment_video {
        // HARDWARE encoders reject `-enc_time_base`, and the comment here used
        // to claim the frame-snapped grid was enough for them. It is not.
        // Measured on the real argv against a real source, one flag apart:
        //
        //   with    -enc_time_base: 144 frames, first pts 12.012000 (the boundary)
        //   without -enc_time_base: 143 frames, first pts 12.032856 (+half a frame)
        //
        // and confirmed in production, same segment on two devices:
        // `seg 40 dev Nvenc:0 expF 144 gotF 143 def 1` beside
        // `seg 40 dev cpu expF 144 gotF 144 def 0`.
        //
        // One frame lost per 6.006 s segment is 0.7% of the picture. Each
        // segment's timestamps stay individually correct, so it does not show
        // as a fixed A/V skew — it accumulates, reaching ~500 ms of drift after
        // roughly 70 s of playback. Reported as a stutter AND as an audio
        // desync; they were the same defect.
        //
        // `-r` pins the encoder to the source's frame grid instead, which
        // hardware DOES accept: the frame count is restored and consecutive
        // segments tile exactly. Only when the rate is actually known — a
        // guessed rate would resample the picture.
        if let Some(rate) = opts.source_frame_rate {
            let (num, den) = rate.as_ratio();
            a.push("-r".into());
            a.push(format!("{num}/{den}"));
        }
    }
    a.push("-f".into());
    a.push(opts.container.ffmpeg_muxer().into());
    // `-movflags` is an mp4/mov-muxer option — fragmented MP4 for progressive
    // streaming. The webm/mpegts muxers reject it ("Unrecognized option"), so
    // scope it to the mp4-family muxers. WebM is inherently streamable (live
    // cluster writing). `Fmp4` needs the SAME fragmentation flags: the VP9-in-
    // HLS path (see pharos_cache::fmp4) generates each segment as a self-
    // contained fragmented mp4 (`ftyp moov moof mdat`), then splits off the
    // init so per-segment output concatenates in hls.js.
    if matches!(opts.container, Container::Mp4 | Container::Fmp4) {
        a.push("-movflags".into());
        if fmp4_segment {
            // Source-anchored HLS segment (mux side): re-apply the seek
            // offset at the muxer so tfdt = the frame's TRUE source
            // timestamp. Consecutive segments then butt-join exactly and
            // audio/video share one clock — forcing a nominal 6.0 s tfdt
            // grid instead accumulates the per-segment video-vs-audio
            // content differential (~6 ms/segment) into audible A/V drift
            // over a full episode. `frag_discont` marks the runs as
            // intentionally discontinuous; `-avoid_negative_ts disabled`
            // stops the muxer from re-shifting the anchored timestamps
            // (opus preskip puts segment 0's first audio packet slightly
            // below zero — fmp4::process_segment clamps it).
            a.push("+empty_moov+frag_keyframe+default_base_moof+frag_discont".into());
            a.push("-avoid_negative_ts".into());
            a.push("disabled".into());
            a.push("-output_ts_offset".into());
            a.push(format!("{:.6}", start.unwrap_or(0.0)));
            // Pin the TRACK timescale at the muxer so it stops being a
            // side-effect of which device encoded this segment. Left alone the
            // mp4 muxer inherits it from the encoder: the software path's
            // `-enc_time_base 1:90000` writes an mdhd of 90000, while the
            // hardware path (which rejects that flag and is pinned with `-r`
            // instead) writes the frame rate's 24000. Both are internally
            // consistent and both are correct on their own — but the scheduler
            // load-balances ONE session's segments across both devices, and
            // they all decode under the single init segment 0 produced. A
            // segment on the other device's timescale is then read on the
            // init's clock: measured live, a burned-subtitle Show AW episode
            // spilled from NVENC to CPU and its segment 7 arrived claiming
            // 157.7 s instead of 42.1 s (90000/24000 = 3.75x). hls.js will not
            // join a fragment that far outside the range the playlist
            // promised, so it refetched it forever — a black screen buffering
            // against a server answering 200 to everything.
            a.push("-video_track_timescale".into());
            a.push(FMP4_TRACK_TIMESCALE.to_string());
        } else {
            a.push("+empty_moov+frag_keyframe+default_base_moof".into());
        }
    }
    // B41 — mpegts HLS segments must ALSO carry their true timeline position.
    // Without the offset every `.ts` segment starts at PTS≈0, which works for
    // linear playback from 0 (hls.js re-anchors fragment-by-fragment) but
    // breaks a MID-TIMELINE start (subtitle/audio switch resumes at the
    // current position): hls.js buffers the fragment at its raw PTS near 0
    // while the playhead sits at the resume position → permanent stall, and
    // the eventual user retry restarts the movie from 0:00.
    // B45 — `-muxdelay 0` (+ preload) is REQUIRED for the offset to land on
    // the grid: the mpegts muxer otherwise adds its default 1.4 s initial
    // cue delay to every segment, so consecutive independently-transcoded
    // segments each carry a +1.4 s skew relative to their EXTINF position.
    // NOTE `-output_ts_offset` is inert under `-c:v copy` (ffmpeg 8.1) —
    // which is one of the reasons the segmented path never stream-copies
    // (see `build_segment_opts`); this block assumes a re-encode.
    if matches!(opts.container, Container::Mpegts) {
        a.push("-muxdelay".into());
        a.push("0".into());
        a.push("-muxpreload".into());
        a.push("0".into());
        if let Some(pos) = start {
            a.push("-output_ts_offset".into());
            a.push(format!("{pos:.6}"));
        }
    }
    // File-direct outputs are written by the worker; ffmpeg refuses to
    // overwrite an existing file without `-y`, and the scheduler hands
    // us a fresh `.tmp` path so clobbering is intended.
    if output != "pipe:1" {
        a.push("-y".into());
        // Report what was actually produced. A decoder that cannot rebuild
        // its reference list drops frames and ffmpeg still exits 0, so the
        // exit status says nothing; `frame=` and `out_time_us=` in this
        // sidecar are the only in-band evidence that a segment came up
        // short. A file output has a stable name to hang it off; the
        // streaming output owns stdout and gets no sidecar.
        a.push("-progress".into());
        a.push(
            progress_sidecar_path(Path::new(output))
                .to_string_lossy()
                .into_owned(),
        );
    }
    if opts.output_3d().is_some_and(Output3D::is_flattened)
        && opts.video.is_some()
        && !matches!(opts.video, Some(VideoCodec::Copy))
    {
        a.push("-metadata:s:v:0".into());
        a.push("stereo_mode=".into());
    }
    a.push(output.to_string());
    a
}

/// Thread budget for ONE software video encode/decode job (libvpx-vp9,
/// libx264, libx265, and the paired decoder). Benchmarked on VP9: a 1080p
/// realtime segment encodes in ~0.6 s at 4 threads (well above the 6 s
/// realtime budget), and MORE threads barely help single-stream latency
/// while their footprint sums across concurrent jobs. Cap at 4 so several
/// segments genuinely encode in parallel on a CPU-only box — the whole
/// "many small parallel encodes" design only works when
/// `threads-per-job × concurrent-jobs ≈ cores`; uncapped jobs each grab
/// every core and all of them slow below realtime together. Pairs with
/// [`device::default_cpu_permits`], which admits `cores / this` jobs.
/// Lower-core boxes scale down (min 2).
pub fn sw_encode_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4)
        .clamp(2, 4)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn opts() -> TranscodeOptions {
        TranscodeOptions {
            source_video_codec: None,
            source_video_kind: Default::default(),
            source_frame_rate: None,
            container: Container::Mp4,
            video: Some(VideoCodec::H264),
            audio: Some(AudioCodec::Aac),
            video_bitrate_bps: Some(2_000_000),
            audio_bitrate_bps: Some(128_000),
            start_position_ticks: 0,
            duration_ticks: None,
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            decode_preroll_seconds: None,
            muxed_audio_source: None,
            filler: None,
            video_3d_format: None,
            stereo_output: StereoOutput::Preserve,
            tonemap: Default::default(),
            output_size: None,
        }
    }

    /// A hardware encoder must be pinned to the source frame grid.
    ///
    /// It rejects `-enc_time_base`, so without `-r` it quantizes to its default
    /// 1/framerate timebase, places the first frame half a frame late and loses
    /// the last one — one frame per segment. Measured on the real argv one flag
    /// apart (144 frames vs 143) and in production on two devices (`Nvenc:0
    /// def 1` beside `cpu def 0`).
    #[test]
    fn a_hardware_segment_encode_is_pinned_to_the_source_frame_grid() {
        let mut o = opts();
        o.container = Container::Mpegts;
        o.video = Some(VideoCodec::H264);
        o.source_frame_rate = pharos_core::FrameRate::from_mille(23_976);
        o.duration_ticks = Some(60_060_000);

        let hw = build_args_for_device(
            "/m/foo.mkv",
            &o,
            crate::protocol::DeviceId::Hw {
                accel: HwAccel::Nvenc,
                index: 0,
            },
            "/out.ts",
            crate::DecodeOffload::Allowed,
            None,
        );
        assert!(
            !hw.iter().any(|x| x == "-enc_time_base"),
            "hardware encoders reject it: {hw:?}"
        );
        let r = hw
            .iter()
            .position(|x| x == "-r")
            .expect("hardware segment encode must pin the frame grid");
        assert_eq!(hw[r + 1], "24000/1001", "{hw:?}");

        // Software keeps the exact-timebase route and must NOT be changed.
        let sw = build_args_for_device(
            "/m/foo.mkv",
            &o,
            crate::protocol::DeviceId::Cpu,
            "/out.ts",
            crate::DecodeOffload::Allowed,
            None,
        );
        let e = sw
            .iter()
            .position(|x| x == "-enc_time_base")
            .expect("software keeps -enc_time_base");
        assert_eq!(sw[e + 1], "1:90000", "{sw:?}");
        assert!(!sw.iter().any(|x| x == "-r"), "{sw:?}");
    }

    /// Both devices must mux an fMP4 segment on the SAME track timescale.
    ///
    /// The two frame-grid routes above are what pulled them apart: the
    /// software route's `-enc_time_base 1:90000` leaves the muxer an mdhd of
    /// 90000, the hardware route's `-r 24000/1001` leaves it 24000. Segments
    /// from both devices share one init, so the disagreement time-stretches
    /// whichever half did not produce that init.
    #[test]
    fn every_device_muxes_a_segment_on_one_timescale() {
        let mut o = opts();
        o.container = Container::Fmp4;
        o.video = Some(VideoCodec::H264);
        o.source_frame_rate = pharos_core::FrameRate::from_mille(23_976);
        o.duration_ticks = Some(60_060_000);

        let pinned = |args: &[String], who: &str| {
            let i = args
                .iter()
                .position(|x| x == "-video_track_timescale")
                .unwrap_or_else(|| panic!("{who} segment must pin the track timescale: {args:?}"));
            assert_eq!(args[i + 1], FMP4_TRACK_TIMESCALE.to_string(), "{args:?}");
        };
        let hw = build_args_for_device(
            "/m/foo.mkv",
            &o,
            crate::protocol::DeviceId::Hw {
                accel: HwAccel::Nvenc,
                index: 0,
            },
            "/out.m4s",
            crate::DecodeOffload::Allowed,
            None,
        );
        let sw = build_args_for_device(
            "/m/foo.mkv",
            &o,
            crate::protocol::DeviceId::Cpu,
            "/out.m4s",
            crate::DecodeOffload::Allowed,
            None,
        );
        pinned(&hw, "hardware");
        pinned(&sw, "software");
        // The frame-grid routes stay device-specific — the timescale pin is
        // what makes their outputs interchangeable, not a merge of the two.
        assert!(hw.iter().any(|x| x == "-r"), "{hw:?}");
        assert!(sw.iter().any(|x| x == "-enc_time_base"), "{sw:?}");
    }

    /// A guessed frame rate would resample the picture, so an unprobed source
    /// gets no `-r` at all.
    #[test]
    fn an_unknown_frame_rate_pins_nothing() {
        let mut o = opts();
        o.container = Container::Mpegts;
        o.video = Some(VideoCodec::H264);
        o.source_frame_rate = None;
        let hw = build_args_for_device(
            "/m/foo.mkv",
            &o,
            crate::protocol::DeviceId::Hw {
                accel: HwAccel::Nvenc,
                index: 0,
            },
            "/out.ts",
            crate::DecodeOffload::Allowed,
            None,
        );
        assert!(!hw.iter().any(|x| x == "-r"), "{hw:?}");
    }

    fn filler_opts() -> TranscodeOptions {
        let mut o = opts();
        o.container = Container::Fmp4;
        o.video = Some(VideoCodec::H264);
        o.source_frame_rate = pharos_core::FrameRate::from_mille(23_976);
        o.start_position_ticks = 55_800_000_000; // 5580.0 s
        o.duration_ticks = Some(60_060_000); // 6.006 s
        o
    }

    /// The value right after `flag`'s LAST occurrence — `-c:v`, `-pix_fmt`,
    /// `-b:v`, `-t`, `-output_ts_offset` and `-video_track_timescale` each
    /// appear exactly once in a real or filler argv, so "last" is "the one".
    fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter()
            .rposition(|x| x == flag)
            .map(|i| args[i + 1].as_str())
    }

    /// B228 — the filler's two `-f lavfi` inputs carry the rendition's OWN
    /// size and rate, never a guess: `color` gets `FillerSpec::width`/
    /// `height` and `opts.source_frame_rate` (the same value a real segment
    /// of this rendition pins `-r`/`-enc_time_base` to below); `anullsrc`
    /// appears only when the rendition muxes audio.
    #[test]
    fn filler_argv_uses_two_lavfi_inputs_sized_from_the_fillerspec_and_the_source_rate() {
        // Filler is a JOB-LEVEL fact, not read off `opts` by the argv
        // builder (`TranscodeOptions::filler` is `#[serde(skip)]` — see its
        // doc comment) — so it is passed explicitly here, exactly as
        // `spawn_job_args` passes `JobSpec::filler`, not folded into `opts`
        // the way `build_args`'s two-arg test wrapper would silently drop.
        let mut o = filler_opts();
        let spec = FillerSpec {
            width: 128,
            height: 72,
            audio_codec: Some(AudioCodec::Aac),
        };
        o.filler = Some(spec);
        let a = build_args_for_device(
            "/m/foo.mkv",
            &o,
            crate::protocol::DeviceId::Cpu,
            "pipe:1",
            crate::DecodeOffload::Allowed,
            Some(spec),
        );
        let joined = a.join(" ");
        assert!(
            joined.contains("-f lavfi -i color=c=black:size=128x72:rate=24000/1001"),
            "{joined}"
        );
        assert!(
            joined.contains("-f lavfi -i anullsrc=r=48000:cl=stereo"),
            "{joined}"
        );
        assert_eq!(
            a.iter().filter(|x| x.as_str() == "lavfi").count(),
            2,
            "one lavfi input for video, one for audio: {joined}"
        );

        // Video-only rendition (no muxed audio to substitute silence for):
        // no anullsrc input at all.
        let video_only_spec = FillerSpec {
            width: 128,
            height: 72,
            audio_codec: None,
        };
        let vo = build_args_for_device(
            "/m/foo.mkv",
            &o,
            crate::protocol::DeviceId::Cpu,
            "pipe:1",
            crate::DecodeOffload::Allowed,
            Some(video_only_spec),
        )
        .join(" ");
        assert!(vo.contains("-f lavfi -i color=c=black"), "{vo}");
        assert!(!vo.contains("anullsrc"), "{vo}");
    }

    /// B228 — a filler decodes NOTHING and burns NOTHING: even when the
    /// FAILED real attempt's own options carry a burn index and a
    /// muxed-audio copy source (the ordinary shape for the rendition this
    /// window belongs to), the filler argv must not seek, hwaccel, map, or
    /// otherwise reference any of it — a broken filler-input branch that
    /// fell through to the real-segment code would reproduce exactly the
    /// B228 500 (the real input cannot be decoded), invisibly to every cache
    /// test, which drives a fake worker that never looks at the argv at all.
    #[test]
    fn filler_argv_carries_no_seek_hwaccel_map_or_burn_remnants() {
        let mut o = filler_opts();
        o.burn_subtitle_stream_index = Some(2);
        o.burn_intent = true;
        o.audio_source_stream_index = Some(3);
        o.muxed_audio_source = Some(MuxedAudio {
            path: std::path::PathBuf::from("/cache/audio/continuous.m4s"),
            start_seconds: 5000.0,
        });
        o.filler = Some(FillerSpec {
            width: 128,
            height: 72,
            audio_codec: Some(AudioCodec::Aac),
        });

        let a = build_args_for_device(
            "/m/foo.mkv",
            &o,
            crate::protocol::DeviceId::Hw {
                accel: HwAccel::Nvenc,
                index: 0,
            },
            "/out.m4s",
            crate::DecodeOffload::Allowed,
            o.filler,
        );
        let joined = a.join(" ");
        assert!(
            !joined.contains("-ss"),
            "no seek against a synthetic source: {joined}"
        );
        assert!(
            !joined.contains("-hwaccel"),
            "nothing here is decoded: {joined}"
        );
        assert!(
            !joined.contains("/m/foo.mkv"),
            "the real input path must not appear: {joined}"
        );
        assert!(
            !joined.contains("/cache/audio/continuous.m4s"),
            "the muxed-audio copy source must not appear: {joined}"
        );
        assert!(
            !a.iter().any(|x| x == "-map"),
            "default selection resolves the two lavfi inputs unambiguously: {joined}"
        );
        assert!(!joined.contains("subtitles="), "no burn filter: {joined}");
        assert!(
            !joined.contains("overlay"),
            "no image-subtitle burn graph: {joined}"
        );
        assert_eq!(
            a.iter().filter(|x| x.as_str() == "-i").count(),
            2,
            "exactly the two lavfi inputs, nothing else: {joined}"
        );
    }

    /// V153 — a filler must come off the SAME encoder-selection path as a
    /// real segment of the same rendition/device, or its bitstream is
    /// incompatible with the shared init the real segments already
    /// published (#114). Pinned on both CPU (libx264) and NVENC, since the
    /// two take different branches through the encoder-selection match.
    #[test]
    fn filler_and_a_real_segment_of_the_same_rendition_share_an_identical_encoder_tail() {
        let tail_flags = [
            "-c:v",
            "-pix_fmt",
            "-b:v",
            "-t",
            "-output_ts_offset",
            "-video_track_timescale",
        ];
        for device in [
            crate::protocol::DeviceId::Cpu,
            crate::protocol::DeviceId::Hw {
                accel: HwAccel::Nvenc,
                index: 0,
            },
        ] {
            let real_opts = filler_opts();
            let mut filler_opts = real_opts.clone();
            filler_opts.filler = Some(FillerSpec {
                width: 128,
                height: 72,
                audio_codec: None,
            });

            let real = build_args_for_device(
                "/m/foo.mkv",
                &real_opts,
                device,
                "/real.m4s",
                crate::DecodeOffload::Allowed,
                None,
            );
            let filler = build_args_for_device(
                "/m/foo.mkv",
                &filler_opts,
                device,
                "/filler.m4s",
                crate::DecodeOffload::Allowed,
                filler_opts.filler,
            );

            for flag in tail_flags {
                assert_eq!(
                    flag_value(&filler, flag),
                    flag_value(&real, flag),
                    "{flag} must match between filler and real on {device:?}\nreal:   {real:?}\nfiller: {filler:?}"
                );
            }
            // The frame-grid pin (`-r` hw / `-enc_time_base` sw) is part of
            // the same shared-timeline contract and must agree too.
            assert_eq!(
                real.iter().any(|x| x == "-r"),
                filler.iter().any(|x| x == "-r"),
                "on {device:?}: real {real:?} filler {filler:?}"
            );
            assert_eq!(
                real.iter().any(|x| x == "-enc_time_base"),
                filler.iter().any(|x| x == "-enc_time_base"),
                "on {device:?}: real {real:?} filler {filler:?}"
            );
        }
    }

    #[test]
    fn args_include_seek_and_duration_when_set() {
        let mut o = opts();
        o.start_position_ticks = 50_000_000; // 5 seconds in Jellyfin ticks
        o.duration_ticks = Some(100_000_000); // 10 seconds
        let a = build_args("/m/foo.mkv", &o);
        let joined = a.join(" ");
        assert!(joined.contains("-ss 5.000"), "{joined}");
        assert!(joined.contains("-t 10.000"), "{joined}");
        assert!(joined.contains("-i /m/foo.mkv"), "{joined}");
        assert!(joined.contains("-c:v libx264"), "{joined}");
        // Software encode forces broad-compat 8-bit 4:2:0.
        assert!(joined.contains("-pix_fmt yuv420p"), "{joined}");
        assert!(joined.contains("-c:a aac"), "{joined}");
        assert!(joined.contains("-f mp4"), "{joined}");
        assert!(joined.contains("pipe:1"));
    }

    #[test]
    fn software_h264_gets_speed_preset_and_bounded_threads() {
        // The parallel-small-encodes design: each software job must be
        // speed-first (x264 default `medium` runs below realtime under
        // load) and thread-bounded (an uncapped encoder auto-threads over
        // every core, so `cores` admitted jobs thrash each other and ALL
        // slow below realtime — the measured 3.5-12 s per 6 s segment
        // phone-playback hang).
        let a = build_args("/m/foo.mkv", &opts());
        let joined = a.join(" ");
        assert!(joined.contains("-c:v libx264"), "{joined}");
        assert!(joined.contains("-preset veryfast"), "{joined}");
        let cap = sw_encode_threads().to_string();
        // Bounded on BOTH sides: decoder (input-side, before `-i`) and
        // encoder (output-side).
        let i_pos = a.iter().position(|s| s == "-i").expect("has -i");
        let thread_positions: Vec<usize> = a
            .iter()
            .enumerate()
            .filter(|(_, s)| s.as_str() == "-threads")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            thread_positions.len(),
            2,
            "decoder + encoder thread caps: {joined}"
        );
        assert!(
            thread_positions[0] < i_pos,
            "decoder cap must precede -i: {joined}"
        );
        assert!(
            thread_positions[1] > i_pos,
            "encoder cap follows -i: {joined}"
        );
        for p in thread_positions {
            assert_eq!(a[p + 1], cap, "{joined}");
        }
    }

    #[test]
    fn nvenc_h264_keeps_hw_preset_vocabulary() {
        // `-preset veryfast` is x264/x265 vocabulary; NVENC's presets are
        // p1-p7/hq/ll — passing veryfast aborts the encode. The speed
        // preset must stay scoped to the software encoders.
        let a = build_args_for_device(
            "/m/foo.mkv",
            &opts(),
            crate::protocol::DeviceId::hw(HwAccel::Nvenc, 0),
            "pipe:1",
            crate::DecodeOffload::Allowed,
            None,
        );
        let joined = a.join(" ");
        assert!(joined.contains("h264_nvenc"), "{joined}");
        assert!(!joined.contains("-preset veryfast"), "{joined}");
        // Software DECODE still feeds the GPU encoder here (no -hwaccel
        // input wiring), so the input-side decoder cap stays.
        let i_pos = a.iter().position(|s| s == "-i").expect("has -i");
        let dec_cap = a.iter().position(|s| s == "-threads").expect("dec cap");
        assert!(dec_cap < i_pos, "{joined}");
    }

    #[test]
    fn video_copy_skips_thread_caps() {
        // Remux does no video decode/encode — no thread caps to apply.
        let mut o = opts();
        o.video = Some(VideoCodec::Copy);
        let joined = build_args("/m/foo.mkv", &o).join(" ");
        assert!(joined.contains("-c:v copy"), "{joined}");
        assert!(!joined.contains("-threads"), "{joined}");
        assert!(!joined.contains("-preset"), "{joined}");
    }

    #[test]
    fn args_suppress_muxed_subtitles() {
        // pharos delivers subtitles out-of-band (Stream.js / WebVTT /
        // MediaAttachments), never muxed into the transcoded AV container.
        // Without `-sn`, ffmpeg's default stream selection picks up a source
        // subtitle and muxes it as a `mov_text` track — producing a 3-track
        // fMP4 (video + audio + text) that bloats every VP9 segment and can
        // confuse hls.js's timeline mapping. Proven against a live segment:
        // the deployed VP9 stream carried a spurious `text` track.
        let joined = build_args("/m/x.mkv", &opts()).join(" ");
        assert!(
            joined.contains(" -sn "),
            "must suppress muxed subtitles: {joined}"
        );
    }

    #[test]
    fn vp9_webm_args_are_realtime_and_skip_movflags() {
        let o = TranscodeOptions {
            source_video_codec: None,
            source_video_kind: Default::default(),
            source_frame_rate: None,
            container: Container::WebM,
            video: Some(VideoCodec::Vp9),
            audio: Some(AudioCodec::Opus),
            video_bitrate_bps: Some(2_000_000),
            audio_bitrate_bps: Some(128_000),
            start_position_ticks: 0,
            duration_ticks: None,
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            decode_preroll_seconds: None,
            muxed_audio_source: None,
            filler: None,
            video_3d_format: None,
            stereo_output: StereoOutput::Preserve,
            tonemap: Default::default(),
            output_size: None,
        };
        let joined = build_args("/m/x.mkv", &o).join(" ");
        assert!(joined.contains("-c:v libvpx-vp9"), "{joined}");
        assert!(joined.contains("-c:a libopus"), "{joined}");
        // Opus downmixes to stereo — a 5.1(side) source otherwise aborts the
        // encode ("Invalid channel layout for mapping family -1").
        assert!(joined.contains("-ac 2"), "{joined}");
        assert!(joined.contains("-f webm"), "{joined}");
        // Realtime pacing is mandatory for a live libvpx encode.
        assert!(joined.contains("-deadline realtime"), "{joined}");
        assert!(joined.contains("-cpu-used 8"), "{joined}");
        assert!(joined.contains("-row-mt 1"), "{joined}");
        // Benchmark-tuned (scratchpad/vp9bench): tile-columns 2 (not 4) —
        // enough parallelism for realtime, fewer tile boundaries → equal/better
        // SSIM + smaller output; no `-frame-parallel` (deprecated, no benefit);
        // `-lag-in-frames 0` (realtime, no lookahead); a small thread cap so
        // concurrent streams don't oversubscribe the cores.
        assert!(joined.contains("-tile-columns 2"), "{joined}");
        assert!(!joined.contains("-tile-columns 4"), "{joined}");
        assert!(!joined.contains("-frame-parallel"), "{joined}");
        assert!(joined.contains("-lag-in-frames 0"), "{joined}");
        assert!(joined.contains("-threads "), "{joined}");
        // `-movflags` is mp4-only; the webm muxer rejects it.
        assert!(!joined.contains("-movflags"), "{joined}");
    }

    #[test]
    fn fmp4_segments_are_source_anchored() {
        // The VP9-in-HLS path generates each segment as an independent
        // `ffmpeg -ss N*6 -t 6` run. Left to its defaults the mp4 muxer
        // zero-bases every run, so segments only concatenate if tfdt is
        // rewritten onto a nominal 6.0 s grid afterwards — and forcing that
        // grid desyncs A/V progressively (video/audio real content ≈ 6.012 /
        // 6.006 s per segment). Instead, anchor every segment to the SOURCE
        // timeline at the muxer (`-output_ts_offset`), so consecutive
        // segments tile exactly and both tracks share one clock:
        // - `-enc_time_base 1:90000`: without it libvpx quantizes timestamps
        //   to whole frame durations, randomly dropping/gapping the boundary
        //   frame (±1 frame per segment).
        // - `-avoid_negative_ts disabled`: the mp4 muxer must not re-shift
        //   the anchored timestamps (opus preskip makes seg 0 slightly
        //   negative; fmp4.rs clamps that).
        // - `+frag_discont`: per-segment runs are discontinuous by design.
        let o = TranscodeOptions {
            source_video_codec: None,
            source_video_kind: Default::default(),
            source_frame_rate: None,
            container: Container::Fmp4,
            video: Some(VideoCodec::Vp9),
            audio: Some(AudioCodec::Opus),
            video_bitrate_bps: Some(2_000_000),
            audio_bitrate_bps: Some(128_000),
            start_position_ticks: 30 * 10_000_000, // segment 5 → 30 s
            duration_ticks: Some(6 * 10_000_000),
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            decode_preroll_seconds: None,
            muxed_audio_source: None,
            filler: None,
            video_3d_format: None,
            stereo_output: StereoOutput::Preserve,
            tonemap: Default::default(),
            output_size: None,
        };
        let joined = build_args("/m/x.mkv", &o).join(" ");
        assert!(joined.contains("-enc_time_base 1:90000"), "{joined}");
        assert!(
            joined.contains("-movflags +empty_moov+frag_keyframe+default_base_moof+frag_discont"),
            "{joined}"
        );
        assert!(joined.contains("-avoid_negative_ts disabled"), "{joined}");
        assert!(joined.contains("-output_ts_offset 30.000"), "{joined}");
    }

    #[test]
    fn fmp4_h264_on_nvenc_omits_enc_time_base_but_keeps_fragmentation() {
        use crate::protocol::DeviceId;
        // Regression (live prod break): h264_nvenc rejects an externally-forced
        // `-enc_time_base` and emits a broken/empty bitstream → truncated fMP4 →
        // empty init → 500. The flag must be SOFTWARE-ONLY. The mux-side
        // source-anchoring (movflags fragmentation + `-output_ts_offset`) is
        // codec/encoder-agnostic and MUST still be present so hw fMP4 segments
        // tile on one timeline.
        let o = TranscodeOptions {
            source_video_codec: None,
            source_video_kind: Default::default(),
            source_frame_rate: None,
            container: Container::Fmp4,
            video: Some(VideoCodec::H264),
            audio: None,
            video_bitrate_bps: Some(4_000_000),
            audio_bitrate_bps: None,
            start_position_ticks: 30 * 10_000_000,
            duration_ticks: Some(6 * 10_000_000),
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            decode_preroll_seconds: None,
            muxed_audio_source: None,
            filler: None,
            video_3d_format: None,
            stereo_output: StereoOutput::Preserve,
            tonemap: Default::default(),
            output_size: None,
        };
        let nvenc = build_args_for_device(
            "/m/x.mkv",
            &o,
            DeviceId::hw(HwAccel::Nvenc, 0),
            "out.m4s",
            crate::DecodeOffload::Allowed,
            None,
        )
        .join(" ");
        assert!(
            !nvenc.contains("-enc_time_base"),
            "nvenc fMP4 must NOT force enc_time_base: {nvenc}"
        );
        assert!(
            nvenc.contains("-movflags +empty_moov+frag_keyframe+default_base_moof+frag_discont"),
            "hw fMP4 keeps fragmentation: {nvenc}"
        );
        assert!(
            nvenc.contains("-output_ts_offset 30.000"),
            "hw fMP4 keeps source anchoring: {nvenc}"
        );

        // The SAME opts on the software (CPU, crate::DecodeOffload::Allowed) encoder DO keep the flag.
        let cpu = build_args_for_device(
            "/m/x.mkv",
            &o,
            DeviceId::Cpu,
            "out.m4s",
            crate::DecodeOffload::Allowed,
            None,
        )
        .join(" ");
        assert!(
            cpu.contains("-enc_time_base 1:90000"),
            "software fMP4 keeps enc_time_base: {cpu}"
        );
    }

    #[test]
    fn progressive_mp4_stays_zero_based() {
        // Progressive (non-HLS) MP4 keeps ffmpeg's default zero-based
        // timestamps: the client plays a single stream from the requested
        // position and expects it to start at t≈0. Source-anchoring is a
        // per-segment HLS concern only.
        let mut o = opts(); // Container::Mp4
        o.start_position_ticks = 30 * 10_000_000;
        let joined = build_args("/m/x.mkv", &o).join(" ");
        assert!(!joined.contains("-output_ts_offset"), "{joined}");
        assert!(!joined.contains("-avoid_negative_ts"), "{joined}");
        assert!(!joined.contains("frag_discont"), "{joined}");
        assert!(!joined.contains("-enc_time_base"), "{joined}");
    }

    #[test]
    fn every_segment_container_gets_frame_exact_timestamps_on_software() {
        // An mpegts segment tiles the same shared timeline as an fMP4 one, so
        // it needs the same frame-exact boundary treatment. It previously got
        // none: `-enc_time_base` was gated on Fmp4 alone, so every software
        // h264/TS segment quantized its first frame to the encoder's default
        // 1/framerate timebase and duplicated or dropped the boundary frame.
        // Driving this off `Container::is_hls_segment` keeps the two in step.
        for container in [Container::Mpegts, Container::Fmp4] {
            let mut o = opts();
            o.container = container;
            o.start_position_ticks = 30 * 10_000_000;
            let joined = build_args("/m/x.mkv", &o).join(" ");
            assert!(
                joined.contains("-enc_time_base 1:90000"),
                "{container:?} segment must be frame-exact: {joined}"
            );
        }
        // Progressive containers have no boundaries and must not get it.
        for container in [Container::Mp4, Container::WebM, Container::Mkv] {
            let mut o = opts();
            o.container = container;
            let joined = build_args("/m/x.mkv", &o).join(" ");
            assert!(
                !joined.contains("-enc_time_base"),
                "{container:?} is progressive: {joined}"
            );
        }
    }

    #[test]
    fn copy_codecs_skip_bitrate() {
        let o = TranscodeOptions {
            source_video_codec: None,
            source_video_kind: Default::default(),
            source_frame_rate: None,
            container: Container::Mp4,
            video: Some(VideoCodec::Copy),
            audio: Some(AudioCodec::Copy),
            video_bitrate_bps: Some(2_000_000), // ignored when copy
            audio_bitrate_bps: Some(128_000),
            start_position_ticks: 0,
            duration_ticks: None,
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            decode_preroll_seconds: None,
            muxed_audio_source: None,
            filler: None,
            video_3d_format: None,
            stereo_output: StereoOutput::Preserve,
            tonemap: Default::default(),
            output_size: None,
        };
        let a = build_args("/m/x.mp4", &o);
        let joined = a.join(" ");
        assert!(joined.contains("-c:v copy"));
        assert!(joined.contains("-c:a copy"));
        assert!(!joined.contains("-b:v"));
        assert!(!joined.contains("-b:a"));
    }

    #[test]
    fn no_video_emits_vn() {
        let o = TranscodeOptions {
            source_video_codec: None,
            source_video_kind: Default::default(),
            source_frame_rate: None,
            container: Container::Mp3,
            video: None,
            audio: Some(AudioCodec::Mp3),
            video_bitrate_bps: None,
            audio_bitrate_bps: Some(192_000),
            start_position_ticks: 0,
            duration_ticks: None,
            audio_source_stream_index: None,
            burn_subtitle_stream_index: None,
            burn_intent: false,
            burn_subtitle_is_text: false,
            burn_subtitle_ass_path: None,
            burn_fonts_dir: None,
            decode_preroll_seconds: None,
            muxed_audio_source: None,
            filler: None,
            video_3d_format: None,
            stereo_output: StereoOutput::Preserve,
            tonemap: Default::default(),
            output_size: None,
        };
        let a = build_args("/m/x.flac", &o);
        let joined = a.join(" ");
        assert!(joined.contains("-vn"));
        assert!(joined.contains("-c:a libmp3lame"));
    }

    #[test]
    fn audio_stream_index_emits_explicit_map() {
        let mut o = opts();
        o.audio_source_stream_index = Some(2);
        let a = build_args("/m/x.mkv", &o);
        let joined = a.join(" ");
        // Only the PRIMARY video (`0:v:0`), never all video (`0:v?`): a source
        // with an embedded cover-art / attached-picture second video stream
        // (common in anime releases) would otherwise have BOTH mapped, and the
        // encoder chokes on the poster ("Error sending frames to consumers:
        // Invalid argument" → the whole segment 500s). ffmpeg's default
        // stream-selection (used when no audio track is chosen) already picks a
        // single primary video, which is why default playback works; the
        // explicit-map branch must match it. See B6.
        assert!(joined.contains("-map 0:v:0?"), "{joined}");
        assert!(!joined.contains("-map 0:v?"), "{joined}");
        assert!(joined.contains("-map 0:a:2"), "{joined}");
    }

    #[test]
    fn audio_stream_index_default_skips_map_clause() {
        let o = opts();
        let a = build_args("/m/x.mkv", &o);
        let joined = a.join(" ");
        // Exact token, not a substring of the joined argv: `-map_chapters` is
        // not a stream map, and a `contains("-map")` check reads it as one.
        assert!(!a.iter().any(|x| x == "-map"), "{joined}");
    }

    #[test]
    fn burn_subtitle_uses_overlay_filter_complex() {
        // B40 — burn-in is only ever requested for IMAGE subs (PGS/VOBSUB),
        // which the text-only `subtitles=` filter cannot render ("Only text
        // based subtitles are currently supported" — every Film BA segment
        // 500'd). The burn must ride an overlay filter_complex with explicit
        // maps (a filter_complex disables default stream selection).
        let mut o = opts();
        o.burn_subtitle_stream_index = Some(3);
        let a = build_args("/m/x.mkv", &o);
        let joined = a.join(" ");
        assert!(
            joined.contains("-filter_complex [0:v:0][0:s:3]overlay=eof_action=pass[vout]"),
            "{joined}"
        );
        assert!(joined.contains("-map [vout]"), "{joined}");
        assert!(joined.contains("-map 0:a:0?"), "{joined}");
        assert!(!joined.contains("subtitles="), "{joined}");
        // Video must not ALSO be mapped from the source.
        assert!(!joined.contains("-map 0:v:0?"), "{joined}");
    }

    #[test]
    fn ffmpeg_filter_escape_double_escapes_filtergraph_specials() {
        // ffmpeg parses a filter option value through two levels (filtergraph
        // tokenizer + option-value parser), so specials need escaping twice.
        // A plain path is untouched.
        assert_eq!(ffmpeg_filter_escape("/m/plain.mkv"), "/m/plain.mkv");
        // An apostrophe (the common breakage — `Ocean's.mkv`) must reach libass
        // as a literal, so it emerges triple-backslashed + quote.
        assert_eq!(ffmpeg_filter_escape("a'b"), "a\\\\\\'b");
        // Filtergraph delimiters `[ ] ,` (release-tag paths like `[x],1`) get a
        // single backslash — they are inert at the option-value level.
        assert_eq!(ffmpeg_filter_escape("a[b],c"), "a\\[b\\]\\,c");
        // A literal `:` (rare on-disk, but legal) is escaped for the option
        // parser then its backslash survives level 1.
        assert_eq!(ffmpeg_filter_escape("a:b"), "a\\\\:b");
    }

    #[test]
    fn burn_text_subtitle_uses_subtitles_vf_with_setpts_alignment() {
        // Task 7 — a TEXT/ASS burn rasterizes via libass' `subtitles=` filter
        // (NOT overlay, which is bitmap-only). It is a plain `-vf` (single
        // input), so it keeps ffmpeg's default stream selection: no
        // `-filter_complex`, no `-map [vout]`. Because the filter renders by
        // frame PTS off a from-zero demuxer, a mid-file segment brackets it with
        // `setpts` so it sees ABSOLUTE time (right cue) while output stays
        // zero-based (verified in tests/it_analysis/subtitle_burn_ass.rs).
        //
        // The lift is the point ffmpeg SEEKED to, which the decode preroll puts
        // `DECODE_PREROLL_SECONDS` before the segment start (27 − 15 = 12): the
        // input seek is what re-bases the frame PTS the filter reads.
        let mut o = opts();
        o.start_position_ticks = 27 * 10_000_000; // 27 s segment start
        o.burn_subtitle_stream_index = Some(2);
        o.burn_subtitle_is_text = true;
        let a = build_args("/m/x.mkv", &o);
        let joined = a.join(" ");
        assert!(
            joined.contains(
                "-vf setpts=PTS+12.000000/TB,subtitles=filename=/m/x.mkv:si=2,setpts=PTS-12.000000/TB"
            ),
            "{joined}"
        );
        // Never the image overlay path for text.
        assert!(!joined.contains("-filter_complex"), "{joined}");
        assert!(!joined.contains("overlay="), "{joined}");
        assert!(!joined.contains("-map [vout]"), "{joined}");
        // Default stream selection handles audio here (no explicit index set).
        assert!(!joined.contains("-map "), "{joined}");
        // Still a real re-encode (filtering requires it).
        assert!(joined.contains("-c:v libx264"), "{joined}");
    }

    #[test]
    fn burn_text_subtitle_from_ass_sidecar_reads_sidecar_not_source() {
        // The fix — a TEXT/ASS burn with a pre-extracted `.ass` sidecar points
        // the `subtitles` filter at the SMALL local file (`filename=<ass>`, NO
        // `si=` — single-track sidecar) + the extracted `fontsdir`, NOT the
        // whole source (which ffmpeg would re-demux end-to-end once per HLS
        // segment). The `setpts` sandwich stays (sidecar keeps absolute times).
        let mut o = opts();
        o.start_position_ticks = 27 * 10_000_000;
        o.burn_subtitle_stream_index = Some(2);
        o.burn_subtitle_is_text = true;
        o.burn_subtitle_ass_path = Some(std::path::PathBuf::from("/cache/subs/x.ass"));
        o.burn_fonts_dir = Some(std::path::PathBuf::from("/cache/fonts/9"));
        let joined = build_args("/m/whole-source.mkv", &o).join(" ");
        assert!(
            joined.contains(
                "-vf setpts=PTS+12.000000/TB,\
                 subtitles=filename=/cache/subs/x.ass:fontsdir=/cache/fonts/9,\
                 setpts=PTS-12.000000/TB"
            ),
            "{joined}"
        );
        // Must NOT re-demux the source: no `filename=<source>` and no `si=`.
        assert!(!joined.contains("whole-source.mkv:si="), "{joined}");
        assert!(!joined.contains("si=2"), "{joined}");
    }

    #[test]
    fn burn_text_subtitle_sidecar_without_fonts_omits_fontsdir() {
        // No embedded fonts → no `:fontsdir=`; libass falls back to defaults.
        let mut o = opts();
        o.burn_subtitle_stream_index = Some(0);
        o.burn_subtitle_is_text = true;
        o.burn_subtitle_ass_path = Some(std::path::PathBuf::from("/cache/subs/y.ass"));
        let joined = build_args("/m/x.mkv", &o).join(" ");
        assert!(
            joined.contains("-vf subtitles=filename=/cache/subs/y.ass"),
            "{joined}"
        );
        assert!(!joined.contains("fontsdir"), "{joined}");
        assert!(!joined.contains(":si="), "{joined}");
    }

    #[test]
    fn burn_text_subtitle_without_sidecar_falls_back_to_source_si() {
        // No sidecar produced (e.g. memory-only cache / extraction failed) →
        // the burn degrades to the source-file form so it still works, just
        // slower. This is the safety net the resolver relies on.
        let mut o = opts();
        o.burn_subtitle_stream_index = Some(2);
        o.burn_subtitle_is_text = true;
        o.burn_subtitle_ass_path = None;
        let joined = build_args("/m/x.mkv", &o).join(" ");
        assert!(
            joined.contains("-vf subtitles=filename=/m/x.mkv:si=2"),
            "{joined}"
        );
    }

    #[test]
    fn burn_text_subtitle_at_zero_skips_setpts() {
        // A segment starting at 0 (or a progressive stream from the top) has no
        // absolute-time offset, so the setpts bracket is omitted — plain
        // `subtitles=`.
        let mut o = opts();
        o.burn_subtitle_stream_index = Some(0);
        o.burn_subtitle_is_text = true;
        let joined = build_args("/m/x.mkv", &o).join(" ");
        assert!(
            joined.contains("-vf subtitles=filename=/m/x.mkv:si=0"),
            "{joined}"
        );
        assert!(!joined.contains("setpts"), "{joined}");
    }

    #[test]
    fn burn_text_subtitle_with_audio_index_maps_that_track() {
        // Text burn keeps default selection UNLESS an explicit audio track is
        // requested, in which case the normal map path (not the overlay path)
        // routes video + the chosen audio.
        let mut o = opts();
        o.burn_subtitle_stream_index = Some(0);
        o.burn_subtitle_is_text = true;
        o.audio_source_stream_index = Some(3);
        let joined = build_args("/m/x.mkv", &o).join(" ");
        assert!(joined.contains("-map 0:v:0?"), "{joined}");
        assert!(joined.contains("-map 0:a:3"), "{joined}");
        assert!(joined.contains("subtitles=filename="), "{joined}");
        assert!(!joined.contains("-filter_complex"), "{joined}");
    }

    #[test]
    fn burn_subtitle_with_explicit_audio_maps_that_track() {
        let mut o = opts();
        o.burn_subtitle_stream_index = Some(1);
        o.audio_source_stream_index = Some(2);
        let a = build_args("/m/x.mkv", &o);
        let joined = a.join(" ");
        assert!(joined.contains("-map [vout]"), "{joined}");
        assert!(joined.contains("-map 0:a:2"), "{joined}");
        assert!(!joined.contains("-map 0:v:0?"), "{joined}");
    }

    /// A deep start must reach its position by SEEKING, never by demuxing the
    /// file from 0 — that cost tens of seconds per segment deep into a movie.
    /// The decode preroll trims a bounded amount on the output side, so what
    /// these guard is that the bounded part stays bounded: the input seek must
    /// land within one preroll of the requested start.
    fn assert_seeks_rather_than_demuxing_from_zero(a: &[String], start_secs: f64) {
        let (before, after) = seek_before_and_after_input(a);
        let input_seek = before.expect("a deep start must use an input seek");
        assert!(
            input_seek >= start_secs - DECODE_PREROLL_SECONDS - 1e-6,
            "input seek {input_seek} is further back than one preroll before \
             {start_secs} — that is a decode-from-0 in disguise: {a:?}"
        );
        let trim = after.unwrap_or(0.0);
        assert!(
            trim <= DECODE_PREROLL_SECONDS + 1e-6,
            "output-side trim {trim} exceeds the preroll: {a:?}"
        );
    }

    #[test]
    fn burn_subtitle_with_seek_uses_input_seek() {
        // B40 — overlay reads the subtitle stream from the SAME input, so an
        // input-side seek moves video + subs together AND stays fast (the old
        // text-filter burn forced output seeking = decode-from-0, tens of
        // seconds per segment deep into a movie).
        let mut o = opts();
        o.start_position_ticks = 6_000_000_000; // 600 s — deep into the file
        o.burn_subtitle_stream_index = Some(0);
        let a = build_args("/m/x.mkv", &o);
        assert_seeks_rather_than_demuxing_from_zero(&a, 600.0);
    }

    #[test]
    fn seek_without_subs_uses_input_seek() {
        let mut o = opts();
        o.start_position_ticks = 6_000_000_000; // 600 s
        let a = build_args("/m/x.mkv", &o);
        assert_seeks_rather_than_demuxing_from_zero(&a, 600.0);
    }

    #[test]
    fn vaapi_device_emits_render_node_and_hwupload() {
        use crate::protocol::DeviceId;
        let o = opts(); // H264
        let a = build_args_for_device(
            "/m/x.mkv",
            &o,
            DeviceId::hw(HwAccel::Vaapi, 1),
            "out.ts",
            crate::DecodeOffload::Allowed,
            None,
        );
        let joined = a.join(" ");
        assert!(
            joined.contains("-vaapi_device /dev/dri/renderD129"),
            "{joined}"
        );
        assert!(joined.contains("format=nv12,hwupload"), "{joined}");
        assert!(joined.contains("-c:v h264_vaapi"), "{joined}");
        // VAAPI sets the format via the filter (nv12 in GPU memory), not a
        // software `-pix_fmt` (which would clash with the hw frames).
        assert!(!joined.contains("-pix_fmt"), "{joined}");
    }

    const TONEMAP_CORE: &str = "zscale=t=linear:npl=203:p=bt709:dither=none,format=gbrpf32le,\
         tonemap=tonemap=mobius:param=0.35:desat=0,zscale=t=bt709:m=bt709:r=tv:dither=none";

    fn vf_of(device: crate::protocol::DeviceId, o: &TranscodeOptions) -> Option<String> {
        let a = build_args_for_device(
            "/m/x.mkv",
            o,
            device,
            "out.ts",
            crate::DecodeOffload::Allowed,
            None,
        );
        a.iter().position(|x| x == "-vf").map(|i| a[i + 1].clone())
    }

    fn hdr_opts() -> TranscodeOptions {
        let mut o = opts();
        o.tonemap = crate::options::Tonemap::HdrToSdr;
        o
    }

    #[test]
    fn tonemap_software_ends_in_yuv420p_before_the_encoder() {
        let vf = vf_of(crate::protocol::DeviceId::Cpu, &hdr_opts()).expect("-vf");
        assert_eq!(vf, format!("{TONEMAP_CORE},format=yuv420p"));
    }

    #[test]
    fn tonemap_cpu_chain_uses_the_bt2408_reference_white_of_the_gpu_route() {
        let vf = vf_of(crate::protocol::DeviceId::Cpu, &hdr_opts()).expect("-vf");
        assert_eq!(crate::options::CPU_TONEMAP_REFERENCE_WHITE_NITS, 203);
        assert!(vf.contains("zscale=t=linear:npl=203:"), "{vf}");
        assert!(!vf.contains("npl=100"), "{vf}");
        assert!(vf.contains("tonemap=tonemap=mobius:param=0.35:"), "{vf}");
    }

    #[test]
    fn tonemap_nvenc_and_qsv_hand_system_memory_yuv420p_to_the_encoder() {
        use crate::protocol::DeviceId;
        for accel in [HwAccel::Nvenc, HwAccel::Qsv] {
            let vf = vf_of(DeviceId::hw(accel, 0), &hdr_opts()).expect("-vf");
            assert_eq!(vf, format!("{TONEMAP_CORE},format=yuv420p"), "{accel:?}");
        }
    }

    #[test]
    fn tonemap_vaapi_runs_on_cpu_frames_before_hwupload() {
        let vf = vf_of(
            crate::protocol::DeviceId::hw(HwAccel::Vaapi, 0),
            &hdr_opts(),
        )
        .expect("-vf");
        assert_eq!(vf, format!("{TONEMAP_CORE},format=nv12,hwupload"));
    }

    #[test]
    fn sdr_source_never_gets_tonemap_filters() {
        use crate::protocol::DeviceId;
        for d in [
            DeviceId::Cpu,
            DeviceId::hw(HwAccel::Nvenc, 0),
            DeviceId::hw(HwAccel::Qsv, 0),
            DeviceId::hw(HwAccel::Vaapi, 0),
        ] {
            let vf = vf_of(d, &opts()).unwrap_or_default();
            assert!(
                !vf.contains("zscale") && !vf.contains("tonemap"),
                "{d:?}: {vf}"
            );
        }
    }

    #[test]
    fn tonemap_runs_before_a_text_subtitle_is_burned() {
        let mut o = hdr_opts();
        o.burn_subtitle_stream_index = Some(0);
        o.burn_intent = true;
        o.burn_subtitle_is_text = true;
        let vf = vf_of(crate::protocol::DeviceId::Cpu, &o).expect("-vf");
        let tm = vf.find("tonemap=").expect("tonemap");
        let sub = vf.find("subtitles=").expect("subtitles");
        assert!(tm < sub, "{vf}");
    }

    #[test]
    fn tonemap_and_a_stream_copy_do_not_mix() {
        let mut o = hdr_opts();
        o.video = Some(VideoCodec::Copy);
        let a = build_args("/m/x.mkv", &o).join(" ");
        assert!(!a.contains("zscale"), "{a}");
    }

    #[test]
    fn tonemap_rules_out_the_gpu_resident_pipeline() {
        let mut o = resident_opts();
        let dev = crate::protocol::DeviceId::hw(HwAccel::Vaapi, 0);
        assert!(resident_argv_applies(
            &o,
            dev,
            DecodeOffload::Allowed,
            false
        ));
        o.tonemap = crate::options::Tonemap::HdrToSdr;
        assert!(!resident_argv_applies(
            &o,
            dev,
            DecodeOffload::Allowed,
            false
        ));
    }

    #[test]
    fn tonemap_forces_software_decode_on_every_encoder() {
        use crate::protocol::DeviceId;
        for accel in [
            HwAccel::Nvenc,
            HwAccel::Qsv,
            HwAccel::Vaapi,
            HwAccel::VideoToolbox,
        ] {
            let device = DeviceId::hw(accel, 0);
            let o = hdr_opts();
            assert_eq!(
                DecodeAccel::of(&o, device, DecodeOffload::Allowed),
                DecodeAccel::NoDecoderForAccel,
                "{accel:?}"
            );
            let a = build_args_for_device(
                "/m/x.mkv",
                &o,
                device,
                "out.ts",
                DecodeOffload::Allowed,
                None,
            );
            assert!(!a.iter().any(|x| x == "-hwaccel"), "{accel:?}: {a:?}");
            // The control: the same job without tonemap does decode on the GPU.
            assert!(
                DecodeAccel::of(&opts(), device, DecodeOffload::Allowed).is_gpu(),
                "{accel:?}"
            );
        }
    }

    #[test]
    fn per_eye_burn_tonemaps_before_the_split_so_subtitles_stay_sdr() {
        use pharos_core::Video3DFormat as F;
        for text in [true, false] {
            let mut o = hdr_opts();
            o.video_3d_format = Some(F::HalfSideBySide);
            o.stereo_output = StereoOutput::Preserve;
            o.burn_intent = true;
            o.burn_subtitle_stream_index = Some(2);
            o.burn_subtitle_is_text = text;
            let a = build_args("/m/3d.mkv", &o);
            let fc = a
                .iter()
                .position(|x| x == "-filter_complex")
                .expect("-filter_complex");
            let g = &a[fc + 1];
            assert_eq!(g.matches("zscale=t=linear").count(), 1, "{g}");
            assert_in_order(g, &["[0:v:0]", "tonemap=", "split=2[e0][e1]"]);
            let overlay_or_subs = if text { "subtitles=" } else { "overlay=" };
            let tm = g.find("tonemap=").expect("tonemap");
            assert!(tm < g.find(overlay_or_subs).expect("burn"), "{g}");
            assert!(g.ends_with("[vout]") && !g.contains("hstack,zscale"), "{g}");
        }
    }

    fn size_1080() -> crate::output_size::OutputSize {
        crate::output_size::OutputSize::new(1920, 1080).unwrap()
    }

    fn scaled(mut o: TranscodeOptions) -> TranscodeOptions {
        o.output_size = Some(size_1080());
        o
    }

    #[test]
    fn output_size_scales_before_the_tonemap_on_the_cpu_chain() {
        let vf = vf_of(crate::protocol::DeviceId::Cpu, &scaled(hdr_opts())).expect("-vf");
        assert_eq!(vf, format!("scale=1920:1080,{TONEMAP_CORE},format=yuv420p"));
    }

    #[test]
    fn output_size_on_an_sdr_source_is_the_scale_alone() {
        let vf = vf_of(crate::protocol::DeviceId::Cpu, &scaled(opts())).expect("-vf");
        assert_eq!(vf, "scale=1920:1080");
    }

    #[test]
    fn output_size_scales_before_the_vaapi_upload() {
        let dev = crate::protocol::DeviceId::hw(HwAccel::Vaapi, 0);
        assert_eq!(
            vf_of(dev, &scaled(opts())).expect("-vf"),
            "scale=1920:1080,format=nv12,hwupload"
        );
        assert_eq!(
            vf_of(dev, &scaled(hdr_opts())).expect("-vf"),
            format!("scale=1920:1080,{TONEMAP_CORE},format=nv12,hwupload")
        );
    }

    #[test]
    fn output_size_scales_before_a_text_subtitle_is_burned() {
        let mut o = scaled(hdr_opts());
        o.burn_subtitle_stream_index = Some(0);
        o.burn_intent = true;
        o.burn_subtitle_is_text = true;
        let vf = vf_of(crate::protocol::DeviceId::Cpu, &o).expect("-vf");
        assert_in_order(&vf, &["scale=1920:1080", "tonemap=", "subtitles="]);
    }

    #[test]
    fn output_size_follows_a_bitmap_burn_because_its_overlay_is_in_source_pixels() {
        let mut o = scaled(opts());
        o.burn_subtitle_stream_index = Some(3);
        let j = build_args("/m/x.mkv", &o).join(" ");
        assert!(
            j.contains(
                "-filter_complex [0:v:0][0:s:3]overlay=eof_action=pass,scale=1920:1080[vout]"
            ),
            "{j}"
        );
    }

    #[test]
    fn output_size_scales_the_whole_3d_frame_before_the_eyes_split() {
        use pharos_core::Video3DFormat as F;
        let mut o = scaled(hdr_opts());
        o.video_3d_format = Some(F::HalfSideBySide);
        o.stereo_output = StereoOutput::Preserve;
        o.burn_intent = true;
        o.burn_subtitle_stream_index = Some(2);
        o.burn_subtitle_is_text = true;
        let a = build_args("/m/3d.mkv", &o);
        let fc = a.iter().position(|x| x == "-filter_complex").expect("fc");
        let g = &a[fc + 1];
        assert_in_order(
            g,
            &[
                "[0:v:0]scale=1920:1080,",
                "tonemap=",
                "split=2[e0][e1]",
                "subtitles=",
            ],
        );
        assert_eq!(g.matches("scale=1920:1080").count(), 1, "{g}");
    }

    #[test]
    fn output_size_scales_before_the_mono_downmix_crop() {
        use pharos_core::Video3DFormat as F;
        let mut o = scaled(opts());
        o.video_3d_format = Some(F::HalfSideBySide);
        o.stereo_output = StereoOutput::Mono2D;
        let vf = vf_of(crate::protocol::DeviceId::Cpu, &o).expect("-vf");
        assert!(vf.starts_with("scale=1920:1080,crop="), "{vf}");
    }

    #[test]
    fn output_size_in_the_resident_pipeline_is_scale_vaapi() {
        let mut o = resident_opts();
        o.output_size = Some(size_1080());
        let a = pipeline_argv(
            &o,
            crate::protocol::DeviceId::hw(HwAccel::Vaapi, 0),
            DecodeOffload::Allowed,
            VaapiPipeline::Resident,
        );
        let i = a.iter().position(|x| x == "-vf").expect("-vf");
        assert_eq!(a[i + 1], "scale_vaapi=w=1920:h=1080");
    }

    #[test]
    fn output_size_on_the_gpu_tonemap_route_rides_inside_libplacebo() {
        let a = gpu_tonemap_argv(
            &scaled(hdr_opts()),
            crate::protocol::DeviceId::hw(HwAccel::Vaapi, 1),
        );
        let i = a.iter().position(|x| x == "-vf").expect("-vf");
        assert_eq!(
            a[i + 1],
            "libplacebo=tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:\
             color_trc=bt709:range=tv:format=nv12:w=1920:h=1080,hwdownload,format=nv12,\
             hwupload=derive_device=vaapi"
        );
        assert!(!a.join(" ").contains("scale="), "{a:?}");
    }

    #[test]
    fn output_size_on_nvenc_keeps_nvdec_and_scales_with_scale_cuda() {
        let dev = crate::protocol::DeviceId::hw(HwAccel::Nvenc, 0);
        let mut o = scaled(opts());
        o.source_video_codec = Some(SourceCodec::H264);
        assert!(DecodeAccel::of(&o, dev, DecodeOffload::Allowed).is_gpu());
        let a = build_args_for_device("/m/x.mkv", &o, dev, "out.ts", DecodeOffload::Allowed, None);
        let j = a.join(" ");
        assert!(
            j.contains("-hwaccel cuda -hwaccel_output_format cuda"),
            "{j}"
        );
        let i = a.iter().position(|x| x == "-vf").expect("-vf");
        assert_eq!(a[i + 1], "scale_cuda=1920:1080:format=nv12");
        // A -pix_fmt would pull the frames back to system memory.
        assert!(!j.contains("-pix_fmt"), "{j}");
        assert!(j.contains("-c:v h264_nvenc"), "{j}");
    }

    #[test]
    fn output_size_on_nvenc_falls_back_to_the_cpu_scale_when_a_filter_needs_system_frames() {
        let dev = crate::protocol::DeviceId::hw(HwAccel::Nvenc, 0);
        let gpu = |o: &TranscodeOptions| DecodeAccel::of(o, dev, DecodeOffload::Allowed).is_gpu();
        let mut burn = scaled(opts());
        burn.burn_subtitle_stream_index = Some(2);
        let hdr = scaled(hdr_opts());
        for o in [burn, hdr] {
            let mut o = o;
            o.source_video_codec = Some(SourceCodec::H264);
            assert!(!gpu(&o));
            let j =
                build_args_for_device("/m/x.mkv", &o, dev, "out.ts", DecodeOffload::Allowed, None)
                    .join(" ");
            assert!(!j.contains("scale_cuda"), "{j}");
            assert!(j.contains("scale=1920:1080"), "{j}");
            assert!(j.contains("-pix_fmt yuv420p"), "{j}");
        }
    }

    #[test]
    fn a_filler_window_is_generated_at_the_output_size() {
        let o = scaled(opts());
        let f = options::FillerSpec {
            width: 3840,
            height: 2160,
            audio_codec: None,
        };
        let a = build_args_for_pipeline(
            "/m/x.mkv",
            &o,
            crate::protocol::DeviceId::Cpu,
            "out.ts",
            DecodeOffload::Allowed,
            Some(f),
            VaapiPipeline::Hybrid,
        )
        .join(" ");
        assert!(a.contains("color=c=black:size=1920x1080:"), "{a}");
        assert!(!a.contains("scale="), "a filler is not scaled again: {a}");
    }

    #[test]
    fn output_size_moves_the_rendition_key_only_when_set() {
        let p = std::path::Path::new("/m/x.mkv");
        let base = RenditionKey::new(p, &opts());
        assert_eq!(base, RenditionKey::new(p, &opts()));
        assert_ne!(base, RenditionKey::new(p, &scaled(opts())));
        let json = serde_json::to_string(&opts()).unwrap();
        assert!(
            !json.contains("output_size"),
            "unscaled canon moved: {json}"
        );
    }

    #[test]
    fn tonemap_decision_follows_the_range_type_and_labels_are_distinct() {
        use crate::options::Tonemap;
        assert_eq!(
            Tonemap::for_range_type(pharos_core::VideoRangeType::Hdr10),
            Tonemap::HdrToSdr
        );
        assert_eq!(
            Tonemap::for_range_type(pharos_core::VideoRangeType::Hlg),
            Tonemap::HdrToSdr
        );
        assert_eq!(
            Tonemap::for_range_type(pharos_core::VideoRangeType::Sdr),
            Tonemap::Off
        );
        let labels: std::collections::HashSet<_> = Tonemap::ALL.iter().map(|t| t.label()).collect();
        assert_eq!(labels.len(), Tonemap::ALL.len());
    }

    fn gpu_tonemap_argv(o: &TranscodeOptions, dev: crate::protocol::DeviceId) -> Vec<String> {
        build_args_for_pipeline(
            "/m/x.mkv",
            o,
            dev,
            "out.ts",
            DecodeOffload::Allowed,
            None,
            VaapiPipeline::GpuTonemap,
        )
    }

    #[test]
    fn gpu_tonemap_argv_decodes_on_vulkan_and_tonemaps_in_libplacebo() {
        use crate::protocol::DeviceId;
        let a = gpu_tonemap_argv(&hdr_opts(), DeviceId::hw(HwAccel::Vaapi, 1));
        let j = a.join(" ");
        assert_in_order(
            &j,
            &[
                "-init_hw_device vaapi=va:/dev/dri/renderD129",
                "-init_hw_device vulkan=vk@va",
                "-filter_hw_device vk",
                "-hwaccel vulkan",
                "-hwaccel_output_format vulkan",
                "-hwaccel_device vk",
                "-i /m/x.mkv",
                "-vf libplacebo=tonemapping=bt.2390:colorspace=bt709:color_primaries=bt709:\
                 color_trc=bt709:range=tv:format=nv12,hwdownload,format=nv12,\
                 hwupload=derive_device=vaapi",
                "-c:v h264_vaapi",
            ],
        );
        assert!(!j.contains("-vaapi_device"), "{j}");
        assert!(
            !j.contains("zscale") && !j.contains("tonemap=tonemap"),
            "{j}"
        );
        assert!(!j.contains("-hwaccel vaapi"), "{j}");
    }

    #[test]
    fn gpu_tonemap_is_only_expressible_for_jobs_that_can_run_it() {
        use crate::protocol::DeviceId;
        let vaapi = DeviceId::hw(HwAccel::Vaapi, 0);
        let cpu_chain = |o: &TranscodeOptions, dev| {
            build_args_for_pipeline(
                "/m/x.mkv",
                o,
                dev,
                "out.ts",
                DecodeOffload::Allowed,
                None,
                VaapiPipeline::Hybrid,
            )
        };
        let mut cases: Vec<(&str, TranscodeOptions, DeviceId)> = Vec::new();
        cases.push(("software", hdr_opts(), DeviceId::Cpu));
        cases.push(("nvenc", hdr_opts(), DeviceId::hw(HwAccel::Nvenc, 0)));
        cases.push(("sdr", opts(), vaapi));
        let mut burn = hdr_opts();
        burn.burn_intent = true;
        burn.burn_subtitle_stream_index = Some(2);
        cases.push(("burn", burn, vaapi));
        let mut per_eye = hdr_opts();
        per_eye.video_3d_format = Some(pharos_core::Video3DFormat::HalfSideBySide);
        per_eye.stereo_output = StereoOutput::Preserve;
        per_eye.burn_intent = true;
        per_eye.burn_subtitle_stream_index = Some(2);
        cases.push(("per_eye_burn", per_eye, vaapi));
        let mut mono = hdr_opts();
        mono.video_3d_format = Some(pharos_core::Video3DFormat::HalfSideBySide);
        mono.stereo_output = StereoOutput::Mono2D;
        cases.push(("mono2d", mono, vaapi));
        let mut copy = hdr_opts();
        copy.video = Some(VideoCodec::Copy);
        cases.push(("copy", copy, vaapi));
        for (label, o, dev) in cases {
            assert_eq!(
                gpu_tonemap_argv(&o, dev),
                cpu_chain(&o, dev),
                "{label}: asking for the GPU route must yield the CPU-chain argv"
            );
        }
    }

    #[test]
    fn gpu_tonemap_filler_window_keeps_the_hybrid_argv() {
        use crate::protocol::DeviceId;
        let dev = DeviceId::hw(HwAccel::Vaapi, 0);
        let filler = options::FillerSpec {
            width: 1920,
            height: 1080,
            audio_codec: None,
        };
        let build = |p| {
            build_args_for_pipeline(
                "/m/x.mkv",
                &hdr_opts(),
                dev,
                "out.ts",
                DecodeOffload::Allowed,
                Some(filler),
                p,
            )
        };
        assert_eq!(
            build(VaapiPipeline::GpuTonemap),
            build(VaapiPipeline::Hybrid)
        );
    }

    /// The route decodes on Vulkan, so it needs the same decode evidence as any
    /// other hardware decode: a device whose trial did not prove HEVC decode
    /// gets the CPU-chain argv, not `-hwaccel vulkan`.
    #[test]
    fn gpu_tonemap_needs_the_decode_evidence_gate() {
        use crate::protocol::DeviceId;
        let dev = DeviceId::hw(HwAccel::Vaapi, 0);
        let build = |offload, p| {
            build_args_for_pipeline("/m/x.mkv", &hdr_opts(), dev, "out.ts", offload, None, p)
        };
        let denied = build(DecodeOffload::Denied, VaapiPipeline::GpuTonemap);
        assert_eq!(denied, build(DecodeOffload::Denied, VaapiPipeline::Hybrid));
        assert!(!denied.join(" ").contains("vulkan"), "{denied:?}");
        assert!(build(DecodeOffload::Allowed, VaapiPipeline::GpuTonemap)
            .join(" ")
            .contains("-hwaccel vulkan"));
    }

    /// What is reported follows the argv: a GPU-route job decodes on Vulkan
    /// (`gpu:vulkan`, label `gpu`), the CPU chain decodes in software, and the
    /// existing labels are unchanged.
    #[test]
    fn the_reported_decode_accel_follows_the_gpu_tonemap_argv() {
        use crate::protocol::DeviceId;
        let dev = DeviceId::hw(HwAccel::Vaapi, 0);
        let o = hdr_opts();
        for (offload, pipeline) in [
            (DecodeOffload::Allowed, VaapiPipeline::GpuTonemap),
            (DecodeOffload::Denied, VaapiPipeline::GpuTonemap),
            (DecodeOffload::Allowed, VaapiPipeline::Hybrid),
            (DecodeOffload::Denied, VaapiPipeline::Hybrid),
        ] {
            let got = DecodeAccel::for_pipeline(&o, dev, offload, pipeline, false);
            let a = build_args_for_pipeline("/m/x.mkv", &o, dev, "out.ts", offload, None, pipeline);
            let j = a.join(" ");
            match got {
                DecodeAccel::Gpu { name } => {
                    assert_eq!(name, "vulkan", "{offload:?} {pipeline:?}");
                    assert!(j.contains("-hwaccel vulkan"), "{j}");
                    assert_eq!(got.to_string(), "gpu:vulkan");
                    assert_eq!(got.label(), "gpu");
                }
                other => {
                    assert!(!j.contains("-hwaccel"), "{other}: {j}");
                    assert_eq!(other, DecodeAccel::of(&o, dev, offload));
                }
            }
        }
    }

    #[test]
    fn pipeline_labels_are_distinct() {
        let labels: std::collections::HashSet<_> = [
            VaapiPipeline::Hybrid,
            VaapiPipeline::Resident,
            VaapiPipeline::GpuTonemap,
        ]
        .iter()
        .map(|p| p.label())
        .collect();
        assert_eq!(labels.len(), 3);
    }

    fn resident_opts() -> TranscodeOptions {
        let mut o = opts();
        o.container = Container::Mpegts;
        o.audio = None;
        o.source_frame_rate = pharos_core::FrameRate::from_mille(24_000);
        o.source_video_kind = crate::options::SourceVideoKind::Plain8BitSdr;
        o.source_video_codec = Some(SourceCodec::H264);
        // Segment 3 of a 6 s grid: seek 3 s in, trim the 15 s preroll.
        o.start_position_ticks = 180_000_000;
        o.duration_ticks = Some(60_000_000);
        o
    }

    fn pipeline_argv(
        o: &TranscodeOptions,
        dev: crate::protocol::DeviceId,
        offload: DecodeOffload,
        pipeline: VaapiPipeline,
    ) -> Vec<String> {
        build_args_for_pipeline("/m/x.mkv", o, dev, "out.ts", offload, None, pipeline)
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    /// The shipped hybrid argv, frozen. The resident work must not move it.
    #[test]
    fn golden_hybrid_vaapi_argv_is_unchanged() {
        let a = pipeline_argv(
            &resident_opts(),
            crate::protocol::DeviceId::hw(HwAccel::Vaapi, 0),
            DecodeOffload::Allowed,
            VaapiPipeline::Hybrid,
        );
        let threads = sw_encode_threads().to_string();
        let mut want = strs(&[
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-vaapi_device",
            "/dev/dri/renderD128",
            "-hwaccel",
            "vaapi",
            "-threads",
        ]);
        want.push(threads);
        want.extend(strs(&[
            "-ss",
            "3.000000",
            "-i",
            "/m/x.mkv",
            "-ss",
            "15.000000",
            "-t",
            "6.000000",
            "-vf",
            "format=nv12,hwupload",
            "-c:v",
            "h264_vaapi",
            "-b:v",
            "2000000",
            "-an",
            "-sn",
            "-map_chapters",
            "-1",
            "-r",
            "24/1",
            "-f",
            "mpegts",
            "-muxdelay",
            "0",
            "-muxpreload",
            "0",
            "-output_ts_offset",
            "18.000000",
            "-y",
            "-progress",
            "out.ts.progress",
            "out.ts",
        ]));
        assert_eq!(a, want);
    }

    /// Resident: decoded frames stay on the GPU. No `-vaapi_device`/`hwupload`,
    /// `-hwaccel_output_format vaapi`, and the render node named for the decoder.
    #[test]
    fn golden_resident_vaapi_argv_keeps_frames_on_the_gpu() {
        let a = pipeline_argv(
            &resident_opts(),
            crate::protocol::DeviceId::hw(HwAccel::Vaapi, 1),
            DecodeOffload::Allowed,
            VaapiPipeline::Resident,
        );
        let threads = sw_encode_threads().to_string();
        let mut want = strs(&[
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-hwaccel",
            "vaapi",
            "-hwaccel_output_format",
            "vaapi",
            "-hwaccel_device",
            "/dev/dri/renderD129",
            "-threads",
        ]);
        want.push(threads);
        want.extend(strs(&[
            "-ss",
            "3.000000",
            "-i",
            "/m/x.mkv",
            "-ss",
            "15.000000",
            "-t",
            "6.000000",
            "-c:v",
            "h264_vaapi",
            "-b:v",
            "2000000",
            "-an",
            "-sn",
            "-map_chapters",
            "-1",
            "-r",
            "24/1",
            "-f",
            "mpegts",
            "-muxdelay",
            "0",
            "-muxpreload",
            "0",
            "-output_ts_offset",
            "18.000000",
            "-y",
            "-progress",
            "out.ts.progress",
            "out.ts",
        ]));
        assert_eq!(a, want);
    }

    #[test]
    fn resident_hevc_uses_the_hevc_vaapi_encoder() {
        let mut o = resident_opts();
        o.video = Some(VideoCodec::H265);
        o.source_video_codec = Some(SourceCodec::Hevc);
        let a = pipeline_argv(
            &o,
            crate::protocol::DeviceId::hw(HwAccel::Vaapi, 0),
            DecodeOffload::Allowed,
            VaapiPipeline::Resident,
        );
        let j = a.join(" ");
        assert!(j.contains("-hwaccel_output_format vaapi"), "{j}");
        assert!(j.contains("-c:v hevc_vaapi"), "{j}");
        assert!(!j.contains("hwupload"), "{j}");
    }

    /// The builder re-checks the job's shape, so asking for a resident argv for
    /// a job that cannot run one yields the hybrid argv rather than a command
    /// that fails: burn-in needs CPU filters, a denied decode has no surfaces.
    #[test]
    fn a_resident_request_the_job_cannot_honour_builds_the_hybrid_argv() {
        let vaapi = crate::protocol::DeviceId::hw(HwAccel::Vaapi, 0);
        let hybrid =
            |o: &TranscodeOptions, off| pipeline_argv(o, vaapi, off, VaapiPipeline::Hybrid);
        let resident =
            |o: &TranscodeOptions, off| pipeline_argv(o, vaapi, off, VaapiPipeline::Resident);

        let mut burn = resident_opts();
        burn.burn_subtitle_stream_index = Some(0);
        assert_eq!(
            resident(&burn, DecodeOffload::Allowed),
            hybrid(&burn, DecodeOffload::Allowed)
        );

        let plain = resident_opts();
        assert_eq!(
            resident(&plain, DecodeOffload::Denied),
            hybrid(&plain, DecodeOffload::Denied)
        );

        let mut copy = resident_opts();
        copy.video = Some(VideoCodec::Copy);
        assert_eq!(
            resident(&copy, DecodeOffload::Allowed),
            hybrid(&copy, DecodeOffload::Allowed)
        );

        let mut vp9 = resident_opts();
        vp9.video = Some(VideoCodec::Vp9);
        assert_eq!(
            resident(&vp9, DecodeOffload::Allowed),
            hybrid(&vp9, DecodeOffload::Allowed)
        );
    }

    #[test]
    fn a_non_vaapi_device_ignores_the_resident_request() {
        use crate::protocol::DeviceId;
        for dev in [DeviceId::Cpu, DeviceId::hw(HwAccel::Nvenc, 0)] {
            let o = resident_opts();
            assert_eq!(
                pipeline_argv(&o, dev, DecodeOffload::Allowed, VaapiPipeline::Resident),
                pipeline_argv(&o, dev, DecodeOffload::Allowed, VaapiPipeline::Hybrid),
                "{dev}"
            );
        }
    }

    fn verdict(enabled: bool, o: &TranscodeOptions, off: DecodeOffload) -> ResidentVerdict {
        ResidentVerdict::of(
            enabled,
            o,
            crate::protocol::DeviceId::hw(HwAccel::Vaapi, 0),
            off,
            false,
            true,
        )
    }

    #[test]
    fn the_resident_verdict_names_why_each_job_does_not_qualify() {
        let ok = resident_opts();
        assert_eq!(
            verdict(true, &ok, DecodeOffload::Allowed),
            ResidentVerdict::Resident
        );
        assert_eq!(
            verdict(false, &ok, DecodeOffload::Allowed),
            ResidentVerdict::Disabled
        );
        assert_eq!(
            verdict(true, &ok, DecodeOffload::Denied),
            ResidentVerdict::DecodeNotOffloaded
        );

        let mut burn = resident_opts();
        burn.burn_subtitle_stream_index = Some(2);
        assert_eq!(
            verdict(true, &burn, DecodeOffload::Allowed),
            ResidentVerdict::BurnSubtitles
        );
        // A rendition that burns elsewhere stays hybrid even for a segment
        // with no subtitle event, or one rendition would mix two pipelines.
        let mut intent = resident_opts();
        intent.burn_intent = true;
        assert_eq!(
            verdict(true, &intent, DecodeOffload::Allowed),
            ResidentVerdict::BurnSubtitles
        );

        // 10-bit, HDR, odd-sized and unprobed sources fall back.
        for kind in [
            crate::options::SourceVideoKind::Other,
            crate::options::SourceVideoKind::Unknown,
        ] {
            let mut o = resident_opts();
            o.source_video_kind = kind;
            assert_eq!(
                verdict(true, &o, DecodeOffload::Allowed),
                ResidentVerdict::SourceNotPlain
            );
        }

        let mut vp9 = resident_opts();
        vp9.video = Some(VideoCodec::Vp9);
        assert_eq!(
            verdict(true, &vp9, DecodeOffload::Allowed),
            ResidentVerdict::TargetCodec
        );

        let not_vaapi = ResidentVerdict::of(
            true,
            &ok,
            crate::protocol::DeviceId::hw(HwAccel::Nvenc, 0),
            DecodeOffload::Allowed,
            false,
            true,
        );
        assert_eq!(not_vaapi, ResidentVerdict::NotVaapi);
        let live = ResidentVerdict::of(
            true,
            &ok,
            crate::protocol::DeviceId::hw(HwAccel::Vaapi, 0),
            DecodeOffload::Allowed,
            false,
            false,
        );
        assert_eq!(live, ResidentVerdict::LiveStream);
        assert_eq!(live.pipeline(), VaapiPipeline::Hybrid);
        assert_eq!(
            ResidentVerdict::Resident.pipeline(),
            VaapiPipeline::Resident
        );
    }

    /// Every segment of an fMP4 rendition decodes under seg0's avcC, so a
    /// rendition cannot be split across the two pipelines. Both the verdict and
    /// the argv builder refuse, whatever the flag or the retry path asks.
    #[test]
    fn a_shared_init_fmp4_rendition_never_goes_resident() {
        let mut o = resident_opts();
        o.container = Container::Fmp4;
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            o.video = Some(codec);
            assert_eq!(
                verdict(true, &o, DecodeOffload::Allowed),
                ResidentVerdict::SharedInitFmp4
            );
            let vaapi = crate::protocol::DeviceId::hw(HwAccel::Vaapi, 0);
            assert_eq!(
                pipeline_argv(&o, vaapi, DecodeOffload::Allowed, VaapiPipeline::Resident),
                pipeline_argv(&o, vaapi, DecodeOffload::Allowed, VaapiPipeline::Hybrid),
            );
        }
        // mpegts repeats parameter sets per segment and is exempt.
        o.container = Container::Mpegts;
        o.video = Some(VideoCodec::H264);
        assert_eq!(
            verdict(true, &o, DecodeOffload::Allowed),
            ResidentVerdict::Resident
        );
    }

    #[test]
    fn resident_verdict_labels_are_distinct_and_stable() {
        let all = [
            (ResidentVerdict::Resident, "resident"),
            (ResidentVerdict::Disabled, "disabled"),
            (ResidentVerdict::NotVaapi, "not_vaapi"),
            (ResidentVerdict::TargetCodec, "target_codec"),
            (ResidentVerdict::BurnSubtitles, "burn_subtitles"),
            (ResidentVerdict::Filler, "filler"),
            (ResidentVerdict::SharedInitFmp4, "shared_init_fmp4"),
            (ResidentVerdict::DecodeNotOffloaded, "decode_not_offloaded"),
            (ResidentVerdict::SourceNotPlain, "source_not_plain"),
            (ResidentVerdict::LiveStream, "live_stream"),
        ];
        for (v, l) in all {
            assert_eq!(v.label(), l);
        }
    }

    #[test]
    fn burn_subtitle_skipped_when_video_is_copy() {
        // Filtering needs re-encode; -vf with -c:v copy is a no-op
        // ffmpeg would error on. We deliberately don't add the filter
        // when video is in copy mode.
        let mut o = opts();
        o.video = Some(VideoCodec::Copy);
        o.burn_subtitle_stream_index = Some(0);
        let a = build_args("/m/x.mkv", &o);
        let joined = a.join(" ");
        assert!(!joined.contains("-vf"), "{joined}");
    }

    #[test]
    fn non_utf8_path_errors_cleanly() {
        // Synthesize a non-utf8 PathBuf only on Unix (windows uses
        // WTF-16 internally); skip on others.
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let raw = OsStr::from_bytes(b"/m/\xff\xfe.mkv");
            let p = std::path::Path::new(raw);
            let t = FfmpegTranscoder::new();
            let res = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(t.transcode(p, &opts()));
            assert!(matches!(res, Err(TranscodeError::NonUtf8Path)));
        }
    }

    #[test]
    fn mpegts_segment_carries_output_ts_offset() {
        // B41 — every `.ts` segment must carry its true timeline position:
        // PTS≈0 segments stall any mid-timeline start (subtitle/audio switch
        // resume), because hls.js buffers them near 0 while the playhead sits
        // at the resume position.
        let mut o = opts();
        o.container = Container::Mpegts;
        o.start_position_ticks = 300_000_000; // 30s
        let a = build_args("/m/x.mkv", &o);
        let joined = a.join(" ");
        assert!(joined.contains("-output_ts_offset 30.000"), "{joined}");
    }

    #[test]
    fn mpegts_segment_at_zero_has_no_offset() {
        let mut o = opts();
        o.container = Container::Mpegts;
        let a = build_args("/m/x.mkv", &o);
        assert!(!a.iter().any(|x| x == "-output_ts_offset"), "{a:?}");
    }

    #[test]
    fn mpegts_zeroes_the_mux_delay() {
        // B45 — without `-muxdelay 0` the mpegts muxer adds its default
        // 1.4 s initial cue delay, skewing every independently-transcoded
        // segment +1.4 s off its EXTINF grid position (the offset then
        // anchors to the wrong base).
        let mut o = opts();
        o.container = Container::Mpegts;
        let a = build_args("/m/x.mkv", &o);
        let joined = a.join(" ");
        assert!(joined.contains("-muxdelay 0"), "{joined}");
        assert!(joined.contains("-muxpreload 0"), "{joined}");
    }

    #[test]
    fn aac_downmixes_to_stereo() {
        // B45 — a 5.1 source re-encoded to AAC otherwise keeps 6 channels;
        // multichannel AAC is undecodable in Firefox's MSE (fatal append
        // error on the first segment — playback never starts).
        let a = build_args("/m/x.mkv", &opts());
        let joined = a.join(" ");
        assert!(joined.contains("-c:a aac"), "{joined}");
        assert!(joined.contains("-ac 2"), "{joined}");
    }

    /// Position of `-i` in the argv — everything before it is an INPUT
    /// option, everything after an OUTPUT option. The preroll's whole
    /// mechanism is that the two seeks sit on opposite sides of it.
    fn input_pos(a: &[String]) -> usize {
        a.iter().position(|x| x == "-i").expect("argv has an input")
    }

    fn seek_before_and_after_input(a: &[String]) -> (Option<f64>, Option<f64>) {
        let i = input_pos(a);
        let at = |range: &[String]| -> Option<f64> {
            range
                .iter()
                .position(|x| x == "-ss")
                .map(|p| range[p + 1].parse().expect("-ss takes a number"))
        };
        (at(&a[..i]), at(&a[i..]))
    }

    /// A denied offload emits NO `-hwaccel`, on a device that would otherwise
    /// get one.
    ///
    /// This is the argv-level statement of the 2026-08-01 fix. The encoder is
    /// unaffected — the job still runs `h264_nvenc` on the GPU — and only the
    /// DECODE moves back to software, which is what makes the gate cheap enough
    /// to apply whenever the card's ability is unproven.
    ///
    /// The comment this replaced asserted the opposite was safe: "with the
    /// device present but the codec unsupported by its decoder it falls back to
    /// software and exits 0". A real GTX 1070 given a 10-bit AV1 source
    /// returned `hwaccel initialisation returned error` and a decode error rate
    /// of 1.0 instead.
    #[test]
    fn a_denied_decode_offload_emits_no_hwaccel_but_keeps_the_hardware_encoder() {
        use crate::protocol::DeviceId;
        let mut o = opts();
        o.container = Container::Mpegts;
        let dev = DeviceId::hw(HwAccel::Nvenc, 1);

        let denied =
            build_args_for_device("/m/x.mkv", &o, dev, "out.ts", DecodeOffload::Denied, None);
        assert!(
            !denied.iter().any(|x| x == "-hwaccel"),
            "a source this card was never proved able to decode must not be \
             handed to its decoder: {denied:?}"
        );
        assert!(!denied.iter().any(|x| x == "-hwaccel_device"), "{denied:?}");
        assert!(
            denied
                .windows(2)
                .any(|w| w[0] == "-c:v" && w[1] == "h264_nvenc"),
            "only the DECODE moves to software; the encoder stays on the \
             device the scheduler placed this job on: {denied:?}"
        );

        // And the same options with the offload allowed DO reach the decoder,
        // so the assertion above is about the gate rather than about this
        // device never emitting `-hwaccel` at all.
        let allowed =
            build_args_for_device("/m/x.mkv", &o, dev, "out.ts", DecodeOffload::Allowed, None);
        assert!(allowed.iter().any(|x| x == "-hwaccel"), "{allowed:?}");

        // The reported verdict and the argv are one decision, not two.
        assert_eq!(
            DecodeAccel::of(&o, dev, DecodeOffload::Denied),
            DecodeAccel::NotProvenDecodable
        );
        assert_eq!(
            DecodeAccel::of(&o, dev, DecodeOffload::Denied).label(),
            "not_proven_decodable"
        );
    }

    #[test]
    fn a_hardware_job_decodes_on_the_gpu_too() {
        use crate::protocol::DeviceId;
        // pharos picked hardware ENCODERS but never emitted `-hwaccel`, so a
        // GPU transcode still decoded every source frame on the CPU.
        let mut o = opts();
        o.container = Container::Mpegts;
        let a = build_args_for_device(
            "/m/x.mkv",
            &o,
            DeviceId::hw(HwAccel::Nvenc, 1),
            "out.ts",
            crate::DecodeOffload::Allowed,
            None,
        );
        let i = a.iter().position(|x| x == "-i").expect("input");
        let h = a.iter().position(|x| x == "-hwaccel").expect("-hwaccel");
        assert!(h < i, "-hwaccel is an INPUT option: {a:?}");
        assert_eq!(a[h + 1], "cuda", "{a:?}");
        // Decode on the same GPU that encodes, or a multi-GPU box copies every
        // frame across devices.
        let d = a
            .iter()
            .position(|x| x == "-hwaccel_device")
            .expect("-hwaccel_device");
        assert_eq!(a[d + 1], "1", "{a:?}");
        assert!(a.windows(2).any(|w| w[0] == "-gpu" && w[1] == "1"), "{a:?}");

        let v = build_args_for_device(
            "/m/x.mkv",
            &o,
            DeviceId::hw(HwAccel::Vaapi, 0),
            "out.ts",
            crate::DecodeOffload::Allowed,
            None,
        );
        let vh = v.iter().position(|x| x == "-hwaccel").expect("-hwaccel");
        assert_eq!(v[vh + 1], "vaapi", "{v:?}");
    }

    #[test]
    fn a_software_job_never_asks_for_a_hardware_decoder() {
        use crate::protocol::DeviceId;
        // Load-bearing, not cosmetic: measured on ffmpeg 8.1, `-hwaccel cuda`
        // with no CUDA device reports "Device creation failed" and exits 255
        // — it does NOT fall back to software. Emitting it on the CPU device
        // would break every software transcode.
        let mut o = opts();
        o.container = Container::Mpegts;
        let a = build_args_for_device(
            "/m/x.mkv",
            &o,
            DeviceId::Cpu,
            "out.ts",
            crate::DecodeOffload::Allowed,
            None,
        );
        assert!(!a.iter().any(|x| x == "-hwaccel"), "{a:?}");
    }

    #[test]
    fn a_stream_copy_asks_for_no_decoder_at_all() {
        use crate::protocol::DeviceId;
        let mut o = opts();
        o.container = Container::Mpegts;
        o.video = Some(VideoCodec::Copy);
        let a = build_args_for_device(
            "/m/x.mkv",
            &o,
            DeviceId::hw(HwAccel::Nvenc, 0),
            "out.ts",
            crate::DecodeOffload::Allowed,
            None,
        );
        assert!(!a.iter().any(|x| x == "-hwaccel"), "{a:?}");
    }

    #[test]
    fn decode_accel_labels_are_distinct_and_stable() {
        // A dashboard and its alerts key on these strings. Renaming one breaks
        // them silently, so the set is pinned here.
        let all = [
            DecodeAccel::Gpu { name: "cuda" },
            DecodeAccel::NoVideoDecode,
            DecodeAccel::SoftwareDevice,
            DecodeAccel::NoDecoderForAccel,
        ];
        let labels: Vec<&str> = all.iter().map(|v| v.label()).collect();
        assert_eq!(
            labels,
            [
                "gpu",
                "no_video_decode",
                "software_device",
                "no_decoder_for_accel"
            ]
        );
        let distinct: std::collections::BTreeSet<&str> = labels.iter().copied().collect();
        assert_eq!(distinct.len(), labels.len(), "labels must be distinct");
        // The reason must carry the offending value, never a bare class.
        assert_eq!(DecodeAccel::Gpu { name: "cuda" }.to_string(), "gpu:cuda");
    }

    /// The reported verdict and the argv ffmpeg actually receives are ONE
    /// decision. If they can disagree the signal is worse than none: it would
    /// report GPU decode on a deployment doing every frame in software, which
    /// is the exact state it was built to detect.
    #[test]
    fn the_reported_decode_accel_matches_the_argv() {
        use crate::protocol::DeviceId;
        let mut base = opts();
        base.container = Container::Mpegts;
        let mut copy = base.clone();
        copy.video = Some(VideoCodec::Copy);

        let cases = [
            (
                &base,
                DeviceId::hw(HwAccel::Nvenc, 0),
                DecodeAccel::Gpu { name: "cuda" },
            ),
            (
                &base,
                DeviceId::hw(HwAccel::Vaapi, 0),
                DecodeAccel::Gpu { name: "vaapi" },
            ),
            (&base, DeviceId::Cpu, DecodeAccel::SoftwareDevice),
            (
                &copy,
                DeviceId::hw(HwAccel::Nvenc, 0),
                DecodeAccel::NoVideoDecode,
            ),
            (&copy, DeviceId::Cpu, DecodeAccel::NoVideoDecode),
        ];
        for (o, device, want) in cases {
            let got = DecodeAccel::of(o, device, crate::DecodeOffload::Allowed);
            assert_eq!(got, want, "verdict for {device}");
            let a = build_args_for_device(
                "/m/x.mkv",
                o,
                device,
                "out.ts",
                crate::DecodeOffload::Allowed,
                None,
            );
            match got {
                DecodeAccel::Gpu { name } => {
                    let i = a
                        .iter()
                        .position(|x| x == "-hwaccel")
                        .unwrap_or_else(|| panic!("verdict {got} but no -hwaccel in {a:?}"));
                    assert_eq!(a[i + 1], name, "{a:?}");
                }
                _ => assert!(
                    !a.iter().any(|x| x == "-hwaccel"),
                    "verdict {got} but argv asks for a hardware decoder: {a:?}"
                ),
            }
        }
    }

    #[test]
    fn a_mid_file_segment_decodes_a_preroll_before_its_start() {
        // A segment is an independent `ffmpeg -ss START -t DUR` run, so its
        // decoder starts cold at START. ffmpeg seeks to the nearest point the
        // CONTAINER INDEX advertises as a random-access point — and when that
        // index is wrong, the HEVC decoder cannot rebuild the reference
        // picture set from there:
        //
        //   [hevc] Could not find ref with POC -41
        //   [hevc] Error constructing the frame RPS.
        //   [hevc] Skipping invalid undecodable NALU: 1
        //
        // It then discards every frame until it reaches a genuine recovery
        // point, and — this is why the defect survived to production —
        // **exits 0**. Measured on the live source (Show AW S01E02) at the
        // timestamps the user reported as freezes: 9 of 43 sampled segments
        // came up short and TWO contained no video frames at all, while the
        // exit status, the byte-size floor and the cache all read success.
        //
        // The fix is to give the decoder the pictures it needs: seek in EARLY
        // and discard the surplus on the output side, so the frames that reach
        // the encoder start exactly at START with a fully-primed reference
        // list. Verified against the real source — segment 396 went from 0
        // frames to a full 144, segment 240 from 11 to 144.
        let mut o = opts();
        o.container = Container::Mpegts;
        o.start_position_ticks = 1_625_000_000; // 162.5 s — mid file
        o.duration_ticks = Some(60_060_000); // 6.006 s
        let a = build_args("/m/x.mkv", &o);
        let (before, after) = seek_before_and_after_input(&a);

        let input_seek = before.expect("input-side seek");
        let trim = after.expect("output-side trim discarding the preroll");
        assert!(
            input_seek < 162.5,
            "input seek must land BEFORE the segment start to prime the \
             decoder, got {input_seek}"
        );
        assert!(
            (input_seek + trim - 162.5).abs() < 1e-6,
            "input seek + output trim must reconstruct the segment start \
             exactly: {input_seek} + {trim} != 162.5"
        );
        assert!(
            (trim - DECODE_PREROLL_SECONDS).abs() < 1e-6,
            "the whole preroll must be trimmed back off, got {trim}"
        );
    }

    #[test]
    fn the_preroll_does_not_move_the_segment_on_the_shared_timeline() {
        // `-output_ts_offset` anchors the segment to its true position on the
        // one timeline every segment tiles onto. It must keep naming the
        // SEGMENT start, not the (earlier) point the decoder was seeded from —
        // otherwise every segment lands `DECODE_PREROLL_SECONDS` early and the
        // player's buffer disintegrates.
        let mut o = opts();
        o.container = Container::Mpegts;
        o.start_position_ticks = 300_000_000; // 30 s
        let joined = build_args("/m/x.mkv", &o).join(" ");
        assert!(joined.contains("-output_ts_offset 30.000000"), "{joined}");
    }

    #[test]
    fn a_burned_subtitle_follows_the_decoder_seek_not_the_segment_start() {
        // The `subtitles` filter renders by frame PTS, and an input seek
        // re-bases those PTS to zero at the SEEK point — so the `setpts`
        // bracket that lifts them back to absolute time must use the point
        // ffmpeg actually seeked to. Priming the decoder earlier moves that
        // point; a bracket still naming the segment start would render every
        // cue `DECODE_PREROLL_SECONDS` late.
        let mut o = opts();
        o.container = Container::Mpegts;
        o.start_position_ticks = 300_000_000; // 30 s
        o.burn_subtitle_stream_index = Some(2);
        o.burn_subtitle_is_text = true;
        let a = build_args("/m/x.mkv", &o);
        let (input_seek, _) = seek_before_and_after_input(&a);
        let seek = input_seek.expect("input-side seek");
        let joined = a.join(" ");
        assert!(
            joined.contains(&format!("setpts=PTS+{seek:.6}/TB")),
            "subtitle time base must be lifted by the input seek ({seek}): \
             {joined}"
        );
    }

    #[test]
    fn an_early_segment_prerolls_only_as_far_back_as_the_file_starts() {
        // Nothing precedes t=0, so the preroll clamps and the input seek is
        // dropped entirely — the decode simply starts at the file's own head,
        // which is a genuine random-access point by construction.
        let mut o = opts();
        o.container = Container::Mpegts;
        o.start_position_ticks = 60_060_000; // 6.006 s — segment 1
        let a = build_args("/m/x.mkv", &o);
        let (before, after) = seek_before_and_after_input(&a);
        assert_eq!(before, None, "no input seek: {a:?}");
        assert!(
            (after.expect("output trim") - 6.006).abs() < 1e-6,
            "the whole start must be trimmed on the output side: {after:?}"
        );
    }

    #[test]
    fn segment_zero_seeks_nowhere_at_all() {
        let mut o = opts();
        o.container = Container::Mpegts;
        o.start_position_ticks = 0;
        let a = build_args("/m/x.mkv", &o);
        assert_eq!(seek_before_and_after_input(&a), (None, None), "{a:?}");
    }

    #[test]
    fn a_stream_copy_gets_no_preroll() {
        // `-c:v copy` never decodes, so there is no reference list to prime
        // and a preroll would only cost a pointless output-side trim.
        let mut o = opts();
        o.container = Container::Mpegts;
        o.video = Some(VideoCodec::Copy);
        o.start_position_ticks = 300_000_000;
        let a = build_args("/m/x.mkv", &o);
        assert_eq!(
            seek_before_and_after_input(&a),
            (Some(30.0), None),
            "copy takes a plain input seek: {a:?}"
        );
    }

    #[test]
    fn mono2d_build_args_filters_and_metadata_strip_for_all_packed_formats() {
        use pharos_core::Video3DFormat;

        let cases = [
            (
                Video3DFormat::HalfSideBySide,
                "crop=iw/2:ih:0:0,scale=iw*2:ih,setsar=1",
            ),
            (Video3DFormat::FullSideBySide, "crop=iw/2:ih:0:0,setsar=1"),
            (
                Video3DFormat::HalfTopAndBottom,
                "crop=iw:ih/2:0:0,scale=iw:ih*2,setsar=1",
            ),
            (Video3DFormat::FullTopAndBottom, "crop=iw:ih/2:0:0,setsar=1"),
        ];

        for (fmt, expected_filter) in cases {
            let mut o = opts();
            o.video_3d_format = Some(fmt);
            o.stereo_output = StereoOutput::Mono2D;

            let a = build_args_for_device(
                "/m/3d.mkv",
                &o,
                crate::protocol::DeviceId::Cpu,
                "pipe:1",
                crate::DecodeOffload::Allowed,
                None,
            );

            // Assert exact filter string
            let vf_pos = a.iter().position(|x| x == "-vf").expect("has -vf");
            assert_eq!(a[vf_pos + 1], expected_filter);

            // Assert presence of `-metadata:s:v:0 stereo_mode=`
            let meta_pos = a
                .iter()
                .position(|x| x == "-metadata:s:v:0")
                .expect("has -metadata:s:v:0");
            assert_eq!(a[meta_pos + 1], "stereo_mode=");
        }
    }

    #[test]
    fn mono2d_nvenc_falls_back_to_software_decode() {
        use crate::protocol::DeviceId;
        use pharos_core::Video3DFormat;

        let mut o = opts();
        o.video_3d_format = Some(Video3DFormat::HalfSideBySide);
        o.stereo_output = StereoOutput::Mono2D;

        let device = DeviceId::hw(HwAccel::Nvenc, 0);

        // DecodeAccel::of must return NoDecoderForAccel
        assert_eq!(
            DecodeAccel::of(&o, device, DecodeOffload::Allowed),
            DecodeAccel::NoDecoderForAccel
        );

        let a = build_args_for_device(
            "/m/3d.mkv",
            &o,
            device,
            "pipe:1",
            DecodeOffload::Allowed,
            None,
        );

        // Must not emit -hwaccel cuda
        assert!(
            !a.iter().any(|x| x == "-hwaccel"),
            "must not emit -hwaccel: {a:?}"
        );
        // But encoder must still be hardware nvenc
        assert!(
            a.iter().any(|x| x == "h264_nvenc"),
            "keeps hw encoder: {a:?}"
        );
    }

    #[test]
    fn mvc_preserve_transcode_clears_stereo_mode_but_packed_preserve_keeps_it() {
        use pharos_core::Video3DFormat;

        let mut o = opts();
        o.video_3d_format = Some(Video3DFormat::Mvc);
        o.stereo_output = StereoOutput::Preserve;
        let a = build_args("/m/mvc.mkv", &o);
        let meta_pos = a
            .iter()
            .position(|x| x == "-metadata:s:v:0")
            .expect("MVC output is 2D and must not claim block_lr");
        assert_eq!(a[meta_pos + 1], "stereo_mode=");

        o.video_3d_format = Some(Video3DFormat::HalfSideBySide);
        let a = build_args("/m/sbs.mkv", &o);
        assert!(!a.iter().any(|x| x == "-metadata:s:v:0"), "{a:?}");
    }

    #[test]
    fn mono2d_mvc_does_not_inject_crop_filter() {
        use pharos_core::Video3DFormat;

        let mut o = opts();
        o.video_3d_format = Some(Video3DFormat::Mvc);
        o.stereo_output = StereoOutput::Mono2D;

        let a = build_args("/m/mvc.mkv", &o);

        // No -vf crop injected (MVC base view is standard 2D)
        if let Some(vf_pos) = a.iter().position(|x| x == "-vf") {
            assert!(!a[vf_pos + 1].contains("crop="), "no crop for MVC: {a:?}");
        }

        // But container stereo metadata is stripped
        let meta_pos = a
            .iter()
            .position(|x| x == "-metadata:s:v:0")
            .expect("has -metadata:s:v:0");
        assert_eq!(a[meta_pos + 1], "stereo_mode=");
    }

    /// Mono2D keeps the left-eye crop before the burn (the client asked for 2D).
    #[test]
    fn mono2d_subtitle_burn_on_packed_3d_crops_the_left_eye_before_burning() {
        use pharos_core::Video3DFormat;

        let mut o = opts();
        o.video_3d_format = Some(Video3DFormat::HalfSideBySide);
        o.stereo_output = StereoOutput::Mono2D;
        o.burn_subtitle_stream_index = Some(2);
        o.burn_subtitle_is_text = true;
        let a = build_args("/m/3d.mkv", &o);
        let vf = a.iter().position(|x| x == "-vf").expect("has -vf");
        let vf_str = &a[vf + 1];
        let crop_idx = vf_str.find("crop=iw/2:ih:0:0").expect("has crop filter");
        let sub_idx = vf_str.find("subtitles=").expect("has subtitles filter");
        assert!(
            crop_idx < sub_idx,
            "crop must be before subtitles: {vf_str}"
        );
        assert!(!a.iter().any(|x| x == "-filter_complex"), "{a:?}");

        let mut o_img = opts();
        o_img.video_3d_format = Some(Video3DFormat::HalfSideBySide);
        o_img.stereo_output = StereoOutput::Mono2D;
        o_img.burn_subtitle_stream_index = Some(3);
        let a_img = build_args("/m/3d.mkv", &o_img);
        let fc = a_img
            .iter()
            .position(|x| x == "-filter_complex")
            .expect("has -filter_complex");
        let fc_str = &a_img[fc + 1];
        assert!(
            fc_str.find("crop=iw/2:ih:0:0").expect("crop")
                < fc_str.find("overlay=").expect("overlay"),
            "crop must be before overlay: {fc_str}"
        );
        assert!(!fc_str.contains("split"), "{fc_str}");
    }

    fn per_eye_graph_of(
        format: pharos_core::Video3DFormat,
        text: bool,
        start_ticks: u64,
    ) -> (Vec<String>, String) {
        let mut o = opts();
        o.video_3d_format = Some(format);
        o.stereo_output = StereoOutput::Preserve;
        o.burn_intent = true;
        o.burn_subtitle_stream_index = Some(2);
        o.burn_subtitle_is_text = text;
        o.start_position_ticks = start_ticks;
        let a = build_args("/m/3d.mkv", &o);
        let fc = a
            .iter()
            .position(|x| x == "-filter_complex")
            .unwrap_or_else(|| panic!("per-eye burn must be a -filter_complex: {a:?}"));
        let graph = a[fc + 1].clone();
        (a, graph)
    }

    /// Positions of `needles` in `hay`, which must all be found in this order.
    fn assert_in_order(hay: &str, needles: &[&str]) {
        let mut from = 0;
        for n in needles {
            let at = hay[from..]
                .find(n)
                .unwrap_or_else(|| panic!("`{n}` missing after byte {from} of {hay}"));
            from += at + n.len();
        }
    }

    #[test]
    fn packed_3d_text_burn_draws_the_subtitle_into_each_eye() {
        use pharos_core::Video3DFormat as F;
        // (format, eye crops, unsqueeze, squeeze, stack)
        let cases = [
            (
                F::HalfSideBySide,
                ["crop=iw/2:ih:0:0", "crop=iw/2:ih:iw/2:0"],
                Some(("scale=iw*2:ih,setsar=1", "scale=iw/2:ih")),
                "hstack",
            ),
            (
                F::FullSideBySide,
                ["crop=iw/2:ih:0:0", "crop=iw/2:ih:iw/2:0"],
                None,
                "hstack",
            ),
            (
                F::HalfTopAndBottom,
                ["crop=iw:ih/2:0:0", "crop=iw:ih/2:0:ih/2"],
                Some(("scale=iw:ih*2,setsar=1", "scale=iw:ih/2")),
                "vstack",
            ),
            (
                F::FullTopAndBottom,
                ["crop=iw:ih/2:0:0", "crop=iw:ih/2:0:ih/2"],
                None,
                "vstack",
            ),
        ];
        for (format, crops, scale, stack) in cases {
            let (a, g) = per_eye_graph_of(format, true, 0);
            assert!(!a.iter().any(|x| x == "-vf"), "{format:?}: {a:?}");
            assert_eq!(g.matches("subtitles=").count(), 2, "{format:?}: {g}");
            assert_in_order(&g, &["[0:v:0]split=2[e0][e1]", ";[e0]", crops[0]]);
            assert_in_order(&g, &[";[e1]", crops[1]]);
            for (eye, crop) in crops.iter().enumerate() {
                let branch = g
                    .split(';')
                    .find(|b| b.starts_with(&format!("[e{eye}]")))
                    .unwrap_or_else(|| panic!("no branch for eye {eye}: {g}"));
                match scale {
                    Some((up, down)) => assert_in_order(
                        branch,
                        &[crop, up, "subtitles=", down, &format!("[o{eye}]")],
                    ),
                    None => {
                        assert!(!branch.contains("scale="), "{format:?}: {branch}");
                        assert_in_order(branch, &[crop, "subtitles=", &format!("[o{eye}]")]);
                    }
                }
            }
            assert_in_order(&g, &["[o0][o1]", stack, "[vout]"]);
            // The Mono2D left-eye crop must NOT run on the whole frame first.
            assert!(!g.contains("[0:v:0]crop"), "{format:?}: {g}");
            assert_eq!(g.matches("crop=").count(), 2, "{format:?}: {g}");
            assert!(
                a.windows(2).any(|w| w[0] == "-map" && w[1] == "[vout]"),
                "{a:?}"
            );
            assert!(
                a.windows(2).any(|w| w[0] == "-map" && w[1] == "0:a:0?"),
                "{a:?}"
            );
            // 3D metadata is kept, since the output is still 3D.
            assert!(!a.iter().any(|x| x == "stereo_mode="), "{format:?}: {a:?}");
        }
    }

    #[test]
    fn packed_3d_text_burn_keeps_the_seek_sandwich_around_the_whole_graph() {
        let (_, g) = per_eye_graph_of(
            pharos_core::Video3DFormat::FullSideBySide,
            true,
            300_000_000,
        );
        // The graph's clock is shifted ONCE: before the split, undone after the stack.
        assert_in_order(
            &g,
            &[
                "[0:v:0]setpts=PTS+",
                ",split=2",
                "[o0][o1]hstack,setpts=PTS-",
                "[vout]",
            ],
        );
        assert_eq!(g.matches("setpts=").count(), 2, "{g}");
    }

    #[test]
    fn packed_3d_image_burn_overlays_a_copy_of_the_bitmap_on_each_eye() {
        use pharos_core::Video3DFormat as F;
        let cases = [
            (F::HalfSideBySide, true, "hstack"),
            (F::FullSideBySide, false, "hstack"),
            (F::HalfTopAndBottom, true, "vstack"),
            (F::FullTopAndBottom, false, "vstack"),
        ];
        for (format, squeezed, stack) in cases {
            let (a, g) = per_eye_graph_of(format, false, 0);
            assert_in_order(&g, &["[0:v:0]split=2[e0][e1];[0:s:2]split=2[s0][s1]"]);
            assert_eq!(
                g.matches("overlay=eof_action=pass").count(),
                2,
                "{format:?}: {g}"
            );
            assert_eq!(
                g.matches("scale=").count(),
                if squeezed { 4 } else { 0 },
                "{format:?}: {g}"
            );
            assert_in_order(
                &g,
                &[
                    ";[e0]",
                    "crop=",
                    "[b0];[b0][s0]overlay=",
                    "[o0]",
                    ";[e1]",
                    "crop=",
                    "[b1];[b1][s1]overlay=",
                    "[o1]",
                    ";[o0][o1]",
                    stack,
                    "[vout]",
                ],
            );
            assert!(!g.contains("[0:v:0]crop"), "{format:?}: {g}");
            assert!(
                a.windows(2).any(|w| w[0] == "-map" && w[1] == "[vout]"),
                "{a:?}"
            );
        }
    }

    #[test]
    fn a_hardware_upload_tail_applies_once_after_the_stack() {
        let mut o = opts();
        o.video_3d_format = Some(pharos_core::Video3DFormat::HalfSideBySide);
        o.burn_intent = true;
        o.burn_subtitle_stream_index = Some(2);
        o.burn_subtitle_is_text = true;
        let a = build_args_for_device(
            "/m/3d.mkv",
            &o,
            crate::protocol::DeviceId::Hw {
                accel: HwAccel::Vaapi,
                index: 0,
            },
            "pipe:1",
            crate::DecodeOffload::Allowed,
            None,
        );
        let fc = a
            .iter()
            .position(|x| x == "-filter_complex")
            .expect("graph");
        let g = &a[fc + 1];
        assert_eq!(g.matches("hwupload").count(), 1, "{g}");
        assert_in_order(g, &["[o0][o1]hstack", "format=nv12,hwupload", "[vout]"]);
    }

    #[test]
    fn mvc_burn_is_not_split_per_eye() {
        let mut o = opts();
        o.video_3d_format = Some(pharos_core::Video3DFormat::Mvc);
        o.burn_subtitle_stream_index = Some(2);
        o.burn_subtitle_is_text = true;
        let a = build_args("/m/3d.mkv", &o);
        assert!(a.iter().any(|x| x == "-vf"), "{a:?}");
        assert!(!a.iter().any(|x| x == "-filter_complex"), "{a:?}");
    }
}
