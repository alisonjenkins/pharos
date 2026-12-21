//! Jellyfin HLS endpoints. Phase 1 ships a fixed-bitrate, single-
//! variant playlist; the per-segment URL spawns ffmpeg (via
//! `pharos-transcode`) on demand. No segment caching — phase 2.
//!
//! Auth: a token (Emby/MediaBrowser headers, `api_key`, or the auth cookie),
//! or the PlaySessionId of a live playback of the item (`play_capability`).
//! A playlist embeds the PlaySessionId so the player can fetch segments
//! without re-auth in `<video src=…>`; it copies a token into those URLs only
//! when the request carried no live PlaySessionId.
//!
//! V6 stays held by `pharos-transcode`: ffmpeg crashes never crash the
//! server, abandoned segments don't leak processes.

use crate::api::jellyfin::ci_query::CiQuery;
use crate::prefetch_pacer::PrefetchJob;
use crate::{
    api::jellyfin::auth_extractor::{extract_token, AuthUser},
    api::jellyfin::fmp4,
    api::jellyfin::play_capability::{self, PlaybackUser},
    state::AppState,
};
use actix_web::{error, web, HttpRequest, HttpResponse, Responder};
use futures_util::FutureExt;
use pharos_cache::{HlsSegmentCache, SegmentKind};
use pharos_core::{PlaySessionId, Prober};
use pharos_scanner::FfmpegProber;
use pharos_transcode::scheduler::{JobClass, PlayheadSeed, StreamKey};
use pharos_transcode::{
    AudioCodec, AudioDelivery, Container, ContinuousAudio, FfmpegTranscoder, SegmentAudio,
    SegmentContainer, SegmentOpts, SegmentVideo, VideoCodec,
};

/// Segment length in seconds — re-exported from [`super::seek`], which owns the
/// whole segment grid. It was previously declared a second time here; two
/// definitions of the same boundary constant is precisely how the playlist and
/// the encoder came to describe different windows.
use super::seek::SEGMENT_SECONDS;

use pharos_core::time::Ticks;

pub fn register(cfg: &mut web::ServiceConfig) {
    // T31: lowercase canonical paths; `LowercasePath` middleware
    // rewrites the PascalCase URIs the streamer emits before routing.
    cfg.route("/videos/{id}/master.m3u8", web::get().to(master_playlist))
        // Backwards-compat single-variant path. Players that hit
        // `/main.m3u8` directly (bypassing the master) still work.
        .route(
            "/videos/{id}/main.m3u8",
            web::get().to(variant_playlist_main),
        )
        .route(
            "/videos/{id}/hls1/main/{seg}.ts",
            web::get().to(segment_main),
        )
        // W3 — per-variant playlist + segments. `{variant}` resolves
        // to one of `Variant::ALL` names; unknown values 404.
        .route(
            "/videos/{id}/variants/{variant}.m3u8",
            web::get().to(variant_playlist_named),
        )
        .route(
            "/videos/{id}/hls1/{variant}/{seg}.ts",
            web::get().to(segment_named),
        )
        // P8 — per-subtitle-track HLS playlist (referenced by the
        // master playlist's `EXT-X-MEDIA` URI). Returns a single-
        // segment VOD m3u8 pointing at the existing VTT extractor.
        .route(
            "/videos/{id}/subtitles/{idx}.m3u8",
            web::get().to(subtitle_playlist),
        )
        // VP9-in-fMP4 HLS. The H.264/MPEG-TS ladder above cannot serve
        // Firefox/Zen (no H.264 in MSE), so those clients get a VP9 fMP4
        // HLS stream instead of a progressive WebM — HLS restores seeking,
        // resume, and track-switching. Segments are self-contained
        // fragmented mp4 the `fmp4` module splits into a shared init +
        // tfdt-corrected media (see that module + `serve_vp9_segment`).
        .route("/videos/{id}/vp9/master.m3u8", web::get().to(vp9_master))
        .route("/videos/{id}/vp9/main.m3u8", web::get().to(vp9_variant))
        .route("/videos/{id}/vp9/init.mp4", web::get().to(vp9_init))
        // Continuous-audio rendition (A/V-sync fix): a separate HLS audio
        // group backed by ONE ffmpeg session (see hls_cache::ensure_audio_hls).
        // Video segments are audio-free; the player syncs the two by PTS.
        .route(
            "/videos/{id}/vp9/audio.m3u8",
            web::get().to(vp9_audio_playlist),
        )
        .route(
            "/videos/{id}/vp9/audio/{name}",
            web::get().to(vp9_audio_file),
        )
        .route("/videos/{id}/vp9/{seg}.m4s", web::get().to(vp9_segment))
        // Demuxed-audio h264 CMAF: VIDEO-ONLY h264 fMP4 sharing the demuxed
        // audio group. Endpoints exist so the NVENC fMP4 encode can be
        // smoke-tested directly; NOTHING routes browsers here yet (the master
        // stays muxed) — the gate is enabled in a follow-up once the encode is
        // proven on the GPU.
        .route(
            "/videos/{id}/h264cmaf/main.m3u8",
            web::get().to(h264cmaf_variant),
        )
        .route(
            "/videos/{id}/h264cmaf/init.mp4",
            web::get().to(h264cmaf_init),
        )
        .route(
            "/videos/{id}/h264cmaf/{seg}.m4s",
            web::get().to(h264cmaf_segment),
        )
        // Spec 041 — the source's own H.264 packets, cut on its keyframes.
        // Offered only by a master whose client asked with `copy=1`.
        .route(
            "/videos/{id}/h264copy/main.m3u8",
            web::get().to(h264copy_variant),
        )
        .route(
            "/videos/{id}/h264copy/init.mp4",
            web::get().to(h264copy_init),
        )
        .route(
            "/videos/{id}/h264copy/{seg}.m4s",
            web::get().to(h264copy_segment),
        )
        // The `abr=1` ladder's lower rungs (V644): same grid, same audio group,
        // only the encoder's bitrate cap differs.
        .route(
            "/videos/{id}/h264cmaf/{rung}/main.m3u8",
            web::get().to(h264cmaf_rung_variant),
        )
        .route(
            "/videos/{id}/h264cmaf/{rung}/init.mp4",
            web::get().to(h264cmaf_rung_init),
        )
        .route(
            "/videos/{id}/h264cmaf/{rung}/{seg}.m4s",
            web::get().to(h264cmaf_rung_segment),
        )
        // `DELETE /Videos/ActiveEncodings` — jellyfin-web calls
        // `apiClient.stopActiveEncodings(playSessionId)` as the FIRST step of a
        // mid-playback audio/subtitle/quality switch (its `changeStream` tears
        // down the old transcode before requesting a new PlaybackInfo). Vanilla
        // Jellyfin answers 204; pharos returned 404 (route absent), and
        // jellyfin-web's switch promise chain is UNGUARDED (no `.catch`), so the
        // rejection killed the whole switch — the new PlaybackInfo never fired
        // and the audio never changed (only a full stop+resume worked). This is
        // exactly why switching worked on real Jellyfin but not pharos.
        .route(
            "/videos/activeencodings",
            web::delete().to(stop_active_encodings),
        );
}

/// `DELETE /Videos/ActiveEncodings?deviceId=…&PlaySessionId=…`. Stop the named
/// play session's transcode so a client switching tracks can start a fresh
/// one. pharos transcodes per-segment on demand (no long-lived encoder), so
/// "stopping" just drops the session — subsequent segment requests under it
/// 410 (see `check_session`) and the client is about to open a new session
/// anyway. Always 204, matching Jellyfin (jellyfin-web ignores the body).
async fn stop_active_encodings(
    state: web::Data<AppState>,
    user: AuthUser,
    req: HttpRequest,
) -> HttpResponse {
    // PlaySessionId is a query param; match case-insensitively (clients send
    // `PlaySessionId`, some `playSessionId`).
    let psid = req
        .query_string()
        .split('&')
        .find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            k.eq_ignore_ascii_case("playsessionid")
                .then(|| v.to_string())
        })
        .map(PlaySessionId::from);
    if let Some(psid) = psid {
        // Cancel this session's outstanding segment prefetch — jellyfin-web
        // sends this DELETE as the first step of a track/quality switch AND when
        // stopping the current item to play the next (episode swap), so the
        // abandoned segments stop transcoding instead of stealing encoder slots.
        state.prefetch_tasks.cancel(psid.as_str());
        // Only the session's holder may end it (B256), the same rule as
        // /Sessions/Playing/Stopped.
        if let Err(e) = state.transcode_sessions.end_held(&psid, user.0.id).await {
            tracing::warn!(
                error = %e,
                psid = %pharos_core::secret_prefix(psid.as_str()),
                "stop_active_encodings: session remove failed"
            );
        }
    }
    HttpResponse::NoContent().finish()
}

async fn subtitle_playlist(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, u32)>,
) -> Result<HttpResponse, actix_web::Error> {
    let (id, idx) = path.into_inner();
    let item = load_hls_item(&state, &req, &user.0, &id).await?;
    let qs = playback_qs(&req);
    let duration_secs = item.duration_seconds.max(0.0);
    // VTT served by the existing subtitle handler. `0` stands in for
    // the mediaSourceId (subtitle endpoint accepts the short form
    // too, but the canonical wire shape keeps the segment count = 1).
    let mut body = String::with_capacity(256);
    body.push_str("#EXTM3U\n");
    body.push_str("#EXT-X-VERSION:3\n");
    body.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    body.push_str(&format!(
        "#EXT-X-TARGETDURATION:{}\n",
        duration_secs.ceil() as u64
    ));
    body.push_str("#EXT-X-MEDIA-SEQUENCE:0\n");
    body.push_str(&format!("#EXTINF:{duration_secs:.3},\n"));
    body.push_str(&format!("/videos/{id}/0/subtitles/{idx}/stream.vtt?{qs}\n"));
    body.push_str("#EXT-X-ENDLIST\n");
    Ok(HttpResponse::Ok()
        .content_type("application/vnd.apple.mpegurl")
        .insert_header(playlist_cache_control(false))
        .body(body))
}

/// W3 — quality ladder. Each variant maps to a `(name, height,
/// video_bitrate, audio_bitrate)` tuple driving the master playlist
/// entries and per-segment encoder caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Variant {
    P1080,
    P720,
    P480,
    P360,
}

impl Variant {
    const fn name(self) -> &'static str {
        match self {
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
            Self::P360 => "360p",
        }
    }
    const fn height(self) -> u32 {
        match self {
            Self::P1080 => 1080,
            Self::P720 => 720,
            Self::P480 => 480,
            Self::P360 => 360,
        }
    }
    /// Video-bitrate cap in bps. Picked to match commonly-quoted
    /// streaming ladder values (1080p ≈ 5 Mbps, 720p ≈ 3 Mbps).
    const fn video_bitrate_bps(self) -> u64 {
        match self {
            Self::P1080 => 5_000_000,
            Self::P720 => 3_000_000,
            Self::P480 => 1_500_000,
            Self::P360 => 800_000,
        }
    }
    /// Aggregate bandwidth advertised in `EXT-X-STREAM-INF`. Video
    /// cap + a 128 kbps AAC audio overhead matches what jellyfin-web
    /// inspects for its quality picker.
    const fn advertised_bandwidth(self) -> u64 {
        self.video_bitrate_bps() + 128_000
    }
    fn from_name(s: &str) -> Option<Self> {
        match s {
            "1080p" => Some(Self::P1080),
            "720p" => Some(Self::P720),
            "480p" => Some(Self::P480),
            "360p" => Some(Self::P360),
            _ => None,
        }
    }
    /// Returns the variants ≤ the source height AND ≤ the session's
    /// negotiated bitrate cap (P2). Always includes the smallest rung
    /// so a low-resolution / heavily-throttled source still ladders
    /// down to something a phone can play on a poor link.
    fn ladder_for(source_height: Option<u32>, bitrate_cap_bps: Option<u64>) -> Vec<Self> {
        let max_h = source_height.unwrap_or(1080);
        let max_bps = bitrate_cap_bps.unwrap_or(u64::MAX);
        let mut v: Vec<Self> = [Self::P1080, Self::P720, Self::P480, Self::P360]
            .iter()
            .copied()
            .filter(|x| x.height() <= max_h && x.video_bitrate_bps() <= max_bps)
            .collect();
        if v.is_empty() {
            v.push(Self::P360);
        }
        v
    }
    /// The rungs an `abr=1` H.264 fMP4 master lists below the source rung
    /// (V644). A rung at or above the source rung's own bitrate encodes the same
    /// bytes at a different cache key, so it is left out.
    fn cmaf_ladder(
        source_height: Option<u32>,
        source_bitrate_bps: Option<u64>,
        bitrate_cap_bps: Option<u64>,
    ) -> Vec<Self> {
        let source_rung = effective_video_bitrate(bitrate_cap_bps, source_bitrate_bps);
        Self::ladder_for(source_height, bitrate_cap_bps)
            .into_iter()
            .filter(|v| v.video_bitrate_bps() < source_rung)
            .collect()
    }
    /// `surface` label for this rung's fMP4 media segments.
    const fn cmaf_surface(self) -> &'static str {
        match self {
            Self::P1080 => "h264cmaf-1080p",
            Self::P720 => "h264cmaf-720p",
            Self::P480 => "h264cmaf-480p",
            Self::P360 => "h264cmaf-360p",
        }
    }
    /// This rung's init sentinel for the refetch tracker.
    const fn cmaf_init_seg(self) -> u32 {
        use crate::session_start as ss;
        match self {
            Self::P1080 => ss::INIT_SEG_H264CMAF_1080P,
            Self::P720 => ss::INIT_SEG_H264CMAF_720P,
            Self::P480 => ss::INIT_SEG_H264CMAF_480P,
            Self::P360 => ss::INIT_SEG_H264CMAF_360P,
        }
    }
    /// `surface` label for this rung's fMP4 init.
    const fn cmaf_init_surface(self) -> &'static str {
        match self {
            Self::P1080 => "h264cmaf-1080p-init",
            Self::P720 => "h264cmaf-720p-init",
            Self::P480 => "h264cmaf-480p-init",
            Self::P360 => "h264cmaf-360p-init",
        }
    }
}

/// W3 — audio-only ladder for `MediaKind::Audio`. Bitrates in AAC kbps;
/// each rung becomes one EXT-X-STREAM-INF entry without a RESOLUTION
/// token (audio-only HLS spec).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioVariant {
    A256,
    A192,
    A128,
    A96,
    A64,
}

impl AudioVariant {
    const fn name(self) -> &'static str {
        match self {
            Self::A256 => "256k",
            Self::A192 => "192k",
            Self::A128 => "128k",
            Self::A96 => "96k",
            Self::A64 => "64k",
        }
    }
    const fn audio_bitrate_bps(self) -> u64 {
        match self {
            Self::A256 => 256_000,
            Self::A192 => 192_000,
            Self::A128 => 128_000,
            Self::A96 => 96_000,
            Self::A64 => 64_000,
        }
    }
    fn from_name(s: &str) -> Option<Self> {
        match s {
            "256k" => Some(Self::A256),
            "192k" => Some(Self::A192),
            "128k" => Some(Self::A128),
            "96k" => Some(Self::A96),
            "64k" => Some(Self::A64),
            _ => None,
        }
    }
    /// Audio ladder ≤ source bitrate AND ≤ session cap. Always
    /// includes 64k so a tethered phone gets something.
    fn ladder_for(source_bitrate_bps: Option<u64>, cap_bps: Option<u64>) -> Vec<Self> {
        let max_src = source_bitrate_bps.unwrap_or(u64::MAX);
        let max_cap = cap_bps.unwrap_or(u64::MAX);
        let mut v: Vec<Self> = [Self::A256, Self::A192, Self::A128, Self::A96, Self::A64]
            .iter()
            .copied()
            .filter(|x| x.audio_bitrate_bps() <= max_src && x.audio_bitrate_bps() <= max_cap)
            .collect();
        if v.is_empty() {
            v.push(Self::A64);
        }
        v
    }
}

/// Either a video Variant or an AudioVariant — drives the named
/// variant routes (`/variants/{name}.m3u8`, `/hls1/{name}/{seg}.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnyVariant {
    Video(Variant),
    Audio(AudioVariant),
}

impl AnyVariant {
    fn from_name(s: &str) -> Option<Self> {
        Variant::from_name(s)
            .map(Self::Video)
            .or_else(|| AudioVariant::from_name(s).map(Self::Audio))
    }
}

/// RFC 6381 CODECS attribute string for `EXT-X-STREAM-INF`. Returns a
/// best-effort token combining the resolved video + audio codecs;
/// falls back to `avc1.640028,mp4a.40.2` (H.264 High@4.0 + AAC LC)
/// when probe data is missing AND the transcode target is unknown.
fn codecs_string(
    video_codec: Option<&str>,
    video_profile: Option<&str>,
    video_level: Option<u32>,
    audio_codec: Option<&str>,
) -> String {
    let video = video_codec.map(|c| video_codec_token(c, video_profile, video_level));
    let audio = audio_codec.map(audio_codec_token);
    match (video, audio) {
        (Some(v), Some(a)) => format!("{v},{a}"),
        (Some(v), None) => v,
        (None, Some(a)) => a,
        (None, None) => "avc1.640028,mp4a.40.2".to_string(),
    }
}

/// The codecs the HLS **segments** actually carry — the transcode OUTPUT,
/// which is what the master playlist's `CODECS` attribute must advertise.
/// `/master.m3u8` is always a transcode: EVERY source is re-encoded to
/// H.264 + AAC (B45 — `build_segment_opts` never stream-copies on the
/// segmented surface). Advertising the *source* codec (e.g. `mpeg4` for a
/// legacy AVI/DivX/Xvid rip, or `hvc1` for an HEVC source) makes the
/// browser's `MediaSource.isTypeSupported` reject the stream as unplayable
/// *before* it fetches a single segment — surfacing as jellyfin-web's
/// "Playback Error".
fn hls_output_codecs_string(
    _src_video: Option<&str>,
    _src_profile: Option<&str>,
    _src_level: Option<u32>,
) -> String {
    // Re-encoded to H.264 (libx264 defaults). Advertise a conservative
    // avc1 token; the source codec/profile/level describe the discarded
    // input, never the segment bytes.
    codecs_string(Some("h264"), None, None, Some("aac"))
}

fn video_codec_token(codec: &str, profile: Option<&str>, level: Option<u32>) -> String {
    match codec.to_ascii_lowercase().as_str() {
        "h264" | "avc" | "avc1" => {
            // RFC 6381 avc1.PPCCLL where PP = profile_idc, CC =
            // constraint set flags, LL = level_idc — all hex bytes.
            let (profile_idc, constraints) = avc_profile_idc(profile);
            let level_idc = level.unwrap_or(40) & 0xFF; // 40 = level 4.0
            format!("avc1.{profile_idc:02x}{constraints:02x}{level_idc:02x}")
        }
        "hevc" | "h265" | "hvc1" | "hev1" => {
            // hvc1.<profile>.<flags>.L<level>.B0 — Main profile, Main
            // tier, generic_profile_idc only; full HVCC parsing is
            // future work.
            let prof = match profile.unwrap_or("Main").to_ascii_lowercase().as_str() {
                p if p.contains("main 10") => 2,
                p if p.contains("rext") => 4,
                _ => 1,
            };
            let level_idc = level.unwrap_or(120); // 120 = level 4.0
            format!("hvc1.{prof}.4.L{level_idc}.B0")
        }
        "vp9" => {
            // RFC 7741 vp09.<profile>.<level>.<bitdepth>. Use sane
            // defaults: profile 0, level 4.1, 8-bit.
            let prof: u32 = profile
                .and_then(|p| p.strip_prefix("Profile "))
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            "vp09.".to_string() + &format!("{prof:02}.41.08")
        }
        "av1" => "av01.0.04M.08".to_string(),
        other => other.to_string(),
    }
}

fn avc_profile_idc(profile: Option<&str>) -> (u8, u8) {
    // (profile_idc, constraint_set_flags). Conservative defaults: the
    // most-compatible profile (Constrained Baseline) when unknown.
    match profile.unwrap_or("").to_ascii_lowercase().as_str() {
        p if p.contains("high 10") => (0x6E, 0x00),
        p if p.contains("high 4:2:2") => (0x7A, 0x00),
        p if p.contains("high 4:4:4") => (0xF4, 0x00),
        p if p.contains("high") => (0x64, 0x00),
        p if p.contains("main") => (0x4D, 0x40),
        p if p.contains("extended") => (0x58, 0x00),
        p if p.contains("constrained baseline") => (0x42, 0xE0),
        p if p.contains("baseline") => (0x42, 0x00),
        _ => (0x64, 0x00), // default: High@<level>
    }
}

fn audio_codec_token(codec: &str) -> String {
    match codec.to_ascii_lowercase().as_str() {
        "aac" => "mp4a.40.2".to_string(), // AAC LC
        "he-aac" | "aac_he" => "mp4a.40.5".to_string(),
        "mp3" => "mp4a.40.34".to_string(),
        "opus" => "opus".to_string(),
        "vorbis" => "vorbis".to_string(),
        "ac3" => "ac-3".to_string(),
        "eac3" => "ec-3".to_string(),
        "flac" => "flac".to_string(),
        other => other.to_string(),
    }
}

/// Snapshot of the probe-derived facts the HLS layer needs. Loaded
/// once per request from `MediaStore` instead of re-deriving in each
/// handler.
struct HlsItem {
    /// The parsed numeric id. Carried so a playlist can stamp its URLs with the
    /// item's cache epoch (T121) without re-parsing the path parameter.
    media_id: u64,
    duration_seconds: f64,
    width: Option<u32>,
    height: Option<u32>,
    source_bitrate_bps: Option<u64>,
    /// MediaProbe-derived codec metadata; piped into CODECS attribute
    /// on master + variant playlists so client CanPlayDecision sees
    /// the truth instead of `avc1.640028,mp4a.40.2`.
    video_codec: Option<String>,
    video_profile: Option<String>,
    video_level: Option<u32>,
    audio_codec: Option<String>,
    /// Source fps × 1000. Drives frame-aligned segment boundaries so the
    /// playlist's per-segment EXTINF matches the transcoder's actual (frame-
    /// snapped) cut points — otherwise a fixed 6.0 EXTINF drifts against the
    /// real video timeline on a non-integer-fps source.
    frame_rate_mille: Option<u32>,
    kind: pharos_core::MediaKind,
    /// The item's stored source locator — a filesystem path, or a synthetic
    /// `ytdlp://` reference for a URL-backed item (008). Carried so playlist
    /// URLs can embed the SOURCE generation alongside the placement one; see
    /// [`rendition_qs`].
    path: std::path::PathBuf,
    /// The grouped edition `path` belongs to, if the request selected one.
    edition: Option<String>,
    /// Spec 037 — a split film's later parts, in play order, which its
    /// playlists list after its first part. Empty for any other item, and for
    /// a request that selected a part or an edition itself.
    parts: Vec<HlsPart>,
    /// The stamp of the timing correction served for the request's
    /// `SubtitleStreamIndex`, when that is an embedded track with one
    /// (spec 040 FR-035): see [`with_burn_timing`].
    burn_timing: Option<u64>,
}

/// Spec 037 — one later part of a split film, as its film's playlists list
/// it: its own segments, addressed by its media source id (V1154).
struct HlsPart {
    /// The wire `MediaSourceId` that selects this part's file.
    source_id: String,
    path: std::path::PathBuf,
    /// The part's alternate id, which keys its cached segments.
    edition: String,
    duration_seconds: f64,
    frame_rate_mille: Option<u32>,
    /// The stamp of the correction served for the request's
    /// `SubtitleStreamIndex` in THIS part's file (spec 040 FR-035): a part
    /// is a file of its own, with its own tracks and checks, so it never
    /// borrows its film's.
    burn_timing: Option<u64>,
}

/// The later parts of a split film `item` (as stored, before any selection),
/// in play order. A part with no stored duration ends the list there: its
/// segments cannot be enumerated, and a gap would skip the film's middle.
fn hls_parts(item: &pharos_core::MediaItem) -> Vec<HlsPart> {
    let wire = pharos_jellyfin_api::dto::wire_item_id(item.id);
    let mut out = Vec::new();
    for part in item.probe.parts() {
        let probe = part.probe.as_deref();
        let Some(ms) = probe.and_then(|p| p.duration_ms).or(part.duration_ms) else {
            tracing::warn!(
                media.id = item.id,
                part = part.part,
                path = %part.path.display(),
                "a split film's part has no stored duration; its playlist ends before it",
            );
            break;
        };
        out.push(HlsPart {
            source_id: format!("{wire}-{}", part.id),
            path: part.path.clone(),
            edition: part.id.clone(),
            duration_seconds: ms as f64 / 1000.0,
            frame_rate_mille: probe.and_then(|p| p.frame_rate_mille),
            burn_timing: None,
        });
    }
    out
}

/// The item a part's own segment requests read: its film with the part's
/// file and probe swapped in, as `media_source::select` resolves its
/// `MediaSourceId` (the film as it is when the part has no stored probe).
fn part_item(stored: &pharos_core::MediaItem, edition: &str) -> pharos_core::MediaItem {
    let mut item = stored.clone();
    let Some(alt) = stored.probe.parts().into_iter().find(|a| a.id == edition) else {
        return item;
    };
    let Some(probe) = alt.probe.as_deref().cloned() else {
        return item;
    };
    item.path = alt.path.clone();
    item.probe = probe;
    item.edition = Some(alt.id.clone());
    item
}

/// A part's copy of its film's playlist query: the film's `MediaSourceId`
/// and source generation swapped for the part's, so each segment URL reads
/// the part's file.
fn part_qs(qs: &str, part: &HlsPart) -> String {
    let kept: Vec<&str> = qs
        .split('&')
        .filter(|kv| {
            let key = kv.split_once('=').map_or(*kv, |(k, _)| k);
            !kv.is_empty()
                && !key.eq_ignore_ascii_case("MediaSourceId")
                && key != "s"
                && key != "bt"
        })
        .collect();
    let mut base = kept.join("&");
    if !base.is_empty() {
        base.push('&');
    }
    base.push_str("MediaSourceId=");
    base.push_str(&part.source_id);
    with_burn_timing(
        with_source_gen(base, &part.path, Some(&part.edition)),
        part.burn_timing,
    )
}

/// The playlist entries of `item`'s later parts, each with its own init (when
/// `init` gives one) and segment URIs built from the part's query.
fn playlist_parts<'a>(
    item: &HlsItem,
    qs: &str,
    init: impl Fn(&str) -> Option<String>,
    segment: impl Fn(&str, u32) -> String + Clone + 'a,
) -> Vec<PlaylistPart<'a>> {
    item.parts
        .iter()
        .map(|part| {
            let qs = part_qs(qs, part);
            let segment = segment.clone();
            PlaylistPart {
                duration_secs: part.duration_seconds,
                frame_rate_mille: part.frame_rate_mille,
                init_uri: init(&qs),
                segment_uri: Box::new(move |seg| segment(&qs, seg)),
            }
        })
        .collect()
}

async fn load_hls_item(
    state: &AppState,
    req: &HttpRequest,
    user: &pharos_core::User,
    id_str: &str,
) -> Result<HlsItem, actix_web::Error> {
    let id: u64 = pharos_jellyfin_api::dto::parse_item_id(id_str)
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    crate::api::jellyfin::require_item_access(state, user, id, "hls").await?;
    let stored = pharos_core::MediaStore::get(&state.stores, id)
        .await
        .map_err(|e| match e {
            pharos_core::DomainError::NotFound(_) => error::ErrorNotFound("not found"),
            other => error::ErrorInternalServerError(other.to_string()),
        })?;
    let requested = super::media_source::requested_id(req.query_string());
    let mut parts = match super::media_source::classify(&stored, requested.as_deref()).0 {
        super::media_source::Requested::Absent | super::media_source::Requested::Primary => {
            hls_parts(&stored)
        }
        _ => Vec::new(),
    };
    for part in &mut parts {
        part.burn_timing = burn_timing(
            state,
            &part_item(&stored, &part.edition),
            req.query_string(),
        )
        .await;
    }
    let item = super::media_source::select(
        super::media_source::Route::Hls,
        stored,
        requested.as_deref(),
    );
    // Prefer the probe persisted at scan time. Fall back to live
    // ffprobe only when the row predates the probe-metadata migration
    // so the hot path stays subprocess-free.
    let duration_seconds = match item.probe.duration_ms {
        Some(ms) => ms as f64 / 1000.0,
        None => {
            // 008 — never reachable for a URL-backed item, and deliberately not
            // made so. The resolver REFUSES to ingest one without a duration
            // precisely so this fallback stays a local-file concern: turning it
            // into a network probe would put an unbounded upstream call inside
            // the libav worker pool, where one dead URL parks a worker for
            // every other title. A remote row arriving here is a bug in
            // whatever wrote it, and says so.
            if item.origin().is_remote() {
                return Err(error::ErrorInternalServerError(
                    "a URL-backed item was catalogued without a duration;                      re-add it rather than probing the source on the playback path",
                ));
            }
            let prober = FfmpegProber::new();
            let info = prober
                .probe(&item.path)
                .await
                .map_err(|e| error::ErrorInternalServerError(format!("probe: {e}")))?;
            info.duration_ms()
                .map(|ms| ms as f64 / 1000.0)
                .unwrap_or(0.0)
        }
    };
    let burn_timing = burn_timing(state, &item, req.query_string()).await;
    Ok(HlsItem {
        media_id: id,
        duration_seconds,
        width: item.probe.width,
        height: item.probe.height,
        source_bitrate_bps: item.probe.bitrate_bps,
        video_codec: item.probe.video_codec.clone(),
        video_profile: item.probe.video_profile.clone(),
        video_level: item.probe.video_level,
        audio_codec: item.probe.audio_codec.clone(),
        frame_rate_mille: item.probe.frame_rate_mille,
        kind: item.kind,
        path: item.path.clone(),
        edition: item.edition.clone(),
        parts,
        burn_timing,
    })
}

/// Pick the bitrate we cap the encoder at. Clamp source bitrate into a
/// sane window — we never spend > 8 Mbps on a transcode (modest CPU
/// budget) and never less than 500 kbps so low-bitrate sources still
/// look watchable post-transcode.
const HLS_MIN_BITRATE_BPS: u64 = 500_000;
// The ceiling honours the client's negotiated MaxStreamingBitrate up to a
// bound the CPU-only box can actually ENCODE in realtime.
//
// B50 raised this 8M→40M to end VP9 graininess — but 40M is unencodable in
// realtime by the software VP9 encoder: a 1080p segment took 32s (vs the 6s
// budget), freezing playback (Show AI VP9, 2026-07-14). The B50 benchmark
// used synthetic noise, which encodes far faster than real film detail.
// B52 caps at 12M: a real improvement over the old 8M (measured grain win),
// still within the ~1.5-2x realtime margin observed for 1080p VP9 on this
// box, and `effective_video_bitrate` bounds it by the SOURCE bitrate so a
// low-bitrate source (most content) is never wastefully over-encoded.
// x264/VAAPI could sustain more, but one ceiling keeps the negotiation
// simple and VP9 (desktop-Linux Firefox, B43) is the realtime-tightest path.
const HLS_MAX_BITRATE_BPS: u64 = 12_000_000;

fn target_video_bitrate(source: Option<u64>) -> u64 {
    source
        .unwrap_or(HLS_MAX_BITRATE_BPS)
        .clamp(HLS_MIN_BITRATE_BPS, HLS_MAX_BITRATE_BPS)
}

/// B50 — the video bitrate a transcoded segment actually targets. Honours
/// the client's negotiated cap (its quality-picker choice), but never
/// exceeds the SOURCE bitrate (re-encoding above source wastes CPU +
/// bandwidth for zero quality gain — and VP9/x264 are at least as efficient
/// as the source codec, so they need no more than it) nor the HLS ceiling.
/// `None` cap → the source-derived target; `None` source → the cap/ceiling.
fn effective_video_bitrate(negotiated_cap: Option<u64>, source: Option<u64>) -> u64 {
    let want = negotiated_cap
        .unwrap_or(HLS_MAX_BITRATE_BPS)
        .min(HLS_MAX_BITRATE_BPS);
    let bounded = match source {
        Some(src) => want.min(src),
        None => want,
    };
    bounded.clamp(HLS_MIN_BITRATE_BPS, HLS_MAX_BITRATE_BPS)
}

/// Min of two optional caps treating `None` as "no constraint". Used to fold
/// the live-session cap together with a URL-carried `VideoBitrate` ceiling.
fn min_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (some, None) | (None, some) => some,
    }
}

/// Set the downscale target on a re-encoded segment (spec 035). See
/// [`super::output_size::plan_output_size`] for what `bitrate_capped` means.
fn apply_output_size(
    opts: &mut SegmentOpts,
    probe: &pharos_core::MediaProbe,
    limits: pharos_transcode::SizeLimits,
    bitrate_capped: bool,
) {
    let planned = if opts.video.is_some() {
        super::output_size::plan_output_size(
            probe,
            opts.stereo_output,
            limits,
            opts.video_bitrate_bps,
            bitrate_capped,
        )
    } else {
        None
    };
    opts.output_size = planned.map(|(size, _)| size);
    opts.output_scale_reason = planned.map(|(_, reason)| reason);
}

/// The size bounds and the `bitrate_capped` flag a `main`-rung or variant
/// segment is planned with. ONE function for [`serve_segment`] and the
/// cold-start prewarm: a prewarm that plans differently keys segments the
/// client never asks for (V92).
fn output_size_bounds(
    requested: pharos_transcode::SizeLimits,
    session_cap: Option<u64>,
    url_cap: Option<u64>,
    rung_height: Option<u32>,
) -> (pharos_transcode::SizeLimits, bool) {
    let capped = session_cap.is_some() || url_cap.is_some();
    match rung_height {
        Some(h) => (requested.capped_height(h), true),
        None => (requested, capped),
    }
}

/// A CMAF ladder rung also bounds the frame by its own height, and its
/// bitrate is a client-visible cap. Re-plans after the rung bitrate is set.
fn apply_rung_output_size(
    opts: &mut SegmentOpts,
    probe: &pharos_core::MediaProbe,
    qs: &str,
    rung: Option<Variant>,
) {
    if let Some(r) = rung {
        let limits = super::output_size::qs_size_limits(qs).capped_height(r.height());
        apply_output_size(opts, probe, limits, true);
    }
}

/// Fix (Lace incident): parse a `VideoBitrate=` ceiling from a request query
/// string. PlaybackInfo bakes it into the transcode URL for remote clients and
/// `playback_qs` rides it master → variant → segment, so the cap survives a
/// GC'd session and reaches the remux re-encode paths (which carry no cap in
/// the registered Decision). `0` / unparseable → `None`.
fn qs_video_bitrate_cap(qs: &str) -> Option<u64> {
    super::ci_query::values(qs, "VideoBitrate")
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
}

/// `abr=1`: the client adapts quality itself (the Rust engine), so the browser
/// master lists the H.264 fMP4 ladder instead of the single source rung.
fn qs_abr(qs: &str) -> bool {
    qs.split('&')
        .filter_map(|kv| kv.split_once('='))
        .any(|(k, v)| k.eq_ignore_ascii_case("abr") && v == "1")
}

/// The single video codec a master playlist may advertise. A master carries
/// EXACTLY ONE of these. The h264 rungs mux their audio into the mpegts
/// segments; the vp9 rung demuxes audio into a `DEFAULT=YES`
/// `EXT-X-MEDIA:TYPE=AUDIO` group. Mixing the two audio models in one master is
/// invalid: hls.js attaches the vp9 Opus group to the muxed h264 variant (which
/// already carries AAC), the two audio sources never align, the video buffer
/// starves, and the browser buffers forever (`bufferFullError`). Holding ONE
/// `MasterVideo` — never a `Vec` of codecs — makes that mixed master
/// structurally unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MasterVideo {
    H264,
    Vp9,
}

/// Select the master's single video codec from the `renditions` CSV. PlaybackInfo
/// already learned which codecs this client decodes and negotiation ranked them
/// best-first, so the FIRST recognised token is always a codec the client can
/// decode (h264 for every real browser; a genuinely h264-incapable client ranks
/// vp9 first). Absent / empty → h264: the always-decodable, hardware-encoded
/// default, and the codec a native single-rung client expects.
fn select_master_video(qs: &str) -> MasterVideo {
    for kv in qs.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if k.eq_ignore_ascii_case("renditions") {
                for tok in v.split(',').map(|s| s.trim().to_ascii_lowercase()) {
                    match tok.as_str() {
                        "h264" | "avc" | "avc1" => return MasterVideo::H264,
                        "vp9" | "vp09" => return MasterVideo::Vp9,
                        _ => {}
                    }
                }
            }
        }
    }
    MasterVideo::H264
}

/// What the master advertises for the client's size bounds (spec 035): the
/// frame the `main` rendition is ACTUALLY encoded at, and the bounds the ladder
/// rungs are held to.
#[derive(Clone, Copy)]
struct MasterSize {
    /// `None` when the source size is unknown.
    main: Option<(u32, u32)>,
    limits: pharos_transcode::SizeLimits,
}

impl MasterSize {
    /// Plans the `main` rendition exactly as the segment route will: the same
    /// bounds and the same `capped` rule ([`output_size_bounds`]). Cosmetic for
    /// a packed-3D source (the master does not know the layout), which is
    /// planned as flat.
    fn of(item: &HlsItem, limits: pharos_transcode::SizeLimits, bitrate_cap: Option<u64>) -> Self {
        let main = item.width.zip(item.height).map(|(w, h)| {
            let probe = pharos_core::MediaProbe {
                width: Some(w),
                height: Some(h),
                ..Default::default()
            };
            let (limits, capped) = output_size_bounds(limits, bitrate_cap, None, None);
            super::output_size::plan_output_size(
                &probe,
                pharos_transcode::StereoOutput::Preserve,
                limits,
                Some(effective_video_bitrate(
                    bitrate_cap,
                    item.source_bitrate_bps,
                )),
                capped,
            )
            .map_or((w, h), |(s, _)| (s.width(), s.height()))
        });
        Self { main, limits }
    }

    fn main_resolution(self) -> String {
        self.main
            .map(|(w, h)| format!(",RESOLUTION={w}x{h}"))
            .unwrap_or_default()
    }

    /// A ladder rung taller (or wider) than the client's bounds would be a
    /// variant the client cannot use; leave it out of the master.
    fn admits(self, rung_w: Option<u32>, rung_h: u32) -> bool {
        self.limits.max_height().is_none_or(|m| rung_h <= m)
            && rung_w
                .zip(self.limits.max_width())
                .is_none_or(|(w, m)| w <= m)
    }
}

/// Append the H.264/mpegts master rungs: the backwards-compat `main` rung + the
/// resolution ladder, all advertising the avc1+aac CODECS the segments carry.
fn push_h264_rungs(
    body: &mut String,
    id: &str,
    qs: &str,
    item: &HlsItem,
    bitrate_cap: Option<u64>,
    size: MasterSize,
) {
    let codecs = hls_output_codecs_string(
        item.video_codec.as_deref(),
        item.video_profile.as_deref(),
        item.video_level,
    );
    let aspect_w = item
        .width
        .zip(item.height)
        .map(|(w, h)| w as f64 / h as f64);
    let baseline_bw = effective_video_bitrate(bitrate_cap, item.source_bitrate_bps) + 128_000;
    let baseline_res = size.main_resolution();
    body.push_str(&format!(
        "#EXT-X-STREAM-INF:BANDWIDTH={baseline_bw},CODECS=\"{codecs}\"{baseline_res}\n\
         /Videos/{id}/main.m3u8?{qs}\n"
    ));
    for v in Variant::ladder_for(item.height, bitrate_cap) {
        let target_h = v.height();
        let target_w = aspect_w.map(|ratio| (ratio * target_h as f64).round() as u32 & !1);
        if !size.admits(target_w, target_h) {
            continue;
        }
        let resolution = match target_w {
            Some(target_w) => format!(",RESOLUTION={target_w}x{target_h}"),
            None => String::new(),
        };
        body.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={bw},CODECS=\"{codecs}\"{resolution}\n\
             /Videos/{id}/variants/{name}.m3u8?{qs}\n",
            bw = v.advertised_bandwidth(),
            name = v.name(),
        ));
    }
}

/// Append the VP9/fMP4 master rung: a continuous-audio `EXT-X-MEDIA` group + one
/// `EXT-X-STREAM-INF` advertising the vp09+opus CODECS, pointing at the fMP4
/// `/vp9` surface. Shared by the standalone `vp9_master` route and the unified
/// master.
fn push_vp9_rungs(body: &mut String, id: &str, qs: &str, item: &HlsItem, size: MasterSize) {
    let bitrate = target_video_bitrate(item.source_bitrate_bps) + 128_000;
    body.push_str(&format!(
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",DEFAULT=YES,\
         AUTOSELECT=YES,URI=\"/videos/{id}/vp9/audio.m3u8?{qs}\"\n"
    ));
    let resolution = size.main_resolution();
    body.push_str(&format!(
        "#EXT-X-STREAM-INF:BANDWIDTH={bitrate},CODECS=\"{VP9_HLS_CODECS}\",AUDIO=\"aud\"{resolution}\n\
         /videos/{id}/vp9/main.m3u8?{qs}\n"
    ));
}

/// A browser (hls.js) client — the only surface that gets the demuxed all-fMP4
/// h264 master. Mirrors the `is_web_client` UA test PlaybackInfo uses when it
/// builds `renditions` (a `Mozilla` token). Native players (Android TV, etc.)
/// fail this and keep the muxed mpegts path, containing the compat blast radius.
fn is_web_client(req: &HttpRequest) -> bool {
    req.headers()
        .get(actix_web::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ua| ua.contains("Mozilla"))
}

/// Append the browser-h264 demuxed rung: a video-only h264 fMP4 STREAM-INF bound
/// to the shared demuxed audio group (the SAME `/vp9/audio.m3u8` continuous-Opus
/// rendition the VP9 rung uses — codec-neutral). All-fMP4, so it never mixes
/// muxed + demuxed audio models in one master. The video is audio-free, so its
/// segment cache is shared across audio tracks — a swap re-spins only the cheap
/// audio rendition, not the video.
#[allow(clippy::too_many_arguments)]
fn push_h264_cmaf_rungs(
    body: &mut String,
    id: &str,
    qs: &str,
    item: &HlsItem,
    abr: bool,
    bitrate_cap: Option<u64>,
    size: MasterSize,
    copy: Option<&CopyMain>,
) {
    // Without `abr=1` the source rung ignores the cap, as it always has: the
    // master must stay byte-identical for hls.js (V644).
    let source_cap = if abr { bitrate_cap } else { None };
    let bitrate = effective_video_bitrate(source_cap, item.source_bitrate_bps) + 128_000;
    // Video codec (re-encoded h264) + the audio GROUP's Opus codec.
    let codecs = codecs_string(Some("h264"), None, None, Some("opus"));
    body.push_str(&format!(
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",DEFAULT=YES,\
         AUTOSELECT=YES,URI=\"/videos/{id}/vp9/audio.m3u8?{qs}\"\n"
    ));
    let resolution = size.main_resolution();
    match copy {
        // Spec 041: the source's own packets take the main rung's place.
        Some(c) => body.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={bw},CODECS=\"{cc}\",AUDIO=\"aud\"{resolution}\n\
             /videos/{id}/h264copy/main.m3u8?{qs}&{COPY_TOKEN_PARAM}={token}\n",
            bw = c.bandwidth,
            cc = c.codecs,
            token = c.token,
        )),
        None => body.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={bitrate},CODECS=\"{codecs}\",AUDIO=\"aud\"{resolution}\n\
             /videos/{id}/h264cmaf/main.m3u8?{qs}\n"
        )),
    }
    if !abr {
        return;
    }
    let aspect_w = item
        .width
        .zip(item.height)
        .map(|(w, h)| w as f64 / h as f64);
    for v in Variant::cmaf_ladder(item.height, item.source_bitrate_bps, bitrate_cap) {
        let target_h = v.height();
        let target_w = aspect_w.map(|ratio| (ratio * target_h as f64).round() as u32 & !1);
        if !size.admits(target_w, target_h) {
            continue;
        }
        let resolution = match target_w {
            Some(target_w) => format!(",RESOLUTION={target_w}x{target_h}"),
            None => String::new(),
        };
        body.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={bw},CODECS=\"{codecs}\",AUDIO=\"aud\"{resolution}\n\
             /videos/{id}/h264cmaf/{name}/main.m3u8?{qs}\n",
            bw = v.advertised_bandwidth(),
            name = v.name(),
        ));
    }
}

async fn master_playlist(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    let id = path.into_inner();
    let item = load_hls_item(&state, &req, &user.0, &id).await?;
    let qs = playback_qs(&req);
    // Fold the live-session cap together with any URL-carried `VideoBitrate`
    // ceiling (Lace incident) so both the ladder filter AND the advertised
    // `main` bandwidth reflect a remote client's connection ceiling.
    let bitrate_cap = min_opt(
        extract_session_bitrate_cap(&state, &req).await,
        qs_video_bitrate_cap(req.query_string()),
    );

    // The single OUTPUT video codec to advertise. A master may carry exactly one
    // (see `MasterVideo`): the h264 rungs mux audio into mpegts while the vp9
    // rung demuxes it into a DEFAULT audio group, and mixing those two audio
    // models in one master wedges hls.js (the Opus group binds to the muxed h264
    // variant → endless buffering). PlaybackInfo already knows which codecs the client
    // decodes and ranks them best-first, so the first `renditions` token is one
    // the client can play; absent → h264 (backwards compat, audio-only, native).
    let video = select_master_video(req.query_string());
    let is_audio = matches!(item.kind, pharos_core::MediaKind::Audio);
    // A BROWSER h264 client gets the demuxed all-fMP4 master (video-only h264
    // fMP4 + the shared audio group) so an audio-track switch reuses cached
    // video instead of cold-re-transcoding it. Proven on the GPU (NVENC h264
    // fMP4 emits valid segments; the video cache is audio-independent). Native /
    // non-browser h264 keeps the muxed mpegts path unchanged.
    let demuxed_h264 = !is_audio && video == MasterVideo::H264 && is_web_client(&req);
    // fMP4 media segments (the VP9 rung OR the demuxed-h264 rung) require HLS v7.
    let has_fmp4 = !is_audio && (video == MasterVideo::Vp9 || demuxed_h264);

    let mut body = String::new();
    // fMP4 (VP9) media segments require HLS v7; an mpegts-only master stays v3.
    if has_fmp4 {
        body.push_str("#EXTM3U\n#EXT-X-VERSION:7\n");
    } else {
        body.push_str("#EXTM3U\n#EXT-X-VERSION:3\n");
    }
    // P18 — Safari refuses to seek on a master playlist without this
    // tag. Asserting independent segments is true for h264/hevc HLS
    // (each segment starts on an IDR / SPS boundary) AND for the VP9 fMP4
    // segments (each an independent frame-boundary transcode).
    body.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");

    // Text subtitles are delivered as an External rendition via PlaybackInfo
    // (jellyfin-web renders them — SubtitlesOctopus for ASS / cue JSON). We do
    // NOT advertise an in-manifest EXT-X-MEDIA:TYPE=SUBTITLES rendition: hls.js
    // would render it as a second, WebVTT-flattened copy on top of the External
    // one ("subtitle shown twice"). Image subs still burn into the transcode.

    if is_audio {
        // P3 — audio-only HLS: no RESOLUTION token, audio CODECS only.
        let audio_codec_token = item
            .audio_codec
            .as_deref()
            .map(audio_codec_token)
            .unwrap_or_else(|| "mp4a.40.2".to_string());
        // Baseline (legacy `main` variant) — single-rung audio.
        let baseline_bw = target_video_bitrate(item.source_bitrate_bps) + 128_000;
        body.push_str(&format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={baseline_bw},CODECS=\"{audio_codec_token}\"\n\
             /Videos/{id}/main.m3u8?{qs}\n"
        ));
        for av in AudioVariant::ladder_for(item.source_bitrate_bps, bitrate_cap) {
            body.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH={bw},CODECS=\"mp4a.40.2\"\n\
                 /Videos/{id}/variants/{name}.m3u8?{qs}\n",
                bw = av.audio_bitrate_bps(),
                name = av.name(),
            ));
        }
        return Ok(HttpResponse::Ok()
            .content_type("application/vnd.apple.mpegurl")
            .insert_header(playlist_cache_control(true))
            .body(body));
    }

    // Exactly one codec's rungs — never both. The h264 family shares one muxed
    // audio model across its ladder; the vp9 rung owns its demuxed audio group.
    let size = MasterSize::of(
        &item,
        super::output_size::qs_size_limits(req.query_string()),
        bitrate_cap,
    );
    let copy = match video {
        MasterVideo::H264 => {
            copy_main_for(&state, &req, &user.0, &item, demuxed_h264, bitrate_cap).await
        }
        MasterVideo::Vp9 => None,
    };
    match video {
        MasterVideo::H264 if demuxed_h264 => push_h264_cmaf_rungs(
            &mut body,
            &id,
            &qs,
            &item,
            qs_abr(req.query_string()),
            bitrate_cap,
            size,
            copy.as_ref(),
        ),
        MasterVideo::H264 => push_h264_rungs(&mut body, &id, &qs, &item, bitrate_cap, size),
        MasterVideo::Vp9 => push_vp9_rungs(&mut body, &id, &qs, &item, size),
    }
    Ok(HttpResponse::Ok()
        .content_type("application/vnd.apple.mpegurl")
        .insert_header(playlist_cache_control(true))
        .body(body))
}

/// Cache-Control for HLS playlists. The playlist *body* embeds the
/// caller's bearer token (`api_key=…` on every segment/sub URL), so it
/// is per-user secret and MUST NOT be stored by any shared cache/CDN/
/// proxy — `public` previously let a shared cache serve user A's token
/// to user B (token leak). `no-store` keeps the token out of all caches;
/// playlists are cheap to regenerate per request.
fn playlist_cache_control(_is_master: bool) -> (actix_web::http::header::HeaderName, &'static str) {
    (actix_web::http::header::CACHE_CONTROL, "no-store")
}

/// P18 — query-string-only parser for `StartTimeTicks`, mirroring
/// the stream.rs helper. Pulled out so both modules don't depend on
/// the actix HttpRequest type for a simple ticks lookup.
fn parse_start_time_ticks_qs(qs: &str) -> u64 {
    for kv in qs.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if k.eq_ignore_ascii_case("StartTimeTicks") {
                return v.parse::<u64>().unwrap_or(0);
            }
        }
    }
    0
}

/// Render a human-readable label for a subtitle track. Falls back to
/// `Track {idx}` when neither title nor language is present.
/// Pull the negotiated `max_video_bitrate_bps` from the transcode
/// session if a PlaySessionId is present and the session is alive.
/// Returns `None` when no PSID was supplied OR the session has no
/// bitrate cap recorded.
async fn extract_session_bitrate_cap(state: &AppState, req: &HttpRequest) -> Option<u64> {
    let psid = req
        .query_string()
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| k.eq_ignore_ascii_case("PlaySessionId"))
        .map(|(_, v)| v.to_string())?;
    let session = state
        .transcode_sessions
        .get(PlaySessionId::from(psid))
        .await
        .ok()
        .flatten()?;
    decision_video_cap(&session.decision)
}

/// The video bitrate ceiling a negotiated transcode carries.
fn decision_video_cap(decision: &crate::api::jellyfin::device_profile::Decision) -> Option<u64> {
    use crate::api::jellyfin::device_profile::Decision;
    match decision {
        Decision::Transcode {
            max_video_bitrate_bps,
            ..
        } => *max_video_bitrate_bps,
        _ => None,
    }
}

/// The subtitle streams this play session established must be BURNED for its
/// client, or `None` when no session is on the request (or it has expired).
///
/// `None` and an EMPTY set mean different things and must not be conflated: an
/// empty set is a client that renders every text track itself, while `None` is
/// a client whose capabilities are simply unknown — see
/// [`super::subtitle_burn::decide_segment_burn`], which burns on the latter so
/// an unidentifiable client is never left with no subtitle at all.
async fn session_burn_indices(
    state: &AppState,
    req: &HttpRequest,
) -> Option<std::collections::BTreeSet<u32>> {
    let psid = req
        .query_string()
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| k.eq_ignore_ascii_case("PlaySessionId"))
        .map(|(_, v)| v.to_string())?;
    let session = state
        .transcode_sessions
        .get(PlaySessionId::from(psid))
        .await
        .ok()
        .flatten()?;
    Some(session.burn_subtitle_indices)
}

async fn variant_playlist_main(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    let id = path.into_inner();
    render_variant_playlist(state, user, req, id, "main").await
}

async fn variant_playlist_named(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, String)>,
) -> Result<impl Responder, actix_web::Error> {
    let (id, variant) = path.into_inner();
    if AnyVariant::from_name(&variant).is_none() {
        return Err(error::ErrorNotFound("unknown variant"));
    }
    render_variant_playlist(state, user, req, id, &variant).await
}

async fn render_variant_playlist(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    id: String,
    variant: &str,
) -> Result<impl Responder, actix_web::Error> {
    let item = load_hls_item(&state, &req, &user.0, &id).await?;
    let qs = source_qs(&req, &item.path, item.edition.as_deref());
    let qs = with_burn_timing(qs, item.burn_timing);
    let body = MediaPlaylist {
        version: 3,
        independent_segments: true,
        cache_epoch: cache_epoch_for(&state, item.media_id),
        // mpegts carries its own PAT/PMT; there is no init segment.
        init_uri: None,
        // P18 — resume hint, so a client that embedded `StartTimeTicks` jumps
        // straight there instead of scanning from segment 0.
        start_offset_secs: resume_offset_secs(&req),
        // Lowercase: T31 routes are registered lowercase; emit the canonical
        // form so HLS players don't pay a middleware rewrite per segment.
        segment_uri: &|seg| format!("/videos/{id}/hls1/{variant}/{seg}.ts?{qs}"),
        parts: playlist_parts(
            &item,
            &qs,
            |_| None,
            |qs, seg| format!("/videos/{id}/hls1/{variant}/{seg}.ts?{qs}"),
        ),
    }
    .render(item.duration_seconds, item.frame_rate_mille);
    Ok(HttpResponse::Ok()
        .content_type("application/vnd.apple.mpegurl")
        .insert_header(playlist_cache_control(false))
        .body(body))
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
struct SegmentQuery {
    #[serde(default)]
    play_session_id: Option<String>,
    /// Source-relative audio-stream index. None = ffmpeg default
    /// (first audio stream). When the client switches tracks via the
    /// player's audio dropdown, the URL gains `AudioStreamIndex=N`.
    /// Server-cached segments are keyed per-index so different tracks
    /// don't clobber each other.
    #[serde(default)]
    audio_stream_index: Option<u32>,
    /// Source-relative subtitle-stream index for burn-in. None = no
    /// subtitle overlay. Jellyfin convention emits `-1` for "off" —
    /// the deserializer treats negative values as None.
    #[serde(default, deserialize_with = "deserialize_subtitle_index")]
    subtitle_stream_index: Option<u32>,
}

/// Treat `-1` (Jellyfin's "off" sentinel) as `None`. Anything <0
/// collapses to None; non-negative integers pass through.
fn deserialize_subtitle_index<'de, D>(d: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    let raw: Option<i64> = Option::deserialize(d)?;
    Ok(raw.and_then(|n| if n >= 0 { Some(n as u32) } else { None }))
}

async fn segment_main(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, u32)>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let (id, seg) = path.into_inner();
    serve_segment(state, user, req, id, seg, None, q).await
}

async fn segment_named(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, String, u32)>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let (id, variant, seg) = path.into_inner();
    let av =
        AnyVariant::from_name(&variant).ok_or_else(|| error::ErrorNotFound("unknown variant"))?;
    serve_segment(state, user, req, id, seg, Some(av), q).await
}

async fn serve_segment(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    id: String,
    seg: u32,
    variant: Option<AnyVariant>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let id_num: u64 = pharos_jellyfin_api::dto::parse_item_id(&id)
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    crate::api::jellyfin::require_item_access(&state, &user.0, id_num, "hls").await?;
    // A client is actively pulling segments → tell the background backfill to
    // stand down so its whole-file decodes don't starve live transcoding.
    state.note_playback_activity();
    let item = super::media_source::load(
        &state,
        super::media_source::Route::Hls,
        id_num,
        req.query_string(),
    )
    .await?;

    // W4 — PlaySessionId enforcement. When the client embeds a
    // PlaySessionId in the segment URL (the common path — jellyfin-web
    // and mobile both do) the matching session in the registry must
    // still be alive. A 410 fires when the session has been GC'd or
    // explicitly removed via /Sessions/Playing/Stopped — stops a
    // stale client from draining cached segments minted under an
    // invalidated session. Requests without a PlaySessionId fall
    // through to the conservative-defaults path (legacy clients that
    // hit master.m3u8 cold).
    let session = if let Some(psid) = q.play_session_id.as_deref() {
        match state
            .transcode_sessions
            .get(PlaySessionId::from(psid))
            .await
        {
            Ok(Some(s)) => Some(s),
            Ok(None) => {
                return Err(play_session_gone(GoneRoute::TsSegment, psid, Some(seg)));
            }
            Err(e) => {
                return Err(error::ErrorInternalServerError(format!(
                    "transcode session lookup: {e}"
                )));
            }
        }
    } else {
        None
    };

    // Bounds-check the requested segment against the VOD grid the playlist
    // enumerated (`ceil(duration/6)`). An over-index — a stale playlist, a
    // client bug, or a probe duration that overshoots the real media — must be
    // a clean 404, not a 500 from an empty transcode or an empty-tail segment
    // cached and served forever as a 200. Only bound when the duration is known
    // (the common case); a legacy row without a probed duration keeps the old
    // permissive behaviour rather than risk rejecting a valid segment.
    let mut total_segs = None;
    if let Some(dur_ms) = item.probe.duration_ms {
        let grid =
            super::seek::SegmentGrid::new(dur_ms as f64 / 1000.0, item.probe.frame_rate_mille);
        if grid.checked(seg).is_none() {
            return Err(error::ErrorNotFound("segment index past end of media"));
        }
        total_segs = Some(grid.count());
    }

    // Frame-aligned boundaries keep audio + video locked across independent
    // per-segment transcodes (see `segment_start_secs`).
    let (start_secs, dur_secs) = segment_time_range(seg, item.probe.frame_rate_mille);

    crate::session_start::note_session_start(
        &state.session_starts,
        q.play_session_id.as_deref(),
        id_num,
        seg,
        total_segs,
        start_secs,
        if variant.is_some() { "variant" } else { "main" },
    );
    crate::session_start::note_segment_serve(
        &state.segment_refetches,
        q.play_session_id.as_deref(),
        id_num,
        seg,
        if variant.is_some() { "variant" } else { "main" },
    );

    // P2 — pull negotiated bitrate cap from the live session (if any)
    // so we can clamp the variant override below.
    let session_cap = session.as_ref().and_then(|s| match &s.decision {
        crate::api::jellyfin::device_profile::Decision::Transcode {
            max_video_bitrate_bps,
            ..
        } => *max_video_bitrate_bps,
        _ => None,
    });

    let mut opts = build_segment_opts(
        session,
        &item,
        seg,
        q.audio_stream_index,
        q.subtitle_stream_index,
    );
    if let Some(so) = qs_stereo_output(req.query_string()) {
        opts.stereo_output = so;
    }
    // W3 — variant overrides the video-bitrate cap negotiated by
    // PlaybackInfo. P2 — clamp the override against the session cap so
    // a 4 Mbps 1080p rung never outruns a 1 Mbps mobile profile.
    // P3 — audio variants override the audio cap, skip video.
    if let Some(v) = variant {
        match v {
            AnyVariant::Video(vv) => {
                let target = match session_cap {
                    Some(cap) => vv.video_bitrate_bps().min(cap),
                    None => vv.video_bitrate_bps(),
                };
                opts.video_bitrate_bps = Some(target);
            }
            AnyVariant::Audio(av) => {
                // An audio-only rung still copies from the continuous encode;
                // only its bitrate differs, and that is part of that encode's
                // key.
                opts.audio = AudioDelivery::Muxed(ContinuousAudio {
                    codec: opts.audio_codec().unwrap_or(SegmentAudio::Aac),
                    bitrate_bps: Some(av.audio_bitrate_bps()),
                });
                opts.video = None;
                opts.video_bitrate_bps = None;
                // Drop subtitle burn-in: makes no sense in an audio-
                // only stream. The INTENT goes too — unlike the burn gate
                // below, this is not a quiet stretch of a burning rendition,
                // it is a rendition with no video to burn into (B200).
                opts.burn_subtitle_stream_index = None;
                opts.burn_intent = false;
            }
        }
    }
    // Fix (Lace incident): apply the URL-carried `VideoBitrate` ceiling as a
    // hard min over whatever the session / variant / no-session fallback chose.
    // Monotone (only ever lowers), so it caps the `main` rendition on a GC'd
    // session and the remux re-encode paths — which carry no cap in the
    // registered Decision — without disturbing the normal session-cap flow.
    if let (Some(cap), Some(cur)) = (
        qs_video_bitrate_cap(req.query_string()),
        opts.video_bitrate_bps,
    ) {
        opts.video_bitrate_bps = Some(cur.min(cap).clamp(HLS_MIN_BITRATE_BPS, HLS_MAX_BITRATE_BPS));
    }
    // Spec 035 — downscale to the client's MaxWidth/MaxHeight, to the ladder
    // rung's own height, and to the rung the capped bitrate can carry. After
    // every bitrate decision above: the bitrate picks the rung.
    {
        let (limits, capped) = output_size_bounds(
            super::output_size::qs_size_limits(req.query_string()),
            session_cap,
            qs_video_bitrate_cap(req.query_string()),
            match variant {
                Some(AnyVariant::Video(vv)) => Some(vv.height()),
                _ => None,
            },
        );
        apply_output_size(&mut opts, &item.probe, limits, capped);
    }

    // B51 — the client's ACTUAL subtitle pick (codec-relative, pre-gate), so
    // the prefetch caches the exact variant the client will request for
    // upcoming segments (not this segment's gated value).
    let wanted_burn = opts.burn_subtitle_stream_index;
    // B46 — strip the burn for segments the subtitle track provably leaves
    // empty. MUST run before the T87 hint, the ETag, the prefetch AND the
    // cache read: all of them key on the (post-gating) burn index.
    gate_image_sub_burn(&state, &item, &mut opts, start_secs, dur_secs).await;
    // Burn a TEXT/ASS sub from the small cached `.ass` sidecar + fontsdir, not
    // the whole source per segment. Resolved paths propagate into the prefetch
    // clones below.
    // Counted once the segment is answered, never for an init, a prewarm or
    // a segment that failed (`record_burn`).
    let burn_outcome = resolve_text_burn_assets(&state, &item, &mut opts).await;

    // T87 — remember this play session's exact variant for SyncPlay seek
    // prewarming (same as the VP9 path).
    if let Some(psid) = q.play_session_id.as_deref() {
        state.note_segment_opts(psid, id_num, item.edition.as_deref(), &opts);
    }
    // P18 — stable ETag derived from cache key inputs. Same
    // `(media_id, seg, audio_idx, sub_idx, bitrate)` tuple drives the
    // disk cache, so the ETag implicitly invalidates whenever the
    // cached bytes would.
    // 008 — resolve the locator ONCE, before anything derives from it. The
    // ETag, the disk cache key and the ffmpeg input must all come from the same
    // value: derive the ETag from the synthetic path and the bytes from a
    // resolved URL, and a re-resolution would serve the previous resolution's
    // segments under an unchanged ETag, held `immutable` for a year (V132).
    let source = transcode_source(&state, &item.path, opts.video.is_some()).await?;
    let etag = segment_etag(
        id_num,
        seg,
        opts.audio_source_stream_index,
        opts.burn_subtitle_stream_index,
        &opts,
        &source,
        item.edition.as_deref(),
    );

    // No 304 before the cache is read: an entity tag is only meaningful against
    // the CURRENT representation, which is known after the read
    // (`not_modified_for_current`, B1539).

    // T42: when an HLS cache is wired, route through it. Otherwise
    // fall back to live transcoding (every request spawns ffmpeg).
    if let Some(cache) = state.hls.as_ref() {
        // Warm the next few segments so a fast / >1x client doesn't stall on
        // on-demand transcode (spawned before this segment's own read so they
        // pipeline across the CPU pool).
        spawn_segment_prefetch(
            &state,
            &item,
            seg,
            &opts,
            wanted_burn,
            q.play_session_id.as_deref(),
        )
        .await;
        let stream = q
            .play_session_id
            .as_deref()
            .map(StreamKey::of)
            .unwrap_or(StreamKey::NONE);
        let waited = std::time::Instant::now();
        let (bytes, served, kind) = cache
            .segment_bytes_keyed_served(
                id_num,
                seg,
                opts.audio_source_stream_index,
                opts.burn_subtitle_stream_index,
                &source,
                item.edition.as_deref(),
                &opts,
                JobClass::Interactive,
                stream,
                PlayheadSeed::Observes,
            )
            .await
            .map_err(|e| segment_cache_error(e, share_of(&item.path)))?;
        crate::media_telemetry::note_segment_served(&req, seg, served, waited.elapsed());
        // `If-None-Match: *` is answered here, once the cache has said what it
        // holds (RFC 9110 §13.1.2): only a current Real representation matches.
        let inm = req
            .headers()
            .get(actix_web::http::header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok());
        let kind = pin_to_burn_timing(kind, burn_timing_agrees(&req, item.id, seg, &opts));
        record_burn(burn_outcome);
        if let Some(not_modified) = not_modified_for_current(inm, &etag, kind) {
            return Ok(not_modified);
        }
        return Ok(segment_ok_response(
            opts.container.content_type(),
            &etag,
            kind,
            bytes,
        ));
    }

    // Uncached live path. Prefer the load-balancing scheduler (spreads
    // across every GPU + CPU, crash-isolated worker) when available;
    // fall back to a direct inline ffmpeg otherwise.
    //
    // A MUXED segment copies its audio from the title's continuous encode, and
    // producing that encode is the segment cache's job — this path has no cache
    // by definition. So it cannot serve one, and says so. Silently lowering
    // anyway is what shipped video-only segments to Google TV; an explicit 500
    // naming the reason is the honest answer for a configuration that cannot
    // satisfy the request.
    let resolved = opts.clone().resolve_with(|_| {
        Err(error::ErrorInternalServerError(
            "muxed-audio segment needs the continuous audio encode, which only \
             the HLS cache produces; configure a cache directory to serve this rung",
        ))
    })?;
    if let Some(sched) = state.transcode_scheduler.as_ref() {
        match sched
            .submit_live(source.clone(), resolved.to_transcode_options())
            .await
        {
            Ok(stream) => {
                record_burn(burn_outcome);
                return Ok(live_segment_builder(opts.container.content_type()).streaming(stream));
            }
            Err(e) => {
                // Busy / worker error — fall through to inline ffmpeg so
                // the request still succeeds.
                tracing::warn!(error = %e, "scheduler live transcode failed; inline fallback");
            }
        }
    }

    let transcoder = FfmpegTranscoder::new();
    let stream = transcoder
        .transcode(&source, &resolved.to_transcode_options())
        .await
        .map_err(|e| error::ErrorInternalServerError(format!("transcode: {e}")))?;
    record_burn(burn_outcome);
    Ok(live_segment_builder(opts.container.content_type()).streaming(stream.into_stream()))
}

/// The response head for a segment transcoded live, with no cache behind it.
/// Never retained, so no ETag and `no-store` (B1539).
fn live_segment_builder(content_type: &str) -> actix_web::HttpResponseBuilder {
    let mut ok = HttpResponse::Ok();
    ok.content_type(content_type).insert_header((
        actix_web::http::header::CACHE_CONTROL,
        segment_cache_control(SegmentKind::Transient),
    ));
    ok
}

/// The ETag a confirmed-real segment is served under: the key's ETag with a
/// `-real` marker. The marker scopes the validator to the kind, so an ETag
/// from before kinds existed (which was handed out for fillers too) never
/// matches and cannot buy a 304 (B1539).
fn real_segment_etag(key_etag: &str) -> String {
    match key_etag.strip_suffix('"') {
        Some(head) => format!("{head}-real\""),
        None => format!("{key_etag}-real"),
    }
}

/// The opaque tags (quotes included, any `W/` prefix dropped) of an
/// `If-None-Match` entity-tag list, split only on commas OUTSIDE quoted tags
/// (RFC 9110 §8.8.3). Parsing stops at the first malformed element. `*` is not
/// a tag and yields none.
fn opaque_tags(list: &str) -> Vec<&str> {
    let mut tags = Vec::new();
    let mut rest = list.trim_start();
    while !rest.is_empty() {
        let tag_start = rest.strip_prefix("W/").unwrap_or(rest);
        let Some(inner) = tag_start.strip_prefix('"') else {
            break;
        };
        let Some(end) = inner.find('"') else {
            break;
        };
        tags.push(&tag_start[..end + 2]);
        rest = tag_start[end + 2..].trim_start();
        match rest.strip_prefix(',') {
            Some(next) => rest = next.trim_start(),
            None => break,
        }
    }
    tags
}

/// Whether an `If-None-Match` names the Real-form ETag of this segment key,
/// by weak comparison (RFC 9110 §8.8.3.2: opaque tags compared, `W/` ignored).
///
/// `*` is not a tag and never matches here; it is answered against the current
/// representation by [`not_modified_for_current`].
fn if_none_match_is_real(inm: &str, key_etag: &str) -> bool {
    let real = real_segment_etag(key_etag);
    let real = real.strip_prefix("W/").unwrap_or(&real);
    opaque_tags(inm).contains(&real)
}

/// The 304 for a request whose `If-None-Match` is satisfied by the
/// representation the cache has just returned, if any (RFC 9110 §13.1.2).
/// Called after the cache read, against the current representation only:
/// - `*` matches any current representation, of any kind, and the 304 carries
///   the same headers its 200 would (no ETag, and `no-store` for a filler,
///   unconfirmed or unretained one).
/// - A tag list matches only the Real-form ETag, which only a `Real` (retained,
///   confirmed) representation has.
fn not_modified_for_current(
    inm: Option<&str>,
    key_etag: &str,
    kind: SegmentKind,
) -> Option<HttpResponse> {
    let inm = inm?;
    let star = inm.trim() == "*";
    let tagged = kind == SegmentKind::Real && if_none_match_is_real(inm, key_etag);
    if !star && !tagged {
        return None;
    }
    let mut nm = HttpResponse::NotModified();
    nm.insert_header((
        actix_web::http::header::CACHE_CONTROL,
        segment_cache_control(kind),
    ));
    if kind == SegmentKind::Real {
        nm.insert_header((
            actix_web::http::header::ETAG,
            real_segment_etag(key_etag).as_str(),
        ));
    }
    Some(nm.finish())
}

/// The 200 answer for a cached segment. Only a `Real` segment, retained at its
/// keyed path, carries an ETag: the ETag comes from the segment's key, not its
/// bytes, so one sent with a filler, an unconfirmed or an unretained
/// (`Transient`) segment would keep matching after the cache re-encoded the key
/// (B1539).
fn segment_ok_response(
    content_type: &str,
    key_etag: &str,
    kind: SegmentKind,
    bytes: Vec<u8>,
) -> HttpResponse {
    let mut ok = HttpResponse::Ok();
    ok.content_type(content_type).insert_header((
        actix_web::http::header::CACHE_CONTROL,
        segment_cache_control(kind),
    ));
    if kind == SegmentKind::Real {
        ok.insert_header((
            actix_web::http::header::ETAG,
            real_segment_etag(key_etag).as_str(),
        ));
    }
    ok.body(bytes)
}

/// Whether a segment's URL names the subtitle timing its burn drew (spec 040
/// FR-035, V1568). A playlist stamps `bt=<stamp>` from the correction served
/// when it was built, and the segment handler looks the correction up again,
/// so a retime between the two (or a burn that could not draw the correction)
/// leaves the URL and the pixels disagreeing. Such bytes must not be held
/// `immutable` under that URL. Only a text burn draws timing; any other
/// segment agrees whatever its URL says. A disagreement counts in
/// `pharos_subtitle_timing_stale_request_total{route="burn"}` and logs both
/// stamps.
fn burn_timing_agrees(req: &HttpRequest, media_id: u64, seg: u32, opts: &SegmentOpts) -> bool {
    if opts.burn_subtitle_stream_index.is_none() || !opts.burn_subtitle_is_text {
        return true;
    }
    let requested = req.query_string().split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == "bt")
            .then(|| u64::from_str_radix(v, 16).ok())
            .flatten()
    });
    if requested == opts.burn_subtitle_timing {
        return true;
    }
    metrics::counter!(
        "pharos_subtitle_timing_stale_request_total",
        "route" => crate::subtitle_correction::BURN_ROUTE,
    )
    .increment(1);
    tracing::info!(
        media.id = media_id,
        seg,
        requested = requested.map(|t| format!("{t:016x}")).unwrap_or_default(),
        drawn = opts
            .burn_subtitle_timing
            .map(|t| format!("{t:016x}"))
            .unwrap_or_default(),
        "burned segment timing differs from its URL, served no-store"
    );
    false
}

/// Counts a text burn's correction decision in
/// `pharos_subtitle_correction_total{route="burn"}` (spec 040 FR-035), once
/// a media segment drawn with it is answered: a segment that failed is not a
/// delivery, and inits and prewarms draw nothing a viewer sees.
fn record_burn(outcome: Option<crate::subtitle_correction::Outcome>) {
    if let Some(outcome) = outcome {
        crate::subtitle_correction::record(outcome, crate::subtitle_correction::BURN_ROUTE);
    }
}

/// A segment whose URL disagrees with its burned timing
/// ([`burn_timing_agrees`]) is answered like an unretained one: `no-store`
/// and no ETag, so no client keeps those bytes under that URL.
fn pin_to_burn_timing(kind: SegmentKind, agrees: bool) -> SegmentKind {
    match kind {
        SegmentKind::Real if !agrees => SegmentKind::Transient,
        other => other,
    }
}

/// `Cache-Control` for a media segment body (B1539/V1540).
///
/// - `Real`: immutable for a year; the bytes never change for this ETag.
/// - `Filler`: `no-store`. The cache re-encodes it from the source once it is
///   older than `FILLER_RETRY_AFTER_SECS`, and a client holding it `immutable`
///   for a year would keep the black bytes after the server had healed.
/// - `Transient`: `no-store`. The bytes were served without being retained at
///   the keyed path (an uncached serve, or a live transcode), so nothing the
///   cache holds describes them.
/// - `Unconfirmed`: `no-store`. The cache could not confirm what these bytes
///   are: the segment predates provenance records, or the reader lost a race
///   with a retirement that moved the record. It may be a filler, so a client
///   must not keep it at all; a heuristic or short freshness window would
///   still let an unconfirmed filler outlive the cache's own retry.
fn segment_cache_control(kind: SegmentKind) -> &'static str {
    match kind {
        SegmentKind::Real => "private, max-age=31536000, immutable",
        SegmentKind::Filler => "no-store",
        SegmentKind::Unconfirmed => "no-store",
        SegmentKind::Transient => "no-store",
    }
}

/// The HTTP answer for a segment the cache could not produce.
///
/// A source that could not be OPENED is the same 404 DirectPlay gives for the
/// same condition (`stream::source_unreadable`): the catalogue knows the item,
/// the storage does not have it right now. Everything else is the 500 it
/// always was. Splitting them matters during a storage incident — on
/// 2026-09-04 every one of a viewer's init retries was a 500 that read as an
/// encoder fault (B218).
/// The HTTP answer for an audio-rendition file the cache could not read: a
/// session that could not open its source is answered as a segment would be
/// ([`segment_cache_error`], B1532), anything else is the 404 it always was,
/// carrying the cache's give-up reason.
fn audio_read_error(
    e: pharos_cache::hls_cache::HlsCacheError,
    share: Option<&crate::media_share::MediaShare>,
) -> actix_web::Error {
    match e {
        e @ pharos_cache::hls_cache::HlsCacheError::SourceUnreadable { .. } => {
            segment_cache_error(e, share)
        }
        other => error::ErrorNotFound(other.to_string()),
    }
}

/// The media share an item's bytes come off, or `None` for a URL-backed
/// source ffmpeg reads over the network.
fn share_of(item_path: &std::path::Path) -> Option<&'static crate::media_share::MediaShare> {
    pharos_core::Origin::classify(item_path)
        .remote()
        .is_none()
        .then(crate::media_share::MediaShare::global)
}

/// At most this many up-front source stats run at once; a share that stops
/// answering after the last check strands each one on a blocked thread.
const ABSENT_STATS_MAX: usize = 4;

/// Up-front source stats running now, stuck ones included.
static ABSENT_STATS_IN_FLIGHT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Whether `stat` says `path` is not there, deciding within `timeout` on a
/// thread of its own, at most [`ABSENT_STATS_MAX`] at once. A stat that is
/// slow, refused a thread, or fails is not "missing": the request then goes
/// on as it would have without the check.
async fn source_missing_within(
    path: &std::path::Path,
    timeout: std::time::Duration,
    in_flight: &'static std::sync::atomic::AtomicUsize,
    stat: impl FnOnce(&std::path::Path) -> std::io::Result<bool> + Send + 'static,
) -> bool {
    use std::sync::atomic::Ordering;
    if in_flight.fetch_add(1, Ordering::AcqRel) >= ABSENT_STATS_MAX {
        in_flight.fetch_sub(1, Ordering::AcqRel);
        tracing::warn!("hls: too many source checks stuck on an absent share; skipping this one");
        return false;
    }
    let owned = path.to_owned();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("absent-share-stat".to_owned())
        .spawn(move || {
            let result = stat(&owned);
            in_flight.fetch_sub(1, Ordering::AcqRel);
            drop(tx.send(result));
        });
    if let Err(e) = spawned {
        in_flight.fetch_sub(1, Ordering::AcqRel);
        tracing::warn!(error = %e, "hls: could not start a source check on an absent share");
        return false;
    }
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(Ok(exists))) => !exists,
        Ok(Ok(Err(e))) => {
            tracing::warn!(error = %e, "hls: could not tell whether the source exists on an absent share");
            false
        }
        Ok(Err(_)) | Err(_) => {
            tracing::warn!(
                timeout_ms = timeout.as_millis() as u64,
                "hls: a source check on an absent share did not return in time"
            );
            false
        }
    }
}

/// The 503 for a local source that is not there while the share is absent
/// (V1538), or `None` when the share is present, the source is URL-backed,
/// or the file exists. Stats the file only while the share is absent.
async fn refuse_missing_on_absent_share(
    share: Option<&crate::media_share::MediaShare>,
    path: &std::path::Path,
) -> Option<actix_web::Error> {
    if !share.is_some_and(crate::media_share::MediaShare::is_absent) {
        return None;
    }
    let missing = source_missing_within(
        path,
        crate::media_share::ROOT_TIMEOUT,
        &ABSENT_STATS_IN_FLIGHT,
        |p| match std::fs::metadata(p) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        },
    )
    .await;
    if !missing {
        return None;
    }
    tracing::warn!(
        reason = "missing",
        share_broken = false,
        share_absent = true,
        error = "the source file is not on the absent share",
        "hls: media source unreadable"
    );
    metrics::counter!("pharos_source_unreadable_total", "reason" => "missing").increment(1);
    Some(error::ErrorServiceUnavailable("media share absent"))
}

fn segment_cache_error(
    e: pharos_cache::hls_cache::HlsCacheError,
    share: Option<&crate::media_share::MediaShare>,
) -> actix_web::Error {
    match e {
        pharos_cache::hls_cache::HlsCacheError::SourceUnreadable { reason, detail } => {
            // A stale handle, lost connection or I/O error opening a file on
            // the share is the share, not the file: 503, and the pod is
            // marked for a fresh mount (B1531). The same error from a
            // URL-backed source is the network's, and says nothing about the
            // mount.
            // A missing file while no media root holds an entry is the
            // share's absence: 503 too, with nothing latched (V1538).
            let share_absent = share.is_some_and(|s| s.explains_missing(reason));
            let share = share.filter(|_| crate::media_share::is_share_reason(reason));
            let share_broken = share.is_some();
            tracing::warn!(
                reason,
                share_broken,
                share_absent,
                error = %detail,
                "hls: media source unreadable"
            );
            if let Some(share) = share {
                share.mark_broken(format!("hls source open ({reason}): {detail}"));
                error::ErrorServiceUnavailable("media share unreadable")
            } else if share_absent {
                error::ErrorServiceUnavailable("media share absent")
            } else {
                error::ErrorNotFound("media source unreadable")
            }
        }
        other => error::ErrorInternalServerError(format!("segment cache: {other}")),
    }
}

/// P18 — stable weak-ETag string for a segment. Encodes every dimension that
/// drives the disk-cache filename so mutating any of them produces a different
/// ETag.
///
/// Takes the SOURCE rather than a pre-computed generation, and derives it with
/// the same function [`segment_bytes_keyed`] uses, so the ETag and the disk key
/// cannot describe different things — which is the failure this helper's
/// argument list already caused once (008, V132).
///
/// [`segment_bytes_keyed`]: pharos_cache::hls_cache::HlsCache::segment_bytes_keyed
///
/// Takes the whole [`SegmentOpts`] rather than a hand-picked argument list: the
/// list drifted from the cache key and dropped the AUDIO codec + bitrate, so
/// the five rungs of an audio-only item's bitrate ladder — which differ in
/// nothing else — all hashed to the same ETag and a client switching rungs got
/// a `304 Not Modified` for bytes at the other bitrate. Reading the fields off
/// one struct means a new byte-affecting option shows up here as a compile-time
/// site to update, not a silent omission.
/// The locator to hand ffmpeg for this item and rendition — 008.
///
/// A local item is its own path. A URL-backed one is resolved fresh (memoised
/// by `ResolverCache`), because the stored `ytdlp://` path is an identity, not
/// a location — deliberately so, since the real locator is signed and rotates.
///
/// `wants_video` picks between an adaptive source's two files. Each HLS
/// rendition is a SINGLE input: the CMAF video rung is video-only (`-an`) and
/// the demuxed audio rung carries no video, so neither needs a second ffmpeg
/// input. A progressive source answers either question with itself.
///
/// Returns the locator, whose CHANGE is what moves the cache generation — see
/// `SourceGen::for_source`. The two must be derived from the same value or a
/// re-resolution would serve the previous resolution's bytes.
async fn transcode_source(
    state: &AppState,
    item_path: &std::path::Path,
    wants_video: bool,
) -> Result<std::path::PathBuf, actix_web::Error> {
    let Some(r) = pharos_core::Origin::classify(item_path).remote() else {
        return Ok(item_path.to_path_buf());
    };
    let Some(resolver) = state.remote.as_ref() else {
        // The row exists but the feature that created it is off. Say which,
        // rather than letting ffmpeg reject a `ytdlp://` path with a protocol
        // error that names nothing an operator can act on.
        return Err(error::ErrorServiceUnavailable(
            "this item is URL-backed and [remote] is not enabled on this server",
        ));
    };
    let media = resolver.locate(&r).await.map_err(|e| {
        tracing::warn!(
            extractor = r.extractor(),
            error = %e,
            "could not resolve a URL-backed source for playback"
        );
        // The resolver's own message carries the site's reason ("video
        // unavailable", "sign in to confirm your age"); a bare class here would
        // be another round of guessing.
        error::ErrorBadGateway(format!("could not resolve source: {e}"))
    })?;
    let upstream = media.input_for(wants_video);

    // Read through the byte-range cache when it is configured. ffmpeg then
    // opens a loopback URL and every segment after the first reads local bytes
    // instead of re-opening a TLS connection to the CDN and re-reading the
    // container index.
    //
    // A cache failure is NOT fatal: fall back to the upstream locator, which is
    // exactly what the pre-cache behaviour was. Refusing to play because an
    // optimisation could not start would trade a slow film for no film.
    if let Some((cache, port)) = state.remote_cache.as_ref() {
        match cache.register(upstream).await {
            Ok(key) => {
                return Ok(std::path::PathBuf::from(pharos_server_local_url(
                    *port, &key,
                )))
            }
            Err(e) => tracing::warn!(
                extractor = r.extractor(),
                error = %e,
                "range cache could not take this source; reading upstream directly",
            ),
        }
    }
    Ok(std::path::PathBuf::from(upstream))
}

use crate::remote::source_cache::local_url as pharos_server_local_url;

fn segment_etag(
    media_id: u64,
    seg: u32,
    audio_idx: Option<u32>,
    sub_idx: Option<u32>,
    opts: &SegmentOpts,
    source: &std::path::Path,
    edition: Option<&str>,
) -> String {
    pharos_cache::hls_cache::SegmentIdentity::new(
        media_id,
        seg,
        audio_idx,
        sub_idx,
        opts,
        pharos_cache::hls_cache::SourceGen::for_read(source, edition),
    )
    .etag()
}

/// Resolve the per-segment [`SegmentOpts`] for this request.
///
/// When the play session was registered by `playback_info` (the
/// common path — jellyfin-web POSTs PlaybackInfo before requesting
/// segments and embeds `PlaySessionId` in every subsequent URL), we
/// honour the negotiator's `Decision::Transcode` — target container,
/// video codec, audio codec, and the negotiated max-video-bitrate
/// cap. Falls back to H264 + AAC + TS with a probe-driven bitrate
/// cap when the session is missing (jellyfin clients that go
/// straight at /master.m3u8 without a PlaySessionId — rare but
/// possible).
/// The SOURCE video codec of `item`, in the form the scheduler's decode gate
/// reads.
///
/// One helper rather than the expression repeated at each `SegmentOpts` site:
/// the whole value of the gate is that it cannot be forgotten on one path, and
/// four hand-copied `and_then`s is exactly how one path ends up with `None` —
/// which reads as "do not offload" and silently costs that rendition its GPU
/// decode with nothing to notice it.
///
/// `None` when the probe never named a video codec, or named one the decode
/// probe has no sample for. Both are honest answers: unproven, so software.
fn source_video_codec(probe: &pharos_core::MediaProbe) -> Option<pharos_transcode::SourceCodec> {
    probe
        .video_codec
        .as_deref()
        .and_then(pharos_transcode::SourceCodec::from_name)
}

/// Whether the source is plain 8-bit SDR, which is what the GPU-resident VAAPI
/// path needs. Unknown fields read as not plain.
fn source_video_kind(
    probe: &pharos_core::MediaProbe,
) -> pharos_transcode::options::SourceVideoKind {
    pharos_transcode::options::SourceVideoKind::classify(
        probe.pixel_format.as_deref(),
        probe.color_transfer.as_deref(),
        probe.width,
        probe.height,
    )
}

/// The (`tonemap`, `source_range`) pairs `source_tonemap` can emit, one per
/// range the probe can report, so a new range cannot miss its series.
pub(crate) fn tonemap_series(
) -> impl Iterator<Item = (pharos_transcode::Tonemap, pharos_core::VideoRangeType)> {
    pharos_core::VideoRangeType::ALL
        .into_iter()
        .map(|r| (pharos_transcode::Tonemap::for_range_type(r), r))
}

/// Whether a transcode of this source maps HDR pixels to SDR (ADR-0070), and
/// the one place that counts the decision (`pharos_transcode_tonemap_total`).
/// Every transcode output is 8-bit SDR, so any HDR source needs it.
pub(crate) fn source_tonemap(probe: &pharos_core::MediaProbe) -> pharos_transcode::Tonemap {
    let range = probe.video_range_type();
    let tonemap = pharos_transcode::Tonemap::for_range_type(range);
    metrics::counter!(
        "pharos_transcode_tonemap_total",
        "tonemap" => tonemap.label(),
        "source_range" => range.label(),
    )
    .increment(1);
    tonemap
}

fn build_segment_opts(
    session: Option<crate::transcode_sessions::TranscodeSession>,
    item: &pharos_core::MediaItem,
    seg: u32,
    audio_stream_index: Option<u32>,
    subtitle_stream_index: Option<u32>,
) -> SegmentOpts {
    // The window comes from the grid and the source frame rate, never from a
    // caller-supplied position: that is what `SegmentWindow`'s private fields
    // enforce, and what keeps a segment's `-ss` on the same boundaries the
    // playlist advertises.
    let window = pharos_core::SegmentWindow::for_segment(
        seg,
        source_frame_rate(item.probe.frame_rate_mille),
        item.probe.duration_ms.map(|ms| ms as f64 / 1000.0),
    );
    let video_3d_format = item.probe.video_3d_format;
    use crate::api::jellyfin::device_profile::Decision;

    // `AudioStreamIndex` / `SubtitleStreamIndex` arrive as ABSOLUTE ffprobe
    // stream indices (jellyfin-web's convention), but the encoder selects by
    // per-CODEC index (`-map 0:a:N`, subtitle-filter `si=N`). Convert via each
    // track's position among its own codec's streams — identical to the VP9
    // path (`vp9_segment_opts`). Passing the absolute index straight through
    // (the previous behaviour) picked the wrong audio/subtitle whenever the
    // wanted stream wasn't the first of its codec — e.g. a file with subtitle
    // streams interleaved before the second audio track. `None` (unknown
    // index) falls back to ffmpeg's default selection rather than mis-mapping.
    let audio_stream_index = audio_stream_index.and_then(|abs| {
        codec_relative_index(item.probe.audio_tracks.iter().map(|t| t.stream_index), abs)
    });
    // Burn either IMAGE subtitles (PGS/VOBSUB — no text rendition can be
    // derived from a bitmap) or a TEXT/ASS subtitle THIS client cannot render
    // itself. The session carries that judgement, resolved from the
    // SubtitleProfiles the client declared at PlaybackInfo; a client merely
    // ASKING for a subtitle index does not make a burn necessary, and honouring
    // the request literally is what put a filter graph on every segment of an
    // all-`subrip` file. `burn_subtitle_is_text` tells the transcoder which
    // ffmpeg filter graph to build.
    let codec = subtitle_stream_index.and_then(|abs| {
        item.probe
            .subtitle_tracks
            .iter()
            .find(|t| t.stream_index == abs)
            .and_then(|t| t.codec.clone())
    });
    let verdict = super::subtitle_burn::decide_segment_burn(
        codec.as_deref(),
        subtitle_stream_index,
        session.as_ref().map(|s| &s.burn_subtitle_indices),
    );
    let mut subtitle_is_text = false;
    let subtitle_stream_index = verdict
        .burns()
        .then(|| {
            subtitle_is_text = codec
                .as_deref()
                .map(|c| pharos_jellyfin_api::dto::is_text_subtitle_codec(Some(c)))
                .unwrap_or(false);
            subtitle_stream_index.and_then(|abs| {
                codec_relative_index(
                    item.probe.subtitle_tracks.iter().map(|t| t.stream_index),
                    abs,
                )
            })
        })
        .flatten();
    if !matches!(verdict, super::subtitle_burn::BurnVerdict::NotRequested) {
        tracing::debug!(
            media.id = item.id,
            subtitle.codec = codec.as_deref().unwrap_or("?"),
            subtitle.verdict = verdict.label(),
            burns = verdict.burns(),
            session_known = session.is_some(),
            "mpegts segment subtitle burn decision"
        );
    }
    metrics::counter!("pharos_subtitle_burn_total", "verdict" => verdict.label()).increment(1);

    if let Some(session) = session {
        match session.decision {
            Decision::Transcode {
                target_container,
                target_video_codec,
                target_audio_codec,
                max_video_bitrate_bps,
            } => {
                // The /hls1/*.ts segment route always serves mpegts H.264 for
                // a video item — pharos has no VP9/AV1 encoder and the segment
                // Content-Type (video/mp2t) + master-playlist codecs assume
                // mpegts H.264. A client profile that nominally asked for e.g.
                // mp4/vp9 is ignored here (hls.js demuxes mpegts regardless);
                // honouring it would emit fMP4/VP9 the .ts surface can't carry.
                let is_video = matches!(
                    item.kind,
                    pharos_core::MediaKind::Movie | pharos_core::MediaKind::Episode
                );
                let container = if is_video {
                    SegmentContainer::Mpegts
                } else {
                    // V30 — the segment surface only carries segment
                    // containers; a nominal mp4/webm profile target lowers
                    // to mpegts (hls.js demuxes it regardless), fmp4 stays.
                    match Container::from_name(&target_container) {
                        Some(Container::Fmp4) => SegmentContainer::Fmp4,
                        _ => SegmentContainer::Mpegts,
                    }
                };
                let video = if is_video {
                    Some(SegmentVideo::H264)
                } else {
                    // V30 — only re-encodable segment codecs; anything else
                    // (including a nominal "copy") lowers to H.264.
                    match target_video_codec
                        .as_deref()
                        .and_then(VideoCodec::from_name)
                    {
                        Some(VideoCodec::Vp9) => Some(SegmentVideo::Vp9),
                        _ => Some(SegmentVideo::H264),
                    }
                };
                let audio = match target_audio_codec
                    .as_deref()
                    .and_then(AudioCodec::from_name)
                {
                    Some(AudioCodec::Opus) => Some(SegmentAudio::Opus),
                    // Aac, or anything the segment surface can't carry
                    // (mp3/flac/vorbis/copy) → AAC re-encode.
                    _ => Some(SegmentAudio::Aac),
                };
                return SegmentOpts {
                    container,
                    video,
                    audio: match audio {
                        Some(codec) => AudioDelivery::Muxed(ContinuousAudio {
                            codec,
                            bitrate_bps: Some(128_000),
                        }),
                        None => AudioDelivery::Separate,
                    },
                    // B50 — honour the negotiated cap, bounded by source.
                    video_bitrate_bps: Some(effective_video_bitrate(
                        max_video_bitrate_bps,
                        item.probe.bitrate_bps,
                    )),
                    window,
                    source_video_codec: source_video_codec(&item.probe),
                    source_video_kind: source_video_kind(&item.probe),
                    audio_source_stream_index: audio_stream_index,
                    burn_subtitle_stream_index: subtitle_stream_index,

                    burn_intent: subtitle_stream_index.is_some(),
                    burn_subtitle_is_text: subtitle_is_text,
                    burn_subtitle_ass_path: None,
                    burn_fonts_dir: None,
                    burn_subtitle_timing: None,
                    video_3d_format,
                    stereo_output: pharos_transcode::StereoOutput::Preserve,
                    tonemap: source_tonemap(&item.probe),
                    output_size: None,
                    output_scale_reason: None,
                };
            }
            // P9/B45 — VideoRemux (video codec compatible, container/audio
            // not) still RE-ENCODES on the segmented-HLS surface. `-c:v copy`
            // per-segment HLS is structurally broken: ffmpeg can only cut on
            // source keyframes, so segment durations diverge from the uniform
            // EXTINF grid; `-output_ts_offset` is inert under stream copy
            // (ffmpeg 8.1), so every segment restarts its timeline at ~0; and
            // passthrough multichannel AAC is undecodable in Firefox's MSE.
            // Chrome's hls.js happened to tolerate all three — Firefox fatals
            // on the first append and playback never starts. Copy remux
            // remains correct on the PROGRESSIVE /stream path (one continuous
            // output, no per-segment cuts); it must never reach this one.
            Decision::VideoRemux { .. } => {
                return SegmentOpts {
                    container: SegmentContainer::Mpegts,
                    video: Some(SegmentVideo::H264),
                    audio: AudioDelivery::Muxed(ContinuousAudio {
                        codec: SegmentAudio::Aac,

                        bitrate_bps: Some(128_000),
                    }),

                    video_bitrate_bps: Some(target_video_bitrate(item.probe.bitrate_bps)),
                    window,
                    source_video_codec: source_video_codec(&item.probe),
                    source_video_kind: source_video_kind(&item.probe),
                    audio_source_stream_index: audio_stream_index,
                    burn_subtitle_stream_index: subtitle_stream_index,

                    burn_intent: subtitle_stream_index.is_some(),
                    burn_subtitle_is_text: subtitle_is_text,
                    burn_subtitle_ass_path: None,
                    burn_fonts_dir: None,
                    burn_subtitle_timing: None,
                    video_3d_format,
                    stereo_output: pharos_transcode::StereoOutput::Preserve,
                    tonemap: source_tonemap(&item.probe),
                    output_size: None,
                    output_scale_reason: None,
                };
            }
            _ => {}
        }
    }

    // Fallback path: no session registered → conservative defaults.
    // B45 — ALWAYS re-encode video, even an h264 source. An earlier
    // optimization stream-copied h264 here, but `-c:v copy` per-segment HLS
    // is structurally broken (keyframe-sloppy durations off the EXTINF grid,
    // `-output_ts_offset` inert under copy so every segment restarts at
    // PTS≈0, multichannel AAC passthrough Firefox can't decode) — see the
    // VideoRemux arm above. Re-encode keeps every segment frame-exact on
    // the shared timeline.
    SegmentOpts {
        container: SegmentContainer::Mpegts,
        video: Some(SegmentVideo::H264),
        audio: AudioDelivery::Muxed(ContinuousAudio {
            codec: SegmentAudio::Aac,

            bitrate_bps: Some(128_000),
        }),

        video_bitrate_bps: Some(target_video_bitrate(item.probe.bitrate_bps)),
        window,
        source_video_codec: source_video_codec(&item.probe),
        source_video_kind: source_video_kind(&item.probe),
        audio_source_stream_index: audio_stream_index,
        burn_subtitle_stream_index: subtitle_stream_index,

        burn_intent: subtitle_stream_index.is_some(),
        burn_subtitle_is_text: subtitle_is_text,
        burn_subtitle_ass_path: None,
        burn_fonts_dir: None,
        burn_subtitle_timing: None,
        video_3d_format,
        stereo_output: pharos_transcode::StereoOutput::Preserve,
        tonemap: source_tonemap(&item.probe),
        output_size: None,
        output_scale_reason: None,
    }
}

/// B46 — pad the per-segment window test so an event starting a hair past
/// the segment boundary (or ending a hair before it) still burns: a frame
/// or two of missing subtitle at a segment edge is invisible to gating
/// jitter but very visible to the viewer.
const BURN_GATE_PAD_MS: u64 = 500;

/// B46 — per-segment burn gating. Image-subtitle burn (overlay decode +
/// composite + re-encode) runs BELOW realtime for VP9 (~6-11 s per 6 s
/// segment observed live, B44 rollout), yet a forced track (the alien-language
/// case) is SPARSE — most segments contain no event at all. Strip the
/// burn index when the track's event-window timeline proves this segment
/// empty: the segment takes the plain fast path AND shares its cache key
/// with non-burn playback (`sub=off`), so it's usually already warm.
///
/// Fail-open by construction: an unknown/failed/in-flight scan keeps the
/// burn (`EventWindows::Unknown`), so gating can only ever REMOVE
/// provably-empty burns, never lose a visible subtitle. The first ask
/// kicks off the once-ever background scan (persisted per file+mtime+track).
#[tracing::instrument(
    name = "gate_image_sub_burn",
    skip_all,
    fields(media.id = %item.id, burn_idx = opts.burn_subtitle_stream_index)
)]
async fn gate_image_sub_burn(
    state: &AppState,
    item: &pharos_core::MediaItem,
    opts: &mut SegmentOpts,
    start_secs: f64,
    dur_secs: f64,
) {
    let Some(rel_idx) = opts.burn_subtitle_stream_index else {
        return;
    };
    // Task 6 — the image-event-window scan only covers IMAGE subtitle
    // tracks. A TEXT/ASS burn fails open (always keeps the index): the
    // `subtitles=` filter Task 7 wires up no-ops on a segment with no
    // active cue, so there's no correctness reason to gate it, and no
    // event-window data exists for text tracks to gate against anyway.
    if opts.burn_subtitle_is_text {
        return;
    }
    let Some(subs) = state.subtitles.as_ref() else {
        return;
    };
    let mtime = pharos_cache::subtitle_cache::mtime_secs(&item.path).await;
    match subs
        .image_sub_event_windows(&item.path, mtime, rel_idx)
        .await
    {
        pharos_cache::subtitle_cache::EventWindows::Known(windows) => {
            let start_ms = ((start_secs * 1000.0) as u64).saturating_sub(BURN_GATE_PAD_MS);
            let end_ms = ((start_secs + dur_secs) * 1000.0) as u64 + BURN_GATE_PAD_MS;
            if !pharos_transcode::subwin::any_window_overlaps(&windows, start_ms, end_ms) {
                tracing::debug!(
                    media.id = item.id,
                    rel_idx,
                    start_secs,
                    "burn gated off: no subtitle event in segment window"
                );
                // Only the SEGMENT's index. `burn_intent` deliberately
                // survives: it is what device placement reads, and clearing it
                // here is exactly the bug — a quiet stretch would then be
                // placed on a different encoder from the dialogue around it,
                // and two H.264 profiles under one `avcC` do not decode
                // (B200/V153, #114).
                opts.burn_subtitle_stream_index = None;
            }
        }
        pharos_cache::subtitle_cache::EventWindows::Unknown => {}
    }
}

/// Point a live TEXT/ASS burn at the small pre-extracted `.ass` sidecar + a
/// font directory instead of the whole source container. ffmpeg's `subtitles`
/// filter opens a SECOND demuxer on its `filename=` at init — ONCE PER SEGMENT
/// — and reads the WHOLE file to gather subtitle packets + embedded fonts, so
/// pointing it at the multi-GB NFS source re-demuxes the entire MKV every 6 s
/// segment (the documented whole-file-demux stutter). The cached sidecar keeps
/// the source's ABSOLUTE event times, so the transcoder's `setpts` alignment is
/// unchanged. Leaves the fields `None` (transcoder falls back to the source
/// `filename=<src>:si=N` form — correct, just slower) whenever the sidecar or
/// fonts can't be produced.
///
/// Must run AFTER `gate_image_sub_burn` (which may clear the burn index) and
/// BEFORE the cache read. Only touches the TEXT/ASS burn; image-sub burn
/// overlays the source bitmap stream and needs neither field. The resolved
/// paths are deterministic per (item, sub) and NOT part of the segment cache
/// key, so a prefetch/live pair that resolve differently still share a key and
/// produce identical output — only encode cost differs.
#[tracing::instrument(
    name = "resolve_text_burn_assets",
    skip_all,
    fields(media.id = %item.id, burn_idx = opts.burn_subtitle_stream_index)
)]
async fn resolve_text_burn_assets(
    state: &AppState,
    item: &pharos_core::MediaItem,
    opts: &mut SegmentOpts,
) -> Option<crate::subtitle_correction::Outcome> {
    if !opts.burn_subtitle_is_text {
        return None;
    }
    let rel_idx = opts.burn_subtitle_stream_index?;
    // The burn index is subtitle-relative (`si=N`); the ASS cache + extraction
    // key on the ABSOLUTE ffprobe stream index. Invert `codec_relative_index`
    // (position among all subtitle tracks) to recover it.
    let abs_idx = item
        .probe
        .subtitle_tracks
        .iter()
        .map(|t| t.stream_index)
        .nth(rel_idx as usize)?;
    // The video's signature before the lookup validates the row against it:
    // checked again once the retimed script is written, so a file replaced
    // in between never gets the old file's correction.
    let before = crate::subtitle_styling::signature(&item.path).await;
    // Spec 040 FR-035: the burn draws the same correction the text routes
    // serve for this track (the policy's trusted sources only, FR-027).
    let (found, key) = crate::subtitle_correction::lookup(
        &state.stores,
        state.subtitle_corrections,
        item,
        abs_idx,
        crate::subtitle_correction::Ask::default(),
    )
    .await;
    // Materialize the small `.ass` sidecar (extract-if-cold, bg-gated); leave
    // the field None on failure so the transcoder uses the source-file form.
    // One read of the source's mtime keys both the script and its retimed
    // copy, so the two always come from the same generation of the file.
    let mtime = pharos_cache::subtitle_cache::mtime_secs(&item.path).await;
    let script = super::subtitles::ensure_ass_sidecar_path(state, item, abs_idx, mtime).await;
    let outcome = match (found, script.as_deref()) {
        (Err(outcome), _) => outcome,
        (Ok(fix), Some(script)) => {
            let mut drawn =
                retimed_burn_script(state, item, abs_idx, mtime, key.as_deref(), &fix, script)
                    .await;
            if drawn.is_ok() && crate::subtitle_styling::signature(&item.path).await != before {
                drawn = Err("the video changed while its burn was being prepared".into());
            }
            match drawn {
                Ok(retimed) => {
                    opts.burn_subtitle_ass_path = Some(retimed);
                    opts.burn_subtitle_timing = Some(crate::subtitle_correction::stamp(&fix));
                    crate::subtitle_correction::Outcome::Applied
                }
                Err(why) => {
                    tracing::warn!(
                        media.id = item.id,
                        stream_index = abs_idx,
                        key = key.as_deref().unwrap_or(""),
                        route = crate::subtitle_correction::BURN_ROUTE,
                        why,
                        "subtitle correction not applied to the burn, burning the track as it is"
                    );
                    crate::subtitle_correction::Outcome::Unservable
                }
            }
        }
        (Ok(_), None) => {
            tracing::warn!(
                media.id = item.id,
                stream_index = abs_idx,
                key = key.as_deref().unwrap_or(""),
                route = crate::subtitle_correction::BURN_ROUTE,
                why = "no script file to rewrite",
                "subtitle correction not applied to the burn, burning the track as it is"
            );
            crate::subtitle_correction::Outcome::Unservable
        }
    };
    tracing::debug!(
        media.id = item.id,
        stream_index = abs_idx,
        outcome = outcome.label(),
        timing = opts.burn_subtitle_timing,
        "subtitle burn timing decided"
    );
    let Some(script) = script else {
        return Some(outcome);
    };
    if opts.burn_subtitle_ass_path.is_none() {
        opts.burn_subtitle_ass_path = Some(script);
    }
    // libass needs the embedded fonts to render styled ASS. Extract EVERY
    // attachment in one source open (`ensure_all_attachments`) and hand libass
    // the directory via `fontsdir`. No attachments → no fontsdir (defaults).
    if let Some(images) = state.images.as_ref() {
        let indices: Vec<u32> = item
            .probe
            .attachments
            .iter()
            .map(|a| a.stream_index)
            .collect();
        if !indices.is_empty() {
            match images
                .ensure_all_attachments(item.id, &item.path, &indices)
                .await
            {
                Ok(dir) => opts.burn_fonts_dir = Some(dir),
                Err(e) => tracing::debug!(
                    media.id = item.id,
                    error = %e,
                    "font attachment extract failed; burning ASS without fontsdir"
                ),
            }
        }
    }
    Some(outcome)
}

/// The track's `.ass` script with `fix` applied, as a file in the subtitle
/// cache for libass to read (spec 040 FR-035). Written once per correction
/// stamp; a retime writes another file. `Err` says why the burn cannot draw
/// the correction: no disk-backed subtitle cache, an unreadable script, or a
/// script the correction cannot rewrite.
#[allow(clippy::too_many_arguments)]
async fn retimed_burn_script(
    state: &AppState,
    item: &pharos_core::MediaItem,
    abs_idx: u32,
    // The source mtime the script was keyed by, so its retimed copy is
    // keyed by the same generation of the file.
    mtime: i64,
    key: Option<&str>,
    fix: &pharos_subs::check::serve::Correction,
    script: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    use pharos_cache::subtitle_cache::SubtitleKind;
    let cache = state.subtitles.as_ref().ok_or("no subtitle cache")?;
    let kind = SubtitleKind::RetimedAss {
        stamp: crate::subtitle_correction::stamp(fix),
    };
    let disk = cache
        .disk_path_of(&item.path, mtime, abs_idx, kind)
        .ok_or("the subtitle cache keeps no files")?;
    if tokio::fs::try_exists(&disk).await.unwrap_or(false) {
        return Ok(disk);
    }
    let lock = cache.lock(&item.path, mtime, abs_idx, kind).await;
    let _guard = lock.lock().await;
    if tokio::fs::try_exists(&disk).await.unwrap_or(false) {
        return Ok(disk);
    }
    let body = tokio::fs::read(script)
        .await
        .map_err(|e| format!("read {}: {e}", script.display()))?;
    let (out, format) = fix.apply(&body);
    let Some(format) = format else {
        return Err("the script is not UTF-8".into());
    };
    cache.store(&item.path, mtime, abs_idx, kind, out).await;
    if !tokio::fs::try_exists(&disk).await.unwrap_or(false) {
        return Err(format!(
            "the retimed script was not written to {}",
            disk.display()
        ));
    }
    tracing::info!(
        media.id = item.id,
        stream_index = abs_idx,
        key = key.unwrap_or(""),
        route = crate::subtitle_correction::BURN_ROUTE,
        format = ?format,
        ratio = fix.ratio(),
        pieces = ?fix.pieces(),
        "subtitle correction applied"
    );
    Ok(disk)
}

/// Produce the query string each embedded segment URL needs.
/// Carries forward the bearer token (`api_key`), the play-session id,
/// and any client-supplied per-stream picks (`AudioStreamIndex`,
/// `SubtitleStreamIndex`) so the segment handler resolves the right
/// `TranscodeOptions` without a server-side state lookup.
/// The playback query string plus the cache GENERATION, for the URIs of a
/// shared-init (fMP4) rendition.
///
/// Init and media segments are served `Cache-Control: immutable, max-age=1y`,
/// so a browser keeps its copy indefinitely. That is correct for bytes whose
/// URL identifies them — and these URLs did not: they named the item and
/// segment index but nothing about what PRODUCED the bytes. When the encoder
/// assigned to CMAF changed, clients kept serving themselves the previous
/// generation's init while fetching new-generation segments, whose SPS the old
/// init does not describe (issue #114). Wiping the server cache cannot fix
/// that; the stale copy is in the browser.
///
/// Embedding the generation makes a generation change a URL change, so the
/// client fetches a matching init instead of reusing an incompatible one.
///
/// This is `pharos_cache::generation()`, NOT the bare `HLS_GEN_VERSION`: since
/// spec 007 the assignment rule bands renditions by device weight, and the
/// weight is what the boot probe measured, so an ordinary restart can re-place
/// a rendition with the constant sitting still. The generation is composed from
/// a digest of the placement state precisely so it moves whenever placement
/// can — and it MUST be the same string the server-side cache reconciles
/// against, or one of the two caches keeps bytes the other threw away.
fn rendition_qs(req: &HttpRequest, source: &std::path::Path, edition: Option<&str>) -> String {
    let qs = playback_qs(req);
    let gen = pharos_cache::generation();
    // 008 / V132 — `g=` answers "did the SERVER's placement rule change", which
    // is a per-process question. It cannot answer "did the bytes behind this
    // item change", which for a URL-backed source is a per-ITEM one that moves
    // whenever the resolver returns something new. Bumping `g=` for that would
    // wipe every local title's segments; omitting it entirely would leave this
    // item's init in the browser for a year, describing bytes that no longer
    // exist. So the two travel together and neither substitutes for the other.
    //
    // Emitted only for a resolvable source, so a local item's URLs are
    // byte-identical to what they were before 008 and no client re-fetches.
    let base = if qs.is_empty() {
        format!("g={gen}")
    } else {
        format!("{qs}&g={gen}")
    };
    with_source_gen(base, source, edition)
}

/// `qs` plus `bt=<stamp>` when the request's `SubtitleStreamIndex` names an
/// embedded track whose timing correction is served (spec 040 FR-035,
/// V1568). Segments are served `immutable`, and a burned segment's bytes
/// follow the correction, so a retime must also change the segment URLs or
/// a browser keeps drawing the old timing from its own cache for a year.
/// The segment handlers look the correction up again and key by what they
/// drew; a segment whose `bt=` differs (a retime that landed mid-playback)
/// is served `no-store` ([`burn_timing_agrees`]). Only
/// embedded tracks burn, and a track with nothing served adds nothing, so
/// every other URL is byte-identical to what it was.
fn with_burn_timing(qs: String, stamp: Option<u64>) -> String {
    let Some(stamp) = stamp else {
        return qs;
    };
    let bt = format!("bt={stamp:016x}");
    if qs.is_empty() {
        bt
    } else {
        format!("{qs}&{bt}")
    }
}

/// The stamp [`with_burn_timing`] adds: the served correction of the
/// embedded track the request's `SubtitleStreamIndex` names, if any.
async fn burn_timing(state: &AppState, item: &pharos_core::MediaItem, query: &str) -> Option<u64> {
    let idx = query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        k.eq_ignore_ascii_case("SubtitleStreamIndex")
            .then(|| v.parse::<u32>().ok())
            .flatten()
    })?;
    if !item
        .probe
        .subtitle_tracks
        .iter()
        .any(|t| t.stream_index == idx)
    {
        return None;
    }
    let (found, _) = crate::subtitle_correction::lookup(
        &state.stores,
        state.subtitle_corrections,
        item,
        idx,
        crate::subtitle_correction::Ask::default(),
    )
    .await;
    found
        .ok()
        .map(|fix| crate::subtitle_correction::stamp(&fix))
}

/// `playback_qs` plus the per-item source generation — for a playlist whose
/// segments are served `immutable` but which has NO shared init, so the
/// process-wide `g=` has nothing to say about it.
///
/// The mpegts rung is exactly that case and was missed: it repeats its
/// parameter sets per segment, so it is exempt from the `#114` init hazard `g=`
/// exists for, and it therefore never adopted `rendition_qs`. But `V132` is a
/// different question with the same answer — `serve_segment` hands those `.ts`
/// files back `private, max-age=31536000, immutable` like every other segment,
/// so a re-resolved source leaves a year of the PREVIOUS resolution's bytes in
/// the browser regardless of which rung produced them.
fn source_qs(req: &HttpRequest, source: &std::path::Path, edition: Option<&str>) -> String {
    with_source_gen(playback_qs(req), source, edition)
}

/// Append `s=` when — and only when — the source is one that can be
/// re-resolved, or is a grouped edition's file (which shares its item's id).
///
/// One place, because the rule has a trap on each side. Omit it and an
/// `immutable` response outlives the bytes it describes; apply it
/// unconditionally and every LOCAL item's segment URLs change, busting a warm
/// cache and every client's held init for an item whose bytes cannot move.
fn with_source_gen(qs: String, source: &std::path::Path, edition: Option<&str>) -> String {
    let src = pharos_cache::hls_cache::SourceGen::for_read(source, edition);
    if src.is_local() {
        return qs;
    }
    if qs.is_empty() {
        format!("s={}", src.get())
    } else {
        format!("{qs}&s={}", src.get())
    }
}

fn qs_stereo_output(qs: &str) -> Option<pharos_transcode::StereoOutput> {
    for kv in qs.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if k.eq_ignore_ascii_case("StereoMode") {
                if v.eq_ignore_ascii_case("mono") || v.eq_ignore_ascii_case("mono2d") {
                    return Some(pharos_transcode::StereoOutput::Mono2D);
                } else if v.eq_ignore_ascii_case("preserve") {
                    return Some(pharos_transcode::StereoOutput::Preserve);
                }
            }
        }
    }
    None
}

fn playback_qs(req: &HttpRequest) -> String {
    let mut parts: Vec<String> = Vec::new();
    // A request bound to its play session hands that capability on through
    // the PlaySessionId below; only an unbound one still needs its token
    // copied into each URL (V1050).
    if !play_capability::is_bound(req) {
        if let Some(t) = extract_token(req) {
            parts.push(format!("api_key={t}"));
        }
    }
    for kv in req.query_string().split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if v.is_empty() {
                continue;
            }
            // Forward case-insensitively but emit canonical case.
            if k.eq_ignore_ascii_case("PlaySessionId") {
                parts.push(format!("PlaySessionId={v}"));
            } else if k.eq_ignore_ascii_case("AudioStreamIndex") {
                parts.push(format!("AudioStreamIndex={v}"));
            } else if k.eq_ignore_ascii_case("SubtitleStreamIndex") {
                parts.push(format!("SubtitleStreamIndex={v}"));
            } else if k.eq_ignore_ascii_case("StartTimeTicks") {
                // B74 — forward the resume offset from master → variant playlist
                // so `render_variant_playlist` can emit `EXT-X-START:TIME-OFFSET`
                // (P18). Without this the native app resumes at 0:00.
                parts.push(format!("StartTimeTicks={v}"));
            } else if k.eq_ignore_ascii_case("VideoBitrate") {
                // Fix (Lace incident): forward the connection-aware bitrate
                // ceiling master → variant → segment so it caps the encoder even
                // when the live session is gone or the path re-encodes a remux.
                parts.push(format!("VideoBitrate={v}"));
            } else if k.eq_ignore_ascii_case("StereoMode") {
                parts.push(format!("StereoMode={v}"));
            } else if super::output_size::is_size_key(k) {
                // The client's frame bound rides master -> variant -> segment
                // so every rung is scaled to it.
                parts.push(format!("{k}={v}"));
            } else if k.eq_ignore_ascii_case("MediaSourceId") {
                // The edition the master was built from; without it the
                // variant and its segments would read the item's own file.
                parts.push(format!("MediaSourceId={v}"));
            }
        }
    }
    parts.join("&")
}

// ── VP9-in-fMP4 HLS ─────────────────────────────────────────────────────
//
// Firefox/Zen cannot decode H.264 in MSE, so the H.264/MPEG-TS ladder is
// useless to them; they get VP9 instead. Progressive WebM plays but cannot
// seek or report a resume position — so, like Jellyfin, pharos serves VP9 as
// fMP4 HLS. Each `.m4s` is generated on demand exactly like a `.ts` segment
// (independent `ffmpeg -ss/-t` run with SOURCE-anchored timestamps — see
// pharos-transcode — plus a codec-keyed cache), then post-processed by
// `fmp4::process_segment` into moof-only media (negative tfdt clamped).

/// RFC 7741 CODECS token for the VP9 fMP4 output. Profile 0 (8-bit 4:2:0),
/// level 4.0 (covers ≤ 1080p30), which is what the encoder emits. Firefox is
/// lenient about the exact VP9 level in `isTypeSupported`, but the profile +
/// bit-depth must be right for MSE to accept the stream.
const VP9_HLS_CODECS: &str = "vp09.00.40.08,opus";

/// Master playlist for the VP9 fMP4 path. One variant (the source-capped
/// bitrate); subtitle tracks surface as soft `EXT-X-MEDIA` selectors, matching
/// the H.264 master. jellyfin-web loads this as the negotiated TranscodingUrl.
async fn vp9_master(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    let id = path.into_inner();
    let item = load_hls_item(&state, &req, &user.0, &id).await?;
    let qs = playback_qs(&req);

    // NOTE: text subtitles are delivered as an External rendition via
    // PlaybackInfo; we deliberately do NOT advertise an in-manifest
    // EXT-X-MEDIA:TYPE=SUBTITLES rendition here (would render twice). Image subs
    // still burn in. The single VP9 rung + its continuous-audio group are shared
    // with the unified master via `push_vp9_rungs`.
    let mut body = String::new();
    body.push_str("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    let bitrate_cap = min_opt(
        extract_session_bitrate_cap(&state, &req).await,
        qs_video_bitrate_cap(req.query_string()),
    );
    let size = MasterSize::of(
        &item,
        super::output_size::qs_size_limits(req.query_string()),
        bitrate_cap,
    );
    push_vp9_rungs(&mut body, &id, &qs, &item, size);
    Ok(HttpResponse::Ok()
        .content_type("application/vnd.apple.mpegurl")
        .insert_header(playlist_cache_control(true))
        .body(body))
}

/// `GET /videos/{id}/vp9/audio.m3u8` — the continuous-audio rendition playlist.
/// Kicks the one-ffmpeg audio session (see `hls_cache::ensure_audio_hls`) and
/// serves a COMPLETE VOD playlist synthesised from the source duration (init +
/// N × 6 s segments), so the client can request every audio segment
/// immediately; `vp9_audio_file` polls for each as the session produces it
/// (ahead of the playhead — no whole-file wait). The audio's own 6 s /
/// Opus-aligned segments need NOT match the video's frame-aligned boundaries:
/// as a separate rendition the player syncs the two by PTS.
async fn vp9_audio_playlist(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<String>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let id = path.into_inner();
    let media_id: u64 = pharos_jellyfin_api::dto::parse_item_id(&id)
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    let item = fetch_req_item(&state, &req, &user.0, media_id).await?;
    let qs = rendition_qs(&req, &item.path, item.edition.as_deref());
    // Honour the client's AudioStreamIndex (multi-audio titles like Code
    // Geass) so switching track selects a different rendition session.
    let audio_rel = resolve_audio_rel(&item, q.audio_stream_index);
    // The session starts in the background and reports a source that would
    // not open only to later requests, so a missing source on an absent
    // share is answered here, before a 200 playlist promises segments.
    if let Some(refused) = refuse_missing_on_absent_share(share_of(&item.path), &item.path).await {
        return Err(refused);
    }
    // Start (or reuse) the audio session in the background.
    let Some(cache) = state.hls.as_ref() else {
        return Err(error::ErrorNotFound("no cache"));
    };
    cache
        .ensure_audio_hls(
            &item.path,
            item.edition.as_deref(),
            media_id,
            audio_rel,
            Some(128_000),
        )
        .await
        // A source that would not open answers as a segment's does (503 for
        // a broken or absent share, 404 otherwise), not as a blanket 500.
        .map_err(|e| match e {
            e @ pharos_cache::hls_cache::HlsCacheError::SourceUnreadable { .. } => {
                segment_cache_error(e, share_of(&item.path))
            }
            other => error::ErrorInternalServerError(format!("audio session: {other}")),
        })?;
    // B103 — take duration through `load_hls_item`, which falls back to a live
    // ffprobe when the persisted probe lacks it. The old `unwrap_or(0.0)` had
    // NO fallback, so a row missing `duration_ms` collapsed the whole audio
    // timeline to a single 6 s segment — the client could then only seek within
    // the first segment (the same `.max(1)` truncation the video variant
    // already guards against via this path).
    let hls_item = load_hls_item(&state, &req, &user.0, &id).await?;
    let duration = hls_item.duration_seconds.max(0.0);
    // B105 — the audio rendition enumerates the SAME grid the video variant
    // does, so a client maps a time to the same index on both. Going through
    // the shared renderer is what keeps that true.
    let body = MediaPlaylist {
        version: 7,
        // The audio rendition is listed under a master that already declares
        // `#EXT-X-INDEPENDENT-SEGMENTS` for every variant.
        independent_segments: false,
        cache_epoch: cache_epoch_for(&state, media_id),
        init_uri: Some(format!("/videos/{id}/vp9/audio/init.mp4?{qs}")),
        // No resume hint: the rendition is PTS-synced to the video variant,
        // which carries the seek target.
        start_offset_secs: None,
        segment_uri: &|seg| format!("/videos/{id}/vp9/audio/a{seg}.m4s?{qs}"),
        parts: playlist_parts(
            &hls_item,
            &qs,
            |qs| Some(format!("/videos/{id}/vp9/audio/init.mp4?{qs}")),
            |qs, seg| format!("/videos/{id}/vp9/audio/a{seg}.m4s?{qs}"),
        ),
    }
    .render(duration, item.probe.frame_rate_mille);
    Ok(HttpResponse::Ok()
        .content_type("application/vnd.apple.mpegurl")
        .insert_header(playlist_cache_control(false))
        .body(body))
}

/// `GET /videos/{id}/vp9/audio/{name}` — serve one file (`init.mp4` /
/// `aN.m4s`) of the continuous-audio session, polling briefly for the session
/// to produce it. Ensures the session is running (idempotent) so a segment
/// requested before the playlist still works.
async fn vp9_audio_file(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, String)>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let started = std::time::Instant::now();
    let (id, name) = path.into_inner();
    let media_id: u64 = pharos_jellyfin_api::dto::parse_item_id(&id)
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    let Some(cache) = state.hls.as_ref() else {
        return Err(error::ErrorNotFound("no cache"));
    };
    let item = fetch_req_item(&state, &req, &user.0, media_id).await?;
    let audio_rel = resolve_audio_rel(&item, q.audio_stream_index);
    // B42 — tell the cache WHICH segment this request needs: a deep seek
    // (segment far past the running from-0 session's progress) spawns a
    // second, seeked session instead of 404ing "not ready" until the
    // whole-file encode crawls there (observed live: Film BA seek to ~1h40m
    // → a996.m4s 404 → hls.js stalled the seek).
    let want_seg = name
        .strip_prefix('a')
        .and_then(|r| r.strip_suffix(".m4s"))
        .and_then(|r| r.parse::<u32>().ok())
        .unwrap_or(0);
    let is_init = name == "init.mp4";
    let dir = match cache
        .ensure_audio_hls_covering(
            &item.path,
            item.edition.as_deref(),
            media_id,
            audio_rel,
            Some(128_000),
            want_seg,
        )
        .await
    {
        Ok(dir) => dir,
        Err(e) => {
            if is_init {
                record_init_served(
                    "vp9-audio-init",
                    InitTemp::Cold,
                    InitFrom::Start,
                    0,
                    false,
                    media_id,
                    started,
                );
            }
            // A source that would not open answers as a segment's does (503
            // for the share, 404 otherwise), not as a blanket 500.
            return Err(match e {
                e @ pharos_cache::hls_cache::HlsCacheError::SourceUnreadable { .. } => {
                    segment_cache_error(e, share_of(&item.path))
                }
                other => error::ErrorInternalServerError(format!("audio session: {other}")),
            });
        }
    };
    // `ensure` returns once the session is running, not once it has written, so
    // an init already on disk here was there before this request.
    let init_temp = if is_init && cache.audio_hls_ready(&dir, &name).await {
        InitTemp::Warm
    } else {
        InitTemp::Cold
    };
    let file = cache.audio_hls_file(&dir, &name).await;
    // A failed read ends the request here; a successful one is recorded after
    // the edit-list rewrite below, the last step that can still fail it.
    if is_init && file.is_err() {
        record_init_served(
            "vp9-audio-init",
            init_temp,
            InitFrom::Start,
            0,
            false,
            media_id,
            started,
        );
    }
    let file = file
        // Carry the cache's give-up reason into the response body. A bare
        // "audio segment not ready" made the Film AH stall
        // indistinguishable from a request past the end of the media, and
        // reconstructing which of the three budgets expired took a code read.
        .map_err(|e| audio_read_error(e, share_of(&item.path)))?;
    let mut bytes = file.bytes;
    // B186 / V141 — the shared init must describe the timeline the fragments
    // are served on, and the fragments below are re-anchored ABSOLUTELY. A seek
    // session's init also defers the track by that session's `-output_ts_offset`
    // (ffmpeg writes it as an empty edit), so a player honouring the edit list
    // applies the offset twice and the audio can never overlap the video.
    //
    // `resolve_audio_file` hands out whichever session's init it finds, so which
    // one a client gets is a race — and the URL is `immutable, max-age=1y`.
    // Neutralising converges every session's init on the from-0 session's bytes,
    // so that race has one outcome. The shape is recorded BEFORE the rewrite,
    // because how often a deferred init reached this point is the signal.
    if name == "init.mp4" {
        crate::session_start::note_segment_serve(
            &state.segment_refetches,
            q.play_session_id.as_deref(),
            media_id,
            crate::session_start::INIT_SEG_VP9_AUDIO,
            "vp9-audio-init",
        );
        fmp4::record_audio_init_shape(&bytes, media_id, file.session_start_seg);
        // Only the SESSION's own `-output_ts_offset` comes off. A from-0
        // session's offset is 0, so its init is returned untouched — the empty
        // edit it carries is B120's late-audio pad, and removing that puts the
        // audio ahead of the picture for the whole title (B188).
        let session_offset_secs =
            f64::from(file.session_start_seg) * HlsSegmentCache::AUDIO_SEGMENT_SECONDS;
        let shrunk = fmp4::shrink_empty_edits(&mut bytes, session_offset_secs);
        record_init_served(
            "vp9-audio-init",
            init_temp,
            InitFrom::Start,
            0,
            shrunk.is_ok(),
            media_id,
            started,
        );
        shrunk
            .map_err(|e| error::ErrorInternalServerError(format!("audio init edit list: {e}")))?;
    } else if name.ends_with(".m4s") {
        // B189-shaped gap (2026-09-07): the init above was watched for
        // refetch storms and for carrying a doubled offset, but nothing ever
        // recorded whether a session that fetched it got a byte of REAL
        // audio afterward. A session stuck re-requesting init.mp4 and a
        // session that plays cleanly look identical here — both are 200s —
        // until this line reports the one thing that tells them apart: did
        // this play session's audio ever actually start.
        let mut total_segs = None;
        if let Some(dur_ms) = item.probe.duration_ms {
            let grid =
                super::seek::SegmentGrid::new(dur_ms as f64 / 1000.0, item.probe.frame_rate_mille);
            total_segs = Some(grid.count());
        }
        crate::session_start::note_session_start(
            &state.session_starts,
            q.play_session_id.as_deref(),
            media_id,
            want_seg,
            total_segs,
            f64::from(want_seg) * HlsSegmentCache::AUDIO_SEGMENT_SECONDS,
            "vp9-audio",
        );
        crate::session_start::note_segment_serve(
            &state.segment_refetches,
            q.play_session_id.as_deref(),
            media_id,
            want_seg,
            "vp9-audio",
        );
    }
    // B121 — put the fragment back on the timeline. ffmpeg's HLS muxer numbers
    // a session's `tfdt` from that session's OWN first fragment, so a fragment
    // produced by a seek session carries its offset within the session: a300
    // written by a session that started at segment 225 read 450 s where the
    // playlist places it at 1800 s, and hls.js buffered the audio 22 minutes
    // early. `-output_ts_offset` does not reach it (measured on ffmpeg 8.1 —
    // neither does `-copyts` nor `-avoid_negative_ts disabled`), so the anchor
    // is corrected here, where the producing session is known.
    if file.session_start_seg > 0 && name.ends_with(".m4s") {
        let init = cache
            .audio_hls_file(&dir, "init.mp4")
            .await
            .map_err(|e| audio_read_error(e, share_of(&item.path)))?;
        let Some(timescale) = fmp4::init_timescale(&init.bytes) else {
            return Err(error::ErrorInternalServerError(
                "audio rendition init carries no media timescale — cannot anchor \
                 a seek session's fragment to the timeline",
            ));
        };
        let delta = (f64::from(file.session_start_seg)
            * HlsSegmentCache::AUDIO_SEGMENT_SECONDS
            * f64::from(timescale)) as i64;
        fmp4::shift_tfdt(&mut bytes, delta)
            .map_err(|e| error::ErrorInternalServerError(format!("audio fragment anchor: {e}")))?;
        tracing::debug!(
            media.id = media_id,
            fragment = %name,
            session_start_seg = file.session_start_seg,
            timescale,
            delta_secs = delta as f64 / f64::from(timescale),
            "audio rendition: re-anchored a seek session's fragment"
        );
    }
    let ctype = if name.ends_with(".mp4") {
        "video/mp4"
    } else {
        Container::Fmp4.content_type()
    };
    Ok(HttpResponse::Ok()
        .content_type(ctype)
        .insert_header((
            actix_web::http::header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        ))
        .body(bytes))
}

/// VOD variant playlist for the VP9 fMP4 path: an `EXT-X-MAP` init segment
/// followed by `.m4s` media segments. Segment count comes from the source
/// duration, identical to the H.264 variant.
async fn vp9_variant(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    let id = path.into_inner();
    let item = load_hls_item(&state, &req, &user.0, &id).await?;
    let qs = rendition_qs(&req, &item.path, item.edition.as_deref());
    let qs = with_burn_timing(qs, item.burn_timing);
    let body = MediaPlaylist {
        version: 7,
        independent_segments: true,
        cache_epoch: cache_epoch_for(&state, item.media_id),
        init_uri: Some(format!("/videos/{id}/vp9/init.mp4?{qs}")),
        start_offset_secs: resume_offset_secs(&req),
        segment_uri: &|seg| format!("/videos/{id}/vp9/{seg}.m4s?{qs}"),
        parts: playlist_parts(
            &item,
            &qs,
            |qs| Some(format!("/videos/{id}/vp9/init.mp4?{qs}")),
            |qs, seg| format!("/videos/{id}/vp9/{seg}.m4s?{qs}"),
        ),
    }
    .render(item.duration_seconds, item.frame_rate_mille);
    Ok(HttpResponse::Ok()
        .content_type("application/vnd.apple.mpegurl")
        .insert_header(playlist_cache_control(false))
        .body(body))
}

/// Whether an init request found its segment already produced. Stable metric
/// label (`temp`): the cold arm is a request that paid an encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitTemp {
    Warm,
    Cold,
}

impl InitTemp {
    const fn label(self) -> &'static str {
        match self {
            Self::Warm => "warm",
            Self::Cold => "cold",
        }
    }
}

/// Which segment an init was cut from. Stable metric label (`from`): `start`
/// is segment 0, `playhead` is the segment the stream's viewer is at (V1365).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitFrom {
    Start,
    Playhead,
}

impl InitFrom {
    const fn label(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Playhead => "playhead",
        }
    }
}

/// The segment a video init is cut from. Every segment of a rendition carries
/// the same `ftyp`+`moov` (one encoder config, one device by the V80 pin), so
/// the init rides the encode at the viewer's playhead: on a resume that is the
/// segment the player asks for next, instead of a segment-0 encode it never
/// plays. Segment 0 when nothing has said where the viewer is.
async fn init_source_segment(
    state: &AppState,
    item: &pharos_core::MediaItem,
    play_session_id: Option<&str>,
) -> (u32, InitFrom) {
    let (Some(psid), Some(sched)) = (play_session_id, state.transcode_scheduler.as_ref()) else {
        return (0, InitFrom::Start);
    };
    let Some(seg) = sched.playhead(StreamKey::of(psid)).await else {
        return (0, InitFrom::Start);
    };
    let on_grid = item.probe.duration_ms.is_none_or(|ms| {
        super::seek::SegmentGrid::new(ms as f64 / 1000.0, item.probe.frame_rate_mille)
            .checked(seg)
            .is_some()
    });
    if seg == 0 || !on_grid {
        return (0, InitFrom::Start);
    }
    (seg, InitFrom::Playhead)
}

/// One init request's outcome, as `pharos_init_segment_total` and
/// `pharos_init_segment_seconds` (`surface`, `temp`, `from`, `outcome`). The
/// init has no bytes of its own: it is the `moov` of a media segment, so a cold
/// init is a full segment encode on the first request a player makes, and no
/// existing series could tell that from a media segment.
fn record_init_served(
    surface: &'static str,
    temp: InitTemp,
    from: InitFrom,
    seg: u32,
    ok: bool,
    media_id: u64,
    started: std::time::Instant,
) {
    let outcome = if ok { "ok" } else { "error" };
    let secs = started.elapsed().as_secs_f64();
    metrics::counter!(
        "pharos_init_segment_total",
        "surface" => surface, "temp" => temp.label(), "from" => from.label(), "outcome" => outcome
    )
    .increment(1);
    metrics::histogram!(
        "pharos_init_segment_seconds",
        "surface" => surface, "temp" => temp.label(), "from" => from.label(), "outcome" => outcome
    )
    .record(secs);
    tracing::info!(
        media.id = media_id,
        surface,
        temp = temp.label(),
        from = from.label(),
        seg,
        outcome,
        elapsed_ms = (secs * 1000.0) as u64,
        "init segment served"
    );
}

/// The fMP4 init (`ftyp`+`moov`) of a rendition: split off segment `seg`'s
/// bytes, which are produced (or read from cache) under the same key as that
/// media segment itself. `opts` must be the ones segment `seg` is served with.
async fn init_from_segment(
    state: &AppState,
    req: &HttpRequest,
    item: &pharos_core::MediaItem,
    (seg, from): (u32, InitFrom),
    opts: &SegmentOpts,
    play_session_id: Option<&str>,
    surface: &'static str,
) -> Result<Vec<u8>, actix_web::Error> {
    let started = std::time::Instant::now();
    let source = match transcode_source(state, &item.path, opts.video.is_some()).await {
        Ok(source) => source,
        Err(e) => {
            record_init_served(surface, InitTemp::Cold, from, seg, false, item.id, started);
            return Err(e);
        }
    };
    let temp = match state.hls.as_ref() {
        Some(cache)
            if cache
                .segment_is_cached(
                    item.id,
                    seg,
                    opts.audio_source_stream_index,
                    opts.burn_subtitle_stream_index,
                    &source,
                    item.edition.as_deref(),
                    opts,
                )
                .await =>
        {
            InitTemp::Warm
        }
        _ => InitTemp::Cold,
    };
    let init = async {
        let (raw, _) =
            vp9_segment_raw_from(state, req, item, seg, opts, play_session_id, source).await?;
        // The init IS the rendition's clock. Judge it too: an init on the wrong
        // timescale mis-reads every segment that follows it, not just itself.
        fmp4::record_track_timescale(&raw, item.id, seg);
        fmp4::process_segment(&raw)
            .map(|p| p.init)
            .map_err(|e| error::ErrorInternalServerError(format!("fmp4 init: {e}")))
    }
    .await;
    record_init_served(surface, temp, from, seg, init.is_ok(), item.id, started);
    init
}

/// Serve the shared fMP4 init segment (`ftyp`+`moov`), split off the media
/// segment at the viewer's playhead — the init is byte-identical across a
/// source's segments, so any of them is representative (V1365).
async fn vp9_init(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<String>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let id_num: u64 = pharos_jellyfin_api::dto::parse_item_id(&path.into_inner())
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    let item = fetch_req_item(&state, &req, &user.0, id_num).await?;
    check_session(
        &state,
        q.play_session_id.as_deref(),
        GoneRoute::Vp9Init,
        None,
    )
    .await?;
    crate::session_start::note_segment_serve(
        &state.segment_refetches,
        q.play_session_id.as_deref(),
        id_num,
        crate::session_start::INIT_SEG_VP9,
        "vp9-init",
    );
    let (seg, from) = init_source_segment(&state, &item, q.play_session_id.as_deref()).await;
    let mut opts = vp9_segment_opts(
        &state,
        &req,
        &item,
        seg,
        q.audio_stream_index,
        q.subtitle_stream_index,
    )
    .await;
    // B46 — same gating as the media segments so the init shares its
    // segment's cache key.
    {
        let (start_secs, dur_secs) = segment_time_range(seg, item.probe.frame_rate_mille);
        gate_image_sub_burn(&state, &item, &mut opts, start_secs, dur_secs).await;
    }
    resolve_text_burn_assets(&state, &item, &mut opts).await;
    let init = init_from_segment(
        &state,
        &req,
        &item,
        (seg, from),
        &opts,
        q.play_session_id.as_deref(),
        "vp9-init",
    )
    .await?;
    Ok(HttpResponse::Ok()
        .content_type("video/mp4")
        .insert_header((
            actix_web::http::header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        ))
        .body(init))
}

/// Serve one VP9 fMP4 media segment (`moof`+`mdat`, `tfdt`-corrected).
async fn vp9_segment(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, u32)>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let (id, seg) = path.into_inner();
    let id_num: u64 = pharos_jellyfin_api::dto::parse_item_id(&id)
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    // Active playback → background backfill yields (see serve_segment).
    state.note_playback_activity();
    let item = fetch_req_item(&state, &req, &user.0, id_num).await?;
    check_session(
        &state,
        q.play_session_id.as_deref(),
        GoneRoute::Vp9Segment,
        Some(seg),
    )
    .await?;
    // Bounds-check against the VOD grid the playlist enumerated. An over-index
    // used to reach the encoder, produce no frames past EOF, and surface as a
    // NoMoof/NoMoov → 500; make it a clean 404 (only when duration is known).
    let mut total_segs = None;
    if let Some(dur_ms) = item.probe.duration_ms {
        let grid =
            super::seek::SegmentGrid::new(dur_ms as f64 / 1000.0, item.probe.frame_rate_mille);
        if grid.checked(seg).is_none() {
            return Err(error::ErrorNotFound("segment index past end of media"));
        }
        total_segs = Some(grid.count());
    }
    crate::session_start::note_session_start(
        &state.session_starts,
        q.play_session_id.as_deref(),
        id_num,
        seg,
        total_segs,
        segment_time_range(seg, item.probe.frame_rate_mille).0,
        "vp9",
    );
    crate::session_start::note_segment_serve(
        &state.segment_refetches,
        q.play_session_id.as_deref(),
        id_num,
        seg,
        "vp9",
    );
    let mut opts = vp9_segment_opts(
        &state,
        &req,
        &item,
        seg,
        q.audio_stream_index,
        q.subtitle_stream_index,
    )
    .await;
    // B51 — the client's ACTUAL subtitle pick (pre-gate) for the prefetch.
    let wanted_burn = opts.burn_subtitle_stream_index;
    // B46 — strip provably-empty burns BEFORE the hint/prefetch/cache read
    // (they all key on the burn index).
    {
        let (start_secs, dur_secs) = segment_time_range(seg, item.probe.frame_rate_mille);
        gate_image_sub_burn(&state, &item, &mut opts, start_secs, dur_secs).await;
    }
    // Burn a TEXT/ASS sub from the cached sidecar + fontsdir (see the mpegts
    // handler); the prefetch clones inherit the resolved paths.
    // Counted once the segment is answered, never for an init, a prewarm or
    // a segment that failed (`record_burn`).
    let burn_outcome = resolve_text_burn_assets(&state, &item, &mut opts).await;
    // T87 — remember this play session's exact variant so a SyncPlay seek
    // can prewarm its segments before the client even applies the command.
    if let Some(psid) = q.play_session_id.as_deref() {
        state.note_segment_opts(psid, item.id, item.edition.as_deref(), &opts);
    }
    // Warm the next few segments in the background so a fast / >1x client finds
    // them cached instead of stalling. Spawned BEFORE this segment's own
    // transcode so N and N+1.. queue together across the CPU pool.
    spawn_segment_prefetch(
        &state,
        &item,
        seg,
        &opts,
        wanted_burn,
        q.play_session_id.as_deref(),
    )
    .await;
    let (raw, kind) = vp9_segment_raw(
        &state,
        &req,
        &item,
        seg,
        &opts,
        q.play_session_id.as_deref(),
    )
    .await?;
    // A/V-sync diagnostic (T-avsync): log each track's tfdt + content duration
    // so real playback reveals a per-segment gap/overlap or an audio-vs-video
    // duration mismatch — the mechanism behind the reported drift + clicks.
    // traf order: 0 = video, 1 = audio (the -map order in the encoder args).
    fmp4::record_track_timescale(&raw, item.id, seg);
    let timing = fmp4::segment_track_timing(&raw);
    if let (Some(v), Some(a)) = (timing.first(), timing.get(1)) {
        tracing::info!(
            media.id = item.id,
            seg,
            v_tfdt = v.tfdt_secs,
            v_dur = v.duration_secs,
            v_end = v.tfdt_secs + v.duration_secs,
            a_tfdt = a.tfdt_secs,
            a_dur = a.duration_secs,
            a_end = a.tfdt_secs + a.duration_secs,
            av_dur_delta_ms = (v.duration_secs - a.duration_secs) * 1000.0,
            av_tfdt_delta_ms = (v.tfdt_secs - a.tfdt_secs) * 1000.0,
            a_timescale = a.timescale,
            "vp9 segment A/V timing"
        );
    }
    let processed = fmp4::process_segment(&raw)
        .map_err(|e| error::ErrorInternalServerError(format!("fmp4 seg {seg}: {e}")))?;
    let kind = pin_to_burn_timing(kind, burn_timing_agrees(&req, item.id, seg, &opts));
    record_burn(burn_outcome);
    Ok(HttpResponse::Ok()
        .content_type(Container::Fmp4.content_type())
        .insert_header((
            actix_web::http::header::CACHE_CONTROL,
            segment_cache_control(kind),
        ))
        .body(processed.media))
}

/// `GET /videos/{id}/h264cmaf/main.m3u8` — the demuxed-audio h264 CMAF rung's
/// VIDEO-ONLY fMP4 media playlist. Endpoints are ALWAYS available so the encode
/// path can be smoke-tested directly against the GPU; nothing routes browsers
/// here until the master gate is enabled in a follow-up. Audio is the shared
/// demuxed rendition. Video is audio-free, so its cache is shared across audio
/// tracks — an audio switch reuses it instead of cold-re-transcoding.
async fn h264cmaf_variant(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    h264cmaf_variant_for(state, user, req, path.into_inner(), None).await
}

/// `GET /videos/{id}/h264cmaf/{rung}/main.m3u8` — one `abr=1` ladder rung.
async fn h264cmaf_rung_variant(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, String)>,
) -> Result<HttpResponse, actix_web::Error> {
    let (id, rung) = path.into_inner();
    let rung = cmaf_rung(&rung)?;
    h264cmaf_variant_for(state, user, req, id, Some(rung)).await
}

/// A ladder rung named in a path, or 404.
fn cmaf_rung(name: &str) -> Result<Variant, actix_web::Error> {
    Variant::from_name(name).ok_or_else(|| error::ErrorNotFound("unknown rung"))
}

/// The URL prefix a rung's playlist, init and segments live under.
fn cmaf_base(id: &str, rung: Option<Variant>) -> String {
    match rung {
        Some(v) => format!("/videos/{id}/h264cmaf/{}", v.name()),
        None => format!("/videos/{id}/h264cmaf"),
    }
}

/// Cap a rung's encode at its ladder bitrate. Only ever lowers what the
/// session and the URL ceiling already allow, so a rung never outruns them.
fn cmaf_rung_bitrate(current: Option<u64>, rung: Option<Variant>) -> Option<u64> {
    match rung {
        Some(v) => current.map(|b| b.min(v.video_bitrate_bps())),
        None => current,
    }
}

async fn h264cmaf_variant_for(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    id: String,
    rung: Option<Variant>,
) -> Result<HttpResponse, actix_web::Error> {
    let item = load_hls_item(&state, &req, &user.0, &id).await?;
    let qs = rendition_qs(&req, &item.path, item.edition.as_deref());
    let qs = with_burn_timing(qs, item.burn_timing);
    let base = cmaf_base(&id, rung);
    let body = MediaPlaylist {
        version: 7,
        independent_segments: true,
        cache_epoch: cache_epoch_for(&state, item.media_id),
        init_uri: Some(format!("{base}/init.mp4?{qs}")),
        start_offset_secs: resume_offset_secs(&req),
        segment_uri: &|seg| format!("{base}/{seg}.m4s?{qs}"),
        parts: playlist_parts(
            &item,
            &qs,
            |qs| Some(format!("{base}/init.mp4?{qs}")),
            |qs, seg| format!("{base}/{seg}.m4s?{qs}"),
        ),
    }
    .render(item.duration_seconds, item.frame_rate_mille);
    Ok(HttpResponse::Ok()
        .content_type("application/vnd.apple.mpegurl")
        .insert_header(playlist_cache_control(false))
        .body(body))
}

/// `GET /videos/{id}/h264cmaf/init.mp4` — shared h264 fMP4 init (`ftyp`+`moov`).
async fn h264cmaf_init(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<String>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    h264cmaf_init_for(state, user, req, path.into_inner(), None, q).await
}

/// `GET /videos/{id}/h264cmaf/{rung}/init.mp4` — one ladder rung's init.
async fn h264cmaf_rung_init(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, String)>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let (id, rung) = path.into_inner();
    let rung = cmaf_rung(&rung)?;
    h264cmaf_init_for(state, user, req, id, Some(rung), q).await
}

async fn h264cmaf_init_for(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    id: String,
    rung: Option<Variant>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let id_num: u64 = pharos_jellyfin_api::dto::parse_item_id(&id)
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    let item = fetch_req_item(&state, &req, &user.0, id_num).await?;
    check_session(
        &state,
        q.play_session_id.as_deref(),
        GoneRoute::CmafInit,
        None,
    )
    .await?;
    crate::session_start::note_segment_serve(
        &state.segment_refetches,
        q.play_session_id.as_deref(),
        id_num,
        rung.map_or(
            crate::session_start::INIT_SEG_H264CMAF,
            Variant::cmaf_init_seg,
        ),
        rung.map_or("h264cmaf-init", Variant::cmaf_init_surface),
    );
    let (seg, from) = init_source_segment(&state, &item, q.play_session_id.as_deref()).await;
    let mut opts = fmp4_segment_opts(
        &state,
        &req,
        &item,
        seg,
        SegmentVideo::H264,
        q.audio_stream_index,
        q.subtitle_stream_index,
    )
    .await;
    opts.video_bitrate_bps = cmaf_rung_bitrate(opts.video_bitrate_bps, rung);
    apply_rung_output_size(&mut opts, &item.probe, req.query_string(), rung);
    {
        let (start_secs, dur_secs) = segment_time_range(seg, item.probe.frame_rate_mille);
        gate_image_sub_burn(&state, &item, &mut opts, start_secs, dur_secs).await;
    }
    resolve_text_burn_assets(&state, &item, &mut opts).await;
    let init = init_from_segment(
        &state,
        &req,
        &item,
        (seg, from),
        &opts,
        q.play_session_id.as_deref(),
        rung.map_or("h264cmaf-init", Variant::cmaf_init_surface),
    )
    .await?;
    Ok(HttpResponse::Ok()
        .content_type("video/mp4")
        .insert_header((
            actix_web::http::header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        ))
        .body(init))
}

/// `GET /videos/{id}/h264cmaf/{seg}.m4s` — one video-only h264 fMP4 media
/// segment. Mirrors [`vp9_segment`] with the h264 output codec.
async fn h264cmaf_segment(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, u32)>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let (id, seg) = path.into_inner();
    h264cmaf_segment_for(state, user, req, id, None, seg, q).await
}

/// `GET /videos/{id}/h264cmaf/{rung}/{seg}.m4s` — one ladder rung's segment.
async fn h264cmaf_rung_segment(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, String, u32)>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let (id, rung, seg) = path.into_inner();
    let rung = cmaf_rung(&rung)?;
    h264cmaf_segment_for(state, user, req, id, Some(rung), seg, q).await
}

async fn h264cmaf_segment_for(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    id: String,
    rung: Option<Variant>,
    seg: u32,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let id_num: u64 = pharos_jellyfin_api::dto::parse_item_id(&id)
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    state.note_playback_activity();
    let item = fetch_req_item(&state, &req, &user.0, id_num).await?;
    check_session(
        &state,
        q.play_session_id.as_deref(),
        GoneRoute::CmafSegment,
        Some(seg),
    )
    .await?;
    let surface = rung.map_or("h264cmaf", Variant::cmaf_surface);
    let mut total_segs = None;
    if let Some(dur_ms) = item.probe.duration_ms {
        let grid =
            super::seek::SegmentGrid::new(dur_ms as f64 / 1000.0, item.probe.frame_rate_mille);
        if grid.checked(seg).is_none() {
            return Err(error::ErrorNotFound("segment index past end of media"));
        }
        total_segs = Some(grid.count());
    }
    crate::session_start::note_session_start(
        &state.session_starts,
        q.play_session_id.as_deref(),
        id_num,
        seg,
        total_segs,
        segment_time_range(seg, item.probe.frame_rate_mille).0,
        surface,
    );
    crate::session_start::note_segment_serve(
        &state.segment_refetches,
        q.play_session_id.as_deref(),
        id_num,
        seg,
        surface,
    );

    let mut opts = fmp4_segment_opts(
        &state,
        &req,
        &item,
        seg,
        SegmentVideo::H264,
        q.audio_stream_index,
        q.subtitle_stream_index,
    )
    .await;
    opts.video_bitrate_bps = cmaf_rung_bitrate(opts.video_bitrate_bps, rung);
    apply_rung_output_size(&mut opts, &item.probe, req.query_string(), rung);
    let wanted_burn = opts.burn_subtitle_stream_index;
    {
        let (start_secs, dur_secs) = segment_time_range(seg, item.probe.frame_rate_mille);
        gate_image_sub_burn(&state, &item, &mut opts, start_secs, dur_secs).await;
    }
    // Counted once the segment is answered, never for an init, a prewarm or
    // a segment that failed (`record_burn`).
    let burn_outcome = resolve_text_burn_assets(&state, &item, &mut opts).await;
    if let Some(psid) = q.play_session_id.as_deref() {
        state.note_segment_opts(psid, item.id, item.edition.as_deref(), &opts);
    }
    spawn_segment_prefetch(
        &state,
        &item,
        seg,
        &opts,
        wanted_burn,
        q.play_session_id.as_deref(),
    )
    .await;
    let (raw, kind) = vp9_segment_raw(
        &state,
        &req,
        &item,
        seg,
        &opts,
        q.play_session_id.as_deref(),
    )
    .await?;
    fmp4::record_track_timescale(&raw, item.id, seg);
    let processed = fmp4::process_segment(&raw)
        .map_err(|e| error::ErrorInternalServerError(format!("fmp4 seg {seg}: {e}")))?;
    let kind = pin_to_burn_timing(kind, burn_timing_agrees(&req, item.id, seg, &opts));
    record_burn(burn_outcome);
    Ok(HttpResponse::Ok()
        .content_type(Container::Fmp4.content_type())
        .insert_header((
            actix_web::http::header::CACHE_CONTROL,
            segment_cache_control(kind),
        ))
        .body(processed.media))
}

// ── H.264 copy surface (spec 041, ADR-0123) ─────────────────────────────

/// The `cp=` plan token a copy playlist stamps on its init and segment URLs.
const COPY_TOKEN_PARAM: &str = "cp";

/// The surface label the session-start and refetch signals carry.
const COPY_SURFACE: &str = "h264copy";

/// The source a copy request reads, its index, and the plan token the
/// request must carry. 404 when the gate is off or the source was refused,
/// 410 when the token names a plan the file no longer has.
async fn copy_source(
    state: &AppState,
    req: &HttpRequest,
    path: &std::path::Path,
    want_token: bool,
) -> Result<
    (
        std::sync::Arc<crate::copy_surface::CopySurface>,
        std::sync::Arc<crate::copy_surface::Indexed>,
    ),
    actix_web::Error,
> {
    let surface = state
        .copy_surface
        .clone()
        .ok_or_else(|| error::ErrorNotFound("copy surface off"))?;
    let indexed = surface.index(path).await.map_err(|e| {
        tracing::warn!(path = %path.display(), reason = e.label(), error = %e, "copy surface: index failed");
        error::ErrorServiceUnavailable(format!("copy index: {e}"))
    })?;
    if matches!(
        indexed.verdict,
        pharos_transcode::copy_surface::CopyIndexVerdict::Refused(_)
    ) {
        return Err(error::ErrorNotFound("source is not copyable"));
    }
    if want_token {
        let token = super::items::query_param(req.query_string(), COPY_TOKEN_PARAM);
        if token != Some(indexed.token.as_str()) {
            tracing::warn!(
                path = %path.display(),
                copy.token = %indexed.token,
                asked = token.unwrap_or("none"),
                "copy surface: request names a stale plan"
            );
            return Err(error::ErrorGone("copy plan changed"));
        }
    }
    Ok((surface, indexed))
}

fn copyable(
    indexed: &crate::copy_surface::Indexed,
) -> Result<&pharos_transcode::copy_surface::CopySource, actix_web::Error> {
    match &indexed.verdict {
        pharos_transcode::copy_surface::CopyIndexVerdict::Copyable(s) => Ok(s),
        pharos_transcode::copy_surface::CopyIndexVerdict::Refused(_) => {
            Err(error::ErrorNotFound("source is not copyable"))
        }
    }
}

/// Whether the master may offer the copy surface to this session, judged on
/// the same segment options the encode surface would use, before any index.
async fn copy_blocker(
    state: &AppState,
    req: &HttpRequest,
    hls: &HlsItem,
    item: &pharos_core::MediaItem,
    bitrate_cap: Option<u64>,
) -> Option<crate::copy_surface::CopyBlocker> {
    if let Some(b) = copy_source_blocker(
        !hls.parts.is_empty(),
        hls.video_codec.as_deref(),
        hls.source_bitrate_bps,
        bitrate_cap,
    ) {
        return Some(b);
    }
    let sub = super::items::query_param(req.query_string(), "SubtitleStreamIndex")
        .and_then(|v| v.parse::<i64>().ok())
        .and_then(|i| u32::try_from(i).ok());
    let opts = fmp4_segment_opts(state, req, item, 0, SegmentVideo::H264, None, sub).await;
    copy_opts_blocker(&opts)
}

/// The source facts that keep a session off the copy surface: one ladder
/// over split parts, a codec other than H.264, or a cap below the source's
/// bitrate (or a cap on a source of unknown bitrate).
fn copy_source_blocker(
    split_parts: bool,
    video_codec: Option<&str>,
    source_bitrate_bps: Option<u64>,
    bitrate_cap: Option<u64>,
) -> Option<crate::copy_surface::CopyBlocker> {
    use crate::copy_surface::CopyBlocker;
    if split_parts {
        return Some(CopyBlocker::SplitParts);
    }
    if video_codec != Some("h264") {
        return Some(CopyBlocker::Codec);
    }
    if bitrate_cap.is_some_and(|cap| source_bitrate_bps.is_none_or(|src| cap < src)) {
        return Some(CopyBlocker::BitrateCap);
    }
    None
}

/// The encode options that keep a session off the copy surface: anything
/// that changes the frames.
fn copy_opts_blocker(opts: &SegmentOpts) -> Option<crate::copy_surface::CopyBlocker> {
    use crate::copy_surface::CopyBlocker;
    if opts.burn_subtitle_stream_index.is_some() {
        return Some(CopyBlocker::Burn);
    }
    if opts.output_size.is_some() {
        return Some(CopyBlocker::OutputSize);
    }
    if opts.stereo_output != pharos_transcode::options::StereoOutput::Preserve {
        return Some(CopyBlocker::Stereo);
    }
    if opts.tonemap != pharos_transcode::options::Tonemap::Off {
        return Some(CopyBlocker::Tonemap);
    }
    None
}

/// The copy rung the master lists in place of the h264cmaf main variant.
struct CopyMain {
    codecs: String,
    bandwidth: u64,
    token: String,
}

/// Decide, record and log whether this master offers the copy surface.
async fn copy_main_for(
    state: &AppState,
    req: &HttpRequest,
    user: &pharos_core::User,
    hls: &HlsItem,
    demuxed_h264: bool,
    bitrate_cap: Option<u64>,
) -> Option<CopyMain> {
    use crate::copy_surface::{CopyBlocker, CopyDecision, MASTER_INDEX_WAIT};
    let surface = state.copy_surface.as_ref()?;
    if super::items::query_param(req.query_string(), "copy") != Some("1") {
        return None;
    }
    let mut main = None;
    let decision = if !demuxed_h264 {
        CopyDecision::Blocked(CopyBlocker::NotCmaf)
    } else {
        match fetch_req_item(state, req, user, hls.media_id).await {
            Err(_) => CopyDecision::IndexError("item_lookup"),
            Ok(item) => match copy_blocker(state, req, hls, &item, bitrate_cap).await {
                Some(b) => CopyDecision::Blocked(b),
                None => match surface.index_within(&hls.path, MASTER_INDEX_WAIT).await {
                    None => CopyDecision::IndexTimeout,
                    Some(Err(e)) => CopyDecision::IndexError(e.label()),
                    Some(Ok(indexed)) => match &indexed.verdict {
                        pharos_transcode::copy_surface::CopyIndexVerdict::Refused(r) => {
                            CopyDecision::Refused(r.label())
                        }
                        pharos_transcode::copy_surface::CopyIndexVerdict::Copyable(s) => {
                            match pharos_transcode::copy_fmp4::codecs_string(&s.track.avcc) {
                                Ok(video) => {
                                    main = Some(CopyMain {
                                        codecs: format!("{video},opus"),
                                        bandwidth: hls
                                            .source_bitrate_bps
                                            .unwrap_or_else(|| target_video_bitrate(None))
                                            + 128_000,
                                        token: indexed.token.clone(),
                                    });
                                    CopyDecision::Copy
                                }
                                Err(_) => CopyDecision::Refused("not_avcc"),
                            }
                        }
                    },
                },
            },
        }
    };
    decision.record();
    tracing::info!(
        media.id = hls.media_id,
        copy.verdict = decision.verdict(),
        copy.reason = decision.reason(),
        copy.video_codec = hls.video_codec.as_deref().unwrap_or("unknown"),
        copy.source_bitrate_bps = hls.source_bitrate_bps,
        copy.bitrate_cap = bitrate_cap,
        copy.token = main.as_ref().map_or("none", |m| m.token.as_str()),
        "copy surface: master decision"
    );
    main
}

/// `GET /videos/{id}/h264copy/main.m3u8` — the copy rung's media playlist:
/// one segment per plan range, each EXTINF its own length (spec 041).
async fn h264copy_variant(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    let id = path.into_inner();
    let item = load_hls_item(&state, &req, &user.0, &id).await?;
    let (_, indexed) = copy_source(&state, &req, &item.path, true).await?;
    let source = copyable(&indexed)?;
    let qs = format!(
        "{}&{COPY_TOKEN_PARAM}={}",
        rendition_qs(&req, &item.path, item.edition.as_deref()),
        indexed.token
    );
    let body = render_copy_playlist(
        &source.plan,
        &format!("/videos/{id}/h264copy"),
        &qs,
        cache_epoch_for(&state, item.media_id),
        resume_offset_secs(&req),
    );
    Ok(HttpResponse::Ok()
        .content_type("application/vnd.apple.mpegurl")
        .insert_header(playlist_cache_control(false))
        .body(body))
}

fn render_copy_playlist(
    plan: &pharos_core::copy_plan::CopyPlan,
    base: &str,
    qs: &str,
    cache_epoch: u32,
    start_offset_secs: Option<f64>,
) -> String {
    let scale = f64::from(plan.timescale);
    let mut body = String::with_capacity(256 + plan.segments.len() * 72);
    body.push_str("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    body.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    body.push_str(&format!(
        "#EXT-X-TARGETDURATION:{}\n",
        plan.target_duration_secs()
    ));
    let init = with_cache_epoch(&format!("{base}/init.mp4?{qs}"), cache_epoch);
    body.push_str(&format!("#EXT-X-MAP:URI=\"{init}\"\n"));
    if let Some(secs) = start_offset_secs {
        body.push_str(&format!("#EXT-X-START:TIME-OFFSET={secs:.3},PRECISE=YES\n"));
    }
    body.push_str("#EXT-X-MEDIA-SEQUENCE:0\n");
    for (i, seg) in plan.segments.iter().enumerate() {
        let len = (seg.end - seg.start) as f64 / scale;
        body.push_str(&format!("#EXTINF:{len:.3},\n"));
        body.push_str(&with_cache_epoch(
            &format!("{base}/{i}.m4s?{qs}"),
            cache_epoch,
        ));
        body.push('\n');
    }
    body.push_str("#EXT-X-ENDLIST\n");
    body
}

/// `GET /videos/{id}/h264copy/init.mp4` — `ftyp` + `moov` built from the
/// source's own `avcC`.
async fn h264copy_init(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<String>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let id_num: u64 = pharos_jellyfin_api::dto::parse_item_id(&path.into_inner())
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    let item = fetch_req_item(&state, &req, &user.0, id_num).await?;
    check_session(
        &state,
        q.play_session_id.as_deref(),
        GoneRoute::CopyInit,
        None,
    )
    .await?;
    let (_, indexed) = copy_source(&state, &req, &item.path, true).await?;
    let source = copyable(&indexed)?;
    let init = pharos_transcode::copy_fmp4::init_segment(&source.track)
        .map_err(|e| error::ErrorInternalServerError(format!("copy init: {e}")))?;
    Ok(HttpResponse::Ok()
        .content_type("video/mp4")
        .insert_header((
            actix_web::http::header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        ))
        .body(init))
}

/// `GET /videos/{id}/h264copy/{seg}.m4s` — plan range `seg` of the source's
/// video, packets unchanged. Never encodes, so it starts no prefetch either.
async fn h264copy_segment(
    state: web::Data<AppState>,
    user: PlaybackUser,
    req: HttpRequest,
    path: web::Path<(String, u32)>,
    q: CiQuery<SegmentQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let (id, seg) = path.into_inner();
    let id_num: u64 = pharos_jellyfin_api::dto::parse_item_id(&id)
        .ok_or_else(|| error::ErrorBadRequest("invalid id"))?;
    state.note_playback_activity();
    let item = fetch_req_item(&state, &req, &user.0, id_num).await?;
    check_session(
        &state,
        q.play_session_id.as_deref(),
        GoneRoute::CopySegment,
        Some(seg),
    )
    .await?;
    let (surface, indexed) = copy_source(&state, &req, &item.path, true).await?;
    let source = copyable(&indexed)?;
    let segments = &source.plan.segments;
    let Some(range) = segments.get(seg as usize).copied() else {
        return Err(error::ErrorNotFound("segment index past end of plan"));
    };
    let start_secs = range.start as f64 / f64::from(source.plan.timescale);
    crate::session_start::note_session_start(
        &state.session_starts,
        q.play_session_id.as_deref(),
        id_num,
        seg,
        u32::try_from(segments.len()).ok(),
        start_secs,
        COPY_SURFACE,
    );
    crate::session_start::note_segment_serve(
        &state.segment_refetches,
        q.play_session_id.as_deref(),
        id_num,
        seg,
        COPY_SURFACE,
    );
    let last = seg as usize + 1 == segments.len();
    let started = std::time::Instant::now();
    match surface.segment(&indexed, seg, range, last).await {
        Ok((bytes, report)) => {
            let elapsed = started.elapsed();
            crate::copy_surface::record_segment("served", "ok", elapsed);
            tracing::info!(
                media.id = id_num,
                seg,
                packets = report.packets,
                bytes = report.bytes,
                read_ms = elapsed.as_millis() as u64,
                copy.token = %indexed.token,
                "copy surface: segment served"
            );
            Ok(HttpResponse::Ok()
                .content_type(Container::Fmp4.content_type())
                .insert_header((
                    actix_web::http::header::CACHE_CONTROL,
                    "private, max-age=31536000, immutable",
                ))
                .body(bytes))
        }
        Err(e) => {
            let elapsed = started.elapsed();
            crate::copy_surface::record_segment("failed", e.label(), elapsed);
            tracing::warn!(
                media.id = id_num,
                seg,
                reason = e.label(),
                error = %e,
                read_ms = elapsed.as_millis() as u64,
                copy.token = %indexed.token,
                "copy surface: segment failed"
            );
            // A segment the worker read and refused breaks the copy rule for
            // this file: later playbacks get the encode surface.
            if let crate::copy_surface::CopyError::Source(detail) = &e {
                surface
                    .refuse(
                        &item.path,
                        pharos_transcode::copy_surface::CopyRefusal::Segment {
                            seg: seg as usize,
                            detail: detail.clone(),
                        },
                    )
                    .await;
            }
            // The plan this URL names no longer matches the file, as when the
            // token check fails: the client refetches the playlist.
            if let crate::copy_surface::CopyError::Changed(_) = &e {
                return Err(error::ErrorGone("copy plan changed"));
            }
            Err(error::ErrorInternalServerError(format!(
                "copy seg {seg}: {e}"
            )))
        }
    }
}

/// Cap on the hardware-encode prefetch depth (~36 s of content at 6 s
/// segments). Deep enough that a rebuffer / >1× catch-up lands in cache, but
/// bounded so one viewer's speculative warm never monopolises the GPU: at
/// `budget − 2` this always leaves ≥2 sessions for the live segment + a second
/// stream, and the scheduler's per-device semaphore + CPU fallback cap actual
/// concurrency regardless.
const HW_PREFETCH_MAX_AHEAD: u32 = 6;

/// Segments to speculatively transcode ahead of the one just requested. A
/// client draining its buffer fast — or playing at >1x — then finds the next
/// segments already warm in the cache instead of stalling on an on-demand
/// transcode. This decouples the client's consumption rate from the encoder's
/// per-segment latency: at 4x, 6s of content is consumed every 1.5s, but with
/// a few segments pipelined ahead the player never waits. Prefetch jobs queue
/// on the SAME scheduler as live segments, and the per-key single-flight in
/// `HlsSegmentCache` coalesces a prefetch with the client's own eventual
/// request — so a segment is never transcoded twice and a live request that
/// catches up simply awaits the in-flight prefetch.
///
/// `hw_budget` is `Some(sessions)` when THIS stream hardware-encodes (the
/// server has a usable GPU AND the target codec is one it hardware-encodes) —
/// then the depth scales on the GPU's trial-probed concurrent-session budget,
/// which sustains several× realtime, so a deeper buffer builds fast and stays
/// ahead. `None` (software encode, or CPU-only box) keeps the conservative
/// CPU-thread-budget depth: every software video segment (VP9 AND x264/x265)
/// runs `sw_encode_threads()` (≈4) threads and auto-threads across the box, so
/// admitting more than `cores/threads` (`default_cpu_permits`) racing encodes
/// drives every segment BELOW realtime (the measured parallel-small-encodes
/// trap: 5 concurrent encodes on a 16-core box ran 2-3.6 s/segment vs the
/// ~0.6 s single-stream benchmark).
///
/// Both branches reserve ~2 slots (live segment + audio/trickplay/second
/// viewer) and floor at 1 so a tiny box still pipelines one ahead. The old
/// depth was pinned to `default_cpu_permits` even when a GPU did the encoding —
/// so a strong-GPU / few-core box warmed only 1 ahead despite ample capacity.
fn segment_prefetch_ahead(hw_budget: Option<u32>) -> u32 {
    match hw_budget {
        Some(sessions) => sessions.saturating_sub(2).clamp(1, HW_PREFETCH_MAX_AHEAD),
        None => {
            let permits = pharos_transcode::device::default_cpu_permits() as u32;
            permits.saturating_sub(2).clamp(1, 4)
        }
    }
}

/// The hardware session budget the prefetch depth may scale on, or `None` for
/// the CPU depth.
///
/// The pin wins when there is one: a rendition pinned to the CPU prefetches
/// at the CPU depth however capable the GPU is, because every one of those
/// speculative segments will run on the CPU beside the client's own — measured
/// 2026-09-06 as a CPU-pinned CMAF rendition warming 6 ahead on 4 permits,
/// `peer_jobs 5` on the segment the viewer was waiting for (B219). A rendition
/// pinned to hardware, or an unpinned one whose codec hardware-encodes, scales
/// on the budget as before.
fn prefetch_hw_budget(
    pinned: Option<pharos_transcode::protocol::DeviceId>,
    hw_capable: bool,
    hw_session_budget: usize,
) -> Option<u32> {
    use pharos_transcode::protocol::DeviceId;
    let on_hardware = match pinned {
        Some(DeviceId::Cpu) => false,
        Some(DeviceId::Hw { .. }) => true,
        None => hw_capable,
    };
    (on_hardware && hw_session_budget > 0).then_some(hw_session_budget as u32)
}

/// Validate a source's `frame_rate_mille` into a usable [`pharos_core::FrameRate`].
///
/// This is the ONE place the untrusted scalar is turned into a validated rate.
/// Everything downstream works in exact frames, so it cannot re-derive a subtly
/// different grid — and an implausible scalar (the MPEG-TS 90 kHz container
/// clock, which a probe with no `avg_frame_rate` falls back to) is rejected
/// here instead of flattening the frame snap into a no-op. `None` — no usable
/// rate — means there is no frame grid to snap to.
fn source_frame_rate(fps_mille: Option<u32>) -> Option<pharos_core::FrameRate> {
    fps_mille.and_then(pharos_core::FrameRate::from_mille)
}

/// The `(start, duration)` of segment `seg` in seconds, both frame-aligned so
/// consecutive segments butt-join exactly (segment N ends where N+1 begins),
/// and each pulled back half a frame so a source frame sitting microseconds
/// below a boundary cannot fall between two segments (see
/// [`super::seek::segment_seek_bias`] — that gap silently dropped a frame at
/// nearly every boundary). Playlist and encoder both read this, so they cannot
/// describe different windows.
fn segment_time_range(seg: u32, fps_mille: Option<u32>) -> (f64, f64) {
    super::seek::segment_range(seg, source_frame_rate(fps_mille))
}

/// One VOD playlist's worth of `(index, start, duration)`, straight off the
/// canonical [`SegmentGrid`](super::seek::SegmentGrid).
///
/// The four playlist builders each used to re-derive `ceil(duration / 6)` and
/// re-apply the tail clamp inline. That is four copies of the grid a fifth
/// place (the segment handler) also computes — the same duplication that let
/// the encoder and the playlist drift apart in the first place. Going through
/// `SegmentGrid` means every playlist enumerates exactly the segments the
/// bounds check will accept and advertises exactly the window the encoder is
/// One VOD media playlist, rendered once for every delivery surface.
///
/// The four surfaces (mpegts `hls1`, VP9 CMAF, h264 CMAF, and the separate
/// audio rendition) each used to build their own body. The tags are identical
/// apart from the fields below, so every copy was a place for a tag to be
/// added to three playlists and forgotten in the fourth.
struct MediaPlaylist<'a> {
    version: u8,
    independent_segments: bool,
    /// `#EXT-X-MAP` init URI. `Some` for the fMP4 surfaces; `None` for
    /// mpegts, which is self-initialising.
    init_uri: Option<String>,
    /// `#EXT-X-START` resume hint, when the surface advertises one.
    start_offset_secs: Option<f64>,
    /// This item's cache epoch (T121). Zero — an item never purged, i.e. almost
    /// all of them — emits no parameter at all, so an untouched library's URLs
    /// stay byte-identical to what they were before this existed.
    cache_epoch: u32,
    segment_uri: &'a dyn Fn(u32) -> String,
    /// Spec 037 — a split film's later parts, each listed after a
    /// discontinuity with its own init and segments (V1154).
    parts: Vec<PlaylistPart<'a>>,
}

/// One later part of a split film in its film's media playlist.
struct PlaylistPart<'a> {
    duration_secs: f64,
    frame_rate_mille: Option<u32>,
    init_uri: Option<String>,
    segment_uri: Box<dyn Fn(u32) -> String + 'a>,
}

/// This item's cache epoch, or 0 when there is no cache attached.
fn cache_epoch_for(state: &AppState, media_id: u64) -> u32 {
    state.hls.as_ref().map_or(0, |c| c.item_epoch(media_id))
}

/// Stamp a URI with the item's cache epoch.
///
/// Segments go out `immutable`, so a client that cached a bad one cannot be
/// made to drop it by any server-side action — the URL itself has to change
/// (T121). Applied HERE rather than in each of the surfaces' `segment_uri`
/// closures because there are several and one missed closure is a surface
/// whose poisoned segments are unrecoverable.
fn with_cache_epoch(uri: &str, epoch: u32) -> String {
    if epoch == 0 {
        return uri.to_string();
    }
    let sep = if uri.contains('?') { '&' } else { '?' };
    format!("{uri}{sep}e={epoch}")
}

impl MediaPlaylist<'_> {
    /// Enumerate exactly the segments the grid defines — the same call the
    /// segment bounds check makes, so a playlist can never advertise a
    /// segment the server would 404.
    fn render(&self, duration_secs: f64, frame_rate_mille: Option<u32>) -> String {
        let segments: Vec<(u32, f64, f64)> =
            playlist_segments(duration_secs, frame_rate_mille).collect();
        let mut body = String::with_capacity(256 + segments.len() * 72);
        body.push_str("#EXTM3U\n");
        body.push_str(&format!("#EXT-X-VERSION:{}\n", self.version));
        if self.independent_segments {
            body.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
        }
        body.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
        body.push_str(&format!(
            "#EXT-X-TARGETDURATION:{}\n",
            SEGMENT_SECONDS as u32
        ));
        // fMP4 requires the init segment be declared before any media.
        if let Some(uri) = &self.init_uri {
            // The init is immutable and cached exactly like a segment, so it
            // has to move with the epoch too — a stale init under fresh
            // segments is its own decode failure.
            let uri = with_cache_epoch(uri, self.cache_epoch);
            body.push_str(&format!("#EXT-X-MAP:URI=\"{uri}\"\n"));
        }
        if let Some(secs) = self.start_offset_secs {
            body.push_str(&format!("#EXT-X-START:TIME-OFFSET={secs:.3},PRECISE=YES\n"));
        }
        body.push_str("#EXT-X-MEDIA-SEQUENCE:0\n");
        for (seg, _start, len) in segments {
            // Frame-aligned duration matching the transcoder's actual cut
            // points, clamped by the remaining media at the tail. A fixed 6.0
            // drifts against the real timeline on a non-integer-fps source and
            // desyncs A/V over a long title.
            body.push_str(&format!("#EXTINF:{len:.3},\n"));
            body.push_str(&with_cache_epoch(
                &(self.segment_uri)(seg),
                self.cache_epoch,
            ));
            body.push('\n');
        }
        // Each part's segments run on its own file's timeline, so the player
        // is told the timestamps restart (and, for fMP4, given the part's own
        // init, since its codec setup may differ).
        for part in &self.parts {
            body.push_str("#EXT-X-DISCONTINUITY\n");
            if let Some(uri) = &part.init_uri {
                let uri = with_cache_epoch(uri, self.cache_epoch);
                body.push_str(&format!("#EXT-X-MAP:URI=\"{uri}\"\n"));
            }
            for (seg, _start, len) in playlist_segments(part.duration_secs, part.frame_rate_mille) {
                body.push_str(&format!("#EXTINF:{len:.3},\n"));
                body.push_str(&with_cache_epoch(
                    &(part.segment_uri)(seg),
                    self.cache_epoch,
                ));
                body.push('\n');
            }
        }
        body.push_str("#EXT-X-ENDLIST\n");
        body
    }
}

/// The `#EXT-X-START` resume hint a playlist should advertise, from the
/// `StartTimeTicks` the client embedded in the playlist URL. `None` when it
/// asked for the beginning, so the tag is simply absent.
fn resume_offset_secs(req: &HttpRequest) -> Option<f64> {
    let ticks = parse_start_time_ticks_qs(req.query_string());
    (ticks > 0).then(|| Ticks(ticks).seconds())
}

/// handed.
fn playlist_segments(
    duration_secs: f64,
    fps_mille: Option<u32>,
) -> impl Iterator<Item = (u32, f64, f64)> {
    let grid = super::seek::SegmentGrid::new(duration_secs, fps_mille);
    (0..grid.count()).filter_map(move |i| {
        let idx = grid.checked(i)?;
        let (start, dur) = grid.frame_snapped_range(idx);
        Some((i, start, dur))
    })
}

/// The segment indices to prefetch after serving `base_seg`: the next
/// [`segment_prefetch_ahead`], stopping at `total_segs` (exclusive) when the
/// item's length is known so we never queue a past-EOF transcode. `None`
/// total = length unknown → prefetch the full window optimistically.
fn prefetch_target_segments(base_seg: u32, total_segs: Option<u32>, ahead_count: u32) -> Vec<u32> {
    let mut out = Vec::new();
    for ahead in 1..=ahead_count {
        let seg = base_seg.saturating_add(ahead);
        if total_segs.is_some_and(|total| seg >= total) {
            break;
        }
        out.push(seg);
    }
    out
}

/// Fire-and-forget warm of the next [`segment_prefetch_ahead`] segments into
/// the HLS cache, using the same `opts` (audio/subtitle/bitrate/codec) as the
/// segment just served — only the start position advances. No-op without a
/// cache; bounded by the item's total segment count (from its probed
/// duration) so it never transcodes past EOF.
/// T87 — SyncPlay seek prewarm: start transcoding the segments at
/// `position_ms` for EVERY play session currently streaming `media_id`, each
/// with its own recorded variant (audio pick, burned sub, codec). Called the
/// moment `/SyncPlay/Seek` is dispatched — the server knows the target
/// seconds before any client applies the command at `When` and asks for
/// data, so the slowest member's segments are cooking (or done) by then.
/// VP9 sessions also get their audio-rendition session pre-seeked (B42).
pub(super) fn prewarm_group_seek(state: &web::Data<AppState>, media_id: u64, position_ms: u64) {
    let state = state.clone();
    actix_web::rt::spawn(async move {
        let hints = state.segment_opts_for_media(media_id);
        if hints.is_empty() {
            return;
        }
        // Members may be playing different grouped editions of the item, and
        // each edition is its own file with its own probe and cache key.
        let mut by_edition: std::collections::BTreeMap<Option<String>, Vec<(String, SegmentOpts)>> =
            std::collections::BTreeMap::new();
        for (play_session_id, hint) in hints {
            by_edition
                .entry(hint.edition)
                .or_default()
                .push((play_session_id, hint.opts));
        }
        for (edition, variants) in by_edition {
            let source_id = edition
                .as_deref()
                .map(|e| format!("{}-{e}", pharos_jellyfin_api::dto::wire_item_id(media_id)));
            let Ok(item) = super::media_source::load_named(
                &state,
                super::media_source::Route::Prewarm,
                media_id,
                source_id.as_deref(),
            )
            .await
            else {
                continue;
            };
            prewarm_group_seek_source(&state, item, variants, position_ms).await;
        }
    });
}

/// [`prewarm_group_seek`] for the members playing one file of the item.
async fn prewarm_group_seek_source(
    state: &web::Data<AppState>,
    item: pharos_core::MediaItem,
    variants: Vec<(String, SegmentOpts)>,
    position_ms: u64,
) {
    let media_id = item.id;
    let target = (position_ms as f64 / (SEGMENT_SECONDS * 1000.0)) as u32;
    tracing::info!(
        media.id = media_id,
        target_seg = target,
        variants = variants.len(),
        prewarm.source = prewarm_source_label(&item),
        prewarm.edition = item.edition.as_deref().unwrap_or_default(),
        "syncplay seek prewarm: warming target segments"
    );
    let total_segs = item
        .probe
        .duration_ms
        .map(|ms| ((ms as f64) / (SEGMENT_SECONDS * 1000.0)).ceil() as u32)
        .unwrap_or(u32::MAX);
    for (play_session_id, opts) in variants {
        // Same derivation as the segment handler's own `StreamKey::of`, so
        // this prewarm is attributed to the member it is for and lands on
        // that member's playhead rather than in the scheduler's
        // no-known-stream bucket.
        let stream = StreamKey::of(&play_session_id);
        // Warm the LANDING segment and the two behind it, directly (the
        // regular prefetch helper only warms base+1.. on the assumption
        // the base itself is being served — here nothing serves it yet).
        for seg in target..(target + 3).min(total_segs) {
            let state = state.clone();
            let item = item.clone();
            let mut o = opts.clone();
            let (start_secs, dur_secs) = segment_time_range(seg, item.probe.frame_rate_mille);
            o.window = pharos_core::SegmentWindow::for_segment(
                seg,
                source_frame_rate(item.probe.frame_rate_mille),
                item.probe.duration_ms.map(|ms| ms as f64 / 1000.0),
            );
            actix_web::rt::spawn(async move {
                // B46 — gate per TARGET segment (the hinted opts carry the
                // hinting segment's burn decision, not this one's).
                gate_image_sub_burn(&state, &item, &mut o, start_secs, dur_secs).await;
                let Some(cache) = state.hls.as_ref() else {
                    return;
                };
                let _ = cache
                    .segment_bytes_keyed(
                        item.id,
                        seg,
                        o.audio_source_stream_index,
                        o.burn_subtitle_stream_index,
                        &item.path,
                        item.edition.as_deref(),
                        &o,
                        JobClass::Background,
                        stream,
                        // The group has been told to go here; the member
                        // just has not applied it yet. If nothing has been
                        // recorded for this member's stream, the seek
                        // target is the best statement of where it is.
                        PlayheadSeed::StatesTheStart,
                    )
                    .await;
            });
        }
        // VP9 (fMP4) sessions: pre-seek the audio-rendition session too —
        // its whole-file encoder is what stalled deep seeks (B42).
        if matches!(opts.container, SegmentContainer::Fmp4) {
            if let Some(cache) = state.hls.as_ref() {
                let _ = cache
                    .ensure_audio_hls_covering(
                        &item.path,
                        item.edition.as_deref(),
                        media_id,
                        opts.audio_source_stream_index,
                        Some(128_000),
                        target,
                    )
                    .await;
            }
        }
    }
}

/// Which file a prewarm is warming, for its log line: a grouped edition's own
/// file warms under a different cache key from the item's.
fn prewarm_source_label(item: &pharos_core::MediaItem) -> &'static str {
    match item.edition {
        Some(_) => super::media_source::Served::Alternate.label(),
        None => super::media_source::Served::Primary.label(),
    }
}

/// How many segments the cold-start prewarm warms into the cache at
/// PlaybackInfo time, starting AT THE POSITION PLAYBACK WILL BEGIN. A player
/// needs a few buffered segments before it starts, and that first segment is
/// otherwise the FIRST time anything spawns ffmpeg and opens the (often large,
/// NFS-backed) source — a cold hit that overran hls.js's fragment-load timeout
/// and stalled the very start of playback. Three covers hls.js's initial
/// buffer; the on-demand prefetch takes over from there (it only ever warms the
/// segments after the base, never the base itself).
const COLD_START_PREWARM_SEGS: u32 = 3;

/// The segment the cold-start prewarm should begin at, for a resume position in
/// Jellyfin ticks (100 ns).
///
/// B136 — this used to be hardcoded to 0, which is right only for a title
/// started from the beginning. On a RESUME the client's first request is for
/// the segment containing the resume point, so warming 0..3 warmed three
/// segments nobody would fetch and left the one that gates playback cold: the
/// prewarm did not merely miss, it inverted — the stall it exists to prevent
/// landed on exactly the request it was meant to cover. Measured live: a viewer
/// resuming at 91.9 min had segments 0, 1 and 2 warmed while playback began at
/// segment 918. Episodic viewing is mostly resumes, so this was the common
/// case, not the edge one.
///
/// Resolved through [`pharos_core::SegmentGrid`] — the same grid the playlist
/// enumerates and `serve_segment` keys on — rather than by dividing here, so
/// the prewarmed index cannot drift from the one the client asks for. A
/// position at or past the end resolves to `None` and warms nothing: there is
/// no segment to warm, and clamping to the last one would warm bytes the client
/// will never request.
fn prewarm_base_segment(
    resume_ticks: u64,
    duration_ms: Option<u64>,
    frame_rate_mille: Option<u32>,
) -> Option<u32> {
    if resume_ticks == 0 {
        return Some(0);
    }
    // Without a duration there is no grid to bound against; starting from 0
    // would be actively wrong for a resume, so decline rather than guess.
    let duration_secs = duration_ms? as f64 / 1000.0;
    let grid = pharos_core::SegmentGrid::new(duration_secs, frame_rate_mille);
    grid.resolve(resume_ticks as f64 / 1e7).map(|i| i.get())
}

/// Which negotiation asked for a cold-start prewarm. The label is a stable
/// log value (`prewarm.route`), so a query can tell the Jellyfin
/// `PlaybackInfo` prewarm from the native RPC grant's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrewarmRoute {
    Jellyfin,
    Native,
}

impl PrewarmRoute {
    pub(crate) fn label(self) -> &'static str {
        match self {
            PrewarmRoute::Jellyfin => "jellyfin",
            PrewarmRoute::Native => "native",
        }
    }
}

/// One negotiation's facts a cold-start prewarm is derived from.
pub(crate) struct NegotiatedPrewarm<'a> {
    pub route: PrewarmRoute,
    pub media_id: u64,
    pub negotiated: &'a crate::services::playback::Negotiated,
    /// The URL the client was handed, `None` for a direct playback.
    pub transcoding_url: Option<&'a str>,
    /// The codecs that URL's master advertises, best first.
    pub renditions: &'a [String],
    pub probe: &'a pharos_core::MediaProbe,
    pub holder: pharos_core::SessionHolder,
    pub play_session_id: &'a str,
    pub resume_ticks: u64,
    /// Whether the client fetches the master as a browser (a `Mozilla` user
    /// agent), which decides between the demuxed CMAF and the mpegts master.
    pub fetches_as_browser: bool,
    pub is_audio: bool,
    /// The edition negotiated, `None` for the primary file.
    pub media_source_id: Option<String>,
}

/// Why a negotiation did not start a cold-start prewarm, for the skip log.
fn prewarm_skip_reason(
    transcoding_url: Option<&str>,
    renditions: &[String],
) -> Option<&'static str> {
    match transcoding_url {
        None => Some("no_transcoding_url"),
        Some(u) if !u.contains("/master.m3u8") => Some("not_hls_master"),
        Some(_) if !renditions.first().is_some_and(|c| c == "h264") => Some("not_h264_first"),
        Some(_) => None,
    }
}

/// Cold-start prewarm for a negotiated playback, shared by the Jellyfin
/// `PlaybackInfo` route and the native RPC grant so both derive the warmed
/// keys from the URL the client is handed, the way its requests will.
///
/// Only when h264 is the rung the client actually starts on (a vp9-first
/// client never touches `/hls1/main`). Every decision to skip is logged with
/// its reason, so a playback that paid the cold encode says why.
pub(crate) fn prewarm_negotiated(state: &web::Data<AppState>, p: NegotiatedPrewarm<'_>) {
    use crate::api::jellyfin::device_profile::Decision;
    // The selected text subtitle is fetched by the player right after it
    // starts; extracting it now, whatever the video rung, takes the whole-source
    // demux off that first fetch. A track the client cannot render is burned
    // into the video instead and never fetched.
    if let Some(idx) = p
        .transcoding_url
        .and_then(|u| super::items::query_param(u, "SubtitleStreamIndex"))
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|i| !p.negotiated.burn_text_indices.contains(i))
    {
        super::subtitles::warm_selected_subtitle(state, p.media_id, p.media_source_id.clone(), idx);
    }
    if let Some(reason) = prewarm_skip_reason(p.transcoding_url, p.renditions) {
        tracing::info!(
            media.id = p.media_id,
            prewarm.route = p.route.label(),
            prewarm.skip_reason = reason,
            first_rendition = p.renditions.first().map_or("none", String::as_str),
            "cold-start prewarm: skipped"
        );
        return;
    }
    // The master URL carries the track picks the segments will ask for.
    let url = p.transcoding_url.unwrap_or_default();
    let audio_idx =
        super::items::query_param(url, "AudioStreamIndex").and_then(|v| v.parse::<u32>().ok());
    let sub_idx = super::items::query_param(url, "SubtitleStreamIndex")
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|&i| i >= 0)
        .map(|i| i as u32);
    let video_bitrate_cap = match &p.negotiated.decision {
        Decision::Transcode {
            max_video_bitrate_bps,
            ..
        } => *max_video_bitrate_bps,
        _ => p.negotiated.remote_ceiling,
    };
    prewarm_cold_start(
        state,
        p.route,
        crate::transcode_sessions::TranscodeSession {
            media_id: p.media_id,
            decision: p.negotiated.decision.clone(),
            source_probe: p.probe.clone(),
            // The ONLY request on which this client's SubtitleProfiles are
            // visible. Every segment URL it fetches later carries a bare
            // SubtitleStreamIndex, so without carrying the verdict forward
            // the segment handler must assume each one needs burning.
            burn_subtitle_indices: p.negotiated.burn_text_indices.clone(),
            holder: p.holder,
        },
        p.play_session_id,
        audio_idx,
        sub_idx,
        video_bitrate_cap,
        // The bounds the URL carries, so the prewarmed segments are keyed
        // by the size the client's own requests will plan.
        super::output_size::qs_size_limits(url),
        // B136 — warm the segments playback will actually START on. This is
        // the same value that rides `start_position_ticks` in the response
        // (and, for native players, `StartTimeTicks` on the transcoding
        // URL), so the prewarm covers the client's first request on a
        // resume instead of warming the opening it will never fetch.
        p.resume_ticks,
        // B139 — and warm the CONTAINER it will fetch. This mirrors
        // `master_playlist`'s `demuxed_h264` exactly: a browser whose first
        // ranked rendition is h264 gets the demuxed all-fMP4 master and
        // never requests an mpegts segment. `renditions.first()` is what
        // `select_master_video` reads off the URL the client is handed, so
        // the two cannot disagree.
        p.fetches_as_browser && !p.is_audio,
        // The edition this response negotiated, or the prewarm reloads the
        // item's own file and warms segments under the primary's key.
        p.media_source_id,
        super::items::query_param(url, "copy") == Some("1"),
        qs_stereo_output(url.split_once('?').map_or("", |(_, q)| q)),
    );
}

/// The opts `fmp4_segment_opts` builds for the master, rebuilt from what the
/// prewarm holds: a 3D source asked for as mono, an HDR source, a burned
/// subtitle, or a size bound that shrinks the frame sends the master to the
/// encode surface, which then wants warming.
fn copy_prewarm_opts(
    item: &pharos_core::MediaItem,
    subtitle_stream_index: Option<u32>,
    bitrate_cap: Option<u64>,
    size_limits: pharos_transcode::SizeLimits,
    session_burn: &std::collections::BTreeSet<u32>,
    stereo_output: Option<pharos_transcode::StereoOutput>,
) -> SegmentOpts {
    let mut opts = fmp4_segment_opts_resolved(
        item,
        0,
        SegmentVideo::H264,
        subtitle_stream_index,
        bitrate_cap,
        Some(session_burn.clone()),
    );
    apply_output_size(&mut opts, &item.probe, size_limits, bitrate_cap.is_some());
    if let Some(so) = stereo_output {
        opts.stereo_output = so;
    }
    opts
}

/// Whether a prewarm may stand down because playback will start on the copy
/// surface (spec 041 FR-007). Only when nothing the master checks could send
/// this session to the encode surface; the index it awaits is the one the
/// master would otherwise wait on, so a skip also takes that off the critical
/// path. `None` means prewarm as usual.
async fn copy_prewarm_skip(
    state: &AppState,
    item: &pharos_core::MediaItem,
    subtitle_stream_index: Option<u32>,
    bitrate_cap: Option<u64>,
    size_limits: pharos_transcode::SizeLimits,
    session_burn: &std::collections::BTreeSet<u32>,
    stereo_output: Option<pharos_transcode::StereoOutput>,
) -> Option<String> {
    let surface = state.copy_surface.as_ref()?;
    if copy_source_blocker(
        !item.probe.parts().is_empty(),
        item.probe.video_codec.as_deref(),
        item.probe.bitrate_bps,
        bitrate_cap,
    )
    .is_some()
    {
        return None;
    }
    let opts = copy_prewarm_opts(
        item,
        subtitle_stream_index,
        bitrate_cap,
        size_limits,
        session_burn,
        stereo_output,
    );
    if copy_opts_blocker(&opts).is_some() {
        return None;
    }
    // The master stops waiting for the index after the same budget and serves
    // the encode surface, so a slower index must not cancel the warm-up.
    match surface
        .index_within(&item.path, crate::copy_surface::MASTER_INDEX_WAIT)
        .await
    {
        Some(Ok(indexed)) => match indexed.verdict {
            pharos_transcode::copy_surface::CopyIndexVerdict::Copyable(_) => {
                Some(indexed.token.clone())
            }
            pharos_transcode::copy_surface::CopyIndexVerdict::Refused(_) => None,
        },
        Some(Err(_)) | None => None,
    }
}

/// Cold-start prewarm: transcode the first [`COLD_START_PREWARM_SEGS`] h264/
/// mpegts `main`-rung segments into the HLS cache the moment PlaybackInfo
/// negotiates a transcode — seconds before the client (which first runs a
/// bitrate probe + intro/next-episode fetches) actually asks for segment 0.
/// By the time it does, the segments are already cached → no cold ffmpeg spawn
/// on the critical path, no first-fragment `fragLoadTimeOut`.
///
/// The opts are built EXACTLY as [`serve_segment`] builds them for the `main`
/// rung (variant `None`): `build_segment_opts(Some(session), …)` then the same
/// URL-carried `VideoBitrate` cap + clamp. `&VideoBitrate=` equals the
/// session's negotiated ceiling, so the two agree and the prewarmed bytes hit
/// the exact cache key the client's request keys on. No-op without a cache.
#[allow(clippy::too_many_arguments)]
fn prewarm_cold_start(
    state: &web::Data<AppState>,
    route: PrewarmRoute,
    session: crate::transcode_sessions::TranscodeSession,
    play_session_id: &str,
    audio_stream_index: Option<u32>,
    subtitle_stream_index: Option<u32>,
    video_bitrate_cap: Option<u64>,
    size_limits: pharos_transcode::SizeLimits,
    resume_ticks: u64,
    demuxed_cmaf: bool,
    media_source_id: Option<String>,
    copy_requested: bool,
    stereo_output: Option<pharos_transcode::StereoOutput>,
) {
    if state.hls.is_none() {
        tracing::info!(
            media.id = session.media_id,
            prewarm.route = route.label(),
            prewarm.skip_reason = "no_segment_cache",
            "cold-start prewarm: skipped"
        );
        return;
    }
    let media_id = session.media_id;
    let stream = StreamKey::of(play_session_id);
    let state = state.clone();
    actix_web::rt::spawn(async move {
        let item = match super::media_source::load_named(
            &state,
            super::media_source::Route::Prewarm,
            media_id,
            media_source_id.as_deref(),
        )
        .await
        {
            Ok(item) => item,
            Err(e) => {
                tracing::info!(
                    media.id = media_id,
                    prewarm.route = route.label(),
                    prewarm.skip_reason = "item_unloadable",
                    error = %e,
                    "cold-start prewarm: skipped"
                );
                return;
            }
        };
        if copy_requested && demuxed_cmaf {
            if let Some(token) = copy_prewarm_skip(
                &state,
                &item,
                subtitle_stream_index,
                // The master's cap: the session's, folded with the URL's.
                min_opt(decision_video_cap(&session.decision), video_bitrate_cap),
                size_limits,
                &session.burn_subtitle_indices,
                stereo_output,
            )
            .await
            {
                tracing::info!(
                    media.id = media_id,
                    prewarm.route = route.label(),
                    prewarm.skip_reason = "copy_surface",
                    copy.token = %token,
                    "cold-start prewarm: skipped"
                );
                return;
            }
        }
        let total_segs = item
            .probe
            .duration_ms
            .map(|ms| ((ms as f64) / (SEGMENT_SECONDS * 1000.0)).ceil() as u32)
            .unwrap_or(u32::MAX);
        // Where playback will actually START — not segment 0 unless the viewer
        // is starting from the beginning.
        let base = prewarm_base_segment(
            resume_ticks,
            item.probe.duration_ms,
            item.probe.frame_rate_mille,
        );
        let Some(base) = base else {
            tracing::info!(
                media.id = media_id,
                prewarm.route = route.label(),
                prewarm.skip_reason = "resume_off_grid",
                resume_ticks,
                duration_ms = item.probe.duration_ms,
                "cold-start prewarm: skipped"
            );
            return;
        };
        // V1365 — the init is cut from this stream's playhead. A prewarm whose
        // segments are all cache hits never submits, so the submission's own
        // seed would never land; say where the stream starts directly.
        if let Some(sched) = state.transcode_scheduler.as_ref() {
            sched.seed_playhead(stream, base);
        }
        // The prewarm's whole value is that it covers the segment the client
        // asks for first, so which segments it chose — and why — is the thing
        // worth being able to query. Silent before: a prewarm warming the wrong
        // end of the film looked exactly like one warming the right end.
        tracing::info!(
            media.id = media_id,
            prewarm.route = route.label(),
            resume_ticks,
            resume_secs = resume_ticks as f64 / 1e7,
            prewarm.base = base,
            prewarm.count = COLD_START_PREWARM_SEGS,
            prewarm.total_segs = total_segs,
            resumed = resume_ticks > 0,
            demuxed_cmaf,
            rendition = if demuxed_cmaf { "h264cmaf" } else { "mpegts" },
            prewarm.source = prewarm_source_label(&item),
            prewarm.edition = item.edition.as_deref().unwrap_or_default(),
            "cold-start prewarm: warming from the resume position"
        );
        // The same locator serve_segment keys on: a URL-backed item's stored
        // path is an identity, so warming under it would fill a key no client
        // request reads and hand ffmpeg a path it cannot open.
        let source = match transcode_source(&state, &item.path, true).await {
            Ok(source) => source,
            Err(e) => {
                tracing::info!(
                    media.id = media_id,
                    prewarm.route = route.label(),
                    prewarm.skip_reason = "source_unresolved",
                    error = %e,
                    "cold-start prewarm: skipped"
                );
                return;
            }
        };
        let session_cap = decision_video_cap(&session.decision);
        // B1373 — one at a time, base first. Run together, the three encodes
        // shared the GPU and the base segment the client waits on took ~3.5 s
        // instead of ~1.1 s alone.
        warm_in_order(
            base..(base + COLD_START_PREWARM_SEGS).min(total_segs),
            |seg| {
                let state = state.clone();
                let item = item.clone();
                let session = session.clone();
                let source = source.clone();
                async move {
                    let started = std::time::Instant::now();
                    let (start_secs, dur_secs) =
                        segment_time_range(seg, item.probe.frame_rate_mille);
                    // B139 — warm the rendition THIS client will actually fetch. A
                    // browser on h264 is served the demuxed all-fMP4 master and
                    // never requests an mpegts segment, so warming one spent three
                    // background encodes on bytes nobody would read AND left the
                    // cold ffmpeg spawn sitting on the first request the prewarm
                    // exists to cover — the same inversion as B136, by container
                    // rather than by position.
                    let mut opts = if demuxed_cmaf {
                        // Through the SAME function the CMAF route uses (V92): a
                        // key derived independently drifts from the key requested,
                        // and both paths just produce segments, so the drift is
                        // invisible.
                        fmp4_segment_opts_resolved(
                            &item,
                            seg,
                            SegmentVideo::H264,
                            subtitle_stream_index,
                            video_bitrate_cap,
                            Some(session.burn_subtitle_indices.clone()),
                        )
                    } else {
                        let mut opts = build_segment_opts(
                            Some(session),
                            &item,
                            seg,
                            audio_stream_index,
                            subtitle_stream_index,
                        );
                        // Mirror serve_segment's URL-carried VideoBitrate cap +
                        // clamp so the prewarmed key matches the client's eventual
                        // request. The CMAF arm needs no equivalent: its cap is
                        // folded in by `fmp4_segment_opts_resolved` itself.
                        if let (Some(cap), Some(cur)) = (video_bitrate_cap, opts.video_bitrate_bps)
                        {
                            opts.video_bitrate_bps =
                                Some(cur.min(cap).clamp(HLS_MIN_BITRATE_BPS, HLS_MAX_BITRATE_BPS));
                        }
                        opts
                    };
                    // serve_segment's downscale, planned by the same function from
                    // the same inputs: the URL's MaxWidth/MaxHeight and the session
                    // and URL bitrate caps.
                    let (limits, capped) =
                        output_size_bounds(size_limits, session_cap, video_bitrate_cap, None);
                    apply_output_size(&mut opts, &item.probe, limits, capped);
                    // Same per-segment burn gating serve_segment applies before the
                    // cache read (the burn index is part of the key).
                    gate_image_sub_burn(&state, &item, &mut opts, start_secs, dur_secs).await;
                    resolve_text_burn_assets(&state, &item, &mut opts).await;
                    let Some(cache) = state.hls.as_ref() else {
                        return;
                    };
                    let result = cache
                        .segment_bytes_keyed(
                            item.id,
                            seg,
                            opts.audio_source_stream_index,
                            opts.burn_subtitle_stream_index,
                            &source,
                            item.edition.as_deref(),
                            &opts,
                            JobClass::Background,
                            stream,
                            // This is the one caller that KNOWS where this stream
                            // begins: `base` came from the resume position, and no
                            // interactive request has touched the stream yet.
                            PlayheadSeed::StatesTheStart,
                        )
                        .await;
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    match result {
                        Ok(_) => tracing::info!(
                            media.id = item.id,
                            prewarm.route = route.label(),
                            seg,
                            prewarm.base = base,
                            elapsed_ms,
                            "cold-start prewarm: segment ready"
                        ),
                        Err(e) => tracing::info!(
                            media.id = item.id,
                            prewarm.route = route.label(),
                            seg,
                            prewarm.base = base,
                            elapsed_ms,
                            error = %e,
                            "cold-start prewarm: segment failed"
                        ),
                    }
                }
            },
        )
        .await;
    });
}

/// Warm `segs` one after another in order, so the first (the segment playback
/// starts on) never shares the encoder with the ones behind it.
async fn warm_in_order<F, Fut>(segs: std::ops::Range<u32>, mut warm: F)
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    for seg in segs {
        warm(seg).await;
    }
}

/// How far ahead (in segments) the window-aware burn prefetch looks for the
/// next subtitle-bearing segments, and how many it front-loads per request.
/// B51 — burn segments encode ~2× slower than plain ones (overlay decode +
/// composite; ~10 s per 6 s segment at the negotiated bitrate), and they
/// cluster at dialogue. The shallow near-prefetch can't absorb a run of
/// them, so the buffer drains exactly when a subtitle appears. Front-load
/// the upcoming burn segments during the fast quiet stretches instead:
/// ~2.5 min of lookahead, a few per request, topped up on every served
/// segment as the horizon rolls forward.
const PREFETCH_BURN_HORIZON_SEGS: u32 = 24;
const PREFETCH_BURN_MAX: usize = 4;
// A retarget must not discard the burn jobs this horizon front-loads.
const _: () = assert!(PREFETCH_BURN_HORIZON_SEGS <= crate::prefetch_pacer::RETAIN_AHEAD_SEGS);

/// Prefetch one segment into the HLS cache with the client's REAL subtitle
/// selection (`wanted_burn`, pre-gate), then gate it per THIS segment's
/// window — so the cached bytes match the exact key the client will request.
/// Returned as a job for the session's [`PrefetchPacer`], which decides when
/// it runs; [`spawn_one_prefetch`] runs one straight away for a request with
/// no play session (nothing to pace it under).
fn prefetch_job(
    state: &web::Data<AppState>,
    item: &pharos_core::MediaItem,
    seg: u32,
    opts: &SegmentOpts,
    wanted_burn: Option<u32>,
    psid: Option<&str>,
) -> PrefetchJob {
    let state = state.clone();
    let item = item.clone();
    let mut o = opts.clone();
    let stream = psid.map(StreamKey::of).unwrap_or(StreamKey::NONE);
    // Same frame-aligned boundary the live handler uses, so the prefetched
    // bytes are byte-identical to (and cache-key-match) the client's own
    // eventual request for this segment.
    let (start_secs, dur_secs) = segment_time_range(seg, item.probe.frame_rate_mille);
    o.window = pharos_core::SegmentWindow::for_segment(
        seg,
        source_frame_rate(item.probe.frame_rate_mille),
        item.probe.duration_ms.map(|ms| ms as f64 / 1000.0),
    );
    // B51 — carry the client's ACTUAL subtitle pick, NOT the requesting
    // segment's gated value. The old code cloned the served segment's opts,
    // so while in a quiet (burn-gated-off) stretch every upcoming
    // subtitle-bearing segment was prefetched WITHOUT the burn — a different
    // cache key from what the client then requests WITH the sub, so it always
    // missed and encoded live, hanging exactly when the subtitle appeared.
    o.burn_subtitle_stream_index = wanted_burn;
    o.burn_intent = wanted_burn.is_some();
    // The future awaits I/O + the scheduler channel (the encode runs in the
    // transcode worker pool, not here), so it yields the worker immediately and
    // never blocks request handling.
    //
    // Its task handle is registered for session-scoped cancellation (episode
    // swap / stop) — see PrefetchRegistry. Aborting it drops this `segment_bytes_keyed` future, and so the only receiver
    // it holds on the segment's shared-result registration; the segment cache
    // stops the ENCODE when the last such receiver goes
    // (`await_last_requester_gone`), which is what closes the scheduler job's
    // `oneshot` and gets it collected as `QueueOutcome::Abandoned` (V58). The
    // encode survives an abort while any OTHER requester is still waiting on
    // the same segment, which is the point of the shared result.
    Box::new(move || {
        async move {
            // Gate for THIS segment's window (sparse tracks flip burn on/off
            // between segments; the cache key follows the burn index).
            gate_image_sub_burn(&state, &item, &mut o, start_secs, dur_secs).await;
            let Some(cache) = state.hls.as_ref() else {
                return;
            };
            if let Err(e) = cache
                .segment_bytes_keyed(
                    item.id,
                    seg,
                    o.audio_source_stream_index,
                    o.burn_subtitle_stream_index,
                    &item.path,
                    item.edition.as_deref(),
                    &o,
                    JobClass::Background,
                    stream,
                    // An ordinary guess, relative to a playhead somebody else
                    // established. It may not state one of its own.
                    PlayheadSeed::Observes,
                )
                .await
            {
                tracing::debug!(media.id = item.id, seg, error = %e, "segment prefetch failed");
            }
        }
        .boxed_local()
    })
}

/// A prefetch with no play session: spawned at once, unpaced and untracked.
fn spawn_one_prefetch(
    state: &web::Data<AppState>,
    item: &pharos_core::MediaItem,
    seg: u32,
    opts: &SegmentOpts,
    wanted_burn: Option<u32>,
) -> tokio::task::JoinHandle<()> {
    actix_web::rt::spawn(prefetch_job(state, item, seg, opts, wanted_burn, None)())
}

async fn spawn_segment_prefetch(
    state: &web::Data<AppState>,
    item: &pharos_core::MediaItem,
    base_seg: u32,
    opts: &SegmentOpts,
    wanted_burn: Option<u32>,
    psid: Option<&str>,
) {
    if state.hls.is_none() {
        return;
    }
    // Where THIS rendition will actually encode. A shared-init fMP4 rendition
    // is pinned to one device by the scheduler, and the pin lands on the CPU
    // for its share of the weighted spread (007) even when a GPU could encode
    // the codec — so the codec-capability test below is not enough on its own
    // (B219). An audio-carrying opts cannot be lowered without its slice, but
    // the fMP4 surfaces are audio-free, which is exactly the pinned case.
    let pinned = match (
        &state.transcode_scheduler,
        opts.clone().resolve_with(|_| Err(())),
    ) {
        (Some(sched), Ok(resolved)) => {
            sched
                .pinned_device(&item.path, &resolved.to_transcode_options())
                .await
        }
        _ => None,
    };
    let total_segs = item
        .probe
        .duration_ms
        .map(|ms| ((ms as f64) / (SEGMENT_SECONDS * 1000.0)).ceil() as u32);
    // This stream hardware-encodes when the server has a probed GPU budget AND
    // the target codec is one it hardware-encodes (h264/h265 on NVENC; VP9/AV1
    // stay software). Only then does the prefetch scale on the GPU session
    // budget — a software-codec stream keeps the conservative CPU-thread depth.
    let hw_capable = opts.video.is_some_and(|seg_video| {
        state
            .encode_capabilities
            .best_for(VideoCodec::from(seg_video))
            .is_some_and(|c| c.accel.is_hardware())
    });
    let hw_budget = prefetch_hw_budget(pinned, hw_capable, state.hw_encode_session_budget);
    let ahead = segment_prefetch_ahead(hw_budget);
    // Near shallow prefetch: the next few segments, all of them (fast).
    let near = prefetch_target_segments(base_seg, total_segs, ahead);
    let near_end = base_seg + ahead;
    // A session's prefetch goes through its pacer: at most
    // MAX_PREFETCH_IN_FLIGHT encodes at once, nearest first, so the segment
    // the client needs next never shares the GPU with the ones farther ahead.
    let pacer = psid.map(|p| state.prefetch_tasks.pacer(p, item.id));
    let mut handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    match &pacer {
        Some(pacer) => {
            let jobs = near
                .iter()
                .map(|seg| {
                    (
                        *seg,
                        prefetch_job(state, item, *seg, opts, wanted_burn, psid),
                    )
                })
                .collect();
            pacer.retarget(base_seg, jobs);
        }
        None => handles.extend(
            near.iter()
                .map(|seg| spawn_one_prefetch(state, item, *seg, opts, wanted_burn)),
        ),
    }

    // B51 — window-aware deep prefetch: when a subtitle is selected, look
    // past the near window for the upcoming SLOW burn segments and front-
    // load them, so a dialogue burst is already cached when the playhead
    // reaches it. Only the burn segments (sparse) are deep-prefetched; the
    // fast non-burn ones encode on demand.
    if let (Some(burn_idx), Some(subs)) = (wanted_burn, state.subtitles.clone()) {
        let state_c = state.clone();
        let item_c = item.clone();
        let opts_c = opts.clone();
        let psid_owned = psid.map(str::to_string);
        // Weak: if the session swapped media or stopped while the scan ran, the
        // registry has dropped the pacer and the late jobs must not revive it.
        let pacer_c = pacer.as_ref().map(std::sync::Arc::downgrade);
        let media_id = item.id;
        let deep = actix_web::rt::spawn(async move {
            let mtime = pharos_cache::subtitle_cache::mtime_secs(&item_c.path).await;
            let windows = match subs
                .image_sub_event_windows(&item_c.path, mtime, burn_idx)
                .await
            {
                pharos_cache::subtitle_cache::EventWindows::Known(w) => w,
                // Not scanned yet → nothing to front-load; the near prefetch
                // still covers the immediate segments.
                pharos_cache::subtitle_cache::EventWindows::Unknown => return,
            };
            let targets = burn_prefetch_targets(
                near_end + 1,
                base_seg + PREFETCH_BURN_HORIZON_SEGS,
                total_segs,
                &windows,
                item_c.probe.frame_rate_mille,
                PREFETCH_BURN_MAX,
            );
            let inner: Vec<tokio::task::JoinHandle<()>> = match &pacer_c {
                Some(weak) => {
                    let Some(pacer) = weak.upgrade() else {
                        return;
                    };
                    let jobs = targets
                        .iter()
                        .map(|seg| {
                            let job = prefetch_job(
                                &state_c,
                                &item_c,
                                *seg,
                                &opts_c,
                                wanted_burn,
                                psid_owned.as_deref(),
                            );
                            (*seg, job)
                        })
                        .collect();
                    pacer.extend(base_seg, jobs);
                    Vec::new()
                }
                None => targets
                    .iter()
                    .map(|seg| spawn_one_prefetch(&state_c, &item_c, *seg, &opts_c, wanted_burn))
                    .collect(),
            };
            // Append only if the session is STILL on this media — the scan above
            // is async, so it may have swapped episodes meanwhile; then these
            // late tasks are aborted instead of resurrecting abandoned work.
            state_c
                .prefetch_tasks
                .append_if_current(psid_owned.as_deref(), media_id, inner);
            if !targets.is_empty() {
                tracing::debug!(
                    media.id = item_c.id,
                    base_seg,
                    burn_segments_prefetched = targets.len(),
                    "front-loaded upcoming subtitle-burn segments"
                );
            }
        });
        handles.push(deep);
    }

    // Track every prefetch task under the play session, so an episode swap
    // (register with a new media aborts the prior one) or a session stop
    // (`stop_active_encodings` → cancel) tears this episode's prefetch down
    // instead of letting it transcode to completion and steal encoder slots.
    state.prefetch_tasks.register(psid, item.id, handles);
}

/// B51 — the segments in `[from_seg, to_seg]` that OVERLAP a subtitle event
/// window (the slow burn segments), capped at `max`. Pure so the front-load
/// selection is unit-tested without a running transcode. `windows` must be
/// merged/sorted (the scan output).
fn burn_prefetch_targets(
    from_seg: u32,
    to_seg: u32,
    total_segs: Option<u32>,
    windows: &[(u64, u64)],
    fps_mille: Option<u32>,
    max: usize,
) -> Vec<u32> {
    let mut out = Vec::new();
    for seg in from_seg..=to_seg {
        if total_segs.is_some_and(|t| seg >= t) {
            break;
        }
        let (start_secs, dur_secs) = segment_time_range(seg, fps_mille);
        let start_ms = ((start_secs * 1000.0) as u64).saturating_sub(BURN_GATE_PAD_MS);
        let end_ms = ((start_secs + dur_secs) * 1000.0) as u64 + BURN_GATE_PAD_MS;
        if pharos_transcode::subwin::any_window_overlaps(windows, start_ms, end_ms) {
            out.push(seg);
            if out.len() >= max {
                break;
            }
        }
    }
    out
}

/// Load item `id` for a client request, as the file its `MediaSourceId`
/// selects.
/// Loads the edition `req` asks for, once `user` may reach the item (V187).
async fn fetch_req_item(
    state: &AppState,
    req: &HttpRequest,
    user: &pharos_core::User,
    id: u64,
) -> Result<pharos_core::MediaItem, actix_web::Error> {
    crate::api::jellyfin::require_item_access(state, user, id, "hls").await?;
    super::media_source::load(
        state,
        super::media_source::Route::Hls,
        id,
        req.query_string(),
    )
    .await
}

/// The routes that answer 410 for a play session the registry no longer holds.
/// The label set is the `pharos_play_session_gone_total` dashboard contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GoneRoute {
    TsSegment,
    Vp9Init,
    Vp9Segment,
    CmafInit,
    CmafSegment,
    CopyInit,
    CopySegment,
}

impl GoneRoute {
    const fn label(self) -> &'static str {
        match self {
            Self::TsSegment => "ts_segment",
            Self::Vp9Init => "vp9_init",
            Self::Vp9Segment => "vp9_segment",
            Self::CmafInit => "cmaf_init",
            Self::CmafSegment => "cmaf_segment",
            Self::CopyInit => "copy_init",
            Self::CopySegment => "copy_segment",
        }
    }
}

/// Records and builds the 410 for a stream request whose play session is gone.
/// Only the id's prefix is logged: the id is a stream credential (B256).
fn play_session_gone(route: GoneRoute, psid: &str, seg: Option<u32>) -> actix_web::Error {
    metrics::counter!("pharos_play_session_gone_total", "route" => route.label()).increment(1);
    tracing::warn!(
        route = route.label(),
        seg = ?seg,
        play_session_id = %pharos_core::secret_prefix(psid),
        "play session gone: answering 410 for a stream request"
    );
    error::ErrorGone("play session expired")
}

/// W4 — enforce the PlaySessionId (if supplied) is still live, matching the
/// `.ts` segment handler: a GC'd/stopped session must not keep serving bytes.
async fn check_session(
    state: &AppState,
    psid: Option<&str>,
    route: GoneRoute,
    seg: Option<u32>,
) -> Result<(), actix_web::Error> {
    if let Some(psid) = psid {
        match state
            .transcode_sessions
            .get(PlaySessionId::from(psid))
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => return Err(play_session_gone(route, psid, seg)),
            Err(e) => {
                return Err(error::ErrorInternalServerError(format!(
                    "transcode session lookup: {e}"
                )))
            }
        }
    }
    Ok(())
}

/// Build the per-segment VP9/fMP4 [`SegmentOpts`]. Always VP9 in a
/// fragmented-mp4 container; the bitrate cap follows the negotiated session
/// (if any) then the source-derived clamp.
/// Build the opts for one video-only fMP4 segment, parameterized by the OUTPUT
/// video codec. Shared by the VP9 rung (`SegmentVideo::Vp9`) and the browser
/// h264-CMAF rung (`SegmentVideo::H264`). The segment is AUDIO-FREE either way
/// (`audio: None`, `audio_source_stream_index: None`) — audio is a separate
/// continuous rendition — so the segment cache key never varies by
/// `AudioStreamIndex`, which is what lets an audio-track switch reuse the
/// cached video instead of cold-re-transcoding it.
async fn fmp4_segment_opts(
    state: &AppState,
    req: &HttpRequest,
    item: &pharos_core::MediaItem,
    seg: u32,
    video: SegmentVideo,
    // Audio track selection no longer applies to the (audio-free) video
    // segment; it drives the separate audio rendition instead. Kept in the
    // signature for the call sites.
    _audio_stream_index: Option<u32>,
    subtitle_stream_index: Option<u32>,
) -> SegmentOpts {
    // Frame-aligned boundaries keep audio + video locked across independent
    // per-segment transcodes (see `segment_start_secs`).
    // Fold the live-session cap with any URL-carried `VideoBitrate` ceiling
    // (Lace incident) so a remote Firefox on VP9 is capped too.
    let cap = min_opt(
        extract_session_bitrate_cap(state, req).await,
        qs_video_bitrate_cap(req.query_string()),
    );
    let session_burn = session_burn_indices(state, req).await;
    let mut opts =
        fmp4_segment_opts_resolved(item, seg, video, subtitle_stream_index, cap, session_burn);
    if let Some(so) = qs_stereo_output(req.query_string()) {
        opts.stereo_output = so;
    }
    apply_output_size(
        &mut opts,
        &item.probe,
        super::output_size::qs_size_limits(req.query_string()),
        cap.is_some(),
    );
    opts
}

/// The body of [`fmp4_segment_opts`] with its two request-derived inputs —
/// the bitrate cap and the session's burn set — passed in instead of read off
/// an `HttpRequest`.
///
/// Split out for B139 so the cold-start PREWARM can build a CMAF segment key
/// through the SAME code the CMAF route uses. That is the V92 requirement, not
/// a tidiness one: a prewarm that derives its key independently drifts from the
/// key the client requests, and the failure is silent — both paths simply
/// produce segments, and the warmed one is never read.
#[allow(clippy::too_many_arguments)]
fn fmp4_segment_opts_resolved(
    item: &pharos_core::MediaItem,
    seg: u32,
    video: SegmentVideo,
    subtitle_stream_index: Option<u32>,
    cap: Option<u64>,
    session_burn: Option<std::collections::BTreeSet<u32>>,
) -> SegmentOpts {
    let window = pharos_core::SegmentWindow::for_segment(
        seg,
        source_frame_rate(item.probe.frame_rate_mille),
        item.probe.duration_ms.map(|ms| ms as f64 / 1000.0),
    );
    // B50 — honour the client's negotiated cap, bounded by source + ceiling.
    let bitrate = effective_video_bitrate(cap, item.probe.bitrate_bps);
    // `AudioStreamIndex` / `SubtitleStreamIndex` arrive as ABSOLUTE ffprobe
    // stream indices (jellyfin-web's convention), but the encoder args select
    // by per-CODEC index (`-map 0:a:N`, subtitle-filter `si=N`). Convert via
    // each track's position among its own codec's streams — matching the
    // progressive-webm handler so multi-audio selection + subtitle burn-in
    // pick the right track.
    // Task 6 — burn either IMAGE subtitles (PGS/VOBSUB, unchanged) OR a
    // TEXT/ASS subtitle the client explicitly asked to burn (Tasks 4/5 only
    // forward a text index here for burn-required clients; the default path
    // still delivers text subs out-of-band as a separate External
    // rendition). `burn_subtitle_is_text` tells Task 7's transcoder which
    // ffmpeg filter graph to build.
    // A client ASKING for a burn does not make one necessary. jellyfin-web
    // appends `SubtitleStreamIndex` to every segment URL whenever the viewer
    // has subtitles switched on, including for the plain-text tracks it renders
    // perfectly well itself — so honouring the request literally put a filter
    // graph on every segment of a file whose 32 tracks were all `subrip`, and
    // the resulting encode queue timed the player out. The session records what
    // THIS client actually cannot render (resolved from its SubtitleProfiles at
    // PlaybackInfo); consult that instead of assuming.
    let codec = subtitle_stream_index.and_then(|abs| {
        item.probe
            .subtitle_tracks
            .iter()
            .find(|t| t.stream_index == abs)
            .and_then(|t| t.codec.clone())
    });
    let verdict = super::subtitle_burn::decide_segment_burn(
        codec.as_deref(),
        subtitle_stream_index,
        session_burn.as_ref(),
    );
    let mut sub_is_text = false;
    let sub_rel = verdict.burns().then(|| {
        sub_is_text = codec
            .as_deref()
            .map(|c| pharos_jellyfin_api::dto::is_text_subtitle_codec(Some(c)))
            .unwrap_or(false);
        subtitle_stream_index.and_then(|abs| {
            codec_relative_index(
                item.probe.subtitle_tracks.iter().map(|t| t.stream_index),
                abs,
            )
        })
    });
    let sub_rel = sub_rel.flatten();
    // The verdict, at the point it is made. `burn=true` used to appear only
    // downstream in the cache line with nothing saying what asked for it, so a
    // needless burn and a necessary one looked identical.
    if !matches!(verdict, super::subtitle_burn::BurnVerdict::NotRequested) {
        tracing::debug!(
            media.id = item.id,
            seg,
            subtitle.requested = subtitle_stream_index,
            subtitle.codec = codec.as_deref().unwrap_or("?"),
            subtitle.verdict = verdict.label(),
            burns = verdict.burns(),
            session_known = session_burn.is_some(),
            "segment subtitle burn decision"
        );
    }
    metrics::counter!("pharos_subtitle_burn_total", "verdict" => verdict.label()).increment(1);
    SegmentOpts {
        container: SegmentContainer::Fmp4,
        video: Some(video),
        // Video segments are AUDIO-FREE (A/V-sync fix): audio is served as a
        // separate continuous-encode rendition (see vp9_audio_playlist), so it
        // carries no per-segment Opus preskip. `audio: None` → `-an`. This also
        // makes the video segments faster (no per-segment audio mux/encode).
        audio: AudioDelivery::Separate,
        video_bitrate_bps: Some(bitrate),
        window,
        source_video_codec: source_video_codec(&item.probe),
        source_video_kind: source_video_kind(&item.probe),
        audio_source_stream_index: None,
        burn_subtitle_stream_index: sub_rel,

        burn_intent: sub_rel.is_some(),
        burn_subtitle_is_text: sub_is_text,
        burn_subtitle_ass_path: None,
        burn_fonts_dir: None,
        burn_subtitle_timing: None,
        video_3d_format: item.probe.video_3d_format,
        stereo_output: pharos_transcode::StereoOutput::Preserve,
        tonemap: source_tonemap(&item.probe),
        output_size: None,
        output_scale_reason: None,
    }
}

/// VP9 video-only fMP4 segment opts — thin wrapper over [`fmp4_segment_opts`]
/// (unchanged behaviour; the VP9 rung's output codec is VP9).
async fn vp9_segment_opts(
    state: &AppState,
    req: &HttpRequest,
    item: &pharos_core::MediaItem,
    seg: u32,
    audio_stream_index: Option<u32>,
    subtitle_stream_index: Option<u32>,
) -> SegmentOpts {
    fmp4_segment_opts(
        state,
        req,
        item,
        seg,
        SegmentVideo::Vp9,
        audio_stream_index,
        subtitle_stream_index,
    )
    .await
}

/// Convert a client `AudioStreamIndex` (absolute ffprobe index) to the
/// per-codec relative index the continuous-audio session's `-map 0:a:N` wants.
/// `None` (no selection / unknown index) → the session's default track.
fn resolve_audio_rel(
    item: &pharos_core::MediaItem,
    audio_stream_index: Option<u32>,
) -> Option<u32> {
    audio_stream_index.and_then(|abs| {
        codec_relative_index(item.probe.audio_tracks.iter().map(|t| t.stream_index), abs)
    })
}

/// Map an absolute ffprobe stream index to its position among the streams of
/// one codec kind (what ffmpeg's `0:a:N` / `subtitles=si=N` expect). Returns
/// `None` when the absolute index isn't in the list (unknown track → let
/// ffmpeg default-select rather than mis-map).
fn codec_relative_index(abs_indices: impl Iterator<Item = u32>, abs: u32) -> Option<u32> {
    abs_indices
        .enumerate()
        .find(|(_, i)| *i == abs)
        .map(|(pos, _)| pos as u32)
}

/// Produce the raw bytes of one self-contained fragmented-mp4 segment, using
/// the same three tiers as the `.ts` path: codec-keyed disk cache first
/// (production), then the load-balancing scheduler, then an inline ffmpeg
/// fallback. fMP4 surgery needs the whole segment in memory, so the streaming
/// tiers are collected to a `Vec`. The `bool` is whether the bytes are a
/// synthesized filler (B1539).
async fn vp9_segment_raw(
    state: &AppState,
    req: &HttpRequest,
    item: &pharos_core::MediaItem,
    seg: u32,
    opts: &SegmentOpts,
    play_session_id: Option<&str>,
) -> Result<(Vec<u8>, SegmentKind), actix_web::Error> {
    // 008 — resolved once, so the cache key and the ffmpeg input agree.
    let source = transcode_source(state, &item.path, opts.video.is_some()).await?;
    vp9_segment_raw_from(state, req, item, seg, opts, play_session_id, source).await
}

/// [`vp9_segment_raw`] for a caller that already resolved the source locator.
/// The [`SegmentKind`] says what the cache knows about the bytes (B1539).
async fn vp9_segment_raw_from(
    state: &AppState,
    req: &HttpRequest,
    item: &pharos_core::MediaItem,
    seg: u32,
    opts: &SegmentOpts,
    play_session_id: Option<&str>,
    source: std::path::PathBuf,
) -> Result<(Vec<u8>, SegmentKind), actix_web::Error> {
    if let Some(cache) = state.hls.as_ref() {
        let stream = play_session_id
            .map(StreamKey::of)
            .unwrap_or(StreamKey::NONE);
        let waited = std::time::Instant::now();
        let (bytes, served, kind) = cache
            .segment_bytes_keyed_served(
                item.id,
                seg,
                opts.audio_source_stream_index,
                opts.burn_subtitle_stream_index,
                &source,
                item.edition.as_deref(),
                opts,
                JobClass::Interactive,
                stream,
                PlayheadSeed::Observes,
            )
            .await
            .map_err(|e| segment_cache_error(e, share_of(&item.path)))?;
        crate::media_telemetry::note_segment_served(req, seg, served, waited.elapsed());
        return Ok((bytes, kind));
    }
    // Same as the h264 live fallback: no cache means no continuous audio
    // encode, so a muxed rung cannot be served here. (VP9 rungs are
    // `AudioDelivery::Separate` in practice, so this resolves silently.)
    let resolved = opts.clone().resolve_with(|_| {
        Err(error::ErrorInternalServerError(
            "muxed-audio segment needs the continuous audio encode, which only \
             the HLS cache produces; configure a cache directory to serve this rung",
        ))
    })?;
    if let Some(sched) = state.transcode_scheduler.as_ref() {
        match sched
            .submit_live(source.clone(), resolved.to_transcode_options())
            .await
        {
            Ok(stream) => return Ok((collect_stream(stream).await?, SegmentKind::Transient)),
            Err(e) => {
                tracing::warn!(error = %e, "vp9 scheduler live transcode failed; inline fallback")
            }
        }
    }
    let transcoder = FfmpegTranscoder::new();
    let stream = transcoder
        .transcode(&source, &resolved.to_transcode_options())
        .await
        .map_err(|e| error::ErrorInternalServerError(format!("transcode: {e}")))?;
    Ok((
        collect_stream(stream.into_stream()).await?,
        SegmentKind::Transient,
    ))
}

/// Drain a byte stream (`io::Result<Bytes>` items) into a single `Vec<u8>`.
async fn collect_stream<S>(mut stream: S) -> Result<Vec<u8>, actix_web::Error>
where
    S: futures_util::Stream<Item = std::io::Result<actix_web::web::Bytes>> + Unpin,
{
    use futures_util::StreamExt;
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| error::ErrorInternalServerError(format!("transcode: {e}")))?;
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[cfg(test)]
mod stream_index_tests {
    use super::codec_relative_index;

    #[test]
    fn maps_absolute_audio_to_per_codec_index() {
        // jellyfin-web sends `AudioStreamIndex` as an ABSOLUTE ffprobe stream
        // index; the encoder selects by per-codec index (`-map 0:a:N`). This
        // conversion is what lets a viewer pick the Japanese track on a
        // multi-audio anime. Layout: video@0, jpn audio@1, eng dub audio@2.
        let audio_abs = [1u32, 2];
        assert_eq!(codec_relative_index(audio_abs.iter().copied(), 1), Some(0)); // jpn → 0:a:0
        assert_eq!(codec_relative_index(audio_abs.iter().copied(), 2), Some(1)); // eng → 0:a:1

        // Non-contiguous (subtitle streams interleaved): video@0, subtitle@1,
        // audio@2, subtitle@3, audio@4 → the two audio tracks are 0:a:0 / 0:a:1.
        let non_contig = [2u32, 4];
        assert_eq!(codec_relative_index(non_contig.iter().copied(), 2), Some(0));
        assert_eq!(codec_relative_index(non_contig.iter().copied(), 4), Some(1));

        // An absolute index that isn't an audio stream → None, so the caller
        // falls back to ffmpeg's default selection rather than mis-mapping.
        assert_eq!(codec_relative_index(audio_abs.iter().copied(), 3), None);
    }

    use super::build_segment_opts;
    use pharos_core::{AudioTrack, MediaItem, MediaProbe, SubtitleTrack};

    fn item_with_tracks(video_codec: &str) -> MediaItem {
        MediaItem {
            id: 1,
            probe: MediaProbe {
                video_codec: Some(video_codec.into()),
                // video@0, audio@1, audio@2 (absolute ffprobe indices).
                audio_tracks: vec![
                    AudioTrack {
                        stream_index: 1,
                        ..Default::default()
                    },
                    AudioTrack {
                        stream_index: 2,
                        ..Default::default()
                    },
                ],
                // subtitle@3, subtitle@5 — IMAGE codec (PGS) so they burn in
                // (text subs are delivered External and never burned, so the
                // burn-index mapping only applies to image subs).
                subtitle_tracks: vec![
                    SubtitleTrack {
                        stream_index: 3,
                        codec: Some("hdmv_pgs_subtitle".into()),
                        ..Default::default()
                    },
                    SubtitleTrack {
                        stream_index: 5,
                        codec: Some("hdmv_pgs_subtitle".into()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn segment_opts_map_absolute_audio_to_per_codec_index() {
        // The .ts (H.264) segment path must convert the ABSOLUTE AudioStreamIndex
        // jellyfin-web sends to the per-codec index ffmpeg's `-map 0:a:N` wants —
        // exactly like the VP9 path. Passing the absolute index straight through
        // selected the WRONG audio track (or none) whenever audio wasn't the
        // first streams. Source is HEVC so it re-encodes to H.264 (burn-in
        // allowed → the subtitle index is threaded too).
        let item = item_with_tracks("hevc");
        // abs audio 2 → relative 1; abs subtitle 5 → relative 1.
        let opts = build_segment_opts(None, &item, 0, Some(2), Some(5));
        assert_eq!(
            opts.audio_source_stream_index,
            Some(1),
            "absolute audio index 2 must map to per-codec 0:a:1"
        );
        assert_eq!(
            opts.burn_subtitle_stream_index,
            Some(1),
            "absolute subtitle index 5 must map to per-codec si=1"
        );
    }

    #[test]
    fn segment_opts_unknown_audio_index_falls_back_to_default() {
        // An absolute index not among the audio streams → None → ffmpeg default
        // selection, never a mis-map.
        let item = item_with_tracks("hevc");
        let opts = build_segment_opts(None, &item, 0, Some(9), None);
        assert_eq!(opts.audio_source_stream_index, None);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// B1539/V1540 — only a confirmed-real segment is immutable: a filler is
    /// re-encoded from source once stale, and an unconfirmed one may be a filler.
    /// B1539 — only a Real answer carries an ETag, and it is the kind-scoped
    /// one; an `If-None-Match` with the old-form or any other ETag is not a 304.
    #[actix_web::test]
    async fn only_a_real_segment_carries_an_etag_and_only_it_is_revalidated() {
        use actix_web::http::header::ETAG;
        let key = "W/\"seg-0123456789abcdef\"";
        for kind in [
            SegmentKind::Filler,
            SegmentKind::Unconfirmed,
            SegmentKind::Transient,
        ] {
            let r = segment_ok_response("video/mp4", key, kind, vec![1]);
            assert!(
                r.headers().get(ETAG).is_none(),
                "{kind:?} must have no ETag"
            );
        }
        let live = live_segment_builder("video/mp4").finish();
        assert!(
            live.headers().get(ETAG).is_none(),
            "a live segment has no ETag"
        );
        assert_eq!(live.headers().get("cache-control").unwrap(), "no-store");
        let r = segment_ok_response("video/mp4", key, SegmentKind::Real, vec![1]);
        let real = r.headers().get(ETAG).unwrap().to_str().unwrap().to_string();
        assert_eq!(real, "W/\"seg-0123456789abcdef-real\"");
        assert!(if_none_match_is_real(&real, key));
        assert!(if_none_match_is_real(&format!("\"x\", {real}"), key));
        // Weak comparison: the strong form of the same opaque tag matches.
        assert!(if_none_match_is_real("\"seg-0123456789abcdef-real\"", key));
        // A comma inside a quoted tag does not split it, so it cannot make a
        // different tag look like ours.
        assert!(!if_none_match_is_real(
            "\"a, \\\"seg-0123456789abcdef-real\\\"\"",
            key
        ));
        assert!(if_none_match_is_real(
            "W/\"a,b\" , W/\"seg-0123456789abcdef-real\"",
            key
        ));
        assert!(!if_none_match_is_real("seg-0123456789abcdef-real", key));
        assert!(
            !if_none_match_is_real(key, key),
            "the old-form ETag must not be answered 304"
        );
        assert!(!if_none_match_is_real("W/\"seg-other-real\"", key));
        assert!(!if_none_match_is_real("*", key));
        // `*` matches any current representation, of any kind, with the 200's
        // own headers (no ETag, no-store for the non-Real kinds).
        assert!(not_modified_for_current(Some("*"), key, SegmentKind::Real).is_some());
        assert!(not_modified_for_current(Some(&real), key, SegmentKind::Real).is_some());
        for kind in [
            SegmentKind::Filler,
            SegmentKind::Unconfirmed,
            SegmentKind::Transient,
        ] {
            let nm = not_modified_for_current(Some("*"), key, kind)
                .unwrap_or_else(|| panic!("{kind:?}: `*` matches any current representation"));
            assert!(nm.headers().get(ETAG).is_none(), "{kind:?} 304 has no ETag");
            assert_eq!(nm.headers().get("cache-control").unwrap(), "no-store");
            // A tag never matches a non-Real representation.
            assert!(not_modified_for_current(Some(&real), key, kind).is_none());
        }
        assert!(not_modified_for_current(None, key, SegmentKind::Real).is_none());
        assert!(not_modified_for_current(Some("\"other\""), key, SegmentKind::Real).is_none());
    }

    #[actix_web::test]
    async fn only_a_real_segment_is_served_immutable() {
        assert!(segment_cache_control(SegmentKind::Real).contains("immutable"));
        assert_eq!(segment_cache_control(SegmentKind::Filler), "no-store");
        assert_eq!(segment_cache_control(SegmentKind::Transient), "no-store");
        assert_eq!(segment_cache_control(SegmentKind::Unconfirmed), "no-store");
    }

    /// A source on the share that ffmpeg could not open for a share fault is
    /// the share, not the file: 503, and the share is marked broken (B1531).
    /// A missing file stays the 404 it was, and so does the catch-all `io`.
    #[actix_web::test]
    async fn a_stale_source_is_a_503_and_breaks_the_share_and_a_missing_one_is_a_404() {
        use actix_web::http::StatusCode;
        use pharos_cache::hls_cache::HlsCacheError;
        let unreadable = |reason, detail: &str| HlsCacheError::SourceUnreadable {
            reason,
            detail: format!("Error opening input: {detail}"),
        };
        let status = |e: actix_web::Error| e.as_response_error().status_code();
        let fresh = || -> &'static crate::media_share::MediaShare {
            Box::leak(Box::new(crate::media_share::MediaShare::new(
                crate::media_share::ROOT_TIMEOUT,
            )))
        };

        let share = fresh();
        let missing = unreadable("missing", "No such file or directory");
        assert_eq!(
            status(segment_cache_error(missing, Some(share))),
            StatusCode::NOT_FOUND
        );
        let other = unreadable("io", "Protocol not found");
        assert_eq!(
            status(segment_cache_error(other, Some(share))),
            StatusCode::NOT_FOUND,
            "the catch-all io reason is not a share fault"
        );
        assert!(!share.is_broken());

        for (reason, detail) in [
            ("stale_handle", "Stale file handle"),
            ("not_connected", "Transport endpoint is not connected"),
            ("io_error", "Input/output error"),
        ] {
            let share = fresh();
            let e = segment_cache_error(unreadable(reason, detail), Some(share));
            assert_eq!(status(e), StatusCode::SERVICE_UNAVAILABLE, "{reason}");
            assert!(share.is_broken(), "{reason}");
        }
    }

    /// B1538: a missing source while the share is absent (no media root
    /// holds an entry) is a 503 that latches nothing; once a root has
    /// entries again a missing source is the 404 it was.
    #[actix_web::test]
    async fn a_missing_source_on_an_absent_share_is_a_503() {
        use actix_web::http::StatusCode;
        use pharos_cache::hls_cache::HlsCacheError;
        let missing = || HlsCacheError::SourceUnreadable {
            reason: "missing",
            detail: "Error opening input: No such file or directory".into(),
        };
        let status = |e: actix_web::Error| e.as_response_error().status_code();
        let share: &'static crate::media_share::MediaShare = Box::leak(Box::new(
            crate::media_share::MediaShare::new(crate::media_share::ROOT_TIMEOUT),
        ));
        let root = tempfile::tempdir().unwrap();
        share.set_roots(vec![root.path().to_owned()]);
        assert!(share.check().await.is_err());
        assert!(share.is_absent());
        assert_eq!(
            status(segment_cache_error(missing(), Some(share))),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!share.is_broken(), "an absent share is not latched");
        assert_eq!(
            status(segment_cache_error(missing(), None)),
            StatusCode::NOT_FOUND,
            "a URL-backed source says nothing about the share"
        );

        std::fs::write(root.path().join("a.mkv"), b"x").unwrap();
        assert!(share.check().await.is_ok());
        assert_eq!(
            status(segment_cache_error(missing(), Some(share))),
            StatusCode::NOT_FOUND
        );
    }

    /// B1538: the VP9 audio playlist's up-front check refuses a missing
    /// local source while the share is absent, before any session starts,
    /// and lets anything else through.
    #[actix_web::test]
    async fn the_audio_playlist_refuses_a_missing_source_on_an_absent_share() {
        let share: &'static crate::media_share::MediaShare = Box::leak(Box::new(
            crate::media_share::MediaShare::new(crate::media_share::ROOT_TIMEOUT),
        ));
        let root = tempfile::tempdir().unwrap();
        share.set_roots(vec![root.path().to_owned()]);
        let gone = root.path().join("gone.mkv");
        assert!(
            refuse_missing_on_absent_share(Some(share), &gone)
                .await
                .is_none(),
            "before any check the share is not known to be absent"
        );
        assert!(share.check().await.is_err());
        let refused = refuse_missing_on_absent_share(Some(share), &gone)
            .await
            .expect("a missing source on an absent share is refused");
        assert_eq!(
            refused.as_response_error().status_code(),
            actix_web::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!share.is_broken());
        assert!(
            refuse_missing_on_absent_share(None, &gone).await.is_none(),
            "a URL-backed source says nothing about the share"
        );

        std::fs::write(root.path().join("a.mkv"), b"x").unwrap();
        assert!(
            refuse_missing_on_absent_share(Some(share), &root.path().join("a.mkv"))
                .await
                .is_none(),
            "a file that is there is let through"
        );
        assert!(share.check().await.is_ok());
        assert!(refuse_missing_on_absent_share(Some(share), &gone)
            .await
            .is_none());
    }

    /// B1538: the up-front check never blocks a request past its timeout on
    /// a share that stopped answering, and stuck checks are capped: past the
    /// cap a check is skipped, not queued. Either way it is not "missing".
    #[actix_web::test]
    async fn a_stalled_source_check_gives_up_in_time_and_is_capped() {
        static IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = std::sync::Arc::new(std::sync::Mutex::new(wait));
        let stalled = || {
            let wait = std::sync::Arc::clone(&wait);
            move |_: &std::path::Path| {
                wait.lock().unwrap().recv().ok();
                Ok(false)
            }
        };
        let path = std::path::Path::new("/m/gone.mkv");
        let started = std::time::Instant::now();
        assert!(
            !source_missing_within(
                path,
                std::time::Duration::from_millis(20),
                &IN_FLIGHT,
                stalled()
            )
            .await,
            "a stalled stat is not missing"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        for _ in 1..ABSENT_STATS_MAX {
            assert!(
                !source_missing_within(
                    path,
                    std::time::Duration::from_millis(5),
                    &IN_FLIGHT,
                    stalled()
                )
                .await
            );
        }
        assert_eq!(
            IN_FLIGHT.load(std::sync::atomic::Ordering::Acquire),
            ABSENT_STATS_MAX
        );
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = std::sync::Arc::clone(&ran);
        assert!(
            !source_missing_within(
                path,
                std::time::Duration::from_secs(5),
                &IN_FLIGHT,
                move |_| {
                    seen.store(true, std::sync::atomic::Ordering::Release);
                    Ok(false)
                }
            )
            .await,
            "past the cap the check is skipped"
        );
        assert!(
            !ran.load(std::sync::atomic::Ordering::Acquire),
            "and never runs"
        );
        for _ in 0..ABSENT_STATS_MAX {
            release.send(()).unwrap();
        }
        while IN_FLIGHT.load(std::sync::atomic::Ordering::Acquire) > 0 {
            tokio::task::yield_now().await;
        }
        assert!(
            source_missing_within(path, std::time::Duration::from_secs(5), &IN_FLIGHT, |_| Ok(
                false
            ))
            .await,
            "a stat that answers in time decides"
        );
    }

    /// B1532: an audio session whose source would not open answers as a
    /// segment does, judging the share; any other audio miss stays a 404.
    #[actix_web::test]
    async fn an_audio_read_of_an_unopenable_source_judges_the_share() {
        use pharos_cache::hls_cache::{AudioWaitGiveUp, HlsCacheError};
        let share: &'static crate::media_share::MediaShare = Box::leak(Box::new(
            crate::media_share::MediaShare::new(crate::media_share::ROOT_TIMEOUT),
        ));
        let not_ready = audio_read_error(
            HlsCacheError::AudioNotReady {
                name: "a3.m4s".into(),
                reason: AudioWaitGiveUp::SessionFailed,
                waited_ms: 0,
                last_progress: None,
            },
            Some(share),
        );
        assert_eq!(
            not_ready.as_response_error().status_code(),
            actix_web::http::StatusCode::NOT_FOUND
        );
        assert!(!share.is_broken());
        let stale = audio_read_error(
            HlsCacheError::SourceUnreadable {
                reason: "stale_handle",
                detail: "Error opening input: Stale file handle".into(),
            },
            Some(share),
        );
        assert_eq!(
            stale.as_response_error().status_code(),
            actix_web::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(share.is_broken());
    }

    /// A URL-backed source that fails with the same errors says nothing
    /// about the mount: it stays a 404 and the share stays whole, so a
    /// truncated upstream response cannot take the pod out of service.
    #[actix_web::test]
    async fn a_remote_source_error_leaves_the_share_whole() {
        use pharos_cache::hls_cache::HlsCacheError;
        let e = segment_cache_error(
            HlsCacheError::SourceUnreadable {
                reason: "io_error",
                detail: "Error opening input: Input/output error".into(),
            },
            None,
        );
        assert_eq!(
            e.as_response_error().status_code(),
            actix_web::http::StatusCode::NOT_FOUND
        );
        assert!(share_of(std::path::Path::new("/mnt/media/film.mkv")).is_some());
        assert!(share_of(std::path::Path::new("ytdlp://youtube/x")).is_none());
    }

    // `use actix_web::test` shadows the bare `#[test]` attribute; qualify it.
    #[::core::prelude::v1::test]
    fn segment_boundaries_frame_align_and_butt_join() {
        // 23.976 fps (24000/1001): nominal 6 s boundaries land mid-frame, so
        // they snap to the frame grid — and consecutive segments must join
        // exactly (segment N end == segment N+1 start) with no gap/overlap.
        let fps = Some(23_976);
        // The TRUE frame duration is 1001/24000 — not 1/23.976. Asserting
        // against the decimal is what let a drifting grid look aligned.
        let frame = 1001.0 / 24_000.0;
        let mut prev_end = 0.0_f64;
        // Deep indices too: the old decimal grid stayed plausible early on and
        // walked off the real frame grid over a title (~7 ms by 2 h).
        for seg in (0..20u32).chain([100, 600, 1200]) {
            let (start, dur) = segment_time_range(seg, fps);
            // The BOUNDARY this segment claims — i.e. the seek with its
            // half-frame bias added back — is an exact multiple of the true
            // frame duration. (Segment 0 clamps at 0 and so sits half a frame
            // off the grid by construction.)
            if seg > 0 {
                let frames = (start + frame / 2.0) / frame;
                assert!(
                    (frames - frames.round()).abs() < 1e-6,
                    "seg {seg} boundary {start} is not on a real frame boundary"
                );
            }
            // Duration is a WHOLE number of frames — the property that makes
            // segment N end exactly where N+1 begins, so the encoder never
            // duplicates or drops the boundary frame. (Segment 0 is shorter by
            // the half-frame bias, since it cannot seek before 0.)
            if seg > 0 {
                let dur_frames = dur / frame;
                assert!(
                    (dur_frames - dur_frames.round()).abs() < 1e-6,
                    "seg {seg} duration {dur} is not a whole number of frames"
                );
            }
            // Duration stays within a frame of the nominal 6 s.
            assert!((dur - SEGMENT_SECONDS).abs() < 0.05, "seg {seg} dur {dur}");
            if seg < 20 {
                // Butt-join: this segment starts where the previous ended.
                assert!(
                    (start - prev_end).abs() < 1e-9,
                    "seg {seg} start {start} != prev end {prev_end}"
                );
                prev_end = start + dur;
            }
        }
        // Unknown fps → exact nominal grid (no snapping possible).
        assert_eq!(segment_time_range(3, None), (18.0, 6.0));
    }

    #[::core::prelude::v1::test]
    fn segments_are_seeked_half_a_frame_early_so_no_frame_falls_between_them() {
        // Measured against a real 23.976 fps HEVC source (Show AW S01E01): a
        // frame sat at 12.011997, microseconds BELOW the 12.012000 boundary.
        // Seeking segment N+1 to exactly the boundary excluded it (pts below
        // the seek) while segment N's `-t` also excluded it (it fell on the
        // cut) — the frame existed in neither segment and was dropped, giving a
        // visible hitch at nearly every boundary. Encoding the real file
        // confirmed it: 143 frames per segment with a one-frame gap at each
        // join; with the bias, 144 and every join within 3 µs.
        let fps = Some(23_976);
        let frame = 1001.0 / 24_000.0;
        // Segment 1 is seeked half a frame BEFORE its 6.006 boundary, so a
        // frame sitting just under the boundary is still captured.
        let (start1, _) = segment_time_range(1, fps);
        assert!(
            start1 < 6.006 && (6.006 - start1 - frame / 2.0).abs() < 1e-9,
            "segment 1 must start half a frame before 6.006, got {start1}"
        );
        // Segment 0 clamps at 0 rather than seeking negative.
        assert_eq!(segment_time_range(0, fps).0, 0.0);
        // Crucially the segments still TILE: N ends exactly where N+1 starts,
        // so biasing the seek cannot introduce a duplicated frame either.
        let mut prev_end = 0.0_f64;
        for seg in 0..40u32 {
            let (start, dur) = segment_time_range(seg, fps);
            assert!(
                (start - prev_end).abs() < 1e-9,
                "seg {seg} starts {start}, previous ended {prev_end}"
            );
            prev_end = start + dur;
        }
    }

    #[::core::prelude::v1::test]
    fn container_clock_is_not_mistaken_for_a_frame_rate() {
        // A probe with no `avg_frame_rate` falls back to `r_frame_rate`, which
        // for MPEG-TS is the 90 kHz container clock (frame_rate_mille =
        // 90_000_000). Snapping to a "90 kHz frame grid" is a no-op, which
        // silently reverted every boundary to the unsnapped nominal grid —
        // measured at −6 ms per boundary plus a dropped frame when the error
        // wrapped, i.e. continuous playback stutter. The rate must be rejected
        // and fall back explicitly, identically to a genuinely absent rate.
        for bogus in [90_000_000, 500_000, 0] {
            assert_eq!(
                segment_time_range(7, Some(bogus)),
                segment_time_range(7, None),
                "bogus fps {bogus} must not produce its own grid"
            );
        }
        // A real rate still snaps (i.e. the guard rejects only nonsense).
        assert_ne!(
            segment_time_range(7, Some(23_976)),
            segment_time_range(7, None)
        );
    }

    #[::core::prelude::v1::test]
    fn prefetch_window_bounds_to_eof() {
        // Fixed count (the real count is core-aware — see segment_prefetch_ahead).
        // Unknown length → the full window from base+1.
        assert_eq!(prefetch_target_segments(0, None, 4), vec![1, 2, 3, 4]);
        assert_eq!(prefetch_target_segments(10, None, 4), vec![11, 12, 13, 14]);
        // Known length → stop before the last segment index (exclusive).
        assert_eq!(prefetch_target_segments(8, Some(12), 4), vec![9, 10, 11]);
        assert_eq!(prefetch_target_segments(10, Some(12), 4), vec![11]);
        // At/near the end → nothing to prefetch.
        assert_eq!(prefetch_target_segments(11, Some(12), 4), Vec::<u32>::new());
        assert_eq!(prefetch_target_segments(20, Some(12), 4), Vec::<u32>::new());
    }

    #[::core::prelude::v1::test]
    fn prefetch_ahead_is_core_aware_and_bounded() {
        // Software path (None): never zero (always pipeline at least one ahead),
        // and stays modest so a single stream's concurrent encodes don't
        // oversubscribe the cores.
        let n = segment_prefetch_ahead(None);
        assert!(
            (1..=4).contains(&n),
            "sw prefetch-ahead {n} out of sane range"
        );
    }

    /// B219 — a CPU-pinned rendition prefetches at the CPU depth whatever the
    /// GPU could do; a hardware pin or an unpinned hardware-capable codec
    /// scales on the session budget.
    #[::core::prelude::v1::test]
    fn a_cpu_pinned_rendition_prefetches_at_the_cpu_depth() {
        use pharos_transcode::protocol::DeviceId;
        let gpu = DeviceId::hw(pharos_transcode::HwAccel::Nvenc, 0);
        assert_eq!(prefetch_hw_budget(Some(DeviceId::Cpu), true, 8), None);
        assert_eq!(prefetch_hw_budget(Some(gpu), true, 8), Some(8));
        assert_eq!(prefetch_hw_budget(None, true, 8), Some(8));
        assert_eq!(prefetch_hw_budget(None, false, 8), None);
        assert_eq!(
            prefetch_hw_budget(Some(gpu), true, 0),
            None,
            "no budget, no hardware depth"
        );
    }

    #[::core::prelude::v1::test]
    fn prefetch_ahead_scales_with_hw_session_budget() {
        // Hardware path: depth = budget − 2, capped at HW_PREFETCH_MAX_AHEAD (6),
        // reserving 2 sessions for the live segment + audio/second viewer.
        // GTX-1070-class 8-session GPU → 6 ahead (~36 s buffer).
        assert_eq!(segment_prefetch_ahead(Some(8)), 6);
        // Bigger budgets stay capped at 6 (don't flood the queue / starve a
        // second stream's live segment).
        assert_eq!(segment_prefetch_ahead(Some(16)), HW_PREFETCH_MAX_AHEAD);
        // A modest GPU (4 sessions) → 2 ahead, still deeper-basis than pinning
        // to a low core count would give.
        assert_eq!(segment_prefetch_ahead(Some(4)), 2);
        // Never zero even with a tiny 1-session budget — always one ahead.
        assert_eq!(segment_prefetch_ahead(Some(1)), 1);
        assert_eq!(segment_prefetch_ahead(Some(2)), 1);
        // The hardware branch is strictly deeper-or-equal to the software branch
        // at the same nominal count — the whole point of scaling off the GPU
        // budget instead of the CPU thread count.
        assert!(segment_prefetch_ahead(Some(8)) >= segment_prefetch_ahead(None));
    }

    use crate::auth::BuiltinAuth;
    use crate::state::Stores;
    use actix_web::test;
    use actix_web::App;
    use pharos_core::{
        MediaItem, MediaKind, MediaStore, SecretString, TokenStore, UserId, UserPolicy, UserRecord,
        UserStore,
    };

    async fn seed() -> (web::Data<AppState>, String) {
        let stores = Stores::connect("sqlite::memory:").await.unwrap();
        let auth = BuiltinAuth::new(stores.clone());
        let hash = auth.hash_password(&SecretString::new("p")).unwrap();
        let uid = UserId::new();
        stores
            .create(UserRecord {
                id: uid,
                name: "u".into(),
                password_hash: hash,
                policy: UserPolicy::default(),
            })
            .await
            .unwrap();
        let token = stores.issue(uid, "t").await.unwrap();
        stores
            .put(MediaItem {
                id: 7,
                path: "/nonexistent.mkv".into(),
                title: "m".into(),
                kind: MediaKind::Movie,
                ..Default::default()
            })
            .await
            .unwrap();
        let state = web::Data::new(AppState::new(stores, "t".into()));
        (state, token.0.expose().to_string())
    }

    #[actix_web::test]
    async fn master_playlist_requires_auth() {
        let (state, _t) = seed().await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::get()
            .uri("/videos/7/master.m3u8")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 401);
    }

    #[actix_web::test]
    async fn stop_active_encodings_returns_204() {
        // jellyfin-web DELETEs /Videos/ActiveEncodings as the first step of a
        // mid-playback track switch; a 404 here kills its unguarded switch
        // promise chain (the audio never changes). Must answer 204 like Jellyfin.
        let (state, token) = seed().await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::delete()
            .uri(&format!(
                "/videos/activeencodings?deviceId=d&PlaySessionId=nope&api_key={token}"
            ))
            .to_request();
        let resp = test::call_service(&app, req).await;
        // 204 even for an unknown session (idempotent stop, Jellyfin-compatible).
        assert_eq!(resp.status(), 204);
    }

    #[actix_web::test]
    async fn stop_active_encodings_requires_auth() {
        let (state, _t) = seed().await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::delete()
            .uri("/videos/activeencodings?PlaySessionId=x")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 401);
    }

    #[::core::prelude::v1::test]
    fn burn_prefetch_picks_only_window_segments_capped() {
        // 6 s segments, 24 fps. Windows placed in segment INTERIORS (away
        // from the ±500 ms boundary pad, which is shared with the live gate
        // so prefetch and playback produce identical cache keys): 68-70 s is
        // inside segment 11 only; 122-124 s inside segment 20 only.
        let windows = vec![(68_000, 70_000), (122_000, 124_000)];
        let got = burn_prefetch_targets(3, 30, Some(200), &windows, Some(24_000), 4);
        assert_eq!(got, vec![11, 20], "only the window-overlapping segments");

        // Cap honoured: a dense dialogue run yields at most `max`.
        let dense: Vec<(u64, u64)> = (0..20).map(|i| (i * 6_000, i * 6_000 + 6_000)).collect();
        let got = burn_prefetch_targets(3, 30, Some(200), &dense, Some(24_000), 4);
        assert_eq!(got.len(), 4, "front-load is bounded, got {got:?}");

        // No windows in range → nothing (quiet stretch, near prefetch covers it).
        let got = burn_prefetch_targets(3, 10, Some(200), &[(600_000, 606_000)], Some(24_000), 4);
        assert!(got.is_empty());

        // Never past EOF.
        let got = burn_prefetch_targets(3, 30, Some(12), &[(66_000, 72_000)], Some(24_000), 4);
        assert!(
            got.iter().all(|&s| s < 12),
            "past-EOF segment queued: {got:?}"
        );
    }

    async fn seed_with_probe(probe: pharos_core::MediaProbe) -> (web::Data<AppState>, String) {
        let (state, token) = seed_state(probe).await;
        (web::Data::new(state), token)
    }

    async fn seed_state(probe: pharos_core::MediaProbe) -> (AppState, String) {
        let stores = Stores::connect("sqlite::memory:").await.unwrap();
        let auth = BuiltinAuth::new(stores.clone());
        let hash = auth.hash_password(&SecretString::new("p")).unwrap();
        let uid = UserId::new();
        stores
            .create(UserRecord {
                id: uid,
                name: "u".into(),
                password_hash: hash,
                policy: UserPolicy::default(),
            })
            .await
            .unwrap();
        let token = stores.issue(uid, "t").await.unwrap();
        stores
            .put(MediaItem {
                locked: Default::default(),
                id: 9,
                path: "/nonexistent.mkv".into(),
                title: "m".into(),
                kind: MediaKind::Movie,
                book: None,
                probe,
                series: None,
                created_at: None,
                metadata: Default::default(),
                has_primary_art: false,
                art_version: 0,
                match_provider: None,
                match_external_id: None,
                match_source: None,
                match_confidence: None,
                metadata_refreshed_at: None,
                edition: None,
                extra: None,
            })
            .await
            .unwrap();
        let state = AppState::new(stores, "t".into());
        (state, token.0.expose().to_string())
    }

    #[actix_web::test]
    async fn master_playlist_uses_real_resolution_and_bitrate_from_probe() {
        let probe = pharos_core::MediaProbe {
            duration_ms: Some(10_000),
            width: Some(1280),
            height: Some(720),
            bitrate_bps: Some(1_500_000),
            ..Default::default()
        };
        let (state, token) = seed_with_probe(probe).await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::get()
            .uri(&format!("/videos/9/master.m3u8?api_key={token}"))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let s = std::str::from_utf8(&body).unwrap();
        assert!(s.contains("RESOLUTION=1280x720"), "{s}");
        // 1.5 Mbps source + 128 kbps audio overhead = 1_628_000.
        assert!(s.contains("BANDWIDTH=1628000"), "{s}");
        // No `renditions` param → h264-only, v3 (backwards compat + native).
        assert!(s.contains("#EXT-X-VERSION:3"), "{s}");
        assert!(
            !s.contains("vp09"),
            "default master must not advertise vp9: {s}"
        );
    }

    #[actix_web::test]
    async fn browser_h264_master_is_demuxed_cmaf() {
        let probe = pharos_core::MediaProbe {
            duration_ms: Some(10_000),
            width: Some(1280),
            height: Some(720),
            bitrate_bps: Some(1_500_000),
            ..Default::default()
        };
        let (state, token) = seed_with_probe(probe).await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::get()
            .uri(&format!(
                "/videos/9/master.m3u8?api_key={token}&renditions=h264"
            ))
            .insert_header((
                actix_web::http::header::USER_AGENT,
                "Mozilla/5.0 (X11; Linux x86_64) Firefox/152.0",
            ))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let s = std::str::from_utf8(&body).unwrap();
        assert!(
            s.contains("#EXT-X-VERSION:7"),
            "demuxed h264 is fMP4 → v7: {s}"
        );
        assert!(
            s.contains("#EXT-X-MEDIA:TYPE=AUDIO"),
            "demuxed audio group: {s}"
        );
        assert!(
            s.contains("AUDIO=\"aud\""),
            "video rung binds the group: {s}"
        );
        assert!(
            s.contains("/videos/9/h264cmaf/main.m3u8"),
            "video-only h264-cmaf rung: {s}"
        );
        assert!(
            s.contains("avc1") && s.contains("opus"),
            "CODECS lists video + group audio: {s}"
        );
        assert!(
            !s.contains("/videos/9/hls1/") && !s.contains("/Videos/9/main.m3u8"),
            "a demuxed master carries NO muxed mpegts rung: {s}"
        );
    }

    #[actix_web::test]
    async fn native_h264_master_stays_muxed_mpegts() {
        // No Mozilla UA → native path → muxed mpegts master, unchanged.
        let probe = pharos_core::MediaProbe {
            duration_ms: Some(10_000),
            width: Some(1280),
            height: Some(720),
            bitrate_bps: Some(1_500_000),
            ..Default::default()
        };
        let (state, token) = seed_with_probe(probe).await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::get()
            .uri(&format!(
                "/videos/9/master.m3u8?api_key={token}&renditions=h264"
            ))
            .insert_header((
                actix_web::http::header::USER_AGENT,
                "AndroidTV/1.0 ExoPlayer",
            ))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let s = std::str::from_utf8(&body).unwrap();
        assert!(s.contains("#EXT-X-VERSION:3"), "muxed master stays v3: {s}");
        assert!(
            s.contains("/Videos/9/main.m3u8"),
            "muxed mpegts main rung: {s}"
        );
        assert!(
            !s.contains("h264cmaf"),
            "native must not get the CMAF rung: {s}"
        );
        assert!(
            !s.contains("#EXT-X-MEDIA:TYPE=AUDIO"),
            "native muxed master has no demuxed audio group: {s}"
        );
    }

    #[actix_web::test]
    async fn h264cmaf_main_playlist_is_fmp4_video_only() {
        let probe = pharos_core::MediaProbe {
            duration_ms: Some(18_000),
            width: Some(1920),
            height: Some(1080),
            bitrate_bps: Some(3_000_000),
            ..Default::default()
        };
        let (state, token) = seed_with_probe(probe).await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::get()
            .uri(&format!("/videos/9/h264cmaf/main.m3u8?api_key={token}"))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let s = std::str::from_utf8(&body).unwrap();
        assert!(s.contains("#EXT-X-VERSION:7"), "{s}");
        assert!(
            s.contains("#EXT-X-MAP:URI=\"/videos/9/h264cmaf/init.mp4"),
            "declares its own fMP4 init: {s}"
        );
        assert!(s.contains("/videos/9/h264cmaf/0.m4s"), "fMP4 segments: {s}");
        assert!(!s.contains(".ts"), "video-only fMP4, no mpegts: {s}");
    }

    /// The browser master for a 1080p source at `bitrate_bps`, with `extra`
    /// appended to the query.
    async fn browser_master(bitrate_bps: u64, extra: &str) -> String {
        let probe = pharos_core::MediaProbe {
            duration_ms: Some(18_000),
            width: Some(1920),
            height: Some(1080),
            bitrate_bps: Some(bitrate_bps),
            ..Default::default()
        };
        let (state, token) = seed_with_probe(probe).await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::get()
            .uri(&format!(
                "/videos/9/master.m3u8?api_key={token}&renditions=h264{extra}"
            ))
            .insert_header((
                actix_web::http::header::USER_AGENT,
                "Mozilla/5.0 (X11; Linux x86_64) Firefox/152.0",
            ))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        String::from_utf8(body.to_vec()).unwrap()
    }

    fn stream_inf_uris(master: &str) -> Vec<&str> {
        let lines: Vec<&str> = master.lines().collect();
        lines
            .windows(2)
            .filter(|w| w[0].starts_with("#EXT-X-STREAM-INF:"))
            .map(|w| w[1].split('?').next().unwrap_or(""))
            .collect()
    }

    // V644 — `abr=1` lists the source rung plus every ladder rung below it, all
    // bound to the one audio group.
    #[actix_web::test]
    async fn abr_master_lists_the_h264_cmaf_ladder_on_one_audio_group() {
        let s = browser_master(8_000_000, "&abr=1").await;
        assert_eq!(
            stream_inf_uris(&s),
            vec![
                "/videos/9/h264cmaf/main.m3u8",
                "/videos/9/h264cmaf/1080p/main.m3u8",
                "/videos/9/h264cmaf/720p/main.m3u8",
                "/videos/9/h264cmaf/480p/main.m3u8",
                "/videos/9/h264cmaf/360p/main.m3u8",
            ],
            "{s}"
        );
        assert_eq!(s.matches("#EXT-X-MEDIA:TYPE=AUDIO").count(), 1, "{s}");
        for line in s.lines().filter(|l| l.starts_with("#EXT-X-STREAM-INF:")) {
            assert!(line.contains("AUDIO=\"aud\""), "rung off the group: {line}");
            assert!(line.contains("avc1") && line.contains("opus"), "{line}");
        }
        assert!(s.contains("BANDWIDTH=3128000,"), "720p rung bandwidth: {s}");
        assert!(
            s.contains("RESOLUTION=1280x720"),
            "720p rung resolution: {s}"
        );
    }

    // V644 — without `abr=1` the master is the single source rung it always was.
    #[actix_web::test]
    async fn browser_master_without_abr_keeps_the_single_cmaf_rung() {
        // Today's master, byte for byte. The URL ceiling never reached the
        // source rung's BANDWIDTH, and `abr=0` is not `abr=1`.
        let golden = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",DEFAULT=YES,\
             AUTOSELECT=YES,URI=\"/videos/9/vp9/audio.m3u8?api_key=T\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=8128000,CODECS=\"avc1.640028,opus\",\
             AUDIO=\"aud\",RESOLUTION=1920x1080\n\
             /videos/9/h264cmaf/main.m3u8?api_key=T\n";
        let redact = |m: String| -> String {
            let mut out = String::new();
            let mut rest = m.as_str();
            while let Some(i) = rest.find("api_key=") {
                out.push_str(&rest[..i + "api_key=".len()]);
                out.push('T');
                rest = &rest[i + "api_key=".len()..];
                rest = &rest[rest
                    .find(|c: char| !c.is_ascii_hexdigit())
                    .unwrap_or(rest.len())..];
            }
            out.push_str(rest);
            out
        };
        assert_eq!(redact(browser_master(8_000_000, "").await), golden);
        assert_eq!(redact(browser_master(8_000_000, "&abr=0").await), golden);
        let capped = redact(browser_master(8_000_000, "&VideoBitrate=2000000").await);
        assert_eq!(capped.replace("&VideoBitrate=2000000", ""), golden);
        // V1435 — a copy opt-in on a server without the copy surface changes
        // nothing, and `copy` never rides into the rung URLs.
        assert_eq!(redact(browser_master(8_000_000, "&copy=1").await), golden);
    }

    /// The browser master with the copy surface on, and every decision it
    /// counted as `(verdict, reason, count)`.
    async fn copy_master(
        probe: pharos_core::MediaProbe,
        extra: &str,
    ) -> (String, Vec<(String, String, u64)>) {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _metrics = metrics::set_default_local_recorder(&recorder);
        let (mut state, token) = seed_state(probe).await;
        // Never spawned: a blocked decision is made before any index.
        let pool = pharos_transcode::worker::LibavWorkerPool::new("/nonexistent-worker", 1);
        state.copy_surface = Some(std::sync::Arc::new(
            crate::copy_surface::CopySurface::new(pool, &std::env::temp_dir())
                .expect("copy scratch dir"),
        ));
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(state))
                .configure(register),
        )
        .await;
        let req = test::TestRequest::get()
            .uri(&format!(
                "/videos/9/master.m3u8?api_key={token}&renditions=h264{extra}"
            ))
            .insert_header((
                actix_web::http::header::USER_AGENT,
                "Mozilla/5.0 (X11; Linux x86_64) Firefox/152.0",
            ))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let counted = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(k, ..)| k.key().name() == "pharos_copy_surface_decision_total")
            .map(|(k, _, _, v)| {
                let label = |name: &str| {
                    k.key()
                        .labels()
                        .find(|l| l.key() == name)
                        .map(|l| l.value().to_owned())
                        .unwrap_or_default()
                };
                let n = match v {
                    DebugValue::Counter(n) => n,
                    other => panic!("not a counter: {other:?}"),
                };
                (label("verdict"), label("reason"), n)
            })
            .collect();
        (String::from_utf8(body.to_vec()).unwrap(), counted)
    }

    fn h264_probe() -> pharos_core::MediaProbe {
        pharos_core::MediaProbe {
            duration_ms: Some(18_000),
            width: Some(1920),
            height: Some(1080),
            bitrate_bps: Some(8_000_000),
            video_codec: Some("h264".into()),
            ..Default::default()
        }
    }

    // Spec 041 FR-007 — the master and the prewarm skip judge one predicate:
    // a cap blocks copy only below the source's bitrate, or when the source's
    // bitrate is unknown.
    #[::core::prelude::v1::test]
    fn a_cap_blocks_copy_only_below_the_source_bitrate() {
        use crate::copy_surface::CopyBlocker;
        let src = Some(4_000_000);
        assert_eq!(copy_source_blocker(false, Some("h264"), src, None), None);
        assert_eq!(
            copy_source_blocker(false, Some("h264"), src, Some(10_000_000)),
            None
        );
        assert_eq!(
            copy_source_blocker(false, Some("h264"), src, Some(2_000_000)),
            Some(CopyBlocker::BitrateCap)
        );
        assert_eq!(
            copy_source_blocker(false, Some("h264"), None, Some(10_000_000)),
            Some(CopyBlocker::BitrateCap)
        );
        assert_eq!(
            copy_source_blocker(false, Some("hevc"), src, None),
            Some(CopyBlocker::Codec)
        );
        assert_eq!(
            copy_source_blocker(true, Some("h264"), src, None),
            Some(CopyBlocker::SplitParts)
        );
    }

    // Spec 041 FR-007 — a size bound the source already fits leaves copy on;
    // one that shrinks the frame does not.
    #[::core::prelude::v1::test]
    fn a_size_bound_blocks_copy_only_when_it_shrinks_the_frame() {
        use crate::copy_surface::CopyBlocker;
        let item = item_with_video_codec(Some("h264"));
        let opts_with = |limits| {
            let cap = Some(10_000_000);
            let mut opts =
                fmp4_segment_opts_resolved(&item, 0, SegmentVideo::H264, None, cap, None);
            apply_output_size(&mut opts, &item.probe, limits, true);
            opts
        };
        let fits = pharos_transcode::SizeLimits::new(Some(1920), Some(1080));
        assert_eq!(copy_opts_blocker(&opts_with(fits)), None);
        let shrinks = pharos_transcode::SizeLimits::new(None, Some(720));
        assert_eq!(
            copy_opts_blocker(&opts_with(shrinks)),
            Some(CopyBlocker::OutputSize)
        );
    }

    // Spec 041 FR-007 — a `StereoMode=mono` request sends the master to the
    // encode surface, so the prewarm must not skip its warm-up.
    #[::core::prelude::v1::test]
    fn a_mono_request_blocks_the_copy_prewarm_skip() {
        use crate::copy_surface::CopyBlocker;
        let item = item_with_video_codec(Some("h264"));
        let opts = |so| {
            copy_prewarm_opts(
                &item,
                None,
                None,
                pharos_transcode::SizeLimits::default(),
                &Default::default(),
                so,
            )
        };
        assert_eq!(copy_opts_blocker(&opts(None)), None);
        assert_eq!(
            copy_opts_blocker(&opts(qs_stereo_output("StereoMode=mono"))),
            Some(CopyBlocker::Stereo)
        );
    }

    // Spec 041 — a copy request the source cannot take keeps the encode
    // master, and the decision is counted with its reason.
    #[cfg(unix)]
    #[actix_web::test]
    async fn a_copy_request_on_a_non_h264_source_keeps_the_cmaf_master() {
        let probe = pharos_core::MediaProbe {
            video_codec: Some("hevc".into()),
            ..h264_probe()
        };
        let (s, counted) = copy_master(probe, "&copy=1").await;
        assert_eq!(
            stream_inf_uris(&s),
            vec!["/videos/9/h264cmaf/main.m3u8"],
            "{s}"
        );
        assert_eq!(counted, vec![("encode".into(), "codec".into(), 1)]);
    }

    #[cfg(unix)]
    #[actix_web::test]
    async fn a_bitrate_capped_copy_request_is_blocked_on_the_cap() {
        let (s, counted) = copy_master(h264_probe(), "&copy=1&VideoBitrate=2000000").await;
        assert!(!s.contains("h264copy"), "{s}");
        assert_eq!(counted, vec![("encode".into(), "bitrate_cap".into(), 1)]);
    }

    // Disarm check for the two above: without the opt-in nothing is decided,
    // so nothing is counted.
    #[cfg(unix)]
    #[actix_web::test]
    async fn a_master_without_the_copy_opt_in_counts_no_decision() {
        let (s, counted) = copy_master(h264_probe(), "").await;
        assert!(!s.contains("h264copy"), "{s}");
        assert!(counted.is_empty(), "{counted:?}");
    }

    // Spec 041 — one segment per plan range, each EXTINF its own length, the
    // target duration the longest rounded up, the plan token on every URL.
    #[::core::prelude::v1::test]
    fn copy_playlist_lists_each_plan_range_at_its_own_length() {
        use pharos_core::copy_plan::{CopyPlan, CopySegment};
        let seg = |start, end| CopySegment { start, end };
        let plan = CopyPlan {
            timescale: 1000,
            segments: vec![seg(0, 7120), seg(7120, 14000), seg(14000, 18040)],
        };
        let body = render_copy_playlist(&plan, "/videos/9/h264copy", "api_key=T&cp=abc", 0, None);
        let extinf: Vec<&str> = body.lines().filter(|l| l.starts_with("#EXTINF:")).collect();
        assert_eq!(
            extinf,
            vec!["#EXTINF:7.120,", "#EXTINF:6.880,", "#EXTINF:4.040,"]
        );
        assert!(body.contains("#EXT-X-TARGETDURATION:8\n"), "{body}");
        assert!(body.contains("#EXT-X-VERSION:7\n"), "{body}");
        assert!(body.ends_with("#EXT-X-ENDLIST\n"), "{body}");
        assert!(
            body.contains("#EXT-X-MAP:URI=\"/videos/9/h264copy/init.mp4?api_key=T&cp=abc"),
            "{body}"
        );
        assert!(!body.contains("#EXT-X-START"), "{body}");
        let uris: Vec<&str> = body.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(uris.len(), 3, "{body}");
        for (i, uri) in uris.iter().enumerate() {
            assert!(
                uri.starts_with(&format!("/videos/9/h264copy/{i}.m4s?")),
                "{uri}"
            );
            assert!(uri.contains("cp=abc"), "{uri}");
        }
    }

    // V645's server half — the ladder never lists a rung above the URL ceiling,
    // and the source rung advertises the capped bitrate.
    #[actix_web::test]
    async fn abr_master_drops_rungs_above_the_bitrate_ceiling() {
        let s = browser_master(8_000_000, "&abr=1&VideoBitrate=2000000").await;
        assert_eq!(
            stream_inf_uris(&s),
            vec![
                "/videos/9/h264cmaf/main.m3u8",
                "/videos/9/h264cmaf/480p/main.m3u8",
                "/videos/9/h264cmaf/360p/main.m3u8",
            ],
            "{s}"
        );
        assert!(s.contains("BANDWIDTH=2128000,"), "capped source rung: {s}");
    }

    // A rung at or above the source rung's bitrate would be the same encode
    // under another cache key, so it is not listed.
    #[::core::prelude::v1::test]
    fn cmaf_ladder_leaves_out_rungs_at_or_above_the_source_rung() {
        assert_eq!(
            Variant::cmaf_ladder(Some(1080), Some(3_000_000), None),
            vec![Variant::P480, Variant::P360]
        );
        assert_eq!(
            Variant::cmaf_ladder(Some(1080), Some(8_000_000), Some(3_000_000)),
            vec![Variant::P480, Variant::P360]
        );
        assert!(Variant::cmaf_ladder(Some(1080), Some(500_000), None).is_empty());
    }

    // V644 — a rung's playlist sits on the same segment grid as the source
    // rung, with its own init and segments under the rung's path.
    #[actix_web::test]
    async fn cmaf_rung_playlist_shares_the_source_grid() {
        let probe = pharos_core::MediaProbe {
            duration_ms: Some(18_000),
            width: Some(1920),
            height: Some(1080),
            bitrate_bps: Some(8_000_000),
            ..Default::default()
        };
        let (state, token) = seed_with_probe(probe).await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let get = |uri: String| test::TestRequest::get().uri(&uri).to_request();
        let main = test::call_and_read_body(
            &app,
            get(format!("/videos/9/h264cmaf/main.m3u8?api_key={token}")),
        )
        .await;
        let rung = test::call_and_read_body(
            &app,
            get(format!("/videos/9/h264cmaf/720p/main.m3u8?api_key={token}")),
        )
        .await;
        let main = std::str::from_utf8(&main).unwrap();
        let rung = std::str::from_utf8(&rung).unwrap();
        assert!(
            rung.contains("#EXT-X-MAP:URI=\"/videos/9/h264cmaf/720p/init.mp4"),
            "{rung}"
        );
        assert!(rung.contains("/videos/9/h264cmaf/720p/0.m4s"), "{rung}");
        let extinf = |p: &str| -> Vec<String> {
            p.lines()
                .filter(|l| l.starts_with("#EXTINF"))
                .map(str::to_owned)
                .collect()
        };
        assert!(!extinf(main).is_empty(), "{main}");
        assert_eq!(extinf(rung), extinf(main), "rung grid drifted");
        assert_eq!(
            rung.replace("/h264cmaf/720p/", "/h264cmaf/"),
            main,
            "a rung playlist differs only in its paths"
        );
    }

    #[actix_web::test]
    async fn unknown_cmaf_rung_is_404() {
        let (state, token) = seed_with_probe(pharos_core::MediaProbe {
            duration_ms: Some(18_000),
            ..Default::default()
        })
        .await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        for path in ["main.m3u8", "init.mp4", "0.m4s"] {
            let req = test::TestRequest::get()
                .uri(&format!("/videos/9/h264cmaf/4k/{path}?api_key={token}"))
                .to_request();
            let resp = test::call_service(&app, req).await;
            assert_eq!(resp.status(), 404, "{path}");
        }
    }

    #[::core::prelude::v1::test]
    fn cmaf_rung_only_ever_lowers_the_encode_bitrate() {
        let cap = Some(2_000_000);
        assert_eq!(
            cmaf_rung_bitrate(cap, Some(Variant::P720)),
            cap,
            "above the cap"
        );
        assert_eq!(cmaf_rung_bitrate(cap, Some(Variant::P360)), Some(800_000));
        assert_eq!(cmaf_rung_bitrate(cap, None), cap);
        assert_eq!(
            cmaf_rung_bitrate(None, Some(Variant::P360)),
            None,
            "no video"
        );
    }

    // Segment metrics carry the rung: `surface` is a metric label, so every
    // rung's value is distinct from the others and from the source rung's.
    #[::core::prelude::v1::test]
    fn cmaf_rung_surfaces_are_distinct_labels() {
        let mut all = vec!["h264cmaf", "h264cmaf-init"];
        for v in [Variant::P1080, Variant::P720, Variant::P480, Variant::P360] {
            all.push(v.cmaf_surface());
            all.push(v.cmaf_init_surface());
        }
        let n = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), n, "{all:?}");
    }

    async fn master_body(renditions: Option<&str>) -> String {
        let probe = pharos_core::MediaProbe {
            duration_ms: Some(10_000),
            width: Some(1920),
            height: Some(1080),
            bitrate_bps: Some(3_000_000),
            ..Default::default()
        };
        let (state, token) = seed_with_probe(probe).await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let uri = match renditions {
            Some(r) => format!("/videos/9/master.m3u8?api_key={token}&renditions={r}"),
            None => format!("/videos/9/master.m3u8?api_key={token}"),
        };
        let body =
            test::call_and_read_body(&app, test::TestRequest::get().uri(&uri).to_request()).await;
        String::from_utf8(body.to_vec()).unwrap()
    }

    // A master carries EXACTLY ONE video codec — never a muxed-audio h264 rung
    // AND a demuxed-audio-group vp9 rung together. Mixing the two audio models
    // wedges hls.js: the DEFAULT Opus group binds to the muxed h264 variant and
    // the browser buffers forever. When negotiation ranks h264 first (every real
    // browser), the client gets a clean h264-only master.
    #[actix_web::test]
    async fn multi_codec_request_collapses_to_the_first_codec_no_mix() {
        let s = master_body(Some("h264,vp9")).await;
        // h264 ranked first → h264/mpegts master, v3, muxed audio.
        assert!(s.contains("#EXT-X-VERSION:3"), "{s}");
        assert!(
            s.contains("avc1.") && s.contains("/Videos/9/main.m3u8"),
            "h264 rung missing: {s}"
        );
        // The invalid mix: no vp9 surface and NO demuxed audio group alongside
        // the muxed h264 rungs.
        assert!(
            !s.contains("vp09") && !s.contains("/videos/9/vp9/main.m3u8"),
            "h264-first master leaked a vp9 rung (the wedging mix): {s}"
        );
        assert!(
            !s.contains("#EXT-X-MEDIA:TYPE=AUDIO"),
            "a muxed-audio h264 master must not carry a demuxed audio group: {s}"
        );
    }

    // A client that ranks vp9 first (genuinely h264-incapable) gets a clean
    // vp9-only master — its own audio group, no stray h264 rung.
    #[actix_web::test]
    async fn vp9_first_request_collapses_to_a_clean_vp9_master() {
        let s = master_body(Some("vp9,h264")).await;
        assert!(s.contains("#EXT-X-VERSION:7"), "{s}");
        assert!(
            s.contains("CODECS=\"vp09.00.40.08,opus\"") && s.contains("/videos/9/vp9/main.m3u8"),
            "vp9 rung missing: {s}"
        );
        assert!(
            !s.contains("/Videos/9/main.m3u8"),
            "vp9-first master leaked an h264 mpegts rung (the wedging mix): {s}"
        );
    }

    #[actix_web::test]
    async fn h264_only_rendition_is_v3_no_vp9() {
        let s = master_body(Some("h264")).await;
        assert!(s.contains("#EXT-X-VERSION:3"), "{s}");
        assert!(s.contains("avc1."), "{s}");
        assert!(!s.contains("vp09"), "h264-only must not advertise vp9: {s}");
    }

    #[actix_web::test]
    async fn vp9_only_rendition_lists_only_vp9() {
        let s = master_body(Some("vp9")).await;
        assert!(s.contains("#EXT-X-VERSION:7"), "{s}");
        assert!(s.contains("vp09."), "{s}");
        // No h264 mpegts rung when the client only asked for vp9.
        assert!(
            !s.contains("/Videos/9/main.m3u8"),
            "vp9-only leaked an h264 rung: {s}"
        );
    }

    #[::core::prelude::v1::test]
    fn target_video_bitrate_clamps_into_window() {
        assert_eq!(target_video_bitrate(Some(100_000)), HLS_MIN_BITRATE_BPS);
        // A source below the ceiling is honoured (better than the old 8M cap).
        assert_eq!(target_video_bitrate(Some(10_000_000)), 10_000_000);
        // Above the 12 Mbps ceiling clamps (B52 — 40M was unencodable in
        // realtime on the CPU-only box; froze VP9 playback).
        assert_eq!(target_video_bitrate(Some(25_000_000)), HLS_MAX_BITRATE_BPS);
        assert_eq!(target_video_bitrate(Some(2_500_000)), 2_500_000);
        assert_eq!(target_video_bitrate(None), HLS_MAX_BITRATE_BPS);
    }

    #[::core::prelude::v1::test]
    fn effective_video_bitrate_honours_cap_bounded_by_source() {
        // Client picks 40 Mbps, source is 25 Mbps → clamped to the 12 Mbps
        // realtime ceiling (B52), not the source (which the box can't encode
        // in realtime).
        assert_eq!(
            effective_video_bitrate(Some(40_000_000), Some(25_000_000)),
            HLS_MAX_BITRATE_BPS,
            "an over-ceiling pick+source clamps to the realtime ceiling"
        );
        // Source BELOW the ceiling is honoured (no wasteful over-encode).
        assert_eq!(
            effective_video_bitrate(Some(40_000_000), Some(9_000_000)),
            9_000_000,
            "a 40 Mbps pick on a 9 Mbps source encodes at source"
        );
        // Client cap BELOW source → honour the client's (lower) choice.
        assert_eq!(
            effective_video_bitrate(Some(6_000_000), Some(25_000_000)),
            6_000_000
        );
        // No cap → source-derived, up to the ceiling.
        assert_eq!(
            effective_video_bitrate(None, Some(30_000_000)),
            HLS_MAX_BITRATE_BPS
        );
        // Both above the ceiling → clamp to the ceiling.
        assert_eq!(
            effective_video_bitrate(Some(80_000_000), Some(60_000_000)),
            HLS_MAX_BITRATE_BPS
        );
        // Unknown source → the cap (bounded by ceiling).
        assert_eq!(effective_video_bitrate(Some(10_000_000), None), 10_000_000);
        // Tiny source still floored at the minimum.
        assert_eq!(
            effective_video_bitrate(Some(40_000_000), Some(100_000)),
            HLS_MIN_BITRATE_BPS
        );
    }

    #[::core::prelude::v1::test]
    fn qs_video_bitrate_cap_parses_case_insensitively() {
        assert_eq!(
            qs_video_bitrate_cap("PlaySessionId=abc&VideoBitrate=6000000&api_key=x"),
            Some(6_000_000)
        );
        // Case-insensitive key, as jellyfin clients vary the casing.
        assert_eq!(
            qs_video_bitrate_cap("videobitrate=4000000"),
            Some(4_000_000)
        );
        // Absent, zero, and unparseable all yield None (no constraint).
        assert_eq!(qs_video_bitrate_cap("PlaySessionId=abc"), None);
        assert_eq!(qs_video_bitrate_cap("VideoBitrate=0"), None);
        assert_eq!(qs_video_bitrate_cap("VideoBitrate=lots"), None);
    }

    #[::core::prelude::v1::test]
    fn min_opt_folds_caps_treating_none_as_unbounded() {
        assert_eq!(min_opt(Some(6_000_000), Some(2_000_000)), Some(2_000_000));
        assert_eq!(min_opt(Some(6_000_000), None), Some(6_000_000));
        assert_eq!(min_opt(None, Some(6_000_000)), Some(6_000_000));
        assert_eq!(min_opt(None, None), None);
    }

    #[::core::prelude::v1::test]
    fn variant_ladder_filters_to_source_height() {
        // 4K source → every variant up to 1080p (current cap).
        let v = Variant::ladder_for(Some(2160), None);
        assert_eq!(v.len(), 4);
        assert!(v.contains(&Variant::P1080));

        // 720p source → 720p + 480p + 360p only.
        let v = Variant::ladder_for(Some(720), None);
        assert_eq!(v.len(), 3);
        assert!(!v.contains(&Variant::P1080));
        assert!(v.contains(&Variant::P720));

        // 240p source — no variant matches; ladder still includes 360p
        // so a phone has *something* to play.
        let v = Variant::ladder_for(Some(240), None);
        assert_eq!(v, vec![Variant::P360]);

        // Unknown height — assume 1080p.
        let v = Variant::ladder_for(None, None);
        assert_eq!(v.len(), 4);
    }

    #[::core::prelude::v1::test]
    fn variant_ladder_drops_rungs_above_session_cap() {
        // 1 Mbps cap → only 360p (800k) qualifies; 480p (1.5 Mbps),
        // 720p (3 Mbps), 1080p (5 Mbps) all drop.
        let v = Variant::ladder_for(Some(2160), Some(1_000_000));
        assert_eq!(v, vec![Variant::P360]);

        // 3 Mbps cap admits 720p + 480p + 360p (all ≤ 3 Mbps).
        let v = Variant::ladder_for(Some(2160), Some(3_000_000));
        assert_eq!(v.len(), 3);
        assert!(!v.contains(&Variant::P1080));
        assert!(v.contains(&Variant::P720));

        // No cap = full ladder.
        let v = Variant::ladder_for(Some(2160), None);
        assert_eq!(v.len(), 4);
    }

    #[::core::prelude::v1::test]
    fn audio_variant_ladder_filters_against_source_and_cap() {
        // 320 kbps source + no cap → 256 / 192 / 128 / 96 / 64.
        let v = AudioVariant::ladder_for(Some(320_000), None);
        assert_eq!(v.len(), 5);

        // 100 kbps cap → only 96k + 64k.
        let v = AudioVariant::ladder_for(Some(320_000), Some(100_000));
        assert_eq!(v, vec![AudioVariant::A96, AudioVariant::A64]);

        // 50 kbps source → no rung qualifies, fallback to 64k.
        let v = AudioVariant::ladder_for(Some(50_000), None);
        assert_eq!(v, vec![AudioVariant::A64]);
    }

    #[::core::prelude::v1::test]
    fn audio_variant_name_roundtrip() {
        for av in [
            AudioVariant::A256,
            AudioVariant::A192,
            AudioVariant::A128,
            AudioVariant::A96,
            AudioVariant::A64,
        ] {
            assert_eq!(AudioVariant::from_name(av.name()), Some(av));
        }
        assert_eq!(AudioVariant::from_name("nope"), None);
    }

    #[::core::prelude::v1::test]
    fn codecs_string_emits_rfc6381_for_common_codecs() {
        // H.264 High@4.0 + AAC LC.
        assert_eq!(
            codecs_string(Some("h264"), Some("High"), Some(40), Some("aac")),
            "avc1.640028,mp4a.40.2"
        );
        // VP9 Profile 0 + Opus.
        assert_eq!(
            codecs_string(Some("vp9"), Some("Profile 0"), None, Some("opus")),
            "vp09.00.41.08,opus"
        );
        // HEVC Main 10.
        let s = codecs_string(Some("hevc"), Some("Main 10"), Some(150), None);
        assert!(s.starts_with("hvc1.2.4.L150"), "{s}");
        // Audio-only fallback (no video codec).
        assert_eq!(codecs_string(None, None, None, Some("mp3")), "mp4a.40.34");
        // No probe data at all → backward-compat fallback.
        assert_eq!(
            codecs_string(None, None, None, None),
            "avc1.640028,mp4a.40.2"
        );
    }

    #[::core::prelude::v1::test]
    fn hls_output_codecs_advertise_transcode_target_not_source() {
        // A legacy AVI/DivX (mpeg4) source is re-encoded to H.264 + AAC:
        // the master playlist must NOT advertise `mpeg4` (which the browser
        // rejects), but an avc1 token. This is the "Playback Error" fix.
        let s = hls_output_codecs_string(Some("mpeg4"), Some("Simple Profile"), Some(1));
        assert!(s.starts_with("avc1."), "mpeg4 must advertise avc1, got {s}");
        assert!(s.ends_with(",mp4a.40.2"), "audio must be AAC, got {s}");
        assert!(!s.contains("mpeg4"), "must not leak the source codec: {s}");

        // vp9 / mpeg2 likewise re-encode to H.264.
        assert!(hls_output_codecs_string(Some("vp9"), None, None).starts_with("avc1."));
        assert!(hls_output_codecs_string(Some("mpeg2video"), None, None).starts_with("avc1."));

        // An h264 source stays h264 in the segments → advertise avc1 with its
        // real profile/level + AAC audio.
        assert_eq!(
            hls_output_codecs_string(Some("h264"), Some("High"), Some(40)),
            "avc1.640028,mp4a.40.2"
        );
        // hevc source is RE-ENCODED to H.264 by this pipeline (no HEVC output
        // encoder), so the master must advertise avc1 — NOT hvc1, which browsers
        // reject as undecodable HEVC even though the segments are H.264.
        let hevc = hls_output_codecs_string(Some("hevc"), Some("Main"), Some(120));
        assert!(
            hevc.starts_with("avc1."),
            "hevc must advertise avc1, got {hevc}"
        );
        assert!(!hevc.contains("hvc1"), "must not leak hvc1: {hevc}");
    }

    #[::core::prelude::v1::test]
    fn variant_name_roundtrip() {
        for v in [Variant::P1080, Variant::P720, Variant::P480, Variant::P360] {
            assert_eq!(Variant::from_name(v.name()), Some(v));
        }
        assert_eq!(Variant::from_name("nope"), None);
    }

    fn item_with_video_codec(codec: Option<&str>) -> pharos_core::MediaItem {
        pharos_core::MediaItem {
            locked: Default::default(),
            id: 1,
            path: "/x".into(),
            title: "t".into(),
            kind: MediaKind::Movie,
            book: None,
            probe: pharos_core::MediaProbe {
                duration_ms: Some(60_000),
                width: Some(1920),
                height: Some(1080),
                bitrate_bps: Some(4_000_000),
                video_codec: codec.map(|s| s.to_string()),
                // One IMAGE subtitle stream at ABSOLUTE ffprobe index 2 →
                // per-codec index si=0. Image (PGS) so the burn-in tests
                // exercise the absolute→relative mapping (text subs are never
                // burned — they're delivered as an External rendition).
                subtitle_tracks: vec![pharos_core::SubtitleTrack {
                    stream_index: 2,
                    codec: Some("hdmv_pgs_subtitle".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            series: None,
            created_at: None,
            metadata: Default::default(),
            has_primary_art: false,
            art_version: 0,
            match_provider: None,
            match_external_id: None,
            match_source: None,
            match_confidence: None,
            metadata_refreshed_at: None,
            edition: None,
            extra: None,
        }
    }

    #[::core::prelude::v1::test]
    fn fallback_keeps_h264_transcode_for_unknown_codec() {
        // VP9 / AV1 / mpeg2 etc. → safe H.264 re-encode.
        let item = item_with_video_codec(Some("vp9"));
        let opts = build_segment_opts(None, &item, 0, None, None);
        assert!(matches!(
            opts.video,
            Some(pharos_transcode::SegmentVideo::H264)
        ));
        assert!(opts.video_bitrate_bps.is_some());
    }

    #[::core::prelude::v1::test]
    fn fallback_reencodes_even_h264_source() {
        // B45 — `-c:v copy` per-segment HLS is structurally broken (PTS reset
        // every segment because `-output_ts_offset` is inert under copy,
        // keyframe-sloppy durations off the EXTINF grid, multichannel AAC
        // passthrough Firefox can't decode). Even an h264 source re-encodes.
        let item = item_with_video_codec(Some("h264"));
        let opts = build_segment_opts(None, &item, 0, None, None);
        assert!(matches!(
            opts.video,
            Some(pharos_transcode::SegmentVideo::H264)
        ));
        assert!(
            opts.video_bitrate_bps.is_some(),
            "re-encode needs a -b:v cap"
        );
    }

    #[::core::prelude::v1::test]
    fn fallback_reencodes_hevc_to_h264() {
        // HEVC must be RE-ENCODED, never copied: the master playlist advertises
        // avc1 for an HEVC source, so copying HEVC bytes under that manifest
        // breaks h264-only clients (Firefox/Safari) with a manifestParsingError
        // and poisons the segment cache with an undecodable segment.
        for codec in ["hevc", "h265", "HEVC", "Hevc"] {
            let item = item_with_video_codec(Some(codec));
            let opts = build_segment_opts(None, &item, 0, None, None);
            assert!(
                matches!(opts.video, Some(pharos_transcode::SegmentVideo::H264)),
                "codec {codec} must re-encode to H264, got {:?}",
                opts.video,
            );
            assert!(
                opts.video_bitrate_bps.is_some(),
                "re-encode needs a -b:v cap"
            );
        }
    }

    #[::core::prelude::v1::test]
    fn fallback_burns_image_subs_on_h264_source() {
        // B45 — h264 sources re-encode now, so image-sub burn-in works on
        // them too (it silently no-op'd under the old `-c:v copy` fallback).
        let item = item_with_video_codec(Some("h264"));
        let opts = build_segment_opts(None, &item, 0, None, Some(2));
        assert_eq!(opts.burn_subtitle_stream_index, Some(0));
    }

    #[::core::prelude::v1::test]
    fn video_remux_session_reencodes_on_segment_surface() {
        // B45 — a VideoRemux decision (copy-compatible video) must still
        // re-encode on the segmented-HLS surface; `-c:v copy` segments are
        // structurally broken (see build_segment_opts).
        let item = item_with_video_codec(Some("h264"));
        let session = crate::transcode_sessions::TranscodeSession {
            media_id: item.id,
            decision: crate::api::jellyfin::device_profile::Decision::VideoRemux {
                target_container: "ts".into(),
                target_audio_codec: Some("aac".into()),
            },
            source_probe: item.probe.clone(),
            burn_subtitle_indices: Default::default(),
            holder: pharos_core::SessionHolder {
                user_id: pharos_core::UserId::new(),
                token_id: "test-token-id".into(),
            },
        };
        let opts = build_segment_opts(Some(session), &item, 0, None, None);
        assert!(matches!(
            opts.video,
            Some(pharos_transcode::SegmentVideo::H264)
        ));
        assert!(
            opts.video_bitrate_bps.is_some(),
            "re-encode needs a -b:v cap"
        );
        assert!(matches!(
            opts.audio_codec(),
            Some(pharos_transcode::SegmentAudio::Aac)
        ));
        assert!(matches!(
            opts.container,
            pharos_transcode::SegmentContainer::Mpegts
        ));
    }

    /// A session for a client that renders text subtitles itself. The empty
    /// burn set is the point: it means "this client needs nothing burned",
    /// which is different from having no session at all.
    fn session_burning_nothing(
        item: &pharos_core::MediaItem,
    ) -> crate::transcode_sessions::TranscodeSession {
        crate::transcode_sessions::TranscodeSession {
            media_id: item.id,
            decision: crate::api::jellyfin::device_profile::Decision::Transcode {
                target_container: "ts".into(),
                target_video_codec: Some("h264".into()),
                target_audio_codec: Some("aac".into()),
                max_video_bitrate_bps: None,
            },
            source_probe: item.probe.clone(),
            burn_subtitle_indices: Default::default(),
            holder: pharos_core::SessionHolder {
                user_id: pharos_core::UserId::new(),
                token_id: "test-token-id".into(),
            },
        }
    }

    /// The live outage: jellyfin-web puts `SubtitleStreamIndex=3` on every
    /// segment URL whenever the viewer has subtitles on, including for the
    /// `subrip` tracks Firefox renders itself. Burning it cost a filter graph
    /// per segment and a 60-second encode queue — the client timed out at 20 s
    /// and retried, which made the queue worse.
    #[::core::prelude::v1::test]
    fn a_text_sub_the_session_says_the_client_renders_is_not_burned() {
        let item = item_with_subs(); // abs 3 = "ass" (text), abs 2 = image
        let opts = build_segment_opts(
            Some(session_burning_nothing(&item)),
            &item,
            0,
            None,
            Some(3),
        );
        assert_eq!(
            opts.burn_subtitle_stream_index, None,
            "a text sub the client renders itself must not be burned"
        );
        assert!(!opts.burn_subtitle_is_text);
    }

    /// An image subtitle has no text rendition to fall back to, so an empty
    /// burn set must NOT stop it burning — otherwise the viewer gets nothing.
    #[::core::prelude::v1::test]
    fn an_image_sub_still_burns_even_when_the_session_burns_nothing() {
        let item = item_with_subs();
        let opts = build_segment_opts(
            Some(session_burning_nothing(&item)),
            &item,
            0,
            None,
            Some(2),
        );
        assert_eq!(opts.burn_subtitle_stream_index, Some(0));
    }

    /// A track the session DOES list still burns — the ASS-on-Android case
    /// (B104) must not regress into "never burn text".
    #[::core::prelude::v1::test]
    fn a_text_sub_the_session_lists_still_burns() {
        let item = item_with_subs();
        let mut session = session_burning_nothing(&item);
        session.burn_subtitle_indices.insert(3);
        let opts = build_segment_opts(Some(session), &item, 0, None, Some(3));
        assert_eq!(opts.burn_subtitle_stream_index, Some(1));
        assert!(opts.burn_subtitle_is_text);
    }

    #[::core::prelude::v1::test]
    fn fallback_keeps_subtitle_burn_in_when_transcoding() {
        // Re-encode path retains the requested burn-in, MAPPED from the
        // absolute ffprobe index (2) to the per-codec subtitle index (si=0).
        let item = item_with_video_codec(Some("vp9"));
        let opts = build_segment_opts(None, &item, 0, None, Some(2));
        assert_eq!(opts.burn_subtitle_stream_index, Some(0));
    }

    /// Task 6 fixture — extends `item_with_video_codec`'s single IMAGE track
    /// (abs idx 2) with a second, TEXT/ASS track at abs idx 3 (per-codec
    /// relative index 1, since the subtitle-filter's `si=N` counts across
    /// ALL subtitle streams in appearance order, not per codec kind).
    fn item_with_subs() -> pharos_core::MediaItem {
        let mut item = item_with_video_codec(Some("h264"));
        item.probe.subtitle_tracks.push(pharos_core::SubtitleTrack {
            stream_index: 3,
            codec: Some("ass".into()),
            ..Default::default()
        });
        item
    }

    /// B139 — the prewarm must warm the CONTAINER the client fetches, and the
    /// key it builds must be the key the CMAF route asks for.
    ///
    /// Warming mpegts for a browser is the B136 inversion by container rather
    /// than position: three background encodes spent on bytes nobody reads,
    /// while the cold ffmpeg spawn lands on the very first request the prewarm
    /// exists to absorb. Both halves of the waste, on the commonest path.
    ///
    /// Asserting "it is fMP4" alone would be too weak — a warmed key that
    /// differs in any encode-affecting field is just as unreachable as an
    /// mpegts one, and equally silent (V92: both paths simply produce
    /// segments). So this pins the whole `SegmentOpts` the prewarm builds
    /// against the one `h264cmaf_segment` builds from identical inputs.
    #[::core::prelude::v1::test]
    fn a_browser_prewarm_builds_the_key_the_cmaf_route_requests() {
        let item = item_with_subs();
        let seg = 7;
        let cap = Some(3_000_000u64);

        // The prewarm and the CMAF route now call THIS function with the same
        // inputs, so key equality holds by construction rather than by
        // coincidence — which is the point of the refactor, and also why
        // asserting `warmed == served` here would be tautology dressed as a
        // test. What is worth pinning is the shape that makes the key
        // reachable, and the cap folding that the previous prewarm did
        // differently (it post-clamped, this folds via effective_video_bitrate
        // — the drift that would have made every warmed browser segment miss).
        let warmed = fmp4_segment_opts_resolved(&item, seg, SegmentVideo::H264, None, cap, None);

        assert_eq!(
            warmed.container,
            SegmentContainer::Fmp4,
            "a browser is served CMAF; warming mpegts warms bytes it never fetches"
        );
        assert_eq!(
            warmed.audio,
            AudioDelivery::Separate,
            "the browser rung's video segments are audio-free — a muxed key is \
             a different cache entry"
        );
        assert_eq!(
            warmed.video_bitrate_bps,
            Some(effective_video_bitrate(cap, item.probe.bitrate_bps)),
            "the cap must be folded the way the CMAF route folds it; the old \
             prewarm post-clamped instead, which is a different key"
        );
        assert_eq!(
            warmed.window.start_seconds(),
            pharos_core::SegmentWindow::for_segment(
                seg,
                source_frame_rate(item.probe.frame_rate_mille),
                item.probe.duration_ms.map(|ms| ms as f64 / 1000.0),
            )
            .start_seconds(),
            "the warmed window must sit on the grid the playlist enumerates"
        );

        // And the mpegts path must be untouched for native clients.
        let native = build_segment_opts(None, &item, seg, None, None);
        assert_eq!(
            native.container,
            SegmentContainer::Mpegts,
            "native clients keep the mpegts rung"
        );
        assert_ne!(
            native.container, warmed.container,
            "the two renditions must remain distinct keys — if they collapsed, \
             this test would pass while proving nothing"
        );
    }

    /// B136 — the prewarm must cover the segment playback STARTS on. Warming
    /// 0..3 on a resume is not a partial win, it is an inversion: the three
    /// warmed segments are never fetched and the one gating playback is cold,
    /// so the cold-spawn stall lands on precisely the request the prewarm
    /// exists to cover. The live case was a resume at 91.9 min warming
    /// segments 0, 1, 2 while playback began at 918.
    #[::core::prelude::v1::test]
    fn prewarm_starts_at_the_resume_segment_not_at_zero() {
        // 8732.933 s of media at 23.976 fps — the title this was measured on.
        let dur_ms = Some(8_732_933u64);
        let fps = Some(23_976u32);

        // From the beginning: still segment 0.
        assert_eq!(prewarm_base_segment(0, dur_ms, fps), Some(0));

        // The measured resume: 91.9 min = 5514 s -> 5514/6 = segment 919.
        let ticks = (5514.0f64 * 1e7) as u64;
        assert_eq!(
            prewarm_base_segment(ticks, dur_ms, fps),
            Some(919),
            "a resume must warm the segment containing the resume point"
        );

        // The grid, not arithmetic done here, decides the boundary: the last
        // instant of segment 0 and the first of segment 1 must land either side.
        assert_eq!(
            prewarm_base_segment((5.99 * 1e7) as u64, dur_ms, fps),
            Some(0)
        );
        assert_eq!(
            prewarm_base_segment((6.01 * 1e7) as u64, dur_ms, fps),
            Some(1)
        );

        // Past the end warms nothing rather than clamping to the last segment —
        // clamping would warm bytes no client will request.
        assert_eq!(
            prewarm_base_segment((9_000.0 * 1e7) as u64, dur_ms, fps),
            None
        );

        // No duration means no grid to bound against. Falling back to 0 would
        // be actively wrong for a resume, so it declines.
        assert_eq!(prewarm_base_segment(ticks, None, fps), None);
        // ...but a from-the-start play still warms the opening.
        assert_eq!(prewarm_base_segment(0, None, fps), Some(0));
    }

    /// V234 — burning a subtitle into a packed 3D source keeps the layout at
    /// every segment-opts default, and a client that asked for 2D still gets 2D.
    #[::core::prelude::v1::test]
    fn a_burned_subtitle_on_packed_3d_keeps_the_layout() {
        use pharos_core::Video3DFormat as F;
        use pharos_transcode::StereoOutput::{Mono2D, Preserve};
        for format in [
            F::HalfSideBySide,
            F::FullSideBySide,
            F::HalfTopAndBottom,
            F::FullTopAndBottom,
        ] {
            // TEXT burn through the MPEG-TS/native builder.
            let mut text = item_with_subs();
            text.probe.video_3d_format = Some(format);
            let opts = build_segment_opts(None, &text, 0, None, Some(3));
            assert!(opts.burn_subtitle_stream_index.is_some(), "{format:?}");
            assert_eq!(opts.stereo_output, Preserve, "{format:?} ts");

            // IMAGE burn through the CMAF builder.
            let mut image = item_with_video_codec(Some("h264"));
            image.probe.video_3d_format = Some(format);
            image
                .probe
                .subtitle_tracks
                .push(pharos_core::SubtitleTrack {
                    stream_index: 3,
                    codec: Some("hdmv_pgs_subtitle".into()),
                    ..Default::default()
                });
            let opts =
                fmp4_segment_opts_resolved(&image, 0, SegmentVideo::H264, Some(3), None, None);
            assert!(opts.burn_subtitle_stream_index.is_some(), "{format:?}");
            assert_eq!(opts.stereo_output, Preserve, "{format:?} cmaf");
        }
        // The client's own request is what downmixes.
        assert_eq!(qs_stereo_output("StereoMode=mono"), Some(Mono2D));
        assert_eq!(qs_stereo_output("StereoMode=preserve"), Some(Preserve));
    }

    #[::core::prelude::v1::test]
    fn build_segment_opts_burns_text_sub_and_flags_is_text() {
        // Task 6 — a TEXT/ASS `SubtitleStreamIndex` (Tasks 4/5 forward these
        // for burn-required clients) must now yield a burn index too, MAPPED
        // to the per-codec relative index (abs 3 -> si=1), with
        // `burn_subtitle_is_text` set so Task 7 picks the `subtitles=`
        // filter instead of `overlay`.
        let item = item_with_subs();
        let opts = build_segment_opts(None, &item, 0, None, Some(3));
        assert_eq!(opts.burn_subtitle_stream_index, Some(1));
        assert!(opts.burn_subtitle_is_text);

        // The existing IMAGE track still burns, but is NOT flagged text.
        let opts = build_segment_opts(None, &item, 0, None, Some(2));
        assert_eq!(opts.burn_subtitle_stream_index, Some(0));
        assert!(!opts.burn_subtitle_is_text);

        // No selection -> no burn, and the flag stays false.
        let opts = build_segment_opts(None, &item, 0, None, None);
        assert_eq!(opts.burn_subtitle_stream_index, None);
        assert!(!opts.burn_subtitle_is_text);
    }

    /// ADR-0070 — an HDR source is tonemapped on every transcode path, an SDR
    /// source never, and each decision is counted with its source range.
    #[::core::prelude::v1::test]
    fn hdr_sources_are_tonemapped_and_the_decision_is_counted() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        use pharos_transcode::Tonemap;
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let _guard = metrics::set_default_local_recorder(&recorder);

        let mut item = item_with_subs();
        for (transfer, want) in [
            (None, Tonemap::Off),
            (Some("bt709"), Tonemap::Off),
            (Some("smpte2084"), Tonemap::HdrToSdr),
            (Some("arib-std-b67"), Tonemap::HdrToSdr),
        ] {
            item.probe.color_transfer = transfer.map(str::to_string);
            let opts = build_segment_opts(None, &item, 0, None, None);
            assert_eq!(opts.tonemap, want, "{transfer:?}");
        }

        let mut seen = Vec::new();
        for (ck, _, _, v) in snapshotter.snapshot().into_vec() {
            if ck.key().name() != "pharos_transcode_tonemap_total" {
                continue;
            }
            let label = |n: &str| {
                ck.key()
                    .labels()
                    .find(|l| l.key() == n)
                    .map(|l| l.value().to_string())
                    .unwrap_or_default()
            };
            if let DebugValue::Counter(c) = v {
                seen.push((label("tonemap"), label("source_range"), c));
            }
        }
        seen.sort();
        assert_eq!(
            seen,
            vec![
                ("hdr_to_sdr".into(), "HDR10".into(), 1),
                ("hdr_to_sdr".into(), "HLG".into(), 1),
                ("off".into(), "SDR".into(), 2),
            ]
        );
    }

    #[actix_web::test]
    async fn vp9_segment_opts_burns_text_sub_and_flags_is_text() {
        // Task 6 — same contract as `build_segment_opts` above, exercised on
        // the VP9/fMP4 segment-opts builder (brief's specified test target).
        let stores = Stores::connect("sqlite::memory:").await.unwrap();
        let state = web::Data::new(AppState::new(stores, "t".into()));
        let req = test::TestRequest::default().to_http_request();
        let item = item_with_subs();

        let opts = vp9_segment_opts(&state, &req, &item, 0, None, Some(3)).await;
        assert_eq!(opts.burn_subtitle_stream_index, Some(1));
        assert!(opts.burn_subtitle_is_text);

        let opts = vp9_segment_opts(&state, &req, &item, 0, None, Some(2)).await;
        assert_eq!(opts.burn_subtitle_stream_index, Some(0));
        assert!(!opts.burn_subtitle_is_text);

        let opts = vp9_segment_opts(&state, &req, &item, 0, None, None).await;
        assert_eq!(opts.burn_subtitle_stream_index, None);
        assert!(!opts.burn_subtitle_is_text);
    }

    #[actix_web::test]
    async fn h264_cmaf_segment_opts_is_audio_free_h264_fmp4() {
        // The whole point of the demuxed h264 rung: the video segment carries NO
        // audio, so its cache key never varies by AudioStreamIndex — an
        // audio-track switch then reuses the cached video instead of
        // cold-re-transcoding it.
        let stores = Stores::connect("sqlite::memory:").await.unwrap();
        let state = web::Data::new(AppState::new(stores, "t".into()));
        let req = test::TestRequest::default().to_http_request();
        let item = item_with_subs();

        let opts =
            fmp4_segment_opts(&state, &req, &item, 0, SegmentVideo::H264, Some(1), None).await;
        assert_eq!(opts.container, SegmentContainer::Fmp4);
        assert_eq!(opts.video, Some(SegmentVideo::H264));
        assert_eq!(opts.audio_codec(), None, "video segment must be audio-free");
        assert_eq!(opts.audio_source_stream_index, None);

        // A DIFFERENT audio index yields identical audio-affecting fields, so the
        // segment cache key is audio-independent.
        let opts2 =
            fmp4_segment_opts(&state, &req, &item, 0, SegmentVideo::H264, Some(2), None).await;
        assert_eq!(opts2.audio_codec(), None);
        assert_eq!(opts2.audio_source_stream_index, None);
        assert_eq!(opts.video_bitrate_bps, opts2.video_bitrate_bps);
    }

    #[::core::prelude::v1::test]
    fn fallback_falls_back_to_h264_when_probe_has_no_video_codec() {
        // Defensive: a probe row predating the codec migration shows
        // no video codec; we must still pick a working target.
        let item = item_with_video_codec(None);
        let opts = build_segment_opts(None, &item, 0, None, None);
        assert!(matches!(
            opts.video,
            Some(pharos_transcode::SegmentVideo::H264)
        ));
    }

    #[actix_web::test]
    async fn master_playlist_lists_each_variant_below_source_height() {
        let probe = pharos_core::MediaProbe {
            duration_ms: Some(10_000),
            width: Some(1920),
            height: Some(1080),
            bitrate_bps: Some(5_000_000),
            ..Default::default()
        };
        let (state, token) = seed_with_probe(probe).await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::get()
            .uri(&format!("/videos/9/master.m3u8?api_key={token}"))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let s = std::str::from_utf8(&body).unwrap();
        // Baseline "main" entry retained.
        assert!(s.contains("/Videos/9/main.m3u8"), "{s}");
        // Each ladder rung renders a STREAM-INF + variant URL.
        for name in ["1080p", "720p", "480p", "360p"] {
            assert!(
                s.contains(&format!("/Videos/9/variants/{name}.m3u8")),
                "{s}"
            );
        }
        // 720p variant advertises its bitrate.
        assert!(s.contains("BANDWIDTH=3128000"), "{s}");
    }

    async fn master_for(probe: pharos_core::MediaProbe, query: &str, web: bool) -> String {
        let (state, token) = seed_with_probe(probe).await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let mut req =
            test::TestRequest::get().uri(&format!("/videos/9/master.m3u8?api_key={token}{query}"));
        if web {
            req = req.insert_header((
                actix_web::http::header::USER_AGENT,
                "Mozilla/5.0 (X11; Linux x86_64) Firefox/152.0",
            ));
        }
        let body = test::call_and_read_body(&app, req.to_request()).await;
        String::from_utf8(body.to_vec()).unwrap()
    }

    fn probe_4k() -> pharos_core::MediaProbe {
        pharos_core::MediaProbe {
            duration_ms: Some(10_000),
            width: Some(3840),
            height: Some(2160),
            bitrate_bps: Some(20_000_000),
            ..Default::default()
        }
    }

    #[actix_web::test]
    async fn the_master_advertises_the_size_the_main_rendition_is_encoded_at() {
        let s = master_for(probe_4k(), "&MaxWidth=1920", false).await;
        let main_inf = s
            .lines()
            .zip(s.lines().skip(1))
            .find(|(_, u)| u.contains("/Videos/9/main.m3u8"))
            .map(|(inf, _)| inf)
            .unwrap();
        assert!(main_inf.contains("RESOLUTION=1920x1080"), "{s}");
        // And never the 4K source.
        assert!(!s.contains("RESOLUTION=3840x2160"), "{s}");
    }

    #[actix_web::test]
    async fn the_master_drops_rungs_taller_than_max_height() {
        let s = master_for(probe_4k(), "&MaxHeight=720", false).await;
        for name in ["1080p", "1440p", "2160p"] {
            assert!(!s.contains(&format!("variants/{name}.m3u8")), "{name}: {s}");
        }
        for name in ["720p", "480p"] {
            assert!(s.contains(&format!("variants/{name}.m3u8")), "{name}: {s}");
        }
        assert!(
            s.contains("RESOLUTION=1280x720"),
            "main is bounded too: {s}"
        );
        // Unbounded: the master is what it was.
        let all = master_for(probe_4k(), "", false).await;
        assert!(all.contains("RESOLUTION=3840x2160"), "{all}");
    }

    #[actix_web::test]
    async fn the_cmaf_master_advertises_the_bounded_size_too() {
        let s = master_for(probe_4k(), "&renditions=h264&abr=1&MaxHeight=720", true).await;
        assert!(s.contains("RESOLUTION=1280x720"), "{s}");
        assert!(!s.contains("RESOLUTION=3840x2160"), "{s}");
        assert!(!s.contains("h264cmaf/1080p/"), "{s}");
    }

    #[actix_web::test]
    async fn variant_playlist_unknown_name_404s() {
        let (state, token) = seed().await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::get()
            .uri(&format!("/videos/7/variants/8k.m3u8?api_key={token}"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 404);
    }

    #[actix_web::test]
    async fn named_variant_playlist_routes_segments_to_named_path() {
        let probe = pharos_core::MediaProbe {
            duration_ms: Some(6_000),
            width: Some(1280),
            height: Some(720),
            bitrate_bps: Some(3_000_000),
            ..Default::default()
        };
        let (state, token) = seed_with_probe(probe).await;
        let app = test::init_service(App::new().app_data(state).configure(register)).await;
        let req = test::TestRequest::get()
            .uri(&format!("/videos/9/variants/720p.m3u8?api_key={token}"))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let s = std::str::from_utf8(&body).unwrap();
        assert!(s.contains("/videos/9/hls1/720p/0.ts"), "{s}");
    }

    /// Tag order is fixed by the shared renderer, so these read as one list.
    fn tags(body: &str) -> Vec<&str> {
        body.lines().filter(|l| l.starts_with("#EXT")).collect()
    }

    #[::core::prelude::v1::test]
    fn every_surface_renders_one_playlist_skeleton() {
        // Four surfaces used to build four bodies. The tags they share are
        // now emitted once, so a tag cannot be added to three playlists and
        // forgotten in the fourth.
        let uri = |seg: u32| format!("/videos/9/hls1/720p/{seg}.ts?q=1");
        let mpegts = MediaPlaylist {
            cache_epoch: 0,
            version: 3,
            independent_segments: true,
            init_uri: None,
            start_offset_secs: None,
            segment_uri: &uri,
            parts: Vec::new(),
        }
        .render(20.0, Some(23_976));

        let cmaf_uri = |seg: u32| format!("/videos/9/h264cmaf/{seg}.m4s?q=1");
        let cmaf = MediaPlaylist {
            cache_epoch: 0,
            version: 7,
            independent_segments: true,
            init_uri: Some("/videos/9/h264cmaf/init.mp4?q=1".into()),
            start_offset_secs: Some(12.5),
            segment_uri: &cmaf_uri,
            parts: Vec::new(),
        }
        .render(20.0, Some(23_976));

        // The header is fixed; the EXTINFs come from the grid, so this
        // asserts the skeleton without re-stating frame-snapped durations
        // (a literal here would agree with a drifting grid and prove nothing).
        let mut expected = vec![
            "#EXTM3U".to_string(),
            "#EXT-X-VERSION:3".to_string(),
            "#EXT-X-INDEPENDENT-SEGMENTS".to_string(),
            "#EXT-X-PLAYLIST-TYPE:VOD".to_string(),
            "#EXT-X-TARGETDURATION:6".to_string(),
            "#EXT-X-MEDIA-SEQUENCE:0".to_string(),
        ];
        for (_seg, _start, len) in playlist_segments(20.0, Some(23_976)) {
            expected.push(format!("#EXTINF:{len:.3},"));
        }
        expected.push("#EXT-X-ENDLIST".to_string());
        assert_eq!(tags(&mpegts), expected, "{mpegts}");

        // The fMP4 surface differs by exactly two tags, both in fixed
        // positions: the init map (which must precede any media) and the
        // resume hint.
        assert!(
            cmaf.contains("#EXT-X-MAP:URI=\"/videos/9/h264cmaf/init.mp4?q=1\"\n"),
            "{cmaf}"
        );
        let map_at = cmaf.find("#EXT-X-MAP").expect("map tag");
        let first_media = cmaf.find("#EXTINF").expect("media");
        assert!(map_at < first_media, "init map must precede media: {cmaf}");
        assert!(
            cmaf.contains("#EXT-X-START:TIME-OFFSET=12.500,PRECISE=YES"),
            "{cmaf}"
        );

        // Everything else is shared, tag for tag.
        let strip = |b: &str| {
            tags(b)
                .into_iter()
                .filter(|t| !t.starts_with("#EXT-X-MAP") && !t.starts_with("#EXT-X-START"))
                .map(|t| t.replace("VERSION:7", "VERSION:3"))
                .collect::<Vec<_>>()
        };
        assert_eq!(strip(&mpegts), strip(&cmaf));
    }

    #[::core::prelude::v1::test]
    fn a_playlist_advertises_exactly_the_segments_the_grid_defines() {
        // A playlist that enumerated more segments than the bounds check
        // accepts would 404 its own tail.
        let uri = |seg: u32| format!("/videos/9/vp9/{seg}.m4s");
        let body = MediaPlaylist {
            cache_epoch: 0,
            version: 7,
            independent_segments: true,
            init_uri: None,
            start_offset_secs: None,
            segment_uri: &uri,
            parts: Vec::new(),
        }
        .render(20.0, Some(23_976));
        let expected: Vec<(u32, f64, f64)> = playlist_segments(20.0, Some(23_976)).collect();
        assert_eq!(
            body.matches("#EXTINF").count(),
            expected.len(),
            "one EXTINF per grid segment: {body}"
        );
        for (seg, _s, _l) in expected {
            assert_eq!(
                body.matches(&format!("/videos/9/vp9/{seg}.m4s")).count(),
                1,
                "segment {seg} listed exactly once: {body}"
            );
        }
    }

    #[::core::prelude::v1::test]
    fn a_playlist_omits_the_resume_hint_when_starting_from_zero() {
        let uri = |seg: u32| format!("/videos/9/vp9/{seg}.m4s");
        let body = MediaPlaylist {
            cache_epoch: 0,
            version: 7,
            independent_segments: false,
            init_uri: None,
            start_offset_secs: None,
            segment_uri: &uri,
            parts: Vec::new(),
        }
        .render(12.0, None);
        assert!(!body.contains("#EXT-X-START"), "{body}");
        assert!(!body.contains("#EXT-X-INDEPENDENT-SEGMENTS"), "{body}");
    }
    /// The init and every media segment are served `immutable, max-age=1y`, so
    /// a browser keeps them indefinitely. The URL must therefore identify the
    /// GENERATION that produced the bytes — otherwise a client keeps serving
    /// itself an old init while fetching new-generation segments, whose SPS it
    /// does not describe (issue #114). That failure lives in the browser cache,
    /// so no amount of server-side cache wiping clears it: observed in
    /// production when CMAF moved from libx264 to NVENC, where the fault
    /// survived a full server cache wipe AND a playback restart.
    ///
    /// The generation carried is the COMPOSED one — the base version plus a
    /// digest of the device table's placement state — and it has to be the very
    /// string the server-side cache reconciles against, so this reads
    /// `pharos_cache::generation()` rather than re-deriving it. A URL change
    /// without a wipe leaves stale bytes on disk; a wipe without a URL change
    /// leaves the browser's `immutable` init in place. Both readers, one value.
    /// 008 — a URL-backed item with no resolver configured fails with a message
    /// that names the reason, and a LOCAL item is unaffected.
    ///
    /// Without the first half, `[remote].enabled = false` would hand ffmpeg a
    /// `ytdlp://` path and the viewer would see a protocol error naming nothing
    /// actionable. Without the second, the check would have taken every local
    /// item offline and this test would still pass.
    #[tokio::test]
    async fn a_remote_item_without_a_resolver_says_so() {
        let stores = crate::state::Stores::connect("sqlite::memory:")
            .await
            .expect("stores");
        let state = crate::state::AppState::new(stores, "test".into());
        assert!(state.remote.is_none(), "the default is no resolver");

        let remote = pharos_core::RemoteRef::new("youtube", "dQw4w9WgXcQ")
            .expect("valid ref")
            .to_synthetic_path();
        let err = transcode_source(&state, &remote, true)
            .await
            .expect_err("a remote item cannot play without a resolver");
        let msg = err.to_string();
        assert!(
            msg.contains("remote"),
            "the failure must name the feature that is off: {msg}"
        );

        // A local item resolves to itself, resolver or no resolver.
        let local = std::path::Path::new("/media/Movies/Film BC.mkv");
        assert_eq!(
            transcode_source(&state, local, true)
                .await
                .expect("a local item never needs a resolver"),
            local.to_path_buf()
        );
    }

    #[test]
    async fn a_shared_init_rendition_uri_carries_the_cache_generation() {
        let gen = pharos_cache::generation();
        assert!(
            gen.starts_with(&pharos_cache::HLS_GEN_VERSION.to_string()),
            "the base version must stay legible in the URL: {gen}"
        );

        // With a playback query string, the generation is appended.
        let req = actix_web::test::TestRequest::get()
            .uri("/videos/9/h264cmaf.m3u8?PlaySessionId=abc")
            .to_http_request();
        let local = std::path::Path::new("/media/Movies/Film BC.mkv");
        let qs = rendition_qs(&req, local, None);
        assert!(
            qs.ends_with(&format!("g={gen}")),
            "generation must be present: {qs}"
        );
        assert!(
            qs.contains("PlaySessionId=abc"),
            "playback params kept: {qs}"
        );

        // With no playback params the query string is still well-formed —
        // a bare `?&g=` would be a malformed URI.
        let bare = actix_web::test::TestRequest::get()
            .uri("/videos/9/h264cmaf.m3u8")
            .to_http_request();
        let qs = rendition_qs(&bare, local, None);
        assert_eq!(qs, format!("g={gen}"), "no stray separator: {qs}");
        assert!(!qs.starts_with('&'));

        // 008 / V132 — a URL-backed item carries its SOURCE generation too, and
        // a local one does not. Both halves matter: without `s=` the browser
        // keeps this item's init for a year after the source re-resolved, and
        // emitting it unconditionally would change every local URL and make
        // every client re-fetch a cache that is still perfectly valid.
        let remote = pharos_core::RemoteRef::new("youtube", "dQw4w9WgXcQ")
            .expect("valid ref")
            .to_synthetic_path();
        let remote_qs = rendition_qs(&bare, &remote, None);
        let sg = pharos_cache::hls_cache::SourceGen::for_source(&remote);
        assert!(
            !sg.is_local(),
            "a synthetic path must be a resolvable source"
        );
        assert_eq!(remote_qs, format!("g={gen}&s={}", sg.get()));
        assert!(
            !qs.contains("s="),
            "a local item's URL must be unchanged by 008: {qs}"
        );

        // The mpegts rung answers the same V132 question and was missed. It
        // repeats its parameter sets per segment, so it is exempt from the
        // `#114` init hazard `g=` exists for and never adopted `rendition_qs`
        // — but `serve_segment` hands its `.ts` files back
        // `max-age=31536000, immutable` like every other segment, so a
        // re-resolved source would otherwise leave a year of the previous
        // resolution's bytes in the browser.
        let ts_local = source_qs(&bare, local, None);
        assert!(
            !ts_local.contains("s="),
            "a local mpegts URL must be byte-identical to what it was: {ts_local}"
        );
        assert!(
            !ts_local.contains("g="),
            "and must NOT gain the placement generation, which would change \
             every existing local segment URL for a rung that cannot suffer \
             #114: {ts_local}"
        );
        assert_eq!(
            source_qs(&bare, &remote, None),
            format!("s={}", sg.get()),
            "a URL-backed mpegts rung carries its source generation"
        );
        let with_params = actix_web::test::TestRequest::get()
            .uri("/videos/9/main.m3u8?PlaySessionId=abc")
            .to_http_request();
        assert_eq!(
            source_qs(&with_params, &remote, None),
            format!("PlaySessionId=abc&s={}", sg.get()),
            "and keeps the playback params it was given"
        );

        // And the placement generation is still there — `s=` supplements `g=`,
        // it does not replace it. They answer different questions.
        assert!(remote_qs.contains(&format!("g={gen}")));

        // A grouped edition's file shares its item's id, so its URLs must
        // differ from the primary's or a browser holds the wrong init.
        let edition = std::path::Path::new("/media/Movies/Film BC - 3D.HSBS.mkv");
        let eg = pharos_cache::hls_cache::SourceGen::for_read(edition, Some("3d-hsbs"));
        assert_eq!(
            rendition_qs(&bare, edition, Some("3d-hsbs")),
            format!("g={gen}&s={}", eg.get())
        );
        assert_eq!(
            source_qs(&bare, edition, Some("3d-hsbs")),
            format!("s={}", eg.get())
        );
    }

    #[::core::prelude::v1::test]
    fn the_selected_media_source_reaches_variant_and_segment_urls() {
        let req = actix_web::test::TestRequest::get()
            .uri("/videos/9/master.m3u8?mediaSourceId=0000000000000000000000000000002a-3d-hsbs&Static=false")
            .to_http_request();
        assert_eq!(
            playback_qs(&req),
            "MediaSourceId=0000000000000000000000000000002a-3d-hsbs"
        );
    }

    /// V1154 — a split film's playlist lists each later part after a
    /// discontinuity, with the part's own init and segments, all reading the
    /// part's file through its media source id.
    #[::core::prelude::v1::test]
    fn a_split_films_playlist_runs_on_into_its_parts() {
        let part = HlsPart {
            source_id: "0000000000000000000000000000002a-part-2".into(),
            path: "/m/G/G (2003) cd2.mp4".into(),
            edition: "part-2".into(),
            duration_seconds: 9.0,
            frame_rate_mille: Some(25_000),
            burn_timing: None,
        };
        let qs = "PlaySessionId=p&MediaSourceId=0000000000000000000000000000002a&g=17";
        // A part shares its film's id, so its segments carry its own source
        // generation, as an edition's do.
        assert!(
            part_qs(qs, &part).starts_with(
                "PlaySessionId=p&g=17&MediaSourceId=0000000000000000000000000000002a-part-2&s="
            ),
            "{}",
            part_qs(qs, &part)
        );
        let part_qs_value = part_qs(qs, &part);
        let pl = MediaPlaylist {
            version: 7,
            independent_segments: true,
            init_uri: Some(format!("/videos/7/vp9/init.mp4?{qs}")),
            start_offset_secs: None,
            cache_epoch: 0,
            segment_uri: &|seg| format!("/videos/7/vp9/{seg}.m4s?{qs}"),
            parts: vec![PlaylistPart {
                duration_secs: part.duration_seconds,
                frame_rate_mille: part.frame_rate_mille,
                init_uri: Some(format!("/videos/7/vp9/init.mp4?{part_qs_value}")),
                segment_uri: Box::new(|seg| {
                    format!("/videos/7/vp9/{seg}.m4s?{}", part_qs(qs, &part))
                }),
            }],
        };
        let body = pl.render(12.0, Some(25_000));
        let lines: Vec<&str> = body.lines().collect();
        let at = lines
            .iter()
            .position(|l| *l == "#EXT-X-DISCONTINUITY")
            .expect("a discontinuity before the second part");
        assert_eq!(
            lines.get(at + 1).copied(),
            Some(format!("#EXT-X-MAP:URI=\"/videos/7/vp9/init.mp4?{part_qs_value}\"").as_str())
        );
        let first: Vec<_> = lines[..at]
            .iter()
            .filter(|l| l.starts_with("/videos/"))
            .collect();
        let second: Vec<_> = lines[at..]
            .iter()
            .filter(|l| l.starts_with("/videos/"))
            .collect();
        assert_eq!(first.len(), 2, "{body}");
        assert_eq!(second.len(), 2, "{body}");
        assert!(
            second[0].starts_with("/videos/7/vp9/0.m4s?") && second[0].contains("-part-2&s="),
            "{body}"
        );
        assert_eq!(lines.last().copied(), Some("#EXT-X-ENDLIST"));
    }

    /// T121 — the epoch, when set, must reach the URLs a client is handed.
    #[::core::prelude::v1::test]
    fn a_cache_epoch_is_stamped_onto_segment_and_init_uris() {
        let pl = MediaPlaylist {
            version: 7,
            independent_segments: true,
            init_uri: Some("/videos/7/h264cmaf/init.mp4?g=17".to_string()),
            start_offset_secs: None,
            cache_epoch: 3,
            segment_uri: &|seg| format!("/videos/7/h264cmaf/{seg}.m4s?g=17"),
            parts: Vec::new(),
        };
        let body = pl.render(12.0, Some(24_000));
        assert!(
            body.contains("/videos/7/h264cmaf/0.m4s?g=17&e=3"),
            "a purged item's segment URLs must differ from the ones a client \
             already cached: {body}"
        );
        assert!(
            body.contains("init.mp4?g=17&e=3"),
            "a stale init under fresh segments is its own decode failure: {body}"
        );
    }

    /// …and an item that was never purged emits URLs byte-identical to the
    /// ones it emitted before this existed. Otherwise shipping T121 would
    /// itself invalidate every client's cache for the whole library — the
    /// cold-start cliff, caused by the mechanism meant to avoid needing it.
    #[::core::prelude::v1::test]
    fn an_unpurged_item_carries_no_epoch_parameter() {
        let pl = MediaPlaylist {
            version: 7,
            independent_segments: true,
            init_uri: Some("/videos/7/h264cmaf/init.mp4?g=17".to_string()),
            start_offset_secs: None,
            cache_epoch: 0,
            segment_uri: &|seg| format!("/videos/7/h264cmaf/{seg}.m4s?g=17"),
            parts: Vec::new(),
        };
        let body = pl.render(12.0, Some(24_000));
        assert!(!body.contains("e="), "no epoch parameter at all: {body}");
    }

    /// The separator has to follow whatever the surface already emitted; the
    /// mpegts variant builds URLs with a query and the audio rendition does
    /// too, so a hardcoded `?` would produce two of them.
    #[::core::prelude::v1::test]
    fn the_epoch_appends_correctly_whether_or_not_a_query_exists() {
        assert_eq!(with_cache_epoch("/a/0.ts", 2), "/a/0.ts?e=2");
        assert_eq!(with_cache_epoch("/a/0.ts?g=17", 2), "/a/0.ts?g=17&e=2");
        assert_eq!(with_cache_epoch("/a/0.ts?g=17", 0), "/a/0.ts?g=17");
    }
}

/// Prewarms for a play session that selected a grouped edition (B252).
#[cfg(test)]
mod prewarm_edition_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::state::Stores;
    use pharos_cache::hls_cache::SourceGen;
    use pharos_core::{AlternateMediaSource, MediaItem, MediaKind, MediaProbe, MediaStore};
    use std::path::{Path, PathBuf};

    const EDITION: &str = "3d-hsbs";

    /// Item 7 with a 3D edition, behind a cache whose encoder is a stub that
    /// prints segment bytes. Returns the state, the cache root and the
    /// edition's path.
    async fn seed(dir: &Path) -> (web::Data<AppState>, PathBuf, PathBuf) {
        seed_with(dir, None).await
    }

    /// [`seed`], with a transcode scheduler attached when given.
    async fn seed_with(
        dir: &Path,
        sched: Option<pharos_transcode::scheduler::TranscodeScheduler>,
    ) -> (web::Data<AppState>, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let stores = Stores::connect("sqlite::memory:").await.unwrap();
        let primary = dir.join("Film.mkv");
        let edition = dir.join("Film - 3D.HSBS.mkv");
        std::fs::write(&primary, b"primary").unwrap();
        std::fs::write(&edition, b"edition").unwrap();
        let probe = MediaProbe {
            duration_ms: Some(60_000),
            width: Some(1920),
            height: Some(1080),
            bitrate_bps: Some(1_000_000),
            video_codec: Some("mpeg4".into()),
            audio_codec: Some("mp3".into()),
            ..Default::default()
        };
        stores
            .put(MediaItem {
                id: 7,
                path: primary,
                title: "Film".into(),
                kind: MediaKind::Movie,
                probe: MediaProbe {
                    alternate_sources: vec![AlternateMediaSource {
                        id: EDITION.into(),
                        path: edition.clone(),
                        probe: Some(Box::new(probe.clone())),
                        ..Default::default()
                    }],
                    ..probe
                },
                ..Default::default()
            })
            .await
            .unwrap();
        let bin = dir.join("stub-ffmpeg");
        // The smallest box sequence the cache will publish for an fMP4
        // rendition (ftyp, moov, moof, mdat), and above its 64-byte floor.
        let boxes = format!(
            "\\000\\000\\000\\014ftypiso6\\000\\000\\000\\020moov{s8}\\000\\000\\000\\020moof{s8}\\000\\000\\000\\150mdat{s96}",
            s8 = "s".repeat(8),
            s96 = "s".repeat(96),
        );
        std::fs::write(&bin, format!("#!/bin/sh\nprintf '{boxes}'\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A subdirectory: the cache wipes everything else in its root.
        let cache =
            pharos_cache::HlsSegmentCache::new(dir.join("cache"), 1 << 30).with_ffmpeg(&bin);
        let root = cache.root().to_path_buf();
        let mut state = AppState::new(stores, "t".into()).with_hls_cache(cache);
        if let Some(sched) = sched {
            state = state.with_transcode_scheduler(sched);
        }
        (web::Data::new(state), root, edition)
    }

    /// Segment filenames under item 7 once `want` of them have landed, or
    /// whatever is there after the timeout.
    ///
    /// The deadline is 30 s (V1554). `seed_with` points the cache at a shell
    /// stub that prints fixed boxes, so the wait is not encode time: it is
    /// three stub spawns plus the prewarm task's scheduling, which a busy CI
    /// runner stretched past the old 5 s (B1551).
    /// A pass still returns as soon as `want` segments land.
    async fn warmed(root: &Path, want: usize) -> Vec<String> {
        warmed_within(root, want, WARMED_POLLS).await
    }

    /// 1200 polls of 25 ms: the 30 s a positive wait allows.
    const WARMED_POLLS: usize = 1200;
    /// 200 polls of 25 ms: how long a check that no extra segment appears
    /// watches. It waits out its whole window on a pass, so it keeps the
    /// old 5 s rather than the positive deadline.
    const NO_EXTRA_POLLS: usize = 200;

    async fn warmed_within(root: &Path, want: usize, polls: usize) -> Vec<String> {
        let mut names = Vec::new();
        // Only finished segments count: an encode in flight is a
        // `{name}.{n}.ts.tmp` until its rename, and a slow runner can show
        // `want` of those before any segment lands. The read after the last
        // sleep counts too, so a segment landing in the final interval does.
        for poll in 0..=polls {
            names = std::fs::read_dir(root.join("7"))
                .map(|d| {
                    d.filter_map(|e| e.ok()?.file_name().into_string().ok())
                        .filter(|n| !n.ends_with(".prov.json") && !n.ends_with(".tmp"))
                        .collect()
                })
                .unwrap_or_default();
            if names.len() >= want || poll == polls {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        names
    }

    #[actix_web::test]
    async fn a_group_seek_warms_the_edition_a_member_is_playing() {
        let td = tempfile::TempDir::new().unwrap();
        let (state, root, edition_path) = seed(td.path()).await;
        let item = super::super::media_source::load_named(
            &state,
            super::super::media_source::Route::Hls,
            7,
            Some(&format!(
                "{}-{EDITION}",
                pharos_jellyfin_api::dto::wire_item_id(7)
            )),
        )
        .await
        .unwrap();
        assert_eq!(item.edition.as_deref(), Some(EDITION));
        let mut opts = build_segment_opts(None, &item, 0, None, None);
        // Muxed audio copies from a continuous encode the stub cannot produce;
        // the source key does not depend on it.
        opts.audio = pharos_transcode::AudioDelivery::Separate;
        state.note_segment_opts("ps-member", 7, item.edition.as_deref(), &opts);

        prewarm_group_seek(&state, 7, 30_000);

        let gen = format!(
            "-g{}",
            SourceGen::for_read(&edition_path, Some(EDITION)).get()
        );
        let names = warmed(&root, 3).await;
        assert_eq!(
            names.len(),
            3,
            "the landing segment and two behind it: {names:?}"
        );
        assert!(
            names.iter().all(|n| n.contains(&gen)),
            "every warmed segment must be keyed by the edition's file ({gen}), \
             not the primary's: {names:?}"
        );
    }

    /// The prewarm exists to be READ. A bounded client's segment request must
    /// land on the file the prewarm wrote: same size, same name, no second
    /// encode. (The unbounded prewarm used to key the full-size name and the
    /// client's `MaxWidth` request missed it.)
    #[actix_web::test]
    async fn the_cold_start_prewarm_writes_the_name_a_bounded_request_reads() {
        let td = tempfile::TempDir::new().unwrap();
        let (state, root, _edition) = seed(td.path()).await;
        let session = crate::transcode_sessions::TranscodeSession {
            media_id: 7,
            decision: crate::api::jellyfin::device_profile::Decision::Transcode {
                target_container: "ts".into(),
                target_video_codec: Some("h264".into()),
                target_audio_codec: Some("aac".into()),
                max_video_bitrate_bps: None,
            },
            source_probe: MediaProbe::default(),
            burn_subtitle_indices: Default::default(),
            holder: pharos_core::SessionHolder {
                user_id: pharos_core::UserId::new(),
                token_id: "test-token-id".into(),
            },
        };
        // What PlaybackInfo does with `MaxWidth=1280`: bake it into the URL the
        // prewarm and the client both read.
        let url = "/videos/7/master.m3u8?PlaySessionId=ps-bound&renditions=h264&MaxWidth=1280";
        prewarm_cold_start(
            &state,
            PrewarmRoute::Jellyfin,
            session,
            "ps-bound",
            None,
            None,
            None,
            super::super::output_size::qs_size_limits(url),
            0,
            true,
            None,
            false,
            None,
        );
        let want = COLD_START_PREWARM_SEGS as usize;
        let warmed_names = warmed(&root, want).await;
        assert_eq!(warmed_names.len(), want, "{warmed_names:?}");
        assert!(
            warmed_names.iter().all(|n| n.ends_with("_1280x720.ts")),
            "every prewarmed segment is keyed by the bounded size: {warmed_names:?}"
        );

        // The client's own request, through the production request-side builder.
        let item = super::super::media_source::load_named(
            &state,
            super::super::media_source::Route::Hls,
            7,
            None,
        )
        .await
        .unwrap();
        let req = actix_web::test::TestRequest::get()
            .uri("/videos/7/h264cmaf/main/0.m4s?PlaySessionId=ps-bound&MaxWidth=1280")
            .to_http_request();
        let opts = fmp4_segment_opts(&state, &req, &item, 0, SegmentVideo::H264, None, None).await;
        assert_eq!(
            opts.output_size,
            pharos_transcode::OutputSize::new(1280, 720),
            "the request plans the size the prewarm did"
        );
        state
            .hls
            .as_ref()
            .unwrap()
            .segment_bytes_keyed(
                item.id,
                0,
                opts.audio_source_stream_index,
                opts.burn_subtitle_stream_index,
                &item.path,
                item.edition.as_deref(),
                &opts,
                JobClass::Interactive,
                StreamKey::of("ps-bound"),
                PlayheadSeed::StatesTheStart,
            )
            .await
            .unwrap();
        assert_eq!(
            warmed_within(&root, want + 1, NO_EXTRA_POLLS).await.len(),
            want,
            "the request read a prewarmed file instead of encoding its own"
        );
    }

    /// B1373 / V1343 — the base segment encodes alone, and the rest follow it
    /// in order, never alongside it.
    #[actix_web::test]
    async fn cold_start_warms_one_segment_at_a_time_base_first() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let order = Arc::new(Mutex::new(Vec::new()));
        warm_in_order(180..183, |seg| {
            let (in_flight, peak, order) = (in_flight.clone(), peak.clone(), order.clone());
            async move {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                order.lock().unwrap().push(seg);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
            }
        })
        .await;
        assert_eq!(peak.load(Ordering::SeqCst), 1, "warms never overlap");
        assert_eq!(
            *order.lock().unwrap(),
            vec![180, 181, 182],
            "base first, then in order"
        );
    }

    #[actix_web::test]
    async fn a_cold_start_warms_the_edition_playback_info_negotiated() {
        let td = tempfile::TempDir::new().unwrap();
        let (state, root, edition_path) = seed(td.path()).await;
        let session = crate::transcode_sessions::TranscodeSession {
            media_id: 7,
            decision: crate::api::jellyfin::device_profile::Decision::Transcode {
                target_container: "ts".into(),
                target_video_codec: Some("h264".into()),
                target_audio_codec: Some("aac".into()),
                max_video_bitrate_bps: None,
            },
            source_probe: MediaProbe::default(),
            burn_subtitle_indices: Default::default(),
            holder: pharos_core::SessionHolder {
                user_id: pharos_core::UserId::new(),
                token_id: "test-token-id".into(),
            },
        };

        // The demuxed CMAF rendition: its segments are video-only, so the stub
        // encoder needs no continuous audio behind it.
        prewarm_cold_start(
            &state,
            PrewarmRoute::Jellyfin,
            session,
            "ps-cold",
            None,
            None,
            None,
            pharos_transcode::SizeLimits::default(),
            0,
            true,
            Some(format!(
                "{}-{EDITION}",
                pharos_jellyfin_api::dto::wire_item_id(7)
            )),
            false,
            None,
        );

        let gen = format!(
            "-g{}",
            SourceGen::for_read(&edition_path, Some(EDITION)).get()
        );
        let names = warmed(&root, COLD_START_PREWARM_SEGS as usize).await;
        assert_eq!(names.len(), COLD_START_PREWARM_SEGS as usize, "{names:?}");
        assert!(
            names.iter().all(|n| n.contains(&gen)),
            "every warmed segment must be keyed by the edition's file ({gen}), \
             not the primary's: {names:?}"
        );
    }

    /// A native client's `grant` must warm the segments its own first request
    /// reads. Native clients play through hls.js in a browser engine, so they
    /// are served the demuxed CMAF master; warming mpegts would be wasted
    /// encoder time and leave the cold encode on the first request.
    async fn native_grant(
        state: &web::Data<AppState>,
        resume_ticks: u64,
    ) -> crate::services::playback::Grant {
        use pharos_core::{UserDataStore as _, UserStore as _};
        let user = pharos_core::User {
            id: pharos_core::UserId::new(),
            name: "native".into(),
            policy: Default::default(),
            has_password: true,
        };
        state
            .stores
            .create(pharos_core::UserRecord {
                id: user.id,
                name: user.name.clone(),
                password_hash: pharos_core::SecretString::new("pw"),
                policy: Default::default(),
            })
            .await
            .unwrap();
        state
            .stores
            .set_user_data(
                user.id,
                7,
                pharos_core::UserItemData {
                    last_played_position_ticks: resume_ticks,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let caps = crate::services::playback::Capabilities {
            video_codecs: vec!["h264".into()],
            audio_codecs: vec!["aac".into()],
            containers: vec!["mp4".into()],
            max_bitrate: 0,
            hdr: true,
            image_subtitles: Vec::new(),
            copy_surface: false,
        };
        crate::services::playback::grant(
            state,
            &user,
            7,
            &crate::services::playback::GrantRequest {
                capabilities: &caps,
                audio_stream_index: None,
                subtitle_stream_index: None,
                token: "native-token",
                client_is_remote: false,
                version: "",
                device: None,
                resumes: "",
            },
        )
        .await
        .ok()
        .unwrap()
    }

    /// V1365 — an init request says whether it paid an encode. Cold first, then
    /// warm off the same key; both are countable under `temp`.
    #[::core::prelude::v1::test]
    fn an_init_request_is_counted_cold_then_warm() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let td = tempfile::TempDir::new().unwrap();
                let (state, _root, _edition) = seed(td.path()).await;
                let item = super::super::media_source::load_named(
                    &state,
                    super::super::media_source::Route::Hls,
                    7,
                    None,
                )
                .await
                .unwrap();
                let opts =
                    fmp4_segment_opts_resolved(&item, 0, SegmentVideo::H264, None, None, None);
                let req = actix_web::test::TestRequest::default().to_http_request();
                for _ in 0..2 {
                    // Outcome is not the point: the stub's moov is not a real one.
                    let _ = init_from_segment(
                        &state,
                        &req,
                        &item,
                        (0, InitFrom::Start),
                        &opts,
                        None,
                        "h264cmaf-init",
                    )
                    .await;
                }
            })
        });
        let count = |temp: &str| -> u64 {
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter_map(|(ck, _, _, v)| {
                    let k = ck.key();
                    let labels: Vec<String> = k
                        .labels()
                        .map(|l| format!("{}={}", l.key(), l.value()))
                        .collect();
                    match v {
                        DebugValue::Counter(n)
                            if k.name() == "pharos_init_segment_total"
                                && labels.contains(&"surface=h264cmaf-init".to_string())
                                && labels.contains(&"from=start".to_string())
                                && labels.contains(&format!("temp={temp}")) =>
                        {
                            Some(n)
                        }
                        _ => None,
                    }
                })
                .sum()
        };
        assert_eq!(
            count("cold"),
            1,
            "the first init request encodes: pharos_init_segment_total{{temp=cold}}"
        );
        assert_eq!(
            count("warm"),
            1,
            "the second init request reads the same segment: pharos_init_segment_total{{temp=warm}}"
        );
    }

    /// An init whose source cannot be resolved fails before any segment is
    /// asked for, and is still counted: the failure path records what the
    /// success path does.
    #[::core::prelude::v1::test]
    fn an_init_with_an_unresolvable_source_is_counted_as_an_error() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = pharos_test_metrics::snapshotter(&recorder);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let td = tempfile::TempDir::new().unwrap();
                let (state, _root, _edition) = seed(td.path()).await;
                let mut item = super::super::media_source::load_named(
                    &state,
                    super::super::media_source::Route::Hls,
                    7,
                    None,
                )
                .await
                .unwrap();
                // URL-backed, and this server has no [remote] resolver.
                item.path = "ytdlp://youtube/dQw4w9WgXcQ".into();
                let opts =
                    fmp4_segment_opts_resolved(&item, 0, SegmentVideo::H264, None, None, None);
                let req = actix_web::test::TestRequest::default().to_http_request();
                let r = init_from_segment(
                    &state,
                    &req,
                    &item,
                    (0, InitFrom::Start),
                    &opts,
                    None,
                    "vp9-init",
                )
                .await;
                assert!(r.is_err());
            })
        });
        let errors: u64 = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(ck, _, _, v)| {
                let k = ck.key();
                let has = |l: &str| {
                    k.labels()
                        .any(|x| format!("{}={}", x.key(), x.value()) == l)
                };
                match v {
                    DebugValue::Counter(n)
                        if k.name() == "pharos_init_segment_total"
                            && has("surface=vp9-init")
                            && has("outcome=error") =>
                    {
                        Some(n)
                    }
                    _ => None,
                }
            })
            .sum();
        assert_eq!(
            errors, 1,
            "pharos_init_segment_total{{outcome=error}} for a source that did not resolve"
        );
    }

    /// V1365 — an init is cut from the segment its stream's viewer is at, so a
    /// resume's init rides the encode of the segment it plays next. A stream
    /// nothing has placed, or a reading off the media's grid, falls back to
    /// segment 0.
    #[actix_web::test]
    async fn an_init_is_cut_from_the_segment_its_viewer_is_at() {
        use pharos_transcode::scheduler::{SchedConfig, TranscodeScheduler};
        let sched = TranscodeScheduler::spawn(
            pharos_transcode::device::DeviceTable::from_probe(&[], 1),
            std::sync::Arc::new(pharos_transcode::worker::ProcSpawner::new()),
            SchedConfig::default(),
        );
        let td = tempfile::TempDir::new().unwrap();
        let (state, _root, _edition) = seed_with(td.path(), Some(sched.clone())).await;
        let item = super::super::media_source::load_named(
            &state,
            super::super::media_source::Route::Hls,
            7,
            None,
        )
        .await
        .unwrap();
        let psid = "resumed-play-session";
        assert_eq!(
            init_source_segment(&state, &item, Some(psid)).await,
            (0, InitFrom::Start),
            "no reading yet: segment 0"
        );
        assert_eq!(
            init_source_segment(&state, &item, None).await,
            (0, InitFrom::Start),
            "no play session: segment 0"
        );
        sched.note_playhead(StreamKey::of(psid), 5);
        assert_eq!(
            init_source_segment(&state, &item, Some(psid)).await,
            (5, InitFrom::Playhead),
            "a resumed viewer at segment 5 gets segment 5's moov"
        );
        // 60 s of media is 10 segments; a reading past them is not served.
        let other = "seeked-past-the-end";
        sched.note_playhead(StreamKey::of(other), 400);
        assert_eq!(
            init_source_segment(&state, &item, Some(other)).await,
            (0, InitFrom::Start),
            "a reading off the grid falls back to segment 0"
        );
    }

    /// V1365 — the resume prewarm says where the stream starts even when the
    /// scheduler never sees a submission from it (every segment a cache hit;
    /// here the cache encodes without the scheduler), so the init request is
    /// cut from the resume segment and not from an evicted segment 0.
    #[actix_web::test]
    async fn a_resume_prewarm_places_the_stream_without_submitting() {
        use pharos_transcode::scheduler::{SchedConfig, TranscodeScheduler};
        let sched = TranscodeScheduler::spawn(
            pharos_transcode::device::DeviceTable::from_probe(&[], 1),
            std::sync::Arc::new(pharos_transcode::worker::ProcSpawner::new()),
            SchedConfig::default(),
        );
        let td = tempfile::TempDir::new().unwrap();
        let (state, root, _edition) = seed_with(td.path(), Some(sched.clone())).await;
        let resume = 300_000_000_u64; // 30 s
        let grant = native_grant(&state, resume).await;
        let base = prewarm_base_segment(resume, Some(60_000), None).unwrap();
        assert!(base > 0, "a resume starts past segment 0");
        // The prewarm runs detached; its segments landing means it got past the seed.
        let _ = warmed(&root, COLD_START_PREWARM_SEGS as usize).await;
        let stream = StreamKey::of(&grant.play_session_id);
        assert_eq!(sched.playhead(stream).await, Some(base));
        let item = super::super::media_source::load_named(
            &state,
            super::super::media_source::Route::Hls,
            7,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            init_source_segment(&state, &item, Some(&grant.play_session_id)).await,
            (base, InitFrom::Playhead),
        );
    }

    #[actix_web::test]
    async fn a_native_grant_warms_the_cmaf_name_its_first_request_reads() {
        let td = tempfile::TempDir::new().unwrap();
        let (state, root, _edition) = seed(td.path()).await;
        let resume = 300_000_000_u64; // 30 s
        let grant = native_grant(&state, resume).await;
        let want = COLD_START_PREWARM_SEGS as usize;
        let names = warmed(&root, want).await;
        assert_eq!(names.len(), want, "{names:?}");

        // The client's first request: the segment containing the resume point,
        // on the h264 CMAF route, with the query the master URL carries.
        let base = prewarm_base_segment(resume, Some(60_000), None).unwrap();
        assert!(base > 0, "a resume starts past segment 0");
        assert!(
            names.iter().any(|n| n.starts_with(&format!("{base}-"))),
            "the resume segment {base} is warmed: {names:?}"
        );
        let qs = grant.stream_url.split_once('?').unwrap().1;
        let item = super::super::media_source::load_named(
            &state,
            super::super::media_source::Route::Hls,
            7,
            None,
        )
        .await
        .unwrap();
        let req = actix_web::test::TestRequest::get()
            .uri(&format!("/videos/7/h264cmaf/main/{base}.m4s?{qs}"))
            .to_http_request();
        let opts =
            fmp4_segment_opts(&state, &req, &item, base, SegmentVideo::H264, None, None).await;
        state
            .hls
            .as_ref()
            .unwrap()
            .segment_bytes_keyed(
                item.id,
                base,
                opts.audio_source_stream_index,
                opts.burn_subtitle_stream_index,
                &item.path,
                item.edition.as_deref(),
                &opts,
                JobClass::Interactive,
                StreamKey::of(&grant.play_session_id),
                PlayheadSeed::StatesTheStart,
            )
            .await
            .unwrap();
        assert_eq!(
            warmed_within(&root, want + 1, NO_EXTRA_POLLS).await.len(),
            want,
            "the first request read a prewarmed file instead of encoding its own"
        );
    }

    #[::core::prelude::v1::test]
    fn the_prewarm_skips_what_the_master_will_not_serve_h264_first() {
        let h264 = vec!["h264".to_string()];
        let vp9 = vec!["vp9".to_string()];
        let master = Some("/videos/7/master.m3u8?renditions=h264");
        assert_eq!(prewarm_skip_reason(master, &h264), None);
        assert_eq!(prewarm_skip_reason(None, &h264), Some("no_transcoding_url"));
        assert_eq!(
            prewarm_skip_reason(Some("/audio/7/universal?PlaySessionId=p"), &h264),
            Some("not_hls_master")
        );
        assert_eq!(prewarm_skip_reason(master, &vp9), Some("not_h264_first"));
    }
}

/// Spec 040 FR-035 / V1568: a text burn draws the timing correction the text
/// routes serve, keys its segments by the correction, and busts the segment
/// URLs when one is served.
#[cfg(test)]
mod burn_timing_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::state::Stores;
    use crate::subtitle_correction::Policy;
    use metrics_util::debugging::DebugValue;
    use pharos_cache::subtitle_cache::{SubtitleCache, SubtitleKind};
    use pharos_core::{
        MediaItem, MediaKind, MediaProbe, MediaStore as _, SubtitleCheckRow,
        SubtitleCheckStore as _, SubtitleTrack,
    };

    const ASS: &str = "[Script Info]\nScriptType: v4.00+\n\n[Events]\n\
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Cold open\n";

    struct Rig {
        _dir: tempfile::TempDir,
        stores: Stores,
        cache: SubtitleCache,
        item: MediaItem,
        script: std::path::PathBuf,
    }

    /// A film with an embedded ASS track at 2 (retimed +1.5 s against the
    /// in-sync track at 3) whose script is already in the subtitle cache, so
    /// no ffmpeg runs.
    async fn rig(reason: &str) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("film.mkv");
        std::fs::write(&path, b"video").unwrap();
        let track = |stream_index: u32, codec: &str| SubtitleTrack {
            stream_index,
            codec: Some(codec.into()),
            ..SubtitleTrack::default()
        };
        let item = MediaItem {
            id: 9,
            path: path.clone(),
            title: "film".into(),
            kind: MediaKind::Movie,
            probe: MediaProbe {
                subtitle_tracks: vec![track(2, "ass"), track(3, "subrip")],
                ..MediaProbe::default()
            },
            ..MediaItem::default()
        };
        let stores = Stores::connect("sqlite::memory:").await.unwrap();
        stores.put(item.clone()).await.unwrap();
        let cache = SubtitleCache::new(1 << 20, 64).with_disk(dir.path().join("cache"));
        let mtime = pharos_cache::subtitle_cache::mtime_secs(&path).await;
        cache
            .store(&path, mtime, 2, SubtitleKind::EmbeddedAss, ASS.into())
            .await;
        let script = cache
            .disk_path_of(&path, mtime, 2, SubtitleKind::EmbeddedAss)
            .unwrap();
        let c = crate::subtitle_styling::candidates_for(&item)
            .await
            .into_iter()
            .find(|c| c.index == 2)
            .unwrap();
        let (source_mtime, source_size) = crate::subtitle_styling::signature(&path).await.unwrap();
        stores
            .put_subtitle_check(SubtitleCheckRow {
                item_id: item.id,
                source_key: crate::subtitle_check::source_key(&c),
                source_mtime,
                source_size,
                sidecar_mtime: None,
                sidecar_size: None,
                check_version: crate::subtitle_check::ACCEPTED_VERSIONS[0],
                verdict: Some("retimed".into()),
                reason: reason.into(),
                offset_ms: None,
                ratio: Some(1.0),
                scores_json: None,
                attempts: 0,
                retry_at: None,
                checked_at: 0,
                pieces_json: Some(r#"[{"from_ms":0,"offset_ms":1500}]"#.into()),
            })
            .await
            .unwrap();
        Rig {
            _dir: dir,
            stores,
            cache,
            item,
            script,
        }
    }

    fn state(rig: &Rig, policy: Policy) -> AppState {
        AppState::new(rig.stores.clone(), "t".into())
            .with_subtitle_cache(rig.cache.clone())
            .with_subtitle_corrections(policy)
    }

    const SERVED: Policy = Policy {
        reference: true,
        other: false,
    };
    const REF: &str = "pieces=1 ref=track:3 ratio=1.000000 [0.0s:+1.5s n=40]";

    async fn burn(state: &AppState, item: &MediaItem) -> SegmentOpts {
        let mut opts = build_segment_opts(None, item, 0, None, None);
        opts.burn_subtitle_stream_index = Some(0);
        opts.burn_intent = true;
        opts.burn_subtitle_is_text = true;
        // As a media segment handler does once the segment is answered.
        let outcome = resolve_text_burn_assets(state, item, &mut opts)
            .await
            .expect("a text burn decides an outcome");
        record_burn(Some(outcome));
        opts
    }

    fn outcomes(snap: &pharos_test_metrics::CumulativeSnapshotter) -> Vec<(String, u64)> {
        let mut out: Vec<(String, u64)> = snap
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, ..)| ck.key().name() == "pharos_subtitle_correction_total")
            .map(|(ck, _, _, v)| {
                let DebugValue::Counter(c) = v else { panic!() };
                let labels: Vec<String> = ck.key().labels().map(|l| l.value().to_owned()).collect();
                (labels.join(","), c)
            })
            .collect();
        out.sort();
        out
    }

    /// Disarm check: without the lookup in `resolve_text_burn_assets` the
    /// burn reads the script as it is, the cue stays at 0:00:01.00 and the
    /// first assertion fails; without `record`, the last one does.
    #[tokio::test]
    async fn a_text_burn_draws_the_served_correction_and_is_keyed_by_it() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let snap = pharos_test_metrics::snapshotter(&rec);
        let _guard = metrics::set_default_local_recorder(&rec);
        let rig = rig(REF).await;

        let on = state(&rig, SERVED);
        let opts = burn(&on, &rig.item).await;
        let drawn = opts.burn_subtitle_ass_path.clone().unwrap();
        assert_ne!(drawn, rig.script, "the burn reads a retimed copy");
        let text = std::fs::read_to_string(&drawn).unwrap();
        assert!(
            text.contains("Dialogue: 0,0:00:02.50,0:00:03.50,Default,,0,0,0,,Cold open"),
            "{text}"
        );
        let stamp = opts.burn_subtitle_timing.expect("keyed by the correction");
        assert_eq!(burn(&on, &rig.item).await.burn_subtitle_timing, Some(stamp));
        assert_eq!(
            std::fs::read_to_string(&rig.script).unwrap(),
            ASS,
            "script untouched"
        );

        let off = state(&rig, Policy::default());
        let plain = burn(&off, &rig.item).await;
        assert_eq!(
            plain.burn_subtitle_ass_path.as_deref(),
            Some(rig.script.as_path())
        );
        assert_eq!(plain.burn_subtitle_timing, None);

        assert_eq!(
            outcomes(&snap),
            [("applied,burn".to_owned(), 2), ("off,burn".to_owned(), 1)]
        );

        // An image burn or no burn decides nothing, so an init or a segment
        // without a text subtitle is never counted.
        let mut image = build_segment_opts(None, &rig.item, 0, None, None);
        image.burn_subtitle_stream_index = Some(0);
        assert_eq!(
            resolve_text_burn_assets(&on, &rig.item, &mut image).await,
            None
        );
    }

    /// Speech corrections wait for `apply`: the burn draws the track as it is.
    #[tokio::test]
    async fn a_burn_leaves_a_speech_correction_alone() {
        let rig = rig("pieces=1 ref=speech ratio=1.000000 [0.0s:+1.5s n=40]").await;
        let opts = burn(&state(&rig, SERVED), &rig.item).await;
        assert_eq!(
            opts.burn_subtitle_ass_path.as_deref(),
            Some(rig.script.as_path())
        );
        assert_eq!(opts.burn_subtitle_timing, None);
    }

    /// A burned segment whose URL names other timing than it drew is served
    /// `no-store`, never `immutable` under that URL, and is counted. Disarm
    /// check: with `burn_timing_agrees` returning true, the `stale` asserts
    /// fail.
    #[tokio::test]
    async fn a_burned_segment_whose_url_names_other_timing_is_not_kept() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let snap = pharos_test_metrics::snapshotter(&rec);
        let _guard = metrics::set_default_local_recorder(&rec);
        let rig = rig(REF).await;
        let opts = burn(&state(&rig, SERVED), &rig.item).await;
        let stamp = opts.burn_subtitle_timing.unwrap();
        let at = |q: &str| {
            actix_web::test::TestRequest::default()
                .uri(&format!("/videos/9/hls1/main/0.ts?{q}"))
                .to_http_request()
        };
        let agrees = |q: &str| burn_timing_agrees(&at(q), 9, 0, &opts);
        assert!(agrees(&format!("PlaySessionId=p&bt={stamp:016x}")));
        let stale = [agrees("PlaySessionId=p"), agrees("bt=0000000000000001")];
        assert_eq!(stale, [false, false], "unstamped or other stamp");
        let plain = burn(&state(&rig, Policy::default()), &rig.item).await;
        assert!(!burn_timing_agrees(
            &at(&format!("bt={stamp:016x}")),
            9,
            0,
            &plain
        ));
        assert!(burn_timing_agrees(&at(""), 9, 0, &plain));
        let mut no_burn = plain.clone();
        no_burn.burn_subtitle_stream_index = None;
        assert!(burn_timing_agrees(&at("bt=1"), 9, 0, &no_burn));

        assert_eq!(
            pin_to_burn_timing(SegmentKind::Real, false),
            SegmentKind::Transient
        );
        assert_eq!(
            pin_to_burn_timing(SegmentKind::Real, true),
            SegmentKind::Real
        );
        assert_eq!(
            pin_to_burn_timing(SegmentKind::Filler, false),
            SegmentKind::Filler
        );
        let stale_count: u64 = snap
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, ..)| ck.key().name() == "pharos_subtitle_timing_stale_request_total")
            .map(|(_, _, _, v)| match v {
                DebugValue::Counter(c) => c,
                _ => 0,
            })
            .sum();
        assert_eq!(stale_count, 3);
    }

    /// A split film's later part carries its own file's stamp, never its
    /// film's: with none of its own, the film's `bt=` is dropped.
    #[::core::prelude::v1::test]
    fn a_part_carries_its_own_timing_stamp() {
        let mut part = HlsPart {
            source_id: "2a-part-2".into(),
            path: "/m/film cd2.mkv".into(),
            edition: "part-2".into(),
            duration_seconds: 9.0,
            frame_rate_mille: Some(25_000),
            burn_timing: None,
        };
        let film = "PlaySessionId=p&SubtitleStreamIndex=2&MediaSourceId=2a&bt=00000000000000aa";
        let none = part_qs(film, &part);
        assert!(!none.contains("bt="), "{none}");
        part.burn_timing = Some(0xbb);
        let own = part_qs(film, &part);
        assert!(own.ends_with("&bt=00000000000000bb"), "{own}");
        assert_eq!(own.matches("bt=").count(), 1, "{own}");
    }

    /// The playlist's segment URLs carry `bt=` only for an embedded track
    /// whose correction is served, so a retime changes them.
    #[tokio::test]
    async fn segment_urls_carry_the_served_timing_stamp() {
        let rig = rig(REF).await;
        let on = state(&rig, SERVED);
        let stamp = burn(&on, &rig.item).await.burn_subtitle_timing.unwrap();
        let bt = burn_timing(&on, &rig.item, "AudioStreamIndex=1&SubtitleStreamIndex=2").await;
        assert_eq!(bt, Some(stamp));
        assert_eq!(
            with_burn_timing("PlaySessionId=p".into(), bt),
            format!("PlaySessionId=p&bt={stamp:016x}")
        );
        assert_eq!(
            burn_timing(&on, &rig.item, "SubtitleStreamIndex=3").await,
            None
        );
        assert_eq!(burn_timing(&on, &rig.item, "").await, None);
        let off = state(&rig, Policy::default());
        assert_eq!(
            burn_timing(&off, &rig.item, "SubtitleStreamIndex=2").await,
            None
        );
        assert_eq!(with_burn_timing("g=1".into(), None), "g=1");
    }
}
