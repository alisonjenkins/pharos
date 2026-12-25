//! Spec 051 FR-401: `UserData.setResumePosition` takes a film off Continue
//! watching (0) and an Undo puts it back where it was, touching nothing else
//! of the user's state (V1582). Refusals store nothing and are counted.

use pharos_api::pharos_capnp::{error, item_id, items_result, session, user_state_result, Kind};
use pharos_core::{
    MediaItem, MediaKind, MediaProbe, MediaStore as _, UserDataStore as _, UserItemData,
};
use pharos_jellyfin_api::dto::WireId;

use crate::common::Fixture;
use crate::telemetry::{connect, counter, session_for, subscriber, Captured};

const FILM: u64 = 7101;
const BOOK: u64 = 7102;
const HOUR_MS: u64 = 3_600_000;
const LEFT_AT_MS: u64 = 1_200_000;
const LAST_PLAYED: i64 = 1_700_000_000;

async fn seed(fx: &Fixture) {
    for (id, name, kind) in [
        (FILM, "Film A", MediaKind::Movie),
        (BOOK, "Book A", MediaKind::Book),
    ] {
        fx.state
            .stores
            .put(MediaItem {
                id,
                path: format!("/libA/{name}.bin").into(),
                title: name.into(),
                kind,
                probe: MediaProbe {
                    duration_ms: (kind == MediaKind::Movie).then_some(HOUR_MS),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
    }
    fx.state
        .stores
        .set_user_data(
            fx.user_id,
            FILM,
            UserItemData {
                played: false,
                play_count: 2,
                last_played_position_ticks: LEFT_AT_MS * 10_000,
                is_favorite: true,
                last_played_at: LAST_PLAYED,
                audio_stream_index: Some(1),
                subtitle_stream_index: Some(-1),
            },
        )
        .await
        .unwrap();
}

async fn set(session: &session::Client, id: WireId, position_ms: u64) -> Result<u64, String> {
    let user_data = session.user_data_request().send().pipeline.get_user_data();
    let mut req = user_data.set_resume_position_request();
    req.get().init_ctx().set_ui_action("tile_menu.remove");
    match id {
        WireId::Real(n) => req.get().init_id().set_real(n),
        WireId::Synth(n) => req.get().init_id().set_synth(n),
    }
    req.get().set_position_ms(position_ms);
    let reply = req.send().promise.await.expect("setResumePosition");
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        user_state_result::State(s) => Ok(s.unwrap().get_position_ms()),
        user_state_result::Error(e) => Err(match e.unwrap().get_kind().which().unwrap() {
            error::kind::Invalid(i) => format!(
                "invalid: {}",
                i.unwrap().get_field().unwrap().to_str().unwrap()
            ),
            _ => "other".to_owned(),
        }),
    }
}

async fn resume_ids(session: &session::Client) -> Vec<u64> {
    let library = session.library_request().send().pipeline.get_library();
    let mut req = library.resume_request();
    req.get().init_ctx();
    req.get().init_kinds(1).set(0, Kind::Movie);
    let reply = req.send().promise.await.expect("resume");
    let items_result::Page(page) = reply.get().unwrap().get_result().unwrap().which().unwrap()
    else {
        panic!("resume answered an error");
    };
    page.unwrap()
        .get_items()
        .unwrap()
        .iter()
        .filter_map(|i| match i.get_id().unwrap().which().unwrap() {
            item_id::Real(n) => Some(n),
            item_id::Synth(_) => None,
        })
        .collect()
}

/// V1582: removing clears the resume position and nothing else, and the
/// Undo puts the film back on the rail with its old position.
/// Disarm check: with `set_resume_position` also clearing `last_played_at`
/// (or going through `apply_played(false)`), the kept-state assert fails.
#[actix_web::test]
async fn remove_then_undo_keeps_everything_but_the_position() {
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
            let session = session_for(&client, &fx.user_token).await;
            assert!(resume_ids(&session).await.contains(&FILM));

            assert_eq!(set(&session, WireId::Real(FILM), 0).await, Ok(0));
            assert!(!resume_ids(&session).await.contains(&FILM));
            let after = fx
                .state
                .stores
                .get_user_data(fx.user_id, FILM)
                .await
                .unwrap();
            assert_eq!(
                after,
                UserItemData {
                    played: false,
                    play_count: 2,
                    last_played_position_ticks: 0,
                    is_favorite: true,
                    last_played_at: LAST_PLAYED,
                    audio_stream_index: Some(1),
                    subtitle_stream_index: Some(-1),
                }
            );

            assert_eq!(
                set(&session, WireId::Real(FILM), LEFT_AT_MS).await,
                Ok(LEFT_AT_MS)
            );
            assert!(resume_ids(&session).await.contains(&FILM));
        })
        .await;
    let outcome = |o| {
        counter(
            &snapshotter,
            "pharos_resume_removed_total",
            &[("outcome", o)],
        )
    };
    assert_eq!(outcome("removed"), 1);
    assert_eq!(outcome("restored"), 1);
    let text = logs.text();
    assert!(
        text.contains("resume position set")
            && text.contains(&format!("media.id={FILM}"))
            && text.contains(&format!("before_ms={LEFT_AT_MS}"))
            && text.contains("outcome=\"removed\""),
        "{text}"
    );
}

/// Each refusal answers `invalid` naming the argument, stores nothing, and
/// counts and logs its reason with the offending value.
/// Disarm check: with the past-end check removed, the film's position moves.
#[actix_web::test]
async fn a_refused_position_stores_nothing() {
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
            let session = session_for(&client, &fx.user_token).await;
            assert_eq!(
                set(&session, WireId::Real(FILM), HOUR_MS + 1).await,
                Err("invalid: positionMs".to_owned())
            );
            assert_eq!(
                set(&session, WireId::Real(BOOK), 0).await,
                Err("invalid: id".to_owned())
            );
            assert_eq!(
                set(&session, WireId::Synth(9), 0).await,
                Err("invalid: id".to_owned())
            );
        })
        .await;
    let kept = fx
        .state
        .stores
        .get_user_data(fx.user_id, FILM)
        .await
        .unwrap();
    assert_eq!(kept.last_played_position_ticks, LEFT_AT_MS * 10_000);
    let outcome = |o| {
        counter(
            &snapshotter,
            "pharos_resume_removed_total",
            &[("outcome", o)],
        )
    };
    assert_eq!(outcome("refused_past_end"), 1);
    assert_eq!(outcome("refused_book"), 1);
    assert_eq!(outcome("refused_folder"), 1);
    assert_eq!(outcome("removed"), 0);
    let text = logs.text();
    assert!(
        text.contains("resume position refused")
            && text.contains("reason=\"refused_past_end\"")
            && text.contains(&format!("position_ms={}", HOUR_MS + 1))
            && text.contains(&format!("runtime_ms={HOUR_MS}")),
        "{text}"
    );
}
