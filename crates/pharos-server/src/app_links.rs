//! Android App Links (spec 051 FR-603, ADR 0172): the public
//! `/.well-known/assetlinks.json` document that lets the phone app open this
//! server's invite and title links itself instead of the browser.
//!
//! Android fetches the document once per install, without credentials, and
//! trusts the app for this host only when the app's package name and signing
//! certificate appear in it. So the document is public by necessity, and it
//! carries nothing else: no user, no item, no library detail. It is rendered
//! once at boot from `[server.app_links]` and served as the same bytes on
//! every request; no request input reaches it (V1618).
//!
//! With no app listed the route is not registered at all and the path falls
//! through to the server's 404, so a server that ships no app claims none
//! (V1619).

use actix_web::http::header::{CacheControl, CacheDirective, ContentType};
use actix_web::{web, HttpResponse};
use serde::{Deserialize, Serialize};

/// Where Android looks for the document (Digital Asset Links).
pub const PATH: &str = "/.well-known/assetlinks.json";

/// The one relation an App Link needs.
const RELATION: &str = "delegate_permission/common.handle_all_urls";

/// How long a client may keep the document: an hour, so a new signing key
/// listed in config reaches a re-verifying phone the same day.
const MAX_AGE_SECS: u32 = 3600;

/// `[server.app_links]` — the apps allowed to open this server's links.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct AppLinksConfig {
    /// One entry per Android app, e.g.
    /// `[[server.app_links.android]]` with `package` and
    /// `sha256_cert_fingerprints`. Empty (the default) serves no document.
    #[serde(default)]
    pub android: Vec<AndroidApp>,
}

/// One Android app and the certificates its builds are signed with.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct AndroidApp {
    /// The application id, e.g. `com.example.pharos.phone`.
    pub package: String,
    /// SHA-256 digests of the signing certificates: 32 bytes as 64 hex
    /// digits, either as `apksigner verify --print-certs` prints them (no
    /// separators) or as `keytool -list` does (colon-separated pairs). List
    /// the upload key and, for a store-signed build, the store's key too. Case
    /// does not matter; the document carries uppercase colon-separated pairs,
    /// the form Android compares.
    pub sha256_cert_fingerprints: Vec<String>,
}

/// Why `[server.app_links]` was refused, naming the value at fault.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AppLinksError {
    #[error("android[{index}].package {value:?} is not an application id (dot-separated letters, digits and _)")]
    Package { index: usize, value: String },
    #[error("android[{index}] ({package}) lists no sha256_cert_fingerprints")]
    NoFingerprint { index: usize, package: String },
    #[error(
        "android[{index}] ({package}) fingerprint {value:?} is not a SHA-256 digest (64 hex digits, optionally as colon-separated pairs)"
    )]
    Fingerprint {
        index: usize,
        package: String,
        value: String,
    },
}

impl AppLinksConfig {
    /// Checks every entry, so a typo fails the boot instead of shipping a
    /// document Android silently ignores.
    pub fn validate(&self) -> Result<(), AppLinksError> {
        for (index, app) in self.android.iter().enumerate() {
            if !is_application_id(&app.package) {
                return Err(AppLinksError::Package {
                    index,
                    value: app.package.clone(),
                });
            }
            if app.sha256_cert_fingerprints.is_empty() {
                return Err(AppLinksError::NoFingerprint {
                    index,
                    package: app.package.clone(),
                });
            }
            if let Some(bad) = app
                .sha256_cert_fingerprints
                .iter()
                .find(|f| normalise_fingerprint(f).is_none())
            {
                return Err(AppLinksError::Fingerprint {
                    index,
                    package: app.package.clone(),
                    value: bad.clone(),
                });
            }
        }
        Ok(())
    }

    /// The document's bytes, or `None` when no app is listed. Call after
    /// [`validate`](Self::validate); an entry that would not validate is left
    /// out rather than served half-formed.
    pub fn render(&self) -> Option<web::Bytes> {
        let statements: Vec<Statement<'_>> = self
            .android
            .iter()
            .filter(|app| is_application_id(&app.package))
            .filter_map(|app| {
                let prints: Option<Vec<String>> = app
                    .sha256_cert_fingerprints
                    .iter()
                    .map(|f| normalise_fingerprint(f))
                    .collect();
                let prints = prints.filter(|p| !p.is_empty())?;
                Some(Statement {
                    relation: [RELATION],
                    target: Target {
                        namespace: "android_app",
                        package_name: &app.package,
                        sha256_cert_fingerprints: prints,
                    },
                })
            })
            .collect();
        if statements.is_empty() {
            return None;
        }
        serde_json::to_vec(&statements).ok().map(web::Bytes::from)
    }
}

#[derive(Serialize)]
struct Statement<'a> {
    relation: [&'static str; 1],
    target: Target<'a>,
}

#[derive(Serialize)]
struct Target<'a> {
    namespace: &'static str,
    package_name: &'a str,
    sha256_cert_fingerprints: Vec<String>,
}

/// An Android application id: two or more dot-separated segments, each a
/// letter followed by letters, digits or `_`.
fn is_application_id(s: &str) -> bool {
    let mut segments = 0;
    for segment in s.split('.') {
        let mut chars = segment.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !first.is_ascii_alphabetic() || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
        segments += 1;
    }
    segments >= 2
}

/// `ab:CD:…` (32 pairs) or `abCD…` (64 digits, as apksigner prints it) →
/// `AB:CD:…`; anything else → `None`.
fn normalise_fingerprint(s: &str) -> Option<String> {
    let s = s.trim();
    let digits: String = if s.contains(':') {
        let pairs: Vec<&str> = s.split(':').collect();
        if pairs.len() != 32 || pairs.iter().any(|p| p.len() != 2) {
            return None;
        }
        pairs.concat()
    } else {
        s.to_owned()
    };
    if digits.len() != 64 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let upper = digits.to_ascii_uppercase();
    let pairs: Vec<&str> = (0..32)
        .filter_map(|i| upper.get(i * 2..i * 2 + 2))
        .collect();
    Some(pairs.join(":"))
}

/// Mounts [`PATH`] when there is a document; otherwise nothing, and the path
/// 404s as any unknown path does (V1619).
pub fn configure(doc: Option<web::Bytes>) -> impl FnOnce(&mut web::ServiceConfig) {
    move |cfg| {
        if let Some(doc) = doc {
            cfg.app_data(web::Data::new(Document(doc)))
                .route(PATH, web::get().to(serve));
        }
    }
}

/// The rendered document, as shared app data.
struct Document(web::Bytes);

/// The same bytes for every caller: no credential is read and nothing from
/// the request shapes the answer (V1618).
async fn serve(doc: web::Data<Document>) -> HttpResponse {
    HttpResponse::Ok()
        .content_type(ContentType::json())
        .insert_header(CacheControl(vec![
            CacheDirective::Public,
            CacheDirective::MaxAge(MAX_AGE_SECS),
        ]))
        .body(doc.0.clone())
}

/// Boot line saying whether the document is served and for which apps, so a
/// phone that will not verify can be told from a server that offers nothing.
pub fn log_boot(cfg: &AppLinksConfig, served: bool) {
    let packages: Vec<&str> = cfg.android.iter().map(|a| a.package.as_str()).collect();
    let fingerprints: usize = cfg
        .android
        .iter()
        .map(|a| a.sha256_cert_fingerprints.len())
        .sum();
    if served {
        tracing::info!(
            path = PATH,
            packages = ?packages,
            fingerprints,
            "app links: serving the asset links document"
        );
    } else {
        tracing::info!(
            path = PATH,
            reason = "no [server.app_links] android entry",
            "app links: off, the path answers 404"
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const PRINT: &str = "14:6d:e9:83:c5:73:06:50:d8:ee:b9:95:2f:34:fc:64:16:a0:83:42:e6:1d:be:a8:8a:04:96:b2:3f:cf:44:e5";

    fn app(package: &str, prints: &[&str]) -> AndroidApp {
        AndroidApp {
            package: package.into(),
            sha256_cert_fingerprints: prints.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn nothing_listed_renders_nothing() {
        let cfg = AppLinksConfig::default();
        assert!(cfg.validate().is_ok());
        assert!(cfg.render().is_none());
    }

    #[test]
    fn the_document_names_the_package_and_the_uppercased_print() {
        let cfg = AppLinksConfig {
            android: vec![app("com.example.pharos.phone", &[PRINT])],
        };
        cfg.validate().unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&cfg.render().unwrap()).unwrap();
        assert_eq!(
            doc,
            serde_json::json!([{
                "relation": ["delegate_permission/common.handle_all_urls"],
                "target": {
                    "namespace": "android_app",
                    "package_name": "com.example.pharos.phone",
                    "sha256_cert_fingerprints": [PRINT.to_ascii_uppercase()],
                }
            }])
        );
    }

    #[test]
    fn a_bad_package_is_refused_by_name() {
        for bad in ["phone", "com..x", "com.1x", "com.x-y", ""] {
            let cfg = AppLinksConfig {
                android: vec![app(bad, &[PRINT])],
            };
            assert_eq!(
                cfg.validate(),
                Err(AppLinksError::Package {
                    index: 0,
                    value: bad.into()
                }),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_bad_fingerprint_is_refused_with_its_value() {
        let short = &PRINT[..PRINT.len() - 3];
        let no_colons = PRINT.replace(':', "");
        let short_digits = &no_colons[..62];
        let odd_split = format!("{}:{}", &no_colons[..3], &no_colons[3..]);
        for bad in [short, short_digits, odd_split.as_str(), "zz", ""] {
            let cfg = AppLinksConfig {
                android: vec![app("com.example.app", &[PRINT, bad])],
            };
            assert_eq!(
                cfg.validate(),
                Err(AppLinksError::Fingerprint {
                    index: 0,
                    package: "com.example.app".into(),
                    value: bad.into()
                }),
                "{bad}"
            );
        }
    }

    /// apksigner prints the digest without separators; it is accepted and
    /// served in the colon-separated form Android compares.
    #[test]
    fn an_apksigner_digest_is_served_as_pairs() {
        let digits = PRINT.replace(':', "");
        let cfg = AppLinksConfig {
            android: vec![app("com.example.app", &[digits.as_str()])],
        };
        cfg.validate().unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&cfg.render().unwrap()).unwrap();
        assert_eq!(
            doc[0]["target"]["sha256_cert_fingerprints"][0],
            PRINT.to_ascii_uppercase()
        );
    }

    #[test]
    fn an_app_without_a_print_is_refused() {
        let cfg = AppLinksConfig {
            android: vec![app("com.example.app", &[])],
        };
        assert!(matches!(
            cfg.validate(),
            Err(AppLinksError::NoFingerprint { index: 0, .. })
        ));
        assert!(cfg.render().is_none());
    }
}
