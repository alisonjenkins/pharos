//! Spec 051 FR-902 / ADR-0173: guest passes for watching together.
//!
//! A member mints a pass over `Membership.mintGuestPass`; the guest page
//! redeems the link's fragment at `POST /pharos/guest/redeem` for a
//! Guest-scoped token, resumes a native session with it and joins its one
//! group. Most tests run the app in-thread (so the metric recorder and the
//! log capture see every event); the two that watch a guest's socket close
//! serve the same state over a real `TestServer`.
//!
//! Disarm checks (each run once, each went red):
//! - with `check_queued_item` answering `Ok(())` for any item,
//!   `an_item_outside_the_queue_is_refused_on_every_route` fails on
//!   PlaybackInfo for the unqueued item;
//! - with `end_group_if_gone` answering 0 without looking,
//!   `the_end_of_the_group_ends_the_guest_and_closes_its_socket` times out.

use std::cell::RefCell;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use actix_web::{http::StatusCode, test, web, App};
use metrics_util::debugging::DebuggingRecorder;
use pharos_api::pharos_capnp::{bootstrap, session};
use pharos_api::Connection;
use pharos_client::api::ItemRef;
use pharos_client::group::{GroupUpdate, MintedGuestPass, NativeGroup, NativeMembership};
use pharos_client::guest::{GuestLink, REDEEM_PATH};
use pharos_client::{CallInfo, ClientError};
use pharos_core::{
    GuestPassId, GuestPassRecord, GuestPassStore as _, TagStore as _, User, UserId, UserPolicy,
    UserRecord, UserStore as _,
};
use pharos_jellyfin_api::dto::wire_item_id;
use pharos_server::api::pharos::rpc;
use pharos_server::config::NativeApiConfig;
use pharos_server::group_ops::SyncDeps;
use pharos_server::services::guest_pass::{self, MintRefusal, Outcome};
use pharos_server::state::AppState;
use pharos_sync::{GroupRegistry, LocalDelivery, MemberSinks, SessionHub};
use tokio::sync::mpsc;

use crate::bootstrap::LOCAL;
use crate::common::{seed_rich, Fixture};
use crate::playback::{seed_playable, MOVIE};

/// The guest page's origin, the one `allowed_origins` lists.
pub(crate) const ORIGIN: &str = "https://watch.example";

pub(crate) struct Rig {
    pub(crate) fx: Fixture,
    pub(crate) deps: SyncDeps,
    /// Keeps each in-thread connection's bootstrap alive.
    keep: RefCell<Vec<bootstrap::Client>>,
}

/// The rich fixture ("ali" admin, "guest" a plain user) with `MOVIE` in
/// libA, SyncPlay running and the guest pass sweeper started.
pub(crate) async fn rig() -> Rig {
    let fx = seed_rich().await;
    seed_playable(&fx).await;
    let sinks = MemberSinks::new();
    let deps = SyncDeps {
        hub: SessionHub::new(),
        registry: GroupRegistry::spawn(Arc::new(LocalDelivery::new(sinks.clone()))),
        sinks,
        socket_loss_grace: Duration::from_millis(300),
    };
    fx.state.sync.install(deps.clone());
    guest_pass::spawn_sweeper(fx.state.clone());
    Rig {
        fx,
        deps,
        keep: RefCell::default(),
    }
}

fn native_cfg() -> NativeApiConfig {
    NativeApiConfig {
        enabled: true,
        revalidate_secs: NonZeroU32::MIN,
        allowed_origins: vec![ORIGIN.into()],
        ..NativeApiConfig::default()
    }
}

/// The production route table (`router::configure_app`) with the native API
/// on and the SyncPlay app data `main` registers, behind the middleware the
/// tests' `build_app` uses.
pub(crate) fn app(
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
    let deps = state.sync.get().expect("syncplay installed").clone();
    let resolver: pharos_sync::ws::TokenResolverData =
        pharos_server::sync_resolver::build(state.clone().into_inner());
    App::new()
        .app_data(state)
        .app_data(web::Data::new(deps.registry.clone()))
        .app_data(web::Data::new(deps.hub.clone()))
        .app_data(web::Data::new(deps.sinks.clone()))
        .app_data(web::Data::new(resolver))
        .wrap(actix_web::middleware::from_fn(
            pharos_server::middleware::sign_image_tags,
        ))
        .wrap(pharos_server::middleware::nosniff())
        .wrap(pharos_server::middleware::CookieBackfill)
        .wrap(pharos_server::middleware::LowercasePath)
        .configure(pharos_server::router::configure_app(
            None,
            native_cfg(),
            rpc::limits::ConnectionLimits::default(),
        ))
}

impl Rig {
    /// An in-thread native session resumed with `token`.
    pub(crate) async fn session(&self, token: &str) -> session::Client {
        let ctx =
            rpc::ConnectionCtx::admit(None, LOCAL, &rpc::limits::ConnectionLimits::default(), 16)
                .unwrap();
        let conn = Rc::new(Connection::new());
        let client = rpc::bootstrap_client(self.fx.state.clone(), ctx, &conn);
        let session = crate::revocation::signed_in(&client, token).await;
        self.keep.borrow_mut().push(client);
        session
    }

    pub(crate) async fn user(&self, id: UserId) -> User {
        self.fx.state.stores.get(id).await.unwrap().into_user()
    }

    pub(crate) async fn only_group(&self) -> String {
        let groups = self.deps.registry.list().await.unwrap();
        assert_eq!(groups.len(), 1, "exactly one group");
        groups[0].group_id.to_string()
    }

    async fn set_policy(&self, id: UserId, policy: UserPolicy) {
        self.fx.state.stores.set_policy(id, policy).await.unwrap();
    }
}

pub(crate) fn call(device: &str) -> CallInfo {
    CallInfo {
        device: device.into(),
        ..CallInfo::default()
    }
}

/// Every update a member was pushed, kept so a wait for one kind does not
/// lose the others.
pub(crate) struct Updates {
    rx: mpsc::UnboundedReceiver<GroupUpdate>,
    log: Vec<GroupUpdate>,
}

pub(crate) fn collector() -> (impl Fn(GroupUpdate) + 'static, Updates) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        move |u| {
            let _ = tx.send(u);
        },
        Updates { rx, log: vec![] },
    )
}

/// The first update `want` accepts, seen already or arriving within 3 s.
pub(crate) async fn until<T>(seen: &mut Updates, want: impl Fn(&GroupUpdate) -> Option<T>) -> T {
    if let Some(t) = seen.log.iter().find_map(&want) {
        return t;
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let update = seen.rx.recv().await.expect("sink open");
            let found = want(&update);
            seen.log.push(update);
            if let Some(t) = found {
                return t;
            }
        }
    })
    .await
    .expect("the wanted update within 3 s")
}

/// A group on `MOVIE` that `token`'s user started; its membership, updates
/// and id.
pub(crate) async fn hosted(rig: &Rig, token: &str) -> (NativeMembership, Updates, String) {
    let session = rig.session(token).await;
    let (on_update, seen) = collector();
    let member = NativeGroup::new(&session)
        .create(&call("dev-host"), ItemRef::Real(MOVIE), 5_000, on_update)
        .await
        .unwrap();
    let gid = rig.only_group().await;
    (member, seen, gid)
}

/// Mints a pass named `name` on `member` and reads its link.
pub(crate) async fn mint(
    member: &NativeMembership,
    name: &str,
) -> Result<(GuestLink, MintedGuestPass), ClientError> {
    let minted = member.mint_guest_pass(&call("dev-host"), name).await?;
    let fragment = minted
        .link
        .strip_prefix("/ui/guest#")
        .unwrap_or_else(|| panic!("a guest link: {}", minted.link));
    let link = GuestLink::parse(fragment).expect("a parseable fragment");
    assert_eq!(link.id, minted.pass.id);
    Ok((link, minted))
}

/// The kind and reason of a refused call.
pub(crate) fn refused<T: std::fmt::Debug>(r: Result<T, ClientError>) -> (&'static str, String) {
    match r {
        Err(ClientError::Api { kind, reason, .. }) => (kind, reason),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// What an HTTP call answered.
#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) retry_after: Option<String>,
    pub(crate) cache_control: Option<String>,
    pub(crate) body: String,
}

impl Reply {
    pub(crate) fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

/// Sends a `TestRequest` builder to `app`; an extractor's error counts as
/// its response.
macro_rules! send {
    ($app:expr, $req:expr) => {{
        match test::try_call_service(&$app, $req.to_request()).await {
            Ok(resp) => {
                let header = |n: &str| {
                    resp.headers()
                        .get(n)
                        .map(|v| v.to_str().unwrap().to_owned())
                };
                let retry_after = header("retry-after");
                let cache_control = header("cache-control");
                let status = resp.status();
                let body = test::read_body(resp).await;
                $crate::guest_pass::Reply {
                    status,
                    retry_after,
                    cache_control,
                    body: String::from_utf8_lossy(&body).into_owned(),
                }
            }
            Err(e) => $crate::guest_pass::Reply {
                status: e.as_response_error().status_code(),
                retry_after: None,
                cache_control: None,
                body: e.to_string(),
            },
        }
    }};
}
pub(crate) use send;

/// The guest page's redeem POST, from `ip`.
pub(crate) fn redeem_req(body: &str, ip: &str) -> test::TestRequest {
    test::TestRequest::post()
        .uri(REDEEM_PATH)
        .insert_header(("Origin", ORIGIN))
        .insert_header(("Content-Type", "application/json"))
        .peer_addr(format!("{ip}:40000").parse().unwrap())
        .set_payload(body.to_owned())
}

/// `method uri` with `token` as the Jellyfin client sends it.
pub(crate) fn with_token(method: &str, uri: &str, token: &str) -> test::TestRequest {
    test::TestRequest::default()
        .method(method.parse().unwrap())
        .uri(uri)
        .insert_header(("X-Emby-Token", token))
        .insert_header(("Content-Type", "application/json"))
        .set_payload("{}")
}

fn bogus_body(id: &str) -> String {
    format!(r#"{{"id":"{id}","secret":"{}"}}"#, "0".repeat(64))
}

fn redeemed_token(reply: &Reply) -> String {
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    reply.json()["token"].as_str().unwrap().to_owned()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// The guest's member: joined on a session resumed with its token.
async fn guest_joins(
    rig: &Rig,
    token: &str,
    gid: &str,
) -> (session::Client, NativeMembership, Updates) {
    let session = rig.session(token).await;
    let (on_update, seen) = collector();
    let member = NativeGroup::new(&session)
        .join(&call("guest-page"), gid, on_update)
        .await
        .unwrap();
    (session, member, seen)
}

/// Waits for the queue entry, then reports ready at 5 s, paused.
async fn ready(member: &NativeMembership, seen: &mut Updates) {
    let entry = until(seen, |u| match u {
        GroupUpdate::Item {
            playlist_item_id, ..
        } => Some(playlist_item_id.clone()),
        _ => None,
    })
    .await;
    member
        .ready(&call("dev"), 5_000, false, &entry)
        .await
        .unwrap();
}

/// US: mint → redeem → join → pause/unpause/seek. The guest shows as
/// "<name> (guest)", its commands reach the host named by its member id, and
/// its token plays the queued item.
#[actix_web::test]
async fn a_guest_redeems_joins_and_drives_play_pause_and_seek() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, mut host_seen, gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, minted) = mint(&host, "Sam").await.unwrap();
    assert_eq!(minted.pass.name, "Sam");
    assert_eq!(minted.pass.group_id, gid);
    assert_eq!(minted.pass.minted_by, "ali");
    assert!(!minted.pass.redeemed);

    let reply = send!(app, redeem_req(&link.redeem_body(), "10.0.0.2"));
    let token = redeemed_token(&reply);
    assert_eq!(reply.cache_control.as_deref(), Some("no-store"));
    let answer = reply.json();
    assert_eq!(answer["groupId"], gid.as_str());
    assert_eq!(answer["passId"], link.id.as_str());
    assert_eq!(answer["name"], "Sam (guest)");
    let expires = answer["expiresAtMs"].as_i64().unwrap() / 1000;
    let left = expires - now_secs();
    assert!(
        (8 * 3600 - 60..=8 * 3600).contains(&left),
        "eight hours: {left}"
    );

    let (session, guest, mut guest_seen) = guest_joins(&rig, &token, &gid).await;
    assert_eq!(
        crate::login::me_name(&session).await.as_deref(),
        Some("Sam (guest)")
    );
    let pass = GuestPassId::parse(&link.id).unwrap();
    let guest_id = guest_pass::guest_member_id(rig.fx.admin_id, pass);
    let joined = until(&mut host_seen, |u| match u {
        GroupUpdate::Member(m) if m.name == "Sam (guest)" => Some(m.id.clone()),
        _ => None,
    })
    .await;
    assert_eq!(joined, guest_id, "the listed member id is the guest's");
    let listed = host.guest_passes(&call("dev-host")).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].redeemed);
    assert_eq!(listed[0].member_id, guest_id);

    ready(&host, &mut host_seen).await;
    ready(&guest, &mut guest_seen).await;
    guest.unpause(&call("guest-page")).await.unwrap();
    until(&mut host_seen, |u| match u {
        GroupUpdate::Play { by: Some(by), .. } if *by == guest_id => Some(()),
        _ => None,
    })
    .await;
    guest.pause(&call("guest-page")).await.unwrap();
    until(&mut host_seen, |u| match u {
        GroupUpdate::Pause { by: Some(by), .. } if *by == guest_id => Some(()),
        _ => None,
    })
    .await;
    guest.seek(&call("guest-page"), 20_000).await.unwrap();
    let at = until(&mut host_seen, |u| match u {
        GroupUpdate::Seek {
            by: Some(by),
            position_ms,
            ..
        } if *by == guest_id => Some(*position_ms),
        _ => None,
    })
    .await;
    assert_eq!(at, 20_000);
    guest
        .buffering(&call("guest-page"), 20_000, true, "")
        .await
        .unwrap();

    // The queued item plays on the guest's token.
    let movie = wire_item_id(MOVIE);
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{movie}/PlaybackInfo"), &token)
    );
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = send!(app, with_token("GET", "/System/Info/Public", &token));
    assert_eq!(r.status, StatusCode::OK);
}

/// A native session resumed with `token` over an in-memory byte stream,
/// served on this thread (so this thread's metric recorder sees it).
async fn session_over_stream(rig: &Rig, token: &str) -> session::Client {
    use capnp_rpc::{rpc_twoparty_capnp::Side, twoparty, RpcSystem};
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

    let (server_end, client_end) = tokio::io::duplex(64 * 1024);
    let ctx = rpc::ConnectionCtx::admit(None, LOCAL, &rpc::limits::ConnectionLimits::default(), 16)
        .unwrap();
    let conn = Rc::new(Connection::new());
    let served = rpc::bootstrap_client(rig.fx.state.clone(), ctx, &conn);
    let (sr, sw) = tokio::io::split(server_end);
    actix_web::rt::spawn(rpc::serve(sr, sw, served));
    let (cr, cw) = tokio::io::split(client_end);
    let network = twoparty::VatNetwork::new(
        cr.compat(),
        cw.compat_write(),
        Side::Client,
        Default::default(),
    );
    let mut system = RpcSystem::new(Box::new(network), None);
    let client: bootstrap::Client = system.bootstrap(Side::Server);
    actix_web::rt::spawn(async move {
        let _ = system.await;
    });
    let session = crate::revocation::signed_in(&client, token).await;
    rig.keep.borrow_mut().push(client);
    session
}

/// What the guest page opens on its session (`guest_group`) asks for
/// nothing the Guest scope refuses: a page load that joins and plays adds no
/// `pharos_token_scope_refused_total{scope="guest"}`, so that counter stays a
/// signal of a guest reaching for something it may not have.
///
/// Disarm check (run once, went red with 5): `guest_group` building the whole
/// `NativeApi` and handing back its group, as the guest page first did.
#[actix_web::test]
async fn the_guest_page_session_makes_no_refused_call() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, mut host_seen, gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let refused_now = || {
        crate::telemetry::counter(
            &snapshotter,
            "pharos_token_scope_refused_total",
            &[("scope", "guest")],
        )
    };
    let before = refused_now();
    // Over a byte stream, as the browser's socket: a call is sent as it is
    // made, where an in-thread capability runs one only when awaited.
    let session = session_over_stream(&rig, &token).await;
    let (on_update, mut seen) = collector();
    let guest = pharos_client::guest::guest_group(&session)
        .join(&call("guest-page"), &gid, on_update)
        .await
        .unwrap();
    ready(&host, &mut host_seen).await;
    ready(&guest, &mut seen).await;
    guest.pause(&call("guest-page")).await.unwrap();
    // A round trip after the pipelined calls, so any refusal has landed.
    assert_eq!(
        crate::login::me_name(&session).await.as_deref(),
        Some("Sam (guest)")
    );
    assert_eq!(
        refused_now() - before,
        0,
        "the guest page asked for nothing refused"
    );
    drop(app);
}

/// T5: a guest may pause and seek but not change what the group plays, nor
/// mint, list or revoke passes, nor reach any other group.
#[actix_web::test]
async fn a_guest_may_not_change_the_queue_or_reach_another_group() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _host_seen, gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let (session, guest, _seen) = guest_joins(&rig, &token, &gid).await;
    let c = call("guest-page");
    let not_guest = ("notPermitted", String::new());
    let refusals = [
        refused(guest.set_item(&c, ItemRef::Real(MOVIE), 0, "").await),
        refused(guest.hold_next(&c, "").await),
        refused(
            guest
                .set_tracks(
                    &c,
                    pharos_client::group::TrackChoice::Unset,
                    pharos_client::group::TrackChoice::Off,
                    "",
                )
                .await,
        ),
        refused(guest.seen(&c, &[ItemRef::Real(MOVIE)]).await),
        refused(guest.mint_guest_pass(&c, "Another").await),
        refused(guest.guest_passes(&c).await),
        refused(guest.revoke_guest_pass(&c, &link.id).await),
    ];
    for (kind, _) in &refusals {
        assert_eq!(*kind, not_guest.0, "{refusals:?}");
    }
    let group = NativeGroup::new(&session);
    assert_eq!(refused(group.list(&c).await).0, "notPermitted");
    let (on_update, _) = collector();
    let created = group
        .create(&c, ItemRef::Real(MOVIE), 0, on_update)
        .await
        .map(|_| ());
    assert_eq!(refused(created).0, "notPermitted");
    // Another group, live: the guest is told it does not exist.
    let other = rig.deps.registry.create().await.unwrap();
    let (on_update, _) = collector();
    let joined = group
        .join(&c, &other.group_id.to_string(), on_update)
        .await
        .map(|_| ());
    assert_eq!(refused(joined).0, "notFound");
    assert!(
        crate::telemetry::counter(
            &snapshotter,
            "pharos_token_scope_refused_total",
            &[("scope", "guest")]
        ) >= 9,
        "every refusal is counted"
    );
    // And the host's own session still may.
    let other_session = rig.session(&rig.fx.admin_token).await;
    assert!(NativeGroup::new(&other_session).list(&c).await.is_ok());
    drop(app);
}

/// A pass redeems once: the second answers 409 and issues nothing.
#[actix_web::test]
async fn a_second_redeem_is_refused_as_used() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let again = send!(app, redeem_req(&link.redeem_body(), "10.0.0.3"));
    assert_eq!(again.status, StatusCode::CONFLICT, "{again:?}");
    assert!(!again.body.contains("token"));
}

/// T2: five wrong secrets lock the pass; the right one then answers locked
/// too, and so does a later try.
#[actix_web::test]
async fn five_wrong_secrets_lock_the_pass() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    for i in 1..=4 {
        let r = send!(app, redeem_req(&bogus_body(&link.id), "10.0.0.2"));
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "attempt {i}: {r:?}");
    }
    let fifth = send!(app, redeem_req(&bogus_body(&link.id), "10.0.0.2"));
    assert_eq!(fifth.status, StatusCode::FORBIDDEN, "{fifth:?}");
    let right = send!(app, redeem_req(&link.redeem_body(), "10.0.0.3"));
    assert_eq!(right.status, StatusCode::FORBIDDEN, "{right:?}");
    assert!(right.body.contains("locked"), "{}", right.body);
    let row = rig
        .fx
        .state
        .stores
        .guest_pass(GuestPassId::parse(&link.id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(row.redeemed_at.is_none());
}

/// An unknown pass and a wrong secret answer alike (no existence oracle).
#[actix_web::test]
async fn an_unknown_pass_answers_as_a_wrong_secret() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let unknown = send!(
        app,
        redeem_req(&bogus_body(&GuestPassId::new().to_string()), "10.0.0.2")
    );
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let wrong = send!(app, redeem_req(&bogus_body(&link.id), "10.0.0.2"));
    assert_eq!((wrong.status, wrong.body), (unknown.status, unknown.body));
}

/// A pass past its 12-hour window answers 410.
#[actix_web::test]
async fn an_expired_pass_is_refused() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (_host, _seen, gid) = hosted(&rig, &rig.fx.admin_token).await;
    let secret = "ab".repeat(32);
    let id = GuestPassId::new();
    let now = now_secs();
    rig.fx
        .state
        .stores
        .insert_guest_pass(GuestPassRecord {
            id,
            group_id: gid,
            minter: rig.fx.admin_id,
            secret_hash: guest_pass::hash_secret(&secret),
            name: "Sam".into(),
            created_at: now - 13 * 3600,
            expires_at: now - 3600,
            redeemed_at: None,
            device_id: None,
            failed_attempts: 0,
            revoked_at: None,
            revoke_cause: None,
            root_token: "0".repeat(64),
        })
        .await
        .unwrap();
    let body = format!(r#"{{"id":"{id}","secret":"{secret}"}}"#);
    let r = send!(app, redeem_req(&body, "10.0.0.2"));
    assert_eq!(r.status, StatusCode::GONE, "{r:?}");
}

/// The mint limits: 3 live passes per member per group, 8 per group, 10
/// mints per user per hour. Over the wire a cap is `limit`.
#[actix_web::test]
async fn the_mint_limits_refuse_past_their_caps() {
    let rig = rig().await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    for name in ["a1", "a2", "a3"] {
        mint(&host, name).await.unwrap();
    }
    let (kind, _) = refused(mint(&host, "a4").await.map(|_| ()));
    assert_eq!(kind, "limit");

    // Per group: three minters, 3 + 3 + 2 = 8, then the ninth is refused.
    let group = rig.deps.registry.create().await.unwrap();
    let ali = rig.user(rig.fx.admin_id).await;
    let bob = rig.user(rig.fx.user_id).await;
    let carol_id = UserId::new();
    rig.fx
        .state
        .stores
        .create(UserRecord {
            id: carol_id,
            name: "carol".into(),
            password_hash: String::new().into(),
            policy: UserPolicy::default(),
        })
        .await
        .unwrap();
    let carol = rig.user(carol_id).await;
    let mut n = 0;
    for (who, count) in [(&ali, 3), (&bob, 3), (&carol, 2)] {
        for _ in 0..count {
            n += 1;
            guest_pass::mint(&rig.fx.state, who, &group, &format!("g{n}"))
                .await
                .unwrap();
        }
    }
    let ninth = guest_pass::mint(&rig.fx.state, &carol, &group, "g9").await;
    assert!(
        matches!(
            ninth,
            Err(MintRefusal::Limit {
                name: "guest_passes_per_group",
                held: 8,
                max: 8
            })
        ),
        "{ninth:?}"
    );

    // Hourly: ali has minted 3 + 3 = 6; four more in fresh groups, then
    // the eleventh is throttled for the rest of the hour.
    for i in 0..4 {
        let g = rig.deps.registry.create().await.unwrap();
        guest_pass::mint(&rig.fx.state, &ali, &g, &format!("h{i}"))
            .await
            .unwrap();
    }
    let g = rig.deps.registry.create().await.unwrap();
    let eleventh = guest_pass::mint(&rig.fx.state, &ali, &g, "h5").await;
    assert!(
        matches!(eleventh, Err(MintRefusal::Rate { retry_after_secs }) if retry_after_secs > 0 && retry_after_secs <= 3600),
        "{eleventh:?}"
    );
}

/// The redeem limits answer 429 with Retry-After: per address, per pass,
/// and the minter's own session cap.
#[actix_web::test]
async fn the_redeem_limits_answer_429_with_retry_after() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;

    // Per address: ten tries a minute.
    for _ in 0..guest_pass::REDEEMS_PER_IP {
        let r = send!(
            app,
            redeem_req(&bogus_body(&GuestPassId::new().to_string()), "10.0.0.9")
        );
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    let r = send!(
        app,
        redeem_req(&bogus_body(&GuestPassId::new().to_string()), "10.0.0.9")
    );
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{r:?}");
    let retry: u64 = r.retry_after.as_deref().unwrap().parse().unwrap();
    assert!((1..=60).contains(&retry), "{retry}");

    // Per pass: five tries a minute whatever the address; four wrong, the
    // redeem, and the sixth is throttled before it is told "used".
    let (link, _) = mint(&host, "Sam").await.unwrap();
    for i in 0..4 {
        let r = send!(
            app,
            redeem_req(&bogus_body(&link.id), &format!("10.0.1.{i}"))
        );
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.1.8")));
    let r = send!(app, redeem_req(&link.redeem_body(), "10.0.1.9"));
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{r:?}");
    assert!(r.retry_after.is_some());

    // The minter's session cap: ali may hold one session and holds it.
    rig.set_policy(
        rig.fx.admin_id,
        UserPolicy {
            admin: true,
            max_active_sessions: 1,
            ..UserPolicy::default()
        },
    )
    .await;
    let (link, _) = mint(&host, "Kim").await.unwrap();
    let r = send!(app, redeem_req(&link.redeem_body(), "10.0.2.1"));
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{r:?}");
    assert!(r.retry_after.is_some());
}

/// Names: 1-32 printable characters, never a member's name.
#[actix_web::test]
async fn a_bad_or_taken_name_is_refused() {
    let rig = rig().await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    for name in ["", "   ", &"x".repeat(33), "a\u{202e}b", "tab\there", "ALI"] {
        let (kind, _) = refused(mint(&host, name).await.map(|_| ()));
        assert_eq!(kind, "invalid", "{name:?}");
    }
    mint(&host, &"x".repeat(32)).await.unwrap();
}

/// T4: the guest's token reaches only items in its group's queue: another
/// item is refused on PlaybackInfo, its stream and its image.
#[actix_web::test]
async fn an_item_outside_the_queue_is_refused_on_every_route() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let queued = wire_item_id(MOVIE);
    let other = wire_item_id(rig.fx.rich_item_id);
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{queued}/PlaybackInfo"), &token)
    );
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    for (method, uri) in [
        ("POST", format!("/Items/{other}/PlaybackInfo")),
        ("GET", format!("/Items/{other}/PlaybackInfo")),
        ("GET", format!("/Videos/{other}/stream?static=true")),
        ("GET", format!("/Videos/{other}/master.m3u8")),
        ("GET", format!("/Audio/{other}/universal")),
        ("GET", format!("/Items/{other}/Images/Primary")),
    ] {
        let r = send!(app, with_token(method, &uri, &token));
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {uri}: {r:?}");
        assert!(
            r.body.contains("guest token may not call"),
            "{method} {uri}: {}",
            r.body
        );
    }
}

/// T4, T5: a guest's playback capability (the PlaySessionId PlaybackInfo
/// handed it, presented as `?tag=` with no token) streams only while the
/// item is the one its group is playing; once the host moves the group on,
/// the same capability is refused, and the new item's art is the guest's.
#[actix_web::test]
async fn a_guest_capability_ends_when_its_item_stops_playing() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let movie = wire_item_id(MOVIE);
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{movie}/PlaybackInfo"), &token)
    );
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let psid = r.json()["PlaySessionId"].as_str().unwrap().to_owned();
    let tagged =
        || test::TestRequest::get().uri(&format!("/Videos/{movie}/stream?static=true&tag={psid}"));
    let r = send!(app, tagged());
    assert_ne!(r.status, StatusCode::FORBIDDEN, "playing: {r:?}");
    assert_ne!(r.status, StatusCode::UNAUTHORIZED, "playing: {r:?}");

    host.set_item(&call("dev-host"), ItemRef::Real(rig.fx.rich_item_id), 0, "")
        .await
        .unwrap();
    let r = send!(app, tagged());
    assert_eq!(r.status, StatusCode::FORBIDDEN, "moved on: {r:?}");
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{movie}/PlaybackInfo"), &token)
    );
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "negotiating it again: {r:?}"
    );
    let now = wire_item_id(rig.fx.rich_item_id);
    let r = send!(
        app,
        with_token("GET", &format!("/Items/{now}/Images/Primary"), &token)
    );
    assert_ne!(
        r.status,
        StatusCode::FORBIDDEN,
        "the playing item's art: {r:?}"
    );
}

/// A guest session refuses every session method it does not serve with the
/// guest denial, the playlists getter and both sign-out calls included.
#[actix_web::test]
async fn a_guest_session_refuses_playlists_and_sign_out() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let (session, _guest, _seen) = guest_joins(&rig, &token, &gid).await;
    use pharos_api::pharos_capnp::{playlists_result, signed_out_result};
    let lists = session.playlists_request().send().pipeline.get_playlists();
    let reply = lists
        .list_request()
        .send()
        .promise
        .await
        .expect("the playlists getter answers a refused capability, not unimplemented");
    let result = reply.get().unwrap().get_result().unwrap();
    assert!(
        matches!(result.which().unwrap(), playlists_result::Which::Error(_)),
        "playlists refused"
    );
    let reply = session
        .sign_out_other_devices_request()
        .send()
        .promise
        .await
        .expect("answered, not unimplemented");
    let result = reply.get().unwrap().get_result().unwrap();
    assert!(
        matches!(result.which().unwrap(), signed_out_result::Which::Error(_)),
        "sign-out refused"
    );
    drop(app);
}

/// T6: everything the guest sees is checked against its minter. A queue
/// move the minter could not see is refused even after the minter left, and
/// once the minter's policy hides the queued item the guest is refused it.
#[actix_web::test]
async fn the_guest_sees_only_what_its_minter_may() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    // bob (the fixture's "guest" user) may not see the tagged rich item.
    rig.set_policy(
        rig.fx.user_id,
        UserPolicy {
            blocked_tags: vec!["award-winner".into()],
            ..UserPolicy::default()
        },
    )
    .await;
    let (host, _host_seen, gid) = hosted(&rig, &rig.fx.admin_token).await;
    // bob joins and mints, then leaves.
    let bob_session = rig.session(&rig.fx.user_token).await;
    let (on_update, _bob_seen) = collector();
    let bob = NativeGroup::new(&bob_session)
        .join(&call("dev-bob"), &gid, on_update)
        .await
        .unwrap();
    let (link, _) = mint(&bob, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let (_session, _guest, _guest_seen) = guest_joins(&rig, &token, &gid).await;
    bob.leave(&call("dev-bob")).await.unwrap();

    // The admin host may see the rich item; the guest (bob's eyes) may not.
    let moved = host
        .set_item(&call("dev-host"), ItemRef::Real(rig.fx.rich_item_id), 0, "")
        .await;
    let (kind, reason) = refused(moved);
    assert_eq!(kind, "notPermitted", "{reason}");

    // The queued film gains a tag bob blocks: it is hidden from the guest
    // too, exactly as from bob.
    rig.fx
        .state
        .stores
        .link_item_tags(MOVIE, &["late-show".to_string()])
        .await
        .unwrap();
    rig.set_policy(
        rig.fx.user_id,
        UserPolicy {
            blocked_tags: vec!["award-winner".into(), "late-show".into()],
            ..UserPolicy::default()
        },
    )
    .await;
    let queued = wire_item_id(MOVIE);
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{queued}/PlaybackInfo"), &token)
    );
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{r:?}");
    let as_bob = send!(
        app,
        with_token(
            "POST",
            &format!("/Items/{queued}/PlaybackInfo"),
            &rig.fx.user_token
        )
    );
    assert_eq!(as_bob.status, r.status, "the guest sees with bob's eyes");
}

/// `[together] guest_passes = false`: no mint, no redeem, and a guest
/// already in stops working.
#[actix_web::test]
async fn the_switch_off_refuses_mint_redeem_and_live_guests() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let (unused, _) = mint(&host, "Kim").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    rig.fx.state.guest_passes.set_enabled(false);

    let (kind, reason) = refused(mint(&host, "Lee").await.map(|_| ()));
    assert_eq!(
        (kind, reason.contains("switched off")),
        ("notPermitted", true),
        "{reason}"
    );
    let (kind, _) = refused(host.guest_passes(&call("dev-host")).await);
    assert_eq!(kind, "notPermitted");
    let r = send!(app, redeem_req(&unused.redeem_body(), "10.0.0.3"));
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{r:?}");
    let queued = wire_item_id(MOVIE);
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{queued}/PlaybackInfo"), &token)
    );
    assert!(
        matches!(r.status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "{r:?}"
    );

    rig.fx.state.guest_passes.set_enabled(true);
    let r = send!(app, redeem_req(&unused.redeem_body(), "10.0.0.3"));
    assert_eq!(r.status, StatusCode::OK, "back on: {r:?}");
}

/// The redeem is browser-only: no Origin, or one not allowed, is refused
/// before the pass is looked at.
#[actix_web::test]
async fn a_redeem_without_an_allowed_origin_is_refused() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let no_origin = test::TestRequest::post()
        .uri(REDEEM_PATH)
        .insert_header(("Content-Type", "application/json"))
        .set_payload(link.redeem_body());
    assert_eq!(send!(app, no_origin).status, StatusCode::FORBIDDEN);
    let elsewhere = redeem_req(&link.redeem_body(), "10.0.0.2")
        .insert_header(("Origin", "https://elsewhere.example"));
    assert_eq!(send!(app, elsewhere).status, StatusCode::FORBIDDEN);
    redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
}

/// ODD: each outcome is counted once per event under its label, one audit
/// line names each event, and neither the secret, the link nor the guest's
/// token is ever logged.
/// Disarm check: with `record` skipping the counter, the counts are 0.
#[actix_web::test]
async fn outcomes_are_counted_and_the_secret_is_never_logged() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let logs = crate::telemetry::Captured::default();
    let _logs = tracing::subscriber::set_default(crate::telemetry::subscriber(&logs));

    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, minted) = mint(&host, "Sam").await.unwrap();
    let (other, _) = mint(&host, "Kim").await.unwrap();
    let wrong = send!(app, redeem_req(&bogus_body(&link.id), "10.0.0.2"));
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let used = send!(app, redeem_req(&link.redeem_body(), "10.0.0.2"));
    assert_eq!(used.status, StatusCode::CONFLICT);
    host.revoke_guest_pass(&call("dev-host"), &other.id)
        .await
        .unwrap();
    let late = send!(app, redeem_req(&other.redeem_body(), "10.0.0.2"));
    assert_eq!(late.status, StatusCode::GONE);

    let count = |outcome: Outcome| {
        crate::telemetry::counter(
            &snapshotter,
            "pharos_guest_pass_total",
            &[("outcome", outcome.label())],
        )
    };
    assert_eq!(count(Outcome::Minted), 2);
    assert_eq!(count(Outcome::RefusedSecret), 1);
    assert_eq!(count(Outcome::Redeemed), 1);
    assert_eq!(count(Outcome::RefusedUsed), 1);
    assert_eq!(count(Outcome::Revoked), 1);
    assert_eq!(count(Outcome::RefusedExpired), 1);
    assert_eq!(count(Outcome::RefusedLocked), 0);
    let labels: std::collections::HashSet<_> = Outcome::ALL.iter().map(|o| o.label()).collect();
    assert_eq!(labels.len(), Outcome::ALL.len(), "labels are distinct");

    let logs = logs.text();
    let audit = logs
        .lines()
        .filter(|l| l.contains("guest pass event"))
        .count();
    assert_eq!(audit, 7, "one audit line per event:\n{logs}");
    let secret = minted.link.rsplit('.').next().unwrap();
    for (what, needle) in [
        ("secret", secret),
        ("other secret", other_secret(&other)),
        ("token", token.as_str()),
    ] {
        assert!(
            !logs.contains(needle),
            "the {what} reached the logs:\n{logs}"
        );
    }
    assert!(logs.contains(&link.id), "the pass id is logged");
}

/// The secret half of a parsed link, read back from its redeem body.
fn other_secret(link: &GuestLink) -> &'static str {
    let body = link.redeem_body();
    let secret = body
        .split("\"secret\":\"")
        .nth(1)
        .unwrap()
        .trim_end_matches("\"}")
        .to_owned();
    Box::leak(secret.into_boxed_str())
}

/// The same state served over a real socket, for the tests that watch a
/// guest's connection close.
fn serve(rig: &Rig) -> actix_test::TestServer {
    let state = rig.fx.state.clone();
    actix_test::start(move || app(state.clone()))
}

/// A guest whose connection is a real socket: its session, membership and
/// the close frame's description.
async fn guest_on_socket(
    server: &actix_test::TestServer,
    token: &str,
    gid: &str,
) -> (
    NativeMembership,
    tokio::sync::oneshot::Receiver<Option<String>>,
    Rc<bootstrap::Client>,
) {
    let (client, closed) = crate::revocation::connect(server).await;
    let session = crate::revocation::signed_in(&client, token).await;
    let (on_update, _seen) = collector();
    let member = NativeGroup::new(&session)
        .join(&call("guest-page"), gid, on_update)
        .await
        .unwrap();
    (member, closed, Rc::new(client))
}

async fn closes(closed: tokio::sync::oneshot::Receiver<Option<String>>) -> Option<String> {
    tokio::time::timeout(Duration::from_secs(5), closed)
        .await
        .expect("the guest's socket closes within 5 s")
        .unwrap_or(None)
}

/// A member's revoke ends the pass at once: the guest leaves the group, its
/// socket closes and its token stops working.
#[actix_web::test]
async fn a_member_revoke_ends_the_guest_and_closes_its_socket() {
    let rig = rig().await;
    let server = serve(&rig);
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, mut host_seen, gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let (_guest, closed, _client) = guest_on_socket(&server, &token, &gid).await;
    let guest_id =
        guest_pass::guest_member_id(rig.fx.admin_id, GuestPassId::parse(&link.id).unwrap());
    until(&mut host_seen, |u| match u {
        GroupUpdate::Member(m) if m.id == guest_id => Some(()),
        _ => None,
    })
    .await;

    host.revoke_guest_pass(&call("dev-host"), &link.id)
        .await
        .unwrap();
    closes(closed).await;
    until(&mut host_seen, |u| match u {
        GroupUpdate::Left(id) if *id == guest_id => Some(()),
        _ => None,
    })
    .await;
    let queued = wire_item_id(MOVIE);
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{queued}/PlaybackInfo"), &token)
    );
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{r:?}");
    // A second revoke finds nothing live.
    let (kind, _) = refused(host.revoke_guest_pass(&call("dev-host"), &link.id).await);
    assert_eq!(kind, "notFound");
}

/// When the group dissolves its passes end: the guest's socket closes and
/// its token stops working; an unredeemed pass can no longer be redeemed.
#[actix_web::test]
async fn the_end_of_the_group_ends_the_guest_and_closes_its_socket() {
    let rig = rig().await;
    let server = serve(&rig);
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _host_seen, gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let (unused, _) = mint(&host, "Kim").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let (guest, closed, _client) = guest_on_socket(&server, &token, &gid).await;

    // Everyone leaves; the group's last member gone ends it.
    guest.leave(&call("guest-page")).await.unwrap();
    host.leave(&call("dev-host")).await.unwrap();
    closes(closed).await;
    let queued = wire_item_id(MOVIE);
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{queued}/PlaybackInfo"), &token)
    );
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{r:?}");
    let r = send!(app, redeem_req(&unused.redeem_body(), "10.0.0.3"));
    assert_eq!(r.status, StatusCode::GONE, "{r:?}");
    let row = rig
        .fx
        .state
        .stores
        .guest_pass(GuestPassId::parse(&link.id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.revoke_cause.as_deref(), Some("group_ended"));
}

/// The minter deleted: the pass ends with them (the row cascades and the
/// token no longer resolves).
#[actix_web::test]
async fn the_minter_losing_access_ends_the_pass() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (_host, _seen, gid) = hosted(&rig, &rig.fx.admin_token).await;
    let bob_session = rig.session(&rig.fx.user_token).await;
    let (on_update, _bob_seen) = collector();
    let bob = NativeGroup::new(&bob_session)
        .join(&call("dev-bob"), &gid, on_update)
        .await
        .unwrap();
    let (link, _) = mint(&bob, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    rig.set_policy(
        rig.fx.user_id,
        UserPolicy {
            sync_play_access: "None".into(),
            ..UserPolicy::default()
        },
    )
    .await;
    let queued = wire_item_id(MOVIE);
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{queued}/PlaybackInfo"), &token)
    );
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{r:?}");
    let row = rig
        .fx
        .state
        .stores
        .guest_pass(GuestPassId::parse(&link.id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(row.revoked_at.is_some());

    // Deleting a minter takes its passes and tokens with it.
    rig.set_policy(rig.fx.user_id, UserPolicy::default()).await;
    let (link, _) = mint(&bob, "Kim").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.3")));
    rig.fx.state.stores.delete(rig.fx.user_id).await.unwrap();
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{queued}/PlaybackInfo"), &token)
    );
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{r:?}");
    assert!(rig
        .fx
        .state
        .stores
        .guest_pass(GuestPassId::parse(&link.id).unwrap())
        .await
        .unwrap()
        .is_none());
}

/// Manage lists every live pass and an admin revokes any of them; a plain
/// user and a guest are refused both.
#[actix_web::test]
async fn an_admin_lists_and_revokes_any_pass() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    for refused_token in [rig.fx.user_token.as_str(), token.as_str()] {
        let r = send!(
            app,
            with_token("GET", "/pharos/guest/passes", refused_token)
        );
        assert!(r.status.is_client_error(), "{r:?}");
        let r = send!(
            app,
            with_token(
                "DELETE",
                &format!("/pharos/guest/passes/{}", link.id),
                refused_token
            )
        );
        assert!(r.status.is_client_error(), "{r:?}");
    }
    let r = send!(
        app,
        with_token("GET", "/pharos/guest/passes", &rig.fx.admin_token)
    );
    assert_eq!(r.status, StatusCode::OK, "{r:?}");
    let listed = r.json();
    assert_eq!(listed[0]["id"], link.id.as_str());
    assert_eq!(listed[0]["redeemed"], true);
    assert!(!r.body.contains(&token));
    let r = send!(
        app,
        with_token(
            "DELETE",
            &format!("/pharos/guest/passes/{}", link.id),
            &rig.fx.admin_token
        )
    );
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{r:?}");
    let r = send!(
        app,
        with_token(
            "POST",
            &format!("/Items/{}/PlaybackInfo", wire_item_id(MOVIE)),
            &token
        )
    );
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{r:?}");
}

fn sqlite_of(stores: &pharos_server::state::Stores) -> &pharos_store_sqlx::sqlite::SqliteStore {
    #[cfg(feature = "postgres")]
    let sqlite = match stores {
        pharos_store_sqlx::any::AnyStore::Sqlite(s) => s,
        pharos_store_sqlx::any::AnyStore::Postgres(_) => panic!("the fixture is sqlite"),
    };
    #[cfg(not(feature = "postgres"))]
    let sqlite = stores;
    sqlite
}

async fn exec(rig: &Rig, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(sqlite_of(&rig.fx.state.stores).pool())
        .await
        .unwrap();
}

/// 5079662415 / 5079662408: a revoke the store cannot save is refused, not
/// reported done, and the pass stays live so a later revoke (or the
/// sweeper) ends it. The root token goes first: while it cannot be removed
/// the pass row is left unrevoked, so nothing shows a pass as ended whose
/// guest still holds a session.
///
/// Disarm check (run once each, went red): with `revoke_by_member` dropping
/// `try_end`'s error, the first revoke answered done; with `try_end` going
/// on past a failed root-token revoke (as `end` did), the revoke answered
/// done and marked the row while the guest's token still played.
#[actix_web::test]
async fn a_revoke_the_store_cannot_save_is_refused_and_can_be_retried() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let pass = GuestPassId::parse(&link.id).unwrap();
    let movie = wire_item_id(MOVIE);
    let plays = |app_status: StatusCode| app_status == StatusCode::OK;

    // The token store refuses: nothing is ended.
    exec(
        &rig,
        "CREATE TRIGGER test_no_token_delete BEFORE DELETE ON auth_tokens \
         BEGIN SELECT RAISE(ABORT, 'test: token store down'); END",
    )
    .await;
    let (kind, _) = refused(host.revoke_guest_pass(&call("dev-host"), &link.id).await);
    assert_eq!(kind, "unavailable");
    let row = rig.fx.state.stores.guest_pass(pass).await.unwrap().unwrap();
    assert_eq!(row.revoked_at, None, "the pass is not shown as ended");
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{movie}/PlaybackInfo"), &token)
    );
    assert!(plays(r.status), "still the guest's: {r:?}");
    exec(&rig, "DROP TRIGGER test_no_token_delete").await;

    // The pass store refuses after the token went: refused again, and the
    // retry ends it.
    exec(
        &rig,
        "CREATE TRIGGER test_no_pass_update BEFORE UPDATE ON guest_passes \
         BEGIN SELECT RAISE(ABORT, 'test: pass store down'); END",
    )
    .await;
    let (kind, _) = refused(host.revoke_guest_pass(&call("dev-host"), &link.id).await);
    assert_eq!(kind, "unavailable");
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{movie}/PlaybackInfo"), &token)
    );
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "the token went first: {r:?}"
    );
    exec(&rig, "DROP TRIGGER test_no_pass_update").await;

    host.revoke_guest_pass(&call("dev-host"), &link.id)
        .await
        .unwrap();
    let row = rig.fx.state.stores.guest_pass(pass).await.unwrap().unwrap();
    assert_eq!(row.revoke_cause.as_deref(), Some("revoked"));
}

/// 5080808520: a mint or redeem the store cannot decide is counted under
/// `refused_unavailable` once, with its audit line, like every refusal
/// (V1614).
///
/// Disarm check (run once, went red): with `mint` no longer recording its
/// unavailable refusals, the mint's count was 0.
#[actix_web::test]
async fn unavailable_mints_and_redeems_are_counted_once() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let unavailable = || {
        crate::telemetry::counter(
            &snapshotter,
            "pharos_guest_pass_total",
            &[("outcome", Outcome::RefusedUnavailable.label())],
        )
    };
    assert_eq!(unavailable(), 0);

    exec(
        &rig,
        "CREATE TRIGGER test_no_pass_insert BEFORE INSERT ON guest_passes \
         BEGIN SELECT RAISE(ABORT, 'test: pass store down'); END",
    )
    .await;
    let (kind, _) = refused(mint(&host, "Kim").await);
    assert_eq!(kind, "unavailable");
    assert_eq!(unavailable(), 1, "the mint is counted once");
    exec(&rig, "DROP TRIGGER test_no_pass_insert").await;

    exec(
        &rig,
        "CREATE TRIGGER test_no_token_insert BEFORE INSERT ON auth_tokens \
         BEGIN SELECT RAISE(ABORT, 'test: token store down'); END",
    )
    .await;
    let r = send!(app, redeem_req(&link.redeem_body(), "10.0.0.2"));
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{r:?}");
    assert_eq!(unavailable(), 2, "the redeem is counted once");
    exec(&rig, "DROP TRIGGER test_no_token_insert").await;
}

/// 5079662367: a member the group pruned is out of the roster while its
/// socket lingers, and may no longer mint, list or revoke the group's
/// passes.
///
/// Disarm check (run once, went red): with `pass_holder` checking only the
/// socket's registration, the pruned member minted.
#[actix_web::test]
async fn a_pruned_member_may_not_manage_guest_passes() {
    let rig = rig().await;
    let (host, mut host_seen, gid) = hosted(&rig, &rig.fx.admin_token).await;
    let session = rig.session(&rig.fx.user_token).await;
    let (on_update, _bob_seen) = collector();
    let bob = NativeGroup::new(&session)
        .join(&call("dev-bob"), &gid, on_update)
        .await
        .unwrap();
    let bob_id = until(&mut host_seen, |u| match u {
        GroupUpdate::Member(m) if m.name != "ali" => Some(m.id.clone()),
        _ => None,
    })
    .await;
    let (link, _) = mint(&bob, "Sam").await.unwrap();

    let group = rig
        .deps
        .registry
        .get(pharos_sync::GroupId(gid.parse().unwrap()))
        .await
        .unwrap()
        .unwrap();
    group
        .tx
        .send(pharos_sync::group::GroupMsg::RemoveMember {
            member_id: pharos_sync::MemberId(bob_id.parse().unwrap()),
        })
        .await
        .unwrap();
    until(&mut host_seen, |u| match u {
        GroupUpdate::Left(id) if *id == bob_id => Some(()),
        _ => None,
    })
    .await;

    let (kind, _) = refused(mint(&bob, "Kim").await);
    assert_eq!(kind, "notFound");
    let (kind, _) = refused(bob.guest_passes(&call("dev-bob")).await);
    assert_eq!(kind, "notFound");
    let (kind, _) = refused(bob.revoke_guest_pass(&call("dev-bob"), &link.id).await);
    assert_eq!(kind, "notFound");
    // The host still may.
    host.revoke_guest_pass(&call("dev-host"), &link.id)
        .await
        .unwrap();
}

/// 5079662381 / 5079662397: a handle that answers no snapshot while its
/// channel is open is a group another replica holds: a mint there is
/// refused as unavailable (retryable), not as a group that ended. A closed
/// handle is the group gone.
///
/// Disarm check (run once, went red): with `mint` treating every missing
/// snapshot as gone, the open handle read `GroupGone`.
#[actix_web::test]
async fn a_mint_on_a_group_held_elsewhere_is_unavailable_not_gone() {
    let rig = rig().await;
    let admin = rig.fx.state.stores.get(rig.fx.admin_id).await.unwrap();
    let minter = pharos_core::User {
        id: admin.id,
        name: admin.name,
        policy: admin.policy,
        has_password: true,
    };
    let (tx, mut rx) = mpsc::channel::<pharos_sync::group::GroupMsg>(4);
    let held = pharos_sync::group::GroupHandle {
        group_id: pharos_sync::GroupId::new(),
        tx,
        epoch_unix_ms: 0,
    };
    // Every snapshot request goes unanswered, as a remote handle's does.
    let answering = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let r = guest_pass::mint(&rig.fx.state, &minter, &held, "Sam").await;
    assert!(
        matches!(r, Err(MintRefusal::Unavailable(_))),
        "held elsewhere: {:?}",
        r.err()
    );
    answering.abort();
    let _ = answering.await;
    let r = guest_pass::mint(&rig.fx.state, &minter, &held, "Sam").await;
    assert!(
        matches!(r, Err(MintRefusal::GroupGone)),
        "closed: {:?}",
        r.err()
    );
}

/// 5079662360: a guest token on a route that would serve an anonymous
/// caller (a channel logo) is refused by its scope and counted, not served
/// as anonymous.
///
/// Disarm check (run once, went red): with `resolve_optional_bearer`
/// treating a guest token like any other restricted one, the logo route
/// answered as to an anonymous caller.
#[actix_web::test]
async fn a_guest_token_is_not_served_as_anonymous() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let r = send!(
        app,
        with_token("GET", "/LiveTv/Channels/abc/Images/Primary", &token)
    );
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{r:?}");
    assert!(r.body.contains("guest token may not call"), "{r:?}");
}

/// 5079662497: on the guest's own browser another account may be signed in
/// to the same site, its cookie riding every element request. A cookie
/// refused for the item does not shadow the playback capability the
/// guest's URL names; a token the request names itself still decides.
///
/// Disarm checks (run once each, went red): with `authorize_media` returning
/// the cookie's refusal as before, the tagged stream answered 404; with
/// `capability_over_cookie` answering `None`, the HLS playlist did.
#[actix_web::test]
async fn a_refused_ambient_cookie_does_not_shadow_the_guests_capability() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let token = redeemed_token(&send!(app, redeem_req(&link.redeem_body(), "10.0.0.2")));
    let movie = wire_item_id(MOVIE);
    let r = send!(
        app,
        with_token("POST", &format!("/Items/{movie}/PlaybackInfo"), &token)
    );
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let psid = r.json()["PlaySessionId"].as_str().unwrap().to_owned();
    // The other account sees no library at all.
    rig.fx
        .state
        .stores
        .set_policy(
            rig.fx.user_id,
            pharos_core::UserPolicy {
                enable_all_folders: false,
                enabled_folders: vec![],
                ..pharos_core::UserPolicy::default()
            },
        )
        .await
        .unwrap();
    let uri = format!("/Videos/{movie}/stream?static=true&tag={psid}");
    let with_cookie = test::TestRequest::get()
        .uri(&uri)
        .cookie(actix_web::cookie::Cookie::new(
            "pharos_media",
            rig.fx.user_token.clone(),
        ));
    // The fixture's file is not on disk: past the credential check, the
    // stream answers that, rather than the cookie's refusal.
    const PAST_AUTH: &str = "media source unreadable";
    let r = send!(app, with_cookie);
    assert!(
        r.body.contains(PAST_AUTH),
        "the capability serves it: {r:?}"
    );
    let named = test::TestRequest::get()
        .uri(&uri)
        .insert_header(("X-Emby-Token", rig.fx.user_token.clone()));
    let r = send!(app, named);
    assert!(
        !r.body.contains(PAST_AUTH) && !r.status.is_success(),
        "a named token is refused as named: {r:?}"
    );

    // The transcode routes too (review 2 of 5079662497): HLS checks the
    // item against the user the credential gave it, so a cookie for an
    // account that cannot see the item must not be that user.
    let hls = format!("/Videos/{movie}/master.m3u8?PlaySessionId={psid}");
    let named = send!(
        app,
        test::TestRequest::get()
            .uri(&hls)
            .insert_header(("X-Emby-Token", rig.fx.user_token.clone()))
    );
    assert_eq!(named.status, StatusCode::NOT_FOUND, "named: {named:?}");
    let with_cookie = send!(
        app,
        test::TestRequest::get()
            .uri(&hls)
            .cookie(actix_web::cookie::Cookie::new(
                "pharos_media",
                rig.fx.user_token.clone(),
            ))
    );
    assert!(
        !matches!(with_cookie.status.as_u16(), 401 | 403 | 404),
        "the capability serves the playlist: {with_cookie:?}"
    );
}
