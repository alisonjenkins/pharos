//! Links the phone app was opened with (spec 051 FR-603, ADR 0172).
//!
//! A Together invite or a title link to the app's own server opens in the
//! app, on that page, when the app is signed in there; otherwise it goes to
//! the browser, as it would without the app (FR-603: signed out, the browser
//! is where the link can still work). The host (the phone app) hands the
//! link over through [`LinkHost`]; nothing here is Android-specific, so the
//! decision is tested on the host.
//!
//! The link activity is exported, so another app can hand it any `https`
//! link directly, unverified. Only a link to the app's server or the
//! server the build's link filter names is acted on; any other is dropped
//! (`verdict=refused`), never opened in the browser on another app's behalf.
//!
//! Every verdict is logged as `ui_action link_opened from=… verdict=…
//! reason=…`, the refusals with the value that decided them (ODD).

use std::sync::OnceLock;

use super::route::{Route, MOUNT};

/// What the host app provides. Registered once, before the UI launches.
#[derive(Clone, Copy)]
pub struct LinkHost {
    /// The link the app was last opened with, taken so it is acted on once.
    pub take: fn() -> Option<String>,
    /// Whether this device holds a sign-in for the app's server.
    pub signed_in: fn() -> bool,
    /// The server the app talks to, e.g. `https://media.example`.
    pub server: fn() -> String,
    /// The server whose links the build's filter claims (the manifest's
    /// host), which a verified link always names.
    pub link_server: &'static str,
    /// Opens `url` in a browser, never back in this app.
    pub open_in_browser: fn(&str) -> Result<(), String>,
}

static HOST: OnceLock<LinkHost> = OnceLock::new();

/// Called once by the host app before the UI launches.
pub fn register(host: LinkHost) -> Result<(), super::ports::AlreadyRegistered> {
    HOST.set(host).map_err(|_| super::ports::AlreadyRegistered)
}

/// What becomes of a link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Show this page in the app: the path, its query kept (a link with a
    /// time carries it there), and the route it parses to.
    Open { path: String, route: Route },
    /// Hand the link to a browser.
    Browser,
    /// Drop it: no verified link names this server, so another app sent it.
    Refused,
}

/// Pages a shared link can name: what Share and the invite produce, and
/// the item pages beside a title. Anything else (settings, sign-in) is not
/// a page somebody sends, so the browser gets it.
fn linkable(route: &Route) -> bool {
    matches!(
        route,
        Route::Title(_)
            | Route::Browse(_)
            | Route::Watch(_)
            | Route::Read(_)
            | Route::Person(_)
            | Route::Together
            | Route::TogetherGroup(_)
    )
}

/// The verdict for `url` and why; `reason` is a bounded label. `server` is
/// the app's, `link_server` the one the build's link filter names.
pub fn decide(
    url: &str,
    server: &str,
    link_server: &str,
    signed_in: bool,
) -> (Verdict, &'static str) {
    let Some(rest) = path_on(url, server) else {
        // A verified link names the build's server; the app may since have
        // been pointed at another one, and the browser still opens it.
        return match path_on(url, link_server) {
            Some(_) => (Verdict::Browser, "other_server"),
            None => (Verdict::Refused, "foreign_link"),
        };
    };
    let bare = rest.split(['?', '#']).next().unwrap_or_default();
    let mount = format!("{MOUNT}/");
    if !bare.to_ascii_lowercase().starts_with(&mount) {
        return (Verdict::Browser, "outside_app");
    }
    let route = Route::parse(rest);
    if !linkable(&route) {
        return (Verdict::Browser, "not_a_link_page");
    }
    if !signed_in {
        return (Verdict::Browser, "signed_out");
    }
    // Without its fragment: the app's history has no use for one.
    let path = rest.split('#').next().unwrap_or_default().to_owned();
    (Verdict::Open { path, route }, "signed_in")
}

/// The path of `url` (from its `/`) when `url` is on `origin`: the same
/// scheme and authority, compared without case. The default `https` port is
/// the same origin whether spelled out (`:443`) or not, on either side, as
/// the manifest's link filter (which has no port) claims both; any other
/// port, or a longer host, is another origin.
fn path_on<'a>(url: &'a str, origin: &str) -> Option<&'a str> {
    let (url_origin, rest) = split_origin(url)?;
    let (want, tail) = split_origin(origin.trim_end_matches('/'))?;
    (tail.is_empty() && url_origin == want && rest.starts_with('/')).then_some(rest)
}

/// `scheme://authority` of `s`, lowercased and with a default `https` port
/// dropped, and the rest of `s` after it.
fn split_origin(s: &str) -> Option<(String, &str)> {
    let at = s.find("://")?;
    let scheme = s[..at].to_ascii_lowercase();
    let after = &s[at + 3..];
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let mut authority = after[..end].to_ascii_lowercase();
    if scheme == "https" {
        if let Some(bare) = authority.strip_suffix(":443") {
            authority = bare.to_owned();
        }
    }
    if authority.is_empty() {
        return None;
    }
    Some((format!("{scheme}://{authority}"), &after[end..]))
}

/// Takes the host's pending link, if any, and acts on it: returns the path
/// to show when the app should open the page itself, after sending any
/// other link to the browser. `from` says when it was asked (`start`,
/// `shown`), for the log.
pub fn take(from: &str) -> Option<String> {
    let host = HOST.get()?;
    let url = (host.take)()?;
    let server = (host.server)();
    let signed_in = (host.signed_in)();
    let (verdict, reason) = decide(&url, &server, host.link_server, signed_in);
    // The link's origin and the page it names, not the link itself: an
    // invite's group id lets its holder in.
    let origin = origin_of(&url);
    let names = path_of(&url).map_or("none", |p| Route::parse(p).name());
    match verdict {
        Verdict::Open { path, route } => {
            super::platform::info(&format!(
                "pharos: ui_action link_opened from={from} verdict=open reason={reason} route={}",
                route.name()
            ));
            Some(path)
        }
        Verdict::Refused => {
            super::platform::warn(&format!(
                "pharos: ui_action link_opened from={from} verdict=refused reason={reason} link_origin={origin} names={names} server={server} link_server={}",
                host.link_server
            ));
            None
        }
        Verdict::Browser => {
            match (host.open_in_browser)(&url) {
                Ok(()) => super::platform::info(&format!(
                    "pharos: ui_action link_opened from={from} verdict=browser reason={reason} link_origin={origin} names={names} server={server}"
                )),
                Err(e) => super::platform::warn(&format!(
                    "pharos: ui_action link_opened from={from} verdict=failed reason={reason} link_origin={origin} names={names} server={server} error={e}"
                )),
            }
            None
        }
    }
}

/// `scheme://host[:port]` of `url`, or all of it when it has no path.
fn origin_of(url: &str) -> &str {
    let after_scheme = url.find("://").map_or(0, |at| at + 3);
    match url[after_scheme..].find('/') {
        Some(at) => &url[..after_scheme + at],
        None => url,
    }
}

/// The path (query included) of `url`, when it has one.
fn path_of(url: &str) -> Option<&str> {
    let origin = origin_of(url);
    url.get(origin.len()..).filter(|p| p.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = "https://media.example";
    const BUILT_FOR: &str = "https://built.example";

    fn opens(url: &str) -> Option<(String, &'static str)> {
        match decide(url, SERVER, BUILT_FOR, true) {
            (Verdict::Open { path, route }, _) => Some((path, route.name())),
            _ => None,
        }
    }

    /// FR-901: before a server is chosen the app's server is empty, which
    /// no link names, so a link to the build's server opens in a browser.
    #[test]
    fn with_no_server_chosen_a_link_opens_in_a_browser() {
        let (verdict, reason) = decide(
            "https://media.example/ui/watch/7",
            "",
            "https://media.example",
            true,
        );
        assert_eq!((verdict, reason), (Verdict::Browser, "other_server"));
        let (verdict, _) = decide("https://media.example/ui/watch/7", "", "", true);
        assert_eq!(verdict, Verdict::Refused);
    }

    #[test]
    fn an_invite_opens_its_group() {
        assert_eq!(
            opens("https://media.example/ui/together/ab-12_c"),
            Some(("/ui/together/ab-12_c".into(), "together_group"))
        );
    }

    #[test]
    fn a_title_link_keeps_its_query_and_drops_its_fragment() {
        let id = "4721";
        let Some((path, name)) = opens(&format!("https://MEDIA.example/ui/title/{id}?t=95#x"))
        else {
            panic!("a title link opens");
        };
        assert_eq!(path, format!("/ui/title/{id}?t=95"));
        assert_eq!(name, "title");
    }

    #[test]
    fn the_browser_gets_what_the_app_should_not_open() {
        let cases = [
            (
                "https://built.example/ui/together/abc",
                true,
                "other_server",
            ),
            ("https://media.example/web/index.html", true, "outside_app"),
            (
                "https://media.example/ui/settings/account",
                true,
                "not_a_link_page",
            ),
            (
                "https://media.example/ui/title/not-an-id",
                true,
                "not_a_link_page",
            ),
            ("https://media.example/ui/together/abc", false, "signed_out"),
        ];
        for (url, signed_in, want) in cases {
            assert_eq!(
                decide(url, SERVER, BUILT_FOR, signed_in),
                (Verdict::Browser, want),
                "{url}"
            );
        }
    }

    /// The link activity is exported: a link no verified flow would bring
    /// (another host, a look-alike host, a port, plain http) is dropped, not
    /// opened in the browser on another app's behalf.
    #[test]
    fn a_link_for_neither_server_is_refused() {
        for url in [
            "https://other.example/ui/together/abc",
            "https://media.example.evil/ui/together/abc",
            "https://built.example.evil/ui/title/4721",
            "https://media.example:8443/ui/together/abc",
            "http://media.example/ui/together/abc",
            "https://media.example",
        ] {
            for signed_in in [true, false] {
                assert_eq!(
                    decide(url, SERVER, BUILT_FOR, signed_in),
                    (Verdict::Refused, "foreign_link"),
                    "{url}"
                );
            }
        }
    }

    /// The link filter has no port, so Android hands over a link that spells
    /// out `:443`; it is the same origin and opens.
    #[test]
    fn the_default_https_port_is_the_same_origin() {
        assert_eq!(
            opens("https://media.example:443/ui/together/abc"),
            Some(("/ui/together/abc".into(), "together_group"))
        );
        assert_eq!(
            decide(
                "https://built.example:443/ui/together/abc",
                SERVER,
                BUILT_FOR,
                true
            ),
            (Verdict::Browser, "other_server")
        );
        // The other way round: the server is configured with `:443`.
        assert_eq!(
            decide(
                "https://media.example/ui/together/abc",
                "https://media.example:443",
                "https://built.example:443/",
                true
            )
            .1,
            "signed_in"
        );
        assert_eq!(
            decide(
                "https://built.example/ui/together/abc",
                SERVER,
                "https://built.example:443",
                true
            ),
            (Verdict::Browser, "other_server")
        );
        assert_eq!(
            decide(
                "https://media.example/ui/together/abc",
                "https://media.example:8443",
                BUILT_FOR,
                true
            ),
            (Verdict::Refused, "foreign_link")
        );
        assert_eq!(
            decide(
                "https://media.example:4430/ui/together/abc",
                SERVER,
                BUILT_FOR,
                true
            ),
            (Verdict::Refused, "foreign_link")
        );
    }

    #[test]
    fn the_log_names_the_origin_not_the_link() {
        let url = "https://media.example:8443/ui/together/secret";
        assert_eq!(origin_of(url), "https://media.example:8443");
        assert_eq!(path_of(url), Some("/ui/together/secret"));
        assert_eq!(path_of("https://media.example"), None);
    }

    #[test]
    fn a_trailing_slash_on_the_server_is_ignored() {
        let (verdict, _) = decide(
            "https://media.example/ui/together",
            "https://media.example/",
            BUILT_FOR,
            true,
        );
        assert!(matches!(
            verdict,
            Verdict::Open {
                route: Route::Together,
                ..
            }
        ));
    }
}
