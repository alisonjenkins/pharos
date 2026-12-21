//! `GET`/`POST /Items/{itemId}/ReadPosition`: a book's reading place for the
//! bearer, over REST, for readers that speak the Jellyfin API rather than the
//! native one (the Kobo app, spec 051 FR-105). The same service as the native
//! `UserData.setReadPosition` stores it, so the newest reading wins whichever
//! device sent it (V1131) and a fraction of 0.99 or more marks the book read.
//!
//! The locator is opaque to the server: each reader writes its own kind
//! (`epub1:`, `pdf1:`, `kobo1:`), and a reader that cannot place another's
//! goes by `Fraction` (FR-106).

use actix_web::{error, web, HttpResponse};
use pharos_core::{ReadPositionStore as _, UserDataStore as _};
use serde::{Deserialize, Serialize};

use super::auth_extractor::AuthUser;
use crate::services::library::DetailError;
use crate::services::user_data::{self, ReadError};
use crate::state::AppState;

pub fn register(cfg: &mut web::ServiceConfig) {
    cfg.route("/items/{id}/readposition", web::get().to(get_position))
        .route("/items/{id}/readposition", web::post().to(set_position));
}

/// What a reader sends.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SetBody {
    pub locator: String,
    pub fraction: f32,
    /// When the page was read, unix ms on the reader's clock; 0 or absent
    /// means now.
    #[serde(default)]
    pub read_at: i64,
}

/// The place as stored, and the book's read state.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct PositionDto {
    pub locator: String,
    pub fraction: f32,
    /// Unix ms, to the second, of the stored reading.
    pub read_at: i64,
    pub played: bool,
    /// Whether the reading just sent is the one stored (false: a newer one
    /// was kept). Always true on a GET.
    pub stored: bool,
}

fn item_id(raw: &str) -> Result<u64, actix_web::Error> {
    pharos_jellyfin_api::dto::parse_item_id(raw).ok_or_else(|| {
        // A series, season or album is never a book.
        error::ErrorBadRequest("not a book")
    })
}

fn detail_error(e: DetailError) -> actix_web::Error {
    match e {
        DetailError::Hidden(hidden) => crate::api::jellyfin::access_error(hidden),
        DetailError::NotFound => error::ErrorNotFound("item not found"),
        DetailError::Store(e) => error::ErrorServiceUnavailable(e.to_string()),
    }
}

/// `GET /Items/{id}/ReadPosition`: the bearer's stored place in book `id`,
/// or 204 when they have none.
async fn get_position(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> Result<HttpResponse, actix_web::Error> {
    let id = item_id(&path.into_inner())?;
    crate::services::access::check_item(&state, &user.0, id, "read_position")
        .await
        .map_err(|hidden| detail_error(DetailError::Hidden(hidden)))?;
    let stores = &state.stores;
    let Some(position) = stores
        .get_read_position(user.0.id, id)
        .await
        .map_err(|e| detail_error(DetailError::Store(e)))?
    else {
        return Ok(HttpResponse::NoContent().finish());
    };
    let data = stores
        .get_user_data(user.0.id, id)
        .await
        .map_err(|e| detail_error(DetailError::Store(e)))?;
    Ok(crate::api::jellyfin::wire::json(&PositionDto {
        locator: position.locator,
        fraction: position.fraction,
        read_at: position.updated_at.saturating_mul(1000),
        played: data.played,
        stored: true,
    }))
}

/// `POST /Items/{id}/ReadPosition`: stores where the bearer is in book `id`
/// when it is newer than the stored place. 400 names the refused field.
async fn set_position(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    body: web::Json<SetBody>,
) -> Result<HttpResponse, actix_web::Error> {
    let id = match item_id(&path.into_inner()) {
        Ok(id) => id,
        Err(e) => {
            user_data::count_read_position("not_book");
            return Err(e);
        }
    };
    let body = body.into_inner();
    let (_, data, position, stored) = user_data::set_read_position(
        &state,
        &user.0,
        id,
        &body.locator,
        body.fraction,
        body.read_at,
    )
    .await
    .map_err(|e| match e {
        ReadError::Refused(refusal) => {
            error::ErrorBadRequest(format!("invalid {}", refusal.field()))
        }
        ReadError::Item(e) => detail_error(e),
    })?;
    tracing::info!(
        media.id = id,
        user.id = %user.0.id.0,
        api = "rest",
        fraction = body.fraction,
        stored,
        played = data.played,
        "read position over rest"
    );
    Ok(crate::api::jellyfin::wire::json(&PositionDto {
        locator: position.locator,
        fraction: position.fraction,
        read_at: position.updated_at.saturating_mul(1000),
        played: data.played,
        stored,
    }))
}
