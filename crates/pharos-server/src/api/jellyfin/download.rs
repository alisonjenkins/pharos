//! `GET /Items/{itemId}/Download` — serve an item's file bytes (004-books, FR-004).
//!
//! This is the URL every jellyfin-web reader constructs. `getItemDownloadUrl`
//! builds `Items/{id}/Download?api_key=<token>` with **no `Authorization`
//! header**, so query auth is not optional here — [`MediaUser`] accepts
//! `api_key`, and on a GET or HEAD also the `JellyfinAuth` and `pharos_media`
//! cookies, so the native reader's credentialed same-origin `fetch` works
//! without a token in the URL (023 FR-009, V191).
//!
//! Not restricted to books. Real Jellyfin's `/Download` serves any item and
//! `CanDownload` is advertised generally; refusing anything but `Type=Book`
//! would be a gratuitous divergence from the client's expectations.
//!
//! # Why `NamedFile`
//!
//! Range support, `Accept-Ranges`, `ETag`, `Last-Modified` and conditional
//! requests all come for free — but the load-bearing reason is
//! `Content-Length`. actix's h1 encoder derives that header from the BODY's
//! declared `BodySize` and **discards** a hand-set one, so a handler that
//! answers a HEAD with `.finish()` advertises `Content-Length: 0` no matter
//! what it inserted. That is B166 on the image path and B101 on the video path;
//! V113 exists because it has now been written twice. `NamedFile`'s body is a
//! `SizedStream` carrying `BodySize::Sized(file_len)`, so the correct length is
//! structural rather than remembered, and its reader is never polled on a HEAD.

use crate::api::jellyfin::stream::open_named_file;
use actix_web::{error, http::header, web, HttpRequest, HttpResponse, Responder};

use pharos_core::MediaStore;

use super::auth_extractor::MediaUser;
use super::media_source;
use crate::state::AppState;

pub fn register(cfg: &mut web::ServiceConfig) {
    cfg.route("/items/{id}/download", web::get().to(download))
        .route("/items/{id}/download", web::head().to(download));
}

/// Extension → `Content-Type` for the formats a client actually opens.
/// Also what the OPDS feed advertises, so a link's type is what its download
/// sends (045).
///
/// The book MIME types matter: `comicsPlayer` and `bookPlayer` fetch these
/// bytes as an `ArrayBuffer` and sniff content themselves, but a browser that
/// sees `application/octet-stream` on a same-origin navigation may offer a
/// download dialog instead. Everything unrecognised stays
/// `application/octet-stream` rather than guessing.
pub(crate) fn content_type_for(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "epub" => "application/epub+zip",
        "pdf" => "application/pdf",
        "cbz" => "application/vnd.comicbook+zip",
        "cbr" => "application/vnd.comicbook-rar",
        "cbt" => "application/x-cbt",
        "cb7" => "application/x-cb7",
        "mobi" => "application/x-mobipocket-ebook",
        "azw3" => "application/vnd.amazon.ebook",
        _ => "application/octet-stream",
    }
}

/// `Content-Disposition: attachment; filename="…"`.
///
/// The filename is the stored basename. It is quoted and any `"` or `\` is
/// stripped rather than escaped — a header value cannot carry a raw quote
/// without breaking parsing, and a filename containing one is vanishingly rare
/// next to the cost of getting the quoting subtly wrong. Non-ASCII names are
/// left as-is: actix rejects invalid header bytes, and the fallback below keeps
/// the response valid if that happens.
///
/// 005-kindle-conversion — `served` is what is actually going over the wire,
/// which for a converted book is a cache file named after the item id. The
/// NAME comes from the source (the reader saving it wants "The Prince", not
/// "42") while the EXTENSION comes from what is being sent, so the saved file
/// is not an `.azw` full of EPUB bytes that no desktop reader will open.
fn disposition_for(source: &std::path::Path, served: &std::path::Path) -> String {
    let stem = source
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or("download");
    let name = match served.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{stem}.{ext}"),
        None => stem.to_string(),
    };
    // B1425: a control character made the header invalid, so it was dropped
    // and the reader saved "Download"; a non-ASCII name went out as raw
    // UTF-8, which clients read as Latin-1. Now control characters go, an
    // ASCII stand-in fills `filename`, and the real name rides in
    // `filename*` (RFC 6266).
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let fallback: String = name
        .chars()
        .filter(|c| *c != '"' && *c != '\\')
        .map(|c| if c.is_ascii() { c } else { '_' })
        .collect();
    let fallback = if fallback.trim().is_empty() {
        "download".to_owned()
    } else {
        fallback
    };
    if name.is_ascii() {
        format!("attachment; filename=\"{fallback}\"")
    } else {
        format!(
            "attachment; filename=\"{fallback}\"; filename*=UTF-8''{}",
            rfc5987(&name)
        )
    }
}

/// `value` percent-encoded as an RFC 5987 `ext-value`: every byte outside
/// `attr-char` as `%XX`.
fn rfc5987(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn download(
    state: web::Data<AppState>,
    user: MediaUser,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<impl Responder, actix_web::Error> {
    let id_str = path.into_inner();
    // V9 — the request carries an ID, never a path. The path comes out of the
    // store, so there is no traversal to block: nothing user-supplied reaches
    // the filesystem.
    let id = pharos_jellyfin_api::dto::parse_item_id(&id_str)
        .ok_or_else(|| error::ErrorNotFound("unknown item"))?;
    crate::api::jellyfin::require_item_access(&state, &user.0, id, "download").await?;
    let item = state.stores.get(id).await.map_err(|e| match e {
        pharos_core::DomainError::NotFound(_) => error::ErrorNotFound("unknown item"),
        // Expose the cause: a store failure here is not a missing item, and
        // reporting it as 404 would send a reader hunting for the wrong thing.
        other => error::ErrorInternalServerError(other.to_string()),
    })?;
    // V1391 — `mediaSourceId` names a version of a book (another format), as
    // it names an edition on the video routes; the item's own file otherwise.
    let requested = media_source::requested_id(req.query_string());
    let item = media_source::select(media_source::Route::Download, item, requested.as_deref());
    // V1608 — judged again on the row loaded: a move committed after the
    // check above is refused, not served whole on the earlier verdict.
    crate::services::access::check_loaded(&state, &user.0, &item, "download")
        .await
        .map_err(crate::api::jellyfin::access_error)?;
    serve_item_file(&state, &req, &item).await
}

/// The file `item` is served from: a converted Kindle book's cached EPUB,
/// else the item's own file. Shared by the download and the opening preview
/// so both read the same bytes.
pub(crate) async fn served_path(
    state: &AppState,
    item: &pharos_core::MediaItem,
) -> std::path::PathBuf {
    let id = item.id;
    // 005-kindle-conversion — a Kindle book was stored as `Epub` because it
    // converts, so this route must hand over the EPUB and not the `.azw3` the
    // item still points at. Converting here rather than at scan keeps the
    // read-only media share untouched and makes the cache self-healing.
    //
    // A failure falls back to the ORIGINAL file rather than erroring: the
    // 004-books behaviour (an unopenable but downloadable book) is strictly
    // better than a 500, and the cause is already on the counter and in the
    // log by the time this returns.
    match (&state.books, &item.book) {
        (Some(cache), Some(book))
            if pharos_scanner::book::kindle::is_converted_kindle(&item.path, book.format) =>
        {
            match cache
                .get_or_convert(id, item.edition.as_deref(), &item.path)
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(
                        media.id = id,
                        path = %item.path.display(),
                        error = %e,
                        "download: kindle conversion unavailable; serving the original file"
                    );
                    item.path.clone()
                }
            }
        }
        _ => item.path.clone(),
    }
}

/// `item`'s bytes as a streamed `NamedFile` response, a converted Kindle
/// book as its EPUB, with the `Content-Type` and `Content-Disposition` of
/// what is sent. The caller has already checked the requester may reach it.
/// Shared by this route and the OPDS acquisition link (045).
pub(crate) async fn serve_item_file(
    state: &AppState,
    req: &HttpRequest,
    item: &pharos_core::MediaItem,
) -> Result<HttpResponse, actix_web::Error> {
    let serve_path = served_path(state, item).await;
    let as_pages = crate::book_pages::PagesRequest::from_query(req.query_string()).is_some();
    let format = crate::reader_open::ReaderFormat::of(&serve_path, as_pages);
    let served = serve_book_file(state, req, item, serve_path).await;
    // V1586 — a book's file going to a reader is counted either way, with
    // the reason when it did not go.
    if item.book.is_some() {
        use crate::reader_open::{record, ReaderOutcome};
        match &served {
            Ok(_) => record(item.id, format, ReaderOutcome::Served, "sent"),
            Err(Refusal::Pages(e)) => {
                use crate::book_pages::PagesError as E;
                let outcome = match e {
                    E::Unsupported(_) => ReaderOutcome::Unsupported,
                    E::TooLarge { .. } | E::TooManyPages { .. } => ReaderOutcome::TooLarge,
                    _ => ReaderOutcome::Failed,
                };
                record(item.id, format, outcome, &e.to_string());
            }
            Err(Refusal::Unreadable(e)) => {
                record(
                    item.id,
                    format,
                    ReaderOutcome::Failed,
                    &format!("source unreadable: {e}"),
                );
            }
        }
    }
    served.map_err(Refusal::into_error)
}

/// Why a book's file was not sent.
enum Refusal {
    Pages(crate::book_pages::PagesError),
    Unreadable(std::io::Error),
}

impl Refusal {
    fn into_error(self) -> actix_web::Error {
        match self {
            Refusal::Pages(e) => pages_refusal(&e),
            Refusal::Unreadable(_) => error::ErrorNotFound("source unreadable"),
        }
    }
}

async fn serve_book_file(
    state: &AppState,
    req: &HttpRequest,
    item: &pharos_core::MediaItem,
    serve_path: std::path::PathBuf,
) -> Result<HttpResponse, Refusal> {
    let id = item.id;

    // B1451 — `maxWidth` / `maxHeight` on an EPUB ask for a copy whose
    // pictures fit that box (a Kobo takes at most 32 MB and 2 MB a picture).
    // The original stays untouched; any failure serves it.
    // V1460 — `pages=pictures` on a PDF asks for its pages drawn as a CBZ,
    // for a reader with no PDF engine. Unlike a slim copy there is no
    // fallback: the PDF is the one file such a client cannot open.
    // V1586 — a comic asked for that way comes back the same, its pages
    // fitted to the box (spec 051 FR-501); a CBR is refused with the reason.
    let pages = crate::book_pages::PagesRequest::from_query(req.query_string())
        .filter(|_| crate::book_pages::draws_pages(&serve_path));
    if let Some(request) = pages {
        let drawn = crate::book_pages::get_or_draw(
            state.books.as_ref(),
            id,
            item.edition.as_deref(),
            &serve_path,
            request,
        )
        .await;
        return match drawn {
            Ok(copy) => send_file(req, item, &copy).await,
            Err(e) => Err(Refusal::Pages(e)),
        };
    }

    let serve_path = match crate::book_slim::SlimBox::from_query(req.query_string()) {
        Some(bx) if content_type_for(&serve_path) == "application/epub+zip" => {
            crate::book_slim::get_or_slim(
                state.books.as_ref(),
                id,
                item.edition.as_deref(),
                &serve_path,
                bx,
            )
            .await
        }
        _ => serve_path,
    };
    send_file(req, item, &serve_path).await
}

/// The answer to a page-picture request that could not be met. The reason
/// is the error's own words, which name no path.
fn pages_refusal(e: &crate::book_pages::PagesError) -> actix_web::Error {
    use crate::book_pages::PagesError as E;
    let reason = match e {
        E::Read { .. } | E::Write { .. } | E::Task(_) => {
            "the server could not draw this book's pages".to_owned()
        }
        other => other.to_string(),
    };
    match e {
        E::Busy | E::NoCache | E::Changed => error::ErrorServiceUnavailable(reason),
        E::Read { .. } | E::Write { .. } | E::Task(_) => error::ErrorInternalServerError(reason),
        _ => error::ErrorUnprocessableEntity(reason),
    }
}

/// `serve_path` streamed as `item`'s download.
async fn send_file(
    req: &HttpRequest,
    item: &pharos_core::MediaItem,
    serve_path: &std::path::Path,
) -> Result<HttpResponse, Refusal> {
    let id = item.id;
    let file = open_named_file(serve_path).await.map_err(|e| {
        // Carry the offending path AND the underlying io error — "not found"
        // alone cannot distinguish a deleted file from a dead NFS mount, which
        // is exactly the distinction the mergerfs outage turned on.
        tracing::warn!(
            media.id = id,
            path = %serve_path.display(),
            error = %e,
            "download: source unreadable"
        );
        Refusal::Unreadable(e)
    })?;

    let mut resp = file
        .use_etag(true)
        .use_last_modified(true)
        .into_response(req);

    // Both derived from what is actually being SENT, not from the item's
    // stored path: a converted book must arrive as `application/epub+zip`,
    // because a browser handed `application/vnd.amazon.ebook` on a same-origin
    // fetch may offer a download dialog instead of letting the reader have it.
    let ct = content_type_for(serve_path);
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, header::HeaderValue::from_static(ct));
    if let Ok(v) = header::HeaderValue::from_str(&disposition_for(&item.path, serve_path)) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn an_ascii_name_is_sent_as_before() {
        assert_eq!(
            disposition_for(Path::new("/m/Book A.epub"), Path::new("/m/Book A.epub")),
            "attachment; filename=\"Book A.epub\""
        );
        assert_eq!(
            disposition_for(
                Path::new("/m/Say \"Hi\".pdf"),
                Path::new("/m/Say \"Hi\".pdf")
            ),
            "attachment; filename=\"Say Hi.pdf\""
        );
    }

    /// B1425. Disarm check: with the old body, the first assertion sees raw
    /// UTF-8 and the second a header value that does not parse.
    #[test]
    fn any_name_gives_a_valid_header_that_keeps_the_real_name() {
        let d = disposition_for(Path::new("/m/Élan vital.azw3"), Path::new("/c/42.epub"));
        assert_eq!(
            d,
            "attachment; filename=\"_lan vital.epub\"; filename*=UTF-8''%C3%89lan%20vital.epub"
        );
        assert!(d.is_ascii());
        let d = disposition_for(Path::new("/m/Bad\nName.pdf"), Path::new("/m/Bad\nName.pdf"));
        assert!(
            actix_web::http::header::HeaderValue::from_str(&d).is_ok(),
            "{d}"
        );
        assert_eq!(d, "attachment; filename=\"BadName.pdf\"");
    }
}
