//! `Library.flagLyrics` (spec 051 FR-303/FR-304): a signed-in listener flags
//! a song's lyrics, a repeat does nothing more, anything that is not a song
//! the caller can see is refused, and every call is counted
//! (`pharos_lyrics_flag_total{reason,outcome}`) and logged. Disarm checks are
//! noted on each test.
use metrics_util::debugging::DebuggingRecorder;
use pharos_api::pharos_capnp::{done, library, LyricsFlagReason as Wire};
use pharos_core::{LyricsFlagReason, LyricsFlagStore as _, MediaItem, MediaKind, MediaStore as _};

use crate::common::{seed_rich, Fixture};
use crate::telemetry::{connect, counter, session_for, subscriber, Captured};

const SONG: u64 = 600;

async fn put_song(fx: &Fixture, id: u64, title: &str) {
    fx.state
        .stores
        .put(MediaItem {
            id,
            path: format!("/libA/{title}.mp3").into(),
            title: title.into(),
            kind: MediaKind::Audio,
            ..MediaItem::default()
        })
        .await
        .unwrap();
}

async fn library_for(fx: &Fixture, token: &str) -> library::Client {
    let client = connect(fx);
    session_for(&client, token)
        .await
        .library_request()
        .send()
        .pipeline
        .get_library()
}

/// `Ok(())` or `Err(reason)`.
async fn flag(lib: &library::Client, id: u64, reason: Wire) -> Result<(), String> {
    let mut req = lib.flag_lyrics_request();
    req.get().init_ctx();
    req.get().init_id().set_real(id);
    req.get().set_reason(reason);
    let reply = req.send().promise.await.expect("flagLyrics answers");
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        done::Ok(()) => Ok(()),
        done::Error(e) => Err(e
            .unwrap()
            .get_reason()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()),
    }
}

fn count(snap: &pharos_test_metrics::CumulativeSnapshotter, reason: &str, outcome: &str) -> u64 {
    counter(
        snap,
        "pharos_lyrics_flag_total",
        &[("reason", reason), ("outcome", outcome)],
    )
}

/// A flag is stored under the caller, a repeat is counted as one and stores
/// nothing more, a second reason and a second user each add a row, and the
/// INFO line names the song, user, reason and outcome. Disarm checks:
/// commenting out the counter in `record` fails the counts; the repeat
/// branch returning `Stored` fails the `repeat` count.
#[actix_web::test]
async fn a_flag_is_stored_once_counted_and_logged() {
    let fx = seed_rich().await;
    put_song(&fx, SONG, "Lantern Tide").await;
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    tokio::task::LocalSet::new()
        .run_until(async {
            let guest = library_for(&fx, &fx.user_token).await;
            flag(&guest, SONG, Wire::WrongSong).await.expect("stored");
            flag(&guest, SONG, Wire::WrongSong).await.expect("repeat");
            flag(&guest, SONG, Wire::OutOfTime).await.expect("stored");
            let admin = library_for(&fx, &fx.admin_token).await;
            flag(&admin, SONG, Wire::WrongSong).await.expect("stored");
        })
        .await;

    let rows = fx.state.stores.lyrics_flags().await.unwrap();
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows
        .iter()
        .all(|r| r.item_id == SONG && r.item_name == "Lantern Tide"));
    let mut who: Vec<_> = rows
        .iter()
        .map(|r| (r.user_name.as_str(), r.reason))
        .collect();
    who.sort_by_key(|(n, r)| (*n, r.label()));
    assert_eq!(
        who,
        [
            ("ali", LyricsFlagReason::WrongSong),
            ("guest", LyricsFlagReason::OutOfTime),
            ("guest", LyricsFlagReason::WrongSong),
        ]
    );
    assert_eq!(count(&snapshotter, "wrong_song", "stored"), 2);
    assert_eq!(count(&snapshotter, "wrong_song", "repeat"), 1);
    assert_eq!(count(&snapshotter, "out_of_time", "stored"), 1);
    let text = logs.text();
    assert!(
        text.contains(&format!(
            "lyrics flag item={SONG} user={} reason=wrong_song outcome=stored",
            fx.user_id.0
        )),
        "{text}"
    );
    assert!(text.contains("outcome=repeat"), "{text}");
}

/// A film, a missing item and a synthetic id are refused as not found,
/// stored nothing, and counted `refused`. Disarm check: dropping the
/// `MediaKind::Audio` check stores the film's flag.
#[actix_web::test]
async fn what_is_not_a_song_is_refused_and_counted() {
    let fx = seed_rich().await;
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let refusals = tokio::task::LocalSet::new()
        .run_until(async {
            let guest = library_for(&fx, &fx.user_token).await;
            let film = flag(&guest, fx.rich_item_id, Wire::OutOfTime).await;
            let missing = flag(&guest, 987_654, Wire::OutOfTime).await;
            let mut req = guest.flag_lyrics_request();
            req.get().init_ctx();
            req.get().init_id().set_synth(77);
            req.get().set_reason(Wire::OutOfTime);
            let synthetic = req.send().promise.await.expect("answers");
            let synthetic_refused = matches!(
                synthetic
                    .get()
                    .unwrap()
                    .get_result()
                    .unwrap()
                    .which()
                    .unwrap(),
                done::Error(_)
            );
            (film, missing, synthetic_refused)
        })
        .await;

    assert!(
        refusals.0.is_err() && refusals.1.is_err() && refusals.2,
        "{refusals:?}"
    );
    assert!(fx.state.stores.lyrics_flags().await.unwrap().is_empty());
    assert_eq!(count(&snapshotter, "out_of_time", "refused"), 3);
    assert_eq!(count(&snapshotter, "out_of_time", "stored"), 0);
    let text = logs.text();
    assert!(text.contains("outcome=refused"), "{text}");
    assert!(text.contains("not a song"), "{text}");
}

/// Without a signed-in session the call is refused and nothing is stored.
#[actix_web::test]
async fn an_unknown_token_cannot_flag() {
    let fx = seed_rich().await;
    put_song(&fx, SONG, "Lantern Tide").await;
    let refused = tokio::task::LocalSet::new()
        .run_until(async {
            let lib = library_for(&fx, "not-a-token").await;
            flag(&lib, SONG, Wire::WrongSong).await
        })
        .await;
    assert!(refused.is_err());
    assert!(fx.state.stores.lyrics_flags().await.unwrap().is_empty());
}

/// The client's `PharosApi::flag_lyrics` reaches the same store row, and a
/// film comes back as the usual not-found error.
#[actix_web::test]
async fn the_client_flags_a_song_through_the_api() {
    use pharos_client::api::{ItemRef, LyricsFlagReason as Why, NativeApi, PharosApi as _};
    use pharos_client::CallInfo;

    let fx = seed_rich().await;
    put_song(&fx, SONG, "Lantern Tide").await;
    let (stored, refused) = tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let session = session_for(&client, &fx.user_token).await;
            let api = NativeApi::new(&session);
            let call = CallInfo::default();
            let stored = api
                .flag_lyrics(&call, ItemRef::Real(SONG), Why::OutOfTime)
                .await;
            let refused = api
                .flag_lyrics(&call, ItemRef::Real(fx.rich_item_id), Why::OutOfTime)
                .await;
            (stored, refused)
        })
        .await;
    stored.expect("a song is flagged");
    let refused = refused.expect_err("a film is refused");
    assert!(
        matches!(
            refused,
            pharos_client::ClientError::Api {
                kind: "notFound",
                ..
            }
        ),
        "{refused}"
    );
    let rows = fx.state.stores.lyrics_flags().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason, LyricsFlagReason::OutOfTime);
    assert_eq!(rows[0].user_id, fx.user_id);
}
