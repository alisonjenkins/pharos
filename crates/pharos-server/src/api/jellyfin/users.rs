use crate::{
    api::jellyfin::{
        auth_extractor::{auth_header_from_request, AuthUser},
        dto::{
            AuthenticateByNameRequest, AuthenticationResultDto, QuickConnectResultDto,
            SessionInfoDto, UserDto,
        },
    },
    state::AppState,
};
use actix_web::{error::ErrorUnauthorized, web, HttpRequest, HttpResponse, Responder};
use pharos_core::{PreferenceStore, SecretString, TokenStore, UserStore};
use uuid::Uuid;

pub fn register(cfg: &mut web::ServiceConfig) {
    // T31: paths registered in lowercase only — `LowercasePath`
    // middleware normalises incoming requests, so jellyfin-web's
    // mixed-case URIs (/Users/AuthenticateByName, /Branding/Css)
    // resolve here too.
    cfg.route(
        "/users/authenticatebyname",
        web::post().to(authenticate_by_name),
    )
    .route(
        "/users/authenticatewithquickconnect",
        web::post().to(authenticate_with_quick_connect),
    )
    .route("/users/me", web::get().to(me))
    .route("/users/public", web::get().to(public_users))
    .route(
        "/users/password",
        web::post().to(crate::api::jellyfin::admin::set_own_password),
    )
    .route(
        "/users/configuration",
        web::post().to(crate::api::jellyfin::system::set_own_configuration),
    )
    .route("/users/{user_id}", web::get().to(user_by_id))
    .route(
        "/quickconnect/enabled",
        web::get().to(quick_connect_enabled),
    )
    .route(
        "/quickconnect/initiate",
        web::post().to(quick_connect_initiate),
    )
    .route(
        "/quickconnect/initiate",
        web::get().to(quick_connect_initiate),
    )
    .route(
        "/quickconnect/authorize",
        web::post().to(quick_connect_authorize),
    )
    .route(
        "/quickconnect/connect",
        web::get().to(quick_connect_connect),
    )
    .route(
        "/branding/configuration",
        web::get().to(branding_configuration),
    )
    .route("/branding/css", web::get().to(branding_css))
    // Some Jellyfin clients (jellyfin-web included) request the
    // branding CSS with a `.css` suffix; same handler.
    .route("/branding/css.css", web::get().to(branding_css));
}

/// Jellyfin's "tile picker" on the login page calls this. Return an
/// empty array — clients drop to the manual login form.
async fn public_users() -> impl Responder {
    let empty: Vec<serde_json::Value> = Vec::new();
    crate::api::jellyfin::wire::json(&empty)
}

async fn quick_connect_enabled() -> impl Responder {
    crate::api::jellyfin::wire::json(&true)
}

/// `/QuickConnect/Initiate` — unauthenticated. Returns a fresh
/// `(Code, Secret, DeviceId)` triple. Client polls Connect with the
/// Secret while showing the Code on screen for the user to read out.
async fn quick_connect_initiate(
    state: web::Data<AppState>,
    req: HttpRequest,
) -> Result<impl Responder, actix_web::Error> {
    let auth = auth_header_from_request(&req);
    let device_id = session_device_id(&auth)?;
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    state
        .quick_connect
        .tx
        .send(crate::quick_connect::QcMsg::Initiate {
            device_id: device_id.clone(),
            device_name: auth.device.clone().unwrap_or_default(),
            app_name: auth.client.clone().unwrap_or_default(),
            app_version: auth.version.clone().unwrap_or_default(),
            // Only meaningful when the proxies are known; behind an unlisted
            // ingress every client shares one address (cf. LoginThrottle).
            client_ip: (!state.trusted_proxies.is_empty())
                .then(|| crate::client_ip::client_ip(&req, &state.trusted_proxies)),
            reply: reply_tx,
        })
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?;
    let entry = reply_rx
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?
        .map_err(qc_refused)?;
    // DateAdded MUST be a real ISO8601 timestamp: the Jellyfin Android TV app
    // (jellyfin-sdk-kotlin) deserializes it as a DateTime, and an empty string
    // fails to parse — which makes the app treat Quick Connect as unavailable
    // and grey out the button. An empty/omitted value silently breaks it.
    // B78/V38 — typed QuickConnectResultDto (kotlin-required DeviceName/AppName/
    // AppVersion + a real ISO-8601 DateAdded); echoed from the caller's
    // X-Emby-Authorization header.
    Ok(crate::api::jellyfin::wire::json(&QuickConnectResultDto {
        code: entry.code,
        secret: entry.secret,
        device_id: entry.device_id,
        device_name: entry.device_name,
        app_name: entry.app_name,
        app_version: entry.app_version,
        authenticated: false,
        date_added: pharos_jellyfin_api::dto::format_iso8601(entry.created_unix_secs),
    }))
}

fn too_many_requests(retry_after_secs: u64, msg: &'static str) -> actix_web::Error {
    let resp = HttpResponse::TooManyRequests()
        .insert_header((
            actix_web::http::header::RETRY_AFTER,
            retry_after_secs.to_string(),
        ))
        .body(msg);
    actix_web::error::InternalError::from_response(msg, resp).into()
}

/// A registry refusal as HTTP.
fn qc_refused(refusal: crate::quick_connect::QcRefusal) -> actix_web::Error {
    match refusal {
        crate::quick_connect::QcRefusal::RngFailed
        | crate::quick_connect::QcRefusal::CodeSpaceExhausted => {
            actix_web::error::ErrorServiceUnavailable("quick connect unavailable")
        }
        crate::quick_connect::QcRefusal::GlobalCap { retry_after_secs }
        | crate::quick_connect::QcRefusal::IpCap { retry_after_secs } => {
            too_many_requests(retry_after_secs, "too many pending quick connect requests")
        }
        crate::quick_connect::QcRefusal::AuthorizeThrottled { retry_after_secs } => {
            too_many_requests(retry_after_secs, "too many unknown quick connect codes")
        }
    }
}

/// Case-INSENSITIVE lookup of a single query-string parameter. Jellyfin's
/// API params are camelCase (`secret`, `code`) and ASP.NET binds them
/// case-insensitively, so the official clients disagree on casing: the
/// Android TV / mobile SDKs send `?secret=`/`?code=` while jellyfin-web sends
/// `?Secret=`/`?Code=`. A case-sensitive (serde PascalCase) extractor 400s
/// every non-web client — so match on any casing, mirroring the real server.
/// Uses actix's own query parser, so values are percent-decoded correctly.
fn query_param_ci(query: &str, key: &str) -> Option<String> {
    web::Query::<std::collections::HashMap<String, String>>::from_query(query)
        .ok()?
        .into_inner()
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

/// `/QuickConnect/Authorize?code=…` — signed-in user vouches for the
/// pending request. Pharos gates on any authenticated bearer (the
/// user effectively authorizes themselves); admin-only flow is a
/// future tightening if it bites.
async fn quick_connect_authorize(
    state: web::Data<AppState>,
    user: AuthUser,
    req: HttpRequest,
) -> Result<impl Responder, actix_web::Error> {
    let code = query_param_ci(req.query_string(), "code").unwrap_or_default();
    if code.trim().is_empty() {
        return Err(actix_web::error::ErrorBadRequest(
            "Code query param required",
        ));
    }
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    state
        .quick_connect
        .tx
        .send(crate::quick_connect::QcMsg::Authorize {
            code,
            by: user.0.id,
            reply: reply_tx,
        })
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?;
    let ok = reply_rx
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?
        .map_err(qc_refused)?;
    if !ok {
        return Err(actix_web::error::ErrorNotFound("unknown code"));
    }
    Ok(crate::api::jellyfin::wire::json(&true))
}

/// `/QuickConnect/Connect?secret=…` — poll endpoint (Jellyfin's
/// `QuickConnectResult`). READ-ONLY: returns the pending request's current
/// state, echoing back `Secret` so the client can hand it to the finalize
/// call. No token is minted here — the client polls this until
/// `Authenticated:true`, then exchanges the secret at
/// `/Users/AuthenticateWithQuickConnect` (which is where the record is
/// consumed and the AccessToken issued). `secret` is matched case-
/// insensitively (Android/mobile SDKs send `secret`, jellyfin-web `Secret`).
async fn quick_connect_connect(
    state: web::Data<AppState>,
    req: HttpRequest,
) -> Result<impl Responder, actix_web::Error> {
    let secret = query_param_ci(req.query_string(), "secret").unwrap_or_default();
    if secret.trim().is_empty() {
        return Err(actix_web::error::ErrorBadRequest(
            "Secret query param required",
        ));
    }
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    state
        .quick_connect
        .tx
        .send(crate::quick_connect::QcMsg::Connect {
            secret,
            reply: reply_tx,
        })
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?;
    let entry = reply_rx
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?;
    let Some(entry) = entry else {
        return Err(actix_web::error::ErrorNotFound("unknown or expired secret"));
    };
    // B61/B78/V38 — the poll response is a FULL QuickConnectResult (same typed
    // shape as Initiate). `Secret` MUST be echoed: jellyfin-web finalizes with
    // THIS response's `Secret`. DeviceName/AppName/AppVersion + DateAdded are
    // kotlin-required; omitting them made the TV's 5 s poll fail deserialization
    // so the code vanished before the user could type it.
    Ok(crate::api::jellyfin::wire::json(&QuickConnectResultDto {
        code: entry.code,
        secret: entry.secret,
        device_id: entry.device_id,
        device_name: entry.device_name,
        app_name: entry.app_name,
        app_version: entry.app_version,
        authenticated: entry.authorized_by.is_some(),
        date_added: pharos_jellyfin_api::dto::format_iso8601(entry.created_unix_secs),
    }))
}

async fn branding_configuration(state: web::Data<AppState>) -> impl Responder {
    let cfg = state.effective_branding().await;
    // `BrandingOptions` — `SplashscreenEnabled` is the one no-default field in
    // the SDK; `LoginDisclaimer`/`CustomCss` are nullable strings. Typed (V38).
    crate::api::jellyfin::wire::json(&BrandingOptionsDto {
        login_disclaimer: cfg.login_disclaimer.unwrap_or_default(),
        custom_css: cfg.custom_css.clone().unwrap_or_default(),
        splashscreen_enabled: false,
    })
}

/// Jellyfin `BrandingOptions` (`GET /Branding/Configuration`).
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct BrandingOptionsDto {
    login_disclaimer: String,
    custom_css: String,
    splashscreen_enabled: bool,
}

async fn branding_css(state: web::Data<AppState>) -> impl Responder {
    let cfg = state.effective_branding().await;
    HttpResponse::Ok()
        .content_type("text/css")
        .body(cfg.custom_css.unwrap_or_default())
}

/// A refused password check as HTTP: 429 with `Retry-After` when throttled,
/// 401 with `invalid` when the password or user was wrong, 500 otherwise.
pub(super) fn login_refused(
    refusal: crate::auth::LoginRefusal,
    invalid: &'static str,
) -> actix_web::Error {
    match refusal {
        crate::auth::LoginRefusal::Throttled(retry) => {
            let resp = HttpResponse::TooManyRequests()
                .insert_header((actix_web::http::header::RETRY_AFTER, retry.secs.to_string()))
                .body("too many failed login attempts");
            actix_web::error::InternalError::from_response("too many failed login attempts", resp)
                .into()
        }
        crate::auth::LoginRefusal::Invalid | crate::auth::LoginRefusal::LockedOut(_) => {
            ErrorUnauthorized(invalid)
        }
        crate::auth::LoginRefusal::Backend(e) => {
            actix_web::error::ErrorInternalServerError(e.to_string())
        }
    }
}

/// Jellyfin's post-password policy checks (access schedule, session cap):
/// a refusal is a `SecurityException`, which its middleware answers 403.
async fn gate_login(
    state: &AppState,
    user: &pharos_core::User,
    device_id: &str,
) -> Result<crate::services::auth::SessionSlot, actix_web::Error> {
    Ok(crate::services::auth::login_gate(state, user, device_id).await?)
}

impl From<crate::services::auth::LoginGateError> for actix_web::Error {
    fn from(e: crate::services::auth::LoginGateError) -> Self {
        use crate::services::auth::LoginGateError;
        match e {
            LoginGateError::Refused(gate) => actix_web::error::ErrorForbidden(gate.message()),
            LoginGateError::Store(e) => {
                tracing::error!(error = %e, "login gate: could not count the user's sessions");
                actix_web::error::ErrorInternalServerError("login unavailable")
            }
        }
    }
}

/// The device id a new session is stored under: the client's `DeviceId`,
/// else its `Device`, else a fresh one. A client may not pick an id shaped
/// like an API key's (`apikey:…`): that session would be listed and revoked
/// as a key and would survive a password change (B235).
fn session_device_id(auth: &super::auth_extractor::AuthHeader) -> Result<String, actix_web::Error> {
    let device_id = auth
        .device_id
        .clone()
        .or_else(|| auth.device.clone())
        .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
    let prefix = pharos_core::API_KEY_DEVICE_PREFIX;
    let key_shaped = device_id
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix));
    if key_shaped {
        tracing::warn!(device_id = %device_id, "session refused: device id shaped like an API key");
        return Err(actix_web::error::ErrorBadRequest(
            "DeviceId must not start with apikey:",
        ));
    }
    // The ids a session's media and manage tokens carry: a full session
    // under one would pass for a child token (051 G8, CR on #1604).
    if crate::api::pharos::rpc::is_child_token_device(&device_id.to_ascii_lowercase()) {
        tracing::warn!(device_id = %device_id, "session refused: device id reserved for child tokens");
        return Err(actix_web::error::ErrorBadRequest("DeviceId is reserved"));
    }
    Ok(device_id)
}

/// Current wall-clock time as the ISO8601 string the session DTO carries.
fn now_iso() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    pharos_jellyfin_api::dto::format_iso8601_ms(ms)
}

async fn authenticate_by_name(
    state: web::Data<AppState>,
    req: HttpRequest,
    body: web::Json<AuthenticateByNameRequest>,
) -> Result<impl Responder, actix_web::Error> {
    let body = body.into_inner();
    let password = SecretString::new(body.pw);
    // Refused before the password is checked, so the guess is not spent.
    let auth = auth_header_from_request(&req);
    let device_id = session_device_id(&auth)?;

    // V174 — the throttle admits the attempt before the argon2 verify, so a
    // refused attempt costs neither a hash nor a guess.
    let client_ip = crate::client_ip::client_ip(&req, &state.trusted_proxies);
    let user = state
        .login_throttle
        .verify(&state.auth, &body.username, &password, client_ip)
        .await
        .map_err(|r| {
            login_refused(
                crate::services::auth::settle_lockout(&state, r),
                "invalid credentials",
            )
        })?;
    let slot = gate_login(&state, &user, &device_id).await?;

    let token = state
        .stores
        .issue(user.id, &device_id)
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?;
    drop(slot);
    crate::services::auth::record_client(
        &state,
        token.0.expose(),
        &crate::services::auth::client_from_jellyfin(
            auth.client.as_deref(),
            auth.device.as_deref(),
        ),
    )
    .await;

    let user_id_str = user.id.0.simple().to_string();
    // T73 — record the login for the dashboard Activity panel.
    state.record_activity(
        &format!("{} logged in", user.name),
        "SessionStarted",
        Some(&user_id_str),
        auth.client.as_deref(),
    );
    let result = AuthenticationResultDto {
        session_info: SessionInfoDto {
            id: Uuid::new_v4().simple().to_string(),
            user_id: user_id_str.clone(),
            user_name: user.name.clone(),
            device_id,
            device_name: auth.device_label(),
            client: auth.client_label(),
            application_version: auth.version_label(),
            server_id: state.server_id.clone(),
            // Always-on-wire session flags (non-nullable in the C# DTO).
            last_activity_date: now_iso(),
            last_playback_check_in: now_iso(),
            is_active: true,
            supports_media_control: false,
            supports_remote_control: false,
            has_custom_device_name: false,
            // Non-null in the kotlin SDK; valid MediaType enum values. Empty
            // SupportedCommands is a valid non-null list (B63).
            playable_media_types: vec!["Video".into(), "Audio".into(), "Photo".into()],
            supported_commands: Vec::new(),
        },
        user: user_dto_with_avatar(&state, &user).await,
        access_token: token.0.expose().to_string(),
        server_id: state.server_id.clone(),
    };
    let mut resp = crate::api::jellyfin::wire::json(&result);
    // V191 — `<img>`, `<track>` and font fetches cannot send a header.
    resp.add_cookie(&crate::api::jellyfin::auth_extractor::auth_cookie(
        &req,
        &result.access_token,
    ))
    .map_err(actix_web::error::ErrorInternalServerError)?;
    Ok(resp)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct QuickConnectDto {
    // Accept both `Secret` (jellyfin-web) and `secret` (mobile/TV SDKs) in the
    // JSON body — Jellyfin's server binds case-insensitively.
    #[serde(default, alias = "secret")]
    secret: String,
}

/// `POST /Users/AuthenticateWithQuickConnect` — the finalize step of the
/// Quick Connect flow. UNAUTHENTICATED: the `Secret` in the body IS the
/// credential (the user already vouched for it via `/QuickConnect/Authorize`
/// on a signed-in device). Consumes the authorized pending request, issues an
/// AccessToken against the authorizing user, and returns the same
/// `AuthenticationResult` shape as `/Users/AuthenticateByName` — which is what
/// jellyfin-web reads for `result.User.Id` + `result.AccessToken`.
async fn quick_connect_ask(
    state: &AppState,
    secret: &str,
    consume: bool,
) -> Result<Option<crate::quick_connect::PendingRequest>, actix_web::Error> {
    use crate::quick_connect::QcMsg;
    let (reply, rx) = tokio::sync::oneshot::channel();
    let secret = secret.to_owned();
    let msg = if consume {
        QcMsg::Consume { secret, reply }
    } else {
        QcMsg::Connect { secret, reply }
    };
    state
        .quick_connect
        .tx
        .send(msg)
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?;
    rx.await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))
}

async fn authenticate_with_quick_connect(
    state: web::Data<AppState>,
    req: HttpRequest,
    body: web::Json<QuickConnectDto>,
) -> Result<impl Responder, actix_web::Error> {
    let secret = body.into_inner().secret;
    if secret.trim().is_empty() {
        return Err(actix_web::error::ErrorBadRequest("Secret required"));
    }
    // A read first: the one-time code is spent only once the login is allowed
    // (a closed schedule or full session cap must not burn it), as on the
    // native path. None = unknown/expired secret OR not yet authorized.
    let Some(entry) = quick_connect_ask(&state, &secret, false).await? else {
        return Err(ErrorUnauthorized("quick connect not authorized"));
    };
    let by = entry
        .authorized_by
        .ok_or_else(|| ErrorUnauthorized("quick connect not authorized"))?;

    // Resolve the authorizing user (same path the auth extractor uses).
    let record = state
        .stores
        .get(by)
        .await
        .map_err(|e| ErrorUnauthorized(format!("authorizing user unavailable: {e}")))?;
    // A disabled account must not receive a token (same rule as password
    // login); its code is spent, so the client restarts the flow.
    if record.policy.is_disabled {
        tracing::warn!(user = %by, "quickconnect: finalize refused, authorizing user is disabled");
        quick_connect_ask(&state, &secret, true).await?;
        return Err(ErrorUnauthorized("quick connect not authorized"));
    }
    let user = record.into_user();
    let slot = gate_login(&state, &user, &entry.device_id).await?;
    // One-shot: of two racing finalizes, only one consumes the entry.
    let Some(entry) = quick_connect_ask(&state, &secret, true).await? else {
        return Err(ErrorUnauthorized("quick connect not authorized"));
    };

    let token = state
        .stores
        .issue(by, &entry.device_id)
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?;
    drop(slot);

    let auth = auth_header_from_request(&req);
    crate::services::auth::record_client(
        &state,
        token.0.expose(),
        &crate::services::auth::client_from_jellyfin(
            auth.client.as_deref(),
            auth.device.as_deref(),
        ),
    )
    .await;
    let user_id_str = user.id.0.simple().to_string();
    state.record_activity(
        &format!("{} logged in via Quick Connect", user.name),
        "SessionStarted",
        Some(&user_id_str),
        auth.client.as_deref(),
    );
    let result = AuthenticationResultDto {
        session_info: SessionInfoDto {
            id: Uuid::new_v4().simple().to_string(),
            user_id: user_id_str.clone(),
            user_name: user.name.clone(),
            device_id: entry.device_id.clone(),
            device_name: auth.device_label(),
            client: auth.client_label(),
            application_version: auth.version_label(),
            server_id: state.server_id.clone(),
            // Always-on-wire session flags (non-nullable in the C# DTO).
            last_activity_date: now_iso(),
            last_playback_check_in: now_iso(),
            is_active: true,
            supports_media_control: false,
            supports_remote_control: false,
            has_custom_device_name: false,
            // Non-null in the kotlin SDK; valid MediaType enum values. Empty
            // SupportedCommands is a valid non-null list (B63).
            playable_media_types: vec!["Video".into(), "Audio".into(), "Photo".into()],
            supported_commands: Vec::new(),
        },
        user: user_dto_with_avatar(&state, &user).await,
        access_token: token.0.expose().to_string(),
        server_id: state.server_id.clone(),
    };
    let mut resp = crate::api::jellyfin::wire::json(&result);
    // V191 — `<img>`, `<track>` and font fetches cannot send a header.
    resp.add_cookie(&crate::api::jellyfin::auth_extractor::auth_cookie(
        &req,
        &result.access_token,
    ))
    .map_err(actix_web::error::ErrorInternalServerError)?;
    Ok(resp)
}

async fn me(state: web::Data<AppState>, user: AuthUser) -> impl Responder {
    crate::api::jellyfin::wire::json(&user_dto_with_config(&state, &user.0).await)
}

async fn user_by_id(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    let requested = path.into_inner();
    let bearer_id = user.0.id.0.simple().to_string();
    if requested == bearer_id {
        return Ok(crate::api::jellyfin::wire::json(
            &user_dto_with_config(&state, &user.0).await,
        ));
    }
    // B96 — the jellyfin-web dashboard user page (profile / access / parental
    // control) GETs `/Users/{id}` for the user being administered, which is not
    // the signed-in admin. Confining every caller to their own record 403'd that
    // fetch; jellyfin-web has no `.catch` on it, so the page spun forever.
    // Admins may read any user; everyone else stays scoped to themselves.
    if !user.0.policy.admin {
        return Err(actix_web::error::ErrorForbidden("user mismatch"));
    }
    let uid = pharos_core::UserId(
        Uuid::parse_str(&requested)
            .map_err(|_| actix_web::error::ErrorBadRequest("invalid user id"))?,
    );
    let target = state
        .stores
        .get(uid)
        .await
        .map_err(|_| actix_web::error::ErrorNotFound("user not found"))?
        .into_user();
    Ok(crate::api::jellyfin::wire::json(
        &user_dto_with_config(&state, &target).await,
    ))
}

/// A `UserDto` with the user's avatar tag, for replies that do not carry
/// their configuration.
async fn user_dto_with_avatar(state: &AppState, user: &pharos_core::User) -> UserDto {
    let mut dto = UserDto::from_domain(user, &state.server_id);
    dto.primary_image_tag = crate::avatar::tag(&state.stores, user.id).await;
    dto
}

/// Build a `UserDto` overriding the default `Configuration` block
/// with whatever the user last POSTed to `/Users/{u}/Configuration`.
async fn user_dto_with_config(state: &AppState, user: &pharos_core::User) -> UserDto {
    let mut dto = UserDto::from_domain(user, &state.server_id);
    dto.primary_image_tag = crate::avatar::tag(&state.stores, user.id).await;
    if let Ok(Some(json)) = state.stores.get_user_configuration(user.id).await {
        if let Ok(cfg) = serde_json::from_str(&json) {
            dto.configuration = cfg;
        }
    }
    dto
}
