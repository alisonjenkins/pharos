//! Spec 051 FR-401: `UserData.setResumePosition` takes a film off Continue
//! watching (0) and an Undo puts it back where it was, touching nothing else
//! of the user's state (V1582). Refusals store nothing and are counted.

use pharos_api::pharos_capnp::{error, item_id, items_result, resume_set_result, session, Kind};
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

/// What a set answers: the stored position, and the row it replaced
/// (position, last played, played, play count), which a Remove's Undo
/// names back.
type Set = Result<(u64, Removal), String>;
type Removal = (u64, i64, bool, u32);

async fn set(session: &session::Client, id: WireId, position_ms: u64) -> Set {
    set_with(session, id, position_ms, None).await
}

async fn set_with(
    session: &session::Client,
    id: WireId,
    position_ms: u64,
    undo: Option<Removal>,
) -> Set {
    let user_data = session.user_data_request().send().pipeline.get_user_data();
    let mut req = user_data.set_resume_position_request();
    req.get().init_ctx().set_ui_action("tile_menu.remove");
    match id {
        WireId::Real(n) => req.get().init_id().set_real(n),
        WireId::Synth(n) => req.get().init_id().set_synth(n),
    }
    req.get().set_position_ms(position_ms);
    if let Some((ms, at, played, count)) = undo {
        let mut u = req.get().init_undo();
        u.set_position_ms(ms);
        u.set_last_played_at(at);
        u.set_played(played);
        u.set_play_count(count);
    }
    let reply = req.send().promise.await.expect("setResumePosition");
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        resume_set_result::Set(s) => {
            let s = s.unwrap();
            let r = s.get_removal().unwrap();
            Ok((
                s.get_state().unwrap().get_position_ms(),
                (
                    r.get_position_ms(),
                    r.get_last_played_at(),
                    r.get_played(),
                    r.get_play_count(),
                ),
            ))
        }
        resume_set_result::Error(e) => Err(match e.unwrap().get_kind().which().unwrap() {
            error::kind::Invalid(i) => format!(
                "invalid: {}",
                i.unwrap().get_field().unwrap().to_str().unwrap()
            ),
            error::kind::NotPermitted(w) => {
                format!("not permitted: {}", w.unwrap().to_str().unwrap())
            }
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

            let removal = (LEFT_AT_MS, LAST_PLAYED, false, 2);
            assert_eq!(set(&session, WireId::Real(FILM), 0).await, Ok((0, removal)));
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
                set_with(&session, WireId::Real(FILM), LEFT_AT_MS, Some(removal)).await,
                Ok((LEFT_AT_MS, (0, LAST_PLAYED, false, 2)))
            );
            assert!(resume_ids(&session).await.contains(&FILM));
            // The same Undo again finds the title back on the rail, not as
            // its Remove left it, and stores nothing.
            assert_eq!(
                set_with(&session, WireId::Real(FILM), LEFT_AT_MS, Some(removal)).await,
                Err("not permitted: moved_on".to_owned())
            );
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
    assert_eq!(outcome("refused_moved_on"), 1);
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
            // A place other than 0 is only ever an Undo naming its removal.
            assert_eq!(
                set(&session, WireId::Real(FILM), 1_000).await,
                Err("invalid: undo".to_owned())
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
    assert_eq!(outcome("refused_needs_undo"), 1);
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

/// An Undo after the title was played again is refused and the newer place
/// stays: the Undo reverses its own Remove only while that Remove is the
/// latest thing to happen to the title.
/// Disarm check: with `set_resume_position_if` matching on the row's user and
/// item alone, the Undo writes the old place over the newer one.
#[actix_web::test]
async fn an_undo_after_the_title_played_again_keeps_the_newer_place() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let session = session_for(&client, &fx.user_token).await;
            let (_, removal) = set(&session, WireId::Real(FILM), 0).await.unwrap();
            fx.state
                .stores
                .record_playback_progress(
                    fx.user_id,
                    FILM,
                    pharos_core::PlaybackProgress {
                        position_ticks: 300_000 * 10_000,
                        at: LAST_PLAYED + 60,
                        audio_stream_index: None,
                        subtitle_stream_index: None,
                        only_if_newer: false,
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                set_with(&session, WireId::Real(FILM), removal.0, Some(removal)).await,
                Err("not permitted: moved_on".to_owned())
            );
        })
        .await;
    let kept = fx
        .state
        .stores
        .get_user_data(fx.user_id, FILM)
        .await
        .unwrap();
    assert_eq!(kept.last_played_position_ticks, 300_000 * 10_000);
    assert_eq!(kept.last_played_at, LAST_PLAYED + 60);
}

/// A Mark played in the same second as the Remove leaves `last_played_at`
/// as it was, but the Undo is still stale: it names the row's played flag
/// and play count too (CR #1618).
/// Disarm check: with `set_resume_position_if` matching position and last
/// played alone, the Undo puts the old place back on a played title.
#[actix_web::test]
async fn an_undo_after_a_same_second_mark_played_is_refused() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let session = session_for(&client, &fx.user_token).await;
            let (_, removal) = set(&session, WireId::Real(FILM), 0).await.unwrap();
            // Marked played in that second: the play count and the flag
            // change, last played does not.
            let mut now = fx
                .state
                .stores
                .get_user_data(fx.user_id, FILM)
                .await
                .unwrap();
            now.played = true;
            now.play_count += 1;
            fx.state
                .stores
                .set_user_data(fx.user_id, FILM, now)
                .await
                .unwrap();
            assert_eq!(
                set_with(&session, WireId::Real(FILM), removal.0, Some(removal)).await,
                Err("not permitted: moved_on".to_owned())
            );
        })
        .await;
    let kept = fx
        .state
        .stores
        .get_user_data(fx.user_id, FILM)
        .await
        .unwrap();
    assert_eq!(kept.last_played_position_ticks, 0);
    assert!(kept.played);
}

/// A place in a longer version is put back: a version plays under the
/// item's own id, so its position can pass the primary file's length.
/// Disarm check: with the bound read from the primary file alone, the Undo is
/// refused `invalid: positionMs`.
#[actix_web::test]
async fn an_undo_in_a_longer_version_is_within_bounds() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let mut film = fx.state.stores.get(FILM).await.unwrap();
    film.probe
        .alternate_sources
        .push(pharos_core::AlternateMediaSource {
            id: "long".into(),
            path: "/libA/Film A long.bin".into(),
            duration_ms: Some(HOUR_MS + HOUR_MS / 2),
            ..Default::default()
        });
    fx.state.stores.put(film).await.unwrap();
    let past_primary = HOUR_MS + 600_000;
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let session = session_for(&client, &fx.user_token).await;
            let (_, removal) = set(&session, WireId::Real(FILM), 0).await.unwrap();
            assert_eq!(
                set_with(&session, WireId::Real(FILM), past_primary, Some(removal)).await,
                Ok((past_primary, (0, LAST_PLAYED, false, 2)))
            );
            assert_eq!(
                set_with(&session, WireId::Real(FILM), 2 * HOUR_MS, None).await,
                Err("invalid: positionMs".to_owned())
            );
        })
        .await;
}
