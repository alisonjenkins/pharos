//! The HTTP face of the service: `/align`, `/healthz` and `/readyz` with the Python
//! service's statuses and error bodies.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use actix_web::body::{BodySize, MessageBody};
use actix_web::http::header::{ACCEPT, CONTENT_LENGTH};
use actix_web::http::StatusCode;
use actix_web::web::Bytes;
use actix_web::{web, HttpRequest, HttpResponse};
use serde::Serialize;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use crate::media::{MediaError, MediaProbe, Source, Unreadable};
use crate::obs::{
    set_remote_parent, Metrics, GPU_POOL_BYTES, MEDIA_OK, SONGS_TOTAL, SONG_SECONDS,
    SOURCE_UNREADABLE_TOTAL,
};
use crate::placement::Method;
use crate::plan::{parse_options, parse_request, resolve, Line, SongOptions};
use crate::service::{Aligned, Answer, Engine, Progress, SongError};

/// The streamed `/align` answer's type (ADR-0121): one JSON event per line,
/// sent when a caller's `Accept` names it.
pub const NDJSON: &str = "application/x-ndjson";

/// The last event of a streamed song: the whole answer, as the plain reply
/// carries it, so the caller keeps nothing it pieced together itself.
#[derive(Serialize)]
struct Done<'a> {
    event: &'static str,
    #[serde(flatten)]
    answer: &'a Answer,
}

/// A streamed song that failed after its 200 went out: the status and body
/// the plain reply would have had.
#[derive(Serialize)]
struct Failed {
    event: &'static str,
    status: u16,
    error: String,
}

/// A response body fed event by event from the song's blocking thread; it
/// ends when the song's last sender is dropped.
struct Events(UnboundedReceiver<Bytes>);

impl MessageBody for Events {
    type Error = std::convert::Infallible;

    fn size(&self) -> BodySize {
        BodySize::Stream
    }

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Self::Error>>> {
        self.0.poll_recv(cx).map(|line| line.map(Ok))
    }
}

/// `event` as one NDJSON line; `None`, logged, if it does not serialise.
fn event_line(event: &impl Serialize) -> Option<Bytes> {
    match serde_json::to_vec(event) {
        Ok(mut bytes) => {
            bytes.push(b'\n');
            Some(Bytes::from(bytes))
        }
        Err(e) => {
            tracing::error!(error = %e, "event did not serialise");
            None
        }
    }
}

/// Whether the caller's `Accept` names the streamed answer with a quality
/// above zero (RFC 9110: `q=0` is "not acceptable").
fn wants_events(req: &HttpRequest) -> bool {
    req.headers()
        .get(ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(accepts_events)
}

fn accepts_events(accept: &str) -> bool {
    accept.split(',').any(|range| {
        let mut parts = range.split(';');
        let kind = parts.next().unwrap_or("").trim();
        let q = parts
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("q"))
            .map_or(Some(1.0), |(_, v)| v.trim().parse::<f32>().ok());
        kind.eq_ignore_ascii_case(NDJSON) && q.is_some_and(|q| q > 0.0)
    })
}

/// The status and error body a failed song answers with.
fn failure(
    done: Result<Result<Aligned, SongError>, actix_web::error::BlockingError>,
) -> Result<Aligned, (StatusCode, String)> {
    match done {
        Ok(Ok(aligned)) => Ok(aligned),
        Ok(Err(e @ SongError::Ffmpeg(_))) => Err((StatusCode::UNPROCESSABLE_ENTITY, e.to_string())),
        Ok(Err(SongError::Internal(_))) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error".to_owned(),
        )),
        Err(e) => {
            tracing::error!(error = %e, "alignment thread failed");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal error".to_owned(),
            ))
        }
    }
}

/// Largest `/align` body read; larger ones answer 413 without being read.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// What every handler shares: one engine, so one lock, across all workers.
pub struct AppState {
    pub engine: Arc<Engine>,
    pub media_root: PathBuf,
    /// Looks at `media_root` for `/readyz`.
    pub media: MediaProbe,
    /// `None` answers `/metrics` with an empty body, as before a recorder is installed.
    pub metrics: Option<Metrics>,
}

fn json(status: StatusCode, body: &impl Serialize) -> HttpResponse {
    match serde_json::to_vec(body) {
        Ok(bytes) => HttpResponse::build(status)
            .content_type("application/json; charset=utf-8")
            .body(bytes),
        Err(e) => {
            tracing::error!(error = %e, "answer did not serialise");
            HttpResponse::InternalServerError().finish()
        }
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> HttpResponse {
    #[derive(Serialize)]
    struct Error {
        error: String,
    }
    json(
        status,
        &Error {
            error: message.into(),
        },
    )
}

/// Records a song file the share could not read: counts it by reason, logs
/// it with its error, and marks the share broken when only a fresh mount
/// reads it again. Returns the 503's message.
fn unreadable(media: &MediaProbe, rel_path: &str, why: Unreadable, e: &std::io::Error) -> String {
    metrics::counter!(SOURCE_UNREADABLE_TOTAL, "reason" => why.label()).increment(1);
    let message = format!("song file unreadable: {rel_path}: {e}");
    tracing::warn!(
        path = %rel_path,
        reason = why.label(),
        error = %e,
        breaks_the_share = why.breaks_the_share(),
        "song file unreadable"
    );
    if why.breaks_the_share() {
        media.mark_broken(message.clone());
    }
    message
}

async fn healthz() -> HttpResponse {
    json(StatusCode::OK, &serde_json::json!({ "ok": true }))
}

/// Ready while the media root can be read; a pod whose mount went stale
/// answers 503 here, so it leaves the Service and can be replaced.
async fn readyz(state: web::Data<AppState>) -> HttpResponse {
    readiness(state.media.check().await)
}

/// The `/readyz` answer for a media check, with [`MEDIA_OK`] set to match.
fn readiness(checked: Result<(), MediaError>) -> HttpResponse {
    match checked {
        Ok(()) => {
            metrics::gauge!(MEDIA_OK).set(1.0);
            json(StatusCode::OK, &serde_json::json!({ "ok": true }))
        }
        Err(e) => {
            metrics::gauge!(MEDIA_OK).set(0.0);
            tracing::warn!(error = %e, "media root unreadable");
            json(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "ok": false, "error": e.to_string() }),
            )
        }
    }
}

async fn metrics(state: web::Data<AppState>) -> HttpResponse {
    let text = state
        .metrics
        .as_ref()
        .map(Metrics::render)
        .unwrap_or_default();
    HttpResponse::Ok()
        .content_type("text/plain; version=0.0.4")
        .body(text)
}

async fn not_found() -> HttpResponse {
    error(StatusCode::NOT_FOUND, "not found")
}

async fn align(
    req: HttpRequest,
    payload: web::Payload,
    state: web::Data<AppState>,
) -> HttpResponse {
    let Some(length) = req.headers().get(CONTENT_LENGTH) else {
        return error(StatusCode::BAD_REQUEST, "Content-Length header required");
    };
    let Some(length) = length
        .to_str()
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
    else {
        return error(StatusCode::BAD_REQUEST, "invalid Content-Length");
    };
    if length > MAX_BODY_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "payload too large");
    }
    let raw = match payload.to_bytes_limited(MAX_BODY_BYTES).await {
        Ok(Ok(raw)) => raw,
        Ok(Err(e)) => return error(StatusCode::BAD_REQUEST, format!("reading body: {e}")),
        Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE, "payload too large"),
    };
    let body: serde_json::Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
    };

    let span = tracing::info_span!(
        "aligner.align",
        otel.kind = "server",
        otel.status_code = tracing::field::Empty,
        otel.status_message = tracing::field::Empty,
        aligner.path = tracing::field::Empty,
        aligner.lines = tracing::field::Empty,
        aligner.offset_ms = tracing::field::Empty,
        aligner.words_aligned = tracing::field::Empty,
        aligner.decode_ms = tracing::field::Empty,
        aligner.model_ms = tracing::field::Empty,
        aligner.device = tracing::field::Empty,
        aligner.device_reason = tracing::field::Empty,
        aligner.rss_mib = tracing::field::Empty,
        aligner.gpu_peak_mib = tracing::field::Empty,
        aligner.gpu_kept_mib = tracing::field::Empty,
        aligner.stages = tracing::field::Empty,
        aligner.audio_stream = tracing::field::Empty,
    );
    set_remote_parent(&span, req.headers());
    let fail = |status: StatusCode, message: String| {
        span.record("otel.status_code", "error");
        span.record("otel.status_message", message.as_str());
        error(status, message)
    };
    let (rel_path, lines) = match parse_request(&body) {
        Ok(parsed) => parsed,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let opts = match parse_options(&body) {
        Ok(opts) => opts,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e.to_string()),
    };
    span.record("aligner.stages", opts.stages);
    // -1 = the file's default audio, so the field is always there to query.
    span.record(
        "aligner.audio_stream",
        opts.audio_stream.map_or(-1, i64::from),
    );
    let full_path = match resolve(&state.media_root, &rel_path) {
        Ok(p) => p,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e.to_string()),
    };
    span.record("aligner.path", rel_path.as_str());
    span.record("aligner.lines", lines.len());
    // Checked here, not mapped from the decode: ffmpeg missing is a server
    // fault (500), not a missing file. A file the share cannot read is not
    // missing either: it is counted, logged with its error and answered 503,
    // and a broken share keeps `/readyz` failing until the pod is replaced,
    // since the root can still list while the song's directory is stale.
    match state.media.read_source(full_path.clone()).await {
        Source::Readable => {}
        Source::Missing => {
            tracing::warn!(path = %rel_path, "song file not found");
            return fail(StatusCode::NOT_FOUND, format!("file not found: {rel_path}"));
        }
        Source::Unreadable(why, e) => {
            let message = unreadable(&state.media, &rel_path, why, &e);
            return fail(StatusCode::SERVICE_UNAVAILABLE, message);
        }
    }

    let engine = Arc::clone(&state.engine);
    if wants_events(&req) {
        // Streamed (ADR-0121): the 200 goes out now, each line follows as it
        // is timed, and the last event is the whole answer or the failure.
        let (tx, rx) = unbounded_channel();
        actix_web::rt::spawn(async move {
            let progress = tx.clone();
            let done = web::block(move || {
                span.in_scope(|| {
                    let mut on = |p: Progress<'_>| {
                        // A caller that went away costs only its events.
                        if let Some(line) = event_line(&p) {
                            let _ = progress.send(line);
                        }
                    };
                    run_song(&engine, &rel_path, &full_path, lines, opts, &mut on)
                })
            })
            .await;
            let last = match failure(done) {
                Ok(aligned) => event_line(&Done {
                    event: "done",
                    answer: &aligned.answer,
                }),
                Err((status, error)) => event_line(&Failed {
                    event: "error",
                    status: status.as_u16(),
                    error,
                }),
            };
            if let Some(last) = last {
                let _ = tx.send(last);
            }
        });
        return HttpResponse::Ok().content_type(NDJSON).body(Events(rx));
    }
    // The song runs on a blocking thread so /healthz answers meanwhile; it
    // finishes and logs even if the caller stops waiting.
    let done = web::block(move || {
        span.in_scope(|| run_song(&engine, &rel_path, &full_path, lines, opts, &mut |_| {}))
    })
    .await;
    match failure(done) {
        Ok(aligned) => json(StatusCode::OK, &aligned.answer),
        Err((status, message)) => error(status, message),
    }
}

/// One song on the blocking pool, inside its `aligner.align` span: the
/// alignment, then its counters, span attributes and log line.
fn run_song(
    engine: &Engine,
    rel_path: &str,
    full_path: &Path,
    lines: Vec<Line>,
    opts: SongOptions,
    on: &mut dyn FnMut(Progress<'_>),
) -> Result<Aligned, SongError> {
    let started = Instant::now();
    let n_lines = lines.len();
    let (result, used, gpu) = engine.align_song_with(rel_path, full_path, lines, opts, on);
    let (device, device_reason) = used.map_or(("none", String::new()), |u| (u.device, u.reason));
    let elapsed = started.elapsed();
    let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    metrics::histogram!(SONG_SECONDS).record(elapsed.as_secs_f64());
    // 0 where /proc cannot be read, so the field is always there to query.
    let rss_mib = crate::obs::rss_mib().unwrap_or(0);
    let span = tracing::Span::current();
    span.record("aligner.rss_mib", rss_mib);
    let (gpu_peak_mib, gpu_kept_mib) = record_gpu(&span, gpu);
    let outcome = match &result {
        Ok(a) => {
            span.record("aligner.offset_ms", a.answer.offset_ms);
            span.record("aligner.words_aligned", a.words_aligned);
            span.record("aligner.decode_ms", a.phases.decode_ms());
            span.record("aligner.model_ms", a.phases.model_ms());
            span.record("aligner.device", device);
            span.record("aligner.device_reason", device_reason.as_str());
            a.placement.record();
            if let Some(c) = &a.check {
                c.record();
            }
            let p = &a.placement;
            let text_recall = a.check.as_ref().and_then(|c| c.text_recall);
            let heard_words = a.check.as_ref().map(|c| c.heard_words);
            tracing::info!(
                path = %rel_path,
                lines = n_lines,
                placed_anchored = p.count(Method::Anchored),
                placed_refined = p.count(Method::Refined),
                placed_between = p.count(Method::Between),
                placed_kept = p.count(Method::Kept),
                anchor_share = p.anchor_share,
                anchors_dropped = p.dropped_anchors,
                lines_held = p.held_lines,
                first_words_clipped = p.first_words_clipped,
                anchors_from_second_word = p.anchors_from_second_word,
                text_recall,
                heard_words,
                fallback = p.fallback_label(),
                fallback_reason = %a.fallback_reason,
                lines_corrected = a.corrected,
                vocals_ms = a.stages.vocals_ms,
                recognise_ms = a.stages.recognise_ms,
                emission_ms = a.stages.emission_ms,
                place_ms = a.stages.place_ms,
                words_aligned = a.words_aligned,
                offset_ms = a.answer.offset_ms,
                duration_ms,
                decode_ms = a.phases.decode_ms(),
                model_ms = a.phases.model_ms(),
                device = %device,
                device_reason = %device_reason,
                rss_mib,
                gpu_peak_mib,
                gpu_kept_mib,
                "song aligned"
            );
            "ok"
        }
        Err(e) => {
            span.record("otel.status_code", "error");
            span.record("otel.status_message", e.to_string().as_str());
            let failed = match e {
                SongError::Ffmpeg(_) => "ffmpeg",
                SongError::Internal(_) => "internal",
            };
            span.record("aligner.device", device);
            span.record("aligner.device_reason", device_reason.as_str());
            tracing::warn!(
                path = %rel_path,
                failed = %failed,
                duration_ms,
                device = %device,
                device_reason = %device_reason,
                rss_mib,
                gpu_peak_mib,
                gpu_kept_mib,
                error = %e,
                "song failed"
            );
            failed
        }
    };
    metrics::counter!(SONGS_TOTAL, "outcome" => outcome).increment(1);
    result
}

/// The GPU pool's peak and kept MiB onto the song's span and gauges; `None`
/// for a song that did not run on a GPU, so its log line has no GPU fields.
fn record_gpu(
    span: &tracing::Span,
    gpu: Option<crate::service::GpuMemory>,
) -> (Option<u64>, Option<u64>) {
    let Some(g) = gpu else {
        return (None, None);
    };
    #[allow(clippy::cast_precision_loss)]
    {
        metrics::gauge!(GPU_POOL_BYTES, "state" => "peak").set(g.peak.reserved as f64);
        metrics::gauge!(GPU_POOL_BYTES, "state" => "kept").set(g.after.reserved as f64);
    }
    let (peak, kept) = (g.peak.reserved >> 20, g.after.reserved >> 20);
    span.record("aligner.gpu_peak_mib", peak);
    span.record("aligner.gpu_kept_mib", kept);
    (Some(peak), Some(kept))
}

/// Registers the routes; `state` must be built once, outside the
/// `HttpServer::new` factory, so every worker shares one engine and one lock.
pub fn configure(state: web::Data<AppState>) -> impl FnOnce(&mut web::ServiceConfig) {
    move |cfg| {
        cfg.app_data(state)
            .service(
                web::resource("/healthz")
                    .route(web::get().to(healthz))
                    .default_service(web::to(not_found)),
            )
            .service(
                web::resource("/readyz")
                    .route(web::get().to(readyz))
                    .default_service(web::to(not_found)),
            )
            .service(
                web::resource("/metrics")
                    .route(web::get().to(metrics))
                    .default_service(web::to(not_found)),
            )
            .service(
                web::resource("/align")
                    .route(web::post().to(align))
                    .default_service(web::to(not_found)),
            )
            .default_service(web::to(not_found));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    use super::{accepts_events, readiness, record_gpu, unreadable};
    use crate::media::{MediaError, MediaProbe, Unreadable};
    use crate::obs::{GPU_POOL_BYTES, MEDIA_OK, SOURCE_UNREADABLE_TOTAL};
    use crate::service::{GpuMemory, GpuPool};

    fn gauges(recorder: &DebuggingRecorder) -> Vec<(String, f64)> {
        let mut out: Vec<(String, f64)> = recorder
            .snapshotter()
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(k, ..)| k.key().name() == GPU_POOL_BYTES)
            .map(|(k, _, _, v)| {
                let state = k.key().labels().find(|l| l.key() == "state").unwrap();
                let DebugValue::Gauge(g) = v else {
                    panic!("{v:?}")
                };
                (state.value().to_owned(), g.into_inner())
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    #[test]
    fn a_gpu_song_sets_its_pool_gauges() {
        let recorder = DebuggingRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let gpu = GpuMemory {
            peak: GpuPool {
                in_use: 1,
                reserved: 3 << 30,
            },
            after: GpuPool {
                in_use: 0,
                reserved: 1 << 30,
            },
        };
        let mibs = record_gpu(&tracing::Span::none(), Some(gpu));
        assert_eq!(mibs, (Some(3072), Some(1024)));
        assert_eq!(
            gauges(&recorder),
            vec![
                ("kept".into(), f64::from(1u32 << 30)),
                ("peak".into(), 3.0 * f64::from(1u32 << 30))
            ]
        );
    }

    #[test]
    fn only_an_accept_that_names_the_stream_above_zero_quality_gets_it() {
        assert!(accepts_events("application/x-ndjson"));
        assert!(accepts_events("application/x-ndjson, application/json"));
        assert!(accepts_events(
            "application/json;q=0.5, Application/X-NDJSON; q=0.9"
        ));
        assert!(!accepts_events("application/json"));
        assert!(!accepts_events(
            "application/json, application/x-ndjson;q=0"
        ));
        assert!(!accepts_events("application/x-ndjson; q=0.0"));
        assert!(!accepts_events("application/x-ndjson;q=nope"));
        assert!(!accepts_events("application/x-ndjsonish"));
    }

    #[test]
    fn a_song_off_the_gpu_sets_no_pool_gauge() {
        let recorder = DebuggingRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);
        assert_eq!(record_gpu(&tracing::Span::none(), None), (None, None));
        assert!(gauges(&recorder).is_empty());
    }

    fn media_ok(recorder: &DebuggingRecorder) -> Option<f64> {
        recorder
            .snapshotter()
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(k, ..)| k.key().name() == MEDIA_OK)
            .map(|(.., v)| {
                let DebugValue::Gauge(g) = v else {
                    panic!("{v:?}")
                };
                g.into_inner()
            })
    }

    #[test]
    fn readiness_sets_the_media_gauge_to_match_its_answer() {
        // A fresh recorder for each answer: a snapshot drains the gauge, so
        // one recorder would read 0 after either answer.
        let recorder = DebuggingRecorder::new();
        let guard = metrics::set_default_local_recorder(&recorder);
        assert_eq!(readiness(Ok(())).status().as_u16(), 200);
        assert_eq!(media_ok(&recorder), Some(1.0));
        drop(guard);

        let recorder = DebuggingRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let broken = readiness(Err(MediaError::Broken("stale handle".into())));
        assert_eq!(broken.status().as_u16(), 503);
        assert_eq!(media_ok(&recorder), Some(0.0));
    }

    #[test]
    fn an_unreadable_song_counts_its_reason_and_a_share_fault_breaks_the_share() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let media = MediaProbe::new(std::env::temp_dir());
        let refused = std::io::Error::from_raw_os_error(13);
        let message = unreadable(&media, "a/b.flac", Unreadable::Other, &refused);
        assert!(message.contains("a/b.flac"), "{message}");
        let stale = std::io::Error::from_raw_os_error(116);
        unreadable(&media, "a/c.flac", Unreadable::StaleHandle, &stale);
        let counts: Vec<(String, u64)> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(k, ..)| k.key().name() == SOURCE_UNREADABLE_TOTAL)
            .map(|(k, _, _, v)| {
                let reason = k.key().labels().find(|l| l.key() == "reason").unwrap();
                let DebugValue::Counter(n) = v else {
                    panic!("{v:?}")
                };
                (reason.value().to_owned(), n)
            })
            .collect();
        let mut counts = counts;
        counts.sort();
        assert_eq!(
            counts,
            vec![("other".to_owned(), 1), ("stale_handle".to_owned(), 1)]
        );
    }
}
