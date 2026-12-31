#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Smoke tests for /socket. Full bidirectional WS roundtrip is tested in
//! the group actor unit tests; here we just confirm the route is wired,
//! enforces auth, and rejects non-upgrade requests.

use actix_web::{test, web, App};
use pharos_core::{SecretString, TokenStore, UserId, UserPolicy, UserRecord, UserStore};
use pharos_server::{
    api::jellyfin,
    auth::BuiltinAuth,
    state::{AppState, Stores},
};
use pharos_sync::{GroupRegistry, LocalDelivery, MemberSinks, SessionHub};

async fn seed() -> (
    web::Data<AppState>,
    web::Data<GroupRegistry>,
    web::Data<SessionHub>,
    web::Data<MemberSinks>,
    String,
) {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("p")).unwrap();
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
    let token = stores.issue(uid, "test").await.unwrap();
    let state = web::Data::new(AppState::new(stores, "t".into()));
    let member_sinks = MemberSinks::new();
    let registry = web::Data::new(GroupRegistry::spawn(std::sync::Arc::new(
        LocalDelivery::new(member_sinks.clone()),
    )));
    let hub = web::Data::new(SessionHub::new());
    let sinks = web::Data::new(member_sinks);
    (state, registry, hub, sinks, token.0.expose().to_string())
}

#[actix_web::test]
async fn socket_requires_auth() {
    let (state, registry, hub, sinks, _) = seed().await;
    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(registry)
            .app_data(hub)
            .app_data(sinks)
            .configure(jellyfin::configure),
    )
    .await;
    let req = test::TestRequest::get().uri("/socket").to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);
}

#[actix_web::test]
async fn socket_authed_without_upgrade_headers_is_bad_request() {
    // AuthUser passes, actix_ws::handle returns Err because the request
    // lacks `Connection: Upgrade` and `Upgrade: websocket`. Manifests as
    // 400 in the response.
    let (state, registry, hub, sinks, token) = seed().await;
    let app = test::init_service(
        App::new()
            .app_data(state)
            .app_data(registry)
            .app_data(hub)
            .app_data(sinks)
            .configure(jellyfin::configure),
    )
    .await;
    let req = test::TestRequest::get()
        .uri("/socket")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        matches!(resp.status().as_u16(), 400 | 426),
        "expected 400 Bad Request or 426 Upgrade Required, got {}",
        resp.status()
    );
}

/// jellyfin-web 12 opens `/socket?ApiKey=<token>` with no `deviceId`. The
/// socket must still register under the device the token was issued to, or
/// HTTP SyncPlay commands cannot find it ("no /socket registered").
#[actix_web::test]
async fn socket_without_device_id_registers_under_the_tokens_device() {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("p")).unwrap();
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
    let token = stores.issue(uid, "web-device-1").await.unwrap();
    let token = token.0.expose().to_string();

    let state = web::Data::new(AppState::new(stores, "t".into()));
    let member_sinks = MemberSinks::new();
    let registry = web::Data::new(GroupRegistry::spawn(std::sync::Arc::new(
        LocalDelivery::new(member_sinks.clone()),
    )));
    let hub = web::Data::new(SessionHub::new());
    let sinks = web::Data::new(member_sinks);
    let hub_probe = hub.clone();
    let server = actix_test::start(move || {
        App::new()
            .app_data(state.clone())
            .app_data(registry.clone())
            .app_data(hub.clone())
            .app_data(sinks.clone())
            .configure(jellyfin::configure)
    });

    let sync_key = format!("{}:web-device-1", uid.0.simple());
    let (_resp, _ws) = awc::Client::new()
        .ws(server
            .url(&format!("/socket?ApiKey={token}"))
            .replacen("http", "ws", 1))
        .connect()
        .await
        .expect("authenticated upgrade");
    let mut registered = false;
    for _ in 0..50 {
        if hub_probe.resolve(&sync_key).is_some() {
            registered = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(registered, "socket never registered under {sync_key}");

    let unauth = awc::Client::new()
        .ws(server.url("/socket").replacen("http", "ws", 1))
        .connect()
        .await;
    assert!(
        unauth.is_err(),
        "an unauthenticated upgrade must be refused"
    );
}

/// Both sync sockets take small JSON messages, so one unfragmented frame over
/// 64 KiB is refused, not only fragments adding up past it. actix-ws allows a
/// 1 MiB frame by default.
#[actix_web::test]
async fn a_frame_over_64_kib_is_refused_on_both_sync_sockets() {
    use futures_util::{SinkExt as _, StreamExt as _};
    const CAP: usize = 64 * 1024;

    let (state, registry, hub, sinks, token) = seed().await;
    let resolver = web::Data::new(pharos_server::sync_resolver::build(
        state.clone().into_inner(),
    ));
    let server = actix_test::start(move || {
        App::new()
            .app_data(state.clone())
            .app_data(registry.clone())
            .app_data(hub.clone())
            .app_data(sinks.clone())
            .app_data(resolver.clone())
            .configure(jellyfin::configure)
            .configure(pharos_sync::ws::register)
    });
    let url = |path: &str| server.url(path).replacen("http", "ws", 1);
    let wait = std::time::Duration::from_secs(5);

    let (_resp, mut jellyfin_ws) = awc::Client::new()
        .ws(url(&format!("/socket?ApiKey={token}")))
        .connect()
        .await
        .expect("upgrade");
    // At the cap the frame is read and ignored: the ping behind it is answered.
    jellyfin_ws
        .send(awc::ws::Message::Binary(vec![0u8; CAP].into()))
        .await
        .unwrap();
    jellyfin_ws
        .send(awc::ws::Message::Ping("after".into()))
        .await
        .unwrap();
    tokio::time::timeout(wait, async {
        loop {
            let frame = jellyfin_ws.next().await.expect("still open").unwrap();
            if matches!(frame, awc::ws::Frame::Pong(_)) {
                break;
            }
        }
    })
    .await
    .expect("a frame at the cap keeps the socket open");
    jellyfin_ws
        .send(awc::ws::Message::Binary(vec![0u8; CAP + 1].into()))
        .await
        .unwrap();
    tokio::time::timeout(wait, async {
        while let Some(Ok(frame)) = jellyfin_ws.next().await {
            if matches!(frame, awc::ws::Frame::Close(_)) {
                break;
            }
        }
    })
    .await
    .expect("an oversized frame ends the /socket connection");

    let (_resp, mut native_ws) = awc::Client::new()
        .ws(url("/sync/v1/ws"))
        .connect()
        .await
        .expect("upgrade");
    native_ws
        .send(awc::ws::Message::Text("x".repeat(CAP + 1).into()))
        .await
        .unwrap();
    let frame = tokio::time::timeout(wait, native_ws.next())
        .await
        .expect("an answer")
        .expect("a frame")
        .unwrap();
    let awc::ws::Frame::Text(reply) = frame else {
        panic!("expected the error message, got {frame:?}");
    };
    // The read failed on size. A frame that got through would be refused as
    // an unparseable Hello instead.
    let reply = String::from_utf8_lossy(&reply);
    assert!(reply.contains("size limit"), "{reply}");
}
