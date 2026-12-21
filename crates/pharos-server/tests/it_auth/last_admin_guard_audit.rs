//! "Don't brick the dashboard" guards on admin admin-related ops:
//!
//! 1. Cannot delete the last admin (delete_user already enforced
//!    self-delete refusal; this test pins the broader rule).
//! 2. Cannot demote the last admin via set_user_policy.
//!
//! These guards exist so a freshly-deployed pharos with one admin
//! cannot lock its owner out by a single mis-click.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use actix_web::{test, web, App};
use pharos_core::{SecretString, TokenStore, UserId, UserPolicy, UserRecord, UserStore};
use pharos_server::{
    api::jellyfin,
    auth::BuiltinAuth,
    middleware::LowercasePath,
    state::{AppState, Stores},
};

async fn seed_single_admin() -> (web::Data<AppState>, UserId, String) {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("p")).unwrap();
    let admin = UserId::new();
    stores
        .create(UserRecord {
            id: admin,
            name: "admin".into(),
            password_hash: hash,
            policy: UserPolicy {
                admin: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let token = stores
        .issue(admin, "d")
        .await
        .unwrap()
        .0
        .expose()
        .to_string();
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    (state, admin, token)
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
async fn last_admin_cannot_demote_self() {
    let (state, admin_id, token) = seed_single_admin().await;
    let app = test::init_service(build_app(state.clone())).await;
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&format!("/Users/{}/Policy", admin_id.0.simple()))
            .insert_header(("X-Emby-Token", token.as_str()))
            .insert_header(("content-type", "application/json"))
            .set_payload(r#"{"IsAdministrator":false}"#)
            .to_request(),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 400);
    // Still admin afterwards.
    let r = state.stores.get(admin_id).await.unwrap();
    assert!(r.policy.admin, "admin must remain admin");
}

#[actix_web::test]
async fn last_admin_self_delete_blocked() {
    let (state, admin_id, token) = seed_single_admin().await;
    let app = test::init_service(build_app(state.clone())).await;
    let resp = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri(&format!("/Users/{}", admin_id.0.simple()))
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 400);
}

#[actix_web::test]
async fn admin_can_demote_self_when_another_admin_exists() {
    let (state, admin_id, token) = seed_single_admin().await;
    // Create a second admin.
    let auth = BuiltinAuth::new(state.stores.clone());
    let hash = auth.hash_password(&SecretString::new("p")).unwrap();
    state
        .stores
        .create(UserRecord {
            id: UserId::new(),
            name: "second".into(),
            password_hash: hash,
            policy: UserPolicy {
                admin: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();

    let app = test::init_service(build_app(state.clone())).await;
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri(&format!("/Users/{}/Policy", admin_id.0.simple()))
            .insert_header(("X-Emby-Token", token.as_str()))
            .insert_header(("content-type", "application/json"))
            .set_payload(r#"{"IsAdministrator":false}"#)
            .to_request(),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 204);
    let r = state.stores.get(admin_id).await.unwrap();
    assert!(!r.policy.admin, "self-demotion succeeds when peers remain");
}

/// Create another admin account; its token.
async fn add_admin(state: &web::Data<AppState>, name: &str, disabled: bool) -> (UserId, String) {
    let auth = BuiltinAuth::new(state.stores.clone());
    let hash = auth.hash_password(&SecretString::new("p")).unwrap();
    let id = UserId::new();
    state
        .stores
        .create(UserRecord {
            id,
            name: name.into(),
            password_hash: hash,
            policy: UserPolicy {
                admin: true,
                is_disabled: disabled,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let token = state
        .stores
        .issue(id, name)
        .await
        .unwrap()
        .0
        .expose()
        .to_string();
    (id, token)
}

fn policy_req(method: &str, id: UserId, token: &str, body: &str) -> test::TestRequest {
    let req = match method {
        "PATCH" => test::TestRequest::patch(),
        _ => test::TestRequest::post(),
    };
    req.uri(&format!("/Users/{}/Policy", id.0.simple()))
        .insert_header(("X-Emby-Token", token))
        .insert_header(("content-type", "application/json"))
        .set_payload(body.to_string())
}

/// V1603 (B1590 review): a disabled admin cannot sign in, so it does not
/// keep the dashboard reachable: the last enabled admin can neither demote
/// nor disable themselves, by POST or PATCH, while the only other admin is
/// disabled. Disarm check: counting disabled admins answers 204 here.
#[actix_web::test]
async fn a_disabled_admin_does_not_count_as_another_admin() {
    let (state, admin_id, token) = seed_single_admin().await;
    add_admin(&state, "dormant", true).await;
    let app = test::init_service(build_app(state.clone())).await;
    for (method, body) in [
        ("POST", r#"{"IsAdministrator":false}"#),
        ("PATCH", r#"{"IsAdministrator":false}"#),
        ("POST", r#"{"IsAdministrator":true,"IsDisabled":true}"#),
        ("PATCH", r#"{"IsDisabled":true}"#),
    ] {
        let resp = test::call_service(
            &app,
            policy_req(method, admin_id, &token, body).to_request(),
        )
        .await;
        assert_eq!(resp.status().as_u16(), 400, "{method} {body}");
        let p = state.stores.get(admin_id).await.unwrap().policy;
        assert!(
            p.is_enabled_admin(),
            "{method} {body} removed the last enabled admin"
        );
    }
}

/// V1603 (B1590 review): the last-admin check runs inside the store's
/// transaction, so two admins demoting themselves, or each other, at the
/// same moment cannot both pass it and leave no admin; one of the pair is
/// refused (400, or 403 once the other has demoted its caller). Raced over POST, PATCH and DELETE. Disarm check: the old guard
/// (list the users, then write) lets both through in the first round.
#[actix_web::test]
async fn concurrent_demotions_never_leave_no_admin() {
    let (state, a, a_token) = seed_single_admin().await;
    let (b, b_token) = add_admin(&state, "second", false).await;
    let app = test::init_service(build_app(state.clone())).await;
    let demote = r#"{"IsAdministrator":false}"#;
    for round in 0..12 {
        for id in [a, b] {
            let mut p = state.stores.get(id).await.unwrap().policy;
            p.admin = true;
            state.stores.set_policy(id, p).await.unwrap();
        }
        // Self, self; then each other; then a PATCH racing a POST.
        let (ma, mb, ta, tb) = match round % 3 {
            0 => ("PATCH", "PATCH", a, b),
            1 => ("PATCH", "POST", b, a),
            _ => ("POST", "PATCH", a, b),
        };
        let (ra, rb) = tokio::join!(
            test::call_service(&app, policy_req(ma, ta, &a_token, demote).to_request()),
            test::call_service(&app, policy_req(mb, tb, &b_token, demote).to_request()),
        );
        let ok = [ra.status().as_u16(), rb.status().as_u16()];
        let admins = state
            .stores
            .list()
            .await
            .unwrap()
            .iter()
            .filter(|u| u.policy.is_enabled_admin())
            .count();
        assert_eq!(
            admins, 1,
            "round {round}: statuses {ok:?} left {admins} admins"
        );
        // The loser is refused by the guard (400), or, when the winner
        // demoted it first, by the admin check (403).
        assert!(
            ok.contains(&204) && (ok.contains(&400) || ok.contains(&403)),
            "round {round}: {ok:?}"
        );
    }
}

/// V1603 (B1590 review): two admins deleting each other at once leave one.
/// Disarm check: a plain `delete` (no census) removes both.
#[actix_web::test]
async fn admins_deleting_each_other_leave_one() {
    let (state, a, a_token) = seed_single_admin().await;
    let (b, b_token) = add_admin(&state, "second", false).await;
    let app = test::init_service(build_app(state.clone())).await;
    let del = |id: UserId, token: &str| {
        test::TestRequest::delete()
            .uri(&format!("/Users/{}", id.0.simple()))
            .insert_header(("X-Emby-Token", token))
            .to_request()
    };
    let (ra, rb) = tokio::join!(
        test::call_service(&app, del(b, &a_token)),
        test::call_service(&app, del(a, &b_token)),
    );
    let ok = [ra.status().as_u16(), rb.status().as_u16()];
    let admins = state
        .stores
        .list()
        .await
        .unwrap()
        .iter()
        .filter(|u| u.policy.is_enabled_admin())
        .count();
    assert_eq!(admins, 1, "statuses {ok:?} left {admins} admins");
}
