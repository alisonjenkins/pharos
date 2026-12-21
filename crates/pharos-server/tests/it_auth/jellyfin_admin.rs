#![allow(clippy::unwrap_used, clippy::expect_used)]
//! /Users CRUD + /Library/Refresh + dashboard stubs (T46).

use actix_web::{test, web, App};
use pharos_core::{SecretString, TokenStore, UserId, UserPolicy, UserRecord, UserStore};
use pharos_server::{
    api::jellyfin,
    auth::BuiltinAuth,
    middleware::LowercasePath,
    state::{AppState, Stores},
};

async fn seed(admin_flag: bool) -> (web::Data<AppState>, String, UserId) {
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("p")).unwrap();
    let uid = UserId::new();
    stores
        .create(UserRecord {
            id: uid,
            name: "boss".into(),
            password_hash: hash,
            policy: UserPolicy {
                admin: admin_flag,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let token = stores.issue(uid, "test").await.unwrap();
    let state = web::Data::new(AppState::new(stores, "t".into()));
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
async fn list_users_admin_returns_users_array() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Users")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["Name"], "boss");
    assert_eq!(arr[0]["Policy"]["IsAdministrator"], true);
}

#[actix_web::test]
async fn list_users_non_admin_rejected_403() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Users")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn create_user_then_list_returns_new_user() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/Users/New")
        .insert_header(("X-Emby-Token", token.as_str()))
        .set_json(serde_json::json!({"Name":"alice","Password":"p"}))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Name"], "alice");

    let req = test::TestRequest::get()
        .uri("/Users")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 2);
}

#[actix_web::test]
async fn create_duplicate_user_409() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/Users/New")
        .insert_header(("X-Emby-Token", token.as_str()))
        .set_json(serde_json::json!({"Name":"boss","Password":"p"}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
}

// V211 — an account cannot be created without a password.
#[actix_web::test]
async fn create_user_without_or_with_empty_password_is_400() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    for payload in [
        serde_json::json!({"Name":"alice"}),
        serde_json::json!({"Name":"alice","Password":""}),
    ] {
        let req = test::TestRequest::post()
            .uri("/Users/New")
            .insert_header(("X-Emby-Token", token.as_str()))
            .set_json(payload.clone())
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 400, "payload {payload} must be refused");
        let body = test::read_body(resp).await;
        assert_eq!(body.as_ref(), b"a password is required");
    }
    let req = test::TestRequest::get()
        .uri("/Users")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        v.as_array().unwrap().len(),
        1,
        "no user may have been created"
    );
}

#[actix_web::test]
async fn cannot_delete_self() {
    let (state, token, uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::delete()
        .uri(&format!("/Users/{}", uid.0.simple()))
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
}

#[actix_web::test]
async fn delete_other_user_succeeds() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    // Create a second user.
    let create = test::TestRequest::post()
        .uri("/Users/New")
        .insert_header(("X-Emby-Token", token.as_str()))
        .set_json(serde_json::json!({"Name":"alice","Password":"p"}))
        .to_request();
    let body = test::call_and_read_body(&app, create).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let alice_id = v["Id"].as_str().unwrap().to_string();
    let req = test::TestRequest::delete()
        .uri(&format!("/Users/{alice_id}"))
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 204);
    // List now has 1 user (boss).
    let req = test::TestRequest::get()
        .uri("/Users")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
}

// B96 — the jellyfin-web dashboard user page GETs `/Users/{id}` for the user
// being administered (not the signed-in admin). That must return the target
// user's record; confining every caller to their own record 403'd it and the
// page spun forever (no `.catch` in jellyfin-web).
#[actix_web::test]
async fn admin_can_get_another_users_profile() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    let create = test::TestRequest::post()
        .uri("/Users/New")
        .insert_header(("X-Emby-Token", token.as_str()))
        .set_json(serde_json::json!({"Name":"matt","Password":"p"}))
        .to_request();
    let body = test::call_and_read_body(&app, create).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let matt_id = v["Id"].as_str().unwrap().to_string();

    let req = test::TestRequest::get()
        .uri(&format!("/Users/{matt_id}"))
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "admin must read any user's profile");
    let body = test::read_body(resp).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Name"], "matt");
    assert_eq!(v["Id"], matt_id);
}

// A non-admin caller stays scoped to itself: GETting another user's profile is
// still 403 (self-GET is covered by the client-compat flow).
#[actix_web::test]
async fn non_admin_cannot_get_another_users_profile() {
    let (state, admin_token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    // Admin creates matt, then we authenticate as matt to get a non-admin token.
    let create = test::TestRequest::post()
        .uri("/Users/New")
        .insert_header(("X-Emby-Token", admin_token.as_str()))
        .set_json(serde_json::json!({"Name":"matt","Password":"p"}))
        .to_request();
    let body = test::call_and_read_body(&app, create).await;
    let matt: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let matt_id = matt["Id"].as_str().unwrap().to_string();

    let auth = test::TestRequest::post()
        .uri("/Users/AuthenticateByName")
        .set_json(serde_json::json!({"Username":"matt","Pw":"p"}))
        .to_request();
    let body = test::call_and_read_body(&app, auth).await;
    let session: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let matt_token = session["AccessToken"].as_str().unwrap().to_string();

    // matt reading the admin ("boss") — a different user — must be forbidden.
    let req = test::TestRequest::get()
        .uri("/Users/00000000000000000000000000000001")
        .insert_header(("X-Emby-Token", matt_token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);

    // But matt reading matt is fine.
    let req = test::TestRequest::get()
        .uri(&format!("/Users/{matt_id}"))
        .insert_header(("X-Emby-Token", matt_token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn set_user_policy_flips_admin_bit() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    // Create alice (non-admin).
    let create = test::TestRequest::post()
        .uri("/Users/New")
        .insert_header(("X-Emby-Token", token.as_str()))
        .set_json(serde_json::json!({"Name":"alice","Password":"p"}))
        .to_request();
    let body = test::call_and_read_body(&app, create).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let alice_id = v["Id"].as_str().unwrap().to_string();
    // Promote.
    let req = test::TestRequest::post()
        .uri(&format!("/Users/{alice_id}/Policy"))
        .insert_header(("X-Emby-Token", token.as_str()))
        .set_json(serde_json::json!({"IsAdministrator":true}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 204);
}

#[actix_web::test]
async fn library_refresh_admin_only_and_broadcasts() {
    use pharos_server::state::SocketBroadcast;
    let (state, token, _uid) = seed(true).await;
    let mut bus = state.bus.subscribe();
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/Library/Refresh")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 204);
    // Each pass first says it is running (a 0% `ScanProgress`), then the
    // scan, even over zero roots, ends with a LibraryChanged broadcast.
    let msg = tokio::time::timeout(std::time::Duration::from_millis(500), async {
        loop {
            match bus.recv().await.expect("recv") {
                SocketBroadcast::ScanProgress { .. } => continue,
                other => break other,
            }
        }
    })
    .await
    .expect("broadcast timeout");
    assert!(matches!(msg, SocketBroadcast::LibraryChanged { .. }));
}

#[actix_web::test]
async fn library_refresh_non_admin_403() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/Library/Refresh")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn plugins_and_logs_return_empty_arrays() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    for path in ["/Plugins", "/System/Logs"] {
        let req = test::TestRequest::get()
            .uri(path)
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request();
        let body = test::call_and_read_body(&app, req).await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(v.as_array().unwrap().is_empty(), "{path}");
    }
}

#[actix_web::test]
async fn scheduled_tasks_advertise_builtin_jobs() {
    // T74 — /ScheduledTasks lists pharos's real background jobs as TaskInfo
    // descriptors (the dashboard panel 404-guards on an empty list).
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/ScheduledTasks")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let tasks = v.as_array().unwrap();
    assert!(!tasks.is_empty(), "must advertise the built-in jobs");
    for t in tasks {
        for field in ["Name", "State", "Id", "Key", "Description", "Category"] {
            assert!(t.get(field).is_some(), "TaskInfo missing {field}: {t}");
        }
        assert_eq!(t["State"], "Idle");
    }
}

#[actix_web::test]
async fn refresh_item_with_library_id_triggers_scan() {
    // A per-library "Scan Library" posts POST /Items/{libraryId}/Refresh with a
    // synth library wire id. Before the fix this 400'd (parse_item_id → None) and
    // no scan ran. Now it resolves the library root, force-scans it, and streams
    // RefreshProgress keyed by the library id.
    use pharos_core::{Library, LibraryKind};
    use pharos_server::state::SocketBroadcast;
    let dir = tempfile::tempdir().unwrap();
    let wire = "0123456789abcdef0123456789abcdef";
    let (state, token, _uid) = seed(true).await;
    state.set_libraries(vec![Library {
        id: 1,
        name: "Films".into(),
        root_path: dir.path().to_string_lossy().into_owned(),
        kind: LibraryKind::Movies,
        wire_id: wire.into(),
    }]);
    let mut bus = state.bus.subscribe();
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri(&format!(
            "/Items/{wire}/Refresh?Recursive=true&MetadataRefreshMode=Default"
        ))
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 204, "library refresh must trigger, not 400");
    // The tracked scan streams RefreshProgress for the library id.
    let mut saw_refresh_progress = false;
    for _ in 0..8 {
        match tokio::time::timeout(std::time::Duration::from_secs(2), bus.recv()).await {
            Ok(Ok(SocketBroadcast::RefreshProgress { item_id, .. })) => {
                assert_eq!(item_id, wire);
                saw_refresh_progress = true;
                break;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(
        saw_refresh_progress,
        "a RefreshProgress broadcast must fan out"
    );
}

#[actix_web::test]
async fn refresh_item_unknown_id_still_400() {
    // A non-library, non-media id is still a client error (regression guard: the
    // library branch must not swallow genuinely-invalid ids).
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/Items/not-a-real-id/Refresh")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
}

#[actix_web::test]
async fn scheduled_task_start_refresh_library_runs_and_stops() {
    // "Scan All Libraries" in jellyfin-web starts the RefreshLibrary task via
    // POST /ScheduledTasks/Running/{id}; DELETE cancels; an unknown id is 404.
    use pharos_server::state::SocketBroadcast;
    let (state, token, _uid) = seed(true).await;
    let mut bus = state.bus.subscribe();
    let app = test::init_service(build_app(state)).await;

    let start = test::TestRequest::post()
        .uri("/ScheduledTasks/Running/refresh-library")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    assert_eq!(test::call_service(&app, start).await.status(), 204);
    // Each pass first says it is running (a 0% `ScanProgress`), then the
    // scan, even over zero roots, ends with a LibraryChanged broadcast.
    let msg = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match bus.recv().await.expect("recv") {
                SocketBroadcast::ScanProgress { .. } => continue,
                other => break other,
            }
        }
    })
    .await
    .expect("broadcast timeout");
    assert!(matches!(msg, SocketBroadcast::LibraryChanged { .. }));

    // DELETE is accepted (204) whether or not a run is live.
    let stop = test::TestRequest::delete()
        .uri("/ScheduledTasks/Running/refresh-library")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    assert_eq!(test::call_service(&app, stop).await.status(), 204);

    // Unknown task id → 404.
    let bogus = test::TestRequest::post()
        .uri("/ScheduledTasks/Running/no-such-task")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    assert_eq!(test::call_service(&app, bogus).await.status(), 404);
}

#[actix_web::test]
async fn scheduled_task_start_requires_admin() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/ScheduledTasks/Running/refresh-library")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 403);
}

#[actix_web::test]
async fn system_logs_lists_files_in_log_dir() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("pharos.log"), b"hello\n").unwrap();
    std::fs::write(tmp.path().join("scan.log"), b"line\n").unwrap();
    let stores = Stores::connect("sqlite::memory:").await.unwrap();
    let auth = pharos_server::auth::BuiltinAuth::new(stores.clone());
    let hash = auth.hash_password(&SecretString::new("p")).unwrap();
    let uid = UserId::new();
    stores
        .create(UserRecord {
            id: uid,
            name: "boss".into(),
            password_hash: hash,
            policy: UserPolicy {
                admin: true,
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let token = stores.issue(uid, "test").await.unwrap();
    let token = token.0.expose().to_string();
    let state = pharos_server::state::AppState::new(stores, "t".into())
        .with_log_dir(Some(tmp.path().into()));
    let state = web::Data::new(state);
    let app = test::init_service(build_app(state)).await;

    let req = test::TestRequest::get()
        .uri("/System/Logs")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    let names: Vec<String> = arr
        .iter()
        .map(|e| e["Name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"pharos.log".to_string()));
    assert!(names.contains(&"scan.log".to_string()));
    for entry in arr {
        let size = entry["Size"].as_u64().unwrap();
        assert!(size > 0, "{entry}");
    }

    // Fetch a specific file.
    let req = test::TestRequest::get()
        .uri("/System/Logs/Log?Name=pharos.log")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    assert_eq!(body.as_ref(), b"hello\n");

    // Path traversal blocked.
    let req = test::TestRequest::get()
        .uri("/System/Logs/Log?Name=..%2Fetc%2Fpasswd")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status().is_client_error(), "{}", resp.status());
}

#[actix_web::test]
async fn system_logs_returns_empty_when_log_dir_unset() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/System/Logs")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.as_array().unwrap().is_empty());
}

#[actix_web::test]
async fn system_configuration_post_persists_server_name_into_info() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;

    // Baseline: /System/Info reports the seed name.
    let req = test::TestRequest::get()
        .uri("/System/Info")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["ServerName"], "t");

    // POST /System/Configuration with new ServerName.
    let req = test::TestRequest::post()
        .uri("/System/Configuration")
        .insert_header(("X-Emby-Token", token.as_str()))
        .insert_header(("Content-Type", "application/json"))
        .set_payload(r#"{"ServerName":"My Pharos","LoginDisclaimer":"Hello","CustomCss":"body{}"}"#)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 204);

    // /System/Info reflects the new name.
    let req = test::TestRequest::get()
        .uri("/System/Info")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["ServerName"], "My Pharos");

    // /Branding/Configuration carries the disclaimer + css.
    let req = test::TestRequest::get()
        .uri("/Branding/Configuration")
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["LoginDisclaimer"], "Hello");
    assert_eq!(v["CustomCss"], "body{}");
}

#[actix_web::test]
async fn system_configuration_post_admin_only() {
    let (state, non_admin_token, _) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/System/Configuration")
        .insert_header(("X-Emby-Token", non_admin_token.as_str()))
        .insert_header(("Content-Type", "application/json"))
        .set_payload(r#"{"ServerName":"hax"}"#)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn api_key_create_lists_then_revoke_drops_it() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;

    // List starts empty.
    let req = test::TestRequest::get()
        .uri("/Auth/Keys")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 0);

    // Create a new key.
    let req = test::TestRequest::post()
        .uri("/Auth/Keys?App=cli")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let created: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(created["AppName"], "cli");
    assert_eq!(created["Id"], "apikey:cli");
    let new_token = created["AccessToken"].as_str().unwrap().to_string();
    assert!(!new_token.is_empty());

    // List now reports it.
    let req = test::TestRequest::get()
        .uri("/Auth/Keys")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 1);
    assert_eq!(v["Items"][0]["AppName"], "cli");
    // Token string never surfaces via list.
    assert_eq!(v["Items"][0]["AccessToken"], "");

    // Revoke.
    let req = test::TestRequest::delete()
        .uri("/Auth/Keys/apikey%3Acli")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 204);

    // List empty again.
    let req = test::TestRequest::get()
        .uri("/Auth/Keys")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["TotalRecordCount"], 0);

    // Revoking unknown id 404s.
    let req = test::TestRequest::delete()
        .uri("/Auth/Keys/apikey%3Anope")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);
}

#[actix_web::test]
async fn auth_providers_admin_only() {
    let (state, admin_token, _) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri("/Auth/Providers")
        .insert_header(("X-Emby-Token", admin_token.as_str()))
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["Name"], "Default");

    let (state2, non_admin_token, _) = seed(false).await;
    let app2 = test::init_service(build_app(state2)).await;
    let req = test::TestRequest::get()
        .uri("/Auth/Providers")
        .insert_header(("X-Emby-Token", non_admin_token.as_str()))
        .to_request();
    let resp = test::call_service(&app2, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn api_key_create_requires_admin() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/Auth/Keys?App=cli")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn api_key_create_rejects_empty_app() {
    let (state, token, _uid) = seed(true).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::post()
        .uri("/Auth/Keys?App=")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
}

#[actix_web::test]
async fn dashboard_named_config_and_backup_sections_render() {
    // The dashboard's Networking / Live TV / Backups pages fetch these; a 404
    // made the section throw instead of rendering its (default) form.
    let (state, token, _) = seed(true).await;
    let app = test::init_service(build_app(state)).await;

    for (uri, key_field) in [
        ("/System/Configuration/network", "InternalHttpPort"),
        ("/System/Configuration/livetv", "TunerHosts"),
    ] {
        let req = test::TestRequest::get()
            .uri(uri)
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200, "{uri} should 200");
        let body = test::call_and_read_body(
            &app,
            test::TestRequest::get()
                .uri(uri)
                .insert_header(("X-Emby-Token", token.as_str()))
                .to_request(),
        )
        .await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(v.get(key_field).is_some(), "{uri} missing {key_field}: {v}");
    }

    // /Backup lists backups; empty array renders the "no backups" state.
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Backup")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.is_array(), "/Backup must be an array, got {v}");

    // Dashboard "Paths" panel reads seven fixed named folder slots (NOT a
    // `Folders` array); a missing slot renders a permanent spinner. Assert the
    // slots are present with real byte figures the widget draws its bar from.
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/System/Info/Storage")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    for slot in [
        "CacheFolder",
        "ImageCacheFolder",
        "ProgramDataFolder",
        "LogFolder",
        "InternalMetadataFolder",
        "TranscodingTempFolder",
        "WebFolder",
    ] {
        assert!(
            v[slot].is_object(),
            "/System/Info/Storage needs {slot} object: {v}"
        );
        assert!(
            v[slot]["UsedSpace"].is_number() && v[slot]["FreeSpace"].is_number(),
            "{slot} needs numeric UsedSpace/FreeSpace: {v}"
        );
    }
}

/// T120 — the ROUTE must purge, not just the cache helper.
///
/// `hls_cache`'s own tests prove the quarantine moves bytes and respects a
/// range; they stay green if this endpoint is never registered, and the
/// endpoint is the entire point. Removing one bad segment on 2026-08-16 meant
/// running a busybox pod against the cache PVC and `rm`-ing by hand, three
/// times in one evening.
#[actix_web::test]
async fn an_admin_can_purge_a_time_range_of_an_items_segments() {
    use pharos_core::{MediaItem, MediaKind, MediaProbe, MediaStore};

    let (state, token, _uid) = seed(true).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = pharos_cache::hls_cache::HlsSegmentCache::new(dir.path().to_path_buf(), 1 << 30);

    // 60 s at the 6 s grid: second 30 lands in segment 5.
    pharos_core::MediaStore::put(
        &state.stores,
        MediaItem {
            id: 42,
            path: "/nonexistent/film.mkv".into(),
            title: "film".into(),
            kind: MediaKind::Movie,
            probe: MediaProbe {
                duration_ms: Some(60_000),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let _ = MediaStore::get(&state.stores, 42).await;

    // A cached segment sitting exactly where the purge is aimed.
    let seg_dir = cache.root().join("42");
    std::fs::create_dir_all(&seg_dir).unwrap();
    let seg = seg_dir.join("5-a0-s0-v2971-bauto-c26.ts");
    std::fs::write(&seg, b"poisoned bytes").unwrap();
    // Its audio rendition, encoded before whatever made the purge necessary.
    let audio = cache.root().join("_audiohls").join("42-a0-b128");
    std::fs::create_dir_all(&audio).unwrap();
    std::fs::write(audio.join("a5.m4s"), b"old audio").unwrap();

    let state = web::Data::new(
        AppState::new(state.stores.clone(), "t".into()).with_hls_cache(cache.clone()),
    );
    let app = test::init_service(build_app(state)).await;

    let req = test::TestRequest::delete()
        .uri("/Admin/Cache/Segments?itemId=42&from=30")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status().is_success(),
        "the purge route must exist and answer: {}",
        resp.status()
    );

    assert!(
        !seg.exists(),
        "the segment the caller named must stop being servable"
    );
    // Quarantined, not destroyed (T118) — the reason the endpoint exists at all
    // is that three by-hand purges left no artefact to examine.
    let pen = cache.root().join(".quarantine");
    let kept: Vec<_> = std::fs::read_dir(&pen)
        .expect("the quarantine exists")
        .flatten()
        .map(|e| std::fs::read(e.path()).unwrap_or_default())
        .collect();
    assert!(
        kept.iter().any(|b| b == b"poisoned bytes"),
        "the purged bytes must be retained for diagnosis"
    );
    assert!(
        !audio.exists(),
        "the item's cached audio must go with the purge, or it keeps serving"
    );
}

/// A purge is a denial-of-service primitive against the server's own cache:
/// everything it removes has to be re-encoded on demand.
#[actix_web::test]
async fn a_non_admin_cannot_purge_segments() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::delete()
        .uri("/Admin/Cache/Segments?itemId=42&from=30")
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status().as_u16(),
        403,
        "a non-admin must be refused before anything is touched"
    );
}

/// T123 — the retained bytes must be readable over the API.
///
/// The purge keeps evidence (T118), and on 2026-08-16 the only way to look at
/// it was a busybox pod mounting the cache PVC — twice in one night, once for
/// the segments and once for their provenance. That is the cluster surgery T120
/// existed to remove, still being performed for the half of the job done under
/// time pressure.
#[actix_web::test]
async fn an_admin_can_list_and_fetch_quarantined_artefacts() {
    let (state, token, _uid) = seed(true).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = pharos_cache::hls_cache::HlsSegmentCache::new(dir.path().to_path_buf(), 1 << 30);

    let pen = cache.root().join(".quarantine");
    std::fs::create_dir_all(&pen).unwrap();
    std::fs::write(
        pen.join("42-896-a0-s0-v2971-bauto-c26.ts"),
        b"suspect bytes",
    )
    .unwrap();

    let state = web::Data::new(
        AppState::new(state.stores.clone(), "t".into()).with_hls_cache(cache.clone()),
    );
    let app = test::init_service(build_app(state)).await;

    let raw = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Admin/Cache/Quarantine")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        v[0]["Name"], "42-896-a0-s0-v2971-bauto-c26.ts",
        "the listing must name what is held: {v}"
    );
    assert_eq!(v[0]["SizeBytes"], 13, "{v}");

    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Admin/Cache/Quarantine/42-896-a0-s0-v2971-bauto-c26.ts")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(
        &body[..],
        b"suspect bytes",
        "the artefact must come back byte-for-byte, or it cannot be probed"
    );
}

/// This route is reachable over HTTP and the cache root sits beside the media
/// library, so a name with a path component must be refused rather than
/// normalised.
#[actix_web::test]
async fn a_quarantine_fetch_cannot_escape_its_directory() {
    let (state, token, _uid) = seed(true).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = pharos_cache::hls_cache::HlsSegmentCache::new(dir.path().to_path_buf(), 1 << 30);
    // A secret sitting one level up from the quarantine, as the rate store and
    // the probe-failure memo really do.
    std::fs::create_dir_all(cache.root()).unwrap();
    std::fs::write(cache.root().join("secret.json"), b"not yours").unwrap();

    let state = web::Data::new(
        AppState::new(state.stores.clone(), "t".into()).with_hls_cache(cache.clone()),
    );
    let app = test::init_service(build_app(state)).await;

    for attempt in ["..%2Fsecret.json", "..", "%2Fetc%2Fpasswd"] {
        let resp = test::call_service(
            &app,
            test::TestRequest::get()
                .uri(&format!("/Admin/Cache/Quarantine/{attempt}"))
                .insert_header(("X-Emby-Token", token.as_str()))
                .to_request(),
        )
        .await;
        assert!(
            resp.status().is_client_error(),
            "traversal attempt {attempt:?} must be refused, got {}",
            resp.status()
        );
    }
}

/// "N files are damaged" must turn into WHICH files — the whole point of
/// exposing `IntegrityMemo::damaged`. Route-level (not a helper-level test on
/// `IntegrityMemo` itself), because B198 taught that a helper test misses a
/// broken route: `hls_cache`'s own tests already prove the memo tracks
/// damage correctly, and stay green whether or not this endpoint is even
/// registered or wired to the right state.
///
/// Covers both halves the task called out: an entry whose id still resolves
/// in the media store (must carry its real path), and one that does not (a
/// deleted/never-registered row — must still appear, with `Path: null`,
/// never silently dropped).
#[actix_web::test]
async fn an_admin_can_list_damaged_files_including_one_with_no_resolvable_path() {
    use pharos_core::{MediaItem, MediaKind, MediaProbe, MediaStore};
    use pharos_server::integrity_memo::{IntegrityMemo, INTEGRITY_SCAN_VERSION};
    use pharos_transcode::integrity::IntegrityReport;

    let (state, token, _uid) = seed(true).await;

    // A media row that DOES resolve.
    MediaStore::put(
        &state.stores,
        MediaItem {
            id: 7643804359852398774,
            path: "/media/Movies/Thor.mkv".into(),
            title: "Thor: Ragnarok".into(),
            kind: MediaKind::Movie,
            probe: MediaProbe {
                duration_ms: Some(7_800_000),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let memo = IntegrityMemo::load("/nonexistent/integrity.json", INTEGRITY_SCAN_VERSION);
    memo.record(
        7643804359852398774,
        Some((100, 500)),
        IntegrityReport {
            demux_errors: 1,
            first_fault_ms: Some(5_582_400),
            first_fault: Some(
                "0x00 at pos 5091920906 invalid as first byte of an EBML number".into(),
            ),
            scanned_ms: 5_582_400,
            declared_ms: Some(7_800_000),
            complete: true,
            ..Default::default()
        },
    );
    // A verdict for a row that no longer exists in the media store — a
    // deleted/re-scanned-away item. Must still appear, `Path: null`.
    memo.record(
        999,
        Some((1, 1)),
        IntegrityReport {
            read_errors: 3,
            scanned_ms: 1_000,
            complete: false,
            ..Default::default()
        },
    );

    let state = web::Data::new(
        AppState::new(state.stores.clone(), "t".into())
            .with_integrity_memo(std::sync::Arc::new(memo)),
    );
    let app = test::init_service(build_app(state)).await;

    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/admin/integrity/damaged")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().expect("array response");
    assert_eq!(arr.len(), 2, "both damaged entries must be listed: {v}");

    let thor = arr
        .iter()
        .find(|e| e["MediaId"] == "7643804359852398774")
        .unwrap_or_else(|| {
            panic!(
                "Thor entry missing (stringified id must survive JS number \
             precision): {v}"
            )
        });
    assert_eq!(thor["Path"], "/media/Movies/Thor.mkv");
    assert_eq!(thor["Verdict"], "damaged");
    assert_eq!(
        thor["FirstFault"],
        "0x00 at pos 5091920906 invalid as first byte of an EBML number"
    );
    assert_eq!(thor["FirstFaultMs"], 5_582_400);
    assert_eq!(thor["ScannedMs"], 5_582_400);
    assert_eq!(thor["DeclaredMs"], 7_800_000);
    assert_eq!(
        thor["Ranges"],
        serde_json::json!([{"StartMs": 5_582_400, "EndMs": 7_800_000}]),
        "a verdict without spans that stops short marks the missing tail: {v}"
    );

    let gone = arr
        .iter()
        .find(|e| e["MediaId"] == "999")
        .unwrap_or_else(|| panic!("deleted-row entry must still appear: {v}"));
    assert!(
        gone["Path"].is_null(),
        "a media id that no longer resolves must report Path: null, not be dropped: {v}"
    );
    assert_eq!(gone["Verdict"], "unreadable");
}

/// The memo is a `HashMap`, so iteration order changes between processes: an
/// unsorted listing reshuffles on every request and cannot be diffed or paged
/// by an operator. 40 ids make an accidentally-sorted hash order negligible.
#[actix_web::test]
async fn the_damaged_file_list_is_ordered_by_media_id() {
    use pharos_server::integrity_memo::{IntegrityMemo, INTEGRITY_SCAN_VERSION};
    use pharos_transcode::integrity::IntegrityReport;

    let (state, token, _uid) = seed(true).await;
    let memo = IntegrityMemo::load("/nonexistent/integrity.json", INTEGRITY_SCAN_VERSION);
    for id in (1..=40u64).map(|n| n * 7_919) {
        memo.record(
            id,
            Some((1, 1)),
            IntegrityReport {
                read_errors: 1,
                complete: false,
                ..Default::default()
            },
        );
    }
    let state = web::Data::new(
        AppState::new(state.stores.clone(), "t".into())
            .with_integrity_memo(std::sync::Arc::new(memo)),
    );
    let app = test::init_service(build_app(state)).await;

    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/admin/integrity/damaged")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let ids: Vec<u64> = v
        .as_array()
        .expect("array response")
        .iter()
        .map(|e| e["MediaId"].as_str().unwrap().parse().unwrap())
        .collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids.len(), 40);
    assert_eq!(ids, sorted, "listing must be ordered by media id");
}

/// Spec 050 (V1556): a song whose file is valid but whose sound is damaged
/// (a rip from a scratched disc) is listed beside damaged videos, saying
/// where and how many gaps and clicks were heard.
#[actix_web::test]
async fn a_song_with_damaged_sound_is_listed_with_where_and_what_was_heard() {
    use pharos_server::integrity_memo::{IntegrityMemo, INTEGRITY_SCAN_VERSION};
    use pharos_transcode::integrity::IntegrityReport;
    use pharos_transcode::sound_check::{
        SoundFinding, SoundReport, SoundShape, SOUND_CHECK_VERSION,
    };

    let (state, token, _uid) = seed(true).await;
    let memo = IntegrityMemo::load("/nonexistent/integrity.json", INTEGRITY_SCAN_VERSION);
    let mut report = IntegrityReport {
        packets: 10_600,
        scanned_ms: 277_000,
        complete: true,
        ranges: Some(Vec::new()),
        ..Default::default()
    };
    report.attach_sound(SoundReport {
        version: SOUND_CHECK_VERSION,
        decoded_ms: 277_000,
        gaps: 2,
        clicks: 1,
        onsets: 0,
        findings: vec![
            SoundFinding {
                shape: SoundShape::Gap,
                start_ms: 43_763,
                len_ms: 151,
                detail: "sound cuts out for 151 ms".into(),
            },
            SoundFinding {
                shape: SoundShape::Click,
                start_ms: 47_506,
                len_ms: 0,
                detail: "click".into(),
            },
        ],
        error: None,
    });
    memo.record(42, Some((1, 1)), report);
    // A clean song is not listed.
    let mut clean = IntegrityReport {
        complete: true,
        ..Default::default()
    };
    clean.attach_sound(SoundReport {
        version: SOUND_CHECK_VERSION,
        ..Default::default()
    });
    memo.record(43, Some((1, 1)), clean);

    let state = web::Data::new(
        AppState::new(state.stores.clone(), "t".into())
            .with_integrity_memo(std::sync::Arc::new(memo)),
    );
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/admin/integrity/damaged")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().expect("array response");
    assert_eq!(arr.len(), 1, "only the damaged song: {v}");
    let song = &arr[0];
    assert_eq!(song["Verdict"], "damaged_sound");
    assert_eq!(song["FirstFaultMs"], 43_763);
    assert_eq!(song["FirstFault"], "sound cuts out for 151 ms");
    assert_eq!(song["SoundGaps"], 2);
    assert_eq!(song["SoundClicks"], 1);
    assert_eq!(
        song["Ranges"],
        serde_json::json!([
            {"StartMs": 43_763, "EndMs": 43_914},
            {"StartMs": 47_506, "EndMs": 47_506}
        ]),
        "{v}"
    );
}

#[actix_web::test]
async fn a_non_admin_cannot_list_damaged_files() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/admin/integrity/damaged")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);
}

/// The quarantine holds whatever was serving when something went wrong, so
/// reading it is admin-only like the purge that created it.
#[actix_web::test]
async fn a_non_admin_cannot_read_the_quarantine() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/Admin/Cache/Quarantine")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);
}

#[actix_web::test]
async fn a_non_admin_cannot_list_duplicate_films() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/Admin/Media/Duplicates")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);
}

/// V285 — two files of one film are listed together with what tells them
/// apart; an episode with the same title is not a film and stays out.
#[actix_web::test]
async fn an_admin_sees_each_duplicated_film_with_its_versions() {
    use pharos_core::{MediaItem, MediaKind, MediaMetadata, MediaProbe, MediaStore, ProviderIds};

    let (state, token, _uid) = seed(true).await;
    let item = |id: u64, path: &str, kind: MediaKind, tmdb: Option<&str>, height: u32| MediaItem {
        id,
        path: path.into(),
        title: "Show S: The Long Night".into(),
        kind,
        probe: MediaProbe {
            size_bytes: Some(u64::from(height) * 1_000_000),
            width: Some(height * 16 / 9),
            height: Some(height),
            video_codec: Some("h264".into()),
            ..Default::default()
        },
        metadata: MediaMetadata {
            production_year: Some(1971),
            provider_ids: ProviderIds {
                tmdb: tmdb.map(Into::into),
                ..Default::default()
            },
            ..Default::default()
        },
        created_at: Some(1_700_000_000),
        ..Default::default()
    };
    for m in [
        item(
            11,
            "/m/The Long Night (1971).mkv",
            MediaKind::Movie,
            Some("932003"),
            1080,
        ),
        item(
            12,
            "/m/Show S - The Long Night.avi",
            MediaKind::Movie,
            None,
            480,
        ),
        item(13, "/tv/Show S/S01E01.mkv", MediaKind::Episode, None, 480),
    ] {
        MediaStore::put(&state.stores, m).await.unwrap();
    }
    let app = test::init_service(build_app(state)).await;

    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Admin/Media/Duplicates")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let groups = v.as_array().expect("array response");
    assert_eq!(groups.len(), 1, "{v}");
    let group = &groups[0];
    assert_eq!(group["ProductionYear"], 1971, "{v}");
    assert_eq!(group["ProviderId"], "tmdb:932003", "{v}");
    let versions = group["Versions"].as_array().unwrap();
    let ids: Vec<&str> = versions.iter().map(|e| e["Id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["11", "12"], "{v}");
    assert_eq!(versions[1]["Height"], 480, "{v}");
    assert_eq!(versions[1]["VideoCodec"], "h264", "{v}");
    assert_eq!(versions[1]["SizeBytes"], 480_000_000, "{v}");
    assert_eq!(versions[1]["DateAdded"], 1_700_000_000, "{v}");
}

/// The admin list must say what a person calls the file, when it was checked
/// and whether a re-check is waiting, not just a path.
#[actix_web::test]
async fn the_damaged_list_names_the_episode_and_shows_a_pending_recheck() {
    use pharos_core::{MediaItem, MediaKind, MediaStore, SeriesInfo};
    use pharos_server::integrity_memo::{IntegrityMemo, INTEGRITY_SCAN_VERSION};
    use pharos_server::integrity_sweep::IntegritySweep;
    use pharos_transcode::integrity::IntegrityReport;

    let (state, token, _uid) = seed(true).await;
    MediaStore::put(
        &state.stores,
        MediaItem {
            id: 42,
            path: "/media/TV/Show/S01E25.mkv".into(),
            title: "The Last One".into(),
            kind: MediaKind::Episode,
            series: Some(SeriesInfo {
                series_name: "Show".into(),
                season_number: Some(1),
                episode_number: Some(25),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let memo = IntegrityMemo::load("/nonexistent/integrity.json", INTEGRITY_SCAN_VERSION);
    memo.record(
        42,
        Some((1, 1)),
        IntegrityReport {
            demux_errors: 1,
            first_fault_ms: Some(2_800),
            complete: true,
            ..Default::default()
        },
    );
    let sweep = std::sync::Arc::new(IntegritySweep::default());
    sweep.request(42);
    let state = web::Data::new(
        AppState::new(state.stores.clone(), "t".into())
            .with_integrity_memo(std::sync::Arc::new(memo))
            .with_integrity_sweep(sweep),
    );
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/admin/integrity/damaged")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let e = &v[0];
    assert_eq!(e["Kind"], "episode", "{v}");
    assert_eq!(e["Name"], "The Last One");
    assert_eq!(e["SeriesName"], "Show");
    assert_eq!(e["SeasonNumber"], 1);
    assert_eq!(e["EpisodeNumber"], 25);
    assert!(e["CheckedAt"].as_i64().is_some(), "{v}");
    assert_eq!(e["RecheckPending"], true);
}

/// Progress counts every kind in scope, leaves out what cannot be verified,
/// and only counts files that have a verdict as checked.
#[actix_web::test]
async fn integrity_status_counts_checked_damaged_and_queued_files() {
    use pharos_core::{MediaItem, MediaKind, MediaStore};
    use pharos_server::integrity_memo::{IntegrityMemo, INTEGRITY_SCAN_VERSION};
    use pharos_server::integrity_sweep::IntegritySweep;
    use pharos_transcode::integrity::IntegrityReport;

    let (state, token, _uid) = seed(true).await;
    for (id, kind, path) in [
        (1u64, MediaKind::Movie, "/m/a.mkv"),
        (2, MediaKind::Episode, "/t/b.mkv"),
        (3, MediaKind::Audio, "/a/c.flac"),
        (4, MediaKind::Book, "/b/d.epub"),
        (5, MediaKind::Book, "/b/e.cbr"),
    ] {
        MediaStore::put(
            &state.stores,
            MediaItem {
                id,
                kind,
                path: path.into(),
                title: format!("item {id}"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let memo = IntegrityMemo::load("/nonexistent/integrity.json", INTEGRITY_SCAN_VERSION);
    let clean = IntegrityReport {
        complete: true,
        ..Default::default()
    };
    memo.record(1, Some((1, 1)), clean.clone());
    memo.record(4, Some((1, 1)), clean);
    memo.record(
        2,
        Some((1, 1)),
        IntegrityReport {
            read_errors: 1,
            complete: true,
            ..Default::default()
        },
    );
    let sweep = std::sync::Arc::new(IntegritySweep::default());
    sweep.mark_not_checkable(5, Some((1, 1)));
    sweep.request(2);
    let state = web::Data::new(
        AppState::new(state.stores.clone(), "t".into())
            .with_integrity_memo(std::sync::Arc::new(memo))
            .with_integrity_sweep(sweep),
    );
    let app = test::init_service(build_app(state)).await;
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/admin/integrity/status")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["Eligible"], 4, "{v}");
    assert_eq!(v["Checked"], 3, "{v}");
    assert_eq!(v["Damaged"], 1, "{v}");
    assert_eq!(v["Queued"], 1, "{v}");
    assert_eq!(v["NotCheckable"], 1, "{v}");
}

#[actix_web::test]
async fn an_admin_can_queue_a_recheck_and_unknown_or_remote_items_are_refused() {
    use pharos_core::{MediaItem, MediaKind, MediaStore};
    use pharos_server::integrity_memo::{IntegrityMemo, INTEGRITY_SCAN_VERSION};
    use pharos_server::integrity_sweep::IntegritySweep;

    let (state, token, _uid) = seed(true).await;
    for (id, path) in [(10u64, "/m/a.mkv"), (11, "ytdlp://youtube/abc")] {
        MediaStore::put(
            &state.stores,
            MediaItem {
                id,
                kind: MediaKind::Movie,
                path: path.into(),
                title: "x".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let sweep = std::sync::Arc::new(IntegritySweep::default());
    let app_state = AppState::new(state.stores.clone(), "t".into())
        .with_integrity_memo(std::sync::Arc::new(IntegrityMemo::load(
            "/nonexistent/integrity.json",
            INTEGRITY_SCAN_VERSION,
        )))
        .with_integrity_sweep(sweep.clone());
    let leader = app_state.is_bg_leader.clone();
    let state = web::Data::new(app_state);
    let app = test::init_service(build_app(state)).await;
    let post = |uri: &str| {
        test::TestRequest::post()
            .uri(uri)
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request()
    };
    // A follower does not sweep, so it must not take the request.
    let resp = test::call_service(&app, post("/admin/integrity/10/recheck")).await;
    assert_eq!(resp.status().as_u16(), 503, "a follower refuses");
    assert!(!sweep.is_queued(10));
    leader.store(true, std::sync::atomic::Ordering::Relaxed);
    let resp = test::call_service(&app, post("/admin/integrity/10/recheck")).await;
    assert_eq!(resp.status().as_u16(), 202);
    assert!(sweep.is_queued(10));
    // Mixed case, as the web UI sends it.
    let resp = test::call_service(&app, post("/Admin/Integrity/10/Recheck")).await;
    assert_eq!(resp.status().as_u16(), 202, "a repeat request is fine");
    assert_eq!(sweep.queued_len(), 1, "queued once");
    let resp = test::call_service(&app, post("/admin/integrity/999/recheck")).await;
    assert_eq!(resp.status().as_u16(), 404);
    let resp = test::call_service(&app, post("/admin/integrity/11/recheck")).await;
    assert_eq!(resp.status().as_u16(), 400, "a remote origin is not a file");
    let resp = test::call_service(&app, post("/admin/integrity/nope/recheck")).await;
    assert_eq!(resp.status().as_u16(), 400);
}

#[actix_web::test]
async fn a_non_admin_cannot_see_integrity_status_or_queue_a_recheck() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/admin/integrity/status")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/admin/integrity/1/recheck")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);
}

/// A deep check is asked for one file, refused for a book and on a follower,
/// and its result (here: ffmpeg missing) is listed with the reason.
#[actix_web::test]
async fn an_admin_can_ask_for_a_deep_check_and_read_its_result() {
    use pharos_core::{MediaItem, MediaKind, MediaStore};
    use pharos_server::integrity_deep::DeepChecks;

    let (state, token, _uid) = seed(true).await;
    for (id, kind, path) in [
        (20u64, MediaKind::Movie, "/m/film.mkv"),
        (21, MediaKind::Book, "/b/book.epub"),
    ] {
        MediaStore::put(
            &state.stores,
            MediaItem {
                id,
                kind,
                path: path.into(),
                title: format!("item {id}"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let deep = std::sync::Arc::new(DeepChecks::new(
        "/nonexistent/ffmpeg",
        std::sync::Arc::new(tokio::sync::Semaphore::new(4)),
    ));
    let app_state = AppState::new(state.stores.clone(), "t".into()).with_integrity_deep(deep);
    let leader = app_state.is_bg_leader.clone();
    let app = test::init_service(build_app(web::Data::new(app_state))).await;
    let post = |uri: &str| {
        test::TestRequest::post()
            .uri(uri)
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request()
    };
    let resp = test::call_service(&app, post("/admin/integrity/20/deep")).await;
    assert_eq!(resp.status().as_u16(), 503, "a follower refuses");
    leader.store(true, std::sync::atomic::Ordering::Relaxed);
    let resp = test::call_service(&app, post("/Admin/Integrity/20/Deep")).await;
    assert_eq!(resp.status().as_u16(), 202);
    let resp = test::call_service(&app, post("/admin/integrity/21/deep")).await;
    assert_eq!(resp.status().as_u16(), 400, "a book has no frames");
    let resp = test::call_service(&app, post("/admin/integrity/999/deep")).await;
    assert_eq!(resp.status().as_u16(), 404);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let body = test::call_and_read_body(
            &app,
            test::TestRequest::get()
                .uri("/admin/integrity/deep")
                .insert_header(("X-Emby-Token", token.as_str()))
                .to_request(),
        )
        .await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let e = &v[0];
        assert_eq!(e["MediaId"], "20", "{v}");
        assert_eq!(e["Name"], "item 20");
        assert_eq!(e["Kind"], "movie");
        if e["State"] == "failed" {
            assert!(
                e["Detail"].as_str().unwrap().contains("could not start"),
                "{v}"
            );
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never finished: {v}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[actix_web::test]
async fn a_non_admin_cannot_ask_for_or_list_deep_checks() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;
    for req in [
        test::TestRequest::get().uri("/admin/integrity/deep"),
        test::TestRequest::post().uri("/admin/integrity/1/deep"),
    ] {
        let resp = test::call_service(
            &app,
            req.insert_header(("X-Emby-Token", token.as_str()))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status().as_u16(), 403);
    }
}

/// `GET /Admin/LyricsFlags` lists every flag newest first with the song's
/// and user's names, and `POST /Admin/LyricsFlags/{id}/Clear` dismisses one
/// song's flags and answers 204, again on a second click. Disarm check:
/// without the `ORDER BY` the order assertion fails; a clear that deletes
/// every flag fails the "other song kept" assertion.
#[actix_web::test]
async fn an_admin_lists_and_clears_lyrics_flags() {
    use pharos_core::{LyricsFlagReason, LyricsFlagStore, MediaItem, MediaKind, MediaStore};

    let (state, token, admin) = seed(true).await;
    for (id, title) in [(61, "Lantern Tide"), (62, "Paper Harbour")] {
        MediaStore::put(
            &state.stores,
            MediaItem {
                id,
                path: format!("/media/Music/{title}.mp3").into(),
                title: title.into(),
                kind: MediaKind::Audio,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    LyricsFlagStore::flag_lyrics(
        &state.stores,
        61,
        admin,
        LyricsFlagReason::WrongSong,
        1_700_000_000,
    )
    .await
    .unwrap();
    LyricsFlagStore::flag_lyrics(
        &state.stores,
        62,
        admin,
        LyricsFlagReason::OutOfTime,
        1_700_000_500,
    )
    .await
    .unwrap();
    let app = test::init_service(build_app(state)).await;

    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Admin/LyricsFlags")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        v,
        serde_json::json!([
            {
                "ItemId": "62",
                "Name": "Paper Harbour",
                "UserId": admin.0.simple().to_string(),
                "UserName": "boss",
                "Reason": "out_of_time",
                "FlaggedAt": "2023-11-14T22:21:40.0000000Z"
            },
            {
                "ItemId": "61",
                "Name": "Lantern Tide",
                "UserId": admin.0.simple().to_string(),
                "UserName": "boss",
                "Reason": "wrong_song",
                "FlaggedAt": "2023-11-14T22:13:20.0000000Z"
            }
        ])
    );

    for _ in 0..2 {
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/Admin/LyricsFlags/61/Clear")
                .insert_header(("X-Emby-Token", token.as_str()))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), 204);
    }
    let body = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri("/Admin/LyricsFlags")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let left = v.as_array().unwrap();
    assert_eq!(left.len(), 1, "{v}");
    assert_eq!(left[0]["ItemId"], "62");

    let bad = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/Admin/LyricsFlags/not-an-id/Clear")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(bad.status(), 400);
}

/// A non-admin is refused both lyrics-flag routes, and an unauthenticated
/// caller too.
#[actix_web::test]
async fn a_non_admin_cannot_read_or_clear_lyrics_flags() {
    let (state, token, _uid) = seed(false).await;
    let app = test::init_service(build_app(state)).await;

    let list = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/Admin/LyricsFlags")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(list.status(), 403);
    let clear = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/Admin/LyricsFlags/61/Clear")
            .insert_header(("X-Emby-Token", token.as_str()))
            .to_request(),
    )
    .await;
    assert_eq!(clear.status(), 403);
    let anon = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/Admin/LyricsFlags")
            .to_request(),
    )
    .await;
    assert_eq!(anon.status(), 401);
}
