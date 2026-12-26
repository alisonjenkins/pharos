//! Spec 051 FR-404: hand-made playlists over the native API. Create, list,
//! add, move, remove and delete round-trip through the T70 store; another
//! user's playlist answers as one that does not exist; refusals store
//! nothing, and every call counts in `pharos_playlist_total{action,outcome}`.

use pharos_api::pharos_capnp::{
    done, error, item_id, playlist_entries_result, playlist_result, playlists_result, session,
};
use pharos_core::{MediaItem, MediaKind, MediaStore as _, PlaylistStore as _, UserStore as _};

use crate::common::Fixture;
use crate::telemetry::{connect, counter, session_for, subscriber, Captured};

const SONG_A: u64 = 7201;
const SONG_B: u64 = 7202;
const BOOK: u64 = 7203;
const HIDDEN_SONG: u64 = 7204;

async fn seed(fx: &Fixture) {
    for (id, name, kind) in [
        (SONG_A, "Song A", MediaKind::Audio),
        (SONG_B, "Song B", MediaKind::Audio),
        (BOOK, "Book A", MediaKind::Book),
    ] {
        fx.state
            .stores
            .put(MediaItem {
                id,
                path: format!("/libA/music/{name}.bin").into(),
                title: name.into(),
                kind,
                ..Default::default()
            })
            .await
            .unwrap();
    }
}

fn playlists(session: &session::Client) -> pharos_api::pharos_capnp::playlists::Client {
    session.playlists_request().send().pipeline.get_playlists()
}

fn err_text(e: error::Reader<'_>) -> String {
    match e.get_kind().which().unwrap() {
        error::kind::Invalid(i) => format!(
            "invalid: {}",
            i.unwrap().get_field().unwrap().to_str().unwrap()
        ),
        error::kind::NotFound(what) => format!("not found: {}", what.unwrap().to_str().unwrap()),
        _ => "other".to_owned(),
    }
}

/// (id, name, count) of a playlist answer.
type Info = (String, String, u32);

fn info(r: playlist_result::Reader<'_>) -> Result<Info, String> {
    match r.which().unwrap() {
        playlist_result::Playlist(p) => {
            let p = p.unwrap();
            Ok((
                p.get_id().unwrap().to_str().unwrap().to_owned(),
                p.get_name().unwrap().to_str().unwrap().to_owned(),
                p.get_count(),
            ))
        }
        playlist_result::Error(e) => Err(err_text(e.unwrap())),
    }
}

async fn create(s: &session::Client, name: &str, items: &[u64]) -> Result<Info, String> {
    let mut req = playlists(s).create_request();
    req.get().init_ctx();
    req.get().set_name(name);
    let mut list = req.get().init_items(items.len() as u32);
    for (i, id) in items.iter().enumerate() {
        list.reborrow().get(i as u32).set_real(*id);
    }
    let reply = req.send().promise.await.unwrap();
    info(reply.get().unwrap().get_result().unwrap())
}

async fn add(s: &session::Client, id: &str, items: &[u64]) -> Result<Info, String> {
    let mut req = playlists(s).add_request();
    req.get().init_ctx();
    req.get().set_id(id);
    let mut list = req.get().init_items(items.len() as u32);
    for (i, item) in items.iter().enumerate() {
        list.reborrow().get(i as u32).set_real(*item);
    }
    let reply = req.send().promise.await.unwrap();
    info(reply.get().unwrap().get_result().unwrap())
}

/// (entry id, item id) in order.
async fn entries(s: &session::Client, id: &str) -> Result<Vec<(String, u64)>, String> {
    let mut req = playlists(s).entries_request();
    req.get().init_ctx();
    req.get().set_id(id);
    let reply = req.send().promise.await.unwrap();
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        playlist_entries_result::Entries(list) => Ok(list
            .unwrap()
            .iter()
            .map(|e| {
                let item = match e.get_item().unwrap().get_id().unwrap().which().unwrap() {
                    item_id::Real(n) => n,
                    item_id::Synth(n) => n,
                };
                (e.get_entry_id().unwrap().to_str().unwrap().to_owned(), item)
            })
            .collect()),
        playlist_entries_result::Error(e) => Err(err_text(e.unwrap())),
    }
}

async fn list(s: &session::Client) -> Vec<(String, u32)> {
    let mut req = playlists(s).list_request();
    req.get().init_ctx();
    let reply = req.send().promise.await.unwrap();
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        playlists_result::Playlists(l) => l
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p.get_name().unwrap().to_str().unwrap().to_owned(),
                    p.get_count(),
                )
            })
            .collect(),
        playlists_result::Error(e) => panic!("list: {}", err_text(e.unwrap())),
    }
}

async fn move_entry(
    s: &session::Client,
    id: &str,
    entry: &str,
    index: u32,
) -> Result<Info, String> {
    let mut req = playlists(s).move_entry_request();
    req.get().init_ctx();
    req.get().set_id(id);
    req.get().set_entry_id(entry);
    req.get().set_index(index);
    let reply = req.send().promise.await.unwrap();
    info(reply.get().unwrap().get_result().unwrap())
}

async fn remove(s: &session::Client, id: &str, entry: &str) -> Result<Info, String> {
    let mut req = playlists(s).remove_request();
    req.get().init_ctx();
    req.get().set_id(id);
    req.get().init_entry_ids(1).set(0, entry);
    let reply = req.send().promise.await.unwrap();
    info(reply.get().unwrap().get_result().unwrap())
}

async fn delete(s: &session::Client, id: &str) -> Result<(), String> {
    let mut req = playlists(s).delete_request();
    req.get().init_ctx();
    req.get().set_id(id);
    let reply = req.send().promise.await.unwrap();
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        done::Ok(()) => Ok(()),
        done::Error(e) => Err(err_text(e.unwrap())),
    }
}

/// V1584: a playlist made over the native API keeps its order, takes the
/// same song twice, moves and removes one slot by its entry id, and is gone
/// once deleted. Each step is counted.
#[actix_web::test]
async fn a_playlist_round_trips_in_order() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let s = session_for(&client, &fx.user_token).await;
            let (id, name, count) = create(&s, "  Road trip  ", &[SONG_A, SONG_B])
                .await
                .unwrap();
            assert_eq!((name.as_str(), count), ("Road trip", 2));
            assert_eq!(add(&s, &id, &[SONG_A]).await.unwrap().2, 3);
            let got = entries(&s, &id).await.unwrap();
            let items: Vec<u64> = got.iter().map(|e| e.1).collect();
            assert_eq!(items, [SONG_A, SONG_B, SONG_A]);
            // The second Song A to the front, then the first Song A out.
            move_entry(&s, &id, &got[2].0, 0).await.unwrap();
            remove(&s, &id, &got[0].0).await.unwrap();
            let items: Vec<u64> = entries(&s, &id)
                .await
                .unwrap()
                .iter()
                .map(|e| e.1)
                .collect();
            assert_eq!(items, [SONG_A, SONG_B]);
            assert_eq!(list(&s).await, [("Road trip".to_owned(), 2)]);
            delete(&s, &id).await.unwrap();
            assert!(list(&s).await.is_empty());
            assert_eq!(
                entries(&s, &id).await,
                Err("not found: playlist".to_owned())
            );
        })
        .await;
    let n = |action, outcome| {
        counter(
            &snapshotter,
            "pharos_playlist_total",
            &[("action", action), ("outcome", outcome)],
        )
    };
    assert_eq!(n("create", "ok"), 1);
    assert_eq!(n("add", "ok"), 1);
    assert_eq!(n("move", "ok"), 1);
    assert_eq!(n("remove", "ok"), 1);
    assert_eq!(n("delete", "ok"), 1);
    assert_eq!(n("entries", "not_found"), 1);
}

/// Refusals store nothing and name what was wrong: a blank name, a book,
/// and another user's playlist, which reads as one that does not exist.
/// Disarm check: with the owner check in `playlist_for` removed, the guest
/// can read the admin's playlist.
#[actix_web::test]
async fn refusals_store_nothing_and_say_why() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    // A song only in the second library, which the guest may not open.
    fx.state
        .stores
        .put(MediaItem {
            id: HIDDEN_SONG,
            path: "/libB/music/Hidden Song.bin".into(),
            title: "Hidden Song".into(),
            kind: MediaKind::Audio,
            probe: pharos_core::MediaProbe {
                album: Some("Hidden Album".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let guest = session_for(&client, &fx.user_token).await;
            let admin = session_for(&client, &fx.admin_token).await;
            assert_eq!(
                create(&guest, "   ", &[SONG_A]).await,
                Err("invalid: name".to_owned())
            );
            assert_eq!(
                create(&guest, "Books", &[SONG_A, BOOK]).await,
                Err("invalid: items".to_owned())
            );
            assert!(list(&guest).await.is_empty());
            // Only an album expands: a synthetic id that names none (here,
            // nothing at all) is refused, not read as zero songs added.
            let mut req = playlists(&guest).create_request();
            req.get().init_ctx();
            req.get().set_name("Folder");
            req.get().init_items(1).get(0).set_synth(424_242);
            let reply = req.send().promise.await.unwrap();
            assert_eq!(
                info(reply.get().unwrap().get_result().unwrap()),
                Err("invalid: items".to_owned())
            );
            assert!(list(&guest).await.is_empty());
            // An album whose every song the guest may not open adds
            // nothing, so it is refused rather than answered as a change.
            // Only the first library from here on; the song is in the second.
            fx.state
                .stores
                .set_policy(
                    fx.user_id,
                    pharos_core::UserPolicy {
                        enable_all_folders: false,
                        enabled_folders: vec![fx.lib_a_wire.clone()],
                        ..pharos_core::UserPolicy::default()
                    },
                )
                .await
                .unwrap();
            let pharos_jellyfin_api::dto::WireId::Synth(hidden) =
                pharos_jellyfin_api::dto::WireId::parse(&pharos_jellyfin_api::dto::album_id_for(
                    "Hidden Album",
                ))
                .unwrap()
            else {
                panic!("an album id is synthetic");
            };
            let mut req = playlists(&guest).create_request();
            req.get().init_ctx();
            req.get().set_name("Hidden");
            req.get().init_items(1).get(0).set_synth(hidden);
            let reply = req.send().promise.await.unwrap();
            assert_eq!(
                info(reply.get().unwrap().get_result().unwrap()),
                Err("invalid: items".to_owned())
            );
            assert!(list(&guest).await.is_empty());
            let (theirs, _, _) = create(&admin, "Admin's", &[SONG_A]).await.unwrap();
            assert_eq!(
                entries(&guest, &theirs).await,
                Err("not found: playlist".to_owned())
            );
            assert_eq!(
                add(&guest, &theirs, &[SONG_B]).await,
                Err("not found: playlist".to_owned())
            );
            assert_eq!(
                delete(&guest, &theirs).await,
                Err("not found: playlist".to_owned())
            );
            // An unowned playlist (Jellyfin's shared catalog) is no one's
            // here: not readable by a user, not changeable by an admin.
            let shared = fx
                .state
                .stores
                .create_playlist("Shared", None, "Audio", &[SONG_A])
                .await
                .unwrap()
                .wire_id;
            assert_eq!(
                entries(&guest, &shared).await,
                Err("not found: playlist".to_owned())
            );
            assert_eq!(
                add(&admin, &shared, &[SONG_B]).await,
                Err("not found: playlist".to_owned())
            );
            assert!(list(&guest).await.is_empty());
        })
        .await;
    assert_eq!(
        fx.state
            .stores
            .playlist_entries(&theirs_id(&fx).await)
            .await
            .unwrap()
            .len(),
        1
    );
    let n = |action, outcome| {
        counter(
            &snapshotter,
            "pharos_playlist_total",
            &[("action", action), ("outcome", outcome)],
        )
    };
    assert_eq!(n("create", "invalid_name"), 1);
    assert_eq!(n("create", "invalid_items"), 3);
    assert_eq!(n("add", "not_found"), 2);
    let text = logs.text();
    assert!(
        text.contains("playlist call refused")
            && text.contains(&format!("item={BOOK} reason=book"))
            && text.contains("reason=not_album")
            && text.contains("reason=no_visible_songs"),
        "{text}"
    );
}

/// The admin's one playlist, by its wire id.
async fn theirs_id(fx: &Fixture) -> String {
    let owner = fx.admin_id.0.simple().to_string();
    let mine = fx
        .state
        .stores
        .playlists_for_owner(Some(&owner))
        .await
        .unwrap();
    mine.into_iter()
        .find(|p| p.owner_user_id.as_deref() == Some(owner.as_str()))
        .unwrap()
        .wire_id
}

/// A move counts the entries the user sees: with a hidden entry stored
/// first, Move A down still puts A after B. Disarm check: passing `index`
/// to the store unchanged leaves the visible order as it was.
#[actix_web::test]
async fn a_move_counts_only_the_entries_the_user_sees() {
    use pharos_core::{UserPolicy, UserStore as _};
    const HIDDEN: u64 = 7204;
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    fx.state
        .stores
        .put(MediaItem {
            id: HIDDEN,
            path: "/libB/music/Song H.bin".into(),
            title: "Song H".into(),
            kind: MediaKind::Audio,
            ..Default::default()
        })
        .await
        .unwrap();
    pharos_core::LibraryStore::backfill_library_ids(&fx.state.stores)
        .await
        .unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let s = session_for(&connect(&fx), &fx.user_token).await;
            let (id, _, _) = create(&s, "Mixed", &[HIDDEN, SONG_A, SONG_B])
                .await
                .unwrap();
            fx.state
                .stores
                .set_policy(
                    fx.user_id,
                    UserPolicy {
                        enable_all_folders: false,
                        enabled_folders: vec![fx.lib_a_wire.clone()],
                        ..UserPolicy::default()
                    },
                )
                .await
                .unwrap();
            let s = session_for(&connect(&fx), &fx.user_token).await;
            let shown = entries(&s, &id).await.unwrap();
            assert_eq!(
                shown.iter().map(|e| e.1).collect::<Vec<_>>(),
                [SONG_A, SONG_B]
            );
            move_entry(&s, &id, &shown[0].0, 1).await.unwrap();
            let after: Vec<u64> = entries(&s, &id)
                .await
                .unwrap()
                .iter()
                .map(|e| e.1)
                .collect();
            assert_eq!(after, [SONG_B, SONG_A]);
        })
        .await;
}
