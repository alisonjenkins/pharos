//! Guest passes over HTTP (051 FR-902, ADR-0173).
//!
//! `POST /pharos/guest/redeem`: a guest's browser turns a guest pass into a
//! guest token. `GET /pharos/guest/passes` and
//! `DELETE /pharos/guest/passes/{id}`: an admin lists and revokes any live
//! pass from Manage (with the Manage token, as the other admin calls).
//!
//! The link is `/ui/guest#<id>.<secret>`; a browser never sends a fragment,
//! so the secret reaches the server only in this request's JSON body, never
//! in a URL a proxy, the WAF or a `Referer` could log (T3). Browser-only,
//! like `/pharos/session`: an `Origin` in `allowed_origins` is required, and
//! a JSON body, which a cross-site form cannot send without a preflight.
//!
//! The answer carries the guest token, which the page keeps and resumes the
//! native session with (`Bootstrap.resume`), and the group to join.

use actix_web::http::header::{CACHE_CONTROL, ORIGIN, RETRY_AFTER};
use actix_web::{web, HttpRequest, HttpResponse};
use pharos_core::SecretString;
use serde::{Deserialize, Serialize};

use super::rpc::origin;
use crate::api::jellyfin::auth_extractor::AuthUser;
use crate::config::NativeApiConfig;
use crate::services::guest_pass::{self, redeem, RedeemRefusal};
use crate::state::AppState;

/// Largest redeem body; an id and a secret fit in far less.
pub const MAX_BODY: usize = 1024;

#[derive(Deserialize)]
pub struct RedeemBody {
    id: String,
    /// Wrapped in a [`SecretString`] as soon as it is read.
    secret: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RedeemAnswer<'a> {
    /// The guest token: `Bootstrap.resume(token)` opens the guest's session.
    token: &'a str,
    pass_id: String,
    group_id: &'a str,
    /// "<name> (guest)".
    name: &'a str,
    /// When the token stops working, unix milliseconds.
    expires_at_ms: i64,
}

fn refused_origin(req: &HttpRequest, cfg: &NativeApiConfig) -> Option<HttpResponse> {
    let origin = req
        .headers()
        .get(ORIGIN)
        .map(|v| v.to_str().unwrap_or("<non-ascii>"));
    let reason = match origin {
        None => "origin_missing",
        Some(o) => match origin::check(Some(o), &cfg.allowed_origins) {
            Ok(_) => return None,
            Err(r) => r.label(),
        },
    };
    metrics::counter!("pharos_guest_pass_redeem_origin_refused_total").increment(1);
    tracing::warn!(
        reason,
        origin = origin.unwrap_or(""),
        "guest pass redeem refused: origin"
    );
    Some(HttpResponse::Forbidden().body(reason))
}

/// The HTTP answer for a refusal: 429 with `Retry-After` for a limit, one
/// 401 for an unknown pass and a wrong secret alike.
fn refusal_response(refusal: &RedeemRefusal) -> HttpResponse {
    match refusal {
        RedeemRefusal::Limit { retry_after_secs } => HttpResponse::TooManyRequests()
            .insert_header((RETRY_AFTER, retry_after_secs.to_string()))
            .body("too many attempts"),
        RedeemRefusal::Secret => HttpResponse::Unauthorized().body("invalid guest pass"),
        RedeemRefusal::Locked => HttpResponse::Forbidden().body("guest pass locked"),
        RedeemRefusal::Used => HttpResponse::Conflict().body("guest pass already used"),
        RedeemRefusal::Expired => HttpResponse::Gone().body("guest pass expired"),
        RedeemRefusal::NotPermitted => HttpResponse::Forbidden().body("guest pass not usable"),
        RedeemRefusal::Disabled => HttpResponse::Forbidden().body("guest passes are switched off"),
        RedeemRefusal::Unavailable(_) => {
            HttpResponse::ServiceUnavailable().body("guest pass check unavailable, retry")
        }
    }
}

/// `POST /pharos/guest/redeem` with `{"id": "...", "secret": "..."}`.
pub async fn redeem_pass(
    req: HttpRequest,
    body: Result<web::Json<RedeemBody>, actix_web::Error>,
    state: web::Data<AppState>,
    cfg: web::Data<NativeApiConfig>,
) -> Result<HttpResponse, actix_web::Error> {
    if let Some(refused) = refused_origin(&req, &cfg) {
        return Ok(refused);
    }
    let RedeemBody { id, secret } = body?.into_inner();
    let secret = SecretString::new(secret);
    let client_ip = crate::client_ip::client_ip(&req, &state.trusted_proxies);
    Ok(match redeem(&state, client_ip, &id, &secret).await {
        Ok(redeemed) => HttpResponse::Ok()
            .insert_header((CACHE_CONTROL, "no-store"))
            .json(RedeemAnswer {
                token: redeemed.token.expose(),
                pass_id: redeemed.pass.to_string(),
                group_id: &redeemed.group_id,
                name: &redeemed.label,
                expires_at_ms: redeemed.expires_at.saturating_mul(1000),
            }),
        Err(refusal) => refusal_response(&refusal),
    })
}

/// One live pass as Manage lists it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListedPass {
    id: String,
    name: String,
    group_id: String,
    minter_id: String,
    created_at_ms: i64,
    expires_at_ms: i64,
    redeemed: bool,
}

fn not_admin(user: &pharos_core::User, action: &'static str) -> Option<HttpResponse> {
    if user.policy.admin {
        return None;
    }
    tracing::warn!(user = %user.name, action, "guest pass admin call refused: not an admin");
    Some(HttpResponse::Forbidden().body("admins only"))
}

/// `GET /pharos/guest/passes`: every live pass, for an admin.
pub async fn list_passes(
    user: AuthUser,
    state: web::Data<AppState>,
) -> Result<HttpResponse, actix_web::Error> {
    if let Some(refused) = not_admin(&user.0, "list") {
        return Ok(refused);
    }
    let passes = guest_pass::live_passes(&state, None)
        .await
        .map_err(actix_web::error::ErrorServiceUnavailable)?;
    let listed: Vec<ListedPass> = passes
        .into_iter()
        .map(|p| ListedPass {
            id: p.id.to_string(),
            name: p.name,
            group_id: p.group_id,
            minter_id: p.minter.0.simple().to_string(),
            created_at_ms: p.created_at.saturating_mul(1000),
            expires_at_ms: p
                .redeemed_at
                .map_or(p.expires_at, |at| {
                    at.saturating_add(guest_pass::REDEEMED_TTL_SECS)
                })
                .saturating_mul(1000),
            redeemed: p.redeemed_at.is_some(),
        })
        .collect();
    Ok(HttpResponse::Ok()
        .insert_header((CACHE_CONTROL, "no-store"))
        .json(listed))
}

/// `DELETE /pharos/guest/passes/{id}`: an admin ends any live pass.
pub async fn revoke_pass(
    user: AuthUser,
    state: web::Data<AppState>,
    id: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    if let Some(refused) = not_admin(&user.0, "revoke") {
        return Ok(refused);
    }
    Ok(
        match guest_pass::revoke_by_member(&state, &user.0, None, &id).await {
            Ok(()) => HttpResponse::NoContent().finish(),
            Err(guest_pass::RevokeRefusal::NotFound) => {
                HttpResponse::NotFound().body("no live guest pass with that id")
            }
            Err(guest_pass::RevokeRefusal::Unavailable(detail)) => {
                tracing::warn!(error = %detail, "guest pass admin revoke: store unavailable");
                HttpResponse::ServiceUnavailable().body("guest pass store unavailable")
            }
        },
    )
}
