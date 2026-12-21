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
    f.state
        .stores
        .put(extra(
            FEATURETTE,
            "/libA/A look-featurette.mkv",
            "A look",
            ExtraKind::Featurette,
        ))
        .await
        .unwrap();
    f.state
        .stores
        .put(extra(
            TRAILER,
            "/libA/Trailers/Zed.mkv",
            "Zed",
            ExtraKind::Trailer,
        ))
        .await
        .unwrap();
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
    f.state
        .stores
        .put(extra(
            TRAILER,
            "/libA/Trailers/Zed.mkv",
            "Zed",
            ExtraKind::Trailer,
        ))
        .await
        .unwrap();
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
