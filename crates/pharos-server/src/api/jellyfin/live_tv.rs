//! Jellyfin `/LiveTV` API surface (T47).
//!
//! Phase 1 wires read-only endpoints — Channels + Programs from the
//! configured `TunerBackend`. Recordings / Timers / SeriesTimers
//! return empty so jellyfin-web's Live TV view renders without
//! throwing. /LiveTv/Channels/{id}/Stream relays the upstream
//! `stream_url`'s bytes; transcode-on-tune is its own follow-up.

use crate::api::jellyfin::ci_query::CiQuery;
use crate::{
    api::jellyfin::auth_extractor::{AuthUser, MediaUser},
    state::AppState,
};
use actix_web::{http::header, web, HttpResponse, Responder};
use pharos_core::TunerBackend;
use pharos_discovery::live_tv::M3uXmltvBackend;
use serde::Deserialize;

pub fn register(cfg: &mut web::ServiceConfig) {
    // T31 lowercase canonical routes; middleware folds PascalCase.
    cfg.route("/livetv/info", web::get().to(info))
        .route("/livetv/channels", web::get().to(channels))
        .route("/livetv/channels/{id}", web::get().to(channel))
        .route("/livetv/channels/{id}/stream", web::get().to(stream))
        .route(
            "/livetv/channels/{id}/images/primary",
            web::get().to(channel_image_primary),
        )
        .route("/livetv/programs", web::get().to(programs))
        // jellyfin-web's home "On Now" section fetches this UNGUARDED (no
        // .catch): a 404 rejection propagates into the home page's
        // Promise.all and kills EVERY home section (Next Up, Resume,
        // Latest — B17). Empty result → the section hides itself cleanly.
        .route(
            "/livetv/programs/recommended",
            web::get().to(empty_items_result),
        )
        .route("/livetv/recordings", web::get().to(empty_items_result))
        .route("/livetv/timers", web::get().to(empty_items_result))
        .route("/livetv/seriestimers", web::get().to(empty_items_result))
        .route("/livetv/tunerhosts", web::get().to(empty_items_result));
}

/// 302 to the channel's M3U logo URL. Jellyfin clients render the
/// channel grid by fetching `/Items/{ImageTag}/Images/Primary` (or the
/// equivalent live-tv route) — without this redirect the grid shows a
/// broken-image placeholder even though every parsed channel has a
/// `tvg-logo` URL.
/// Public on purpose — `<img src=…>` cannot inject auth headers and
/// jellyfin-web does not append `api_key` to channel logo URLs. Matches
/// the also-public `/items/{id}/images/{type}` route (Jellyfin parity,
/// ADR 0040). A request that does carry a credential (a header, or the
/// web UIs' cookie) answers for that account: one whose live TV is withheld
/// gets the 404 of an unknown channel, as on every other live TV route
/// (V1602). An anonymous request names nobody to withhold from; a
/// credential that does not resolve is served as anonymous, as on the item
/// image routes, and so is one the store could not check: the route is
/// public, so the anonymous answer gives away nothing, and a store hiccup
/// must not cost the grid its logos. That fallback counts under
/// `pharos_live_tv_logo_unchecked_total` and logs a WARN.
async fn channel_image_primary(
    state: web::Data<AppState>,
    req: actix_web::HttpRequest,
    path: web::Path<String>,
) -> HttpResponse {
    let id = path.into_inner();
    let user = match crate::api::jellyfin::resolve_optional_bearer(
        &state,
        &req,
        &id,
        "channel_logo",
    )
    .await
    {
        Ok(user) => user,
        Err(crate::api::jellyfin::BearerFailure::Denied(e)) => return e.error_response(),
        Err(crate::api::jellyfin::BearerFailure::Unavailable(detail)) => {
            metrics::counter!("pharos_live_tv_logo_unchecked_total").increment(1);
            tracing::warn!(
                channel = %id,
                error = %detail,
                "channel logo served anonymously: the credential could not be checked"
            );
            None
        }
    };
    let backend = match &user {
        Some(user) => backend_for(&state, user, "channel_logo"),
        None => state.live_tv.as_ref(),
    };
    channel_logo(backend, &id).await
}

/// The logo redirect for channel `id` of `backend` (`None`: no live TV for
/// this requester); 404 for an unknown channel or one with no logo.
async fn channel_logo(backend: Option<&M3uXmltvBackend>, id: &str) -> HttpResponse {
    let Some(backend) = backend else {
        return HttpResponse::NotFound().body("");
    };
    let chs = match backend.channels().await {
        Ok(v) => v,
        Err(e) => return HttpResponse::InternalServerError().body(e.to_string()),
    };
    let Some(ch) = chs.into_iter().find(|c| c.id == id) else {
        return HttpResponse::NotFound().body("");
    };
    let Some(logo) = ch.logo_url else {
        return HttpResponse::NotFound().body("");
    };
    HttpResponse::Found()
        .insert_header((header::LOCATION, logo))
        .finish()
}

/// Why live TV is withheld from a user. The `reason` label of
/// `pharos_live_tv_access_denied_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveTvWithheld {
    /// The user's `EnableLiveTvAccess` is off.
    SwitchOff,
    /// The account has an age rating limit that also hides unrated titles,
    /// and live channels carry no rating (FR-903, V1602).
    UnratedBlocked,
}

impl LiveTvWithheld {
    pub(crate) fn label(self) -> &'static str {
        match self {
            LiveTvWithheld::SwitchOff => "switch_off",
            LiveTvWithheld::UnratedBlocked => "unrated_blocked",
        }
    }

    fn why(self) -> &'static str {
        match self {
            LiveTvWithheld::SwitchOff => "EnableLiveTvAccess is off",
            LiveTvWithheld::UnratedBlocked => {
                "the account's age limit hides unrated titles and live channels carry no rating"
            }
        }
    }
}

/// Whether `policy` withholds live TV, and why.
pub(crate) fn live_tv_withheld(policy: &pharos_core::UserPolicy) -> Option<LiveTvWithheld> {
    if !policy.enable_live_tv_access {
        return Some(LiveTvWithheld::SwitchOff);
    }
    // The same rule `apply_policy_scope` applies to library items: unrated
    // titles are hidden only under a limit that asks for it.
    if policy.max_parental_rating.is_some() && !policy.block_unrated_items.is_empty() {
        return Some(LiveTvWithheld::UnratedBlocked);
    }
    None
}

/// The live TV backend as `user` may see it: `None` when none is configured
/// or [`live_tv_withheld`] withholds it, so a denied user meets the same
/// "not configured" answers (empty lists, 404 by id) jellyfin-web already
/// renders. A denial counts under
/// `pharos_live_tv_access_denied_total{route,reason}` and logs a WARN (DEBUG
/// for `info`) naming the reason.
fn backend_for<'a>(
    state: &'a AppState,
    user: &pharos_core::User,
    route: &'static str,
) -> Option<&'a M3uXmltvBackend> {
    let backend = state.live_tv.as_ref()?;
    if let Some(withheld) = live_tv_withheld(&user.policy) {
        metrics::counter!(
            "pharos_live_tv_access_denied_total",
            "route" => route,
            "reason" => withheld.label(),
        )
        .increment(1);
        let max_parental_rating = user.policy.max_parental_rating;
        // jellyfin-web asks for info on every page load; the data routes
        // are what a denied user reaching for live TV hits.
        if route == "info" {
            tracing::debug!(user = %user.name, route, reason = withheld.label(), ?max_parental_rating, "live tv withheld: {}", withheld.why());
        } else {
            tracing::warn!(user = %user.name, route, reason = withheld.label(), ?max_parental_rating, "live tv withheld: {}", withheld.why());
        }
        return None;
    }
    Some(backend)
}

async fn info(state: web::Data<AppState>, user: AuthUser) -> impl Responder {
    let enabled = backend_for(&state, &user.0, "info").is_some();
    // B78/V38 — `Services` is `List<LiveTvServiceInfo>` in the SDK, NOT a list
    // of strings: a native client fails `LiveTvInfo` decode on the old
    // `["M3U/XMLTV"]` shape. Emit one properly-typed service entry when live-tv
    // is configured (Status/HasUpdateAvailable/IsVisible are all no-default).
    let services = if enabled {
        vec![LiveTvServiceInfoDto {
            name: "M3U/XMLTV",
            status: "Ok",
            has_update_available: false,
            is_visible: true,
        }]
    } else {
        Vec::new()
    };
    crate::api::jellyfin::wire::json(&LiveTvInfoDto {
        is_enabled: enabled,
        services,
        enabled_users: Vec::new(),
    })
}

/// Jellyfin `LiveTvInfo`. `Services` is `List<LiveTvServiceInfo>` (objects) and
/// `IsEnabled` is no-default; typed per B78/V38.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LiveTvInfoDto {
    is_enabled: bool,
    services: Vec<LiveTvServiceInfoDto>,
    enabled_users: Vec<String>,
}

/// Jellyfin `LiveTvServiceInfo`. `Status` (enum `Ok`/`Unavailable`),
/// `HasUpdateAvailable`, and `IsVisible` are all no-default in the SDK.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LiveTvServiceInfoDto {
    name: &'static str,
    status: &'static str,
    has_update_available: bool,
    is_visible: bool,
}

/// Jellyfin LiveTV `Channel` item (`BaseItemDto`, `Type` "Channel"). Typed per
/// B78/V38. `IsFolder`/`ImageTags` appear only in the list rows, so they're
/// optional-and-omitted on the single-channel detail.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LiveTvChannelDto {
    id: String,
    name: String,
    channel_number: String,
    #[serde(rename = "Type")]
    kind: &'static str,
    media_type: &'static str,
    server_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_folder: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_tags: Option<std::collections::BTreeMap<String, String>>,
    /// Nullable in Jellyfin — always on the wire (null when the channel has no
    /// group), so NOT skipped.
    channel_group_name: Option<String>,
}

/// Jellyfin LiveTV `Program` (EPG) item (`BaseItemDto`, `Type` "Program").
/// Typed per B78/V38.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct LiveTvProgramDto {
    id: String,
    name: String,
    overview: Option<String>,
    channel_id: String,
    #[serde(rename = "Type")]
    kind: &'static str,
    server_id: String,
    start_date: String,
    end_date: String,
    is_live: bool,
    is_kids: bool,
    is_movie: bool,
    is_news: bool,
    is_series: bool,
    is_sports: bool,
}

async fn channels(state: web::Data<AppState>, user: AuthUser) -> impl Responder {
    let Some(backend) = backend_for(&state, &user.0, "channels") else {
        return crate::api::jellyfin::wire::json(&empty_items_result_value());
    };
    let chs = match backend.channels().await {
        Ok(v) => v,
        Err(e) => return HttpResponse::InternalServerError().body(e.to_string()),
    };
    let server_id = state.server_id.clone();
    let items: Vec<LiveTvChannelDto> = chs
        .into_iter()
        .map(|c| {
            let mut image_tags = std::collections::BTreeMap::new();
            if c.logo_url.is_some() {
                image_tags.insert("Primary".to_string(), c.id.clone());
            }
            LiveTvChannelDto {
                id: c.id,
                name: c.name,
                channel_number: c.number,
                kind: "Channel",
                media_type: "Video",
                server_id: server_id.clone(),
                is_folder: Some(false),
                image_tags: Some(image_tags),
                channel_group_name: c.group_title,
            }
        })
        .collect();
    let total = items.len() as u32;
    crate::api::jellyfin::wire::query_result(items, total, 0)
}

async fn channel(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> impl Responder {
    let Some(backend) = backend_for(&state, &user.0, "channel") else {
        return HttpResponse::NotFound().body("");
    };
    let id = path.into_inner();
    let chs = match backend.channels().await {
        Ok(v) => v,
        Err(e) => return HttpResponse::InternalServerError().body(e.to_string()),
    };
    let Some(ch) = chs.into_iter().find(|c| c.id == id) else {
        return HttpResponse::NotFound().body("");
    };
    crate::api::jellyfin::wire::json(&LiveTvChannelDto {
        id: ch.id,
        name: ch.name,
        channel_number: ch.number,
        kind: "Channel",
        media_type: "Video",
        server_id: state.server_id.clone(),
        is_folder: None,
        image_tags: None,
        channel_group_name: ch.group_title,
    })
}

/// How a channel stream request ended, for
/// `pharos_live_tv_stream_total{outcome}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamOutcome {
    Relayed,
    NotConfigured,
    UnknownChannel,
    UpstreamUnreachable,
    UpstreamStatus,
    PlaylistUnsupported,
    /// The admission's account read failed: refused, not relayed unchecked.
    AccessUnchecked,
}

impl StreamOutcome {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Relayed => "relayed",
            Self::NotConfigured => "not_configured",
            Self::UnknownChannel => "unknown_channel",
            Self::UpstreamUnreachable => "upstream_unreachable",
            Self::UpstreamStatus => "upstream_status",
            Self::PlaylistUnsupported => "playlist_unsupported",
            Self::AccessUnchecked => "access_unchecked",
        }
    }
}

/// A stream that makes no TCP connection in this long is unreachable.
const UPSTREAM_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// A live stream has no total deadline; one that sends nothing for this long
/// has stalled.
const UPSTREAM_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn upstream_client() -> Result<&'static reqwest::Client, reqwest::Error> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = crate::http_client::builder()
        .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
        .read_timeout(UPSTREAM_READ_TIMEOUT)
        .build()?;
    Ok(CLIENT.get_or_init(|| client))
}

fn is_playlist(content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        essence.as_str(),
        "application/vnd.apple.mpegurl"
            | "application/x-mpegurl"
            | "audio/mpegurl"
            | "audio/x-mpegurl"
    )
}

fn starts_like_playlist(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    bytes.trim_ascii_start().starts_with(b"#EXTM3U")
}

fn stream_refused(outcome: StreamOutcome, response: HttpResponse) -> HttpResponse {
    metrics::counter!("pharos_live_tv_stream_total", "outcome" => outcome.label()).increment(1);
    response
}

/// Relay the channel's upstream stream. The upstream URL often carries the
/// provider's credentials (userinfo, query or path), so it never reaches the
/// client, a log line or an error body: the client sees only the bytes. An
/// HLS playlist upstream is refused, since its segment URLs would resolve
/// against pharos or name the provider directly.
async fn stream(
    state: web::Data<AppState>,
    MediaUser(user): MediaUser,
    path: web::Path<String>,
) -> impl Responder {
    // A `<video>` element's fetch: the sign-in cookie authenticates it, so
    // the URL need not carry the token (B1150, V191).
    // Subscribed before the decisive account read below, so a policy write
    // either committed before that read (and is seen by it) or is announced
    // to this receiver (and is heard before any media goes out) (V1602).
    let announced = state.revocations.subscribe();
    // `MediaUser` resolved the account before the subscription: a write
    // committed and announced in between would be missed, so the access
    // check reads the account again now.
    let user = match admitted(&state, user).await {
        Ok(user) => AuthUser(user),
        Err(refused) => return *refused,
    };
    let Some(backend) = backend_for(&state, &user.0, "stream") else {
        tracing::info!(user = %user.0.name, "live tv stream asked for with no live tv to serve");
        return stream_refused(
            StreamOutcome::NotConfigured,
            HttpResponse::NotFound().finish(),
        );
    };
    let id = path.into_inner();
    let chs = match backend.channels().await {
        Ok(v) => v,
        Err(e) => return HttpResponse::InternalServerError().body(e.to_string()),
    };
    let Some(ch) = chs.into_iter().find(|c| c.id == id) else {
        tracing::info!(channel = %id, user = %user.0.name, "live tv stream asked for an unknown channel");
        return stream_refused(
            StreamOutcome::UnknownChannel,
            HttpResponse::NotFound().finish(),
        );
    };
    let upstream = match upstream_client() {
        Ok(client) => client.get(&ch.stream_url).send().await,
        Err(e) => Err(e),
    };
    let resp = match upstream {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(
                channel = %id,
                user = %user.0.name,
                error = %e.without_url(),
                "live tv upstream unreachable"
            );
            return stream_refused(
                StreamOutcome::UpstreamUnreachable,
                HttpResponse::BadGateway().finish(),
            );
        }
    };
    let status = resp.status();
    if !status.is_success() {
        tracing::warn!(channel = %id, user = %user.0.name, %status, "live tv upstream refused the stream");
        return stream_refused(
            StreamOutcome::UpstreamStatus,
            HttpResponse::BadGateway().finish(),
        );
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("video/mp2t")
        .to_string();
    let mut resp = resp;
    // A playlist served under a generic type (text/plain, octet-stream) is
    // caught by its first bytes.
    let first = match resp.chunk().await {
        Ok(first) => first,
        Err(e) => {
            tracing::warn!(
                channel = %id,
                user = %user.0.name,
                error = %e.without_url(),
                "live tv upstream sent no stream"
            );
            return stream_refused(
                StreamOutcome::UpstreamUnreachable,
                HttpResponse::BadGateway().finish(),
            );
        }
    };
    if is_playlist(&content_type) || first.as_deref().is_some_and(starts_like_playlist) {
        tracing::warn!(
            channel = %id,
            content_type,
            "live tv upstream is an HLS playlist, which pharos cannot relay"
        );
        return stream_refused(
            StreamOutcome::PlaylistUnsupported,
            HttpResponse::BadGateway().finish(),
        );
    }
    metrics::counter!("pharos_live_tv_stream_total", "outcome" => StreamOutcome::Relayed.label())
        .increment(1);
    tracing::info!(channel = %id, user = %user.0.name, content_type, "live tv stream relayed");
    // The first chunk goes out through the relay, so an announcement that
    // arrived since the account read is checked before it (V1602).
    let relay = Relay {
        resp,
        first,
        announced: Some(announced),
        recheck: tokio::time::interval_at(
            tokio::time::Instant::now() + RELAY_RECHECK,
            RELAY_RECHECK,
        ),
        state: state.clone(),
        user: user.0.id,
        user_name: user.0.name.clone(),
        channel: id.into(),
    };
    let rest = futures_util::stream::unfold(Some(relay), |relay| async move {
        let mut relay = relay?;
        relay.next_chunk().await.map(|item| match item {
            Ok(bytes) => (Ok(bytes), Some(relay)),
            Err(e) => (Err(e), None),
        })
    });
    HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, content_type))
        .insert_header((header::CONTENT_SECURITY_POLICY, RELAY_CSP))
        .insert_header((header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .streaming(rest)
}

/// The account a live TV stream is admitted for, read from the store after
/// the handler subscribed to user-write announcements (the decisive read,
/// V1602). A disabled or deleted account is refused 401, counted under
/// `pharos_live_tv_access_denied_total{route="stream"}`; a store error is
/// refused 503 (`outcome="access_unchecked"`) rather than relayed on the
/// older snapshot.
async fn admitted(
    state: &AppState,
    resolved: pharos_core::User,
) -> Result<pharos_core::User, Box<HttpResponse>> {
    let record = match pharos_core::UserStore::get(&state.stores, resolved.id).await {
        Ok(record) => record,
        Err(pharos_core::AuthError::UserNotFound) => {
            return Err(Box::new(stream_denied(&resolved, RelayStop::AccountGone)));
        }
        Err(e) => {
            tracing::warn!(
                user_id = %resolved.id.0, user = %resolved.name, error = %e,
                "live tv stream refused: the account could not be re-read"
            );
            return Err(Box::new(stream_refused(
                StreamOutcome::AccessUnchecked,
                HttpResponse::ServiceUnavailable().finish(),
            )));
        }
    };
    if record.policy.is_disabled {
        return Err(Box::new(stream_denied(
            &resolved,
            RelayStop::AccountDisabled,
        )));
    }
    Ok(record.into_user())
}

/// Refuse a stream whose account was disabled or deleted after `MediaUser`
/// resolved it.
fn stream_denied(user: &pharos_core::User, reason: RelayStop) -> HttpResponse {
    metrics::counter!(
        "pharos_live_tv_access_denied_total",
        "route" => "stream",
        "reason" => reason.label(),
    )
    .increment(1);
    tracing::warn!(
        user_id = %user.id.0, user = %user.name, reason = reason.label(),
        "live tv stream refused: the account changed as it was admitted"
    );
    HttpResponse::Unauthorized().finish()
}

/// How often an open relay re-reads its user's policy with no announcement:
/// a policy write on another replica announces only there.
const RELAY_RECHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// An open live TV relay. Live TV is authorized at request entry, but a
/// relay runs until the viewer stops, so it also re-checks its user's
/// access whenever a write to that user is announced (`Revocations`, sent
/// by every policy POST / PATCH, user delete and lockout) and on a timer,
/// and ends the stream once [`live_tv_withheld`] withholds live TV, the
/// account is disabled or it is gone (V1602).
struct Relay {
    resp: reqwest::Response,
    /// The chunk read to sniff for a playlist, sent before any other.
    first: Option<web::Bytes>,
    /// `None` once the announcement channel closed; the timer still runs.
    announced: Option<tokio::sync::broadcast::Receiver<pharos_core::UserId>>,
    recheck: tokio::time::Interval,
    state: web::Data<AppState>,
    user: pharos_core::UserId,
    user_name: String,
    channel: std::sync::Arc<str>,
}

/// Why an open relay was stopped, or kept, on a re-check: the `outcome`
/// label of `pharos_live_tv_relay_recheck_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelayRecheck {
    /// The user may still watch live TV.
    Kept,
    /// Live TV is withheld now; the relay ended.
    Stopped,
    /// The store could not answer; the relay goes on until the next check.
    StoreError,
}

impl RelayRecheck {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Kept => "kept",
            Self::Stopped => "stopped",
            Self::StoreError => "store_error",
        }
    }
}

/// Why an open relay stops: the `reason` label it counts under in
/// `pharos_live_tv_access_denied_total{route="relay"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelayStop {
    Withheld(LiveTvWithheld),
    AccountDisabled,
    AccountGone,
}

impl RelayStop {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Withheld(w) => w.label(),
            Self::AccountDisabled => "account_disabled",
            Self::AccountGone => "account_gone",
        }
    }

    /// Whether `record` may no longer watch live TV, and why.
    fn of(record: &pharos_core::UserRecord) -> Option<Self> {
        if record.policy.is_disabled {
            return Some(Self::AccountDisabled);
        }
        live_tv_withheld(&record.policy).map(Self::Withheld)
    }
}

/// The held first chunk, else the next one from upstream.
async fn upstream_chunk(
    first: &mut Option<web::Bytes>,
    resp: &mut reqwest::Response,
) -> reqwest::Result<Option<web::Bytes>> {
    match first.take() {
        Some(bytes) => Ok(Some(bytes)),
        None => resp.chunk().await,
    }
}

/// Waits for the next announcement, or forever once the channel closed.
async fn next_announcement(
    rx: &mut Option<tokio::sync::broadcast::Receiver<pharos_core::UserId>>,
) -> Result<pharos_core::UserId, tokio::sync::broadcast::error::RecvError> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

impl Relay {
    /// The next upstream chunk; `None` when the upstream ended or the
    /// user's access was withdrawn.
    async fn next_chunk(&mut self) -> Option<Result<web::Bytes, actix_web::Error>> {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            // Biased: an announcement already waiting is handled before
            // another chunk goes out, the first one included (V1602).
            let trigger = tokio::select! {
                biased;
                event = next_announcement(&mut self.announced) => match event {
                    Ok(user) if user == self.user => "announced",
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => "lagged",
                    Err(RecvError::Closed) => {
                        self.announced = None;
                        continue;
                    }
                },
                _ = self.recheck.tick() => "timer",
                chunk = upstream_chunk(&mut self.first, &mut self.resp) => return match chunk {
                    Ok(Some(bytes)) => Some(Ok(bytes)),
                    Ok(None) => None,
                    Err(e) => {
                        let e = e.without_url();
                        tracing::warn!(channel = %self.channel, error = %e, "live tv upstream stream broke");
                        Some(Err(actix_web::error::ErrorBadGateway(e.to_string())))
                    }
                },
            };
            if self.withdrawn(trigger).await {
                return None;
            }
        }
    }

    /// Re-reads the user and says whether the relay must stop, counting and
    /// logging the verdict.
    async fn withdrawn(&self, trigger: &'static str) -> bool {
        let reason = match pharos_core::UserStore::get(&self.state.stores, self.user).await {
            Ok(record) => RelayStop::of(&record),
            Err(pharos_core::AuthError::UserNotFound) => Some(RelayStop::AccountGone),
            Err(e) => {
                metrics::counter!(
                    "pharos_live_tv_relay_recheck_total",
                    "outcome" => RelayRecheck::StoreError.label(),
                )
                .increment(1);
                tracing::warn!(
                    user_id = %self.user.0, user = %self.user_name, channel = %self.channel,
                    trigger, error = %e,
                    "live tv relay could not re-check access; relaying until the next check"
                );
                return false;
            }
        };
        let Some(reason) = reason else {
            metrics::counter!(
                "pharos_live_tv_relay_recheck_total",
                "outcome" => RelayRecheck::Kept.label(),
            )
            .increment(1);
            tracing::debug!(
                user_id = %self.user.0, channel = %self.channel, trigger,
                "live tv relay re-checked: access kept"
            );
            return false;
        };
        metrics::counter!(
            "pharos_live_tv_relay_recheck_total",
            "outcome" => RelayRecheck::Stopped.label(),
        )
        .increment(1);
        metrics::counter!(
            "pharos_live_tv_access_denied_total",
            "route" => "relay",
            "reason" => reason.label(),
        )
        .increment(1);
        tracing::warn!(
            user_id = %self.user.0, user = %self.user_name, channel = %self.channel,
            trigger, reason = reason.label(),
            "live tv relay stopped: the account may no longer watch live TV"
        );
        true
    }
}

/// The provider chooses the relayed content type. Opened as a page on
/// pharos's origin (the sign-in cookie authenticates a navigation too), an
/// HTML or SVG body runs no script and reaches nothing (B1150, as B255).
const RELAY_CSP: &str = "default-src 'none'; sandbox";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct ProgramsQuery {
    /// ISO-8601 or unix-ms — we parse both via a permissive helper.
    #[serde(default)]
    min_start_date: Option<String>,
    #[serde(default)]
    max_end_date: Option<String>,
    #[serde(default = "default_window_hours")]
    window_hours: u64,
}

fn default_window_hours() -> u64 {
    6
}

async fn programs(
    state: web::Data<AppState>,
    user: AuthUser,
    q: CiQuery<ProgramsQuery>,
) -> impl Responder {
    let Some(backend) = backend_for(&state, &user.0, "programs") else {
        return crate::api::jellyfin::wire::json(&empty_items_result_value());
    };
    let now_ms = unix_ms_now();
    let start_ms = q
        .min_start_date
        .as_deref()
        .and_then(parse_time_ms)
        .unwrap_or(now_ms);
    let end_ms = q
        .max_end_date
        .as_deref()
        .and_then(parse_time_ms)
        .unwrap_or_else(|| start_ms + q.window_hours * 3_600_000);
    let programs = match backend.programs(start_ms, end_ms).await {
        Ok(v) => v,
        Err(e) => return HttpResponse::InternalServerError().body(e.to_string()),
    };
    let server_id = state.server_id.clone();
    let items: Vec<LiveTvProgramDto> = programs
        .into_iter()
        .map(|p| LiveTvProgramDto {
            id: format!("{}-{}", p.channel_id, p.start_unix_ms),
            name: p.title,
            overview: p.description,
            channel_id: p.channel_id.clone(),
            kind: "Program",
            server_id: server_id.clone(),
            start_date: unix_ms_to_iso8601(p.start_unix_ms),
            end_date: unix_ms_to_iso8601(p.end_unix_ms),
            is_live: false,
            is_kids: false,
            is_movie: false,
            is_news: false,
            is_series: false,
            is_sports: false,
        })
        .collect();
    let total = items.len() as u32;
    crate::api::jellyfin::wire::query_result(items, total, 0)
}

async fn empty_items_result(_user: AuthUser) -> impl Responder {
    crate::api::jellyfin::wire::json(&empty_items_result_value())
}

fn empty_items_result_value() -> serde_json::Value {
    serde_json::to_value(pharos_jellyfin_api::dto::ItemsResultDto {
        items: Vec::<serde_json::Value>::new(),
        total_record_count: 0,
        start_index: 0,
    })
    .unwrap_or(serde_json::Value::Null)
}

fn unix_ms_now() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Parse Jellyfin's loose `time` query — accepts unix-ms ints and
/// ISO-8601 strings (no full RFC 3339 — UTC only, 4-digit year).
fn parse_time_ms(s: &str) -> Option<u64> {
    if let Ok(ms) = s.parse::<u64>() {
        return Some(ms);
    }
    // YYYY-MM-DDTHH:MM:SS(.fff)?Z
    let len = s.len();
    if len < 19 {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: u32 = s[5..7].parse().ok()?;
    let d: u32 = s[8..10].parse().ok()?;
    let h: u32 = s[11..13].parse().ok()?;
    let min: u32 = s[14..16].parse().ok()?;
    let sec: u32 = s[17..19].parse().ok()?;
    let unix = ymd_hms_to_unix(y, m, d, h, min, sec)?;
    Some((unix as u64).saturating_mul(1000))
}

fn unix_ms_to_iso8601(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let (y, m, d, h, mi, s) = unix_to_ymd_hms(secs);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.000Z")
}

fn unix_to_ymd_hms(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let day = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let h = (tod / 3600) as u32;
    let mi = ((tod % 3600) / 60) as u32;
    let s = (tod % 60) as u32;
    // Inverse of Hinnant's civil-from-days.
    let z = day + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m_raw = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m_raw <= 2 { y + 1 } else { y };
    (y, m_raw as u32, d, h, mi, s)
}

fn ymd_hms_to_unix(y: i64, m: u32, d: u32, h: u32, mi: u32, s: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m as i64 - 3 } else { m as i64 + 9 };
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs_of_day = (h as i64) * 3600 + (mi as i64) * 60 + (s as i64);
    days.checked_mul(86_400)?.checked_add(secs_of_day)
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    #[test]
    fn withheld_reason_labels_are_distinct() {
        let all = [LiveTvWithheld::SwitchOff, LiveTvWithheld::UnratedBlocked];
        let labels: std::collections::HashSet<_> = all.iter().map(|o| o.label()).collect();
        assert_eq!(labels.len(), all.len());
    }

    #[test]
    fn relay_recheck_and_stop_labels_are_distinct() {
        let all = [
            RelayRecheck::Kept,
            RelayRecheck::Stopped,
            RelayRecheck::StoreError,
        ];
        let labels: std::collections::HashSet<_> = all.iter().map(|o| o.label()).collect();
        assert_eq!(labels.len(), all.len());
        let stops = [
            RelayStop::Withheld(LiveTvWithheld::SwitchOff),
            RelayStop::Withheld(LiveTvWithheld::UnratedBlocked),
            RelayStop::AccountDisabled,
            RelayStop::AccountGone,
        ];
        let labels: std::collections::HashSet<_> = stops.iter().map(|o| o.label()).collect();
        assert_eq!(labels.len(), stops.len());
    }

    #[test]
    fn stream_outcome_labels_are_distinct() {
        let all = [
            StreamOutcome::Relayed,
            StreamOutcome::NotConfigured,
            StreamOutcome::UnknownChannel,
            StreamOutcome::UpstreamUnreachable,
            StreamOutcome::UpstreamStatus,
            StreamOutcome::PlaylistUnsupported,
            StreamOutcome::AccessUnchecked,
        ];
        let labels: std::collections::HashSet<_> = all.iter().map(|o| o.label()).collect();
        assert_eq!(labels.len(), all.len());
    }

    #[test]
    fn an_hls_content_type_is_a_playlist() {
        assert!(is_playlist("application/vnd.apple.mpegurl"));
        assert!(is_playlist("Application/X-MpegURL; charset=utf-8"));
        assert!(!is_playlist("video/mp2t"));
        assert!(starts_like_playlist(b"\xEF\xBB\xBF\n#EXTM3U\nseg.ts"));
        assert!(!starts_like_playlist(b"\x47\x40\x00"));
    }
}
