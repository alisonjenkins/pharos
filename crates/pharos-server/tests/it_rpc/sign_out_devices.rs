#![allow(clippy::unwrap_used, clippy::expect_used)]
//! 051 G8 (FR-801/802, ADR-0169, V1597): a user sees each device they are
//! signed in on with its app and last use, signs one of the others out at
//! once, or all of them, and touches nothing else: not this device, not an
//! API key, not another user's device. Each device that goes is counted in
//! `pharos_session_revoked_total{by}` and named in an audit line.
//!
//! Disarm checks: with `sign_out_device` skipping its `devices_of` test,
//! `only_the_users_own_other_devices_can_be_signed_out` revokes the API key
//! and fails; with `record_revoked_sessions` returning early,
//! `each_device_signed_out_is_counted_and_audited` reads 0.

use std::time::Duration;

use metrics_util::debugging::DebuggingRecorder;
use pharos_api::pharos_capnp::{done, error, my_devices_result, session, signed_out_result};
use pharos_core::TokenStore as _;

use crate::common::seed_rich;
use crate::revocation::{connect, me_works, signed_in, start};
use crate::telemetry::{counter, session_for, subscriber, Captured};

/// (id, name, app, current, last used ms) per device, in the order served.
async fn devices(session: &session::Client) -> Vec<(String, String, String, bool, i64)> {
    let mut req = session.my_devices_request();
    req.get().init_ctx();
    let reply = req.send().promise.await.unwrap();
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        my_devices_result::Devices(list) => list
            .unwrap()
            .iter()
            .map(|d| {
                (
                    d.get_id().unwrap().to_string().unwrap(),
                    d.get_name().unwrap().to_string().unwrap(),
                    d.get_app().unwrap().to_string().unwrap(),
                    d.get_current(),
                    d.get_last_used_at_ms(),
                )
            })
            .collect(),
        my_devices_result::Error(_) => panic!("myDevices refused"),
    }
}

/// `Ok` or the refusal's kind.
async fn sign_out(session: &session::Client, device: &str) -> Result<(), &'static str> {
    let mut req = session.sign_out_device_request();
    req.get().init_ctx();
    req.get().set_device_id(device);
    let reply = req.send().promise.await.unwrap();
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        done::Ok(()) => Ok(()),
        done::Error(e) => Err(match e.unwrap().get_kind().which().unwrap() {
            error::kind::NotFound(_) => "not_found",
            error::kind::NotPermitted(_) => "not_permitted",
            error::kind::Invalid(_) => "invalid",
            _ => "other",
        }),
    }
}

async fn sign_out_others(session: &session::Client) -> u32 {
    let mut req = session.sign_out_other_devices_request();
    req.get().init_ctx();
    let reply = req.send().promise.await.unwrap();
    match reply.get().unwrap().get_result().unwrap().which().unwrap() {
        signed_out_result::Count(n) => n,
        signed_out_result::Error(_) => panic!("signOutOtherDevices refused"),
    }
}

#[actix_web::test]
async fn a_device_shows_its_app_and_last_use() {
    let (server, fx) = start().await;
    let phone = fx.state.stores.issue(fx.user_id, "phone").await.unwrap();
    fx.state
        .stores
        .set_token_client(phone.0.expose(), "Chrome on Android")
        .await
        .unwrap();
    fx.state
        .stores
        .touch_token(phone.0.expose(), 1_700_000_000)
        .await
        .unwrap();
    let (client, _closed) = connect(&server).await;
    let session = signed_in(&client, &fx.user_token).await;

    let listed = devices(&session).await;
    let phone = listed.iter().find(|d| d.0 == "phone").expect("listed");
    assert_eq!(
        phone.1, "Chrome on Android",
        "no custom name: the app names it"
    );
    assert_eq!(phone.2, "Chrome on Android");
    assert_eq!(phone.4, 1_700_000_000_000);
    let this = listed.iter().find(|d| d.3).expect("this device");
    assert_eq!(this.0, "test");
    assert!(
        this.4 > 1_700_000_000_000,
        "this session was just used: {this:?}"
    );
}

#[actix_web::test]
async fn signing_out_a_device_ends_its_connection_at_once() {
    let (server, fx) = start().await;
    let phone = fx.state.stores.issue(fx.user_id, "phone").await.unwrap();
    let (phone_client, phone_closed) = connect(&server).await;
    let phone_session = signed_in(&phone_client, phone.0.expose()).await;
    assert!(me_works(&phone_session).await);
    let (client, _closed) = connect(&server).await;
    let session = signed_in(&client, &fx.user_token).await;

    assert_eq!(sign_out(&session, "phone").await, Ok(()));

    let reason = tokio::time::timeout(Duration::from_secs(2), phone_closed)
        .await
        .expect("the signed-out device's connection must close at once")
        .expect("close frame");
    assert_eq!(reason.as_deref(), Some("revoked"));
    assert!(fx.state.stores.resolve(phone.0.expose()).await.is_err());
    assert!(me_works(&session).await, "this device stays signed in");
    let ids: Vec<String> = devices(&session).await.into_iter().map(|d| d.0).collect();
    assert_eq!(ids, ["test"]);
    // Already gone: nothing to sign out.
    assert_eq!(sign_out(&session, "phone").await, Err("not_found"));
}

#[actix_web::test]
async fn only_the_users_own_other_devices_can_be_signed_out() {
    let (server, fx) = start().await;
    let admin_tv = fx.state.stores.issue(fx.admin_id, "tv").await.unwrap();
    let key = fx
        .state
        .stores
        .issue(fx.user_id, "apikey:backup")
        .await
        .unwrap();
    let (client, _closed) = connect(&server).await;
    let session = signed_in(&client, &fx.user_token).await;

    assert_eq!(
        sign_out(&session, "test").await,
        Err("not_permitted"),
        "this device"
    );
    assert_eq!(
        sign_out(&session, "tv").await,
        Err("not_found"),
        "another user's"
    );
    assert_eq!(
        sign_out(&session, "apikey:backup").await,
        Err("not_found"),
        "an API key"
    );
    assert_eq!(sign_out(&session, "nope").await, Err("not_found"));
    assert_eq!(sign_out(&session, "  ").await, Err("invalid"));
    for live in [&fx.user_token, admin_tv.0.expose(), key.0.expose()] {
        assert!(
            fx.state.stores.resolve(live).await.is_ok(),
            "nothing was revoked"
        );
    }
}

#[actix_web::test]
async fn signing_out_everywhere_else_keeps_this_device_and_api_keys() {
    let (server, fx) = start().await;
    let phone = fx.state.stores.issue(fx.user_id, "phone").await.unwrap();
    let tablet = fx.state.stores.issue(fx.user_id, "tablet").await.unwrap();
    let key = fx
        .state
        .stores
        .issue(fx.user_id, "apikey:backup")
        .await
        .unwrap();
    let admin_tv = fx.state.stores.issue(fx.admin_id, "tv").await.unwrap();
    let (client, _closed) = connect(&server).await;
    let session = signed_in(&client, &fx.user_token).await;

    assert_eq!(sign_out_others(&session).await, 2);

    for gone in [&phone, &tablet] {
        assert!(fx.state.stores.resolve(gone.0.expose()).await.is_err());
    }
    for live in [&fx.user_token, key.0.expose(), admin_tv.0.expose()] {
        assert!(
            fx.state.stores.resolve(live).await.is_ok(),
            "{live} must stay"
        );
    }
    assert!(me_works(&session).await);
    assert_eq!(sign_out_others(&session).await, 0, "nothing else left");
}

/// This device goes on streaming after "Sign out everywhere else": the
/// media token its session minted is a child of the kept token and stays,
/// while another device's goes with its parent. Disarm check: without the
/// `parent_hash` clause in `revoke_sessions_except`, the kept child is
/// revoked and the first assertion fails.
#[actix_web::test]
async fn signing_out_everywhere_else_keeps_this_devices_media_token() {
    use pharos_core::{TokenId, TokenScope};
    let (server, fx) = start().await;
    let phone = fx.state.stores.issue(fx.user_id, "phone").await.unwrap();
    let child_of = |parent: &str| {
        let stores = fx.state.stores.clone();
        let parent = TokenId(stores.token_id(parent));
        let user = fx.user_id;
        async move {
            stores
                .issue_child_with_ttl(user, "media", 3600, TokenScope::Media, &parent)
                .await
                .unwrap()
                .secret
        }
    };
    let mine = child_of(&fx.user_token).await;
    let phones = child_of(phone.0.expose()).await;
    let (client, _closed) = connect(&server).await;
    let session = signed_in(&client, &fx.user_token).await;

    assert_eq!(sign_out_others(&session).await, 1);

    assert!(
        fx.state
            .stores
            .resolve_scoped(mine.0.expose())
            .await
            .is_ok(),
        "this device's media token stays"
    );
    assert!(fx
        .state
        .stores
        .resolve_scoped(phones.0.expose())
        .await
        .is_err());
}

/// The G8 signal: one count per device that went, labelled by who ended it,
/// and an audit line naming the account and the device.
#[actix_web::test]
async fn each_device_signed_out_is_counted_and_audited() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let logs = Captured::default();
    let _log = tracing::subscriber::set_default(subscriber(&logs));
    let fx = seed_rich().await;
    for device in ["phone", "tablet", "laptop"] {
        let t = fx.state.stores.issue(fx.user_id, device).await.unwrap();
        fx.state
            .stores
            .set_token_client(t.0.expose(), "Pharos TV")
            .await
            .unwrap();
    }
    // An older sign-in on this very device: "everywhere else" takes the
    // token, but the device stays, so it is neither counted nor audited
    // (CR on batch #1618). Verified red: without the kept-device filter in
    // `revoke_other_sessions` the count reads 3.
    fx.state.stores.issue(fx.user_id, "test").await.unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let client = crate::telemetry::connect(&fx);
            let session = session_for(&client, &fx.user_token).await;
            assert_eq!(sign_out(&session, "phone").await, Ok(()));
            assert_eq!(sign_out(&session, "phone").await, Err("not_found"));
            assert_eq!(sign_out(&session, "test").await, Err("not_permitted"));
            assert_eq!(sign_out_others(&session).await, 2);
        })
        .await;

    let by = |label| {
        counter(
            &snapshotter,
            "pharos_session_revoked_total",
            &[("by", label)],
        )
    };
    assert_eq!(by("user"), 3, "phone, then tablet and laptop");
    assert_eq!(by("admin") + by("password_change"), 0);
    let refused = |reason| {
        counter(
            &snapshotter,
            "pharos_device_sign_out_refused_total",
            &[("reason", reason)],
        )
    };
    assert_eq!(refused("not_signed_in"), 1);
    assert_eq!(refused("this_device"), 1);
    let text = logs.text();
    for device in ["phone", "tablet", "laptop"] {
        assert!(
            text.lines().any(|l| l.contains("audit: session revoked")
                && l.contains(&format!("device.id={device}"))
                && l.contains("account=\"guest\"")
                && l.contains("by=\"user\"")
                && l.contains("Pharos TV")),
            "{device}: {text}"
        );
    }
    assert!(
        !text.contains("device.id=test "),
        "this device was not revoked: {text}"
    );
}

/// A caller whose own session was revoked after it was let in has no
/// device to tell apart from the one named, so nothing goes: the other
/// sign-in on its device stays (CR on batch #1618). Disarm check: with a
/// missing device passing the self check, "phone" is signed out.
#[actix_web::test]
async fn a_caller_signed_out_meanwhile_signs_out_nothing() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let fx = seed_rich().await;
    let phone = fx.state.stores.issue(fx.user_id, "phone").await.unwrap();
    let refused = pharos_server::services::devices::sign_out_device(
        &fx.state,
        fx.user_id,
        "user",
        "a-token-revoked-meanwhile",
        "phone",
    )
    .await;
    assert!(matches!(
        refused,
        Err(pharos_server::services::devices::SignOutError::NotFound(_))
    ));
    assert!(fx.state.stores.resolve(phone.0.expose()).await.is_ok());
    assert_eq!(
        counter(
            &snapshotter,
            "pharos_device_sign_out_refused_total",
            &[("reason", "caller_signed_out")],
        ),
        1
    );
}
