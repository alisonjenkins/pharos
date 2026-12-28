//! `/Users/{userId}/Items/{itemId}/Annotations`: a user's bookmarks,
//! highlights and notes over Jellyfin-style REST, for the Kobo app, which
//! speaks only HTTPS with an `X-Emby-Authorization` header (spec 051 FR-905,
//! FR-504; V1589).
//!
//! Every route goes through `services::annotations`, the same functions the
//! native `UserData` methods call, so the owner scope, the size and count
//! limits, `pharos_annotation_total{kind,action,outcome}` and the
//! `annotation:` log line (with `surface="rest"`) are shared (V1587).
//!
//! - `GET  .../Annotations[?StartIndex=&Limit=]` → `{"Items":[..],"TotalRecordCount":n,
//!   "StartIndex":s}`, oldest first; `TotalRecordCount` counts the whole
//!   list, so a client under a fetch cap (the Kobo's is 4 MiB) reads it a
//!   bounded page at a time
//! - `POST .../Annotations`                  → the stored annotation
//! - `POST .../Annotations/{annotationId}`   → edits its note (`{"Note":"..","IfUpdatedAtMs":n}`, 409 when changed since `n`)
//! - `DELETE .../Annotations/{annotationId}` → 204
//! - `POST .../Annotations/{annotationId}/Delete` → 204, for a client that
//!   cannot send DELETE (the Kobo runtime sends GET, POST, PUT and PATCH only)
//!
//! A refusal is 400 with a body naming the field, or the limit with the
//! value sent; an id the caller does not hold, or one on another item, is
//! 404. Never 403 for a refusal: the Kobo runtime reads 401 and 403 as
//! "signed out".

use actix_web::{error, web, HttpResponse};
use pharos_core::{Annotation, AnnotationKind, User};
use pharos_jellyfin_api::dto::WireId;
use serde::{Deserialize, Serialize};

use crate::api::jellyfin::auth_extractor::AuthUser;
use crate::api::jellyfin::ci_query::CiQuery;
use crate::services::annotations::{
    self, Action, AnnotationError, Draft, Place, Surface, MAX_PER_ITEM,
};
use crate::services::library::DetailError;
use crate::state::AppState;

pub fn register(cfg: &mut web::ServiceConfig) {
    // Lowercase canonical routes; LowercasePath folds `/Users/.../Annotations`.
    cfg.route(
        "/users/{user_id}/items/{item_id}/annotations",
        web::get().to(list),
    )
    .route(
        "/users/{user_id}/items/{item_id}/annotations",
        web::post().to(add),
    )
    .route(
        "/users/{user_id}/items/{item_id}/annotations/{annotation_id}",
        web::post().to(edit),
    )
    .route(
        "/users/{user_id}/items/{item_id}/annotations/{annotation_id}",
        web::delete().to(remove),
    )
    .route(
        "/users/{user_id}/items/{item_id}/annotations/{annotation_id}/delete",
        web::post().to(remove),
    );
}

/// One annotation on the wire.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct AnnotationDto {
    pub id: u64,
    pub item_id: String,
    /// `Bookmark`, `Highlight` or `Note`.
    pub kind: &'static str,
    /// The reader's opaque locator; empty for an audiobook track's bookmark.
    pub locator: String,
    /// An audiobook track's bookmark: milliseconds into the track.
    pub position_ms: Option<u64>,
    pub end_locator: String,
    pub quote: String,
    pub note: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

fn kind_wire(kind: AnnotationKind) -> &'static str {
    match kind {
        AnnotationKind::Bookmark => "Bookmark",
        AnnotationKind::Highlight => "Highlight",
        AnnotationKind::Note => "Note",
    }
}

impl From<&Annotation> for AnnotationDto {
    fn from(a: &Annotation) -> Self {
        Self {
            id: a.id,
            item_id: WireId::Real(a.item).to_string(),
            kind: kind_wire(a.kind),
            locator: a.locator.clone(),
            position_ms: a.position_ms,
            end_locator: a.end_locator.clone().unwrap_or_default(),
            quote: a.quote.clone().unwrap_or_default(),
            note: a.note.clone().unwrap_or_default(),
            created_at_ms: a.created_at_ms,
            updated_at_ms: a.updated_at_ms,
        }
    }
}

/// The page of a list asked for: from the `StartIndex`th, at most `Limit`
/// (all when left out). Case-folded, as every Jellyfin query.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
struct ListQuery {
    // `CiQuery` splits a key at its case changes, so `StartIndex` and
    // `startIndex` arrive as `start_index`; one sent all in one case
    // (`startindex`, `STARTINDEX`) has no change to split at.
    #[serde(default, alias = "startindex")]
    start_index: Option<u32>,
    #[serde(default)]
    limit: Option<u32>,
}

/// The list's revision: a fingerprint (FNV-1a, hex) of every annotation as
/// served, in list order: its id, times, kind, places and texts, each text
/// with its length first so no two lists run together alike. It is the same
/// on every page while the list is unchanged and differs after any add, edit
/// or remove, an edit in the same millisecond included, so a client reading
/// the list a page at a time can tell it changed between pages (V1589) even
/// when the count did not.
fn revision(found: &[Annotation]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let mut text = |t: Option<&str>| match t {
        None => eat(&[0]),
        Some(t) => {
            eat(&[1]);
            eat(&(t.len() as u64).to_le_bytes());
            eat(t.as_bytes());
        }
    };
    for a in found {
        text(Some(&a.id.to_string()));
        text(Some(&a.created_at_ms.to_string()));
        text(Some(&a.updated_at_ms.to_string()));
        text(Some(kind_wire(a.kind)));
        text(Some(&a.locator));
        text(a.position_ms.map(|ms| ms.to_string()).as_deref());
        text(a.end_locator.as_deref());
        text(a.quote.as_deref());
        text(a.note.as_deref());
    }
    format!("{hash:016x}")
}

/// A page of the list, with the list's [`revision`].
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ListPage {
    items: Vec<AnnotationDto>,
    total_record_count: u32,
    start_index: u32,
    revision: String,
}

/// The body of an add. Text left out is empty; a place is `Locator` for a
/// book or `PositionMs` for an audiobook track.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AddBody {
    kind: String,
    #[serde(default)]
    locator: Option<String>,
    #[serde(default)]
    position_ms: Option<u64>,
    #[serde(default)]
    end_locator: String,
    #[serde(default)]
    quote: String,
    #[serde(default)]
    note: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EditBody {
    #[serde(default)]
    note: String,
    /// The annotation's `UpdatedAtMs` as the caller last listed it: the
    /// edit is written only if nothing changed it since (409 otherwise).
    #[serde(default)]
    if_updated_at_ms: Option<i64>,
}

/// The refusal body: what was wrong, by name, with the value sent.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct RefusalDto {
    error: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max: Option<u64>,
}

/// The response for an annotation call that answered nothing. The cause and
/// its value are already in the service's `annotation:` line.
fn answer_error(e: &AnnotationError) -> HttpResponse {
    let refusal = |error, field, limit: Option<(&'static str, u64, u64)>| {
        let dto = RefusalDto {
            error,
            field,
            name: limit.map(|l| l.0),
            value: limit.map(|l| l.1),
            max: limit.map(|l| l.2),
        };
        HttpResponse::BadRequest().json(dto)
    };
    match e {
        AnnotationError::Item(DetailError::Hidden(hidden)) => {
            crate::api::jellyfin::access_error(hidden.clone()).error_response()
        }
        AnnotationError::Item(DetailError::NotFound)
        | AnnotationError::NotFound { .. }
        | AnnotationError::NotOnItem { .. } => HttpResponse::NotFound().finish(),
        AnnotationError::Item(DetailError::Store(_)) | AnnotationError::Store(_) => {
            HttpResponse::ServiceUnavailable().finish()
        }
        AnnotationError::Invalid { field, .. } => refusal("invalid", Some(*field), None),
        AnnotationError::TooLarge { name, value, max } => {
            refusal("limit", None, Some((name, *value, *max)))
        }
        // Changed since the caller listed it: a conflict, not a refusal of
        // what was sent, and never 403 (which the Kobo reads as signed out).
        AnnotationError::Changed { .. } => HttpResponse::Conflict().finish(),
        AnnotationError::Full { held } => refusal(
            "limit",
            None,
            Some(("annotations_per_item", *held, u64::from(MAX_PER_ITEM))),
        ),
    }
}

/// The bearer, when the path's user is the bearer; as the other per-user
/// routes, a mismatch is 403 and is not an annotation call.
fn bearer(user: AuthUser, uid_path: &str) -> Result<User, actix_web::Error> {
    if uid_path != user.0.id.0.simple().to_string() {
        return Err(error::ErrorForbidden("user mismatch"));
    }
    Ok(user.0)
}

/// The item the path names: a library item, or a group the server
/// synthesises (refused, counted and logged by the service).
enum Named {
    Item(u64),
    Group(AnnotationError),
}

fn named(user: &User, raw: &str, kind: Option<AnnotationKind>, action: Action) -> Named {
    let canonical = crate::api::jellyfin::items::canonical_wire_id(raw);
    match WireId::parse(canonical.as_ref()) {
        Some(WireId::Real(id)) => Named::Item(id),
        Some(synth @ WireId::Synth(_)) => Named::Group(annotations::refuse_group(
            Surface::Rest,
            user,
            &synth.to_string(),
            kind,
            action,
        )),
        None => Named::Group(annotations::refuse_request(
            Surface::Rest,
            user,
            None,
            action,
            "id",
            format!("item id {raw:?} is not an item id"),
        )),
    }
}

async fn list(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, String)>,
    q: CiQuery<ListQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let (uid, raw) = path.into_inner();
    let user = bearer(user, &uid)?;
    let id = match named(&user, &raw, None, Action::List) {
        Named::Item(id) => id,
        Named::Group(e) => return Ok(answer_error(&e)),
    };
    Ok(
        match annotations::list(Surface::Rest, &state, &user, id).await {
            Ok(found) => {
                let total = u32::try_from(found.len()).unwrap_or(u32::MAX);
                let start = q.start_index.unwrap_or(0);
                let take = q.limit.map_or(usize::MAX, |limit| limit as usize);
                let items: Vec<AnnotationDto> = found
                    .iter()
                    .skip(start as usize)
                    .take(take)
                    .map(AnnotationDto::from)
                    .collect();
                crate::api::jellyfin::wire::json(&ListPage {
                    items,
                    total_record_count: total,
                    start_index: start,
                    revision: revision(&found),
                })
            }
            Err(e) => answer_error(&e),
        },
    )
}

/// Reads an add body into the service's draft; the reason names what is
/// wrong with it.
fn draft(body: &[u8]) -> Result<Draft, (&'static str, String)> {
    let body: AddBody =
        serde_json::from_slice(body).map_err(|e| ("body", format!("unreadable body: {e}")))?;
    let kind = AnnotationKind::parse(&body.kind.to_ascii_lowercase())
        .ok_or_else(|| ("kind", format!("kind {:?} is not a kind", body.kind)))?;
    let place = match (body.locator, body.position_ms) {
        (Some(l), None) => Place::Locator(l),
        (None, Some(ms)) => Place::Time(ms),
        (Some(_), Some(_)) => {
            return Err((
                "place",
                "both a locator and a time were sent; a place is one".to_owned(),
            ))
        }
        (None, None) => return Err(("place", "neither a locator nor a time was sent".to_owned())),
    };
    Ok(Draft {
        kind,
        place,
        end_locator: body.end_locator,
        quote: body.quote,
        note: body.note,
    })
}

async fn add(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, String)>,
    body: web::Bytes,
) -> Result<HttpResponse, actix_web::Error> {
    let (uid, raw) = path.into_inner();
    let user = bearer(user, &uid)?;
    let read = draft(&body);
    let kind = read.as_ref().ok().map(|d| d.kind);
    let id = match named(&user, &raw, kind, Action::Add) {
        Named::Item(id) => id,
        Named::Group(e) => return Ok(answer_error(&e)),
    };
    let draft = match read {
        Ok(draft) => draft,
        Err((field, reason)) => {
            let e = annotations::refuse_request(
                Surface::Rest,
                &user,
                Some(id),
                Action::Add,
                field,
                reason,
            );
            return Ok(answer_error(&e));
        }
    };
    Ok(
        match annotations::add(Surface::Rest, &state, &user, id, draft).await {
            Ok(a) => crate::api::jellyfin::wire::json(&AnnotationDto::from(&a)),
            Err(e) => answer_error(&e),
        },
    )
}

/// The item and annotation a path names, or the refusal to answer with.
fn item_and_annotation(
    user: &User,
    raw_item: &str,
    raw_annotation: &str,
    action: Action,
) -> Result<(u64, u64), AnnotationError> {
    let item = match named(user, raw_item, None, action) {
        Named::Item(id) => id,
        Named::Group(e) => return Err(e),
    };
    let annotation = raw_annotation.parse::<u64>().map_err(|_| {
        annotations::refuse_request(
            Surface::Rest,
            user,
            Some(item),
            action,
            "annotationId",
            format!("annotation id {raw_annotation:?} is not a number"),
        )
    })?;
    Ok((item, annotation))
}

async fn edit(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, String, String)>,
    body: web::Bytes,
) -> Result<HttpResponse, actix_web::Error> {
    let (uid, raw_item, raw_annotation) = path.into_inner();
    let user = bearer(user, &uid)?;
    let (item, annotation) =
        match item_and_annotation(&user, &raw_item, &raw_annotation, Action::Edit) {
            Ok(ids) => ids,
            Err(e) => return Ok(answer_error(&e)),
        };
    let body: EditBody = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(e) => {
            let e = annotations::refuse_request(
                Surface::Rest,
                &user,
                Some(item),
                Action::Edit,
                "body",
                format!("unreadable body: {e}"),
            );
            return Ok(answer_error(&e));
        }
    };
    Ok(
        match annotations::edit_note(
            Surface::Rest,
            &state,
            &user,
            annotation,
            Some(item),
            &body.note,
            body.if_updated_at_ms,
        )
        .await
        {
            Ok(a) => crate::api::jellyfin::wire::json(&AnnotationDto::from(&a)),
            Err(e) => answer_error(&e),
        },
    )
}

async fn remove(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, String, String)>,
) -> Result<HttpResponse, actix_web::Error> {
    let (uid, raw_item, raw_annotation) = path.into_inner();
    let user = bearer(user, &uid)?;
    let (item, annotation) =
        match item_and_annotation(&user, &raw_item, &raw_annotation, Action::Remove) {
            Ok(ids) => ids,
            Err(e) => return Ok(answer_error(&e)),
        };
    Ok(
        match annotations::remove(Surface::Rest, &state, &user, annotation, Some(item)).await {
            Ok(_) => HttpResponse::NoContent().finish(),
            Err(e) => answer_error(&e),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The revision follows what is served: a note edited in the same
    /// millisecond, or a mark swapped for another of the same id and times,
    /// changes it; the same list gives the same one.
    #[test]
    fn the_revision_changes_with_any_served_field() {
        let mark = Annotation {
            id: 7,
            item: 1,
            kind: AnnotationKind::Note,
            locator: "epub1:2:0".into(),
            position_ms: None,
            end_locator: None,
            quote: None,
            note: Some("first".into()),
            created_at_ms: 1_000,
            updated_at_ms: 2_000,
        };
        let base = revision(std::slice::from_ref(&mark));
        let again = vec![mark.clone()];
        assert_eq!(base, revision(&again));
        let changed = [
            Annotation {
                note: Some("second".into()),
                ..mark.clone()
            },
            Annotation {
                note: None,
                ..mark.clone()
            },
            Annotation {
                quote: Some("q".into()),
                ..mark.clone()
            },
            Annotation {
                end_locator: Some("epub1:2:9".into()),
                ..mark.clone()
            },
            Annotation {
                locator: "epub1:3:0".into(),
                ..mark.clone()
            },
            Annotation {
                kind: AnnotationKind::Highlight,
                ..mark.clone()
            },
            Annotation {
                position_ms: Some(5),
                ..mark.clone()
            },
        ];
        for other in changed {
            assert_ne!(revision(std::slice::from_ref(&other)), base, "{other:?}");
        }
        assert_ne!(revision(&[]), base);
    }

    #[test]
    fn an_add_body_names_what_is_wrong_with_it() {
        let field = |b: &str| draft(b.as_bytes()).err().map(|(f, _)| f);
        assert_eq!(field("nope"), Some("body"));
        assert_eq!(field(r#"{"Kind":"Scribble","Locator":"x"}"#), Some("kind"));
        assert_eq!(field(r#"{"Kind":"Bookmark"}"#), Some("place"));
        assert_eq!(
            field(r#"{"Kind":"Bookmark","Locator":"x","PositionMs":5}"#),
            Some("place")
        );
        let ok = draft(br#"{"Kind":"highlight","Locator":"a","EndLocator":"b","Note":"n"}"#)
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(ok.kind, AnnotationKind::Highlight);
        assert_eq!(ok.place, Place::Locator("a".to_owned()));
        assert_eq!((ok.end_locator.as_str(), ok.note.as_str()), ("b", "n"));
        let time =
            draft(br#"{"Kind":"Bookmark","PositionMs":61500}"#).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(time.place, Place::Time(61_500));
    }
}
