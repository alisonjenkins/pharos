//! ADR-0173 T4: a guest token is denied by default. Every route the server
//! registers is called with a live guest token and with the Full token of a
//! disabled user, and a route off `GUEST_ALLOWLIST` passes only when the
//! guest scope check is seen to run, or the route is listed as reading no
//! token. So a new route that forgets the scope check, or an allowlist that
//! grows by accident, fails here.
//!
//! The route table is read from the source (every `.route("…", web::…())`
//! under `pharos-server/src` and `pharos-sync/src`), plus the registrations
//! that scan cannot read (`INDIRECT`, its count pinned by
//! `every_registration_is_in_the_walk`), because actix cannot list its routes.
//!
//! The scope check is seen running when the guest's answer is the scope's
//! 403, or `pharos_token_scope_refused_total{scope="guest"}` rose during the
//! call (the check ran and refused, and a body or query extractor's error
//! won the response). An answer that differs from the baseline's reached the
//! route. An answer that only matches the baseline proves nothing (an
//! extractor may have failed first, or a route checking another credential,
//! OPDS's Basic, refused both; 5079662431), so the guest call is made once
//! more with a body that never arrives: a body extractor waits and the token
//! check answers first, and a call that hangs reached its handler. A route
//! still unsettled is a failure unless `NO_TOKEN_READ` says why it reads no
//! token, and then it must answer a caller with no credential as it
//! answered the guest. Query and path extractors get a request they accept
//! (`FIXTURES`).
//!
//! Disarm check for that (5079662431, run once): with `admit_scope` letting
//! a guest through on `POST /pharos/remote/items` alone, this walk lists the
//! route as reached; the walk before it passed, both tokens answering 400.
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

/// A file's unreadable registrations: its path, how many `.route(` sites,
/// and the `(METHOD, pattern)` routes they register.
type Indirect = (&'static str, usize, &'static [(&'static str, &'static str)]);

/// Registrations the literal scan cannot read: a path held in a loop
/// variable, or a `web::resource(..)` whose methods are `.route(web::…())`
/// calls. Each file's count of such `.route(` sites outside its unit tests
/// is pinned
/// (`every_registration_is_in_the_walk`), so a new one fails the build until
/// its routes are listed here (5080808526).
const INDIRECT: &[Indirect] = &[
    (
        "src/api/jellyfin/items.rs",
        1,
        &[
            ("GET", "/users/{user_id}/items/{item_id}/intros"),
            ("GET", "/shows/upcoming"),
        ],
    ),
    (
        "src/api/jellyfin/user_images.rs",
        4,
        &[
            ("GET", "/userimage"),
            ("HEAD", "/userimage"),
            ("POST", "/userimage"),
            ("DELETE", "/userimage"),
            ("GET", "/users/{user_id}/images/{image_type}"),
            ("HEAD", "/users/{user_id}/images/{image_type}"),
            ("POST", "/users/{user_id}/images/{image_type}"),
            ("DELETE", "/users/{user_id}/images/{image_type}"),
            ("GET", "/users/{user_id}/images/{image_type}/{image_index}"),
            ("HEAD", "/users/{user_id}/images/{image_type}/{image_index}"),
            ("POST", "/users/{user_id}/images/{image_type}/{image_index}"),
            (
                "DELETE",
                "/users/{user_id}/images/{image_type}/{image_index}",
            ),
        ],
    ),
    (
        "src/app_links.rs",
        1,
        &[("GET", "/.well-known/assetlinks.json")],
    ),
    (
        "src/api/pharos/rpc/mod.rs",
        3,
        &[
            ("POST", "/pharos/session"),
            ("DELETE", "/pharos/session"),
            ("POST", "/pharos/guest/redeem"),
        ],
    ),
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
    // Sign-in: anonymous by design, the credential is the body. A guest
    // calling them is anyone signing in (with a stalled body they wait).
    ("POST", "/users/authenticatebyname"),
    ("POST", "/users/authenticatewithquickconnect"),
    ("POST", "/pharos/session"),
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

/// The scanned sources: `(path relative to the server crate, text)`.
fn sources() -> Vec<(String, String)> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&crate_dir.join("src"), &mut files);
    rust_files(&crate_dir.join("../pharos-sync/src"), &mut files);
    files
        .into_iter()
        .map(|file| {
            let text = std::fs::read_to_string(&file).unwrap();
            let rel = file
                .strip_prefix(crate_dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, text)
        })
        .collect()
}

fn literal_route() -> regex_lite::Regex {
    regex_lite::Regex::new(
        r#"\.route\(\s*"([^"]*)"\s*,\s*web::(get|post|put|delete|head|patch|route)\(\)"#,
    )
    .unwrap()
}

/// `(METHOD, pattern)` for every `.route("…", web::method())` in the
/// server and sync crates, with the `/dlna` and `/opds` scopes applied,
/// and every [`INDIRECT`] registration.
fn registered_routes() -> Vec<(String, String)> {
    let re = literal_route();
    let mut routes = Vec::new();
    for (path, source) in sources() {
        let prefix = if path.ends_with("src/dlna.rs") {
            "/dlna"
        } else if path.contains("src/api/opds/") {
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
    for (_, _, listed) in INDIRECT {
        for (m, p) in *listed {
            routes.push(((*m).to_owned(), (*p).to_owned()));
        }
    }
    routes.sort();
    routes.dedup();
    routes.retain(|(m, p)| !SKIPPED.contains(&(m.as_str(), p.as_str())));
    routes
}

/// Every `.route(` call the literal scan does not read is one [`INDIRECT`]
/// accounts for, file by file: a registration the walk cannot see fails
/// here rather than passing the walk unwalked (5080808526).
///
/// Disarm check (run once, went red): with the `items.rs` entry removed,
/// this names the file and its one unlisted site.
#[::core::prelude::v1::test]
fn every_registration_is_in_the_walk() {
    let re = literal_route();
    let mut found: Vec<(String, usize)> = sources()
        .into_iter()
        .filter_map(|(path, source)| {
            // Unit-test modules mount fixture servers, and other `.route(`
            // methods (a fake transport's), that the app never serves.
            let served = source.split("\n#[cfg(test)]").next().unwrap_or_default();
            let calls = served.matches(".route(").count();
            let literal = re.find_iter(served).count();
            (calls > literal).then(|| (path, calls - literal))
        })
        .collect();
    found.sort();
    let mut listed: Vec<(String, usize)> = INDIRECT
        .iter()
        .map(|(path, sites, _)| ((*path).to_owned(), *sites))
        .collect();
    listed.sort();
    assert_eq!(
        found, listed,
        "`.route(` sites the literal scan cannot read, by file: list their routes in INDIRECT"
    );
}

/// Every route-shaped path in an [`INDIRECT`] file's served code that no
/// literal `.route("…", web::…())` reads is one of the routes listed for
/// that file (CodeRabbit 5080808526): pinning the count of sites alone would
/// let a path added to an existing loop, or a changed `web::resource(..)`
/// path, go unwalked. A literal that only tests a URL (`contains("/…")`)
/// is not a registration.
#[::core::prelude::v1::test]
fn every_indirect_path_is_listed() {
    let re = literal_route();
    let path_literal = regex_lite::Regex::new(r#""(/[A-Za-z0-9_{}:./-]*)""#).unwrap();
    let sources = sources();
    let mut unlisted = Vec::new();
    for (file, _, listed) in INDIRECT {
        let (_, source) = sources
            .iter()
            .find(|(path, _)| path == file)
            .unwrap_or_else(|| panic!("{file} is in INDIRECT but not in the sources"));
        let served = source.split("\n#[cfg(test)]").next().unwrap_or_default();
        let read: Vec<std::ops::Range<usize>> = re.find_iter(served).map(|m| m.range()).collect();
        for m in path_literal.captures_iter(served) {
            let whole = m.get(0).unwrap();
            if read.iter().any(|r| r.contains(&whole.start())) {
                continue;
            }
            if served[..whole.start()].trim_end().ends_with("contains(") {
                continue;
            }
            let path = &m[1];
            if !listed.iter().any(|(_, p)| p.eq_ignore_ascii_case(path)) {
                unlisted.push(format!("{file}: {path}"));
            }
        }
    }
    assert!(
        unlisted.is_empty(),
        "paths registered where the literal scan cannot read them, missing from INDIRECT: {unlisted:#?}"
    );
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
        let name = name.to_ascii_lowercase();
        // A numeric segment gets a number, or its path extractor answers 404
        // before any token is looked at.
        out.push_str(if name.contains("index") || name == "n" {
            "0"
        } else if name.contains("id") {
            item
        } else {
            "x"
        });
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// How often a route whose guest answer differs from the baseline is tried
/// again before it counts as reached (see the walk's extractor race note).
const WALK_TRIES: usize = 4;

fn refused_by_scope(r: &Reply) -> bool {
    r.status == StatusCode::FORBIDDEN && r.body.contains("guest token may not call")
}

/// Routes that answer an extractor's error for every request the walk can
/// make, with the reason no token is involved.
const NO_TOKEN_READ: &[(&str, &str)] = &[
    // Fixture servers inside `src` unit tests (download, probe and
    // subtitle-fetch tests): matched by the scan, never mounted by the app.
    ("/download", "a unit-test fixture server"),
    ("/file/{n}", "a unit-test fixture server"),
    ("/finishes", "a unit-test fixture server"),
    ("/huge/chunked", "a unit-test fixture server"),
    ("/huge/declared", "a unit-test fixture server"),
    ("/known", "a unit-test fixture server"),
    ("/l", "a unit-test fixture server"),
    ("/login", "a unit-test fixture server"),
    ("/ping", "a unit-test fixture server"),
    ("/src/{key}", "a unit-test fixture server"),
    ("/subtitles", "a unit-test fixture server"),
    ("/Items/{id}/Images/Primary", "a unit-test fixture server"),
    // Anonymous by design: the secret is the credential.
    (
        "/quickconnect/connect",
        "the quick-connect secret is the credential",
    ),
    // A client's crash log, written to the server's log for anyone (the
    // Jellyfin shape); the handler reads only the client's name headers.
    (
        "/clientlog/document",
        "anonymous by design: a client's crash log",
    ),
    // Android's app-link check reads it unauthenticated; mounted only when
    // the server has a document, which the walk's app has not.
    (
        "/.well-known/assetlinks.json",
        "public: Android's app-link check",
    ),
    // User avatars are public (Jellyfin shape): no token is read.
    ("/userimage", "public avatars"),
    ("/users/{user_id}/images/{image_type}", "public avatars"),
    (
        "/users/{user_id}/images/{image_type}/{image_index}",
        "public avatars",
    ),
    // The token goes in the socket's hello, where `sync_resolver` admits a
    // Full token only (a guest's is refused there).
    ("/sync/v1/ws", "the token is read from the socket's hello"),
    // The cookie sign-out acts on the cookie the request carries, behind an
    // allowed Origin; it reads no header token.
    ("/pharos/session", "acts on its own cookie only"),
    // OPDS takes HTTP Basic with a per-user e-reader password, never a token.
    ("/opds", "HTTP Basic only"),
    ("/opds/", "HTTP Basic only"),
    // Public by design, the same for anyone (the Jellyfin shape, or the
    // server's own probes): no token is read.
    ("/", "public: the root redirect"),
    ("/backup", "public: an empty backup list stub"),
    ("/branding/configuration", "public: branding"),
    ("/branding/css", "public: branding"),
    ("/branding/css.css", "public: branding"),
    ("/getutctime", "public: the clock"),
    ("/healthz", "public: a probe"),
    ("/readyz", "public: a probe"),
    ("/info", "public: the build"),
    ("/metrics", "public: Prometheus scrape"),
    ("/playback/bitratetest", "public: bytes to time"),
    ("/quickconnect/enabled", "public: Quick Connect sign-in"),
    ("/quickconnect/initiate", "public: Quick Connect sign-in"),
    (
        "/system/configuration",
        "public: a fixed configuration stub",
    ),
    (
        "/system/endpoint",
        "public: says whether the caller is local",
    ),
    (
        "/system/info/storage",
        "public: the dashboard's fixed folder slots",
    ),
    ("/users/public", "public: the sign-in screen's user list"),
    ("/sessions/playing/ping", "public: a no-content stub"),
];

/// Routes whose query or path extractor refuses the walk's plain request
/// before any token is read: the request they accept, `{id}` filled as usual.
const FIXTURES: &[(&str, &str)] = &[
    (
        "/admin/cache/segments",
        "/admin/cache/segments?itemId=1&from=0",
    ),
    (
        "/admin/series-identity/search",
        "/admin/series-identity/search?Name=x",
    ),
    (
        "/admin/series-identity/show",
        "/admin/series-identity/show?SeriesId=x",
    ),
    (
        "/admin/series-identity/overrides/{id}",
        "/admin/series-identity/overrides/1",
    ),
    ("/system/logs/log", "/system/logs/log?name=x"),
    (
        "/items/{id}/remoteimages/download",
        "/items/{id}/remoteimages/download?type=Primary&imageUrl=x",
    ),
];

fn no_token_read(pattern: &str) -> bool {
    NO_TOKEN_READ.iter().any(|(p, _)| *p == pattern)
        // DLNA is mounted only when `[dlna]` is on, and the walk's app has it off.
        || pattern.starts_with("/dlna/")
        || pattern.starts_with("/opds/")
}

/// `method uri` with no credential at all.
fn anonymous(method: &str, uri: &str) -> test::TestRequest {
    test::TestRequest::default()
        .method(method.parse().unwrap())
        .uri(uri)
        .insert_header(("Content-Type", "application/json"))
        .set_payload("{}")
}

/// `method uri` with `token` and a body that never arrives: a body
/// extractor waits, so the token check answers first. A handler that runs
/// waits on the body too, so a call that times out (`None`) reached it.
macro_rules! send_stalled {
    ($app:expr, $method:expr, $uri:expr, $token:expr) => {{
        use actix_web::web::Bytes;
        use futures_util::stream::{self, Stream};
        use std::pin::Pin;
        let req = test::TestRequest::default()
            .method($method.parse().unwrap())
            .uri($uri)
            .insert_header(("X-Emby-Token", $token))
            .insert_header(("Content-Type", "application/json"))
            .insert_header(("Content-Length", "64"))
            .to_request();
        let never: Pin<Box<dyn Stream<Item = Result<Bytes, actix_web::error::PayloadError>>>> =
            Box::pin(stream::pending());
        let (req, _) = req.replace_payload(actix_web::dev::Payload::from(never));
        let call = test::try_call_service(&$app, req);
        match tokio::time::timeout(std::time::Duration::from_secs(2), call).await {
            Err(_) => None,
            Ok(Ok(resp)) => {
                let status = resp.status();
                let body = test::read_body(resp).await;
                Some(Reply {
                    status,
                    retry_after: None,
                    cache_control: None,
                    body: String::from_utf8_lossy(&body).into_owned(),
                })
            }
            Ok(Err(e)) => Some(Reply {
                status: e.as_response_error().status_code(),
                retry_after: None,
                cache_control: None,
                body: e.to_string(),
            }),
        }
    }};
}

/// `pharos_token_scope_refused_total{scope="guest"}` so far.
fn guest_scope_refusals(snapshotter: &pharos_test_metrics::CumulativeSnapshotter) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(k, ..)| {
            let key = k.key();
            key.name() == "pharos_token_scope_refused_total"
                && key
                    .labels()
                    .any(|l| l.key() == "scope" && l.value() == "guest")
        })
        .map(|(.., v)| match v {
            metrics_util::debugging::DebugValue::Counter(n) => n,
            other => panic!("{other:?}"),
        })
        .sum()
}

#[actix_web::test]
async fn a_guest_token_reaches_no_route_off_its_allowlist() {
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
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
    let mut inconclusive = Vec::new();
    for (method, pattern) in &routes {
        if on_adr_allowlist(method, pattern) {
            allowed += 1;
            continue;
        }
        let uri = FIXTURES
            .iter()
            .find(|(p, _)| p == pattern)
            .map_or(pattern.as_str(), |(_, f)| *f);
        let uri = concrete(uri, &item);
        // actix runs a handler's extractors concurrently, so a body or
        // query extractor can fail (400) before the token resolves. Only the
        // scope check seen running settles a route (see the module note).
        let mut guest_seen = Vec::new();
        let mut baseline_seen = Vec::new();
        let mut settled = false;
        for _ in 0..WALK_TRIES {
            let before = guest_scope_refusals(&snapshotter);
            let as_guest = send!(app, with_token(method, &uri, &token));
            if refused_by_scope(&as_guest) || guest_scope_refusals(&snapshotter) > before {
                settled = true;
                break;
            }
            let unknown = send!(app, with_token(method, &uri, &nobody));
            guest_seen.push(as_guest.status);
            baseline_seen.push(unknown.status);
        }
        if settled {
            continue;
        }
        let line =
            format!("{method} {pattern}: guest {guest_seen:?} vs disabled user {baseline_seen:?}");
        if !guest_seen.iter().all(|g| baseline_seen.contains(g)) {
            reached.push(line);
            continue;
        }
        // The same answer for both proves nothing on its own: an extractor
        // may have failed first, or a route checking another credential
        // (OPDS's Basic) refused both (5079662431). Take the body extractor
        // out of the race; only the scope check seen running, or a route
        // listed as reading no token, settles it.
        let before = guest_scope_refusals(&snapshotter);
        let stalled = send_stalled!(app, method.as_str(), &uri, token.as_str());
        if let Some(r) = &stalled {
            if refused_by_scope(r) || guest_scope_refusals(&snapshotter) > before {
                continue;
            }
        }
        // A route listed as reading no token must answer a caller with no
        // credential as it answered the guest, or the listing is wrong.
        if no_token_read(pattern) {
            let anon = send!(app, anonymous(method, &uri));
            if !guest_seen.contains(&anon.status) {
                reached.push(format!(
                    "{line}; listed as reading no token, yet no credential gets {}",
                    anon.status
                ));
            }
            continue;
        }
        match stalled {
            None => reached.push(format!("{line}; with a stalled body the handler ran")),
            Some(r) => inconclusive.push(format!("{line}; stalled body {}", r.status)),
        }
    }
    assert!(
        reached.is_empty(),
        "a guest token reached {} routes off its allowlist:\n{}",
        reached.len(),
        reached.join("\n")
    );
    assert!(
        inconclusive.is_empty(),
        "the scope check was not seen running on {} routes: give the walk a \
         request they accept (FIXTURES), or say why no token is read \
         (NO_TOKEN_READ)\n{}",
        inconclusive.len(),
        inconclusive.join("\n")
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
