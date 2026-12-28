//! FR-906 (ADR-0170): a film's extras are listed under SpecialFeatures and
//! LocalTrailers, never in a listing or a search (V1606), and a restricted
//! viewer sees an extra exactly when they may see its owner (V1608).

use actix_web::test;
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use pharos_core::UserStore as _;
use pharos_core::{ExtraKind, ExtraOf, MediaItem, MediaKind, MediaStore as _, UserPolicy};

use crate::common::{build_app, seed_rich};

const TRAILER: u64 = 900;
const FEATURETTE: u64 = 901;

fn extra(id: u64, path: &str, title: &str, kind: ExtraKind) -> MediaItem {
    MediaItem {
        id,
        path: path.into(),
        title: title.into(),
        kind: MediaKind::Movie,
        extra: Some(ExtraOf {
            kind,
            owner_folder: "/libA".into(),
            owner_stem: Some("rich-movie".into()),
        }),
        ..Default::default()
    }
}

/// Writes an extra as a scan does: put, then stamped seen. A row the scan
/// has not stamped (or one marked to be read again) is withheld from a
/// restricted viewer (V1607).
async fn put_extra(stores: &pharos_server::state::Stores, item: MediaItem) {
    let id = item.id;
    stores.put(item).await.unwrap();
    stores.mark_seen(id, 1, 1_700_000_000, 1024).await.unwrap();
}

fn ids(body: &serde_json::Value) -> Vec<u64> {
    let list = body.get("Items").unwrap_or(body);
    list.as_array()
        .unwrap()
        .iter()
        .map(|i| pharos_jellyfin_api::dto::parse_item_id(i["Id"].as_str().unwrap()).unwrap())
        .collect()
}

fn owner_hidden(snap: &pharos_test_metrics::CumulativeSnapshotter) -> u64 {
    snap.snapshot()
        .into_vec()
        .into_iter()
        .filter(|(k, ..)| {
            k.key().name() == "pharos_item_access_denied_total"
                && k.key()
                    .labels()
                    .any(|l| l.key() == "reason" && l.value() == "owner_hidden")
        })
        .map(|(.., v)| match v {
            DebugValue::Counter(n) => n,
            _ => 0,
        })
        .sum()
}

#[actix_web::test]
async fn a_films_extras_are_on_its_page_and_nowhere_else() {
    let f = seed_rich().await;
    // Featurette before trailer in id and title order: the trailer still
    // comes first.
    put_extra(
        &f.state.stores,
        extra(
            FEATURETTE,
            "/libA/A look-featurette.mkv",
            "A look",
            ExtraKind::Featurette,
        ),
    )
    .await;
    put_extra(
        &f.state.stores,
        extra(TRAILER, "/libA/Trailers/Zed.mkv", "Zed", ExtraKind::Trailer),
    )
    .await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let get = |uri: String| {
        test::TestRequest::get()
            .uri(&uri)
            .insert_header((
                "Authorization",
                format!("MediaBrowser Token=\"{}\"", f.admin_token),
            ))
            .to_request()
    };

    let body: serde_json::Value = test::call_and_read_body_json(
        &app,
        get(format!("/Items/{}/SpecialFeatures", f.rich_item_id)),
    )
    .await;
    assert_eq!(ids(&body), [TRAILER, FEATURETTE]);
    assert_eq!(body[0]["ExtraType"], "Trailer");
    assert_eq!(body[1]["ExtraType"], "Featurette");

    let uid = f.admin_id.0.simple();
    let body: serde_json::Value = test::call_and_read_body_json(
        &app,
        get(format!(
            "/Users/{uid}/Items/{}/LocalTrailers",
            f.rich_item_id
        )),
    )
    .await;
    assert_eq!(ids(&body), [TRAILER]);

    // V1606: no listing or search shows them.
    for uri in [
        "/Items?Recursive=true".to_string(),
        "/Items?Recursive=true&SearchTerm=Zed".to_string(),
        format!("/Users/{uid}/Items/Latest"),
    ] {
        let body: serde_json::Value = test::call_and_read_body_json(&app, get(uri.clone())).await;
        let got = ids(&body);
        assert!(
            !got.contains(&TRAILER) && !got.contains(&FEATURETTE),
            "{uri} listed an extra: {got:?}"
        );
    }
    // Named by id, an extra is reachable: its own page opens.
    let resp = test::call_service(&app, get(format!("/Items/{TRAILER}"))).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn a_restricted_viewer_sees_an_extra_exactly_when_they_see_its_film() {
    let recorder = DebuggingRecorder::new();
    let snap = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    put_extra(
        &f.state.stores,
        extra(TRAILER, "/libA/Trailers/Zed.mkv", "Zed", ExtraKind::Trailer),
    )
    .await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let get = |uri: String| {
        test::TestRequest::get()
            .uri(&uri)
            .insert_header((
                "Authorization",
                format!("MediaBrowser Token=\"{}\"", f.user_token),
            ))
            .to_request()
    };

    // The film (PG-13) is allowed and unrated items are hidden: the unrated
    // trailer is still the film's, so it shows.
    let policy = UserPolicy {
        max_parental_rating: Some(13),
        block_unrated_items: vec!["Movie".into()],
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
    let resp = test::call_service(&app, get(format!("/Items/{TRAILER}"))).await;
    assert_eq!(resp.status(), 200, "the film is allowed, so is its trailer");
    let body: serde_json::Value = test::call_and_read_body_json(
        &app,
        get(format!("/Items/{}/SpecialFeatures", f.rich_item_id)),
    )
    .await;
    assert_eq!(ids(&body), [TRAILER]);

    // Below the film's rating: the trailer goes with it, though it carries no
    // rating of its own that the cap would catch.
    let policy = UserPolicy {
        max_parental_rating: Some(7),
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
    let before = owner_hidden(&snap);
    let resp = test::call_service(&app, get(format!("/Items/{TRAILER}"))).await;
    assert_eq!(resp.status(), 404);
    assert_eq!(owner_hidden(&snap), before + 1);
    let resp = test::call_service(
        &app,
        get(format!("/Items/{}/SpecialFeatures", f.rich_item_id)),
    )
    .await;
    assert_eq!(resp.status(), 404, "the owner itself is withheld");
}

/// V1608 — an extra named by id in a listing (`/Items?Ids=`) or held in a
/// playlist is judged by its owner too, not by its own empty rating: shown
/// with the film, hidden with it, and counted honestly either way.
#[actix_web::test]
async fn named_and_playlisted_extras_follow_their_film_for_a_restricted_viewer() {
    let f = seed_rich().await;
    put_extra(
        &f.state.stores,
        extra(TRAILER, "/libA/Trailers/Zed.mkv", "Zed", ExtraKind::Trailer),
    )
    .await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let auth = (
        "Authorization",
        format!("MediaBrowser Token=\"{}\"", f.user_token),
    );
    let get = |uri: String| {
        test::TestRequest::get()
            .uri(&uri)
            .insert_header(auth.clone())
            .to_request()
    };
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&format!(
                "/Playlists?Name=Mix&Ids={TRAILER},{}&MediaType=Video",
                f.rich_item_id
            ))
            .insert_header(auth.clone())
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let created: serde_json::Value = test::read_body_json(resp).await;
    let pid = created["Id"].as_str().unwrap().to_string();
    let named = format!("/Items?Ids={TRAILER}");
    let playlist = format!("/Playlists/{pid}/Items");

    // The film is allowed and unrated items are blocked: the unrated trailer
    // still shows, as its film does.
    let policy = UserPolicy {
        max_parental_rating: Some(13),
        block_unrated_items: vec!["Movie".into()],
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
    let body: serde_json::Value = test::call_and_read_body_json(&app, get(named.clone())).await;
    assert_eq!(ids(&body), [TRAILER], "named, with its film allowed");
    assert_eq!(body["TotalRecordCount"], 1);
    let body: serde_json::Value = test::call_and_read_body_json(&app, get(playlist.clone())).await;
    assert!(ids(&body).contains(&TRAILER), "playlisted: {body}");

    // Unrated items allowed, the film above the cap: the trailer's own empty
    // rating must not let it through.
    let policy = UserPolicy {
        max_parental_rating: Some(7),
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
    let body: serde_json::Value = test::call_and_read_body_json(&app, get(named.clone())).await;
    assert!(ids(&body).is_empty(), "named, film hidden: {body}");
    assert_eq!(body["TotalRecordCount"], 0);
    let body: serde_json::Value = test::call_and_read_body_json(&app, get(playlist.clone())).await;
    assert!(
        !ids(&body).contains(&TRAILER),
        "playlisted, film hidden: {body}"
    );

    // A tag allow-list the film meets: the untagged trailer is the film's,
    // so it is found by id too; one the film does not meet hides both.
    for (tag, shown) in [("award-winner", true), ("no-such-tag", false)] {
        let policy = UserPolicy {
            allowed_tags: vec![tag.into()],
            ..UserPolicy::default()
        };
        f.state.stores.set_policy(f.user_id, policy).await.unwrap();
        let body: serde_json::Value = test::call_and_read_body_json(&app, get(named.clone())).await;
        assert_eq!(
            ids(&body).contains(&TRAILER),
            shown,
            "allow-list {tag}: {body}"
        );
        assert_eq!(
            body["TotalRecordCount"],
            u64::from(shown),
            "allow-list {tag}"
        );
        let body: serde_json::Value =
            test::call_and_read_body_json(&app, get(playlist.clone())).await;
        assert_eq!(
            ids(&body).contains(&TRAILER),
            shown,
            "playlist, allow-list {tag}"
        );
    }
}

/// The sqlite pool behind the fixture, to break a table under a check.
fn pool(f: &crate::common::Fixture) -> &sqlx::SqlitePool {
    #[cfg(feature = "postgres")]
    let sqlite = match &f.state.stores {
        pharos_store_sqlx::any::AnyStore::Sqlite(s) => s,
        pharos_store_sqlx::any::AnyStore::Postgres(_) => panic!("the fixture is sqlite"),
    };
    #[cfg(not(feature = "postgres"))]
    let sqlite = &f.state.stores;
    sqlite.pool()
}

/// A store that cannot answer withholds an extra as unavailable, never
/// serves it on its own empty rating nor calls it hidden for good: the item
/// read failing (with the policy query still working), then the owner
/// query failing.
#[actix_web::test]
async fn an_extra_whose_checks_cannot_be_read_is_unavailable() {
    use pharos_server::services::access::{check_item, ItemHidden};
    let f = seed_rich().await;
    put_extra(
        &f.state.stores,
        extra(TRAILER, "/libA/Trailers/Zed.mkv", "Zed", ExtraKind::Trailer),
    )
    .await;
    async fn user(f: &crate::common::Fixture, policy: UserPolicy) -> pharos_core::User {
        f.state.stores.set_policy(f.user_id, policy).await.unwrap();
        pharos_server::services::auth::user_for_token(&f.state.stores, &f.user_token)
            .await
            .unwrap()
    }

    // The owner query fails (its tag scope reads a missing table) while the
    // item reads fine.
    let tagged = user(
        &f,
        UserPolicy {
            blocked_tags: vec!["x".into()],
            ..UserPolicy::default()
        },
    )
    .await;
    sqlx::query("ALTER TABLE item_tags RENAME TO item_tags_gone")
        .execute(pool(&f))
        .await
        .unwrap();
    let got = check_item(&f.state, &tagged, TRAILER, "item").await;
    assert!(matches!(got, Err(ItemHidden::Unavailable(_))), "{got:?}");
    sqlx::query("ALTER TABLE item_tags_gone RENAME TO item_tags")
        .execute(pool(&f))
        .await
        .unwrap();
    assert_eq!(
        check_item(&f.state, &tagged, TRAILER, "item").await,
        Ok(()),
        "with the table back, the film's trailer shows"
    );

    // The item read fails (a row it cannot decode) while the policy query,
    // which reads only ids, still works: withheld, not judged on its row.
    let capped = user(
        &f,
        UserPolicy {
            max_parental_rating: Some(7),
            ..UserPolicy::default()
        },
    )
    .await;
    let mut conn = pool(&f).acquire().await.unwrap();
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::query("UPDATE media_items SET kind = 'Bogus' WHERE id = ?")
        .bind(TRAILER as i64)
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    let got = check_item(&f.state, &capped, TRAILER, "item").await;
    assert!(matches!(got, Err(ItemHidden::Unavailable(_))), "{got:?}");
}

/// A playlist whose check on what it holds cannot finish (the owner query
/// failing after the playlist and its entries were read) answers
/// unavailable, not missing, and opens again once the store recovers.
#[actix_web::test]
async fn a_playlist_whose_owner_check_fails_is_unavailable_not_missing() {
    use pharos_server::services::playlists::{create, entries, PlaylistError};
    let f = seed_rich().await;
    put_extra(
        &f.state.stores,
        extra(TRAILER, "/libA/Trailers/Zed.mkv", "Zed", ExtraKind::Trailer),
    )
    .await;
    f.state
        .stores
        .set_policy(
            f.user_id,
            UserPolicy {
                blocked_tags: vec!["x".into()],
                ..UserPolicy::default()
            },
        )
        .await
        .unwrap();
    let user = pharos_server::services::auth::user_for_token(&f.state.stores, &f.user_token)
        .await
        .unwrap();
    let made = create(
        &f.state,
        &user,
        "Mix",
        &[pharos_jellyfin_api::dto::WireId::Real(TRAILER)],
    )
    .await
    .unwrap();
    let id = made.playlist.wire_id.clone();
    let held = |got: Vec<(String, MediaItem, pharos_core::UserItemData)>| {
        got.into_iter().map(|e| e.1.id).collect::<Vec<_>>()
    };
    assert_eq!(
        held(entries(&f.state, &user, &id).await.unwrap()),
        [TRAILER]
    );

    sqlx::query("ALTER TABLE item_tags RENAME TO item_tags_gone")
        .execute(pool(&f))
        .await
        .unwrap();
    let got = entries(&f.state, &user, &id).await;
    assert!(matches!(got, Err(PlaylistError::Store(_))), "{got:?}");
    sqlx::query("ALTER TABLE item_tags_gone RENAME TO item_tags")
        .execute(pool(&f))
        .await
        .unwrap();
    assert_eq!(
        held(entries(&f.state, &user, &id).await.unwrap()),
        [TRAILER],
        "opens again once the store answers"
    );
}

/// An extra marked to be read again (a move whose new folder could not be
/// classified, so its row still names the owner it had before) is withheld
/// from a restricted viewer, by id and in a named list, until the re-probe
/// lands (V1607, V1608).
#[actix_web::test]
async fn an_extra_waiting_to_be_classified_again_is_withheld() {
    // A parental cap, and a policy that restricts only libraries.
    withheld_while_marked(false).await;
    withheld_while_marked(true).await;
}

async fn withheld_while_marked(library_only: bool) {
    use pharos_server::services::access::{check_item, ItemHidden};
    let f = seed_rich().await;
    put_extra(
        &f.state.stores,
        extra(TRAILER, "/libA/Trailers/Zed.mkv", "Zed", ExtraKind::Trailer),
    )
    .await;
    // Placed in its library, as a scan does.
    pharos_core::LibraryStore::backfill_library_ids(&f.state.stores)
        .await
        .unwrap();
    f.state
        .stores
        .set_policy(
            f.user_id,
            if library_only {
                UserPolicy {
                    enable_all_folders: false,
                    enabled_folders: vec![f.lib_a_wire.clone()],
                    ..UserPolicy::default()
                }
            } else {
                UserPolicy {
                    max_parental_rating: Some(13),
                    ..UserPolicy::default()
                }
            },
        )
        .await
        .unwrap();
    let user = pharos_server::services::auth::user_for_token(&f.state.stores, &f.user_token)
        .await
        .unwrap();
    let app = test::init_service(build_app(f.state.clone())).await;
    let named = || {
        test::TestRequest::get()
            .uri(&format!("/Items?Ids={TRAILER}"))
            .insert_header((
                "Authorization",
                format!("MediaBrowser Token=\"{}\"", f.user_token),
            ))
            .to_request()
    };
    assert_eq!(check_item(&f.state, &user, TRAILER, "item").await, Ok(()));
    let body: serde_json::Value = test::call_and_read_body_json(&app, named()).await;
    assert_eq!(ids(&body), [TRAILER]);

    // A playlist holding it, as a list read outside a `MediaQuery`.
    let auth = (
        "Authorization",
        format!("MediaBrowser Token=\"{}\"", f.user_token),
    );
    let created: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri(&format!(
                "/Playlists?Name=Mix&Ids={TRAILER},{}&MediaType=Video",
                f.rich_item_id
            ))
            .insert_header(auth.clone())
            .to_request(),
    )
    .await;
    let playlist = format!("/Playlists/{}/Items", created["Id"].as_str().unwrap());
    let in_playlist = || async {
        let body: serde_json::Value = test::call_and_read_body_json(
            &app,
            test::TestRequest::get()
                .uri(&playlist)
                .insert_header(auth.clone())
                .to_request(),
        )
        .await;
        ids(&body).contains(&TRAILER)
    };
    assert!(
        in_playlist().await,
        "library_only={library_only}: playlisted"
    );

    f.state.stores.mark_for_reprobe(TRAILER, 2).await.unwrap();
    assert!(
        !in_playlist().await,
        "library_only={library_only}: playlisted while marked"
    );
    let got = check_item(&f.state, &user, TRAILER, "item").await;
    assert!(matches!(got, Err(ItemHidden::Unavailable(_))), "{got:?}");
    let body: serde_json::Value = test::call_and_read_body_json(&app, named()).await;
    assert!(ids(&body).is_empty(), "named while marked: {body}");
    // ...nor on its owner's page: SpecialFeatures, LocalTrailers, and the
    // shared service the native title detail reads.
    let film_wire = pharos_jellyfin_api::dto::wire_item_id(f.rich_item_id);
    let owner_lists = || async {
        let uid = f.user_id.0.simple();
        let mut lists = Vec::new();
        for uri in [
            format!("/Items/{}/SpecialFeatures", f.rich_item_id),
            format!("/Users/{uid}/Items/{}/LocalTrailers", f.rich_item_id),
        ] {
            let body: serde_json::Value = test::call_and_read_body_json(
                &app,
                test::TestRequest::get()
                    .uri(&uri)
                    .insert_header((
                        "Authorization",
                        format!("MediaBrowser Token=\"{}\"", f.user_token),
                    ))
                    .to_request(),
            )
            .await;
            lists.push(ids(&body));
        }
        let native = pharos_server::services::extras::extras_of(&f.state, &user, &film_wire)
            .await
            .unwrap();
        lists.push(native.iter().map(|i| i.id).collect());
        lists
    };
    for (i, list) in owner_lists().await.into_iter().enumerate() {
        assert!(
            list.is_empty(),
            "library_only={library_only}: owner list {i} while marked: {list:?}"
        );
    }

    f.state
        .stores
        .mark_seen(TRAILER, 3, 1_700_000_000, 1024)
        .await
        .unwrap();
    assert_eq!(check_item(&f.state, &user, TRAILER, "item").await, Ok(()));
    for (i, list) in owner_lists().await.into_iter().enumerate() {
        assert_eq!(list, [TRAILER], "owner list {i} once read again");
    }
    // ...and named, and playlisted, again: withheld only while marked.
    let body: serde_json::Value = test::call_and_read_body_json(&app, named()).await;
    assert_eq!(ids(&body), [TRAILER], "named once read again");
    assert_eq!(body["TotalRecordCount"], 1, "counted once read again");
    assert!(
        in_playlist().await,
        "library_only={library_only}: playlisted once read again"
    );
}

/// V1607 — an ordinary film moved into an extras folder reads as a film
/// until its re-probe lands. Marked, it is withheld from a restricted viewer
/// by id, by name, in a listing and in a playlist, under a parental cap and
/// under a library-only policy; read again, it is back.
#[actix_web::test]
async fn a_film_waiting_to_be_classified_again_is_withheld() {
    for library_only in [false, true] {
        film_withheld_while_marked(library_only).await;
    }
}

async fn film_withheld_while_marked(library_only: bool) {
    use pharos_server::services::access::{check_item, ItemHidden};
    let f = seed_rich().await;
    let film = f.rich_item_id;
    f.state
        .stores
        .mark_seen(film, 1, 1_700_000_000, 1024)
        .await
        .unwrap();
    f.state
        .stores
        .set_policy(
            f.user_id,
            if library_only {
                UserPolicy {
                    enable_all_folders: false,
                    enabled_folders: vec![f.lib_a_wire.clone()],
                    ..UserPolicy::default()
                }
            } else {
                UserPolicy {
                    max_parental_rating: Some(13),
                    ..UserPolicy::default()
                }
            },
        )
        .await
        .unwrap();
    let user = pharos_server::services::auth::user_for_token(&f.state.stores, &f.user_token)
        .await
        .unwrap();
    let app = test::init_service(build_app(f.state.clone())).await;
    let auth = (
        "Authorization",
        format!("MediaBrowser Token=\"{}\"", f.user_token),
    );
    let created: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri(&format!("/Playlists?Name=Mix&Ids={film}&MediaType=Video"))
            .insert_header(auth.clone())
            .to_request(),
    )
    .await;
    let playlist = format!("/Playlists/{}/Items", created["Id"].as_str().unwrap());
    let seen = || async {
        let mut lists = Vec::new();
        for uri in [
            format!("/Items?Ids={film}"),
            "/Items?Recursive=true&IncludeItemTypes=Movie".to_string(),
            playlist.clone(),
        ] {
            let body: serde_json::Value = test::call_and_read_body_json(
                &app,
                test::TestRequest::get()
                    .uri(&uri)
                    .insert_header(auth.clone())
                    .to_request(),
            )
            .await;
            lists.push(ids(&body).contains(&film));
        }
        lists
    };
    assert_eq!(check_item(&f.state, &user, film, "item").await, Ok(()));
    assert_eq!(
        seen().await,
        [true, true, true],
        "library_only={library_only}"
    );

    // Moved into an extras folder: the row is rebound and marked, and still
    // reads as an ordinary film until the re-probe.
    f.state.stores.mark_for_reprobe(film, 2).await.unwrap();
    let got = check_item(&f.state, &user, film, "item").await;
    assert!(matches!(got, Err(ItemHidden::Unavailable(_))), "{got:?}");
    assert_eq!(
        seen().await,
        [false, false, false],
        "library_only={library_only}: by name, listed, playlisted while marked"
    );

    f.state
        .stores
        .mark_seen(film, 3, 1_700_000_000, 1024)
        .await
        .unwrap();
    assert_eq!(check_item(&f.state, &user, film, "item").await, Ok(()));
    assert_eq!(
        seen().await,
        [true, true, true],
        "library_only={library_only}: read again"
    );
}

/// V1608 — a delivery route judges the row it loaded, not only the one its
/// earlier check read: a row loaded as a hidden film's extra, or marked to be
/// read again, is refused though the check before the load passed.
#[actix_web::test]
async fn a_delivery_judges_the_row_it_loaded() {
    use pharos_server::services::access::{check_item, check_loaded, ItemHidden};
    let f = seed_rich().await;
    let film = f.rich_item_id;
    f.state
        .stores
        .mark_seen(film, 1, 1_700_000_000, 1024)
        .await
        .unwrap();
    // The film (PG-13) is hidden; the ordinary row in libB is unrated and
    // allowed.
    f.state
        .stores
        .set_policy(
            f.user_id,
            UserPolicy {
                max_parental_rating: Some(7),
                ..UserPolicy::default()
            },
        )
        .await
        .unwrap();
    let user = pharos_server::services::auth::user_for_token(&f.state.stores, &f.user_token)
        .await
        .unwrap();
    let other = f.other_item_id;
    assert_eq!(check_item(&f.state, &user, other, "stream").await, Ok(()));
    let loaded = pharos_core::MediaStore::get(&f.state.stores, other)
        .await
        .unwrap();
    assert_eq!(
        check_loaded(&f.state, &user, &loaded, "stream").await,
        Ok(())
    );

    // Loaded after a move made it the hidden film's trailer.
    let mut moved = loaded.clone();
    moved.extra = Some(ExtraOf {
        kind: ExtraKind::Trailer,
        owner_folder: "/libA".into(),
        owner_stem: Some("rich-movie".into()),
    });
    assert_eq!(
        check_loaded(&f.state, &user, &moved, "stream").await,
        Err(ItemHidden::OwnerHidden)
    );

    // Loaded after a move marked it to be read again.
    f.state
        .stores
        .mark_seen(other, 1, 1_700_000_000, 1024)
        .await
        .unwrap();
    f.state.stores.mark_for_reprobe(other, 2).await.unwrap();
    let got = check_loaded(&f.state, &user, &loaded, "stream").await;
    assert!(matches!(got, Err(ItemHidden::Unavailable(_))), "{got:?}");
}

/// V1608 — a show's extras page lists an extra named after a film in the
/// same folder only when the viewer may see that film: the named film owns
/// it, as a direct read of the extra judges it.
#[actix_web::test]
async fn a_shows_page_leaves_out_a_hidden_films_named_extra() {
    let f = seed_rich().await;
    // An unrated episode of a show filed in the film's folder.
    f.state
        .stores
        .put(MediaItem {
            id: 300,
            path: "/libA/show-s01e01.mkv".into(),
            title: "Pilot".into(),
            kind: MediaKind::Episode,
            series: Some(pharos_core::SeriesInfo {
                series_name: "The Show".into(),
                season_number: Some(1),
                episode_number: Some(1),
                series_folder: Some("/libA".into()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    pharos_core::LibraryStore::backfill_library_ids(&f.state.stores)
        .await
        .unwrap();
    put_extra(
        &f.state.stores,
        extra(
            TRAILER,
            "/libA/Trailers/rich-movie.mkv",
            "Zed",
            ExtraKind::Trailer,
        ),
    )
    .await;
    let mut unnamed = extra(
        FEATURETTE,
        "/libA/Featurettes/Making.mkv",
        "Making",
        ExtraKind::Featurette,
    );
    if let Some(x) = unnamed.extra.as_mut() {
        x.owner_stem = None;
    }
    put_extra(&f.state.stores, unnamed).await;
    let show = pharos_jellyfin_api::dto::series_id_for_key(Some("/libA"), "The Show");
    let user = |cap: i32| {
        let f = &f;
        async move {
            f.state
                .stores
                .set_policy(
                    f.user_id,
                    UserPolicy {
                        max_parental_rating: Some(cap),
                        ..UserPolicy::default()
                    },
                )
                .await
                .unwrap();
            pharos_server::services::auth::user_for_token(&f.state.stores, &f.user_token)
                .await
                .unwrap()
        }
    };
    let listed = |user: pharos_core::User| {
        let f = &f;
        let show = show.clone();
        async move {
            let mut got: Vec<u64> =
                pharos_server::services::extras::extras_of(&f.state, &user, &show)
                    .await
                    .unwrap()
                    .iter()
                    .map(|i| i.id)
                    .collect();
            got.sort_unstable();
            got
        }
    };
    // The film (PG-13) allowed: both the show's.
    assert_eq!(listed(user(13).await).await, [TRAILER, FEATURETTE]);
    // The film hidden: its named trailer goes; the show's own featurette stays.
    assert_eq!(listed(user(7).await).await, [FEATURETTE]);
}

/// V1606 — a listing that named no ids leaves every extra out, also when a
/// picked row is made an extra between the pick and the read of the page.
#[actix_web::test]
async fn a_row_made_an_extra_after_an_unnamed_random_pick_is_left_out() {
    use pharos_server::services::library::{query_pausing_random_page, ItemQuery};
    let f = seed_rich().await;
    f.state
        .stores
        .set_policy(
            f.user_id,
            // Libraries only: no parental or tag scope, which would leave
            // out an extra nobody vetted on its own.
            UserPolicy {
                enable_all_folders: false,
                enabled_folders: vec![f.lib_a_wire.clone(), f.lib_b_wire.clone()],
                ..UserPolicy::default()
            },
        )
        .await
        .unwrap();
    let user = pharos_server::services::auth::user_for_token(&f.state.stores, &f.user_token)
        .await
        .unwrap();
    let film = f.rich_item_id;
    let q = ItemQuery {
        sort_by: Some("Random".into()),
        ..ItemQuery::default()
    };
    let ids = |page: &pharos_server::services::library::QueryPage| {
        page.items.iter().map(|i| i.id).collect::<Vec<_>>()
    };
    let page = query_pausing_random_page(&f.state, &user, None, &q, Box::pin(async {}))
        .await
        .unwrap();
    assert!(ids(&page).contains(&film), "picked: {:?}", ids(&page));

    // The pause: the film becomes the trailer of a film the viewer may see.
    let stores = f.state.stores.clone();
    let between = Box::pin(async move {
        let mut row = pharos_core::MediaStore::get(&stores, film).await.unwrap();
        row.extra = Some(ExtraOf {
            kind: ExtraKind::Trailer,
            owner_folder: "/libB".into(),
            owner_stem: None,
        });
        put_extra(&stores, row).await;
    });
    let page = query_pausing_random_page(&f.state, &user, None, &q, between)
        .await
        .unwrap();
    assert!(
        !ids(&page).contains(&film),
        "an extra in a listing that named no ids: {:?}",
        ids(&page)
    );
}

/// A playlist longer than one id query (500) keeps the extras whose film the
/// restricted viewer may see, as a short one does.
#[actix_web::test]
async fn a_long_playlist_keeps_an_allowed_extra() {
    let f = seed_rich().await;
    put_extra(
        &f.state.stores,
        extra(TRAILER, "/libA/Trailers/Zed.mkv", "Zed", ExtraKind::Trailer),
    )
    .await;
    let filler: Vec<u64> = (20_000..20_510).collect();
    for id in &filler {
        f.state
            .stores
            .put(MediaItem {
                id: *id,
                path: format!("/libA/filler-{id}.mkv").into(),
                title: format!("Filler {id}"),
                kind: MediaKind::Movie,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let app = test::init_service(build_app(f.state.clone())).await;
    let auth = (
        "Authorization",
        format!("MediaBrowser Token=\"{}\"", f.user_token),
    );
    let mut all = vec![TRAILER, f.rich_item_id];
    all.extend(&filler);
    let list = all.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&format!("/Playlists?Name=Long&Ids={list}&MediaType=Video"))
            .insert_header(auth.clone())
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let created: serde_json::Value = test::read_body_json(resp).await;
    let pid = created["Id"].as_str().unwrap().to_string();
    f.state
        .stores
        .set_policy(
            f.user_id,
            UserPolicy {
                max_parental_rating: Some(13),
                ..UserPolicy::default()
            },
        )
        .await
        .unwrap();
    let body: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::get()
            .uri(&format!("/Playlists/{pid}/Items?Limit=1000"))
            .insert_header(auth)
            .to_request(),
    )
    .await;
    let got = ids(&body);
    assert!(got.len() > 500, "the playlist is long: {}", got.len());
    assert!(got.contains(&TRAILER), "the film's trailer stays");
}

/// A random-sorted `Ids=` listing reads its rows through the scope it picked
/// them under: an extra given another owner between the pick and the read
/// is not served on the verdict of the owner it had (V1608). Driven through
/// the listing itself, paused in that window.
#[actix_web::test]
async fn a_random_page_is_read_under_the_scope_it_was_picked_in() {
    use pharos_server::services::library::{query_pausing_random_page, ItemQuery};
    let f = seed_rich().await;
    put_extra(
        &f.state.stores,
        extra(TRAILER, "/libA/Trailers/Zed.mkv", "Zed", ExtraKind::Trailer),
    )
    .await;
    f.state
        .stores
        .set_policy(
            f.user_id,
            UserPolicy {
                max_parental_rating: Some(13),
                block_unrated_items: vec!["Movie".into()],
                ..UserPolicy::default()
            },
        )
        .await
        .unwrap();
    let user = pharos_server::services::auth::user_for_token(&f.state.stores, &f.user_token)
        .await
        .unwrap();
    let q = ItemQuery {
        ids: Some(TRAILER.to_string()),
        sort_by: Some("Random".into()),
        ..ItemQuery::default()
    };
    let ids = |page: &pharos_server::services::library::QueryPage| {
        page.items.iter().map(|i| i.id).collect::<Vec<_>>()
    };
    let page = query_pausing_random_page(&f.state, &user, None, &q, Box::pin(async {}))
        .await
        .unwrap();
    assert_eq!(ids(&page), [TRAILER], "its film is allowed");

    // The pause: the trailer moves to another film's folder after the pick.
    let stores = f.state.stores.clone();
    let between = Box::pin(async move {
        let mut moved = extra(TRAILER, "/libB/Trailers/Zed.mkv", "Zed", ExtraKind::Trailer);
        if let Some(x) = moved.extra.as_mut() {
            x.owner_folder = "/libB".into();
        }
        put_extra(&stores, moved).await;
    });
    let page = query_pausing_random_page(&f.state, &user, None, &q, between)
        .await
        .unwrap();
    assert!(
        page.items.is_empty(),
        "served on the old owner's verdict: {:?}",
        ids(&page)
    );
}

/// A named ordinary row that becomes the extra of a hidden owner after the
/// named extras were vetted is left out: it is on no vetted entry, so the
/// scope leaves it out as an unjudged extra. Through the sorted listing and
/// the random one, each paused in that window.
#[actix_web::test]
async fn a_row_made_a_hidden_owners_extra_after_vetting_is_left_out() {
    use pharos_server::services::library::{query_pausing_random_page, ItemQuery};
    for sort in [None, Some("Random")] {
        let f = seed_rich().await;
        f.state
            .stores
            .set_policy(
                f.user_id,
                UserPolicy {
                    max_parental_rating: Some(13),
                    block_unrated_items: vec!["Movie".into()],
                    ..UserPolicy::default()
                },
            )
            .await
            .unwrap();
        let user = pharos_server::services::auth::user_for_token(&f.state.stores, &f.user_token)
            .await
            .unwrap();
        let film = f.rich_item_id;
        let q = ItemQuery {
            ids: Some(film.to_string()),
            sort_by: sort.map(str::to_string),
            ..ItemQuery::default()
        };
        let page = query_pausing_random_page(&f.state, &user, None, &q, Box::pin(async {}))
            .await
            .unwrap();
        assert_eq!(
            page.items.iter().map(|i| i.id).collect::<Vec<_>>(),
            [film],
            "{sort:?}: an allowed film, as named"
        );

        // The pause: after vetting, the row becomes an extra of a folder
        // holding nothing the viewer may see.
        let stores = f.state.stores.clone();
        let between = Box::pin(async move {
            let mut row = pharos_core::MediaStore::get(&stores, film).await.unwrap();
            row.extra = Some(ExtraOf {
                kind: ExtraKind::Trailer,
                owner_folder: "/libHidden".into(),
                owner_stem: None,
            });
            put_extra(&stores, row).await;
        });
        let page = query_pausing_random_page(&f.state, &user, None, &q, between)
            .await
            .unwrap();
        assert!(
            page.items.is_empty(),
            "{sort:?}: served as an extra nobody judged: {:?}",
            page.items.iter().map(|i| i.id).collect::<Vec<_>>()
        );
        assert_eq!(page.total, 0, "{sort:?}: total");
    }
}

/// An unlimited random listing of more rows than one statement can bind
/// (SQLite allows 32,766) is read in chunks under the viewer's scope, not
/// in one statement that fails.
#[actix_web::test]
async fn an_unlimited_random_listing_past_the_bind_limit_is_served() {
    use pharos_server::services::library::{query_pausing_random_page, ItemQuery};
    let f = seed_rich().await;
    let many: Vec<MediaItem> = (40_000..73_000u64)
        .map(|id| MediaItem {
            id,
            path: format!("/libA/many/{id}.mkv").into(),
            title: format!("Many {id}"),
            kind: MediaKind::Movie,
            ..Default::default()
        })
        .collect();
    pharos_core::MediaStore::put_batch(&f.state.stores, &many)
        .await
        .unwrap();
    f.state
        .stores
        .set_policy(
            f.user_id,
            UserPolicy {
                max_parental_rating: Some(13),
                ..UserPolicy::default()
            },
        )
        .await
        .unwrap();
    let user = pharos_server::services::auth::user_for_token(&f.state.stores, &f.user_token)
        .await
        .unwrap();
    let q = ItemQuery {
        sort_by: Some("Random".into()),
        ..ItemQuery::default()
    };
    let page = query_pausing_random_page(&f.state, &user, None, &q, Box::pin(async {}))
        .await
        .unwrap();
    assert!(
        page.items.len() > 33_000,
        "every unrated film the cap allows: {}",
        page.items.len()
    );
    assert_eq!(page.total as usize, page.items.len());
}
