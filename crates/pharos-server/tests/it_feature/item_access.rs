//! V187 / B244: every by-id route answers an item outside the bearer's
//! `EnabledFolders` as 404, through `services::access`, and each refusal
//! counts under `pharos_item_access_denied_total{reason}`.
//! Disarm check: with `check_item` returning `Ok(())` first, every hidden
//! row below answers non-404 (or 200) and the counter reads 0.

use actix_web::{http::Method, test};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use pharos_core::{UserPolicy, UserStore as _};

use crate::common::{build_app, seed_rich, Fixture};

fn denied_total(snapshotter: &pharos_test_metrics::CumulativeSnapshotter, reason: &str) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(k, ..)| {
            let key = k.key();
            key.name() == "pharos_item_access_denied_total"
                && key
                    .labels()
                    .any(|l| l.key() == "reason" && l.value() == reason)
        })
        .map(|(.., v)| match v {
            DebugValue::Counter(n) => n,
            other => panic!("{other:?}"),
        })
        .sum()
}

/// One request per route class that takes an item id.
fn routes(f: &Fixture, id: u64) -> Vec<(Method, String)> {
    let uid = f.user_id.0.simple();
    vec![
        (Method::GET, format!("/Items/{id}")),
        (Method::GET, format!("/Users/{uid}/Items/{id}")),
        (Method::GET, format!("/Items/{id}/Ancestors")),
        (Method::GET, format!("/Items/{id}/Similar")),
        (Method::GET, format!("/Items/{id}/Collections")),
        (Method::GET, format!("/Items/{id}/PlaybackInfo")),
        (Method::GET, format!("/Items/{id}/Download")),
        (Method::GET, format!("/Items/{id}/InstantMix")),
        (Method::GET, format!("/Items/{id}/Waveform")),
        (Method::GET, format!("/Audio/{id}/Lyrics")),
        (Method::GET, format!("/MediaSegments/{id}")),
        (Method::GET, format!("/Videos/{id}/stream")),
        (Method::GET, format!("/Audio/{id}/universal")),
        (Method::GET, format!("/Videos/{id}/master.m3u8")),
        (Method::GET, format!("/Videos/{id}/hls1/main/0.ts")),
        (Method::GET, format!("/Videos/{id}/Trickplay/320/0.jpg")),
        (Method::POST, format!("/UserFavoriteItems/{id}")),
        (Method::POST, format!("/Users/{uid}/PlayedItems/{id}")),
    ]
}

async fn restrict_to_library_a(f: &Fixture) {
    let policy = UserPolicy {
        enable_all_folders: false,
        enabled_folders: vec![f.lib_a_wire.clone()],
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
}

#[actix_web::test]
async fn a_hidden_item_is_not_found_on_every_by_id_route() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    restrict_to_library_a(&f).await;
    let app = test::init_service(build_app(f.state.clone())).await;

    let mut failures = Vec::new();
    for (method, uri) in routes(&f, f.other_item_id) {
        let before = denied_total(&snapshotter, "library_not_allowed");
        let req = test::TestRequest::default()
            .method(method.clone())
            .uri(&uri)
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request();
        let status = test::call_service(&app, req).await.status().as_u16();
        let counted = denied_total(&snapshotter, "library_not_allowed") - before;
        if status != 404 || counted != 1 {
            failures.push(format!("{method} {uri}: {status}, counted {counted}"));
        }
    }
    assert!(
        failures.is_empty(),
        "hidden item not refused by the access check:\n{}",
        failures.join("\n")
    );
}

/// The same routes still reach an item in an allowed library: the check
/// withholds only what the policy hides.
#[actix_web::test]
async fn an_allowed_item_is_still_served() {
    let f = seed_rich().await;
    restrict_to_library_a(&f).await;
    let app = test::init_service(build_app(f.state.clone())).await;
    for uri in [
        format!("/Items/{}", f.rich_item_id),
        format!("/Items/{}/Ancestors", f.rich_item_id),
        format!("/Items/{}/PlaybackInfo", f.rich_item_id),
    ] {
        let req = test::TestRequest::get()
            .uri(&uri)
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request();
        let status = test::call_service(&app, req).await.status().as_u16();
        assert_eq!(status, 200, "{uri}");
    }
}

/// Without a token the stream route answers 401, not 404: auth comes first.
#[actix_web::test]
async fn a_stream_without_credentials_is_still_unauthorized() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::get()
        .uri(&format!("/Videos/{}/stream", f.other_item_id))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status().as_u16(), 401);
}

/// A playlist built before the restriction lists only the items its owner
/// may still reach.
#[actix_web::test]
async fn a_playlist_lists_only_reachable_items() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::post()
        .uri(&format!(
            "/Playlists?Name=Mix&Ids={},{}&MediaType=Video",
            f.rich_item_id, f.other_item_id
        ))
        .insert_header(("X-Emby-Token", f.user_token.as_str()))
        .to_request();
    let created: serde_json::Value = test::call_and_read_body_json(&app, req).await;
    let pid = created["Id"].as_str().unwrap().to_owned();

    restrict_to_library_a(&f).await;
    let req = test::TestRequest::get()
        .uri(&format!("/Playlists/{pid}/Items"))
        .insert_header(("X-Emby-Token", f.user_token.as_str()))
        .to_request();
    let page: serde_json::Value = test::call_and_read_body_json(&app, req).await;
    let ids: Vec<&str> = page["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["Id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert_eq!(page["TotalRecordCount"], 1);
}

fn get(token: &str, uri: &str) -> test::TestRequest {
    test::TestRequest::get()
        .uri(uri)
        .insert_header(("X-Emby-Token", token))
}

fn wire(id: u64) -> String {
    format!("{id:032x}")
}

fn item_ids(page: &serde_json::Value) -> Vec<String> {
    page["Items"]
        .as_array()
        .unwrap_or_else(|| panic!("no Items: {page}"))
        .iter()
        .map(|i| i["Id"].as_str().unwrap().to_owned())
        .collect()
}

/// Lists assembled outside a `MediaQuery` leave out what the policy hides:
/// the resume row and an allowed item's similar items.
#[actix_web::test]
async fn resume_and_similar_leave_out_hidden_items() {
    use pharos_core::{UserDataStore as _, UserItemData};
    let f = seed_rich().await;
    for id in [f.rich_item_id, f.other_item_id] {
        let data = UserItemData {
            last_played_position_ticks: 10_000_000,
            last_played_at: 1,
            ..UserItemData::default()
        };
        f.state
            .stores
            .set_user_data(f.user_id, id, data)
            .await
            .unwrap();
    }
    restrict_to_library_a(&f).await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let hidden = wire(f.other_item_id);

    let resume: serde_json::Value =
        test::call_and_read_body_json(&app, get(&f.user_token, "/UserItems/Resume").to_request())
            .await;
    let ids = item_ids(&resume);
    assert_eq!(ids, vec![wire(f.rich_item_id)], "{resume}");
    assert_eq!(resume["TotalRecordCount"], 1);

    let similar: serde_json::Value = test::call_and_read_body_json(
        &app,
        get(&f.user_token, &format!("/Items/{}/Similar", f.rich_item_id)).to_request(),
    )
    .await;
    assert!(!item_ids(&similar).contains(&hidden), "{similar}");
}

/// A show with episodes in two libraries lists, to a user allowed one of
/// them, only that library's episodes and the seasons they make up.
#[actix_web::test]
async fn a_series_lists_only_reachable_episodes_and_seasons() {
    use pharos_core::{LibraryStore as _, MediaItem, MediaKind, MediaStore as _, SeriesInfo};
    let f = seed_rich().await;
    let episode = |id: u64, lib: &str, season: u32| MediaItem {
        id,
        path: format!("/{lib}/Show/S{season:02}E01.mkv").into(),
        title: format!("Episode {id}"),
        kind: MediaKind::Episode,
        series: Some(SeriesInfo {
            series_name: "Show".into(),
            season_number: Some(season),
            episode_number: Some(1),
            ..SeriesInfo::default()
        }),
        ..MediaItem::default()
    };
    f.state.stores.put(episode(301, "libA", 1)).await.unwrap();
    f.state.stores.put(episode(302, "libB", 2)).await.unwrap();
    f.state.stores.backfill_library_ids().await.unwrap();
    restrict_to_library_a(&f).await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let series = pharos_jellyfin_api::dto::series_id_for_key(None, "Show");

    let episodes: serde_json::Value = test::call_and_read_body_json(
        &app,
        get(&f.user_token, &format!("/Shows/{series}/Episodes")).to_request(),
    )
    .await;
    assert_eq!(item_ids(&episodes), vec![wire(301)], "{episodes}");

    let seasons: serde_json::Value = test::call_and_read_body_json(
        &app,
        get(&f.user_token, &format!("/Shows/{series}/Seasons")).to_request(),
    )
    .await;
    let numbers: Vec<_> = seasons["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["IndexNumber"].clone())
        .collect();
    assert_eq!(numbers, vec![serde_json::json!(1)], "{seasons}");
}

/// Adding a hidden item to a playlist is refused like any other by-id use.
#[actix_web::test]
async fn adding_a_hidden_item_to_a_playlist_is_not_found() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::post()
        .uri(&format!(
            "/Playlists?Name=Mix&Ids={}&MediaType=Video",
            f.rich_item_id
        ))
        .insert_header(("X-Emby-Token", f.user_token.as_str()))
        .to_request();
    let created: serde_json::Value = test::call_and_read_body_json(&app, req).await;
    let pid = created["Id"].as_str().unwrap().to_owned();

    restrict_to_library_a(&f).await;
    let req = test::TestRequest::post()
        .uri(&format!("/Playlists/{pid}/Items?Ids={}", f.other_item_id))
        .insert_header(("X-Emby-Token", f.user_token.as_str()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status().as_u16(), 404);
    let page: serde_json::Value = test::call_and_read_body_json(
        &app,
        get(&f.user_token, &format!("/Playlists/{pid}/Items")).to_request(),
    )
    .await;
    assert_eq!(item_ids(&page), vec![wire(f.rich_item_id)], "{page}");
}

/// Lists and aggregates built straight from the item cache (latest, next
/// up, artists, albums, music genres, counts, the album shortcut of
/// `/Items`) leave out items in libraries the user may not reach.
#[actix_web::test]
async fn cache_built_lists_leave_out_hidden_libraries() {
    use pharos_core::{
        LibraryStore as _, MediaItem, MediaKind, MediaProbe, MediaStore as _, SeriesInfo,
    };
    let f = seed_rich().await;
    f.state
        .stores
        .put(MediaItem {
            id: 302,
            path: "/libB/Hidden Show/S01E01.mkv".into(),
            title: "Hidden Episode".into(),
            kind: MediaKind::Episode,
            series: Some(SeriesInfo {
                series_name: "Hidden Show".into(),
                season_number: Some(1),
                episode_number: Some(1),
                ..SeriesInfo::default()
            }),
            ..MediaItem::default()
        })
        .await
        .unwrap();
    f.state
        .stores
        .put(MediaItem {
            id: 303,
            path: "/libB/hidden-track.flac".into(),
            title: "Hidden Track".into(),
            kind: MediaKind::Audio,
            probe: MediaProbe {
                artist: Some("Hidden Artist".into()),
                album_artist: Some("Hidden Artist".into()),
                album: Some("Hidden Album".into()),
                genre: Some("Hiddenwave".into()),
                ..MediaProbe::default()
            },
            ..MediaItem::default()
        })
        .await
        .unwrap();
    f.state.stores.backfill_library_ids().await.unwrap();
    restrict_to_library_a(&f).await;
    let app = test::init_service(build_app(f.state.clone())).await;

    let mut leaks = Vec::new();
    for uri in [
        "/Items/Latest",
        "/Shows/NextUp",
        "/Artists",
        "/Albums",
        "/MusicGenres",
        "/Items?IncludeItemTypes=MusicAlbum&Recursive=true",
    ] {
        let resp = test::call_service(&app, get(&f.user_token, uri).to_request()).await;
        assert_eq!(resp.status().as_u16(), 200, "{uri}");
        let body = String::from_utf8(test::read_body(resp).await.to_vec()).unwrap();
        for hidden in [
            "Other Movie",
            "Hidden Episode",
            "Hidden Show",
            "Hidden Artist",
            "Hidden Album",
            "Hiddenwave",
        ] {
            if body.contains(hidden) {
                leaks.push(format!("{uri} lists {hidden}"));
            }
        }
    }
    let counts: serde_json::Value =
        test::call_and_read_body_json(&app, get(&f.user_token, "/Items/Counts").to_request()).await;
    for (field, want) in [
        ("MovieCount", 1),
        ("EpisodeCount", 0),
        ("SeriesCount", 0),
        ("SongCount", 0),
        ("AlbumCount", 0),
        ("ArtistCount", 0),
    ] {
        if counts[field] != want {
            leaks.push(format!("/Items/Counts {field} = {}", counts[field]));
        }
    }
    assert!(
        leaks.is_empty(),
        "hidden items listed:\n{}",
        leaks.join("\n")
    );
}

/// Routes that serve an item's images. V225: anonymous like Jellyfin's, since
/// `<img>` tags and the native apps' image loaders send no credential; V189:
/// with a credential, a hidden item is 404 like any by-id route.
fn image_routes(id: u64) -> Vec<String> {
    vec![
        format!("/Items/{id}/Images"),
        format!("/Items/{id}/Images/Primary"),
        format!("/Items/{id}/Images/Backdrop/0"),
        format!("/Items/{id}/Images/Chapter/0"),
    ]
}

/// Routes that serve an item's subtitle and font files. V189: without a
/// credential each answers 401 and counts `unauthenticated`; their
/// `DeliveryUrl`s carry the caller's token.
fn subtitle_routes(id: u64) -> Vec<String> {
    vec![
        format!("/Videos/{id}/Subtitles/0/Stream.vtt"),
        format!("/Videos/{id}/{id}/Subtitles/0/Stream.js"),
        format!("/Videos/{id}/Subtitles/0/Subtitles.srt"),
        format!("/Videos/{id}/Subtitles/0/Stream.ass"),
        format!("/Videos/{id}/Attachments/0"),
    ]
}

#[actix_web::test]
async fn file_routes_refuse_anonymous_and_hidden_requests() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    restrict_to_library_a(&f).await;
    let app = test::init_service(build_app(f.state.clone())).await;

    let mut failures = Vec::new();
    for uri in subtitle_routes(f.rich_item_id) {
        let before = denied_total(&snapshotter, "unauthenticated");
        let req = test::TestRequest::get().uri(&uri).to_request();
        let status = test::call_service(&app, req).await.status().as_u16();
        let counted = denied_total(&snapshotter, "unauthenticated") - before;
        if status != 401 || counted != 1 {
            failures.push(format!("anonymous {uri}: {status}, counted {counted}"));
        }
    }
    for uri in image_routes(f.other_item_id)
        .into_iter()
        .chain(subtitle_routes(f.other_item_id))
    {
        let before = denied_total(&snapshotter, "library_not_allowed");
        let req = test::TestRequest::get()
            .uri(&format!("{uri}?api_key={}", f.user_token))
            .to_request();
        let status = test::call_service(&app, req).await.status().as_u16();
        let counted = denied_total(&snapshotter, "library_not_allowed") - before;
        if status != 404 || counted != 1 {
            failures.push(format!("hidden {uri}: {status}, counted {counted}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// B286: jellyfin-web's `<img>` URL (`?fillHeight=…&quality=96&tag=…`) and the
/// native apps' image loaders carry no credential, and a stale cookie or a
/// revoked token must not cost a client its artwork either. None is answered
/// 401 or counted as a refusal. Disarm check: with the image
/// routes back on `require_bearer`, every request here is 401.
#[actix_web::test]
async fn image_routes_serve_anonymous_requests() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    restrict_to_library_a(&f).await;
    let app = test::init_service(build_app(f.state.clone())).await;

    let mut failures = Vec::new();
    for id in [f.rich_item_id, f.other_item_id] {
        for uri in image_routes(id) {
            for (label, req) in [
                (
                    "anonymous",
                    test::TestRequest::get().uri(&format!(
                        "{uri}?fillHeight=446&quality=96&tag=0123456789abcdef"
                    )),
                ),
                (
                    "revoked token",
                    test::TestRequest::get().uri(&format!("{uri}?api_key=not-a-token")),
                ),
                (
                    "stale cookie",
                    test::TestRequest::get()
                        .uri(&uri)
                        .insert_header(("Cookie", "JellyfinAuth=not-a-token")),
                ),
            ] {
                let before = denied_total(&snapshotter, "unauthenticated");
                let status = test::call_service(&app, req.to_request())
                    .await
                    .status()
                    .as_u16();
                let counted = denied_total(&snapshotter, "unauthenticated") - before;
                if status == 401 || counted != 0 {
                    failures.push(format!("{label} {uri}: {status}, counted {counted}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// B258: `/Search/Hints` answers only what the bearer may see. A user
/// restricted to library B searching for library A's title, studio, tag or
/// cast gets no hint for any of them, and still finds library B's item.
/// Disarm check: with `search_hints` ignoring the policy again, every
/// hidden term below returns a hint.
#[actix_web::test]
async fn search_hints_answer_only_visible_items() {
    let f = seed_rich().await;
    let policy = UserPolicy {
        enable_all_folders: false,
        enabled_folders: vec![f.lib_b_wire.clone()],
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
    let app = test::init_service(build_app(f.state.clone())).await;
    let hints = |term: &str| {
        test::TestRequest::get()
            .uri(&format!("/Search/Hints?searchTerm={term}"))
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request()
    };

    let mut leaked = Vec::new();
    for term in ["Rich", "Pharos", "award", "Jane", "Action"] {
        let body: serde_json::Value = test::call_and_read_body_json(&app, hints(term)).await;
        let names: Vec<&str> = body["SearchHints"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| h["Name"].as_str())
            .collect();
        if !names.is_empty() {
            leaked.push(format!("{term}: {names:?}"));
        }
    }
    assert!(
        leaked.is_empty(),
        "hidden library A leaked:\n{}",
        leaked.join("\n")
    );

    let body: serde_json::Value = test::call_and_read_body_json(&app, hints("Other")).await;
    assert_eq!(body["SearchHints"][0]["Name"], "Other Movie", "{body}");
    let browse: serde_json::Value = test::call_and_read_body_json(&app, hints("")).await;
    assert!(!browse.to_string().contains("Rich Movie"), "{browse}");

    // Restricted to the library that holds them, the same names answer.
    restrict_to_library_a(&f).await;
    let mut missing = Vec::new();
    for term in ["Rich", "Pharos", "award", "Jane"] {
        let body: serde_json::Value = test::call_and_read_body_json(&app, hints(term)).await;
        if body["SearchHints"].as_array().unwrap().is_empty() {
            missing.push(term);
        }
    }
    assert!(missing.is_empty(), "visible names missing: {missing:?}");
}

fn entity_hidden_total(
    snapshotter: &pharos_test_metrics::CumulativeSnapshotter,
    kind: &str,
) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(k, ..)| {
            let key = k.key();
            key.name() == "pharos_entity_hidden_total"
                && key.labels().any(|l| l.key() == "kind" && l.value() == kind)
        })
        .map(|(.., v)| match v {
            DebugValue::Counter(n) => n,
            other => panic!("{other:?}"),
        })
        .sum()
}

/// B262: `/Genres`, `/Studios`, `/Tags` and `/Persons` list a genre, studio,
/// tag or person only through items the bearer may see, with counts over
/// those items, and `/Persons/{id}` answers a person with none as 404.
/// Disarm check: with the listings back on the store-wide rows, library A's
/// names answer to a user restricted to library B and nothing is counted.
#[actix_web::test]
async fn entity_lists_answer_only_through_visible_items() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let get = |uri: &str| {
        test::TestRequest::get()
            .uri(uri)
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request()
    };
    let lists = [
        ("/Genres", "genre", "Action"),
        ("/Studios", "studio", "Pharos Studios"),
        ("/Tags", "tag", "award-winner"),
        ("/Persons", "person", "Jane Star"),
    ];

    // Restricted to library A, which holds them: each answers, counted once.
    restrict_to_library_a(&f).await;
    let mut jane = String::new();
    for (uri, _, name) in lists {
        let body: serde_json::Value = test::call_and_read_body_json(&app, get(uri)).await;
        let row = body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["Name"] == name)
            .unwrap_or_else(|| panic!("{uri} lost visible {name}: {body}"))
            .clone();
        assert_eq!(row["ChildCount"], 1, "{uri}: {row}");
        if uri == "/Persons" {
            jane = row["Id"].as_str().unwrap().to_string();
        }
    }
    let resp = test::call_service(&app, get(&format!("/Persons/{jane}"))).await;
    assert_eq!(resp.status(), 200);

    // Restricted to library B: none of library A's names answer.
    let policy = UserPolicy {
        enable_all_folders: false,
        enabled_folders: vec![f.lib_b_wire.clone()],
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
    let mut leaked = Vec::new();
    for (uri, kind, name) in lists {
        let body: serde_json::Value = test::call_and_read_body_json(&app, get(uri)).await;
        let names: Vec<&str> = body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["Name"].as_str())
            .collect();
        if !names.is_empty() {
            leaked.push(format!("{uri} ({name} hidden): {names:?}"));
        }
        if entity_hidden_total(&snapshotter, kind) == 0 {
            leaked.push(format!("{uri}: nothing counted under kind={kind}"));
        }
    }
    let resp = test::call_service(&app, get(&format!("/Persons/{jane}"))).await;
    if resp.status() != 404 {
        leaked.push(format!("/Persons/{{id}}: {}", resp.status()));
    }
    assert!(
        leaked.is_empty(),
        "library A leaked:\n{}",
        leaked.join("\n")
    );
}

/// B263: a genre or person reached by id answers only through items the
/// bearer may see (V200). `/Items/{genre id}` and a person's portrait answer
/// a hidden one as they answer an id that names nothing.
/// Disarm check: with the by-id routes skipping `visible_entity`, the genre
/// answers 200 with library A's count and the portrait redirects.
#[actix_web::test]
async fn an_entity_by_id_answers_only_through_visible_items() {
    use pharos_core::PersonStore as _;
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    f.state
        .stores
        .upsert_person(
            "Jane Star",
            None,
            None,
            Some("https://img.example/jane.jpg"),
        )
        .await
        .unwrap();
    let app = test::init_service(build_app(f.state.clone())).await;
    let get = |uri: &str| {
        test::TestRequest::get()
            .uri(uri)
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request()
    };
    let id_of = |body: &serde_json::Value, name: &str| {
        body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["Name"] == name)
            .unwrap_or_else(|| panic!("{name} missing: {body}"))["Id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let genres: serde_json::Value = test::call_and_read_body_json(&app, get("/Genres")).await;
    let persons: serde_json::Value = test::call_and_read_body_json(&app, get("/Persons")).await;
    let (action, jane) = (id_of(&genres, "Action"), id_of(&persons, "Jane Star"));
    let genre_uri = format!("/Items/{action}");
    let portrait_uri = format!("/Items/{jane}/Images/Primary");

    // Unrestricted, then restricted to library A, which holds them: both
    // answer.
    let genre: serde_json::Value = test::call_and_read_body_json(&app, get(&genre_uri)).await;
    assert_eq!(genre["ChildCount"], 1, "{genre}");
    let resp = test::call_service(&app, get(&portrait_uri)).await;
    assert_eq!(resp.status(), 302);
    restrict_to_library_a(&f).await;
    let genre: serde_json::Value = test::call_and_read_body_json(&app, get(&genre_uri)).await;
    assert_eq!(genre["ChildCount"], 1, "{genre}");
    let resp = test::call_service(&app, get(&portrait_uri)).await;
    assert_eq!(resp.status(), 302);

    // Restricted to library B: both answer as an id naming nothing does,
    // each counted.
    let policy = UserPolicy {
        enable_all_folders: false,
        enabled_folders: vec![f.lib_b_wire.clone()],
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
    let mut leaked = Vec::new();
    let bogus = "f".repeat(32);
    for (uri, missing, kind) in [
        (&genre_uri, format!("/Items/{bogus}"), "genre"),
        (
            &portrait_uri,
            format!("/Items/{bogus}/Images/Primary"),
            "person",
        ),
    ] {
        let want = test::call_service(&app, get(&missing)).await.status();
        let before = entity_hidden_total(&snapshotter, kind);
        let status = test::call_service(&app, get(uri)).await.status();
        let counted = entity_hidden_total(&snapshotter, kind) - before;
        if status != want || counted != 1 {
            leaked.push(format!(
                "{uri}: {status} (missing: {want}), counted {counted}"
            ));
        }
    }
    assert!(
        leaked.is_empty(),
        "library A leaked:\n{}",
        leaked.join("\n")
    );
}

/// B264: a box set is shared by every user and has no library of its own,
/// so it answers only through members the bearer may see (V200): listed by
/// `/Collections`, `/Items?IncludeItemTypes=BoxSet` and
/// `/Items/{id}/Collections` with its count over those members, and
/// `/Items/{collection id}` answers one with none as an unknown id does.
/// Disarm check: with the box set routes back on the store-wide rows,
/// library A's box set lists for a user restricted to library B, "Mixed"
/// counts both members, and nothing is counted.
#[actix_web::test]
async fn a_box_set_answers_only_through_visible_members() {
    use pharos_core::CollectionStore as _;
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    let (rich, other) = (f.rich_item_id, f.other_item_id);
    let only_a = f
        .state
        .stores
        .create_collection("Only A", &[rich])
        .await
        .unwrap()
        .wire_id;
    f.state
        .stores
        .create_collection("Mixed", &[rich, other])
        .await
        .unwrap();
    let app = test::init_service(build_app(f.state.clone())).await;
    let get = |uri: &str| {
        test::TestRequest::get()
            .uri(uri)
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request()
    };
    let rows = |body: &serde_json::Value| -> Vec<(String, u64)> {
        body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["Name"].as_str().unwrap().to_string(),
                    i["ChildCount"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let listings = [
        "/Collections".to_string(),
        "/Items?IncludeItemTypes=BoxSet".to_string(),
    ];

    // Restricted to library A: both box sets list, Mixed with its one
    // visible member.
    restrict_to_library_a(&f).await;
    for uri in &listings {
        let body: serde_json::Value = test::call_and_read_body_json(&app, get(uri)).await;
        let mut got = rows(&body);
        got.sort();
        assert_eq!(
            got,
            vec![("Mixed".to_string(), 1), ("Only A".to_string(), 1)],
            "{uri}"
        );
    }
    let resp = test::call_service(&app, get(&format!("/Items/{only_a}"))).await;
    assert_eq!(resp.status(), 200);

    // Restricted to library B: Only A is gone everywhere, Mixed counts only
    // library B's member.
    let policy = UserPolicy {
        enable_all_folders: false,
        enabled_folders: vec![f.lib_b_wire.clone()],
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
    let mut leaked = Vec::new();
    for uri in listings
        .iter()
        .cloned()
        .chain([format!("/Items/{other}/Collections")])
    {
        let body: serde_json::Value = test::call_and_read_body_json(&app, get(&uri)).await;
        let got = rows(&body);
        if got != vec![("Mixed".to_string(), 1)] {
            leaked.push(format!("{uri}: {got:?}"));
        }
    }
    let bogus = "f".repeat(32);
    let want = test::call_service(&app, get(&format!("/Items/{bogus}")))
        .await
        .status();
    let status = test::call_service(&app, get(&format!("/Items/{only_a}")))
        .await
        .status();
    if status != want {
        leaked.push(format!("/Items/{{only A}}: {status} (missing: {want})"));
    }
    if entity_hidden_total(&snapshotter, "collection") == 0 {
        leaked.push("nothing counted under kind=collection".into());
    }
    assert!(
        leaked.is_empty(),
        "library A leaked:\n{}",
        leaked.join("\n")
    );
}

fn syncplay_hidden_total(
    snapshotter: &pharos_test_metrics::CumulativeSnapshotter,
    route: &str,
) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(k, ..)| {
            let key = k.key();
            key.name() == "pharos_syncplay_group_hidden_total"
                && key
                    .labels()
                    .any(|l| l.key() == "route" && l.value() == route)
        })
        .map(|(.., v)| match v {
            DebugValue::Counter(n) => n,
            other => panic!("{other:?}"),
        })
        .sum()
}

/// B265: a SyncPlay group is listed to, and joined by, only a user who may
/// see every item in its queue (V201): its name, its members and what it
/// plays are otherwise another library's. Disarm check: with `may_see_queue`
/// answering true, the library A group lists for a user restricted to
/// library B and neither route counts a refusal.
#[actix_web::test]
async fn a_syncplay_group_answers_only_a_user_who_may_see_its_queue() {
    use pharos_sync::group::GroupMsg;
    use pharos_sync::messages::MemberId;
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    let sinks = pharos_sync::MemberSinks::new();
    let registry = pharos_sync::GroupRegistry::spawn(std::sync::Arc::new(
        pharos_sync::LocalDelivery::new(sinks.clone()),
    ));
    // A group playing library A's item, kept alive by its leader.
    let group = registry.create().await.unwrap();
    let (tx, _leader_rx) = tokio::sync::mpsc::channel(64);
    let leader = MemberId::new();
    sinks.insert(leader, 1, tx);
    let (reply, joined) = tokio::sync::oneshot::channel();
    group
        .tx
        .send(GroupMsg::AddMember {
            user: None,
            member_id: leader,
            name: "admin".into(),
            reply,
        })
        .await
        .unwrap();
    joined.await.unwrap();
    group
        .tx
        .send(GroupMsg::SetNewQueue {
            sender: leader,
            item_ids: vec![pharos_jellyfin_api::dto::wire_item_id(f.rich_item_id)],
            item_runtimes_ms: vec![None],
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
    assert_eq!(group.snapshot().await.unwrap().queue_item_ids.len(), 1);

    let app = test::init_service(
        build_app(f.state.clone())
            .app_data(actix_web::web::Data::new(registry))
            .app_data(actix_web::web::Data::new(sinks))
            .app_data(actix_web::web::Data::new(pharos_sync::SessionHub::new())),
    )
    .await;
    let list = || {
        test::TestRequest::get()
            .uri("/SyncPlay/List")
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request()
    };
    let group_id = group.group_id.to_string();

    restrict_to_library_a(&f).await;
    let body: serde_json::Value = test::call_and_read_body_json(&app, list()).await;
    assert_eq!(body[0]["GroupId"], group_id, "{body}");

    let policy = UserPolicy {
        enable_all_folders: false,
        enabled_folders: vec![f.lib_b_wire.clone()],
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
    let mut leaked = Vec::new();
    let body: serde_json::Value = test::call_and_read_body_json(&app, list()).await;
    if body.as_array().is_none_or(|a| !a.is_empty()) {
        leaked.push(format!("/SyncPlay/List: {body}"));
    }
    if syncplay_hidden_total(&snapshotter, "list") != 1 {
        leaked.push("list refusal not counted".into());
    }
    let join = test::TestRequest::post()
        .uri("/SyncPlay/Join")
        .insert_header(("X-Emby-Token", f.user_token.as_str()))
        .insert_header((
            "X-Emby-Authorization",
            "MediaBrowser Client=\"t\", Device=\"t\", DeviceId=\"d1\", Version=\"1\"",
        ))
        .set_json(serde_json::json!({ "GroupId": group_id }))
        .to_request();
    let status = test::call_service(&app, join).await.status();
    if syncplay_hidden_total(&snapshotter, "join") != 1 {
        leaked.push(format!("join ({status}) refusal not counted"));
    }
    assert!(
        leaked.is_empty(),
        "library A's group leaked:\n{}",
        leaked.join("\n")
    );
}

/// The type of the native socket's answer to a `Join` on `group_id`:
/// `joined`, or `error` when the group is refused.
async fn native_join_reply(
    server: &actix_test::TestServer,
    token: &str,
    group_id: pharos_sync::messages::GroupId,
) -> String {
    native_reply(
        server,
        token,
        serde_json::json!({ "type": "join", "group_id": group_id }),
    )
    .await
}

/// The type of the native socket's answer to `join` (a `Join` or
/// `CreateAndJoin`) after a `Hello` carrying `token`.
async fn native_reply(
    server: &actix_test::TestServer,
    token: &str,
    join: serde_json::Value,
) -> String {
    use futures_util::{SinkExt as _, StreamExt as _};
    let url = server.url("/sync/v1/ws").replacen("http", "ws", 1);
    let (_resp, mut ws) = awc::Client::new().ws(url).connect().await.unwrap();
    for msg in [
        serde_json::json!({
            "type": "hello", "token": token, "client": "t", "device_id": "d", "name": "n",
        }),
        join,
    ] {
        ws.send(awc::ws::Message::Text(msg.to_string().into()))
            .await
            .unwrap();
    }
    let deadline = std::time::Duration::from_secs(5);
    while let Ok(Some(frame)) = tokio::time::timeout(deadline, ws.next()).await {
        if let Ok(awc::ws::Frame::Text(text)) = frame {
            let msg: serde_json::Value = serde_json::from_slice(&text).unwrap();
            let kind = msg["type"].as_str().unwrap_or_default();
            if kind == "joined" || kind == "error" {
                return kind.to_string();
            }
        }
    }
    "no answer".into()
}

/// B265 / V201: a `Join` on the native `/sync/v1/ws` admits only a user who
/// may see the group's queue; a refusal reads as an unknown group.
/// Disarm check: with `StoreTokenResolver::joinable_group` skipping the access check, the user
/// restricted to library B receives `joined`.
#[actix_web::test]
async fn a_native_sync_join_needs_a_visible_queue() {
    use pharos_sync::group::GroupMsg;
    use pharos_sync::messages::MemberId;
    let f = seed_rich().await;
    let sinks = pharos_sync::MemberSinks::new();
    let registry = pharos_sync::GroupRegistry::spawn(std::sync::Arc::new(
        pharos_sync::LocalDelivery::new(sinks.clone()),
    ));
    // A group playing library A's item, kept alive by its leader.
    let group = registry.create().await.unwrap();
    let (tx, _leader_rx) = tokio::sync::mpsc::channel(64);
    let leader = MemberId::new();
    sinks.insert(leader, 1, tx);
    let (reply, joined) = tokio::sync::oneshot::channel();
    group
        .tx
        .send(GroupMsg::AddMember {
            user: None,
            member_id: leader,
            name: "admin".into(),
            reply,
        })
        .await
        .unwrap();
    joined.await.unwrap();
    group
        .tx
        .send(GroupMsg::SetNewQueue {
            sender: leader,
            item_ids: vec![pharos_jellyfin_api::dto::wire_item_id(f.rich_item_id)],
            item_runtimes_ms: vec![None],
            playing_index: 0,
            start_position_ms: 0,
        })
        .await
        .unwrap();
    assert_eq!(group.snapshot().await.unwrap().queue_item_ids.len(), 1);

    let state = f.state.clone();
    let server = actix_test::start(move || {
        actix_web::App::new()
            .app_data(state.clone())
            .app_data(actix_web::web::Data::new(registry.clone()))
            .app_data(actix_web::web::Data::new(sinks.clone()))
            .app_data(actix_web::web::Data::new(
                pharos_server::sync_resolver::build(state.clone().into_inner()),
            ))
            .configure(pharos_sync::ws::register)
    });

    let mut replies = Vec::new();
    let policy = UserPolicy {
        enable_all_folders: false,
        enabled_folders: vec![f.lib_b_wire.clone()],
        ..UserPolicy::default()
    };
    f.state.stores.set_policy(f.user_id, policy).await.unwrap();
    replies.push((
        "library B",
        native_join_reply(&server, &f.user_token, group.group_id).await,
    ));
    restrict_to_library_a(&f).await;
    replies.push((
        "library A",
        native_join_reply(&server, &f.user_token, group.group_id).await,
    ));
    replies.push((
        "admin",
        native_join_reply(&server, &f.admin_token, group.group_id).await,
    ));
    assert_eq!(
        replies,
        vec![
            ("library B", "error".to_string()),
            ("library A", "joined".to_string()),
            ("admin", "joined".to_string()),
        ]
    );
}

/// V582: a native `Join` of a group that is neither live nor a fresh persisted
/// snapshot is refused as an unknown group and spawns no group.
/// Disarm check: with `expect_join` back on `get_or_create`, the join is
/// admitted into a phantom empty group and the registry is no longer empty.
#[actix_web::test]
async fn a_native_sync_join_of_a_dead_group_spawns_nothing() {
    let f = seed_rich().await;
    let sinks = pharos_sync::MemberSinks::new();
    let registry = pharos_sync::GroupRegistry::spawn(std::sync::Arc::new(
        pharos_sync::LocalDelivery::new(sinks.clone()),
    ));
    let state = f.state.clone();
    let reg = registry.clone();
    let server = actix_test::start(move || {
        actix_web::App::new()
            .app_data(state.clone())
            .app_data(actix_web::web::Data::new(reg.clone()))
            .app_data(actix_web::web::Data::new(sinks.clone()))
            .app_data(actix_web::web::Data::new(
                pharos_server::sync_resolver::build(state.clone().into_inner()),
            ))
            .configure(pharos_sync::ws::register)
    });
    let dead = pharos_sync::messages::GroupId::new();
    assert_eq!(
        native_join_reply(&server, &f.admin_token, dead).await,
        "error"
    );
    assert!(registry.get(dead).await.unwrap().is_none());
    assert!(registry.list().await.unwrap().is_empty());
}

/// Tag policies used by the B266 tests: blocking the rich item's tag, and
/// allowing only it. Names differ in case from the stored `award-winner`.
fn tag_policies() -> [(&'static str, UserPolicy, bool); 2] {
    [
        (
            "blocked",
            UserPolicy {
                blocked_tags: vec!["Award-Winner".into()],
                ..UserPolicy::default()
            },
            false,
        ),
        (
            "allowed",
            UserPolicy {
                allowed_tags: vec!["AWARD-WINNER".into()],
                ..UserPolicy::default()
            },
            true,
        ),
    ]
}

/// B266: `BlockedTags` hides an item carrying one of them and `AllowedTags`
/// shows only items carrying one, on every query-scoped list (`/Items`,
/// `/Search/Hints`, `/Tags`). Names match without regard to case.
/// Disarm check: with `apply_policy_scope` setting no `tag_scope`, the
/// blocked user lists the rich item.
#[actix_web::test]
async fn tag_lists_narrow_every_query_scoped_list() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let (rich, other) = (wire(f.rich_item_id), wire(f.other_item_id));
    let mut wrong = Vec::new();
    for (label, policy, rich_visible) in tag_policies() {
        f.state.stores.set_policy(f.user_id, policy).await.unwrap();
        let page: serde_json::Value = test::call_and_read_body_json(
            &app,
            get(&f.user_token, "/Items?Recursive=true").to_request(),
        )
        .await;
        let ids = item_ids(&page);
        let seen = (ids.contains(&rich), ids.contains(&other));
        if seen != (rich_visible, !rich_visible) {
            wrong.push(format!("{label} /Items (rich, other) = {seen:?}"));
        }
        let hints: serde_json::Value = test::call_and_read_body_json(
            &app,
            get(&f.user_token, "/Search/Hints?searchTerm=Rich").to_request(),
        )
        .await;
        let hinted = hints["SearchHints"]
            .as_array()
            .is_some_and(|h| !h.is_empty());
        if hinted != rich_visible {
            wrong.push(format!("{label} /Search/Hints: {hints}"));
        }
        let tags: serde_json::Value =
            test::call_and_read_body_json(&app, get(&f.user_token, "/Tags").to_request()).await;
        let tagged = tags.to_string().contains("award-winner");
        if tagged != rich_visible {
            wrong.push(format!("{label} /Tags: {tags}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// B266: the parental cap and the tag lists hide an item from every by-id
/// route and from the lists built outside a `MediaQuery`, as the library
/// allow-list does. Each by-id refusal answers 404 and counts once under
/// its reason (`parental_rating`, `tag`).
/// Disarm check: with `check_item` and `retain_visible` short-circuiting on
/// `enable_all_folders` again, the rich item is served to both users.
#[actix_web::test]
async fn the_parental_cap_and_tags_hide_an_item_everywhere() {
    use pharos_core::{UserDataStore as _, UserItemData};
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    for id in [f.rich_item_id, f.other_item_id] {
        let data = UserItemData {
            last_played_position_ticks: 10_000_000,
            last_played_at: 1,
            ..UserItemData::default()
        };
        f.state
            .stores
            .set_user_data(f.user_id, id, data)
            .await
            .unwrap();
    }
    let app = test::init_service(build_app(f.state.clone())).await;
    let capped = UserPolicy {
        // The rich item is rated PG-13; the other item is unrated.
        max_parental_rating: Some(0),
        ..UserPolicy::default()
    };
    let blocked = UserPolicy {
        blocked_tags: vec!["Award-Winner".into()],
        ..UserPolicy::default()
    };

    let mut failures = Vec::new();
    for (reason, policy) in [("parental_rating", capped), ("tag", blocked)] {
        f.state.stores.set_policy(f.user_id, policy).await.unwrap();
        for (method, uri) in routes(&f, f.rich_item_id) {
            let before = denied_total(&snapshotter, reason);
            let req = test::TestRequest::default()
                .method(method.clone())
                .uri(&uri)
                .insert_header(("X-Emby-Token", f.user_token.as_str()))
                .to_request();
            let status = test::call_service(&app, req).await.status().as_u16();
            let counted = denied_total(&snapshotter, reason) - before;
            if status != 404 || counted != 1 {
                failures.push(format!(
                    "{reason}: {method} {uri}: {status}, counted {counted}"
                ));
            }
        }
        let other = format!("/Items/{}", f.other_item_id);
        let status = test::call_service(&app, get(&f.user_token, &other).to_request())
            .await
            .status();
        if status != 200 {
            failures.push(format!("{reason}: visible {other}: {status}"));
        }
        let resume: serde_json::Value = test::call_and_read_body_json(
            &app,
            get(&f.user_token, "/UserItems/Resume").to_request(),
        )
        .await;
        if item_ids(&resume) != vec![wire(f.other_item_id)] {
            failures.push(format!("{reason}: /UserItems/Resume {resume}"));
        }
        let counts: serde_json::Value =
            test::call_and_read_body_json(&app, get(&f.user_token, "/Items/Counts").to_request())
                .await;
        if counts["MovieCount"] != 1 {
            failures.push(format!("{reason}: /Items/Counts {counts}"));
        }
        let latest =
            test::call_service(&app, get(&f.user_token, "/Items/Latest").to_request()).await;
        let body = String::from_utf8(test::read_body(latest).await.to_vec()).unwrap();
        if body.contains("Rich") {
            failures.push(format!("{reason}: /Items/Latest {body}"));
        }
    }
    assert!(
        failures.is_empty(),
        "item hidden by the parental cap or a tag was served:\n{}",
        failures.join("\n")
    );
}

/// B1593 / V1612: the filter facets (`/Items/Filters`, `/Items/Filters2`)
/// aggregate only what the user may open. A rating, genre, studio or tag that
/// only a hidden item carries, and its count, would name that item.
/// Disarm check: without `apply_policy_scope` in `build_facet_base`, the
/// capped user is shown PG-13, Action and Pharos Studios.
#[actix_web::test]
async fn filter_facets_leave_out_what_the_policy_hides() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let capped = UserPolicy {
        // The rich item is rated PG-13; the other item is unrated.
        max_parental_rating: Some(0),
        ..UserPolicy::default()
    };
    let walled = UserPolicy {
        enable_all_folders: false,
        enabled_folders: Vec::new(),
        ..UserPolicy::default()
    };
    let hidden = ["PG-13", "Action", "Drama", "Pharos Studios", "award-winner"];

    // Positive control: unrestricted, the rich item's facets are there.
    let open = test::call_service(&app, get(&f.user_token, "/Items/Filters2").to_request()).await;
    let open = String::from_utf8(test::read_body(open).await.to_vec()).unwrap();
    assert!(
        hidden.iter().all(|v| open.contains(v)),
        "control: unrestricted facets lack the rich item: {open}"
    );

    let mut failures = Vec::new();
    for (label, policy) in [("parental_rating", capped), ("library", walled)] {
        f.state.stores.set_policy(f.user_id, policy).await.unwrap();
        for uri in ["/Items/Filters", "/Items/Filters2"] {
            let resp = test::call_service(&app, get(&f.user_token, uri).to_request()).await;
            assert_eq!(resp.status(), 200, "{label} {uri}");
            let body = String::from_utf8(test::read_body(resp).await.to_vec()).unwrap();
            for v in hidden {
                if body.contains(v) {
                    failures.push(format!("{label} {uri} names {v}: {body}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `pharos_syncplay_access_denied_total{need}` so far.
fn syncplay_access_denied_total(
    snapshotter: &pharos_test_metrics::CumulativeSnapshotter,
    need: &str,
) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(k, ..)| {
            k.key().name() == "pharos_syncplay_access_denied_total"
                && k.key()
                    .labels()
                    .any(|l| l.key() == "need" && l.value() == need)
        })
        .map(|(.., v)| match v {
            DebugValue::Counter(n) => n,
            other => panic!("{other:?}"),
        })
        .sum()
}

/// B266: `SyncPlayAccess` is enforced as in Jellyfin. `None` may not list,
/// join or create a group, `JoinGroups` may not create one, and
/// `CreateAndJoinGroups` may do all three. A refused HTTP request answers
/// 403 and counts under `pharos_syncplay_access_denied_total{need}`; the
/// native socket refuses `CreateAndJoin` as an error.
/// Disarm check: with `sync_play_allows` answering true, every request is
/// served and nothing is counted.
#[actix_web::test]
async fn sync_play_access_gates_listing_joining_and_creating() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    let sinks = pharos_sync::MemberSinks::new();
    let registry = pharos_sync::GroupRegistry::spawn(std::sync::Arc::new(
        pharos_sync::LocalDelivery::new(sinks.clone()),
    ));
    let group = registry.create().await.unwrap();
    let app = test::init_service(
        build_app(f.state.clone())
            .app_data(actix_web::web::Data::new(registry.clone()))
            .app_data(actix_web::web::Data::new(sinks.clone()))
            .app_data(actix_web::web::Data::new(pharos_sync::SessionHub::new())),
    )
    .await;
    let state = f.state.clone();
    let server = actix_test::start(move || {
        actix_web::App::new()
            .app_data(state.clone())
            .app_data(actix_web::web::Data::new(registry.clone()))
            .app_data(actix_web::web::Data::new(sinks.clone()))
            .app_data(actix_web::web::Data::new(
                pharos_server::sync_resolver::build(state.clone().into_inner()),
            ))
            .configure(pharos_sync::ws::register)
    });
    let request = |method: Method, uri: &str| {
        let req = test::TestRequest::default()
            .method(method)
            .uri(uri)
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .insert_header((
                "X-Emby-Authorization",
                "MediaBrowser Client=\"t\", Device=\"t\", DeviceId=\"d1\", Version=\"1\"",
            ));
        match uri {
            "/SyncPlay/Join" => {
                req.set_json(serde_json::json!({ "GroupId": group.group_id.to_string() }))
            }
            "/SyncPlay/New" => req.set_json(serde_json::json!({ "GroupName": "g" })),
            _ => req,
        }
        .to_request()
    };

    let mut got = Vec::new();
    for access in ["None", "JoinGroups", "CreateAndJoinGroups"] {
        let policy = UserPolicy {
            sync_play_access: access.into(),
            ..UserPolicy::default()
        };
        f.state.stores.set_policy(f.user_id, policy).await.unwrap();
        let (join_before, create_before) = (
            syncplay_access_denied_total(&snapshotter, "join"),
            syncplay_access_denied_total(&snapshotter, "create"),
        );
        let mut statuses = Vec::new();
        for (method, uri) in [
            (Method::GET, "/SyncPlay/List"),
            (Method::POST, "/SyncPlay/Join"),
            (Method::POST, "/SyncPlay/New"),
        ] {
            let status = test::call_service(&app, request(method, uri))
                .await
                .status();
            statuses.push(status.as_u16());
        }
        let native = native_reply(
            &server,
            &f.user_token,
            serde_json::json!({ "type": "create_and_join" }),
        )
        .await;
        got.push((
            access,
            statuses,
            native,
            syncplay_access_denied_total(&snapshotter, "join") - join_before,
            syncplay_access_denied_total(&snapshotter, "create") - create_before,
        ));
    }
    // The native refusal is counted on the test server's thread, outside
    // this thread's recorder, so only the HTTP refusals show here.
    assert_eq!(
        got,
        vec![
            ("None", vec![403, 403, 403], "error".to_string(), 2, 1),
            ("JoinGroups", vec![200, 204, 403], "error".to_string(), 0, 1),
            (
                "CreateAndJoinGroups",
                vec![200, 204, 204],
                "joined".to_string(),
                0,
                0
            ),
        ]
    );
}

fn queue_refused_total(
    snapshotter: &pharos_test_metrics::CumulativeSnapshotter,
    via: &str,
    reason: &str,
) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(k, ..)| {
            let key = k.key();
            key.name() == "pharos_syncplay_queue_refused_total"
                && key.labels().any(|l| l.key() == "via" && l.value() == via)
                && key
                    .labels()
                    .any(|l| l.key() == "reason" && l.value() == reason)
        })
        .map(|(.., v)| match v {
            DebugValue::Counter(n) => n,
            other => panic!("{other:?}"),
        })
        .sum()
}

/// A live SyncPlay group whose members are the given users, each on its own
/// device registered in the hub so the HTTP routes resolve it.
struct SyncParty {
    registry: pharos_sync::GroupRegistry,
    sinks: pharos_sync::MemberSinks,
    hub: pharos_sync::SessionHub,
    group: pharos_sync::group::GroupHandle,
    _rxs: Vec<tokio::sync::mpsc::Receiver<pharos_sync::messages::ServerMsg>>,
}

async fn sync_party(
    members: &[(pharos_core::UserId, Option<pharos_core::UserId>, &str)],
) -> SyncParty {
    use pharos_sync::group::GroupMsg;
    let sinks = pharos_sync::MemberSinks::new();
    let hub = pharos_sync::SessionHub::new();
    let registry = pharos_sync::GroupRegistry::spawn(std::sync::Arc::new(
        pharos_sync::LocalDelivery::new(sinks.clone()),
    ));
    let group = registry.create().await.unwrap();
    let mut rxs = Vec::new();
    for (uid, recorded, device) in members {
        let key = format!("{}:{device}", uid.0.simple());
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let reg = hub.register(key.clone(), "member".into(), tx.clone());
        sinks.insert(reg.member_id, reg.gen, tx);
        hub.attach_group(&key, group.clone());
        let (reply, joined) = tokio::sync::oneshot::channel();
        group
            .tx
            .send(GroupMsg::AddMember {
                user: *recorded,
                member_id: reg.member_id,
                name: "member".into(),
                reply,
            })
            .await
            .unwrap();
        joined.await.unwrap();
        rxs.push(rx);
    }
    SyncParty {
        registry,
        sinks,
        hub,
        group,
        _rxs: rxs,
    }
}

fn sync_post(token: &str, device: &str, uri: &str, body: serde_json::Value) -> test::TestRequest {
    test::TestRequest::post()
        .uri(uri)
        .insert_header(("X-Emby-Token", token))
        .insert_header(("X-Emby-Device-Id", device))
        .set_json(body)
}

fn set_new_queue(item: u64) -> serde_json::Value {
    serde_json::json!({
        "PlayingQueue": [pharos_jellyfin_api::dto::wire_item_id(item)],
        "PlayingItemPosition": 0,
        "StartPositionTicks": 0,
    })
}

fn queue(item: u64) -> serde_json::Value {
    serde_json::json!({
        "ItemIds": [pharos_jellyfin_api::dto::wire_item_id(item)],
        "Mode": "Queue",
    })
}

/// B268: a SyncPlay queue change applies only when every member's user may
/// see every new item (V201), Jellyfin's `AllUsersHaveAccessToQueue`.
/// Otherwise the change answers 204, applies nothing, and counts under
/// `pharos_syncplay_queue_refused_total{via,reason}`. Disarm check: with
/// `may_queue` answering true, the library B item lands in the queue and
/// nothing counts.
#[actix_web::test]
async fn a_syncplay_queue_change_needs_every_member_to_see_its_items() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    restrict_to_library_a(&f).await;
    let p = sync_party(&[
        (f.admin_id, Some(f.admin_id), "dev-admin"),
        (f.user_id, Some(f.user_id), "dev-guest"),
    ])
    .await;
    let group = p.group.clone();
    let app = test::init_service(
        build_app(f.state.clone())
            .app_data(actix_web::web::Data::new(p.registry))
            .app_data(actix_web::web::Data::new(p.sinks))
            .app_data(actix_web::web::Data::new(p.hub)),
    )
    .await;
    let queued = || async { group.snapshot().await.unwrap().queue_item_ids };
    let (a, b) = (
        pharos_jellyfin_api::dto::wire_item_id(f.rich_item_id),
        pharos_jellyfin_api::dto::wire_item_id(f.other_item_id),
    );
    let admin = f.admin_token.as_str();
    let guest = f.user_token.as_str();

    // Positive control: both members may see library A's item.
    let req = sync_post(
        admin,
        "dev-admin",
        "/SyncPlay/SetNewQueue",
        set_new_queue(f.rich_item_id),
    );
    assert_eq!(
        test::call_service(&app, req.to_request()).await.status(),
        204
    );
    assert_eq!(queued().await, std::slice::from_ref(&a));

    let mut failures = Vec::new();
    let req = sync_post(
        admin,
        "dev-admin",
        "/SyncPlay/SetNewQueue",
        set_new_queue(f.other_item_id),
    );
    let status = test::call_service(&app, req.to_request()).await.status();
    if status != 204 || queued().await != [a.clone()] {
        failures.push(format!(
            "admin SetNewQueue of B: {status}, queue {:?}",
            queued().await
        ));
    }
    let req = sync_post(
        admin,
        "dev-admin",
        "/SyncPlay/Queue",
        queue(f.other_item_id),
    );
    let status = test::call_service(&app, req.to_request()).await.status();
    if status != 204 || queued().await != [a.clone()] {
        failures.push(format!(
            "admin Queue of B: {status}, queue {:?}",
            queued().await
        ));
    }
    let req = sync_post(
        guest,
        "dev-guest",
        "/SyncPlay/Queue",
        queue(f.other_item_id),
    );
    let status = test::call_service(&app, req.to_request()).await.status();
    if status != 204 || queued().await != [a.clone()] {
        failures.push(format!(
            "guest Queue of B: {status}, queue {:?}",
            queued().await
        ));
    }
    for (via, reason) in [
        ("set_new_queue", "member"),
        ("queue", "member"),
        ("queue", "queuer"),
    ] {
        let n = queue_refused_total(&snapshotter, via, reason);
        if n != 1 {
            failures.push(format!("{via}/{reason} counted {n}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    // A change everyone may see still applies.
    let req = sync_post(guest, "dev-guest", "/SyncPlay/Queue", queue(f.rich_item_id));
    assert_eq!(
        test::call_service(&app, req.to_request()).await.status(),
        204
    );
    assert_eq!(queued().await, [a.clone(), a]);
    assert!(!queued().await.contains(&b));
}

/// B268: a member whose user was not recorded (it joined before ADR 0032)
/// blocks a queue change until it reconnects, since nobody can say what it
/// may see. Disarm check: with the `None` member skipped, the queue applies
/// and `unknown_member` reads 0.
#[actix_web::test]
async fn a_member_with_no_recorded_user_blocks_a_queue_change() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    let p = sync_party(&[
        (f.admin_id, Some(f.admin_id), "dev-admin"),
        (f.user_id, None, "dev-old"),
    ])
    .await;
    let group = p.group.clone();
    let app = test::init_service(
        build_app(f.state.clone())
            .app_data(actix_web::web::Data::new(p.registry))
            .app_data(actix_web::web::Data::new(p.sinks))
            .app_data(actix_web::web::Data::new(p.hub)),
    )
    .await;

    let req = sync_post(
        &f.admin_token,
        "dev-admin",
        "/SyncPlay/SetNewQueue",
        set_new_queue(f.rich_item_id),
    );
    assert_eq!(
        test::call_service(&app, req.to_request()).await.status(),
        204
    );
    assert!(group.snapshot().await.unwrap().queue_item_ids.is_empty());
    assert_eq!(
        queue_refused_total(&snapshotter, "set_new_queue", "unknown_member"),
        1
    );
}

/// B268: `/SyncPlay/New` seeds a group from its creator's now-playing item
/// only when the creator may see it (V201). Disarm check: with the seed's
/// `may_queue` skipped, the library B item seeds the group and `seed/queuer`
/// reads 0.
#[actix_web::test]
async fn a_new_group_is_seeded_only_with_an_item_its_creator_may_see() {
    use pharos_server::sessions::SessionEvent;
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    restrict_to_library_a(&f).await;
    let sinks = pharos_sync::MemberSinks::new();
    let hub = pharos_sync::SessionHub::new();
    let registry = pharos_sync::GroupRegistry::spawn(std::sync::Arc::new(
        pharos_sync::LocalDelivery::new(sinks.clone()),
    ));
    let mut rxs = Vec::new();
    for (device, item) in [("dev-b", f.other_item_id), ("dev-a", f.rich_item_id)] {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let key = format!("{}:{device}", f.user_id.0.simple());
        let reg = hub.register(key, "guest".into(), tx.clone());
        sinks.insert(reg.member_id, reg.gen, tx);
        rxs.push(rx);
        f.state
            .sessions
            .apply(SessionEvent::Started {
                supports_remote_control: true,
                session_id: device.into(),
                user_id: f.user_id,
                user_name: "guest".into(),
                device_id: device.into(),
                device_name: "d".into(),
                client: "c".into(),
                version: "1".into(),
                item_id: pharos_jellyfin_api::dto::wire_item_id(item),
                position_ticks: 0,
            })
            .await
            .unwrap();
    }
    let app = test::init_service(
        build_app(f.state.clone())
            .app_data(actix_web::web::Data::new(registry))
            .app_data(actix_web::web::Data::new(sinks))
            .app_data(actix_web::web::Data::new(hub.clone())),
    )
    .await;

    let mut seeded = Vec::new();
    for device in ["dev-b", "dev-a"] {
        let req = sync_post(
            &f.user_token,
            device,
            "/SyncPlay/New",
            serde_json::json!({ "GroupName": "g" }),
        );
        assert_eq!(
            test::call_service(&app, req.to_request()).await.status(),
            204
        );
        let key = format!("{}:{device}", f.user_id.0.simple());
        let group = hub.resolve(&key).unwrap().group.expect("joined a group");
        seeded.push(group.snapshot().await.unwrap().queue_item_ids);
    }
    assert_eq!(
        seeded,
        [
            vec![],
            vec![pharos_jellyfin_api::dto::wire_item_id(f.rich_item_id)]
        ]
    );
    assert_eq!(queue_refused_total(&snapshotter, "seed", "queuer"), 1);
}
