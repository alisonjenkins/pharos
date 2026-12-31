//! Spec 051 FR-102/FR-103 (ADR-0167): a place played from a download with
//! the server unreachable, sent later through `UserData.recordProgress`. The
//! server keeps it only when it is newer than the item's last play it holds
//! (V1569), refuses an item that is gone or a book for good (V1570), and
//! counts and logs every record with its item, both times and the verdict
//! (V1571). Driven over an in-memory pipe on the test thread so the
//! thread-local recorder and subscriber see the handler.

use pharos_api::pharos_capnp::{error, recorded_progress_result, session, ProgressVerdict};
use pharos_core::{
    BookFormat, BookMeta, LibraryStore as _, MediaItem, MediaKind, MediaProbe, MediaStore as _,
    UserDataStore as _,
};
use pharos_jellyfin_api::dto::WireId;

use crate::telemetry::{connect, counter, session_for, subscriber, Captured};

const FILM: u64 = 7101;
const BOOK: u64 = 7102;
const GONE: u64 = 7199;
/// Two hours.
const FILM_MS: u64 = 2 * 60 * 60 * 1000;

async fn seed(fx: &crate::common::Fixture) {
    for (id, kind, book) in [
        (FILM, MediaKind::Movie, None),
        (
            BOOK,
            MediaKind::Book,
            Some(BookMeta {
                format: BookFormat::Epub,
                ..Default::default()
            }),
        ),
    ] {
        fx.state
            .stores
            .put(MediaItem {
                id,
                path: format!("/libA/offline/{id}.bin").into(),
                title: format!("Item {id}"),
                kind,
                book,
                probe: MediaProbe {
                    duration_ms: Some(FILM_MS),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
    }
    fx.state.stores.backfill_library_ids().await.unwrap();
}

/// The verdict and the (played, position ms) the server answered, or the
/// error kind.
async fn send(
    session: &session::Client,
    id: WireId,
    position_ms: u64,
    finished: bool,
    at_ms: i64,
    record_id: u64,
) -> Result<(ProgressVerdict, bool, u64), String> {
    let user_data = session.user_data_request().send().pipeline.get_user_data();
    let mut req = user_data.record_progress_request();
    req.get().init_ctx();
    {
        let mut out = req.get().init_id();
        match id {
            WireId::Real(n) => out.set_real(n),
            WireId::Synth(n) => out.set_synth(n),
        }
    }
    req.get().set_position_ms(position_ms);
    req.get().set_finished(finished);
    req.get().set_at(at_ms);
    req.get().set_record_id(record_id);
    let reply = req.send().promise.await.expect("recordProgress");
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        recorded_progress_result::Recorded(r) => {
            let r = r.unwrap();
            let s = r.get_state().unwrap();
            Ok((
                r.get_verdict().unwrap(),
                s.get_played(),
                s.get_position_ms(),
            ))
        }
        recorded_progress_result::Error(e) => Err(match e.unwrap().get_kind().which().unwrap() {
            error::kind::NotFound(_) => "notFound".to_owned(),
            error::kind::Invalid(i) => format!(
                "invalid: {}",
                i.unwrap().get_field().unwrap().to_str().unwrap()
            ),
            _ => "other".to_owned(),
        }),
    }
}

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// V1569: a newer record moves the resume point; an older one than the play
/// the server holds stores nothing and answers the held state; a finished
/// record marks the film watched; a peek under the minimum stores nothing.
/// Disarm check: with `decide`'s `last_played_at >= at_secs` test removed,
/// the older record overwrites the later play and the second assert fails.
#[actix_web::test]
async fn the_newer_play_wins() {
    let fx = crate::common::seed_rich_with(|state| state.with_min_resume(2, 60)).await;
    seed(&fx).await;
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let now = now_ms();
    let (hour_ago, two_hours_ago) = (now - 3_600_000, now - 7_200_000);
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let session = session_for(&client, &fx.user_token).await;
            let film = WireId::Real(FILM);
            // Played offline an hour ago, 40 minutes in.
            assert_eq!(
                send(&session, film, 2_400_000, false, hour_ago, 0).await,
                Ok((ProgressVerdict::Kept, false, 2_400_000))
            );
            // A record from before that (another download, flushed late)
            // does not undo it.
            assert_eq!(
                send(&session, film, 600_000, false, two_hours_ago, 0).await,
                Ok((ProgressVerdict::Older, false, 2_400_000))
            );
            // A peek under the minimum resume point stores nothing.
            assert_eq!(
                send(&session, film, 10_000, false, now - 1_000, 0).await,
                Ok((ProgressVerdict::BelowMinimum, false, 2_400_000))
            );
            // Finished on the device: watched, resume point cleared.
            assert_eq!(
                send(&session, film, 0, true, now - 500, 0).await,
                Ok((ProgressVerdict::Finished, true, 0))
            );
        })
        .await;
    let held = fx
        .state
        .stores
        .get_user_data(fx.user_id, FILM)
        .await
        .unwrap();
    assert!(held.played);
    assert_eq!(held.play_count, 1);
    let outcome = |o| {
        counter(
            &snapshotter,
            "pharos_offline_progress_total",
            &[("outcome", o)],
        )
    };
    assert_eq!(outcome("kept"), 1);
    assert_eq!(outcome("older"), 1);
    assert_eq!(outcome("below_minimum"), 1);
    assert_eq!(outcome("finished"), 1);
    let text = logs.text();
    assert!(
        text.contains("offline progress")
            && text.contains(&format!("media.id={FILM}"))
            && text.contains("verdict=\"older\"")
            && text.contains("held_at=")
            && text.contains(&format!("sent_at_ms={two_hours_ago}"))
            && text.contains(&format!("sent_at={}", two_hours_ago / 1000)),
        "{text}"
    );
}

/// Schema 62: a record carries its id on every send, and the row keeps the
/// id of the record that wrote it. A finished record from a device whose
/// clock runs ahead is put at the server's now, so its retry (the answer
/// lost) lands at a later now: time alone cannot tell it from a new play,
/// the id does. The retry counts no second play and is answered and
/// counted `repeat`, with the id in the log line.
/// Disarm check: with the `offline_record_id` comparison removed from the
/// upsert's WHERE, the retry is stored and the play count is 2.
#[actix_web::test]
async fn a_retried_record_is_stored_once() {
    let fx = crate::common::seed_rich_with(|state| state.with_min_resume(2, 60)).await;
    seed(&fx).await;
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    const ID: u64 = 0xfeed_beef_0000_0001;
    let ahead = now_ms() + 86_400_000;
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let session = session_for(&client, &fx.user_token).await;
            let film = WireId::Real(FILM);
            assert_eq!(
                send(&session, film, 0, true, ahead, ID).await,
                Ok((ProgressVerdict::Finished, true, 0))
            );
            // Into the server's next second, so the retry's now is later.
            let second = now_ms() / 1000;
            while now_ms() / 1000 == second {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert_eq!(
                send(&session, film, 0, true, ahead, ID).await,
                Ok((ProgressVerdict::Repeat, true, 0))
            );
        })
        .await;
    let held = fx
        .state
        .stores
        .get_user_data(fx.user_id, FILM)
        .await
        .unwrap();
    assert_eq!(held.play_count, 1, "the retry counted a second play");
    let outcome = |o| {
        counter(
            &snapshotter,
            "pharos_offline_progress_total",
            &[("outcome", o)],
        )
    };
    assert_eq!(outcome("finished"), 1);
    assert_eq!(outcome("repeat"), 1);
    let text = logs.text();
    // On the repeat's own line: the first send's line names the id too.
    assert!(
        text.lines()
            .any(|line| line.contains("verdict=\"repeat\"")
                && line.contains(&format!("record_id={ID}"))),
        "{text}"
    );
}

/// CR #1638: a dated record's retry carries the same time as the row it
/// wrote, and is answered `repeat`, not `older`; a record with another id
/// at an older time is still `older`. And a lost-answer retry from one
/// device after another device's record wrote the row is still a repeat:
/// the store keeps the item's accepted ids, not only the last one.
/// Disarm check: with the `offline_record_accepted` arm removed from
/// `offline_progress::record`, the dated retry is answered `older`; with
/// the history check off in the
/// sqlite store, it is answered `older` too (both verified red).
#[actix_web::test]
async fn a_retry_is_a_repeat_whatever_wrote_the_row_since() {
    let fx = crate::common::seed_rich_with(|state| state.with_min_resume(2, 60)).await;
    seed(&fx).await;
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    const DATED: u64 = 0xfeed_beef_0000_0011;
    const OTHER: u64 = 0xfeed_beef_0000_0012;
    const A: u64 = 0xfeed_beef_0000_0021;
    const B: u64 = 0xfeed_beef_0000_0022;
    let ahead = now_ms() + 86_400_000;
    let next_second = || async {
        let second = now_ms() / 1000;
        while now_ms() / 1000 == second {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let session = session_for(&client, &fx.user_token).await;
            let film = WireId::Real(FILM);
            let dated = now_ms() - 600_000;
            assert_eq!(
                send(&session, film, 600_000, false, dated, DATED).await,
                Ok((ProgressVerdict::Kept, false, 600_000))
            );
            assert_eq!(
                send(&session, film, 600_000, false, dated, DATED).await,
                Ok((ProgressVerdict::Repeat, false, 600_000)),
                "the dated retry"
            );
            assert_eq!(
                send(&session, film, 300_000, false, dated - 60_000, OTHER).await,
                Ok((ProgressVerdict::Older, false, 600_000))
            );
            // Two devices whose clocks run ahead, each put at the server's now.
            assert_eq!(
                send(&session, film, 0, true, ahead, A).await,
                Ok((ProgressVerdict::Finished, true, 0))
            );
            next_second().await;
            assert_eq!(
                send(&session, film, 0, true, ahead, B).await,
                Ok((ProgressVerdict::Finished, true, 0))
            );
            next_second().await;
            assert_eq!(
                send(&session, film, 0, true, ahead, A).await,
                Ok((ProgressVerdict::Repeat, true, 0)),
                "device A's retry after B wrote the row"
            );
        })
        .await;
    let held = fx
        .state
        .stores
        .get_user_data(fx.user_id, FILM)
        .await
        .unwrap();
    assert_eq!(held.play_count, 2, "a retry counted a play");
    let outcome = |o| {
        counter(
            &snapshotter,
            "pharos_offline_progress_total",
            &[("outcome", o)],
        )
    };
    assert_eq!(outcome("repeat"), 2);
    assert_eq!(outcome("older"), 1);
    let text = logs.text();
    // Each repeat on its own line with its id, not the first sends' lines.
    for id in [DATED, A] {
        assert!(
            text.lines().any(|line| line.contains("verdict=\"repeat\"")
                && line.contains(&format!("record_id={id}"))),
            "no repeat line for {id}: {text}"
        );
    }
}

/// CR #1638: an accepted record whose retry the minimum resume point now
/// refuses (the item's runtime grew, or the server came back with a higher
/// minimum) is still answered `repeat`, and stores nothing.
/// Disarm check: with `BelowMinimum` left out of the accepted-id lookup in
/// `offline_progress::record`, the retry is answered `belowMinimum`.
#[actix_web::test]
async fn an_accepted_retry_under_a_new_minimum_is_a_repeat() {
    let fx = crate::common::seed_rich_with(|state| state.with_min_resume(2, 60)).await;
    seed(&fx).await;
    const ID: u64 = 0xfeed_beef_0000_0031;
    let ahead = now_ms() + 86_400_000;
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let session = session_for(&client, &fx.user_token).await;
            let film = WireId::Real(FILM);
            // 200 s of two hours is past the 2 % floor (144 s).
            assert_eq!(
                send(&session, film, 200_000, false, ahead, ID).await,
                Ok((ProgressVerdict::Kept, false, 200_000))
            );
            // Four hours now: the floor is 288 s, and 200 s is under it.
            let mut longer = fx.state.stores.get(FILM).await.unwrap();
            longer.probe.duration_ms = Some(2 * FILM_MS);
            fx.state.stores.put(longer).await.unwrap();
            let second = now_ms() / 1000;
            while now_ms() / 1000 == second {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert_eq!(
                send(&session, film, 200_000, false, ahead, ID).await,
                Ok((ProgressVerdict::Repeat, false, 200_000))
            );
            // Another record there is still under the minimum.
            assert_eq!(
                send(&session, film, 200_000, false, ahead, ID + 1).await,
                Ok((ProgressVerdict::BelowMinimum, false, 200_000))
            );
        })
        .await;
}

/// V1570: an item that is gone, a book and a folder are refused for good,
/// store nothing, and count as refused with the reason in the log.
/// Disarm check: with the book check removed from `offline_progress::record`,
/// the book's record is kept and writes a resume point on a book (V354).
#[actix_web::test]
async fn a_refused_record_stores_nothing() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let at = now_ms() - 1_000;
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let session = session_for(&client, &fx.user_token).await;
            assert_eq!(
                send(&session, WireId::Real(GONE), 2_400_000, false, at, 31).await,
                Err("notFound".to_owned())
            );
            assert_eq!(
                send(&session, WireId::Real(BOOK), 2_400_000, false, at, 32).await,
                Err("invalid: id".to_owned())
            );
            assert_eq!(
                send(&session, WireId::Synth(9), 2_400_000, false, at, 33).await,
                Err("notFound".to_owned())
            );
        })
        .await;
    let book = fx
        .state
        .stores
        .get_user_data(fx.user_id, BOOK)
        .await
        .unwrap();
    assert_eq!(book.last_played_position_ticks, 0);
    assert_eq!(
        counter(
            &snapshotter,
            "pharos_offline_progress_total",
            &[("outcome", "refused")],
        ),
        3
    );
    let text = logs.text();
    assert!(
        text.contains("offline progress refused") && text.contains("reason=\"book\""),
        "{text}"
    );
    // Every refusal names the record (V1571), the folder one too.
    assert!(
        ["record_id=31", "record_id=32", "record_id=33"]
            .iter()
            .all(|id| text.contains(id)),
        "{text}"
    );
}
