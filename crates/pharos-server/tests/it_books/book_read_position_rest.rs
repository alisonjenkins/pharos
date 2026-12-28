//! Spec 051 FR-105: a book's reading place over REST
//! (`GET`/`POST /Items/{id}/ReadPosition`), as the Kobo app sends it. The
//! newest reading wins across devices, the end marks the book read, and a
//! film or a series is refused (V1573).

use actix_web::{http::StatusCode, test, web, App};
use pharos_core::{
    BookFormat, BookMeta, MediaItem, MediaKind, MediaProbe, MediaStore, SecretString, TokenStore,
    UserId, UserPolicy, UserRecord, UserStore,
};
use pharos_server::{
    api::jellyfin,
    auth::BuiltinAuth,
    middleware::LowercasePath,
    state::{AppState, Stores},
};

async fn seed() -> (web::Data<AppState>, String, UserId) {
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
    let token = stores.issue(uid, "t").await.unwrap();

    stores
        .put(MediaItem {
            id: 42,
            path: "/media/Books/book-a.epub".into(),
            title: "Book A".into(),
            kind: MediaKind::Book,
            book: Some(BookMeta {
                format: BookFormat::Epub,
                author: Some("Author A".into()),
                ..Default::default()
            }),
            probe: MediaProbe {
                size_bytes: Some(1_234_567),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();

    // A film alongside, so every assertion below is shown to be about BOOKS
    // rather than about progress reporting having broken for everything.
    stores
        .put(MediaItem {
            id: 43,
            path: "/media/Movies/film-a.mkv".into(),
            title: "Film A".into(),
            kind: MediaKind::Movie,
            probe: MediaProbe {
                duration_ms: Some(7_020_000),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();

    let state = web::Data::new(AppState::new(stores, "srv".into()));
    (state, token.0.expose().to_string(), uid)
}

fn app(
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

macro_rules! auth_header {
    ($token:expr) => {
        (
            "X-Emby-Authorization",
            format!(
                "MediaBrowser Client=\"t\", Device=\"d\", DeviceId=\"i\", Version=\"1\", Token=\"{}\"",
                $token
            ),
        )
    };
}

const BOOK: &str = "0000000000000000000000000000002a";
const FILM: &str = "0000000000000000000000000000002b";

/// POSTs `body` for `id`: the status and the JSON answer (null when none).
macro_rules! post {
    ($app:expr, $token:expr, $id:expr, $body:expr $(,)?) => {{
        let resp = test::call_service(
            $app,
            test::TestRequest::post()
                .uri(&format!("/Items/{}/ReadPosition", $id))
                .insert_header(auth_header!($token))
                .set_json($body)
                .to_request(),
        )
        .await;
        let status = resp.status();
        let bytes = test::read_body(resp).await;
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, json)
    }};
}

/// V1573. Disarm check: with the route not registered, every call is 404.
#[actix_web::test]
async fn a_kobo_place_round_trips_and_the_newest_wins() {
    let (state, token, _) = seed().await;
    let app = test::init_service(app(state)).await;

    let get = test::call_service(
        &app,
        test::TestRequest::get()
            .uri(&format!("/Items/{BOOK}/ReadPosition"))
            .insert_header(auth_header!(&token))
            .to_request(),
    )
    .await;
    assert_eq!(get.status(), StatusCode::NO_CONTENT, "nothing read yet");

    // Two minutes ago, so neither reading is clamped to the server's now.
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
        - 120_000;
    let (status, body) = post!(
        &app,
        &token,
        BOOK,
        serde_json::json!({"Locator": "kobo1:40:300", "Fraction": 0.4, "ReadAt": now})
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["Stored"], true);
    assert_eq!(body["Locator"], "kobo1:40:300");

    // An older reading from another device is answered with the kept place.
    let (_, body) = post!(
        &app,
        &token,
        BOOK,
        serde_json::json!({"Locator": "epub1:2:0", "Fraction": 0.1, "ReadAt": now - 60_000}),
    );
    assert_eq!(body["Stored"], false);
    assert_eq!(body["Locator"], "kobo1:40:300");

    let get = test::call_service(
        &app,
        test::TestRequest::get()
            .uri(&format!("/Items/{BOOK}/ReadPosition"))
            .insert_header(auth_header!(&token))
            .to_request(),
    )
    .await;
    let body: serde_json::Value = test::read_body_json(get).await;
    assert_eq!(body["Locator"], "kobo1:40:300");
    assert_eq!(body["Played"], false);

    // The end marks it read.
    let (_, body) = post!(
        &app,
        &token,
        BOOK,
        serde_json::json!({"Locator": "kobo1:100:100", "Fraction": 1.0, "ReadAt": now + 1_000}),
    );
    assert_eq!(body["Played"], true);
}

#[actix_web::test]
async fn a_film_or_a_series_is_refused() {
    let (state, token, _) = seed().await;
    let app = test::init_service(app(state)).await;
    let place = serde_json::json!({"Locator": "kobo1:1:1", "Fraction": 0.5});
    assert_eq!(
        post!(&app, &token, FILM, place.clone()).0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post!(&app, &token, "series-not-a-real-id", place.clone()).0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post!(
            &app,
            &token,
            BOOK,
            serde_json::json!({"Locator": "", "Fraction": 0.5})
        )
        .0,
        StatusCode::BAD_REQUEST
    );
}
