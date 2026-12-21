#![allow(clippy::unwrap_used, clippy::expect_used)]

use actix_web::{test, web, App};
use pharos_core::{
    MediaItem, MediaKind, MediaStore, SecretString, TokenStore, UserId, UserPolicy, UserRecord,
    UserStore,
};
use pharos_server::{
    api::jellyfin,
    auth::BuiltinAuth,
    middleware::LowercasePath,
    state::{AppState, Stores},
};

async fn seed() -> (web::Data<AppState>, String, UserId) {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("hunter2")).unwrap();
    let uid = UserId::new();
    stores
        .create(UserRecord {
            id: uid,
            name: "ali".into(),
            password_hash: hash,
            policy: UserPolicy {
                admin: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let token = stores.issue(uid, "test").await.unwrap();

    for (i, k) in [
        MediaKind::Movie,
        MediaKind::Audio,
        MediaKind::Episode,
        MediaKind::Movie,
    ]
    .iter()
    .enumerate()
    {
        stores
            .put(MediaItem {
                id: (100 + i) as u64,
                path: format!("/m/{i}.x").into(),
                title: format!("title-{i}"),
                kind: *k,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "test".into()));
    (state, token.0.expose().to_string(), uid)
}

fn build_app(
    state: web::Data<AppState>,
) -> App<
    impl actix_web::dev::ServiceFactory<
        actix_web::dev::ServiceRequest,
        Config = (),
        Response = actix_web::dev::ServiceResponse,
        Error = actix_web::Error,
        InitError = (),
    >,
> {
    App::new()
        .app_data(state)
        .wrap(LowercasePath)
        .configure(jellyfin::configure)
}

#[actix_web::test]
async fn list_items_requires_auth() {
    let (state, _t, _u) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get().uri("/Items").to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);
}

#[actix_web::test]
async fn list_items_returns_all_with_total_count() {
    let (state, token, _u) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 4);
    assert_eq!(v["StartIndex"], 0);
    assert_eq!(v["Items"].as_array().unwrap().len(), 4);
    let first = &v["Items"][0];
    assert!(first.get("Id").is_some());
    assert!(first.get("Name").is_some());
    assert!(first.get("Type").is_some());
    assert!(first.get("ServerId").is_some());
}

#[actix_web::test]
async fn list_items_pagination() {
    let (state, token, _u) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items?StartIndex=1&Limit=2")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 4);
    assert_eq!(v["StartIndex"], 1);
    assert_eq!(v["Items"].as_array().unwrap().len(), 2);
}

#[actix_web::test]
async fn get_item_by_id_returns_pascalcase_dto() {
    let (state, token, _u) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items/100")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Id"], "00000000000000000000000000000064");
    assert_eq!(v["Name"], "title-0");
    assert_eq!(v["Type"], "Movie");
}

#[actix_web::test]
async fn get_item_unknown_id_is_404() {
    let (state, token, _u) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items/9999")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);
}

#[actix_web::test]
async fn list_user_items_rejects_mismatched_user() {
    let (state, token, _u) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Users/deadbeefdeadbeefdeadbeefdeadbeef/Items")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn list_user_items_accepts_matching_user() {
    let (state, token, uid) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri(&format!("/Users/{}/Items", uid.0.simple()))
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status().is_success());
}

#[actix_web::test]
async fn get_user_item_matches_bearer_returns_dto() {
    let (state, token, uid) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri(&format!("/Users/{}/Items/100", uid.0.simple()))
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Id"], "00000000000000000000000000000064");
    assert_eq!(v["Name"], "title-0");
}

#[actix_web::test]
async fn get_user_item_rejects_other_user_id_in_path() {
    let (state, token, _uid) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Users/deadbeefdeadbeefdeadbeefdeadbeef/Items/100")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn list_items_filters_by_search_term() {
    let (state, token, _uid) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items?SearchTerm=title-2")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 1);
    assert_eq!(v["Items"][0]["Name"], "title-2");
}

#[actix_web::test]
async fn list_items_filters_by_include_item_types() {
    let (state, token, _uid) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items?IncludeItemTypes=Audio")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 1);
    assert_eq!(v["Items"][0]["Type"], "Audio");
}

#[actix_web::test]
async fn list_items_filters_with_two_types() {
    let (state, token, _uid) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items?IncludeItemTypes=Movie,Episode")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // 2 movies + 1 episode in the seed.
    assert_eq!(v["TotalRecordCount"], 3);
}

#[actix_web::test]
async fn list_items_sorts_descending_when_requested() {
    let (state, token, _uid) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items?SortOrder=Descending")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v["Items"].as_array().unwrap();
    let names: Vec<String> = arr
        .iter()
        .map(|i| i["Name"].as_str().unwrap().to_string())
        .collect();
    // Default is title- prefix; descending lexicographic puts -3 first.
    assert_eq!(names.first().map(|s| s.as_str()), Some("title-3"));
}

/// Seed 3 episodes of "Alpha Show" (2 seasons) + 2 of "Beta Show" (1 season)
/// plus a stray movie, returning an admin token for browsing.
async fn seed_shows() -> (web::Data<AppState>, String, UserId) {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("hunter2")).unwrap();
    let uid = UserId::new();
    stores
        .create(UserRecord {
            id: uid,
            name: "ali".into(),
            password_hash: hash,
            policy: UserPolicy {
                admin: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let token = stores.issue(uid, "test").await.unwrap();

    let ep = |id: u64, show: &str, folder: &str, season: u32, epn: u32| MediaItem {
        id,
        path: format!("/tv/{folder}/S{season:02}E{epn:02}.mkv").into(),
        title: format!("{show} S{season:02}E{epn:02}"),
        kind: MediaKind::Episode,
        series: Some(pharos_core::SeriesInfo {
            series_name: show.into(),
            season_number: Some(season),
            episode_number: Some(epn),
            series_folder: Some(format!("/tv/{folder}")),
            series_year: None,
            series_key: None,
        }),
        ..Default::default()
    };
    for it in [
        ep(1, "Alpha Show", "Alpha", 1, 1),
        ep(2, "Alpha Show", "Alpha", 1, 2),
        ep(3, "Alpha Show", "Alpha", 2, 1),
        ep(4, "Beta Show", "Beta", 1, 1),
        ep(5, "Beta Show", "Beta", 1, 2),
        MediaItem {
            id: 6,
            path: "/movies/x.mkv".into(),
            title: "Standalone Movie".into(),
            kind: MediaKind::Movie,
            ..Default::default()
        },
    ] {
        stores.put(it).await.unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "test".into()));
    (state, token.0.expose().to_string(), uid)
}

#[actix_web::test]
async fn include_item_types_series_collapses_episodes_into_series_tiles() {
    let (state, token, _u) = seed_shows().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items?IncludeItemTypes=Series")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // 5 episodes across 2 shows collapse to exactly 2 Series tiles.
    assert_eq!(v["TotalRecordCount"], 2, "body={v}");
    let names: Vec<&str> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["Name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Alpha Show", "Beta Show"]);
    for i in v["Items"].as_array().unwrap() {
        assert_eq!(i["Type"], "Series");
        assert_eq!(i["IsFolder"], true);
    }
}

#[actix_web::test]
async fn include_item_types_series_honours_search_term() {
    let (state, token, _u) = seed_shows().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items?IncludeItemTypes=Series&SearchTerm=Beta")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 1, "body={v}");
    assert_eq!(v["Items"][0]["Name"], "Beta Show");
}

#[actix_web::test]
async fn include_item_types_season_collapses_into_season_tiles() {
    let (state, token, _u) = seed_shows().await;
    let app = test::init_service(build_app(state)).await;
    // Scope to Alpha Show (2 seasons) via SearchTerm → 2 Season tiles.
    let req = test::TestRequest::get()
        .uri("/Items?IncludeItemTypes=Season&SearchTerm=Alpha")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 2, "body={v}");
    for i in v["Items"].as_array().unwrap() {
        assert_eq!(i["Type"], "Season");
    }
}

/// B87 — the Android TV kotlin SDK lists a season's episodes with
/// `SortBy=ParentIndexNumber,IndexNumber,SortName`. That token used to resolve
/// to the AUDIO disc/track columns (NULL for episodes), collapsing every
/// episode to the title tiebreak → episodes came back alphabetised, not in air
/// order (Buffy S02E20 shown right after S02E04). The titles here are
/// deliberately REVERSE-alphabetical to episode number, so a title-order sort
/// would flip them — the fix must return them by episode number.
#[actix_web::test]
async fn episode_list_sorts_by_air_order_not_title() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("hunter2")).unwrap();
    let uid = UserId::new();
    stores
        .create(UserRecord {
            id: uid,
            name: "ali".into(),
            password_hash: hash,
            policy: UserPolicy::default(),
        })
        .await
        .unwrap();
    let token = stores
        .issue(uid, "test")
        .await
        .unwrap()
        .0
        .expose()
        .to_string();
    // Episode number ascending, but titles descending-alphabetical, so any
    // fallthrough to the title/id tiebreak reorders them.
    let titles = ["Zulu", "Yankee", "X-ray", "Whiskey"];
    for (i, title) in titles.iter().enumerate() {
        let epn = (i + 1) as u32;
        stores
            .put(MediaItem {
                id: epn as u64,
                path: format!("/tv/Buffy/S02E{epn:02}.mkv").into(),
                title: (*title).into(),
                kind: MediaKind::Episode,
                series: Some(pharos_core::SeriesInfo {
                    series_name: "Buffy".into(),
                    season_number: Some(2),
                    episode_number: Some(epn),
                    series_folder: Some("/tv/Buffy".into()),
                    series_year: None,
                    series_key: None,
                }),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "test".into()));
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items?IncludeItemTypes=Episode&SortBy=ParentIndexNumber,IndexNumber,SortName")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let order: Vec<u64> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["IndexNumber"].as_u64().unwrap())
        .collect();
    assert_eq!(
        order,
        vec![1, 2, 3, 4],
        "episodes must come back in air (episode-number) order, not by title: {v}"
    );
}

#[actix_web::test]
async fn virtual_folders_returns_synth_library() {
    let (state, token, _u) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Library/VirtualFolders")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["Name"], "All Media");
}

/// Probe metadata round-trips into /Items/{id} MediaSources so the
/// jellyfin-web htmlVideoPlayer sees real Size + RunTimeTicks + Bitrate
/// instead of pre-T29-followup hardcoded stubs. Caught when the dev env
/// hung on the BBB fixture: 5.2 MB delivered against an advertised
/// 107 KB / 200 kbps stub stalled MSE.
async fn seed_with_probe(probe: pharos_core::MediaProbe) -> (web::Data<AppState>, String) {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    stores
        .put(MediaItem {
            locked: Default::default(),
            id: 999,
            path: "/m/probed.webm".into(),
            title: "Probed".into(),
            kind: MediaKind::Movie,
            book: None,
            probe,
            series: None,
            created_at: None,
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
    let state = web::Data::new(AppState::new(stores, "test".into()));
    (state, token.0.expose().to_string())
}

#[actix_web::test]
async fn get_item_renders_real_probe_metadata_into_media_source() {
    let probe = pharos_core::MediaProbe {
        size_bytes: Some(5_243_523),
        duration_ms: Some(10_000),
        container: Some("matroska,webm".into()),
        bitrate_bps: Some(4_194_018),
        video_codec: Some("vp9".into()),
        audio_codec: Some("opus".into()),
        width: Some(1920),
        height: Some(1080),
        frame_rate_mille: Some(23_976),
        audio_channels: Some(2),
        sample_rate: Some(48000),
        ..Default::default()
    };
    let (state, token) = seed_with_probe(probe).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items/999")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let src = &v["MediaSources"][0];
    assert_eq!(src["Size"], 5_243_523_u64, "size from probe");
    assert_eq!(src["Bitrate"], 4_194_018_u64, "bitrate from probe");
    assert_eq!(
        src["RunTimeTicks"], 100_000_000_u64,
        "10 s × 10_000_000 ticks/s"
    );
    assert_eq!(src["Container"], "webm");
    let streams = src["MediaStreams"].as_array().unwrap();
    let video = &streams[0];
    assert_eq!(video["Type"], "Video");
    assert_eq!(video["Codec"], "vp9");
    assert_eq!(video["Width"], 1920);
    assert_eq!(video["Height"], 1080);
    let audio = &streams[1];
    assert_eq!(audio["Type"], "Audio");
    assert_eq!(audio["Codec"], "opus");
    assert_eq!(audio["Channels"], 2);
    assert_eq!(audio["SampleRate"], 48000);
}

#[actix_web::test]
async fn get_item_omits_size_when_probe_absent() {
    // No probe data → no fabricated Size. Clients treat missing Size as
    // unknown rather than the old 107356 stub that lied about the file.
    let (state, token) = seed_with_probe(pharos_core::MediaProbe::default()).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items/999")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let src = &v["MediaSources"][0];
    assert!(src.get("Size").is_none(), "Size omitted, got {src:?}");
    assert!(src.get("Bitrate").is_none(), "Bitrate omitted, got {src:?}");
}

#[actix_web::test]
async fn playback_info_pulls_real_codec_and_size_from_probe() {
    let probe = pharos_core::MediaProbe {
        size_bytes: Some(5_243_523),
        duration_ms: Some(10_000),
        container: Some("matroska,webm".into()),
        bitrate_bps: Some(4_194_018),
        video_codec: Some("vp9".into()),
        audio_codec: Some("opus".into()),
        width: Some(1920),
        height: Some(1080),
        frame_rate_mille: Some(23_976),
        audio_channels: Some(2),
        sample_rate: Some(48000),
        ..Default::default()
    };
    let (state, token) = seed_with_probe(probe).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/Items/999/PlaybackInfo")
        .insert_header(("X-Emby-Token", token.as_str()))
        .insert_header(("content-type", "application/json"))
        .set_payload("{}")
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let src = &v["MediaSources"][0];
    assert_eq!(src["Container"], "webm");
    assert_eq!(src["Size"], 5_243_523_u64);
    assert_eq!(src["Bitrate"], 4_194_018_u64);
    assert_eq!(src["RunTimeTicks"], 100_000_000_u64);
    let streams = src["MediaStreams"].as_array().unwrap();
    assert_eq!(streams[0]["Codec"], "vp9");
    assert_eq!(streams[1]["Codec"], "opus");
}

#[actix_web::test]
async fn user_views_returns_one_collection_per_media_root() {
    // Seed two roots; expect two CollectionFolder entries with stable
    // ids derived from each root path (T-fix-7 per-root libraries).
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    stores
        .put(MediaItem {
            id: 1,
            path: "/media/Movies/big.mkv".into(),
            title: "big".into(),
            kind: MediaKind::Movie,
            ..Default::default()
        })
        .await
        .unwrap();
    stores
        .put(MediaItem {
            id: 2,
            path: "/media/TV/show.mkv".into(),
            title: "show".into(),
            kind: MediaKind::Movie,
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(
        AppState::new(stores, "srv".into())
            .with_media_roots(vec!["/media/Movies".into(), "/media/TV".into()]),
    );
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri(&format!("/Users/{}/Views", uid.0.simple()))
        .insert_header(("X-Emby-Token", token.0.expose()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = v["Items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let names: Vec<&str> = items.iter().map(|x| x["Name"].as_str().unwrap()).collect();
    assert!(names.contains(&"Movies"));
    assert!(names.contains(&"TV"));
    // Each id must be 32 hex chars (per UI assumptions).
    for it in items {
        let id = it["Id"].as_str().unwrap();
        assert_eq!(id.len(), 32, "id {id} not 32 hex chars");
    }
}

#[actix_web::test]
async fn get_item_by_library_id_returns_collection_folder() {
    // Clicking into a library in jellyfin-web fetches
    // `/Users/{u}/Items/{libraryId}` first; the per-root library id
    // is 32-hex so the old u64::parse path 400'd and the view hung.
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    let state = web::Data::new(
        AppState::new(stores, "srv".into()).with_media_roots(vec!["/media/Movies".into()]),
    );
    let app = test::init_service(build_app(state.clone())).await;
    // Discover library id from /Views.
    let req = test::TestRequest::get()
        .uri(&format!("/Users/{}/Views", uid.0.simple()))
        .insert_header(("X-Emby-Token", token.0.expose()))
        .to_request();
    let v: serde_json::Value =
        serde_json::from_slice(&test::call_and_read_body(&app, req).await).unwrap();
    let lib_id = v["Items"][0]["Id"].as_str().unwrap().to_string();
    // /Items/{lib_id} must return CollectionFolder, not 400.
    let req = test::TestRequest::get()
        .uri(&format!("/Items/{lib_id}"))
        .insert_header(("X-Emby-Token", token.0.expose()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Id"], lib_id);
    assert_eq!(v["Type"], "CollectionFolder");
    assert_eq!(v["IsFolder"], true);
}

#[actix_web::test]
async fn list_items_filters_by_parent_id_to_one_library() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    stores
        .put(MediaItem {
            id: 1,
            path: "/media/Movies/big.mkv".into(),
            title: "movie-one".into(),
            kind: MediaKind::Movie,
            ..Default::default()
        })
        .await
        .unwrap();
    stores
        .put(MediaItem {
            id: 2,
            path: "/media/TV/show/s01e01.mkv".into(),
            title: "ep-one".into(),
            kind: MediaKind::Episode,
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(
        AppState::new(stores, "srv".into())
            .with_media_roots(vec!["/media/Movies".into(), "/media/TV".into()]),
    );
    // Discover the Movies library id from /Views, then filter by it.
    let app = test::init_service(build_app(state.clone())).await;
    let req = test::TestRequest::get()
        .uri(&format!("/Users/{}/Views", uid.0.simple()))
        .insert_header(("X-Emby-Token", token.0.expose()))
        .to_request();
    let v: serde_json::Value =
        serde_json::from_slice(&test::call_and_read_body(&app, req).await).unwrap();
    let movies_id = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["Name"] == "Movies")
        .unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_string();
    let req = test::TestRequest::get()
        .uri(&format!("/Items?ParentId={movies_id}"))
        .insert_header(("X-Emby-Token", token.0.expose()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = v["Items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{v:?}");
    assert_eq!(items[0]["Name"], "movie-one");
}

#[actix_web::test]
async fn episode_dto_carries_series_id_and_season_id() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    stores
        .put(MediaItem {
            id: 500,
            path: "/m/TV/My Show/Season 2/My.Show.S02E07.mkv".into(),
            title: "Episode 7".into(),
            kind: MediaKind::Episode,
            series: Some(pharos_core::SeriesInfo {
                series_name: "My Show".into(),
                season_number: Some(2),
                episode_number: Some(7),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items/500")
        .insert_header(("X-Emby-Token", token.0.expose()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Type"], "Episode");
    assert_eq!(v["SeriesName"], "My Show");
    assert_eq!(v["ParentIndexNumber"], 2);
    assert_eq!(v["IndexNumber"], 7);
    let series_id = v["SeriesId"].as_str().unwrap();
    let season_id = v["SeasonId"].as_str().unwrap();
    assert_eq!(series_id.len(), 32);
    assert_eq!(season_id.len(), 32);
    assert_ne!(series_id, season_id);
}

#[actix_web::test]
async fn get_item_by_series_id_returns_series_dto() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    stores
        .put(MediaItem {
            id: 500,
            path: "/m/TV/Other Show/Season 1/file.s01e01.mkv".into(),
            title: "Ep".into(),
            kind: MediaKind::Episode,
            series: Some(pharos_core::SeriesInfo {
                series_name: "Other Show".into(),
                season_number: Some(1),
                episode_number: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    // Discover series id by reading the episode first.
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Items/500")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let series_id = v["SeriesId"].as_str().unwrap().to_string();
    let season_id = v["SeasonId"].as_str().unwrap().to_string();
    // Now resolve the synth Series DTO.
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri(&format!("/Items/{series_id}"))
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Id"], series_id);
    assert_eq!(v["Name"], "Other Show");
    assert_eq!(v["Type"], "Series");
    assert_eq!(v["IsFolder"], true);
    // The Series must advertise a Primary image tag so jellyfin-web requests
    // the poster (resolved from a representative episode's frame). An empty
    // ImageTags left every series tile blank in the library grid.
    assert!(
        v["ImageTags"]["Primary"].is_string(),
        "Series needs a Primary ImageTag: {v}"
    );
    // Resolve the synth Season DTO.
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri(&format!("/Items/{season_id}"))
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Id"], season_id);
    assert_eq!(v["Type"], "Season");
    assert_eq!(v["SeriesName"], "Other Show");
    assert_eq!(v["IndexNumber"], 1);
}

#[actix_web::test]
async fn list_items_filters_by_series_id() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    for (id, ep_num, show) in [(1u64, 1u32, "Show A"), (2, 2, "Show A"), (3, 1, "Show B")] {
        stores
            .put(MediaItem {
                id,
                path: format!("/m/TV/{show}/Season 1/s01e0{ep_num}.mkv").into(),
                title: format!("{show} E{ep_num}"),
                kind: MediaKind::Episode,
                series: Some(pharos_core::SeriesInfo {
                    series_name: show.to_string(),
                    season_number: Some(1),
                    episode_number: Some(ep_num),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    // Read one episode to fish out the SeriesId for "Show A".
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Items/1")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let show_a_id = v["SeriesId"].as_str().unwrap().to_string();
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri(&format!("/Items?ParentId={show_a_id}"))
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = v["Items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "expected 2 Show A episodes, got {v:?}");
    for it in items {
        assert!(it["Name"].as_str().unwrap().starts_with("Show A"), "{it:?}");
    }
}

#[actix_web::test]
async fn playback_info_lists_sidecar_subtitle_when_present() {
    use std::io::Write;
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    let td = tempfile::TempDir::new().unwrap();
    let video = td.path().join("show.mkv");
    std::fs::write(&video, b"x").unwrap();
    let mut sidecar = std::fs::File::create(td.path().join("show.eng.vtt")).unwrap();
    sidecar
        .write_all(b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nhi\n")
        .unwrap();
    stores
        .put(MediaItem {
            id: 4242,
            path: video,
            title: "show".into(),
            kind: MediaKind::Movie,
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/Items/4242/PlaybackInfo")
        .insert_header(("X-Emby-Token", token.0.expose()))
        .insert_header(("content-type", "application/json"))
        .set_payload("{}")
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let streams = v["MediaSources"][0]["MediaStreams"].as_array().unwrap();
    let sub = streams
        .iter()
        .find(|s| s["Type"] == "Subtitle")
        .expect("subtitle stream synthesised from sidecar");
    assert_eq!(sub["IsExternal"], true);
    assert!(sub["DeliveryUrl"].as_str().unwrap().contains("/Subtitles/"));
}

#[actix_web::test]
async fn shows_next_up_lists_only_the_series_the_viewer_started() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    // Show A: S01E01 (played), S01E02 (unwatched), S01E03 (unwatched)
    // Show B: S01E01 (unwatched), S01E02 (unwatched)
    for (id, show, season, ep) in [
        (1u64, "Show A", 1u32, 1u32),
        (2, "Show A", 1, 2),
        (3, "Show A", 1, 3),
        (4, "Show B", 1, 1),
        (5, "Show B", 1, 2),
    ] {
        stores
            .put(MediaItem {
                id,
                path: format!("/m/{show}/S01E0{ep}.mkv").into(),
                title: format!("E{ep}"),
                kind: MediaKind::Episode,
                series: Some(pharos_core::SeriesInfo {
                    series_name: show.into(),
                    season_number: Some(season),
                    episode_number: Some(ep),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    // Mark Show A E01 played.
    use pharos_core::UserDataStore;
    let data = pharos_core::UserItemData {
        played: true,
        ..Default::default()
    };
    stores.set_user_data(uid, 1, data).await.unwrap();

    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Shows/NextUp")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = v["Items"].as_array().unwrap();
    // Show A: next up is E2 (since E1 played).
    // Show B: nothing played, so not listed (spec 038 FR-101).
    assert_eq!(items.len(), 1, "{v:?}");
    let by_show: std::collections::HashMap<&str, u64> = items
        .iter()
        .map(|it| {
            (
                it["SeriesName"].as_str().unwrap(),
                it["IndexNumber"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(by_show.get("Show A"), Some(&2));
    assert_eq!(by_show.get("Show B"), None);
}

// /Shows/{id}/Episodes + /Shows/{id}/Seasons must return ONLY the requested
// series (jellyfin-web's series page + play-next drive off these), and
// /Shows/NextUp?SeriesId=<id> must scope to that one series rather than
// returning the library-wide next-up.
#[actix_web::test]
async fn shows_hierarchy_and_next_up_scope_to_one_series() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    // Show A: S01E02, S01E01 (inserted out of order to prove sorting); Show B: S01E01.
    for (id, show, ep) in [(1u64, "Show A", 2u32), (2, "Show A", 1), (3, "Show B", 1)] {
        stores
            .put(MediaItem {
                id,
                path: format!("/m/TV/{show}/Season 1/s01e0{ep}.mkv").into(),
                title: format!("{show} E{ep}"),
                kind: MediaKind::Episode,
                series: Some(pharos_core::SeriesInfo {
                    series_name: show.to_string(),
                    season_number: Some(1),
                    episode_number: Some(ep),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let get = |uri: String| {
        let tok = token.0.expose().to_string();
        let app = &app;
        async move {
            let body = test::call_and_read_body(
                app,
                test::TestRequest::get()
                    .uri(&uri)
                    .insert_header(("X-Emby-Token", tok))
                    .to_request(),
            )
            .await;
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        }
    };
    // Fish Show A's SeriesId off one of its episodes.
    let ep = get("/Items/2".into()).await;
    let show_a = ep["SeriesId"].as_str().unwrap().to_string();

    // Episodes: only Show A, ascending by episode.
    let v = get(format!("/Shows/{show_a}/Episodes")).await;
    let items = v["Items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "expected 2 Show A episodes: {v:?}");
    let nums: Vec<u64> = items
        .iter()
        .map(|i| i["IndexNumber"].as_u64().unwrap())
        .collect();
    assert_eq!(nums, vec![1, 2], "episodes must be season/episode ordered");
    for it in items {
        assert!(it["Name"].as_str().unwrap().starts_with("Show A"), "{it:?}");
    }

    // Seasons: exactly one season for Show A.
    let v = get(format!("/Shows/{show_a}/Seasons")).await;
    assert_eq!(v["Items"].as_array().unwrap().len(), 1, "{v:?}");
    assert_eq!(v["Items"][0]["Type"], "Season");
    // B93 — the season MUST advertise its episode count as ChildCount +
    // RecursiveItemCount and link ParentId back to the series, else the Android
    // TV app treats the season as childless and never fetches its episodes (the
    // season opens empty). Show A season 1 has 2 episodes.
    assert_eq!(
        v["Items"][0]["ChildCount"], 2,
        "season ChildCount = its episodes: {v:?}"
    );
    assert_eq!(v["Items"][0]["RecursiveItemCount"], 2);
    assert_eq!(
        v["Items"][0]["ParentId"], show_a,
        "season ParentId links to series"
    );
    // The series detail advertises its season + episode counts too.
    let sv = get(format!("/Items/{show_a}")).await;
    assert_eq!(sv["Type"], "Series");
    assert_eq!(
        sv["ChildCount"], 1,
        "series ChildCount = its 1 season: {sv:?}"
    );
    assert_eq!(
        sv["RecursiveItemCount"], 2,
        "series RecursiveItemCount = its 2 episodes"
    );

    // NextUp scoped by SeriesId → only Show A (not Show B).
    let v = get(format!("/Shows/NextUp?SeriesId={show_a}")).await;
    let items = v["Items"].as_array().unwrap();
    assert_eq!(
        items.len(),
        1,
        "scoped NextUp must return only Show A: {v:?}"
    );
    assert_eq!(items[0]["SeriesName"], "Show A");
}

// B85 — the Android TV kotlin SDK re-serialises the synth Series/Season ids
// dashed. Every synth-id route resolves by comparing the raw id to the dashless
// `*_id_for_key` hash, so a dashed id returned empty: a show that wouldn't open
// its season list, "Go to Series" dead-ends, missing artwork. The dashed id
// must resolve identically to the dashless one.
#[actix_web::test]
async fn dashed_synth_series_id_resolves_across_show_routes() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    for (id, ep) in [(1u64, 1u32), (2, 2)] {
        stores
            .put(MediaItem {
                id,
                path: format!("/m/TV/Buffy/Season 2/s02e0{ep}.mkv").into(),
                title: format!("Buffy E{ep}"),
                kind: MediaKind::Episode,
                series: Some(pharos_core::SeriesInfo {
                    series_name: "Buffy".into(),
                    season_number: Some(2),
                    episode_number: Some(ep),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let tok = token.0.expose().to_string();
    let get = |uri: String| {
        let tok = tok.clone();
        let app = &app;
        async move {
            let body = test::call_and_read_body(
                app,
                test::TestRequest::get()
                    .uri(&uri)
                    .insert_header(("X-Emby-Token", tok))
                    .to_request(),
            )
            .await;
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        }
    };
    // Dashless SeriesId as pharos emits it, then the dashed UUID the kotlin SDK
    // sends back.
    let dashless = get("/Items/1".into()).await["SeriesId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(dashless.len(), 32);
    let dashed = format!(
        "{}-{}-{}-{}-{}",
        &dashless[0..8],
        &dashless[8..12],
        &dashless[12..16],
        &dashless[16..20],
        &dashless[20..32],
    );

    // Episodes list resolves (would be empty pre-B85).
    let v = get(format!("/Shows/{dashed}/Episodes")).await;
    assert_eq!(
        v["Items"].as_array().unwrap().len(),
        2,
        "dashed SeriesId must resolve the episode list: {v:?}"
    );
    // Seasons list resolves.
    let v = get(format!("/Shows/{dashed}/Seasons")).await;
    assert_eq!(v["Items"].as_array().unwrap().len(), 1, "{v:?}");
    assert_eq!(v["Items"][0]["Type"], "Season");
    // Series detail resolves (the "Go to Series" / open-show fetch).
    let v = get(format!("/Items/{dashed}")).await;
    assert_eq!(
        v["Type"], "Series",
        "dashed series detail must resolve: {v:?}"
    );
    assert_eq!(v["Name"], "Buffy");
    // B92 — the Series page's Next Up rail scopes by `?SeriesId=` (dashed from
    // the SDK). Pre-B92 the raw compare missed → the rail came back empty.
    let v = get(format!("/Shows/NextUp?SeriesId={dashed}")).await;
    let items = v["Items"].as_array().unwrap();
    assert_eq!(
        items.len(),
        1,
        "dashed SeriesId must scope Next Up, not empty it: {v:?}"
    );
    assert_eq!(items[0]["SeriesName"], "Buffy");
}

// LIB-C11 — two same-name shows in DISTINCT folders must stay two
// separate series in /Shows/NextUp with distinct, non-interleaved
// episode picks and distinct SeriesIds carrying their own years. Before
// the folder-keyed fix these collapsed into one interleaved series.
#[actix_web::test]
async fn next_up_keeps_same_name_shows_in_distinct_folders_separate() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    // Show AV (1980) and Show AV (2014): same display name, different
    // folders + years. Each has two episodes, the first played.
    for (id, folder, year, ep) in [
        (1u64, "/tv/Show AV (1980)", 1980u32, 1u32),
        (2, "/tv/Show AV (1980)", 1980, 2),
        (3, "/tv/Show AV (2014)", 2014, 1),
        (4, "/tv/Show AV (2014)", 2014, 2),
    ] {
        stores
            .put(MediaItem {
                id,
                path: format!("{folder}/Season 01/S01E0{ep}.mkv").into(),
                title: format!("Show AV E{ep}"),
                kind: MediaKind::Episode,
                series: Some(pharos_core::SeriesInfo {
                    series_name: "Show AV".into(),
                    season_number: Some(1),
                    episode_number: Some(ep),
                    series_folder: Some(folder.into()),
                    series_year: Some(year),
                    series_key: None,
                }),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    for id in [1, 3] {
        use pharos_core::UserDataStore;
        let played = pharos_core::UserItemData {
            played: true,
            ..Default::default()
        };
        stores.set_user_data(uid, id, played).await.unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Shows/NextUp")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let items = v["Items"].as_array().unwrap();
    // TWO distinct series, not one merged/interleaved show.
    assert_eq!(items.len(), 2, "{v:?}");
    let series_ids: std::collections::HashSet<&str> = items
        .iter()
        .map(|it| it["SeriesId"].as_str().unwrap())
        .collect();
    assert_eq!(series_ids.len(), 2, "distinct SeriesId per folder: {v:?}");
    // Each NextUp pick is that folder's E2 (non-interleaved) and carries
    // its own year so clients can tell the two Show AV shows apart.
    let years: std::collections::HashSet<u64> = items
        .iter()
        .map(|it| {
            assert_eq!(it["SeriesName"], "Show AV");
            assert_eq!(it["IndexNumber"].as_u64().unwrap(), 2);
            it["ProductionYear"].as_u64().unwrap()
        })
        .collect();
    assert_eq!(
        years,
        std::collections::HashSet::from([1980, 2014]),
        "each show keeps its own year: {v:?}"
    );
}

#[actix_web::test]
async fn audio_item_surfaces_artist_album_genre_from_probe() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    let probe = pharos_core::MediaProbe {
        audio_codec: Some("mp3".into()),
        artist: Some("Kevin MacLeod".into()),
        album: Some("Carefree".into()),
        album_artist: Some("Kevin MacLeod".into()),
        genre: Some("Royalty Free".into()),
        ..Default::default()
    };
    stores
        .put(MediaItem {
            id: 88,
            path: "/m/carefree.mp3".into(),
            title: "Carefree".into(),
            kind: MediaKind::Audio,
            probe,
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Items/88")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Artists"][0], "Kevin MacLeod");
    assert_eq!(v["ArtistItems"][0]["Name"], "Kevin MacLeod");
    assert_eq!(v["ArtistItems"][0]["Id"].as_str().unwrap().len(), 32);
    assert_eq!(v["AlbumArtists"][0]["Name"], "Kevin MacLeod");
    assert_eq!(v["Album"], "Carefree");
    assert_eq!(v["AlbumId"].as_str().unwrap().len(), 32);
    assert_eq!(v["Genres"][0], "Royalty Free");
}

#[actix_web::test]
async fn genres_endpoint_aggregates_distinct_genre_tags() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    for (id, g) in [(1u64, "Jazz"), (2, "Jazz"), (3, "Rock"), (4, "Classical")] {
        stores
            .put(MediaItem {
                id,
                path: format!("/m/{id}.mp3").into(),
                title: format!("Track {id}"),
                kind: MediaKind::Audio,
                probe: pharos_core::MediaProbe {
                    genre: Some(g.into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Genres")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 3, "{v:?}");
    let names: Vec<&str> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["Name"].as_str().unwrap())
        .collect();
    // Sorted ascending.
    assert_eq!(names, vec!["Classical", "Jazz", "Rock"]);
    for it in v["Items"].as_array().unwrap() {
        assert_eq!(it["Type"], "Genre");
        assert_eq!(it["IsFolder"], true);
    }
}

#[actix_web::test]
async fn artists_albums_genres_route_into_filtered_tracks() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    for (id, artist, album, genre) in [
        (1u64, "Kevin MacLeod", "Carefree", "Royalty Free"),
        (2, "Kevin MacLeod", "Carefree", "Royalty Free"),
        (3, "Kevin MacLeod", "Other", "Royalty Free"),
        (4, "Other Artist", "Stuff", "Rock"),
    ] {
        stores
            .put(MediaItem {
                id,
                path: format!("/m/{id}.mp3").into(),
                title: format!("Track {id}"),
                kind: MediaKind::Audio,
                probe: pharos_core::MediaProbe {
                    artist: Some(artist.into()),
                    album_artist: Some(artist.into()),
                    album: Some(album.into()),
                    genre: Some(genre.into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;

    // /Artists yields 2 distinct artists.
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Artists")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 2);
    // Pluck Kevin MacLeod's id, scope /Items by it.
    let km = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["Name"] == "Kevin MacLeod")
        .unwrap();
    let km_id = km["Id"].as_str().unwrap();
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri(&format!("/Items?ParentId={km_id}"))
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // B47 — an artist's children are their ALBUMS (jellyfin-web renders the
    // discography as album cards; raw tracks left the artist page useless).
    // Kevin MacLeod's 3 tracks group into 2 albums; no loose tracks here.
    assert_eq!(v["TotalRecordCount"], 2, "{v:?}");
    for it in v["Items"].as_array().unwrap() {
        assert_eq!(it["Type"], "MusicAlbum", "{it:?}");
    }

    // /Albums yields 3 distinct albums.
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Albums")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 3);
    let carefree = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["Name"] == "Carefree")
        .unwrap();
    let carefree_id = carefree["Id"].as_str().unwrap();
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri(&format!("/Items?ParentId={carefree_id}"))
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 2);
}

#[actix_web::test]
async fn sort_by_runtime_ticks_orders_by_duration() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    for (id, title, dur_ms) in [
        (1u64, "Long", 30_000u64),
        (2, "Mid", 10_000),
        (3, "Short", 3_000),
    ] {
        stores
            .put(MediaItem {
                id,
                path: format!("/m/{id}.mp4").into(),
                title: title.into(),
                kind: MediaKind::Movie,
                probe: pharos_core::MediaProbe {
                    duration_ms: Some(dur_ms),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Items?SortBy=RuntimeTicks&SortOrder=Ascending")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["Name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["Short", "Mid", "Long"]);
}

#[actix_web::test]
async fn sort_by_albumartist_groups_tracks() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    for (id, title, artist) in [
        (1u64, "Z song", "Beta"),
        (2, "B song", "Alpha"),
        (3, "M song", "Alpha"),
    ] {
        stores
            .put(MediaItem {
                id,
                path: format!("/m/{id}.mp3").into(),
                title: title.into(),
                kind: MediaKind::Audio,
                probe: pharos_core::MediaProbe {
                    album_artist: Some(artist.into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Items?SortBy=AlbumArtist&SortOrder=Ascending")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["Name"].as_str().unwrap())
        .collect();
    // Alpha tracks first (B song, M song), then Beta (Z song).
    assert_eq!(names, vec!["B song", "M song", "Z song"]);
}

#[actix_web::test]
async fn items_similar_scores_by_series_then_genre() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    // Target: My Show S01E01
    stores
        .put(MediaItem {
            id: 1,
            path: "/m/My Show/Season 1/s01e01.mkv".into(),
            title: "S01E01".into(),
            kind: MediaKind::Episode,
            series: Some(pharos_core::SeriesInfo {
                series_name: "My Show".into(),
                season_number: Some(1),
                episode_number: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    // Same series, different episode — should score highest.
    stores
        .put(MediaItem {
            id: 2,
            path: "/m/My Show/Season 1/s01e02.mkv".into(),
            title: "S01E02".into(),
            kind: MediaKind::Episode,
            series: Some(pharos_core::SeriesInfo {
                series_name: "My Show".into(),
                season_number: Some(1),
                episode_number: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    // Different series — should be filtered out (score 5 only from
    // same-kind; still > 0 so it ranks behind same-series).
    stores
        .put(MediaItem {
            id: 3,
            path: "/m/Other Show/Season 1/s01e01.mkv".into(),
            title: "Other E01".into(),
            kind: MediaKind::Episode,
            series: Some(pharos_core::SeriesInfo {
                series_name: "Other Show".into(),
                season_number: Some(1),
                episode_number: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Items/1/Similar")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["Name"].as_str().unwrap())
        .collect();
    // Same-series episode ranks first.
    assert_eq!(names.first(), Some(&"S01E02"));
    // Self never appears.
    assert!(!names.contains(&"S01E01"));
}

#[actix_web::test]
async fn items_counts_aggregates_by_kind_and_distinct_names() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    stores
        .put(MediaItem {
            id: 1,
            path: "/m/movie.mkv".into(),
            title: "M".into(),
            kind: MediaKind::Movie,
            ..Default::default()
        })
        .await
        .unwrap();
    stores
        .put(MediaItem {
            id: 2,
            path: "/m/Show/Season 1/s01e01.mkv".into(),
            title: "E1".into(),
            kind: MediaKind::Episode,
            series: Some(pharos_core::SeriesInfo {
                series_name: "Show".into(),
                season_number: Some(1),
                episode_number: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    stores
        .put(MediaItem {
            id: 3,
            path: "/m/song.mp3".into(),
            title: "S".into(),
            kind: MediaKind::Audio,
            probe: pharos_core::MediaProbe {
                artist: Some("Kevin MacLeod".into()),
                album: Some("Carefree".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Items/Counts")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["MovieCount"], 1);
    assert_eq!(v["EpisodeCount"], 1);
    assert_eq!(v["SongCount"], 1);
    assert_eq!(v["SeriesCount"], 1);
    assert_eq!(v["ArtistCount"], 1);
    assert_eq!(v["AlbumCount"], 1);
    assert_eq!(v["ItemCount"], 3);
}

// `/Items/{id}/ThemeMedia` must return jellyfin's AllThemeMediaResult shape
// (ThemeVideosResult/ThemeSongsResult/SoundtrackSongsResult, each with an
// OwnerId), NOT a bare {Items,…} list. jellyfin-web's ThemeMediaPlayer reads
// `ThemeSongsResult.OwnerId`; when items::register shadowed the stubs handler
// with empty_items_result, that access threw and broke the detail page's play
// flow.
#[actix_web::test]
async fn theme_media_has_all_theme_media_result_shape() {
    let (state, token, _u) = seed().await;
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Items/100/ThemeMedia")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        v.get("Items").is_none(),
        "must not be the bare empty-list shape: {v}"
    );
    for key in [
        "ThemeVideosResult",
        "ThemeSongsResult",
        "SoundtrackSongsResult",
    ] {
        assert!(v.get(key).is_some(), "missing {key}: {v}");
        assert!(
            v[key].get("OwnerId").is_some(),
            "{key} must carry OwnerId (jellyfin-web reads it): {v}"
        );
    }
}

/// B18 regression: the season episode filter must bind case-insensitively.
/// The jellyfin SDK (jellyfin-web 10.11 + all apps) sends `seasonId`
/// (camelCase); a PascalCase-only `ShowsEpisodesQuery` ignored it and returned
/// EVERY season's episodes, so clicking Season 1 showed the whole series.
#[actix_web::test]
async fn shows_episodes_season_filter_is_case_insensitive() {
    let (state, token, _u) = seed_shows().await;
    let app = test::init_service(build_app(state)).await;

    let series_id = pharos_jellyfin_api::dto::series_id_for_key(Some("/tv/Alpha"), "Alpha Show");
    let season1_id =
        pharos_jellyfin_api::dto::season_id_for_key(Some("/tv/Alpha"), "Alpha Show", 1);

    // Alpha Show: S1 has 2 episodes, S2 has 1; whole series has 3.
    for (uri, want, label) in [
        (
            format!("/Shows/{series_id}/Episodes"),
            3u64,
            "unfiltered series",
        ),
        (
            format!("/Shows/{series_id}/Episodes?seasonId={season1_id}"),
            2,
            "camelCase seasonId",
        ),
        (
            format!("/Shows/{series_id}/Episodes?SeasonId={season1_id}"),
            2,
            "PascalCase SeasonId",
        ),
    ] {
        let req = test::TestRequest::get()
            .uri(&uri)
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v["TotalRecordCount"].as_u64().unwrap(),
            want,
            "{label} ({uri}): {v}"
        );
    }
}

/// B20 regression: jellyfin-web's search sends REPEATED `fields=` params
/// (`fields=A&fields=B`). CiQuery merges repeats into one comma-joined value;
/// a duplicate scalar key would otherwise 400 the whole search.
#[actix_web::test]
async fn repeated_query_params_merge_instead_of_400() {
    let (state, token, _u) = seed_shows().await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Items?searchTerm=Alpha&recursive=true&fields=PrimaryImageAspectRatio&fields=CanDelete&limit=10")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "repeated fields params must not 400");
}

/// B22 regression: /Items?ids= must return the requested items for the
/// CANONICAL 32-hex id form. A leftover decimal-era `len() <= 20` guard
/// silently dropped every hex id → zero rows → jellyfin-web's SyncPlay queue
/// refetch crashed ("Cannot read properties of undefined (reading 'Type')")
/// and group playback never started.
#[actix_web::test]
async fn items_ids_filter_accepts_hex_and_decimal() {
    let (state, token, _u) = seed_shows().await;
    let app = test::init_service(build_app(state)).await;
    for (form, label) in [
        (format!("{:032x},{:032x}", 1u64, 2u64), "canonical-hex"),
        ("1,2".to_string(), "legacy-decimal"),
    ] {
        let req = test::TestRequest::get()
            .uri(&format!("/Items?ids={form}"))
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["TotalRecordCount"].as_u64().unwrap(), 2, "{label}: {v}");
    }
}

/// B32 — synth MusicAlbum/MusicArtist ids must resolve as SINGLE items, not
/// just as ParentId filters. jellyfin-web's audio detail page fetches the
/// track's AlbumId via /Users/{uid}/Items/{id}; the 400 it got aborted the
/// detail view before the play button was wired — music playback dead.
#[actix_web::test]
async fn synth_album_and_artist_ids_resolve_as_single_items() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("pw")).unwrap();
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
    for (id, artist, album) in [
        (1u64, "Kevin MacLeod", "Carefree"),
        (2, "Kevin MacLeod", "Carefree"),
    ] {
        stores
            .put(MediaItem {
                id,
                path: format!("/m/{id}.mp3").into(),
                title: format!("Track {id}"),
                kind: MediaKind::Audio,
                probe: pharos_core::MediaProbe {
                    artist: Some(artist.into()),
                    album_artist: Some(artist.into()),
                    album: Some(album.into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    let app = test::init_service(build_app(state)).await;
    let album_id = pharos_jellyfin_api::dto::album_id_for("Carefree");
    let artist_id = pharos_jellyfin_api::dto::artist_id_for("Kevin MacLeod");

    // Both the bare and the user-scoped single-item route (jellyfin-web uses
    // the latter).
    for uri in [
        format!("/Items/{album_id}"),
        format!("/Users/{}/Items/{album_id}", uid.0.simple()),
    ] {
        let body = test::call_and_read_body(
            &app,
            test::TestRequest::get()
                .uri(&uri)
                .insert_header(("X-Emby-Token", token.0.expose()))
                .to_request(),
        )
        .await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["Type"], "MusicAlbum", "{uri} -> {v}");
        assert_eq!(v["Name"], "Carefree");
        assert_eq!(v["ChildCount"], 2, "album track count");
        assert_eq!(v["AlbumArtists"][0]["Name"], "Kevin MacLeod");
    }
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri(&format!("/Items/{artist_id}"))
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Type"], "MusicArtist", "{v}");
    assert_eq!(v["Name"], "Kevin MacLeod");
}

/// A synth folder must ADVERTISE the image it can serve.
///
/// jellyfin-web gates the image fetch on `ImageTags.Primary`: with no tag it
/// never calls `/Items/{id}/Images/Primary` and renders the flat coloured icon
/// card. `SynthItemDto::folder` hardcoded `image_tags: None`, so every album,
/// artist and library tile was an icon — while the endpoint behind them worked
/// the whole time. The giveaway in the wild was an Elbow album whose twelve
/// tracks all carry embedded art showing a blank tile, while the SAME art
/// rendered in the now-playing bar, which requests the TRACK id and so carries
/// a real tag.
///
/// Same class as B130 (`HasSegments` hardcoded false) and covered by V82: a
/// capability field a client gates a request on is answered from the source
/// that would serve the request.
#[actix_web::test]
async fn a_music_album_advertises_the_primary_image_it_can_serve() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("hunter2")).unwrap();
    let uid = UserId::new();
    stores
        .create(UserRecord {
            id: uid,
            name: "ali".into(),
            password_hash: hash,
            policy: UserPolicy {
                admin: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let token = stores.issue(uid, "test").await.unwrap();
    stores
        .put(MediaItem {
            id: 900,
            path: "/m/elbow/01.mp3".into(),
            title: "Starlings".into(),
            kind: MediaKind::Audio,
            probe: pharos_core::MediaProbe {
                album: Some("The Seldom Seen Kid".into()),
                artist: Some("Elbow".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    // The art IS present — this is the case that rendered blank. It must be
    // recorded via `set_artwork`, which is the ONLY writer of the denormalised
    // `has_primary_art`: setting the field on the `MediaItem` and calling `put`
    // is silently dropped, so a test that did that was asserting against a
    // track with no artwork at all.
    pharos_core::MediaStore::set_artwork(
        &stores,
        900,
        "Primary",
        "local",
        "/cache/primary/audio/900.jpg",
    )
    .await
    .unwrap();
    let state = web::Data::new(AppState::new(stores, "test".into()));
    let app = test::init_service(build_app(state)).await;

    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Albums")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let album = &v["Items"][0];
    assert_eq!(album["Type"], "MusicAlbum", "{v:?}");
    let tag = album["ImageTags"]["Primary"].as_str();
    assert!(
        tag.is_some_and(|t| !t.is_empty()),
        "an album whose tracks carry art must advertise ImageTags.Primary, or \
         jellyfin-web never requests the image it could serve: {album:?}"
    );
}

/// V1393 — under a Books library, `/Items` with no type named lists its
/// books, not its course lessons; asking for series lists the courses.
#[actix_web::test]
async fn items_under_a_books_library_are_books_only() {
    use pharos_core::{LibraryKind, LibraryStore as _, SeriesInfo};
    let (state, token, _) = seed().await;
    let books = "b".repeat(32);
    let stores = &state.stores;
    stores
        .upsert_library("Reading", "/media/Books", LibraryKind::Books, &books)
        .await
        .unwrap();
    stores
        .put(MediaItem {
            id: 1,
            path: "/media/Books/Widget Handbook.epub".into(),
            title: "Widget Handbook".into(),
            kind: MediaKind::Book,
            ..Default::default()
        })
        .await
        .unwrap();
    stores
        .put(MediaItem {
            id: 2,
            path: "/media/Books/Intro to Widgets/01 - Basics/01 - Introduction.mp4".into(),
            title: "Introduction".into(),
            kind: MediaKind::Episode,
            series: Some(SeriesInfo {
                series_name: "Intro to Widgets".into(),
                season_number: Some(1),
                episode_number: Some(1),
                series_folder: Some("/media/Books/Intro to Widgets".into()),
                series_year: None,
                series_key: None,
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    stores.backfill_library_ids().await.unwrap();
    state.set_libraries(stores.libraries().await.unwrap());
    let app = test::init_service(build_app(state.clone())).await;
    let names = |uri: String| {
        let app = &app;
        let token = token.clone();
        async move {
            let req = test::TestRequest::get()
                .uri(&uri)
                .insert_header(("X-Emby-Token", token.as_str()))
                .to_request();
            let v: serde_json::Value =
                serde_json::from_slice(&test::call_and_read_body(app, req).await).unwrap();
            v["Items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    (
                        i["Name"].as_str().unwrap().to_owned(),
                        i["Type"].as_str().unwrap().to_owned(),
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        names(format!("/Items?ParentId={books}")).await,
        [("Widget Handbook".to_owned(), "Book".to_owned())]
    );
    assert_eq!(
        names(format!("/Items?ParentId={books}&IncludeItemTypes=Series")).await,
        [("Intro to Widgets".to_owned(), "Series".to_owned())]
    );
}

/// B1454 / V1440 — an album listing under a library's `ParentId` lists only
/// the albums whose tracks that library owns, the innermost library winning,
/// so a Books library nested in a music root lists its audiobooks alone.
#[actix_web::test]
async fn an_album_listing_is_scoped_to_its_parent_library() {
    use pharos_core::{LibraryKind, LibraryStore as _, MediaProbe};
    let (state, token, uid) = seed().await;
    let music = "a".repeat(32);
    let books = "b".repeat(32);
    let stores = &state.stores;
    stores
        .upsert_library("Sound", "/media", LibraryKind::Music, &music)
        .await
        .unwrap();
    stores
        .upsert_library("Reading", "/media/Books", LibraryKind::Books, &books)
        .await
        .unwrap();
    for (id, path, album) in [
        (1, "/media/Band/Record/01.mp3", "A Record"),
        (2, "/media/Band/Record/02.mp3", "A Record"),
        (3, "/media/Books/Narrator/Tale/01.mp3", "A Tale"),
    ] {
        stores
            .put(MediaItem {
                id,
                path: path.into(),
                title: format!("t{id}"),
                kind: MediaKind::Audio,
                probe: MediaProbe {
                    album: Some(album.into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
    }
    stores.backfill_library_ids().await.unwrap();
    state.set_libraries(stores.libraries().await.unwrap());
    let app = test::init_service(build_app(state.clone())).await;
    let albums = |parent: Option<&str>| {
        let app = &app;
        let token = token.clone();
        let mut uri = format!(
            "/Users/{}/Items?IncludeItemTypes=MusicAlbum&Recursive=true&SortBy=SortName",
            uid.0.simple()
        );
        if let Some(parent) = parent {
            uri.push_str(&format!("&ParentId={parent}"));
        }
        async move {
            let req = test::TestRequest::get()
                .uri(&uri)
                .insert_header(("X-Emby-Token", token.as_str()))
                .to_request();
            let v: serde_json::Value =
                serde_json::from_slice(&test::call_and_read_body(app, req).await).unwrap();
            let names = v["Items"]
                .as_array()
                .unwrap_or_else(|| panic!("{uri}: {v}"))
                .iter()
                .map(|i| {
                    (
                        i["Name"].as_str().unwrap().to_owned(),
                        i["PharosAudiobook"].as_bool().unwrap_or(false),
                    )
                })
                .collect::<Vec<_>>();
            (names, v["TotalRecordCount"].as_u64())
        }
    };
    assert_eq!(
        albums(Some(&books)).await,
        (vec![("A Tale".to_owned(), true)], Some(1)),
        "a Books library lists its audiobooks, not the music around it"
    );
    assert_eq!(
        albums(Some(&music)).await,
        (vec![("A Record".to_owned(), false)], Some(1)),
        "a music root leaves out the Books library nested in it"
    );
    assert_eq!(
        albums(None).await.1,
        Some(2),
        "with no ParentId every album is listed, as before"
    );
}
