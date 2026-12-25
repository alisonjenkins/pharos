//! Coverage for THIN → real endpoints: item metadata refresh + device
//! management (delete / options custom-name round-trip). Drives the real HTTP
//! surface through the shared fixture.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use actix_web::test;
use serde_json::Value;

use crate::common;
use common::{build_app, seed_rich};

async fn send(f: &common::Fixture, method: &str, uri: &str, token: &str) -> u16 {
    let app = test::init_service(build_app(f.state.clone())).await;
    let req = match method {
        "POST" => test::TestRequest::post(),
        "DELETE" => test::TestRequest::delete(),
        _ => test::TestRequest::get(),
    }
    .uri(uri)
    .insert_header(("X-Emby-Token", token))
    .to_request();
    test::call_service(&app, req).await.status().as_u16()
}

#[actix_web::test]
async fn refresh_item_admin_only() {
    let f = seed_rich().await;
    // Admin → 204 (kicks a background re-probe of the item's dir).
    assert_eq!(
        send(
            &f,
            "POST",
            &format!("/Items/{}/Refresh", f.rich_item_id),
            f.admin_token.as_str()
        )
        .await,
        204
    );
    // Non-admin → 403.
    assert_eq!(
        send(
            &f,
            "POST",
            &format!("/Items/{}/Refresh", f.rich_item_id),
            f.user_token.as_str()
        )
        .await,
        403
    );
    // Unknown item → 404.
    assert_eq!(
        send(&f, "POST", "/Items/999999/Refresh", f.admin_token.as_str()).await,
        404
    );
}

#[actix_web::test]
async fn device_options_custom_name_roundtrips() {
    let f = seed_rich().await;
    let app = test::init_service(build_app(f.state.clone())).await;

    // Set a custom name for the fixture's "test" device.
    let post = test::TestRequest::post()
        .uri("/Devices/Options?id=test")
        .insert_header(("X-Emby-Token", f.admin_token.as_str()))
        .set_json(serde_json::json!({ "CustomName": "Living Room TV" }))
        .to_request();
    assert_eq!(test::call_service(&app, post).await.status(), 204);

    // It shows up in the devices list.
    let get = test::TestRequest::get()
        .uri("/Devices")
        .insert_header(("X-Emby-Token", f.admin_token.as_str()))
        .to_request();
    let v: Value = serde_json::from_slice(&test::call_and_read_body(&app, get).await).unwrap();
    let named = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["Id"] == "test" && d["Name"] == "Living Room TV");
    assert!(named, "custom device name should appear in the list: {v}");
}

#[actix_web::test]
async fn delete_device_revokes_and_is_admin_only() {
    let f = seed_rich().await;
    // Non-admin → 403.
    assert_eq!(
        send(&f, "DELETE", "/Devices?id=test", f.user_token.as_str()).await,
        403
    );
    // Admin → 204.
    assert_eq!(
        send(&f, "DELETE", "/Devices?id=test", f.admin_token.as_str()).await,
        204
    );
}

#[actix_web::test]
async fn delete_device_accepts_repeated_ids() {
    use pharos_core::{TokenStore, UserStore};
    let f = seed_rich().await;
    let uid = f.state.stores.list().await.unwrap()[0].id;
    let a = f.state.stores.issue(uid, "dev-a").await.unwrap();
    let b = f.state.stores.issue(uid, "dev-b").await.unwrap();
    let c = f.state.stores.issue(uid, "dev-c").await.unwrap();
    let (a, b, c) = (
        a.0.expose().to_string(),
        b.0.expose().to_string(),
        c.0.expose().to_string(),
    );
    for t in [&a, &b, &c] {
        assert_eq!(send(&f, "GET", "/System/Info", t).await, 200);
    }
    assert_eq!(
        send(
            &f,
            "DELETE",
            "/Devices?id=dev-a&id=dev-b",
            f.admin_token.as_str()
        )
        .await,
        204
    );
    assert_eq!(send(&f, "GET", "/System/Info", &a).await, 401);
    assert_eq!(send(&f, "GET", "/System/Info", &b).await, 401);
    assert_eq!(send(&f, "GET", "/System/Info", &c).await, 200);
}

fn revoked_by(snapshotter: &pharos_test_metrics::CumulativeSnapshotter, by: &str) -> u64 {
    use metrics_util::debugging::DebugValue;
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .find_map(|(key, _, _, value)| match value {
            DebugValue::Counter(n)
                if key.key().name() == "pharos_session_revoked_total"
                    && key
                        .key()
                        .labels()
                        .any(|l| l.key() == "by" && l.value() == by) =>
            {
                Some(n)
            }
            _ => None,
        })
        .unwrap_or(0)
}

/// 051 G8 (V1597): an admin's delete counts each live session it removed as
/// `by=admin`, and the admin's own device as `by=user`; an API key or a
/// device nobody was signed in on counts nothing. Before #1604's CR fix,
/// counting every id the delete named, it read admin 3 and user 0.
#[actix_web::test]
async fn delete_device_counts_only_the_sessions_it_removed() {
    use metrics_util::debugging::DebuggingRecorder;
    use pharos_core::{TokenStore, UserStore};
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let f = seed_rich().await;
    let uid = f.state.stores.list().await.unwrap()[0].id;
    f.state.stores.issue(uid, "dev-a").await.unwrap();
    f.state.stores.issue(uid, "apikey:cli").await.unwrap();
    let own = f
        .state
        .stores
        .device_for_token(f.admin_token.as_str())
        .await
        .unwrap()
        .unwrap();
    // The delete names the admin's own device last, after the others.
    let uri = format!("/Devices?id=dev-a&id=apikey:cli&id=nobody&id={own}");
    assert_eq!(send(&f, "DELETE", &uri, f.admin_token.as_str()).await, 204);

    // The fixture signs both accounts in on one device id: the other
    // account's session there is an admin revoke, the admin's own is not.
    assert_eq!(
        revoked_by(&snapshotter, "admin"),
        2,
        "dev-a, and the other account on the admin's device id"
    );
    assert_eq!(
        revoked_by(&snapshotter, "user"),
        1,
        "the admin's own device"
    );
}

/// A child token's label names no device: deletion takes sessions only, so
/// it is refused rather than answered as a success that removed nothing
/// (CR on batch #1618). Without the refusal the answer would be 204.
#[actix_web::test]
async fn delete_device_refuses_a_child_token_label() {
    let f = seed_rich().await;
    for id in ["pharos-native:media", "Pharos-Native:Manage"] {
        let uri = format!("/Devices?id={id}");
        assert_eq!(
            send(&f, "DELETE", &uri, f.admin_token.as_str()).await,
            400,
            "{id}"
        );
    }
}
