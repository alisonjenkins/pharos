//! Spec 051 FR-502 (V1588): the Kobo searches its Books, Music and
//! Audiobooks grids with `searchTerm` on `/Users/{userId}/Items`, by title
//! and by author. A book's author and an album's artist are matched as its
//! title is, every word in any field, and an album found by one track keeps
//! all its tracks.

use actix_web::{test, web, App};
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
    for (id, title, author) in [
        (51, "Synthetic Voyage", "Author Alpha"),
        (52, "Synthetic Harbour", "Author Beta"),
    ] {
        stores
            .put(MediaItem {
                id,
                path: format!("/media/Books/{title}.epub").into(),
                title: title.into(),
                kind: MediaKind::Book,
                book: Some(BookMeta {
                    format: BookFormat::Epub,
                    author: Some(author.into()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    // Two albums; the second has one track by a guest artist.
    for (id, album, album_artist, artist) in [
        (61, "Synthetic Tides", "Band Gamma", "Band Gamma"),
        (62, "Synthetic Tides", "Band Gamma", "Band Gamma"),
        (63, "Synthetic Dunes", "Band Delta", "Band Delta"),
        (64, "Synthetic Dunes", "Band Delta", "Guest Epsilon"),
    ] {
        stores
            .put(MediaItem {
                id,
                path: format!("/media/Music/{album}/{id}.mp3").into(),
                title: format!("Track {id}"),
                kind: MediaKind::Audio,
                probe: MediaProbe {
                    album: Some(album.into()),
                    album_artist: Some(album_artist.into()),
                    artist: Some(artist.into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let state = web::Data::new(AppState::new(stores, "srv".into()));
    (state, token.0.expose().to_string(), uid)
}

/// The names in the reply, and its total.
async fn names(state: &web::Data<AppState>, token: &str, uri: &str) -> (Vec<String>, u64) {
    let app = test::init_service(
        App::new()
            .app_data(state.clone())
            .wrap(LowercasePath)
            .configure(jellyfin::configure),
    )
    .await;
    let req = test::TestRequest::get()
        .uri(uri)
        .insert_header(("X-Emby-Token", token))
        .to_request();
    let v: serde_json::Value = test::call_and_read_body_json(&app, req).await;
    let mut names: Vec<String> = v["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["Name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    (names, v["TotalRecordCount"].as_u64().unwrap())
}

#[actix_web::test]
async fn books_are_found_by_title_or_author() {
    let (state, token, uid) = seed().await;
    let books = |term: &str| {
        format!(
            "/Users/{}/Items?IncludeItemTypes=Book&Recursive=true&searchTerm={term}",
            uid.0.simple()
        )
    };
    assert_eq!(
        names(&state, &token, &books("voyage")).await,
        (vec!["Synthetic Voyage".to_owned()], 1)
    );
    assert_eq!(
        names(&state, &token, &books("beta")).await,
        (vec!["Synthetic Harbour".to_owned()], 1),
        "the author is searched"
    );
    assert_eq!(
        names(&state, &token, &books("author%20harbour")).await,
        (vec!["Synthetic Harbour".to_owned()], 1),
        "words match across title and author"
    );
    assert_eq!(names(&state, &token, &books("zzz")).await, (vec![], 0));
}

#[actix_web::test]
async fn albums_are_found_by_name_or_artist() {
    let (state, token, uid) = seed().await;
    let albums = |term: &str| {
        let search = if term.is_empty() {
            String::new()
        } else {
            format!("&searchTerm={term}")
        };
        format!(
            "/Users/{}/Items?IncludeItemTypes=MusicAlbum&Recursive=true{search}",
            uid.0.simple()
        )
    };
    let both = vec!["Synthetic Dunes".to_owned(), "Synthetic Tides".to_owned()];
    assert_eq!(names(&state, &token, &albums("")).await, (both.clone(), 2));
    assert_eq!(names(&state, &token, &albums("synthetic")).await, (both, 2));
    assert_eq!(
        names(&state, &token, &albums("tides")).await,
        (vec!["Synthetic Tides".to_owned()], 1)
    );
    assert_eq!(
        names(&state, &token, &albums("delta")).await,
        (vec!["Synthetic Dunes".to_owned()], 1),
        "the album artist is searched"
    );
    assert_eq!(
        names(&state, &token, &albums("epsilon")).await,
        (vec!["Synthetic Dunes".to_owned()], 1),
        "a track's artist finds its album"
    );
    assert_eq!(names(&state, &token, &albums("zzz")).await, (vec![], 0));
}

/// An album found by one track's artist is still the whole album: its
/// child count is both tracks, not the one that matched.
#[actix_web::test]
async fn an_album_found_by_one_track_keeps_all_its_tracks() {
    let (state, token, uid) = seed().await;
    let app = test::init_service(
        App::new()
            .app_data(state.clone())
            .wrap(LowercasePath)
            .configure(jellyfin::configure),
    )
    .await;
    let req = test::TestRequest::get()
        .uri(&format!(
            "/Users/{}/Items?IncludeItemTypes=MusicAlbum&Recursive=true&searchTerm=epsilon",
            uid.0.simple()
        ))
        .insert_header(("X-Emby-Token", token.as_str()))
        .to_request();
    let v: serde_json::Value = test::call_and_read_body_json(&app, req).await;
    assert_eq!(v["Items"][0]["ChildCount"], 2, "{v}");
}

/// A search match counts only on a track the listing would show. Here the
/// listing is filtered to Band Gamma's albums, and Gamma has an album of its
/// own named as Band Delta's is: Guest Epsilon's track on Delta's album is
/// left out by the filter, so searching for Epsilon must not bring in
/// Gamma's same-named album.
#[actix_web::test]
async fn a_track_the_filters_leave_out_finds_no_album() {
    use pharos_jellyfin_api::dto::artist_id_for;
    let (state, token, uid) = seed().await;
    state
        .stores
        .put(MediaItem {
            id: 65,
            path: "/media/Music/Gamma/Synthetic Dunes/65.mp3".into(),
            title: "Track 65".into(),
            kind: MediaKind::Audio,
            probe: MediaProbe {
                album: Some("Synthetic Dunes".into()),
                album_artist: Some("Band Gamma".into()),
                artist: Some("Band Gamma".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    let gamma = |term: &str| {
        format!(
            "/Users/{}/Items?IncludeItemTypes=MusicAlbum&Recursive=true&ArtistIds={}&searchTerm={term}",
            uid.0.simple(),
            artist_id_for("Band Gamma")
        )
    };
    assert_eq!(names(&state, &token, &gamma("epsilon")).await, (vec![], 0));
    assert_eq!(
        names(&state, &token, &gamma("dunes")).await,
        (vec!["Synthetic Dunes".to_owned()], 1),
        "Gamma's own track still finds its album"
    );
}

/// Only a track finds an album: a video tagged with the album's name and a
/// word the album's tracks lack brings the album in no more than any other
/// item would.
#[actix_web::test]
async fn only_a_track_finds_an_album() {
    let (state, token, uid) = seed().await;
    state
        .stores
        .put(MediaItem {
            id: 66,
            path: "/media/Videos/66.mkv".into(),
            title: "Synthetic Clip Zeta".into(),
            kind: MediaKind::Movie,
            probe: MediaProbe {
                album: Some("Synthetic Tides".into()),
                artist: Some("Clip Maker Zeta".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    let albums = |term: &str| {
        format!(
            "/Users/{}/Items?IncludeItemTypes=MusicAlbum&Recursive=true&searchTerm={term}",
            uid.0.simple()
        )
    };
    assert_eq!(names(&state, &token, &albums("zeta")).await, (vec![], 0));
    assert_eq!(
        names(&state, &token, &albums("tides")).await,
        (vec!["Synthetic Tides".to_owned()], 1),
        "the album's own tracks still find it"
    );
}
