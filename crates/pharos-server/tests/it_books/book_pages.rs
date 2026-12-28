#![allow(clippy::unwrap_used, clippy::expect_used)]
//! V1460 / ADR-0144 — `GET /Items/{id}/Download?pages=pictures` on a PDF
//! serves its pages drawn as pictures in a CBZ, fitted to `maxWidth` and
//! `maxHeight`, for a reader with no PDF engine. A request without it, and
//! any other format, is served as before.
//!
//! The PDF is built here from drawing operators; no real title or file is used.

use std::io::{Cursor, Read};

use actix_web::{http::StatusCode, test, web, App};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use pharos_core::{
    BookFormat, BookMeta, MediaItem, MediaKind, MediaProbe, MediaStore, SecretString, TokenStore,
    UserId, UserPolicy, UserRecord, UserStore,
};
use pharos_server::{
    api::jellyfin,
    auth::BuiltinAuth,
    book_convert::ConvertedBookCache,
    middleware::LowercasePath,
    state::{AppState, Stores},
};
use tempfile::TempDir;
use zip::ZipArchive;

/// A PDF of `pages` US-letter pages, each with a black square.
fn pdf(pages: usize) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    let mut object = |out: &mut Vec<u8>, body: String| {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", offsets.len()).as_bytes());
    };
    object(&mut out, "<< /Type /Catalog /Pages 2 0 R >>".to_owned());
    let kids: String = (0..pages)
        .map(|i| format!("{} 0 R", 3 + 2 * i))
        .collect::<Vec<_>>()
        .join(" ");
    object(
        &mut out,
        format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>"),
    );
    for i in 0..pages {
        object(
            &mut out,
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {} 0 R >>",
                4 + 2 * i
            ),
        );
        let content = "0 0 0 rg 72 72 200 200 re f";
        object(
            &mut out,
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        );
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes(),
    );
    for at in &offsets {
        out.extend_from_slice(format!("{at:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len() + 1
        )
        .as_bytes(),
    );
    out
}

struct Fixture {
    state: web::Data<AppState>,
    token: String,
    original: Vec<u8>,
    _dir: TempDir,
}

async fn seed(book: Vec<u8>, name: &str, format: BookFormat, with_cache: bool) -> Fixture {
    let dir = TempDir::new().unwrap();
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
    let path = dir.path().join(name);
    std::fs::write(&path, &book).unwrap();
    stores
        .put(MediaItem {
            locked: Default::default(),
            id: 42,
            path,
            title: "Synthetic".into(),
            kind: MediaKind::Book,
            book: Some(BookMeta {
                format,
                ..Default::default()
            }),
            probe: MediaProbe::default(),
            series: None,
            created_at: Some(1_700_000_000),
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
    let mut state = AppState::new(stores, "srv".into());
    if with_cache {
        state = state.with_book_cache(ConvertedBookCache::new(dir.path().join("books")));
    }
    Fixture {
        state: web::Data::new(state),
        token: token.0.expose().to_string(),
        original: book,
        _dir: dir,
    }
}

macro_rules! app {
    ($state:expr) => {
        test::init_service(
            App::new()
                .app_data($state.clone())
                .wrap(LowercasePath)
                .configure(jellyfin::configure),
        )
        .await
    };
}

macro_rules! download {
    ($app:expr, $token:expr, $params:expr) => {{
        let resp = test::call_service(
            &$app,
            test::TestRequest::get()
                .uri(&format!("/Items/42/Download?api_key={}{}", $token, $params))
                .to_request(),
        )
        .await;
        let status = resp.status();
        let kind = resp
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        (status, kind, test::read_body(resp).await.to_vec())
    }};
}

fn pages_count(snapshotter: &pharos_test_metrics::CumulativeSnapshotter, outcome: &str) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(k, ..)| {
            k.key().name() == "pharos_book_pages_total"
                && k.key()
                    .labels()
                    .any(|l| l.key() == "outcome" && l.value() == outcome)
        })
        .map(|(.., v)| match v {
            DebugValue::Counter(n) => n,
            other => panic!("{other:?}"),
        })
        .sum()
}

const ASK: &str = "&pages=pictures&maxWidth=600&maxHeight=800";

/// Disarm check: drop the `pages` branch in `serve_item_file` and the PDF
/// itself comes back, failing the zip assertion.
#[actix_web::test]
async fn a_pdf_asked_for_as_pictures_is_a_cbz_of_its_pages_in_the_box() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let f = seed(pdf(3), "Synthetic.pdf", BookFormat::Pdf, true).await;
    let app = app!(f.state);

    let (status, kind, body) = download!(app, f.token, ASK);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(kind, "application/vnd.comicbook+zip");
    let mut zip = ZipArchive::new(Cursor::new(body.clone())).unwrap();
    let names: Vec<String> = (0..zip.len())
        .map(|i| zip.by_index_raw(i).unwrap().name().unwrap().into_owned())
        .collect();
    assert_eq!(names, ["page-0001.png", "page-0002.png", "page-0003.png"]);
    let mut page = Vec::new();
    zip.by_index(0).unwrap().read_to_end(&mut page).unwrap();
    let page = image::load_from_memory(&page).unwrap();
    assert!(page.width() <= 600 && page.height() <= 800);
    assert_eq!(pages_count(&snapshotter, "drawn"), 1);

    let (_, _, again) = download!(app, f.token, ASK);
    assert_eq!(again, body, "the same copy");
    assert_eq!(pages_count(&snapshotter, "drawn"), 1, "drawn once");
    assert_eq!(pages_count(&snapshotter, "cache_hit"), 1);
}

/// The reader fetches in pieces; each is a range of the one copy.
#[actix_web::test]
async fn a_piece_of_the_pictures_is_a_range_of_the_same_copy() {
    let f = seed(pdf(2), "Synthetic.pdf", BookFormat::Pdf, true).await;
    let app = app!(f.state);
    let (_, _, whole) = download!(app, f.token, ASK);
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri(&format!("/Items/42/Download?api_key={}{ASK}", f.token))
            .insert_header(("Range", "bytes=10-"))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    let piece = test::read_body(resp).await.to_vec();
    assert_eq!(piece, whole[10..]);
}

#[actix_web::test]
async fn a_plain_download_of_a_pdf_is_the_pdf() {
    let f = seed(pdf(1), "Synthetic.pdf", BookFormat::Pdf, true).await;
    let app = app!(f.state);
    let (status, kind, body) = download!(app, f.token, "&maxWidth=600&maxHeight=800");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(kind, "application/pdf");
    assert_eq!(body, f.original);
}

#[actix_web::test]
async fn a_pdf_that_does_not_open_is_refused_with_the_reason_and_counted() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let f = seed(
        b"not a pdf".to_vec(),
        "Synthetic.pdf",
        BookFormat::Pdf,
        true,
    )
    .await;
    let app = app!(f.state);
    let (status, _, body) = download!(app, f.token, ASK);
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("open the PDF"), "{body}");
    assert!(!body.contains("Synthetic"), "no path in the answer: {body}");
    assert_eq!(pages_count(&snapshotter, "failed"), 1);
}

#[actix_web::test]
async fn with_no_book_cache_pictures_are_unavailable() {
    let f = seed(pdf(1), "Synthetic.pdf", BookFormat::Pdf, false).await;
    let app = app!(f.state);
    let (status, _, _) = download!(app, f.token, ASK);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

fn reader_count(
    snapshotter: &pharos_test_metrics::CumulativeSnapshotter,
    format: &str,
    outcome: &str,
) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(k, ..)| {
            k.key().name() == "pharos_reader_open_total"
                && k.key()
                    .labels()
                    .any(|l| l.key() == "format" && l.value() == format)
                && k.key()
                    .labels()
                    .any(|l| l.key() == "outcome" && l.value() == outcome)
        })
        .map(|(.., v)| match v {
            DebugValue::Counter(n) => n,
            other => panic!("{other:?}"),
        })
        .sum()
}

/// V1586 — every book file sent to a reader, and every one refused, lands
/// on `pharos_reader_open_total{format,outcome}`. Disarm check: drop the
/// `record` calls in `serve_item_file` and every count here is 0.
#[actix_web::test]
async fn each_book_file_sent_or_refused_is_counted_by_format_and_outcome() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed(pdf(1), "Synthetic.pdf", BookFormat::Pdf, true).await;
    let app = app!(f.state);
    let (status, ..) = download!(app, f.token, "");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reader_count(&snapshotter, "pdf", "served"), 1);
    let (status, ..) = download!(app, f.token, ASK);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reader_count(&snapshotter, "pdf_pages", "served"), 1);

    let broken = seed(
        b"not a pdf".to_vec(),
        "Synthetic.pdf",
        BookFormat::Pdf,
        true,
    )
    .await;
    let app = app!(broken.state);
    let (status, ..) = download!(app, broken.token, ASK);
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reader_count(&snapshotter, "pdf_pages", "failed"), 1);
}

/// A synthetic page picture: `w` x `h`, grey or coloured, as PNG.
fn picture(w: u32, h: u32, colour: bool) -> Vec<u8> {
    let img = image::RgbImage::from_fn(w, h, |x, _| {
        if colour {
            image::Rgb([200, 30, (x % 255) as u8])
        } else {
            image::Rgb([90, 90, 90])
        }
    });
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

fn cbz(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    let mut zw = zip::ZipWriter::new(&mut out);
    for (name, bytes) in entries {
        zw.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut zw, bytes).unwrap();
    }
    zw.finish().unwrap();
    out.into_inner()
}

fn names_and_pages(body: &[u8]) -> Vec<(String, image::DynamicImage)> {
    let mut zip = ZipArchive::new(Cursor::new(body.to_vec())).unwrap();
    let mut names: Vec<String> = (0..zip.len())
        .map(|i| zip.by_index_raw(i).unwrap().name().unwrap().into_owned())
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|n| {
            let mut bytes = Vec::new();
            zip.by_name(&n).unwrap().read_to_end(&mut bytes).unwrap();
            let page = image::load_from_memory(&bytes).unwrap();
            (n, page)
        })
        .collect()
}

/// V1586 — a comic asked for as pictures comes back as a CBZ of its pages
/// in reading order (natural order, not archive order), each fitted to the
/// box, junk entries left out, and counted. Disarm check: keep the PDF-only
/// filter in `serve_item_file` and the comic itself comes back, unfitted.
#[actix_web::test]
async fn a_comic_asked_for_as_pictures_is_its_pages_in_order_in_the_box() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let comic = cbz(&[
        ("p10.png", picture(1200, 1600, true)),
        ("p2.png", picture(300, 400, false)),
        ("ComicInfo.xml", b"<ComicInfo/>".to_vec()),
        ("p1.png", picture(1200, 1600, false)),
    ]);
    let f = seed(comic, "Synthetic.cbz", BookFormat::Comic, true).await;
    let app = app!(f.state);
    let (status, kind, body) = download!(app, f.token, ASK);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(kind, "application/vnd.comicbook+zip");
    let pages = names_and_pages(&body);
    let names: Vec<&str> = pages.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["page-0001.png", "page-0002.png", "page-0003.jpg"]);
    for (name, page) in &pages {
        assert!(page.width() <= 600 && page.height() <= 800, "{name} fits");
    }
    // A small page is never drawn larger, and goes in as it was.
    assert_eq!((pages[1].1.width(), pages[1].1.height()), (300, 400));
    assert_eq!(pages_count(&snapshotter, "drawn"), 1);
    assert_eq!(reader_count(&snapshotter, "cbz", "served"), 1);

    let (status, kind, body) = download!(app, f.token, "");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(kind, "application/vnd.comicbook+zip");
    assert_eq!(body, f.original, "a plain download is the comic itself");
}

/// A page that cannot be decoded is drawn blank so the page numbers hold.
#[actix_web::test]
async fn a_broken_comic_page_is_drawn_blank_and_the_rest_are_served() {
    let comic = cbz(&[
        ("1.png", picture(100, 150, false)),
        ("2.jpg", b"not a picture".to_vec()),
    ]);
    let f = seed(comic, "Synthetic.cbz", BookFormat::Comic, true).await;
    let app = app!(f.state);
    let (status, _, body) = download!(app, f.token, ASK);
    assert_eq!(status, StatusCode::OK);
    let pages = names_and_pages(&body);
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[1].0, "page-0002.png");
}

/// V1586 — a CBR cannot be drawn (no RAR reader, R7): refused with the
/// reason, and counted as unsupported on both counters.
#[actix_web::test]
async fn a_cbr_asked_for_as_pictures_is_refused_with_the_reason() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let f = seed(
        b"Rar!\x1a\x07\x00".to_vec(),
        "Synthetic.cbr",
        BookFormat::Comic,
        true,
    )
    .await;
    let app = app!(f.state);
    let (status, _, body) = download!(app, f.token, ASK);
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("CBR"), "{body}");
    assert!(!body.contains("Synthetic"), "no path in the answer: {body}");
    assert_eq!(pages_count(&snapshotter, "unsupported"), 1);
    assert_eq!(reader_count(&snapshotter, "cbr", "unsupported"), 1);
}
