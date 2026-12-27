//! Spec 051 (FR-504, FR-505, FR-905; V1587): a user's bookmarks, highlights
//! and notes over `UserData`. Only the owner lists, edits or removes theirs;
//! sizes and the per-item count are capped with the value in the refusal; and
//! every call counts in `pharos_annotation_total{kind,action,outcome}` and
//! logs an `annotation:` line. Driven over an in-memory pipe on the test
//! thread so the thread-local recorder and subscriber see the handler.
//!
//! Disarm check: with the `metrics::counter!` in `services::annotations::record`
//! removed, `every_call_is_counted_and_logged` fails on its first count; with
//! the store's `user_id` scope dropped from its select and delete,
//! `only_the_owner_sees_or_changes_an_annotation` fails on the other user's
//! remove.

use pharos_api::pharos_capnp::{
    annotation, annotation_result, annotations_result, done, error, session, AnnotationKind,
};
use pharos_core::{
    AnnotationKind as CoreKind, AnnotationStore as _, BookFormat, BookMeta, LibraryKind,
    LibraryStore as _, MediaItem, MediaKind, MediaStore as _, NewAnnotation,
};

use crate::common::Fixture;
use crate::telemetry::{connect, counter, session_for, subscriber, Captured};

pub(crate) const BOOK: u64 = 7101;
pub(crate) const TRACK: u64 = 7102;

/// A Books library holding one EPUB and one audiobook track.
pub(crate) async fn seed(fx: &Fixture) {
    let stores = &fx.state.stores;
    stores
        .upsert_library("Reading", "/libBooks", LibraryKind::Books, &"e".repeat(32))
        .await
        .unwrap();
    stores
        .put(MediaItem {
            id: BOOK,
            path: "/libBooks/Synthetic Book.epub".into(),
            title: "Synthetic Book".into(),
            kind: MediaKind::Book,
            book: Some(BookMeta {
                format: BookFormat::Epub,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    stores
        .put(MediaItem {
            id: TRACK,
            path: "/libBooks/Synthetic Author/Synthetic Tale/01.mp3".into(),
            title: "Part 1".into(),
            kind: MediaKind::Audio,
            ..Default::default()
        })
        .await
        .unwrap();
    stores.backfill_library_ids().await.unwrap();
    fx.state.set_libraries(stores.libraries().await.unwrap());
}

/// What a call answered: an annotation's (id, kind, place, end, quote, note),
/// or its error.
#[derive(Debug, Clone, PartialEq)]
struct Got {
    id: u64,
    kind: AnnotationKind,
    place: String,
    end: String,
    quote: String,
    note: String,
}

fn read(a: annotation::Reader<'_>) -> Got {
    let text = |t: capnp::Result<capnp::text::Reader<'_>>| t.unwrap().to_str().unwrap().to_owned();
    let place = match a.get_place().which().unwrap() {
        annotation::place::Locator(l) => text(l),
        annotation::place::PositionMs(ms) => format!("{ms} ms"),
    };
    Got {
        id: a.get_id(),
        kind: a.get_kind().unwrap(),
        place,
        end: text(a.get_end_locator()),
        quote: text(a.get_quote()),
        note: text(a.get_note()),
    }
}

fn error_text(e: error::Reader<'_>) -> String {
    match e.get_kind().which().unwrap() {
        error::kind::Invalid(i) => format!(
            "invalid: {}",
            i.unwrap().get_field().unwrap().to_str().unwrap()
        ),
        error::kind::NotFound(what) => format!("not found: {}", what.unwrap().to_str().unwrap()),
        error::kind::Limit(l) => {
            let l = l.unwrap();
            format!(
                "limit: {} {}/{}",
                l.get_name().unwrap().to_str().unwrap(),
                l.get_value(),
                l.get_max()
            )
        }
        _ => "other".to_owned(),
    }
}

/// An annotation to add; empty strings are left unset.
#[derive(Clone, Copy)]
struct New<'a> {
    kind: AnnotationKind,
    locator: Option<&'a str>,
    position_ms: u64,
    end: &'a str,
    quote: &'a str,
    note: &'a str,
}

fn at(kind: AnnotationKind, locator: &str) -> New<'_> {
    New {
        kind,
        locator: Some(locator),
        position_ms: 0,
        end: "",
        quote: "",
        note: "",
    }
}

fn at_time(position_ms: u64) -> New<'static> {
    New {
        kind: AnnotationKind::Bookmark,
        locator: None,
        position_ms,
        end: "",
        quote: "",
        note: "",
    }
}

async fn add(session: &session::Client, real: Option<u64>, new: New<'_>) -> Result<Got, String> {
    let user_data = session.user_data_request().send().pipeline.get_user_data();
    let mut req = user_data.add_annotation_request();
    req.get().init_ctx();
    match real {
        Some(id) => req.get().init_id().set_real(id),
        None => req.get().init_id().set_synth(9),
    }
    let mut a = req.get().init_annotation();
    a.set_kind(new.kind);
    match new.locator {
        Some(l) => a.reborrow().init_place().set_locator(l),
        None => a.reborrow().init_place().set_position_ms(new.position_ms),
    }
    a.set_end_locator(new.end);
    a.set_quote(new.quote);
    a.set_note(new.note);
    let reply = req.send().promise.await.expect("addAnnotation");
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        annotation_result::Annotation(a) => Ok(read(a.unwrap())),
        annotation_result::Error(e) => Err(error_text(e.unwrap())),
    }
}

async fn list(session: &session::Client, id: u64) -> Result<Vec<Got>, String> {
    let user_data = session.user_data_request().send().pipeline.get_user_data();
    let mut req = user_data.annotations_request();
    req.get().init_ctx();
    req.get().init_id().set_real(id);
    let reply = req.send().promise.await.expect("annotations");
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        annotations_result::Annotations(l) => Ok(l.unwrap().iter().map(read).collect()),
        annotations_result::Error(e) => Err(error_text(e.unwrap())),
    }
}

async fn edit(session: &session::Client, id: u64, note: &str) -> Result<Got, String> {
    let user_data = session.user_data_request().send().pipeline.get_user_data();
    let mut req = user_data.edit_annotation_request();
    req.get().init_ctx();
    req.get().set_annotation_id(id);
    req.get().set_note(note);
    let reply = req.send().promise.await.expect("editAnnotation");
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        annotation_result::Annotation(a) => Ok(read(a.unwrap())),
        annotation_result::Error(e) => Err(error_text(e.unwrap())),
    }
}

async fn remove(session: &session::Client, id: u64) -> Result<(), String> {
    let user_data = session.user_data_request().send().pipeline.get_user_data();
    let mut req = user_data.remove_annotation_request();
    req.get().init_ctx();
    req.get().set_annotation_id(id);
    let reply = req.send().promise.await.expect("removeAnnotation");
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        done::Ok(()) => Ok(()),
        done::Error(e) => Err(error_text(e.unwrap())),
    }
}

/// V1587: a user's annotations are theirs alone. Another user (an admin
/// here) lists none of them, and editing or removing one by its id answers
/// notFound and changes nothing.
#[actix_web::test]
async fn only_the_owner_sees_or_changes_an_annotation() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let owner = session_for(&client, &fx.user_token).await;
            let other = session_for(&client, &fx.admin_token).await;

            let mark = add(
                &owner,
                Some(BOOK),
                at(AnnotationKind::Bookmark, "epub1:2:0"),
            )
            .await
            .unwrap();
            let highlight = add(
                &owner,
                Some(BOOK),
                New {
                    end: "epub1:2:30",
                    quote: "synthetic words",
                    note: "first",
                    ..at(AnnotationKind::Highlight, "epub1:2:10")
                },
            )
            .await
            .unwrap();
            let heard = add(&owner, Some(TRACK), at_time(61_500)).await.unwrap();
            assert_eq!(
                (heard.kind, heard.place.as_str()),
                (AnnotationKind::Bookmark, "61500 ms")
            );
            assert_eq!(
                list(&owner, BOOK).await.unwrap(),
                vec![mark.clone(), highlight.clone()]
            );

            assert_eq!(list(&other, BOOK).await.unwrap(), vec![]);
            assert_eq!(list(&other, TRACK).await.unwrap(), vec![]);
            assert_eq!(
                edit(&other, highlight.id, "taken").await,
                Err("not found: annotation".to_owned())
            );
            assert_eq!(
                remove(&other, mark.id).await,
                Err("not found: annotation".to_owned())
            );
            assert_eq!(
                list(&owner, BOOK).await.unwrap(),
                vec![mark.clone(), highlight.clone()],
                "another user's calls changed nothing"
            );

            let edited = edit(&owner, highlight.id, "second").await.unwrap();
            assert_eq!(edited.note, "second");
            assert_eq!(edit(&owner, highlight.id, "").await.unwrap().note, "");
            remove(&owner, mark.id).await.unwrap();
            assert_eq!(
                remove(&owner, mark.id).await,
                Err("not found: annotation".to_owned())
            );
            assert_eq!(list(&owner, BOOK).await.unwrap().len(), 1);
        })
        .await;
}

/// V187 on V1587: a user whose access to an item was taken away (here the
/// admin narrowed their libraries) can neither edit nor remove the marks
/// they made on it; each refusal is counted and logged with the hidden
/// reason, and the marks are unchanged. Given the library back, both work.
///
/// Disarm check: with the `check_item` in `services::annotations::held_on`
/// removed, the edit answers its annotation and the test fails there.
#[actix_web::test]
async fn a_user_who_lost_the_item_cannot_edit_or_remove_its_marks() {
    use pharos_core::{UserPolicy, UserStore as _};
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let owner = session_for(&client, &fx.user_token).await;
            let mark = add(
                &owner,
                Some(BOOK),
                at(AnnotationKind::Bookmark, "epub1:3:0"),
            )
            .await
            .unwrap();
            let heard = add(&owner, Some(TRACK), at_time(2_000)).await.unwrap();

            let narrowed = |enable_all_folders| UserPolicy {
                enable_all_folders,
                enabled_folders: vec![],
                ..UserPolicy::default()
            };
            fx.state
                .stores
                .set_policy(fx.user_id, narrowed(false))
                .await
                .unwrap();
            let owner = session_for(&client, &fx.user_token).await;
            assert_eq!(
                edit(&owner, mark.id, "after").await,
                Err("not found: item".to_owned())
            );
            assert_eq!(
                remove(&owner, mark.id).await,
                Err("not found: item".to_owned())
            );
            assert_eq!(
                remove(&owner, heard.id).await,
                Err("not found: item".to_owned())
            );

            fx.state
                .stores
                .set_policy(fx.user_id, narrowed(true))
                .await
                .unwrap();
            let owner = session_for(&client, &fx.user_token).await;
            assert_eq!(
                list(&owner, BOOK).await.unwrap(),
                vec![mark.clone()],
                "the refused calls changed nothing"
            );
            assert_eq!(edit(&owner, mark.id, "after").await.unwrap().note, "after");
            remove(&owner, heard.id).await.unwrap();
        })
        .await;
    let count = |action, outcome| {
        counter(
            &snapshotter,
            "pharos_annotation_total",
            &[
                ("kind", "bookmark"),
                ("action", action),
                ("outcome", outcome),
            ],
        )
    };
    assert_eq!(count("edit", "not_found"), 1);
    assert_eq!(count("remove", "not_found"), 2);
    assert_eq!(count("edit", "ok"), 1);
    assert_eq!(count("remove", "ok"), 1);
    let text = logs.text();
    let refused = text
        .lines()
        .find(|l| l.contains("annotation: remove not_found"))
        .unwrap_or_else(|| panic!("no refused remove line:\n{text}"));
    assert!(
        refused.contains(&format!("media.id={BOOK}")) && refused.contains("item hidden: "),
        "{refused}"
    );
}

/// Sizes and the per-item count are capped, each refusal names the value
/// sent, and nothing refused is stored.
#[actix_web::test]
async fn refusals_name_the_value_and_store_nothing() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    // 1999 held already; the 2000th fits and the next does not.
    for i in 0..1999 {
        let new = NewAnnotation {
            kind: CoreKind::Bookmark,
            locator: format!("epub1:{i}:0"),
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
    let long = |n| "x".repeat(n);
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let s = session_for(&client, &fx.user_token).await;
            let book = Some(BOOK);
            let bookmark = |l| at(AnnotationKind::Bookmark, l);
            let err = |e: &str| Err(e.to_owned());
            assert_eq!(
                add(&s, book, at(AnnotationKind::Bookmark, &long(1025))).await,
                err("limit: locator_bytes 1025/1024")
            );
            let highlight = New {
                end: "e",
                ..at(AnnotationKind::Highlight, "s")
            };
            let quote = long(1025);
            assert_eq!(
                add(
                    &s,
                    book,
                    New {
                        quote: &quote,
                        ..highlight
                    }
                )
                .await,
                err("limit: quote_bytes 1025/1024")
            );
            let note = long(4097);
            assert_eq!(
                add(
                    &s,
                    book,
                    New {
                        note: &note,
                        ..highlight
                    }
                )
                .await,
                err("limit: note_bytes 4097/4096")
            );
            assert_eq!(add(&s, book, bookmark("")).await, err("invalid: locator"));
            assert_eq!(
                add(
                    &s,
                    book,
                    New {
                        end: "",
                        ..highlight
                    }
                )
                .await,
                err("invalid: endLocator")
            );
            assert_eq!(
                add(&s, book, at(AnnotationKind::Note, "s")).await,
                err("invalid: note")
            );
            assert_eq!(add(&s, book, at_time(5)).await, err("invalid: place"));
            assert_eq!(
                add(&s, Some(TRACK), bookmark("s")).await,
                err("invalid: place")
            );
            assert_eq!(
                add(
                    &s,
                    Some(TRACK),
                    New {
                        kind: AnnotationKind::Note,
                        note: "n",
                        ..at_time(5)
                    }
                )
                .await,
                err("invalid: kind")
            );
            assert_eq!(add(&s, None, bookmark("s")).await, err("invalid: id"));
            assert_eq!(
                add(&s, Some(fx.rich_item_id), bookmark("s")).await,
                err("invalid: id")
            );
            assert_eq!(
                add(&s, Some(99_999), bookmark("s")).await,
                err("not found: item")
            );
            assert_eq!(list(&s, BOOK).await.unwrap().len(), 1999);

            // The largest of each fits, and the 2000th is the last.
            let (end, quote, note) = (long(1024), long(1024), long(4096));
            let full = New {
                end: &end,
                quote: &quote,
                note: &note,
                ..at(AnnotationKind::Highlight, &end)
            };
            let kept = add(&s, book, full).await.unwrap();
            assert_eq!(kept.note.len(), 4096);
            assert_eq!(
                add(&s, book, bookmark("s")).await,
                err("limit: annotations_per_item 2000/2000")
            );
            let too_long = long(4097);
            assert_eq!(
                edit(&s, kept.id, &too_long).await,
                err("limit: note_bytes 4097/4096")
            );
            assert_eq!(list(&s, BOOK).await.unwrap().len(), 2000);
        })
        .await;
}

/// ODD: each call counts once under its kind, action and outcome, and logs an
/// `annotation:` line naming the user, item, kind, action, outcome and the
/// reason with its value, on success and on failure alike.
#[actix_web::test]
async fn every_call_is_counted_and_logged() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let note = "x".repeat(4097);
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let s = session_for(&client, &fx.user_token).await;
            let other = session_for(&client, &fx.admin_token).await;
            let mark = add(&s, Some(BOOK), at(AnnotationKind::Bookmark, "epub1:1:0"))
                .await
                .unwrap();
            add(&s, Some(TRACK), at_time(1_000)).await.unwrap();
            let big = New {
                note: &note,
                ..at(AnnotationKind::Note, "epub1:1:5")
            };
            add(&s, Some(BOOK), big).await.unwrap_err();
            list(&s, BOOK).await.unwrap();
            list(&s, 99_999).await.unwrap_err();
            edit(&s, mark.id, "words").await.unwrap();
            edit(&other, mark.id, "taken").await.unwrap_err();
            remove(&other, mark.id).await.unwrap_err();
            remove(&s, mark.id).await.unwrap();
        })
        .await;
    let count = |kind, action, outcome| {
        counter(
            &snapshotter,
            "pharos_annotation_total",
            &[("kind", kind), ("action", action), ("outcome", outcome)],
        )
    };
    assert_eq!(count("bookmark", "add", "ok"), 2);
    assert_eq!(count("note", "add", "refused"), 1);
    assert_eq!(count("none", "list", "ok"), 1);
    assert_eq!(count("none", "list", "not_found"), 1);
    assert_eq!(count("bookmark", "edit", "ok"), 1);
    assert_eq!(count("none", "edit", "not_found"), 1);
    assert_eq!(count("none", "remove", "not_found"), 1);
    assert_eq!(count("bookmark", "remove", "ok"), 1);
    let text = logs.text();
    let user = fx.user_id.0.to_string();
    let line = |needle: &str| {
        text.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle}:\n{text}"))
            .to_owned()
    };
    let refused = line("annotation: add refused");
    assert!(
        refused.contains(&user)
            && refused.contains(&format!("media.id={BOOK}"))
            && refused.contains("kind=\"note\"")
            && refused.contains("action=\"add\"")
            && refused.contains("outcome=\"refused\"")
            && refused.contains("note_bytes is 4097, at most 4096"),
        "{refused}"
    );
    let stored = line("annotation: add ok");
    assert!(
        stored.contains(&user) && stored.contains("reason=\"stored annotation"),
        "{stored}"
    );
    assert!(line("annotation: remove not_found").contains("not held by this user"));
    assert!(line("annotation: list not_found").contains("item not found"));
}

/// `pharos_client::api::NativeApi`'s annotation calls, as the reader and the
/// audiobook player make them, against a real server.
#[actix_web::test]
async fn the_client_adds_lists_edits_and_removes() {
    use pharos_client::api::{
        AnnotationKind as K, AnnotationPlace, ItemRef, NativeApi, NewAnnotation as New,
    };
    use pharos_client::{CallInfo, ClientError};

    let (server, fx) = crate::revocation::start().await;
    seed(&fx).await;
    let (client, _closed) = crate::revocation::connect(&server).await;
    let session = crate::revocation::signed_in(&client, &fx.user_token).await;
    let api = NativeApi::new(&session);
    let call = CallInfo::default();
    let new = |kind, place| New {
        kind,
        place,
        end_locator: String::new(),
        quote: String::new(),
        note: String::new(),
    };

    let highlight = api
        .add_annotation(
            &call,
            ItemRef::Real(BOOK),
            &New {
                end_locator: "epub1:3:20".into(),
                quote: "synthetic words".into(),
                ..new(K::Highlight, AnnotationPlace::Locator("epub1:3:0".into()))
            },
        )
        .await
        .expect("highlight");
    assert_eq!(highlight.item, ItemRef::Real(BOOK));
    assert_eq!(highlight.quote, "synthetic words");
    let heard = api
        .add_annotation(
            &call,
            ItemRef::Real(TRACK),
            &New {
                note: "a thought".into(),
                ..new(K::Bookmark, AnnotationPlace::TimeMs(90_000))
            },
        )
        .await
        .expect("bookmark");
    assert_eq!(heard.place, AnnotationPlace::TimeMs(90_000));
    assert_eq!(
        api.annotations(&call, ItemRef::Real(TRACK)).await.unwrap(),
        vec![heard.clone()]
    );
    let edited = api
        .edit_annotation(&call, highlight.id, "noted")
        .await
        .unwrap();
    assert_eq!(
        (edited.note.as_str(), edited.created_at_ms),
        ("noted", highlight.created_at_ms)
    );
    api.remove_annotation(&call, heard.id).await.unwrap();
    assert!(api
        .annotations(&call, ItemRef::Real(TRACK))
        .await
        .unwrap()
        .is_empty());
    let err = api
        .remove_annotation(&call, heard.id)
        .await
        .expect_err("removed already");
    assert!(
        matches!(
            err,
            ClientError::Api {
                kind: "notFound",
                ..
            }
        ),
        "{err:?}"
    );
    let err = api
        .add_annotation(
            &call,
            ItemRef::Real(BOOK),
            &new(K::Bookmark, AnnotationPlace::Locator("x".repeat(1025))),
        )
        .await
        .expect_err("too long");
    assert!(
        matches!(&err, ClientError::Api { kind: "limit", reason, .. } if reason == "locator_bytes is 1025, at most 1024"),
        "{err:?}"
    );
}
