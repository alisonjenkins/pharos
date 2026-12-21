//! ADR-0173 T4: a guest token is denied by default. Every route the server
//! registers is called twice, with a live guest token and with the Full
//! token of a disabled user; a route off `GUEST_ALLOWLIST` must either
//! refuse the guest by scope (403 "guest token may not call") or answer it
//! exactly as it answers that refused token. So a new route that forgets the scope
//! check, or an allowlist that grows by accident, fails here.
//!
//! The route table is read from the source (every `.route("…", web::…())`
//! under `pharos-server/src` and `pharos-sync/src`, plus the few
//! `web::resource` ones), because actix cannot list its routes.
//!
//! Disarm check (run once, went red): with the Guest arm of
//! `scope_permits` answering `true` like Full, the walk lists `GET /items`,
//! `GET /users/me` and the rest as reached.

use std::path::{Path, PathBuf};

use actix_web::{http::StatusCode, test};
use pharos_core::{
    GuestPassId, TokenScope, TokenStore as _, UserId, UserPolicy, UserRecord, UserStore as _,
};
use pharos_jellyfin_api::dto::wire_item_id;
use pharos_server::api::jellyfin::auth_extractor::{scope_permits, PatternMatch, GUEST_ALLOWLIST};

use crate::guest_pass::{app, hosted, mint, redeem_req, rig, send, with_token, Reply};
use crate::playback::MOVIE;

/// Routes registered as `web::resource(..).route(..)`, which the scan does
/// not see.
const RESOURCES: &[(&str, &str)] = &[
    ("GET", "/userimage"),
    ("HEAD", "/userimage"),
    ("POST", "/userimage"),
    ("DELETE", "/userimage"),
    ("GET", "/users/{user_id}/images/{image_type}"),
    ("POST", "/users/{user_id}/images/{image_type}"),
    ("DELETE", "/users/{user_id}/images/{image_type}"),
    ("GET", "/users/{user_id}/images/{image_type}/{image_index}"),
    ("POST", "/users/{user_id}/images/{image_type}/{image_index}"),
    (
        "DELETE",
        "/users/{user_id}/images/{image_type}/{image_index}",
    ),
    ("POST", "/pharos/session"),
    ("DELETE", "/pharos/session"),
];

/// ADR-0173's allowlist, held here rather than read from the server so a
/// change to `GUEST_ALLOWLIST` or to `scope_permits` cannot widen the walk
/// along with the guest: `(methods, pattern, prefix?)`.
const ADR_ALLOWLIST: &[(&[&str], &str, bool)] = &[
    (&["GET", "POST"], "/items/{id}/playbackinfo", false),
    (&["GET", "HEAD"], "/videos/{id}/", true),
    (&["GET", "HEAD"], "/audio/{id}/", true),
    (&["GET", "HEAD"], "/items/{id}/images/", true),
    (&["GET", "HEAD"], "/system/info/public", false),
];

fn on_adr_allowlist(method: &str, pattern: &str) -> bool {
    ADR_ALLOWLIST.iter().any(|(methods, p, prefix)| {
        methods.contains(&method)
            && if *prefix {
                pattern.starts_with(p)
            } else {
                pattern == *p
            }
    })
}

/// Left out of the walk, with the reason.
const SKIPPED: &[(&str, &str)] = &[
    // The native API's socket: a guest has a native session by design, and
    // what it may call there is `GuestSession`'s (it_rpc::guest_pass).
    ("GET", "/pharos/rpc"),
    // The redeem itself is anonymous by design and takes no token.
    ("POST", "/pharos/guest/redeem"),
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// `(METHOD, pattern)` for every `.route("…", web::method())` in the
/// server and sync crates, with the `/dlna` and `/opds` scopes applied.
fn registered_routes() -> Vec<(String, String)> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&crate_dir.join("src"), &mut files);
    rust_files(&crate_dir.join("../pharos-sync/src"), &mut files);
    let re = regex_lite::Regex::new(
        r#"\.route\(\s*"([^"]*)"\s*,\s*web::(get|post|put|delete|head|patch|route)\(\)"#,
    )
    .unwrap();
    let mut routes = Vec::new();
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        let path = file.to_string_lossy().replace('\\', "/");
        let prefix = if path.ends_with("/src/dlna.rs") {
            "/dlna"
        } else if path.contains("/src/api/opds/") {
            "/opds"
        } else {
            ""
        };
        for cap in re.captures_iter(&source) {
            let method = match &cap[2] {
                "route" => "GET".to_owned(),
                m => m.to_ascii_uppercase(),
            };
            let pattern = format!("{prefix}{}", &cap[1]);
            if pattern.starts_with('/') {
                routes.push((method, pattern));
            }
        }
    }
    for (m, p) in RESOURCES {
        routes.push(((*m).to_owned(), (*p).to_owned()));
    }
    routes.sort();
    routes.dedup();
    routes.retain(|(m, p)| !SKIPPED.contains(&(m.as_str(), p.as_str())));
    routes
}

/// `pattern` with each `{param}` filled: an id parameter with the queued
/// item's wire id (the guest's best case), anything else with a word.
fn concrete(pattern: &str, item: &str) -> String {
    let mut out = String::new();
    let mut rest = pattern;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let end = rest[start..]
            .find('}')
            .map_or(rest.len(), |e| start + e + 1);
        let name = rest[start + 1..end - 1].split(':').next().unwrap_or("");
        out.push_str(if name.to_ascii_lowercase().contains("id") {
            item
        } else {
            "x"
        });
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn refused_by_scope(r: &Reply) -> bool {
    r.status == StatusCode::FORBIDDEN && r.body.contains("guest token may not call")
}

#[actix_web::test]
async fn a_guest_token_reaches_no_route_off_its_allowlist() {
    let rig = rig().await;
    let app = test::init_service(app(rig.fx.state.clone())).await;
    let (host, _seen, _gid) = hosted(&rig, &rig.fx.admin_token).await;
    let (link, _) = mint(&host, "Sam").await.unwrap();
    let reply = send!(app, redeem_req(&link.redeem_body(), "10.0.0.2"));
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    let token = reply.json()["token"].as_str().unwrap().to_owned();
    let item = wire_item_id(MOVIE);
    // The baseline: a real Full token of a disabled user. It is looked up
    // like the guest's (so an extractor that fails before any token
    // resolves, on a bad query, body or path, answers both alike) and then
    // refused.
    let disabled = UserId::new();
    rig.fx
        .state
        .stores
        .create(UserRecord {
            id: disabled,
            name: "dora".into(),
            password_hash: String::new().into(),
            policy: UserPolicy {
                is_disabled: true,
                ..UserPolicy::default()
            },
        })
        .await
        .unwrap();
    let nobody = rig
        .fx
        .state
        .stores
        .issue(disabled, "walk")
        .await
        .unwrap()
        .0
        .expose()
        .to_string();

    let routes = registered_routes();
    assert!(routes.len() > 200, "the scan found {} routes", routes.len());
    let mut allowed = 0;
    let mut reached = Vec::new();
    for (method, pattern) in &routes {
        if on_adr_allowlist(method, pattern) {
            allowed += 1;
            continue;
        }
        let uri = concrete(pattern, &item);
        let as_guest = send!(app, with_token(method, &uri, &token));
        if refused_by_scope(&as_guest) {
            continue;
        }
        let unknown = send!(app, with_token(method, &uri, &nobody));
        if as_guest.status != unknown.status {
            reached.push(format!(
                "{method} {pattern}: guest {} vs disabled user {}",
                as_guest.status, unknown.status
            ));
        }
    }
    assert!(
        reached.is_empty(),
        "a guest token reached {} routes off its allowlist:\n{}",
        reached.len(),
        reached.join("\n")
    );
    assert!(allowed >= ADR_ALLOWLIST.len(), "allowed {allowed}");
}

/// The server's allowlist is the ADR's, entry for entry.
#[::core::prelude::v1::test]
fn the_guest_allowlist_is_the_adrs() {
    let server: Vec<(Vec<&str>, &str, bool)> = GUEST_ALLOWLIST
        .iter()
        .map(|r| {
            let (p, prefix) = match r.pattern {
                PatternMatch::Exact(p) => (p, false),
                PatternMatch::Prefix(p) => (p, true),
            };
            (r.methods.to_vec(), p, prefix)
        })
        .collect();
    let adr: Vec<(Vec<&str>, &str, bool)> = ADR_ALLOWLIST
        .iter()
        .map(|(m, p, prefix)| (m.to_vec(), *p, *prefix))
        .collect();
    assert_eq!(server, adr);
    let guest = TokenScope::Guest {
        pass: GuestPassId::new(),
    };
    for (method, pattern) in registered_routes() {
        assert_eq!(
            scope_permits(guest, &method, Some(&pattern)),
            on_adr_allowlist(&method, &pattern),
            "{method} {pattern}"
        );
    }
}

/// Every allowlist entry names a registered route, so a renamed route
/// cannot leave a dead entry behind.
#[::core::prelude::v1::test]
fn every_guest_allowlist_entry_names_a_registered_route() {
    let routes = registered_routes();
    for entry in GUEST_ALLOWLIST {
        let hit = routes.iter().any(|(m, p)| {
            entry.methods.contains(&m.as_str())
                && match entry.pattern {
                    PatternMatch::Exact(e) => p == e,
                    PatternMatch::Prefix(e) => p.starts_with(e),
                }
        });
        assert!(hit, "{:?} matches no registered route", entry.pattern);
    }
}
