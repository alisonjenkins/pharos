//! Spec 051 FR-905, FR-504 (V1589): the REST surface the Kobo uses for a
//! user's bookmarks, highlights and notes,
//! `/Users/{userId}/Items/{itemId}/Annotations`. It goes through the same
//! service as the `UserData` methods (`annotations.rs` beside this), so the
//! same owner scope, limits, counter and log line hold; these tests drive it
//! the way the Kobo does (an `X-Emby-Authorization` header, JSON bodies, and
//! `POST .../Delete` because the Kobo runtime cannot send DELETE). Kept in
//! this group for the shared seed and the thread-local telemetry capture.
//!
//! Disarm check: with `surface = surface.label()` dropped from
//! `services::annotations::record`, `every_rest_call_is_counted_and_logged`
//! fails on the `surface="rest"` line; with the item check (`held_on`)
//! skipped in `remove`, `only_the_owner_on_its_item_changes_an_annotation`
//! fails on the remove through another item's path.

use actix_web::{http::StatusCode, test, App};
use pharos_core::{AnnotationKind as CoreKind, AnnotationStore as _, NewAnnotation};
use pharos_server::{api::jellyfin, middleware::LowercasePath};
use serde_json::{json, Value};

use crate::annotations::{seed, BOOK, TRACK};
use crate::telemetry::{counter, subscriber, Captured};

fn header(token: &str) -> (&'static str, String) {
    (
        "X-Emby-Authorization",
        format!(
            "MediaBrowser Client=\"Pharos Kobo\", Device=\"Kobo\", DeviceId=\"k\", Version=\"1\", Token=\"{token}\""
        ),
    )
}

macro_rules! app {
    ($fx:expr) => {
        test::init_service(
            App::new()
                .app_data($fx.state.clone())
                .wrap(LowercasePath)
                .configure(jellyfin::configure),
        )
        .await
    };
}

/// A request's status and JSON body (`Null` when there is none).
macro_rules! call {
    ($app:expr, $req:expr $(,)?) => {{
        let res = test::call_service($app, $req.to_request()).await;
        let status = res.status();
        let body = test::read_body(res).await;
        (
            status,
            serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
        )
    }};
}

fn base(uid: pharos_core::UserId, item: u64) -> String {
    format!("/Users/{}/Items/{item}/Annotations", uid.0.simple())
}

fn get(path: &str, token: &str) -> test::TestRequest {
    test::TestRequest::get()
        .uri(path)
        .insert_header(header(token))
}

fn post(path: &str, token: &str, body: &Value) -> test::TestRequest {
    test::TestRequest::post()
        .uri(path)
        .insert_header(header(token))
        .set_json(body)
}

/// V1589: only the owner lists, edits or removes theirs, and only through
/// the item the annotation is on; another user (an admin here) sees none,
/// and a path naming another user is refused before anything is read.
#[actix_web::test]
async fn only_the_owner_on_its_item_changes_an_annotation() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let app = app!(fx);
    let (u, a) = (&fx.user_token, &fx.admin_token);
    let mine = base(fx.user_id, BOOK);

    let (status, mark) = call!(
        &app,
        post(
            &mine,
            u,
            &json!({"Kind": "Bookmark", "Locator": "kobo:b:12"})
        ),
    );
    assert_eq!(status, StatusCode::OK, "{mark}");
    assert_eq!(mark["Kind"], "Bookmark");
    assert_eq!(mark["Locator"], "kobo:b:12");
    assert_eq!(mark["ItemId"], format!("{BOOK:032x}"), "the wire id");
    let (_, note) = call!(
        &app,
        post(
            &mine,
            u,
            &json!({"Kind": "Highlight", "Locator": "kobo:r:3.0", "EndLocator": "kobo:r:3.40",
                    "Note": "first"}),
        ),
    );
    let (status, heard) = call!(
        &app,
        post(
            &base(fx.user_id, TRACK),
            u,
            &json!({"Kind": "Bookmark", "PositionMs": 61500}),
        ),
    );
    assert_eq!(status, StatusCode::OK, "{heard}");
    assert_eq!(heard["PositionMs"], 61500);

    let (status, listed) = call!(&app, get(&mine, u));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["TotalRecordCount"], 2);
    assert_eq!(listed["Items"][0]["Id"], mark["Id"]);
    assert_eq!(listed["Items"][1]["Note"], "first");

    // The admin, on their own path, holds none of them.
    let theirs = base(fx.admin_id, BOOK);
    let (_, none) = call!(&app, get(&theirs, a));
    assert_eq!(none["TotalRecordCount"], 0);
    let id = |v: &Value| v["Id"].as_u64().unwrap();
    let (status, _) = call!(
        &app,
        post(
            &format!("{theirs}/{}", id(&note)),
            a,
            &json!({"Note": "taken"})
        ),
    );
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call!(
        &app,
        post(&format!("{theirs}/{}/Delete", id(&mark)), a, &json!({})),
    );
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A path naming the owner, with the admin's token, is refused.
    let (status, _) = call!(&app, get(&mine, a));
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The owner's own annotation, through another item's path, is not found.
    let on_track = base(fx.user_id, TRACK);
    let (status, _) = call!(
        &app,
        post(&format!("{on_track}/{}/Delete", id(&mark)), u, &json!({})),
    );
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, still) = call!(&app, get(&mine, u));
    assert_eq!(still["TotalRecordCount"], 2, "nothing changed: {still}");

    let (status, edited) = call!(
        &app,
        post(
            &format!("{mine}/{}", id(&note)),
            u,
            &json!({"Note": "second"})
        ),
    );
    assert_eq!(
        (status, edited["Note"].clone()),
        (StatusCode::OK, json!("second"))
    );
    let (status, _) = call!(
        &app,
        post(&format!("{mine}/{}/Delete", id(&mark)), u, &json!({})),
    );
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call!(
        &app,
        test::TestRequest::delete()
            .uri(&format!("{mine}/{}", id(&note)))
            .insert_header(header(u)),
    );
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call!(
        &app,
        post(&format!("{mine}/{}/Delete", id(&mark)), u, &json!({})),
    );
    assert_eq!(status, StatusCode::NOT_FOUND, "removed already");
    let (_, empty) = call!(&app, get(&mine, u));
    assert_eq!(empty["TotalRecordCount"], 0);
}

/// The list reads a bounded page at a time (`StartIndex`, `Limit`, either
/// case), oldest first, with `TotalRecordCount` counting the whole list, so
/// the Kobo, whose fetches are capped at 4 MiB, never asks for all 2000 at
/// once. Left out, the whole list comes.
/// V1589: a note edit that names the annotation's `UpdatedAtMs` is written
/// only while that is still its time; one made against an older listing is
/// answered 409 (never 403, the Kobo's signed-out) and changes nothing.
/// Disarm check: with the store's time check dropped the stale edit lands.
#[actix_web::test]
async fn a_stale_note_edit_is_a_conflict_and_changes_nothing() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let app = app!(fx);
    let u = &fx.user_token;
    let mine = base(fx.user_id, BOOK);
    let (_, first) = call!(
        &app,
        post(
            &mine,
            u,
            &json!({"Kind": "Highlight", "Locator": "kobo:r:3.0", "EndLocator": "kobo:r:3.40",
                    "Note": "first"}),
        ),
    );
    let at = |v: &Value| v["UpdatedAtMs"].as_i64().unwrap();
    let path = format!("{mine}/{}", first["Id"].as_u64().unwrap());
    // Another reader edits it, with no time named.
    let (status, other) = call!(&app, post(&path, u, &json!({"Note": "other"})));
    assert_eq!(status, StatusCode::OK, "{other}");
    assert!(at(&other) > at(&first), "the time did not move");
    let (status, _) = call!(
        &app,
        post(
            &path,
            u,
            &json!({"Note": "retry", "IfUpdatedAtMs": at(&first)})
        ),
    );
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, listed) = call!(&app, get(&mine, u));
    assert_eq!(listed["Items"][0]["Note"], "other", "a stale edit landed");
    let (status, written) = call!(
        &app,
        post(
            &path,
            u,
            &json!({"Note": "retry", "IfUpdatedAtMs": at(&other)})
        ),
    );
    assert_eq!(status, StatusCode::OK, "{written}");
    assert_eq!(written["Note"], "retry");
}

#[actix_web::test]
async fn the_list_reads_a_bounded_page_at_a_time() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let app = app!(fx);
    let u = &fx.user_token;
    let mine = base(fx.user_id, BOOK);
    let mut ids = Vec::new();
    for block in 1..=3 {
        let (status, mark) = call!(
            &app,
            post(
                &mine,
                u,
                &json!({"Kind": "Bookmark", "Locator": format!("kobo:b:{block}")})
            ),
        );
        assert_eq!(status, StatusCode::OK, "{mark}");
        ids.push(mark["Id"].clone());
    }
    let (status, page) = call!(&app, get(&format!("{mine}?StartIndex=1&Limit=1"), u));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["TotalRecordCount"], 3, "{page}");
    assert_eq!(page["StartIndex"], 1);
    assert_eq!(page["Items"].as_array().map(Vec::len), Some(1));
    assert_eq!(page["Items"][0]["Id"], ids[1]);
    let (_, last) = call!(&app, get(&format!("{mine}?startIndex=2&limit=50"), u));
    assert_eq!(last["Items"].as_array().map(Vec::len), Some(1), "{last}");
    assert_eq!(last["Items"][0]["Id"], ids[2]);
    let (_, past) = call!(&app, get(&format!("{mine}?StartIndex=9&Limit=5"), u));
    assert_eq!(past["Items"], json!([]));
    assert_eq!(past["TotalRecordCount"], 3);
    let (_, whole) = call!(&app, get(&mine, u));
    assert_eq!(whole["Items"].as_array().map(Vec::len), Some(3));
    // A key sent all in one case pages too.
    for q in ["startindex=2&limit=50", "STARTINDEX=2&LIMIT=50"] {
        let (_, lower) = call!(&app, get(&format!("{mine}?{q}"), u));
        assert_eq!(lower["StartIndex"], 2, "{q}: {lower}");
        assert_eq!(lower["Items"][0]["Id"], ids[2], "{q}: {lower}");
    }

    // Every page carries the list's revision; one taken out and one put in
    // between pages keep the count but change it.
    let revision = |page: &Value| page["Revision"].as_str().map(str::to_owned);
    assert!(revision(&page).is_some(), "{page}");
    assert_eq!(revision(&page), revision(&last));
    assert_eq!(revision(&page), revision(&whole));
    let (status, _) = call!(
        &app,
        post(&format!("{mine}/{}/Delete", ids[0]), u, &json!({}))
    );
    assert!(status.is_success(), "{status}");
    let (status, _) = call!(
        &app,
        post(
            &mine,
            u,
            &json!({"Kind": "Bookmark", "Locator": "kobo:b:4"})
        )
    );
    assert_eq!(status, StatusCode::OK);
    let (_, after) = call!(&app, get(&format!("{mine}?StartIndex=1&Limit=1"), u));
    assert_eq!(after["TotalRecordCount"], 3, "{after}");
    assert_ne!(revision(&after), revision(&page), "{after}");
}

/// The REST refusals are the service's: the field or the limit with the
/// value sent, 400 and never 403, and nothing refused is stored.
#[actix_web::test]
async fn rest_refusals_name_the_value_and_store_nothing() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    for i in 0..1999 {
        let new = NewAnnotation {
            kind: CoreKind::Bookmark,
            locator: format!("kobo:b:{i}"),
            position_ms: None,
            end_locator: None,
            quote: None,
            note: None,
        };
        fx.state
            .stores
            .add_annotation(fx.user_id, BOOK, new, 1, 5000)
            .await
            .unwrap();
    }
    let app = app!(fx);
    let u = &fx.user_token;
    let mine = base(fx.user_id, BOOK);
    let refused = |body: &Value| -> String {
        match body["Error"].as_str() {
            Some("invalid") => format!("invalid: {}", body["Field"].as_str().unwrap()),
            Some("limit") => format!(
                "limit: {} {}/{}",
                body["Name"].as_str().unwrap(),
                body["Value"],
                body["Max"]
            ),
            _ => format!("{body}"),
        }
    };
    let long = |n| "x".repeat(n);
    for (body, want) in [
        (
            json!({"Kind": "Bookmark", "Locator": long(1025)}),
            "limit: locator_bytes 1025/1024",
        ),
        (
            json!({"Kind": "Highlight", "Locator": "s", "EndLocator": "e", "Note": long(4097)}),
            "limit: note_bytes 4097/4096",
        ),
        (
            json!({"Kind": "Bookmark", "Locator": ""}),
            "invalid: locator",
        ),
        (
            json!({"Kind": "Highlight", "Locator": "s"}),
            "invalid: endLocator",
        ),
        (
            json!({"Kind": "Bookmark", "PositionMs": 5}),
            "invalid: place",
        ),
        (json!({"Kind": "Scribble", "Locator": "s"}), "invalid: kind"),
        (json!({"Kind": "Bookmark"}), "invalid: place"),
        (json!("not an object"), "invalid: body"),
    ] {
        let (status, answer) = call!(&app, post(&mine, u, &body));
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {answer}");
        assert_eq!(refused(&answer), want, "{body}");
    }
    let (status, answer) = call!(
        &app,
        post(
            &base(fx.user_id, fx.rich_item_id),
            u,
            &json!({"Kind": "Bookmark", "Locator": "s"}),
        ),
    );
    assert_eq!(
        (status, refused(&answer)),
        (StatusCode::BAD_REQUEST, "invalid: id".to_owned())
    );
    let (status, _) = call!(
        &app,
        post(
            &base(fx.user_id, 99_999),
            u,
            &json!({"Kind": "Bookmark", "Locator": "s"}),
        ),
    );
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, kept) = call!(
        &app,
        post(
            &mine,
            u,
            &json!({"Kind": "Bookmark", "Locator": "kobo:b:1999"})
        ),
    );
    assert_eq!(status, StatusCode::OK, "the 2000th fits");
    let (status, answer) = call!(
        &app,
        post(
            &mine,
            u,
            &json!({"Kind": "Bookmark", "Locator": "kobo:b:2000"})
        ),
    );
    assert_eq!(
        (status, refused(&answer)),
        (
            StatusCode::BAD_REQUEST,
            "limit: annotations_per_item 2000/2000".to_owned()
        )
    );
    let (status, answer) = call!(
        &app,
        post(
            &format!("{mine}/{}", kept["Id"]),
            u,
            &json!({"Note": long(4097)}),
        ),
    );
    assert_eq!(
        (status, refused(&answer)),
        (
            StatusCode::BAD_REQUEST,
            "limit: note_bytes 4097/4096".to_owned()
        )
    );
    let (_, listed) = call!(&app, get(&mine, u));
    assert_eq!(listed["TotalRecordCount"], 2000);
}

/// ODD: a REST call counts once in `pharos_annotation_total` under the same
/// labels as an RPC one, and its `annotation:` line says `surface="rest"`.
#[actix_web::test]
async fn every_rest_call_is_counted_and_logged() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let app = app!(fx);
    let (u, a) = (&fx.user_token, &fx.admin_token);
    let mine = base(fx.user_id, BOOK);
    let (_, mark) = call!(
        &app,
        post(
            &mine,
            u,
            &json!({"Kind": "Bookmark", "Locator": "kobo:b:1"})
        ),
    );
    call!(
        &app,
        post(
            &mine,
            u,
            &json!({"Kind": "Note", "Locator": "kobo:r:1.0", "EndLocator": "kobo:r:1.5"})
        ),
    );
    call!(&app, get(&mine, u));
    call!(&app, get(&base(fx.user_id, 99_999), u));
    call!(
        &app,
        post(
            &format!("{mine}/{}", mark["Id"]),
            u,
            &json!({"Note": "words"})
        ),
    );
    call!(
        &app,
        post(
            &format!("{}/{}/Delete", base(fx.admin_id, BOOK), mark["Id"]),
            a,
            &json!({}),
        ),
    );
    call!(
        &app,
        post(&format!("{mine}/{}/Delete", mark["Id"]), u, &json!({})),
    );
    let count = |kind, action, outcome| {
        counter(
            &snapshotter,
            "pharos_annotation_total",
            &[("kind", kind), ("action", action), ("outcome", outcome)],
        )
    };
    assert_eq!(count("bookmark", "add", "ok"), 1);
    assert_eq!(count("note", "add", "refused"), 1);
    assert_eq!(count("none", "list", "ok"), 1);
    assert_eq!(count("none", "list", "not_found"), 1);
    assert_eq!(count("bookmark", "edit", "ok"), 1);
    assert_eq!(count("none", "remove", "not_found"), 1);
    assert_eq!(count("bookmark", "remove", "ok"), 1);
    let text = logs.text();
    let line = |needle: &str| {
        text.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle}:\n{text}"))
            .to_owned()
    };
    let refused = line("annotation: add refused");
    assert!(
        refused.contains(&fx.user_id.0.to_string())
            && refused.contains(&format!("media.id={BOOK}"))
            && refused.contains("surface=\"rest\"")
            && refused.contains("a note's text is empty"),
        "{refused}"
    );
    let gone = line("annotation: remove not_found");
    assert!(
        gone.contains("surface=\"rest\"") && gone.contains("not held by this user"),
        "{gone}"
    );
    assert!(line("annotation: add ok").contains("surface=\"rest\""));
}
