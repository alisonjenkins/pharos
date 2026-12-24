//! Feature inventory — **user permission / policy** (gap B, backlog T68).
//!
//! jellyfin-web's dashboard writes a large `UserPolicy` on
//! `POST /Users/{id}/Policy` (library access, parental control, disable/hide,
//! session limits, feature flags). pharos's domain `UserPolicy` has one field
//! (`admin`), so every other key is dropped on write and hardcoded on read,
//! and none is enforced.
//!
//! Round-trip tests POST a policy then GET it back and assert the field
//! survived; enforcement tests assert the *behaviour* the policy implies.
//! All assertions are on the Jellyfin wire JSON. The `#[ignore]`d tests are
//! the T68 backlog.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use actix_web::test;
use serde_json::{json, Value};

use crate::common;
use common::{build_app, seed_rich};

/// POST a policy body for `uid` (as the admin); return the HTTP status.
async fn post_policy(f: &common::Fixture, uid: &str, policy: Value) -> u16 {
    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::post()
        .uri(&format!("/Users/{uid}/Policy"))
        .insert_header(("X-Emby-Token", f.admin_token.as_str()))
        .set_json(&policy)
        .to_request();
    test::call_service(&app, req).await.status().as_u16()
}

/// GET `uid`'s current `Policy` object via the admin `/Users` list (which
/// carries every user's Policy), robust to whether a single-user GET is
/// admin-readable.
async fn read_policy(f: &common::Fixture, uid: &str) -> Value {
    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::get()
        .uri("/Users")
        .insert_header(("X-Emby-Token", f.admin_token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let users: Value = serde_json::from_slice(&body).unwrap();
    users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["Id"] == uid)
        .expect("target user present in /Users")["Policy"]
        .clone()
}

fn guest(f: &common::Fixture) -> String {
    f.user_id.0.simple().to_string()
}

// ---- live: confirmed-working surfaces ----

#[actix_web::test]
async fn policy_roundtrip_is_administrator() {
    let f = seed_rich().await;
    let g = guest(&f);
    assert_eq!(
        post_policy(&f, &g, json!({ "IsAdministrator": true })).await,
        204
    );
    assert_eq!(read_policy(&f, &g).await["IsAdministrator"], true);
}

#[actix_web::test]
async fn policy_grants_syncplay_access() {
    // jellyfin-web hides the group-watch (SyncPlay) UI — and "create a group"
    // silently no-ops — unless Policy.SyncPlayAccess grants it.
    let f = seed_rich().await;
    let g = guest(&f);
    assert_eq!(
        read_policy(&f, &g).await["SyncPlayAccess"],
        "CreateAndJoinGroups"
    );
}

/// The route exists (returns 200) but currently serves an empty array.
#[actix_web::test]
async fn localization_parental_ratings_route_present() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::get()
        .uri("/Localization/ParentalRatings")
        .insert_header(("X-Emby-Token", f.admin_token.as_str()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);
}

#[actix_web::test]
async fn localization_parental_ratings_nonempty() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::get()
        .uri("/Localization/ParentalRatings")
        .insert_header(("X-Emby-Token", f.admin_token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(
        !v.as_array().unwrap().is_empty(),
        "parental-ratings picker needs a non-empty rating list"
    );
}

/// B1592 / V1603: a limit picked from the catalogue lets that rating through
/// and nothing above it. The catalogue serves the gating table's own scores,
/// so jellyfin-web's picker and Manage set the limit they show.
/// Disarm check: with the old fixed catalogue (PG-13 = 7), a PG-13 limit
/// hides the PG-13 item.
#[actix_web::test]
async fn a_rating_picked_from_the_catalogue_lets_that_rating_through() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::get()
        .uri("/Localization/ParentalRatings")
        .insert_header(("X-Emby-Token", f.admin_token.as_str()))
        .to_request();
    let catalogue: Value = test::call_and_read_body_json(&app, req).await;
    let score = |name: &str| {
        catalogue
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["Name"] == name)
            .unwrap_or_else(|| panic!("{name} missing from {catalogue}"))["Value"]
            .as_i64()
            .unwrap()
    };
    let g = guest(&f);
    // The rich item is rated PG-13.
    let rich = format!("/Items/{}", f.rich_item_id);
    let status_at = |limit: i64| {
        let (f, g, app, rich) = (&f, &g, &app, &rich);
        async move {
            assert_eq!(
                post_policy(f, g, json!({ "MaxParentalRating": limit })).await,
                204
            );
            let req = test::TestRequest::get()
                .uri(rich)
                .insert_header(("X-Emby-Token", f.user_token.as_str()))
                .to_request();
            test::call_service(app, req).await.status().as_u16()
        }
    };
    assert_eq!(
        status_at(score("PG-13")).await,
        200,
        "PG-13 limit hid PG-13"
    );
    assert_eq!(status_at(score("PG")).await, 404, "PG limit showed PG-13");
    assert_eq!(status_at(score("12A")).await, 404, "12A limit showed PG-13");
    assert_eq!(status_at(score("15")).await, 200, "15 limit hid PG-13");
}

/// V1603: Manage changes one field by reading the policy, changing it and
/// posting the whole object back (B1590), so a policy read and written back
/// must come back the same, every restriction intact.
#[actix_web::test]
async fn a_policy_read_and_written_back_is_unchanged() {
    let f = seed_rich().await;
    let g = guest(&f);
    let restricted = json!({
        "IsDisabled": true,
        "EnableAllFolders": false,
        "EnabledFolders": [f.lib_a_wire.clone()],
        "MaxParentalRating": 13,
        "BlockUnratedItems": ["Movie"],
        "BlockedTags": ["x"],
        "EnableLiveTvAccess": false,
    });
    assert_eq!(post_policy(&f, &g, restricted).await, 204);
    let read = read_policy(&f, &g).await;
    assert_eq!(post_policy(&f, &g, read.clone()).await, 204);
    assert_eq!(read_policy(&f, &g).await, read);
    assert_eq!(read["MaxParentalRating"], 13);
    assert_eq!(read["IsDisabled"], true);
}

/// PATCH the named policy fields for `uid` as `token`; the HTTP status.
async fn patch_policy(f: &common::Fixture, token: &str, uid: &str, patch: Value) -> u16 {
    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::patch()
        .uri(&format!("/Users/{uid}/Policy"))
        .insert_header(("X-Emby-Token", token))
        .set_json(&patch)
        .to_request();
    test::call_service(&app, req).await.status().as_u16()
}

/// V1603 (B1590): `PATCH /Users/{id}/Policy` changes only the fields it
/// names, so Manage's age controls cannot replay an admin bit, a library
/// wall, a disabled flag or the other age field from an earlier read. An
/// unknown field is refused rather than ignored, and only an admin may patch.
/// Disarm check: treating the patch as a POST body (defaults for the rest)
/// drops `IsDisabled` and `EnabledFolders`.
#[actix_web::test]
async fn a_policy_patch_changes_only_the_fields_it_names() {
    let f = seed_rich().await;
    let g = guest(&f);
    assert_eq!(
        patch_policy(&f, &f.user_token, &g, json!({ "IsAdministrator": true })).await,
        403,
        "only an admin patches"
    );
    let restricted = json!({
        "IsDisabled": true,
        "EnableAllFolders": false,
        "EnabledFolders": [f.lib_a_wire.clone()],
        "MaxParentalRating": 13,
        "BlockUnratedItems": ["Movie"],
    });
    assert_eq!(post_policy(&f, &g, restricted).await, 204);
    let before = read_policy(&f, &g).await;

    assert_eq!(
        patch_policy(&f, &f.admin_token, &g, json!({ "MaxParentalRating": 10 })).await,
        204
    );
    let mut expected = before.clone();
    expected["MaxParentalRating"] = 10.into();
    assert_eq!(read_policy(&f, &g).await, expected);

    assert_eq!(
        patch_policy(&f, &f.admin_token, &g, json!({ "BlockUnratedItems": [] })).await,
        204
    );
    expected["BlockUnratedItems"] = json!([]);
    assert_eq!(read_policy(&f, &g).await, expected);

    assert_eq!(
        patch_policy(&f, &f.admin_token, &g, json!({ "MaxParentalRatin": 1 })).await,
        400,
        "a misspelt field is refused"
    );
    assert_eq!(
        read_policy(&f, &g).await,
        expected,
        "the refusal changed nothing"
    );
}

/// V1603 (B1590 review): a `PATCH` naming a key the policy object shows but
/// pharos does not store (`EnableMediaPlayback` is always true; the
/// management flags follow `IsAdministrator`) is refused, naming the field,
/// rather than answering 204 for a restriction never applied; and nothing is
/// written. Disarm check: checking only that the key is on the wire answers
/// 204.
#[actix_web::test]
async fn a_policy_patch_naming_a_field_pharos_does_not_store_is_refused() {
    let f = seed_rich().await;
    let g = guest(&f);
    let before = read_policy(&f, &g).await;
    let app = test::init_service(build_app(f.state.clone())).await;
    for key in [
        "EnableMediaPlayback",
        "EnableRemoteAccess",
        "EnableContentDeletion",
    ] {
        let req = test::TestRequest::patch()
            .uri(&format!("/Users/{g}/Policy"))
            .insert_header(("X-Emby-Token", f.admin_token.as_str()))
            .set_json(json!({ key: false, "MaxParentalRating": 3 }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status().as_u16(), 400, "{key}");
        let body = test::read_body(resp).await;
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains(key), "{key}: the refusal names it: {body}");
    }
    assert_eq!(
        read_policy(&f, &g).await,
        before,
        "a refused patch wrote nothing"
    );
}

/// V1603 (B1590 review): Manage sends the label it picked beside the score
/// (`PharosMaxParentalRatingLabel`); a score that label no longer has (an
/// editor opened before a restart changed the rating table) is refused 409
/// and writes nothing, so the stored limit always means the label shown. A
/// Jellyfin client sending the score alone is not checked. Disarm check:
/// dropping the label unchecked stores the stale score (204).
#[actix_web::test]
async fn an_age_limit_picked_from_a_stale_rating_list_is_refused() {
    let f = seed_rich().await;
    let g = guest(&f);
    let patch = |body: Value| {
        let (f, g) = (&f, &g);
        async move { patch_policy(f, &f.admin_token, g, body).await }
    };
    let pg13 = f.state.parental_ratings.score_of("PG-13").unwrap();
    assert_eq!(
        patch(json!({ "MaxParentalRating": pg13, "PharosMaxParentalRatingLabel": "PG-13" })).await,
        204
    );
    assert_eq!(read_policy(&f, &g).await["MaxParentalRating"], pg13);
    // The label is matched as the gate matches ratings, case folded.
    assert_eq!(
        patch(json!({ "MaxParentalRating": pg13, "PharosMaxParentalRatingLabel": "pg-13" })).await,
        204
    );
    for (stale, why) in [
        (
            json!({ "MaxParentalRating": pg13 - 6, "PharosMaxParentalRatingLabel": "PG-13" }),
            "old score",
        ),
        (
            json!({ "MaxParentalRating": 5, "PharosMaxParentalRatingLabel": "Gone-Rating" }),
            "label left the table",
        ),
    ] {
        assert_eq!(patch(stale).await, 409, "{why}");
        assert_eq!(
            read_policy(&f, &g).await["MaxParentalRating"],
            pg13,
            "{why}: nothing written"
        );
    }
    assert_eq!(
        patch(json!({ "MaxParentalRating": null, "PharosMaxParentalRatingLabel": "PG-13" })).await,
        400,
        "a label needs a score"
    );
    assert_eq!(
        patch(json!({ "MaxParentalRating": 3 })).await,
        204,
        "a Jellyfin client sends the score alone"
    );
    assert_eq!(read_policy(&f, &g).await["MaxParentalRating"], 3);
}

/// V1603 (B1590 review of #1617): Manage shows ratings that share a score as
/// one option and sends every label of it (`PharosMaxParentalRatingLabels`);
/// the pick is refused 409, writing nothing, when any of them, not only the
/// first, no longer has the score. A malformed list is 400. Disarm check:
/// checking only the first label stores the pick with the moved secondary
/// label (204).
#[actix_web::test]
async fn an_age_limit_whose_secondary_label_moved_is_refused() {
    let f = seed_rich().await;
    let g = guest(&f);
    let patch = |body: Value| {
        let (f, g) = (&f, &g);
        async move { patch_policy(f, &f.admin_token, g, body).await }
    };
    let pg13 = f.state.parental_ratings.score_of("PG-13").unwrap();
    let r = f.state.parental_ratings.score_of("R").unwrap();
    assert_ne!(pg13, r);
    assert_eq!(
        patch(json!({ "MaxParentalRating": pg13, "PharosMaxParentalRatingLabels": ["PG-13", "pg-13"] }))
            .await,
        204
    );
    assert_eq!(read_policy(&f, &g).await["MaxParentalRating"], pg13);
    // "R" stands in for a label shown in the PG-13 group that has since moved.
    assert_eq!(
        patch(json!({ "MaxParentalRating": pg13 - 1, "PharosMaxParentalRatingLabels": ["PG-13", "R"] }))
            .await,
        409
    );
    assert_eq!(
        patch(json!({ "MaxParentalRating": r, "PharosMaxParentalRatingLabels": ["R", "PG-13"] }))
            .await,
        409,
        "the secondary label is checked too"
    );
    assert_eq!(
        read_policy(&f, &g).await["MaxParentalRating"],
        pg13,
        "nothing written"
    );
    for bad in [json!([]), json!("PG-13"), json!([13])] {
        assert_eq!(
            patch(json!({ "MaxParentalRating": pg13, "PharosMaxParentalRatingLabels": bad })).await,
            400,
            "{bad}"
        );
    }
}

/// V1603 (B1590 review): a `PATCH` that does not name `IsDisabled` never
/// re-enables an account the lockout disabled, even when the lockout lands
/// while patches are in flight, and concurrent patches of different fields
/// all survive: the merge runs under the store's row lock, so
/// `disable_user` and each other patch fall wholly before or after it.
/// The lockout's start is swept across the patches' lifetimes. Disarm check:
/// a store `update_policy` that reads and writes outside a transaction fails
/// this within a few rounds.
#[actix_web::test]
async fn a_policy_patch_never_re_enables_a_locked_account() {
    let f = seed_rich().await;
    let g = guest(&f);
    let app = test::init_service(build_app(f.state.clone())).await;
    let patches = [
        json!({ "MaxParentalRating": 10 }),
        json!({ "BlockUnratedItems": [] }),
        json!({ "IsHidden": true }),
        json!({ "MaxActiveSessions": 2 }),
    ];
    for round in 0..24u64 {
        let base = json!({ "MaxParentalRating": 18, "BlockUnratedItems": ["Movie"] });
        assert_eq!(post_policy(&f, &g, base).await, 204);
        let requests = patches.iter().map(|patch| {
            let req = test::TestRequest::patch()
                .uri(&format!("/Users/{g}/Policy"))
                .insert_header(("X-Emby-Token", f.admin_token.as_str()))
                .set_json(patch)
                .to_request();
            test::call_service(&app, req)
        });
        let lockout = async {
            tokio::time::sleep(std::time::Duration::from_millis(round % 8)).await;
            pharos_core::UserStore::disable_user(&f.state.stores, f.user_id).await
        };
        let (responses, locked) = tokio::join!(futures_util::future::join_all(requests), lockout);
        locked.unwrap();
        for resp in responses {
            assert_eq!(resp.status().as_u16(), 204);
        }
        let p = read_policy(&f, &g).await;
        assert_eq!(
            p["IsDisabled"], true,
            "round {round}: a patch undid the lockout"
        );
        assert_eq!(
            p["MaxParentalRating"], 10,
            "round {round}: a patch was lost"
        );
        assert_eq!(
            p["BlockUnratedItems"],
            json!([]),
            "round {round}: a patch was lost"
        );
        assert_eq!(p["IsHidden"], true, "round {round}: a patch was lost");
        assert_eq!(p["MaxActiveSessions"], 2, "round {round}: a patch was lost");
    }
}

/// V577 (B1590 review): a `PATCH` naming `IsDisabled: false` starts the
/// account from a clean failed-login count in the same store write as the
/// flag, so a 204 means both landed; a patch that does not enable the account
/// leaves the count. Disarm check: dropping the reset from the policy write
/// (the old separate, unchecked reset removed) leaves the count at 3.
#[actix_web::test]
async fn a_policy_patch_that_re_enables_clears_the_failed_count_with_the_flag() {
    use pharos_core::UserStore;
    let f = seed_rich().await;
    let g = guest(&f);
    for _ in 0..2 {
        f.state.stores.record_failed_login(f.user_id).await.unwrap();
    }
    f.state.stores.disable_user(f.user_id).await.unwrap();
    assert_eq!(
        patch_policy(&f, &f.admin_token, &g, json!({ "IsHidden": true })).await,
        204
    );
    assert_eq!(
        f.state.stores.record_failed_login(f.user_id).await.unwrap(),
        3,
        "a patch that does not enable the account keeps the count"
    );
    assert_eq!(
        patch_policy(&f, &f.admin_token, &g, json!({ "IsDisabled": false })).await,
        204
    );
    assert_eq!(read_policy(&f, &g).await["IsDisabled"], false);
    assert_eq!(
        f.state.stores.record_failed_login(f.user_id).await.unwrap(),
        1,
        "the re-enable committed the clean count with the flag"
    );
}

// ---- backlog T68: persist the full policy field set ----

#[actix_web::test]
async fn policy_roundtrip_is_disabled() {
    let f = seed_rich().await;
    let g = guest(&f);
    assert_eq!(
        post_policy(&f, &g, json!({ "IsDisabled": true })).await,
        204
    );
    assert_eq!(read_policy(&f, &g).await["IsDisabled"], true);
}

#[actix_web::test]
async fn policy_roundtrip_is_hidden() {
    let f = seed_rich().await;
    let g = guest(&f);
    assert_eq!(post_policy(&f, &g, json!({ "IsHidden": true })).await, 204);
    assert_eq!(read_policy(&f, &g).await["IsHidden"], true);
}

#[actix_web::test]
async fn policy_roundtrip_enabled_folders() {
    let f = seed_rich().await;
    let g = guest(&f);
    let body = json!({ "EnableAllFolders": false, "EnabledFolders": [f.lib_a_wire] });
    assert_eq!(post_policy(&f, &g, body).await, 204);
    let p = read_policy(&f, &g).await;
    assert_eq!(p["EnableAllFolders"], false);
    assert_eq!(p["EnabledFolders"], json!([f.lib_a_wire]));
}

#[actix_web::test]
async fn policy_roundtrip_parental() {
    let f = seed_rich().await;
    let g = guest(&f);
    let body = json!({
        "MaxParentalRating": 7,
        "BlockUnratedItems": ["Movie"],
        "BlockedTags": ["gore"],
        "AllowedTags": ["family"],
        "AccessSchedules": [{ "DayOfWeek": "Sunday", "StartHour": 8.0, "EndHour": 20.0 }]
    });
    assert_eq!(post_policy(&f, &g, body).await, 204);
    let p = read_policy(&f, &g).await;
    assert_eq!(p["MaxParentalRating"], 7);
    assert_eq!(p["BlockedTags"], json!(["gore"]));
}

#[actix_web::test]
async fn policy_roundtrip_session_limits() {
    let f = seed_rich().await;
    let g = guest(&f);
    let body = json!({
        "MaxActiveSessions": 3,
        "LoginAttemptsBeforeLockout": 5,
        "RemoteClientBitrateLimit": 8_000_000
    });
    assert_eq!(post_policy(&f, &g, body).await, 204);
    let p = read_policy(&f, &g).await;
    assert_eq!(p["MaxActiveSessions"], 3);
    assert_eq!(p["LoginAttemptsBeforeLockout"], 5);
}

#[actix_web::test]
async fn policy_roundtrip_feature_flags() {
    let f = seed_rich().await;
    let g = guest(&f);
    let body = json!({
        "EnableLiveTvAccess": false,
        "EnableContentDownloading": false,
        "SyncPlayAccess": "None"
    });
    assert_eq!(post_policy(&f, &g, body).await, 204);
    let p = read_policy(&f, &g).await;
    assert_eq!(p["EnableLiveTvAccess"], false);
    assert_eq!(p["SyncPlayAccess"], "None");
}

// ---- backlog T68: enforce the policy (behaviour, not just echo) ----

#[actix_web::test]
async fn enforce_disabled_user_cannot_authenticate() {
    let f = seed_rich().await;
    let g = guest(&f);
    assert_eq!(
        post_policy(&f, &g, json!({ "IsDisabled": true })).await,
        204
    );

    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::post()
        .uri("/Users/AuthenticateByName")
        .set_json(json!({ "Username": "guest", "Pw": "hunter2" }))
        .to_request();
    let status = test::call_service(&app, req).await.status();
    assert!(
        status == 401 || status == 403,
        "disabled user must not authenticate, got {status}"
    );
}

#[actix_web::test]
async fn enforce_enabled_folders_filters_items() {
    let f = seed_rich().await;
    let g = guest(&f);
    // Restrict the guest to library A only.
    let body = json!({ "EnableAllFolders": false, "EnabledFolders": [f.lib_a_wire] });
    assert_eq!(post_policy(&f, &g, body).await, 204);

    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::get()
        .uri(&format!(
            "/Users/{g}/Items?IncludeItemTypes=Movie&Recursive=true"
        ))
        .insert_header(("X-Emby-Token", f.user_token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|it| it["Name"].as_str())
        .collect();
    assert!(
        names.contains(&"Rich Movie"),
        "library-A item should be visible"
    );
    assert!(
        !names.contains(&"Other Movie"),
        "library-B item must be hidden from a folder-restricted user"
    );
}

#[actix_web::test]
async fn enforce_max_parental_rating_filters_items() {
    let f = seed_rich().await;
    let g = guest(&f);
    // Rich Movie is rated PG-13; restrict the guest below that.
    let body = json!({ "MaxParentalRating": 0, "BlockUnratedItems": [] });
    assert_eq!(post_policy(&f, &g, body).await, 204);

    let app = test::init_service(build_app(f.state.clone())).await;
    let req = test::TestRequest::get()
        .uri(&format!(
            "/Users/{g}/Items?IncludeItemTypes=Movie&Recursive=true"
        ))
        .insert_header(("X-Emby-Token", f.user_token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|it| it["Name"].as_str())
        .collect();
    assert!(
        !names.contains(&"Rich Movie"),
        "PG-13 item must be filtered for a max-rating-0 user"
    );
}

/// B241: the library list honours `EnabledFolders` too, not only the item
/// queries: a user restricted to library A must not see library B's name.
#[actix_web::test]
async fn enforce_enabled_folders_filters_views() {
    let f = seed_rich().await;
    let g = guest(&f);
    let body = json!({ "EnableAllFolders": false, "EnabledFolders": [f.lib_a_wire] });
    assert_eq!(post_policy(&f, &g, body).await, 204);

    let app = test::init_service(build_app(f.state.clone())).await;
    for uri in [
        format!("/Users/{g}/Views"),
        format!("/UserViews?userId={g}"),
        "/UserViews/GroupingOptions".to_owned(),
        format!("/Users/{g}/GroupingOptions"),
        "/Library/MediaFolders".to_owned(),
    ] {
        let req = test::TestRequest::get()
            .uri(&uri)
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        let list = v.get("Items").unwrap_or(&v).as_array().unwrap().clone();
        let names: Vec<&str> = list.iter().filter_map(|it| it["Name"].as_str()).collect();
        assert!(names.contains(&"Movies A"), "{uri}: {names:?}");
        assert!(!names.contains(&"Movies B"), "{uri}: {names:?}");
    }

    // Nor does library B's own item fetch answer.
    for uri in [
        format!("/Items/{}", f.lib_b_wire),
        format!("/Users/{g}/Items/{}", f.lib_b_wire),
    ] {
        let req = test::TestRequest::get()
            .uri(&uri)
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        assert!(
            !String::from_utf8_lossy(&body).contains("Movies B"),
            "{uri}: {}",
            String::from_utf8_lossy(&body)
        );
    }
}

/// B243: `/Library/VirtualFolders` names every library and its root path, so
/// only an admin may read it, as in Jellyfin (`RequiresElevation`).
#[actix_web::test]
async fn virtual_folders_are_admin_only() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    for (token, want) in [(f.user_token.as_str(), 403), (f.admin_token.as_str(), 200)] {
        let req = test::TestRequest::get()
            .uri("/Library/VirtualFolders")
            .insert_header(("X-Emby-Token", token))
            .to_request();
        let status = test::call_service(&app, req).await.status().as_u16();
        assert_eq!(status, want);
    }
}

/// B245: the metadata-editing routes change what every user sees, and
/// RemoteImages/Download fetches a caller-chosen URL, so only an admin may
/// call them, as in Jellyfin (`RequiresElevation`).
#[actix_web::test]
async fn metadata_editing_routes_are_admin_only() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let id = f.rich_item_id;
    for (method, uri) in [
        (
            actix_web::http::Method::GET,
            format!("/Items/{id}/MetadataEditor"),
        ),
        (
            actix_web::http::Method::GET,
            format!("/Items/{id}/RemoteImages"),
        ),
        (
            actix_web::http::Method::GET,
            format!("/Items/{id}/RemoteImages/Providers"),
        ),
        (
            actix_web::http::Method::POST,
            format!("/Items/{id}/RemoteImages/Download?Type=Primary&ImageUrl=http://127.0.0.1:1/x"),
        ),
        (
            actix_web::http::Method::GET,
            format!("/Items/{id}/RemoteSearch/Movie"),
        ),
        (
            actix_web::http::Method::GET,
            format!("/Items/{id}/RemoteSearch/Series"),
        ),
        (
            actix_web::http::Method::POST,
            format!("/Items/{id}/Tags?Tags=x"),
        ),
        (
            actix_web::http::Method::DELETE,
            format!("/Items/{id}/Tags?Tags=x"),
        ),
    ] {
        let req = test::TestRequest::default()
            .method(method.clone())
            .uri(&uri)
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request();
        let status = test::call_service(&app, req).await.status().as_u16();
        assert_eq!(status, 403, "{method} {uri}");
    }
    let req = test::TestRequest::post()
        .uri(&format!("/Items/{id}/RemoteSearch/Apply"))
        .insert_header(("X-Emby-Token", f.user_token.as_str()))
        .set_json(serde_json::json!({ "Provider": "tmdb", "Id": "1" }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status().as_u16(), 403);
}

/// B261: box sets are shared by every user, so creating one or changing its
/// members is admin-only (V188), as in Jellyfin. A refused request answers
/// 403, leaves the box set as it was, and counts under
/// `pharos_admin_required_total`.
/// Disarm check: with the collection routes' `require_admin` removed, the
/// user's create and edits answer 200/204 and the members change.
#[actix_web::test]
async fn collection_editing_is_admin_only() {
    use pharos_core::CollectionStore as _;
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);

    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;
    let (rich, other) = (f.rich_item_id, f.other_item_id);
    let shared = f
        .state
        .stores
        .create_collection("Shared", &[rich])
        .await
        .unwrap()
        .wire_id;
    let mut answered = Vec::new();
    for (method, uri) in [
        (
            actix_web::http::Method::POST,
            format!("/Collections?Name=Mine&Ids={rich}"),
        ),
        (
            actix_web::http::Method::POST,
            format!("/Collections/{shared}/Items?Ids={other}"),
        ),
        (
            actix_web::http::Method::DELETE,
            format!("/Collections/{shared}/Items?Ids={rich}"),
        ),
    ] {
        let req = test::TestRequest::default()
            .method(method.clone())
            .uri(&uri)
            .insert_header(("X-Emby-Token", f.user_token.as_str()))
            .to_request();
        let status = test::call_service(&app, req).await.status().as_u16();
        if status != 403 {
            answered.push(format!("{method} {uri} → {status}"));
        }
    }
    assert!(
        answered.is_empty(),
        "a user edited box sets:\n{}",
        answered.join("\n")
    );
    assert_eq!(
        f.state.stores.collection_items(&shared).await.unwrap(),
        vec![rich]
    );
    let refused: u64 = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(k, ..)| k.key().name() == "pharos_admin_required_total")
        .map(|(.., v)| match v {
            metrics_util::debugging::DebugValue::Counter(n) => n,
            other => panic!("{other:?}"),
        })
        .sum();
    assert_eq!(refused, 3);
}
