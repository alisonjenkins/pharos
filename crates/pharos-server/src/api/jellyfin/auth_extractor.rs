//! Auth extractor — pulls a token from any of the headers Jellyfin clients
//! use, resolves it via the configured `TokenStore`, and yields a `User`.
//!
//! Recognized headers (matches Jellyfin server behaviour):
//! - `X-Emby-Token: <token>`
//! - `X-MediaBrowser-Token: <token>`
//! - `X-Emby-Authorization: MediaBrowser Token="<token>", …`
//! - `Authorization: MediaBrowser Token="<token>", …`

use crate::services::auth::TokenRefusal;
use crate::state::AppState;
use actix_web::{
    dev::Payload,
    error::{ErrorForbidden, ErrorInternalServerError, ErrorUnauthorized},
    web, FromRequest, HttpMessage, HttpRequest,
};
use pharos_core::{TokenScope, User};
use std::{future::Future, pin::Pin};

pub struct AuthUser(pub User);

impl FromRequest for AuthUser {
    type Error = actix_web::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self, actix_web::Error>>>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let token = extract_token(req);
        let route = RouteKey::of(req);
        let state = req.app_data::<web::Data<AppState>>().cloned();
        let req = req.clone();
        Box::pin(async move {
            let user = authenticate(state, token, route).await?;
            note_header_credential(&req);
            Ok(AuthUser(user))
        })
    }
}

/// The token a request authenticated with by header, left in the request
/// extensions once the store accepted it. An `api_key` in the URL is never
/// noted: another site's page can put one in an `<img>` (B254). The
/// [`CookieBackfill`](crate::middleware::CookieBackfill) middleware reads it
/// to give a browser that signed in before the cookie existed its
/// `JellyfinAuth`. It has no `Debug` impl, so it cannot reach a log line.
pub(crate) struct HeaderCredential(pub(crate) String);

/// Call only once the request has authenticated: every extractor tries the
/// header token first, so a header token present here is the one accepted.
pub(crate) fn note_header_credential(req: &HttpRequest) {
    if let Some(token) = extract_header_token(req) {
        req.extensions_mut().insert(HeaderCredential(token));
    }
}

/// The request's method and the route pattern it matched (lowercased, as
/// registered: the path-case middleware lowercases before routing).
struct RouteKey {
    method: String,
    pattern: Option<String>,
    /// The route's `{id}`, which a guest token's item check reads.
    item: Option<String>,
}

impl RouteKey {
    fn of(req: &HttpRequest) -> Self {
        Self {
            method: req.method().as_str().to_string(),
            pattern: req.match_pattern(),
            item: req.match_info().get("id").map(str::to_owned),
        }
    }
}

/// How an [`AllowedRoute`] matches a registered route pattern.
#[derive(Debug, Clone, Copy)]
pub enum PatternMatch {
    /// The whole pattern.
    Exact(&'static str),
    /// Every pattern that starts with this text (it ends in `/`).
    Prefix(&'static str),
}

/// One route a [`TokenScope::Playback`] token may call.
#[derive(Debug, Clone, Copy)]
pub struct AllowedRoute {
    /// Upper-case methods; `HEAD` is listed explicitly.
    pub methods: &'static [&'static str],
    pub pattern: PatternMatch,
}

const GET: &[&str] = &["GET", "HEAD"];
const POST: &[&str] = &["POST"];

/// The only routes a playback-scoped token (a cast receiver's) may call: what
/// the stock Chromecast receiver needs to look up an item, negotiate playback,
/// fetch media, subtitles and art, and report progress. Patterns are the
/// lowercase forms the routes register with. DENY BY DEFAULT: a route not
/// listed here is refused to a playback token, so a new route (admin,
/// mutation, SyncPlay, session control, token issuing) is closed until it is
/// added here on purpose. `/videos/{id}/` and `/audio/{id}/` are GET/HEAD
/// only, which leaves `POST /videos/mergeversions` and the DELETE routes out.
pub const PLAYBACK_ALLOWLIST: &[AllowedRoute] = &[
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Exact("/items/{id}"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Exact("/users/{user_id}/items/{item_id}"),
    },
    AllowedRoute {
        methods: &["GET", "POST"],
        pattern: PatternMatch::Exact("/items/{id}/playbackinfo"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Prefix("/videos/{id}/"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Prefix("/audio/{id}/"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Prefix("/items/{id}/images/"),
    },
    AllowedRoute {
        methods: POST,
        pattern: PatternMatch::Exact("/sessions/capabilities"),
    },
    AllowedRoute {
        methods: POST,
        pattern: PatternMatch::Exact("/sessions/capabilities/full"),
    },
    AllowedRoute {
        methods: POST,
        pattern: PatternMatch::Exact("/sessions/playing"),
    },
    AllowedRoute {
        methods: POST,
        pattern: PatternMatch::Exact("/sessions/playing/progress"),
    },
    AllowedRoute {
        methods: POST,
        pattern: PatternMatch::Exact("/sessions/playing/stopped"),
    },
    AllowedRoute {
        methods: POST,
        pattern: PatternMatch::Exact("/sessions/playing/ping"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Exact("/system/info/public"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Exact("/users/me"),
    },
];

/// The routes a media-scoped token may call (B542, V437): GET/HEAD on item
/// images and video/audio streams, what a native client without a cookie
/// needs to load posters and play. Deny by default: no item metadata, no
/// playback reporting, no mutation.
pub const MEDIA_ALLOWLIST: &[AllowedRoute] = &[
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Prefix("/items/{id}/images/"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Prefix("/videos/{id}/"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Prefix("/audio/{id}/"),
    },
];

/// The routes a guest token may call (ADR-0173 T4): negotiating playback
/// of, streaming, and loading the art of an item, and the public server
/// info. Every route here but the last names an item `{id}`, and a guest
/// request is refused unless that item is in its group's queue at that
/// moment ([`admit_scope`]). Deny by default: no browsing, search, item
/// metadata, user data, downloads, SyncPlay over the Jellyfin API, sessions
/// or admin. The group itself is reached over the native API (its join,
/// state and leave). Playback reporting (`/sessions/playing*`) is left out
/// on purpose: it writes the token's user's progress, which for a guest is
/// the minter's.
pub const GUEST_ALLOWLIST: &[AllowedRoute] = &[
    AllowedRoute {
        methods: &["GET", "POST"],
        pattern: PatternMatch::Exact("/items/{id}/playbackinfo"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Prefix("/videos/{id}/"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Prefix("/audio/{id}/"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Prefix("/items/{id}/images/"),
    },
    AllowedRoute {
        methods: GET,
        pattern: PatternMatch::Exact("/system/info/public"),
    },
];

/// Whether a token of `scope` may call `method` on the route `pattern`
/// matched. An unmatched route (`None`) is never permitted to a restricted
/// scope.
pub fn scope_permits(scope: TokenScope, method: &str, pattern: Option<&str>) -> bool {
    let allowlist = match scope {
        TokenScope::Full => return true,
        TokenScope::Playback => PLAYBACK_ALLOWLIST,
        TokenScope::Media => MEDIA_ALLOWLIST,
        TokenScope::Guest { .. } => GUEST_ALLOWLIST,
    };
    pattern.is_some_and(|pattern| {
        allowlist.iter().any(|r| {
            r.methods.iter().any(|m| m.eq_ignore_ascii_case(method))
                && match r.pattern {
                    PatternMatch::Exact(p) => p == pattern,
                    PatternMatch::Prefix(p) => pattern.starts_with(p),
                }
        })
    })
}

/// The 403 for a token whose scope does not permit the route, with the refusal
/// counted and logged; `None` when the scope permits it. Every credential check
/// that honours a token routes through here so none can skip the allowlist.
pub(crate) fn scope_refusal(
    scope: TokenScope,
    user: pharos_core::UserId,
    method: &str,
    pattern: Option<&str>,
) -> Option<actix_web::Error> {
    if scope_permits(scope, method, pattern) {
        return None;
    }
    let pattern = pattern.unwrap_or("<unmatched>");
    metrics::counter!("pharos_token_scope_refused_total", "scope" => scope.label()).increment(1);
    tracing::warn!(
        scope = scope.label(),
        method,
        route = pattern,
        user.id = %user,
        "token scope does not permit this route; answering 403"
    );
    Some(ErrorForbidden(format!(
        "{} token may not call {} {}",
        scope.label(),
        method,
        pattern
    )))
}

/// Why [`admit_scope`] turned a live token away.
#[derive(Debug)]
pub(crate) enum ScopeDenied {
    /// The scope does not reach the route, or (a guest) the item: a 403,
    /// already counted under `pharos_token_scope_refused_total{scope}`.
    Forbidden(actix_web::Error),
    /// A guest token whose pass no longer checks out, or a store that could
    /// not say: answered as the token refusal it is.
    Token(TokenRefusal),
    /// A guest's group could not be read on this replica: a retryable 503,
    /// kept apart from [`ScopeDenied::Forbidden`] so every caller answers it
    /// as unavailable rather than out of scope (CodeRabbit 5080808517).
    Unavailable(String),
}

/// How an unreadable guest group's refusal begins, on the scope check's
/// answer and on an item route's, so a client and an operator see the same
/// cause on both (CodeRabbit 5079662426).
pub(crate) const GUEST_GROUP_UNAVAILABLE: &str = "guest group unavailable";

impl ScopeDenied {
    pub(crate) fn into_error(self) -> actix_web::Error {
        match self {
            ScopeDenied::Forbidden(e) => e,
            ScopeDenied::Token(refusal) => auth_failure(refusal),
            ScopeDenied::Unavailable(detail) => actix_web::error::ErrorServiceUnavailable(format!(
                "{GUEST_GROUP_UNAVAILABLE}: {detail}"
            )),
        }
    }

    /// The item-route answer ([`crate::services::access::authenticate`]):
    /// out of scope, unavailable (kept retryable), or not signed in.
    pub(crate) fn into_hidden(self) -> crate::services::access::ItemHidden {
        use crate::services::access::ItemHidden;
        match self {
            ScopeDenied::Forbidden(_) => ItemHidden::OutOfScope,
            ScopeDenied::Unavailable(detail) => {
                ItemHidden::Unavailable(format!("{GUEST_GROUP_UNAVAILABLE}: {detail}"))
            }
            ScopeDenied::Token(TokenRefusal::Unavailable(detail)) => {
                ItemHidden::Unavailable(detail)
            }
            ScopeDenied::Token(_) => ItemHidden::Unauthenticated,
        }
    }
}

/// Counts and logs a guest request refused for its item, and answers it 403.
fn guest_item_refusal(
    guest: &crate::services::guest_pass::GuestCaller,
    method: &str,
    pattern: &str,
    item: Option<&str>,
    reason: &'static str,
) -> ScopeDenied {
    let scope = TokenScope::Guest { pass: guest.pass };
    metrics::counter!("pharos_token_scope_refused_total", "scope" => scope.label()).increment(1);
    tracing::warn!(
        scope = scope.label(),
        method,
        route = pattern,
        item_id = item.unwrap_or("<none>"),
        pass_id = %guest.pass,
        group_id = %guest.group_id,
        reason,
        "guest token may not have this item; answering 403"
    );
    ScopeDenied::Forbidden(ErrorForbidden(format!(
        "guest token may not call {method} {pattern} for this item"
    )))
}

/// The scope check every credential check that honours a token makes, after
/// the token resolved: [`scope_refusal`] on the route, then for a guest token
/// (ADR-0173) its pass, and the route's item `{id}` in the guest's group's
/// queue at this moment (T4, T5). Answers the user the request acts as: the
/// token's user, or for a guest the minter labelled "<name> (guest)", so the
/// route's own item check is the minter's (T6).
pub(crate) async fn admit_scope(
    state: &AppState,
    user: User,
    scope: TokenScope,
    method: &str,
    pattern: Option<&str>,
    item: Option<&str>,
) -> Result<User, ScopeDenied> {
    if let Some(refused) = scope_refusal(scope, user.id, method, pattern) {
        return Err(ScopeDenied::Forbidden(refused));
    }
    let Some(pass) = scope.guest_pass() else {
        return Ok(user);
    };
    let guest = crate::services::guest_pass::guest_caller(state, user, pass)
        .await
        .map_err(ScopeDenied::Token)?;
    let pattern = pattern.unwrap_or("<unmatched>");
    if pattern.contains("{id}") {
        let Some(item) = item else {
            return Err(guest_item_refusal(&guest, method, pattern, None, "no item"));
        };
        use crate::services::guest_pass::GuestNeed;
        use crate::services::guest_pass::ItemRefusal;
        let need = GuestNeed::of_route(pattern);
        match crate::services::guest_pass::check_queued_item(state, &guest, item, need).await {
            Ok(()) => {}
            Err(ItemRefusal::NotQueued) => {
                return Err(guest_item_refusal(
                    &guest,
                    method,
                    pattern,
                    Some(item),
                    match need {
                        GuestNeed::Queued => "not in the group's queue",
                        GuestNeed::Playing => "not the item the group is playing",
                    },
                ))
            }
            Err(ItemRefusal::GroupGone) => {
                return Err(ScopeDenied::Token(TokenRefusal::InvalidToken))
            }
            // The group, not the token store, could not be read (held by
            // another replica during a deploy's overlap): say so.
            Err(ItemRefusal::Unavailable(detail)) => {
                tracing::warn!(
                    pass_id = %guest.pass,
                    group_id = %guest.group_id,
                    detail = %detail,
                    "guest item check: the group could not be read here; answering 503"
                );
                return Err(ScopeDenied::Unavailable(detail));
            }
        }
    }
    Ok(guest.user)
}

/// Token to [`User`]: the one place a request is accepted or turned away, so
/// every rejection is counted with its reason. A missing token costs no
/// database call; a token the store does not know costs exactly one.
async fn authenticate(
    state: Option<web::Data<AppState>>,
    token: Option<String>,
    route: RouteKey,
) -> Result<User, actix_web::Error> {
    let Some(token) = token else {
        count_rejection("missing_token");
        return Err(ErrorUnauthorized("missing token"));
    };
    let state = state.ok_or_else(|| ErrorInternalServerError("AppState not configured"))?;
    let (user, scope) = crate::services::auth::scoped_user_for_token(&state.stores, &token)
        .await
        .map_err(auth_failure)?;
    admit_scope(
        &state,
        user,
        scope,
        &route.method,
        route.pattern.as_deref(),
        route.item.as_deref(),
    )
    .await
    .map_err(ScopeDenied::into_error)
}

fn count_rejection(reason: &'static str) {
    metrics::counter!("pharos_auth_rejected_total", "reason" => reason).increment(1);
}

/// Like [`AuthUser`] but also yields the client's `deviceId` — the session key
/// the SyncPlay [`SessionHub`](pharos_sync::SessionHub) uses to route an HTTP
/// `/SyncPlay/*` command to the caller's `/socket`. The device id comes from the
/// Emby-Authorization header (`DeviceId="…"`), falling back to the `deviceId`
/// query param or the `X-Emby-Device-Id` header (all carry the same value a
/// jellyfin-web client also puts on its `/socket` URL).
pub struct AuthSession {
    pub user: User,
    pub device_id: Option<String>,
}

impl AuthSession {
    /// The SyncPlay session key: the authenticated USER folded into the
    /// deviceId. jellyfin-web derives its deviceId from the browser, so it's
    /// IDENTICAL across same-UA installs — without the user, two DIFFERENT
    /// people on the same browser (Alison + Lace on Firefox) collide into one
    /// SyncPlay member and fight over the single socket (B53). This is ONLY
    /// the group-membership identity; it never touches the segment cache key,
    /// so same-content playback still shares one encode.
    pub fn sync_key(&self) -> Option<String> {
        self.device_id
            .as_ref()
            .map(|d| format!("{}:{}", self.user.id.0.simple(), d))
    }
}

impl FromRequest for AuthSession {
    type Error = actix_web::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self, actix_web::Error>>>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let token = extract_token(req);
        let device_id = device_id_from_request(req);
        let route = RouteKey::of(req);
        let state = req.app_data::<web::Data<AppState>>().cloned();
        let req = req.clone();
        Box::pin(async move {
            let user = authenticate(state, token, route).await?;
            note_header_credential(&req);
            Ok(AuthSession { user, device_id })
        })
    }
}

/// The HTTP answer for a token-store failure, which is two different things.
///
/// A token the store does not know is the caller's problem: `401 <rejected>`.
/// A store that could not ANSWER — the pool timed out, the database was
/// unreachable — is ours, and it is transient: `503`, so the client retries
/// and keeps its session. Collapsing both into `401 invalid token` is what
/// happened on 2026-09-06 18:50Z when a 25 s pool wait during an API-server
/// outage answered every member's `/SyncPlay/Pause`, segment and trickplay
/// request with 401 for sixteen seconds: the pauses were dropped, and the
/// clients were told their credentials were bad when nothing about them was
/// (B216).
fn auth_failure(refusal: TokenRefusal) -> actix_web::Error {
    count_rejection(refusal.label());
    match refusal {
        TokenRefusal::Unavailable(detail) => {
            tracing::warn!(error = %detail, "auth store unavailable; answering 503, not 401");
            actix_web::error::ErrorServiceUnavailable(format!(
                "auth store unavailable, retry: {detail}"
            ))
        }
        TokenRefusal::InvalidToken => ErrorUnauthorized("invalid token"),
        TokenRefusal::UserRevoked => ErrorUnauthorized("user revoked"),
        TokenRefusal::ScopeRestricted => {
            actix_web::error::ErrorForbidden("token scope does not permit this route")
        }
        TokenRefusal::OutsideSchedule => ErrorForbidden("User is not allowed access at this time."),
    }
}

/// Extract the client's device id from any place Jellyfin clients carry it:
/// the Emby-Authorization header, the `deviceId` query param, or the
/// `X-Emby-Device-Id` header.
pub fn device_id_from_request(req: &HttpRequest) -> Option<String> {
    if let Some(id) = auth_header_from_request(req).device_id {
        return Some(id);
    }
    for (k, v) in req
        .query_string()
        .split('&')
        .filter_map(|kv| kv.split_once('='))
    {
        if k.eq_ignore_ascii_case("deviceid") && !v.is_empty() {
            return Some(v.to_string());
        }
    }
    req.headers()
        .get("X-Emby-Device-Id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// Public for tests + handler-side use that need the raw token string.
///
/// Lookup order: `X-Emby-Token` → `X-MediaBrowser-Token` →
/// MediaBrowser/Emby `Authorization` parse → `api_key` query param (used
/// by media-element `src=` playback where headers can't be injected).
/// Never a cookie: see [`media_token`].
pub fn extract_token(req: &HttpRequest) -> Option<String> {
    extract_header_token(req).or_else(|| {
        req.query_string()
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, v)| {
                (k.eq_ignore_ascii_case("api_key") || k.eq_ignore_ascii_case("ApiKey"))
                    && !v.is_empty()
            })
            .map(|(_, v)| v.to_string())
    })
}

/// The token from a Jellyfin auth header, ignoring `api_key`.
pub(crate) fn extract_header_token(req: &HttpRequest) -> Option<String> {
    let h = req.headers();

    if let Some(v) = h.get("X-Emby-Token").and_then(|v| v.to_str().ok()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(v) = h.get("X-MediaBrowser-Token").and_then(|v| v.to_str().ok()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    for name in ["X-Emby-Authorization", "Authorization"] {
        if let Some(v) = h.get(name).and_then(|v| v.to_str().ok()) {
            if let Some(tok) = parse_mediabrowser_token(v) {
                return Some(tok);
            }
        }
    }
    None
}

/// The `JellyfinAuth` cookie, set at sign-in so `<img>`, `<track>`, font
/// and media-element fetches authenticate without a header.
pub const AUTH_COOKIE: &str = "JellyfinAuth";

/// The native web UI's twin of [`AUTH_COOKIE`] (ADR-0034): `POST
/// /pharos/session` sets it on `/` with the session's token so element URLs
/// authenticate. Its own name keeps jellyfin-web's sign-out from clearing it.
pub const MEDIA_COOKIE: &str = "pharos_media";

/// The credential a route serving an item's bytes to element URLs (images,
/// subtitles, fonts, streams, HLS, trickplay) authenticates, through
/// [`MediaUser`] or `require_bearer` (V191): [`extract_token`], else on a GET
/// or HEAD the `JellyfinAuth` cookie, else the native [`MEDIA_COOKIE`]. A
/// browser attaches these cookies to any same-site request, including one
/// from a sibling subdomain that `SameSite` cannot tell apart, so they must
/// never authorize a write or a JSON API read.
///
/// When both cookies are present and differ, the first that resolves wins, so
/// a stale one left by the other UI cannot shadow a live one (ADR-0034). That
/// costs a token lookup only in that case.
pub async fn media_token(state: Option<&AppState>, req: &HttpRequest) -> Option<String> {
    if let Some(token) = extract_token(req) {
        return Some(token);
    }
    if !matches!(
        *req.method(),
        actix_web::http::Method::GET | actix_web::http::Method::HEAD
    ) {
        return None;
    }
    let cookie = |name| {
        req.cookie(name)
            .map(|c| c.value().trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    // jellyfin-web's cookie first, so a browser signed in to both keeps
    // jellyfin-web's existing behaviour.
    match (cookie(AUTH_COOKIE), cookie(MEDIA_COOKIE)) {
        (Some(web), Some(native)) if web != native => match state {
            Some(state)
                if matches!(
                    crate::services::auth::user_for_token(&state.stores, &web).await,
                    Err(TokenRefusal::InvalidToken | TokenRefusal::UserRevoked)
                ) =>
            {
                Some(native)
            }
            _ => Some(web),
        },
        (web, native) => web.or(native),
    }
}

/// [`AuthUser`] for the routes that serve an item's bytes to element URLs:
/// the token may also come from a cookie on a GET or HEAD ([`media_token`]).
pub struct MediaUser(pub User);

impl FromRequest for MediaUser {
    type Error = actix_web::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self, actix_web::Error>>>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let state = req.app_data::<web::Data<AppState>>().cloned();
        let route = RouteKey::of(req);
        let req = req.clone();
        Box::pin(async move {
            let token = media_token(state.as_ref().map(|s| s.get_ref()), &req).await;
            let user = authenticate(state, token, route).await?;
            note_header_credential(&req);
            Ok(MediaUser(user))
        })
    }
}

/// How long a browser keeps [`AUTH_COOKIE`]: the longest browsers allow.
/// The token behind it lives until revoked, and every request re-checks it,
/// so the cookie outliving a sign-out grants nothing.
const AUTH_COOKIE_MAX_AGE: actix_web::cookie::time::Duration =
    actix_web::cookie::time::Duration::days(400);

/// [`AUTH_COOKIE`] carrying `token`, set at sign-in and, by
/// [`CookieBackfill`](crate::middleware::CookieBackfill), when a header or
/// `api_key` request arrives without it. `Strict`, so no other site's page
/// sends it; `Secure` when the request arrived over https.
pub fn auth_cookie(req: &HttpRequest, token: &str) -> actix_web::cookie::Cookie<'static> {
    auth_cookie_with(req, token.to_owned(), AUTH_COOKIE_MAX_AGE)
}

/// The Set-Cookie that removes [`AUTH_COOKIE`] at sign-out. Name, path and
/// attributes match [`auth_cookie`], or the browser keeps the old one.
pub fn cleared_auth_cookie(req: &HttpRequest) -> actix_web::cookie::Cookie<'static> {
    auth_cookie_with(req, String::new(), actix_web::cookie::time::Duration::ZERO)
}

fn auth_cookie_with(
    req: &HttpRequest,
    value: String,
    max_age: actix_web::cookie::time::Duration,
) -> actix_web::cookie::Cookie<'static> {
    actix_web::cookie::Cookie::build(AUTH_COOKIE, value)
        .path("/")
        .http_only(true)
        .secure(req.connection_info().scheme() == "https")
        .same_site(actix_web::cookie::SameSite::Strict)
        .max_age(max_age)
        .finish()
}

/// Parse `MediaBrowser Token="abc", Client="x", …` style headers.
fn parse_mediabrowser_token(value: &str) -> Option<String> {
    parse_auth_header(value).and_then(|p| p.token)
}

/// All four fields jellyfin-web / mobile / TV clients drop into the
/// Emby-Authorization header. Used by `/Users/AuthenticateByName` to
/// label the resulting `SessionInfo`, by /Sessions to enrich the live
/// session list, and by token issuance to bind tokens to a device.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AuthHeader {
    pub token: Option<String>,
    pub device_id: Option<String>,
    pub device: Option<String>,
    pub client: Option<String>,
    pub version: Option<String>,
}

impl AuthHeader {
    /// What clients call themselves — falls back to "Unknown" only at
    /// the wire boundary. Callers can still introspect `Option::None`.
    pub fn device_label(&self) -> String {
        self.device.clone().unwrap_or_else(|| "Unknown".into())
    }
    pub fn client_label(&self) -> String {
        self.client.clone().unwrap_or_else(|| "Unknown".into())
    }
    pub fn version_label(&self) -> String {
        self.version.clone().unwrap_or_else(|| "0".into())
    }
}

/// Walk every recognised header and merge them. Header keys checked
/// (in order): `X-Emby-Authorization`, `Authorization`.
pub fn auth_header_from_request(req: &HttpRequest) -> AuthHeader {
    let mut out = AuthHeader::default();
    for name in ["X-Emby-Authorization", "Authorization"] {
        if let Some(v) = req.headers().get(name).and_then(|v| v.to_str().ok()) {
            if let Some(parsed) = parse_auth_header(v) {
                out = merge(out, parsed);
            }
        }
    }
    out
}

fn merge(mut a: AuthHeader, b: AuthHeader) -> AuthHeader {
    if a.token.is_none() {
        a.token = b.token;
    }
    if a.device_id.is_none() {
        a.device_id = b.device_id;
    }
    if a.device.is_none() {
        a.device = b.device;
    }
    if a.client.is_none() {
        a.client = b.client;
    }
    if a.version.is_none() {
        a.version = b.version;
    }
    a
}

/// `MediaBrowser Client="x", Device="iPhone", DeviceId="abc",
/// Version="1.0", Token="…"` — parse every k=v pair the schemes
/// recognised by Emby/Jellyfin use. Unknown keys are ignored.
pub fn parse_auth_header(value: &str) -> Option<AuthHeader> {
    let after = value
        .strip_prefix("MediaBrowser")
        .or_else(|| value.strip_prefix("Emby"))?;
    let mut out = AuthHeader::default();
    for part in after.split(',') {
        let part = part.trim();
        let Some((k, raw)) = part.split_once('=') else {
            continue;
        };
        let v = raw.trim().trim_matches('"').trim();
        if v.is_empty() {
            continue;
        }
        match k.trim().to_ascii_lowercase().as_str() {
            "token" => out.token = Some(v.to_string()),
            "deviceid" => out.device_id = Some(v.to_string()),
            "device" => out.device = Some(v.to_string()),
            "client" => out.client = Some(v.to_string()),
            "version" => out.version = Some(v.to_string()),
            _ => {}
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// CodeRabbit 5080808517 — a guest group this replica cannot read is a
    /// retryable 503 on every caller: the extractor's error and the item
    /// routes' answer (subtitles go through the latter), never a scope 403.
    /// Disarm check (run once, went red): with the unavailable group mapped
    /// to `Forbidden` as before, the item answer was `OutOfScope`.
    #[test]
    fn an_unreadable_guest_group_stays_unavailable_everywhere() {
        let denied = || ScopeDenied::Unavailable("group not held here".into());
        let err = denied().into_error();
        assert_eq!(
            err.as_response_error().status_code(),
            actix_web::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(err.to_string().contains("group not held here"), "{err}");
        let hidden = denied().into_hidden();
        assert!(
            matches!(hidden, crate::services::access::ItemHidden::Unavailable(ref d) if d.contains("group not held here")),
            "{hidden:?}"
        );
        let answered = crate::api::jellyfin::access_error(hidden);
        assert_eq!(
            answered.as_response_error().status_code(),
            actix_web::http::StatusCode::SERVICE_UNAVAILABLE
        );
        // The item route says the same cause, not the store's generic one.
        assert_eq!(
            answered.to_string(),
            "guest group unavailable: group not held here"
        );
        let store = crate::api::jellyfin::access_error(
            crate::services::access::ItemHidden::Unavailable("pool timed out".into()),
        );
        assert_eq!(store.to_string(), "store unavailable");
    }

    /// B216 — a store that could not answer is not a bad token. During a
    /// database stall every request was answered 401, which drops a client's
    /// SyncPlay commands and tells it its session is invalid.
    #[test]
    fn a_backend_failure_is_503_and_a_bad_token_is_401() {
        let backend = auth_failure(TokenRefusal::Unavailable("pool timed out".into()));
        assert_eq!(
            backend.as_response_error().status_code(),
            actix_web::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(backend.to_string().contains("pool timed out"), "{backend}");
        for refusal in [TokenRefusal::InvalidToken, TokenRefusal::UserRevoked] {
            let err = auth_failure(refusal);
            assert_eq!(
                err.as_response_error().status_code(),
                actix_web::http::StatusCode::UNAUTHORIZED
            );
        }
    }
    use actix_web::test::TestRequest;

    fn session(user_id: pharos_core::UserId, device: Option<&str>) -> AuthSession {
        AuthSession {
            user: pharos_core::User {
                id: user_id,
                name: "u".into(),
                policy: pharos_core::UserPolicy::default(),
                has_password: true,
            },
            device_id: device.map(str::to_string),
        }
    }

    #[test]
    fn sync_key_separates_users_on_the_same_device() {
        // B53 — jellyfin-web's deviceId is browser-derived (identical across
        // same-UA installs). Two DIFFERENT users on the same deviceId must get
        // DIFFERENT SyncPlay session keys, or they collide into one member and
        // fight over the socket.
        let alison = pharos_core::UserId::new();
        let lace = pharos_core::UserId::new();
        let dev = "browser-derived-device-id";
        let ka = session(alison, Some(dev)).sync_key().unwrap();
        let kl = session(lace, Some(dev)).sync_key().unwrap();
        assert_ne!(ka, kl, "same device, different users must not collide");
        // Same user + same device is STABLE (reconnect keeps the member).
        assert_eq!(ka, session(alison, Some(dev)).sync_key().unwrap());
        // No deviceId → no key (the anon path handles it).
        assert!(session(alison, None).sync_key().is_none());
        // The key embeds both halves.
        assert!(ka.contains(&alison.0.simple().to_string()) && ka.contains(dev));
    }

    #[test]
    fn parses_x_emby_token_header() {
        let req = TestRequest::default()
            .insert_header(("X-Emby-Token", "raw-token-value"))
            .to_http_request();
        assert_eq!(extract_token(&req).as_deref(), Some("raw-token-value"));
    }

    #[test]
    fn parses_mediabrowser_authorization_header() {
        let req = TestRequest::default()
            .insert_header((
                "Authorization",
                r#"MediaBrowser Client="Finamp", Device="iPhone", Token="xyz123", Version="1.0""#,
            ))
            .to_http_request();
        assert_eq!(extract_token(&req).as_deref(), Some("xyz123"));
    }

    #[test]
    fn parses_emby_legacy_authorization_header() {
        let req = TestRequest::default()
            .insert_header(("X-Emby-Authorization", r#"Emby Token="abcd""#))
            .to_http_request();
        assert_eq!(extract_token(&req).as_deref(), Some("abcd"));
    }

    #[test]
    fn returns_none_when_no_recognized_header() {
        let req = TestRequest::default().to_http_request();
        assert!(extract_token(&req).is_none());
    }

    #[test]
    fn returns_none_for_mediabrowser_without_token() {
        let req = TestRequest::default()
            .insert_header(("Authorization", r#"MediaBrowser Client="x""#))
            .to_http_request();
        assert!(extract_token(&req).is_none());
    }

    #[test]
    fn parses_api_key_query_param() {
        let req = TestRequest::default()
            .uri("/Videos/123/stream?static=true&api_key=abc123&MediaSourceId=xyz")
            .to_http_request();
        assert_eq!(extract_token(&req).as_deref(), Some("abc123"));
    }

    #[test]
    fn parse_auth_header_extracts_all_four_fields() {
        let p = parse_auth_header(
            r#"MediaBrowser Client="Jellyfin Web", Device="Firefox", DeviceId="abc-123", Version="10.11.0", Token="xyz""#,
        )
        .unwrap();
        assert_eq!(p.client.as_deref(), Some("Jellyfin Web"));
        assert_eq!(p.device.as_deref(), Some("Firefox"));
        assert_eq!(p.device_id.as_deref(), Some("abc-123"));
        assert_eq!(p.version.as_deref(), Some("10.11.0"));
        assert_eq!(p.token.as_deref(), Some("xyz"));
    }

    #[test]
    fn auth_header_from_request_merges_multiple_headers() {
        // Some clients split Authorization vs X-Emby-Authorization;
        // missing fields should fall through from one to the other.
        let req = TestRequest::default()
            .insert_header(("X-Emby-Authorization", r#"MediaBrowser DeviceId="a""#))
            .insert_header(("Authorization", r#"MediaBrowser Client="c", Version="2""#))
            .to_http_request();
        let h = auth_header_from_request(&req);
        assert_eq!(h.device_id.as_deref(), Some("a"));
        assert_eq!(h.client.as_deref(), Some("c"));
        assert_eq!(h.version.as_deref(), Some("2"));
    }

    #[test]
    fn header_token_wins_over_query_api_key() {
        let req = TestRequest::default()
            .uri("/Videos/123/stream?api_key=query-token")
            .insert_header(("X-Emby-Token", "header-token"))
            .to_http_request();
        assert_eq!(extract_token(&req).as_deref(), Some("header-token"));
    }

    #[test]
    fn media_scope_permits_only_image_and_stream_gets() {
        // B542, V437: route patterns as actix reports them (`match_pattern`).
        for (method, pattern) in [
            ("GET", "/items/{id}/images/{image_type}"),
            ("HEAD", "/items/{id}/images/{image_type}/{image_index}"),
            ("GET", "/videos/{id}/stream"),
            ("GET", "/videos/{id}/h264cmaf/main.m3u8"),
            ("GET", "/audio/{id}/universal"),
            // Everything a player needs under the stream prefixes, too.
            (
                "GET",
                "/videos/{id}/{media_source_id}/subtitles/{index}/stream.vtt",
            ),
            ("GET", "/videos/{id}/trickplay/{width}/{index}.jpg"),
            ("GET", "/audio/{id}/lyrics"),
        ] {
            assert!(
                scope_permits(TokenScope::Media, method, Some(pattern)),
                "{method} {pattern}"
            );
        }
        for (method, pattern) in [
            ("POST", "/videos/{id}/stream"),
            ("DELETE", "/items/{id}/images/{image_type}"),
            ("POST", "/items/{id}/images/{image_type}"),
            ("GET", "/items/{id}"),
            ("GET", "/items/{id}/playbackinfo"),
            ("POST", "/sessions/playing"),
            ("GET", "/users/me"),
            ("GET", "/items"),
        ] {
            assert!(
                !scope_permits(TokenScope::Media, method, Some(pattern)),
                "{method} {pattern}"
            );
        }
        assert!(!scope_permits(TokenScope::Media, "GET", None));
    }
}
