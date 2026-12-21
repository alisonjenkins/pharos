//! ADR 0172 / V1618–V1619: `/.well-known/assetlinks.json` is served from
//! config to anyone, the same bytes whatever the request carries, and is
//! absent (404) when no app is configured.

use actix_web::{http::header, test, App};
use pharos_server::app_links::{AndroidApp, AppLinksConfig, PATH};
use pharos_server::{config::NativeApiConfig, middleware::LowercasePath, router};

fn config() -> AppLinksConfig {
    AppLinksConfig {
        android: vec![AndroidApp {
            package: "com.example.pharos.phone".into(),
            sha256_cert_fingerprints: vec![["ab"; 32].join(":")],
        }],
    }
}

/// The production composition: the document beside the core routes.
macro_rules! app {
    ($doc:expr) => {
        test::init_service(
            App::new()
                .wrap(LowercasePath)
                .configure(pharos_server::app_links::configure($doc))
                .configure(router::configure_app(
                    None,
                    NativeApiConfig::default(),
                    pharos_server::api::pharos::rpc::limits::ConnectionLimits::default(),
                )),
        )
        .await
    };
}

#[actix_web::test]
async fn the_document_is_public_json_from_config() {
    let app = app!(config().render());
    let resp = test::call_service(&app, test::TestRequest::get().uri(PATH).to_request()).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    let cache = resp
        .headers()
        .get(header::CACHE_CONTROL)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        cache.contains("public") && cache.contains("max-age=3600"),
        "{cache}"
    );
    let body: serde_json::Value = serde_json::from_slice(&test::read_body(resp).await).unwrap();
    assert_eq!(
        body[0]["target"]["package_name"],
        "com.example.pharos.phone"
    );
    assert_eq!(
        body[0]["target"]["sha256_cert_fingerprints"][0],
        ["AB"; 32].join(":")
    );
    assert_eq!(body.as_array().unwrap().len(), 1);
}

/// V1618: a credential, a query or a cookie changes nothing; the answer is
/// the boot-rendered bytes.
#[actix_web::test]
async fn the_request_does_not_shape_the_answer() {
    let app = app!(config().render());
    let plain =
        test::call_and_read_body(&app, test::TestRequest::get().uri(PATH).to_request()).await;
    let dressed = test::call_and_read_body(
        &app,
        test::TestRequest::get()
            .uri(&format!("{PATH}?user=someone&id=1"))
            .insert_header((header::AUTHORIZATION, "MediaBrowser Token=\"x\""))
            .insert_header((header::COOKIE, "pharos_token=x"))
            .to_request(),
    )
    .await;
    assert_eq!(plain, dressed);
    assert_eq!(plain, config().render().unwrap());
}

/// V1619: nothing configured, nothing claimed.
#[actix_web::test]
async fn unconfigured_the_path_is_not_found() {
    let app = app!(AppLinksConfig::default().render());
    let resp = test::call_service(&app, test::TestRequest::get().uri(PATH).to_request()).await;
    assert_eq!(resp.status(), 404);
}

#[actix_web::test]
async fn only_get_is_answered() {
    let app = app!(config().render());
    let resp = test::call_service(&app, test::TestRequest::post().uri(PATH).to_request()).await;
    assert_ne!(resp.status(), 200);
}
