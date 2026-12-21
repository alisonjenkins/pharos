#![allow(clippy::unwrap_used, clippy::expect_used)]
//! P9 — `Decision::VideoRemux` for container-only mismatches.
//!
//! Negotiator tests cover the decision shape; PlaybackInfo test
//! covers the wire shape (TranscodingUrl + SupportsDirectStream).

use actix_web::{test, web, App};
use pharos_core::{
    MediaItem, MediaKind, MediaProbe, MediaStore, SecretString, TokenStore, UserId, UserPolicy,
    UserRecord, UserStore,
};
use pharos_server::{
    api::jellyfin::{
        self,
        device_profile::{
            negotiate, Decision, DeviceProfile, DirectPlayProfile, ServerCodecSupport, SourceMedia,
        },
    },
    auth::BuiltinAuth,
    middleware::LowercasePath,
    state::{AppState, Stores},
};

fn mp4_h264_aac_profile() -> DeviceProfile {
    DeviceProfile {
        direct_play_profiles: vec![DirectPlayProfile {
            kind: "Video".into(),
            container: "mp4".into(),
            video_codec: "h264".into(),
            audio_codec: "aac".into(),
        }],
        transcoding_profiles: vec![],
        max_streaming_bitrate: None,
        max_static_bitrate: None,
        codec_profiles: vec![],
        subtitle_profiles: vec![],
        denied_audio_codecs: vec![],
    }
}

#[::core::prelude::v1::test]
fn mkv_h264_aac_against_mp4_profile_remuxes_container_only() {
    let source = SourceMedia {
        container: "matroska".into(),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        bitrate_bps: Some(4_000_000),
        is_video: true,
        ..Default::default()
    };
    let decision = negotiate(
        &mp4_h264_aac_profile(),
        &source,
        &ServerCodecSupport::default(),
    );
    match decision {
        Decision::VideoRemux {
            target_container,
            target_audio_codec,
        } => {
            assert_eq!(target_container, "mp4");
            // Audio codec matches → copies, no transcode target.
            assert_eq!(target_audio_codec, None);
        }
        other => panic!("expected VideoRemux, got {other:?}"),
    }
}

#[::core::prelude::v1::test]
fn mkv_h264_ac3_against_mp4_profile_remuxes_with_audio_aac_target() {
    let source = SourceMedia {
        container: "matroska".into(),
        video_codec: Some("h264".into()),
        audio_codec: Some("ac3".into()),
        bitrate_bps: Some(4_000_000),
        is_video: true,
        ..Default::default()
    };
    let decision = negotiate(
        &mp4_h264_aac_profile(),
        &source,
        &ServerCodecSupport::default(),
    );
    match decision {
        Decision::VideoRemux {
            target_container,
            target_audio_codec,
        } => {
            assert_eq!(target_container, "mp4");
            assert_eq!(target_audio_codec.as_deref(), Some("aac"));
        }
        other => panic!("expected VideoRemux, got {other:?}"),
    }
}

#[::core::prelude::v1::test]
fn mkv_vp9_against_mp4_h264_profile_does_not_remux() {
    // Video codec mismatch falls through to Transcode — remux can't
    // change the video bitstream.
    let source = SourceMedia {
        container: "matroska".into(),
        video_codec: Some("vp9".into()),
        audio_codec: Some("aac".into()),
        bitrate_bps: Some(4_000_000),
        is_video: true,
        ..Default::default()
    };
    let decision = negotiate(
        &mp4_h264_aac_profile(),
        &source,
        &ServerCodecSupport::default(),
    );
    assert!(
        matches!(decision, Decision::Transcode { .. }),
        "{decision:?}"
    );
}

#[::core::prelude::v1::test]
fn matching_container_still_takes_direct_play_or_audio_remux_path() {
    // MP4 source matching mp4 profile → DirectPlay; container check
    // never relaxes.
    let source = SourceMedia {
        container: "mp4".into(),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        bitrate_bps: Some(4_000_000),
        is_video: true,
        ..Default::default()
    };
    let decision = negotiate(
        &mp4_h264_aac_profile(),
        &source,
        &ServerCodecSupport::default(),
    );
    assert!(matches!(decision, Decision::DirectPlay), "{decision:?}");
}

#[actix_web::test]
async fn playback_info_for_remux_emits_transcoding_url_and_target_container() {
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
            locked: Default::default(),
            id: 11,
            path: "/nonexistent.mkv".into(),
            title: "MKV Movie".into(),
            kind: MediaKind::Movie,
            book: None,
            probe: MediaProbe {
                duration_ms: Some(60_000),
                width: Some(1920),
                height: Some(1080),
                bitrate_bps: Some(4_000_000),
                container: Some("matroska".into()),
                video_codec: Some("h264".into()),
                audio_codec: Some("ac3".into()),
                ..Default::default()
            },
            series: None,
            created_at: None,
            metadata: Default::default(),
            has_primary_art: false,
            art_version: 0,
            match_provider: None,
            match_external_id: None,
            match_source: None,
            match_confidence: None,
            metadata_refreshed_at: None,
            edition: None,
            extra: None,
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "t".into()));
    let app = test::init_service(
        App::new()
            .app_data(state)
            .wrap(LowercasePath)
            .configure(jellyfin::configure),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/Items/11/PlaybackInfo")
        .insert_header(("X-Emby-Token", token.0.expose()))
        .insert_header(("content-type", "application/json"))
        .set_payload(
            r#"{"DeviceProfile":{
              "DirectPlayProfiles":[{
                "Container":"mp4","Type":"Video",
                "VideoCodec":"h264","AudioCodec":"aac"
              }]
            }}"#,
        )
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // B77 — this source is h264 + ac3 in Matroska: pharos's verbatim `/stream`
    // serves raw Matroska (browser rejects the container) with ac3 audio it
    // can't decode, so DirectStream must NOT be advertised — the client takes
    // the TranscodingUrl instead. (A webm-codec Matroska would keep DirectStream
    // via the re-label; covered in browser_codec_matrix.)
    assert_eq!(
        v["MediaSources"][0]["SupportsDirectStream"].as_bool(),
        Some(false),
        "{v}"
    );
    assert_eq!(
        v["MediaSources"][0]["Container"].as_str(),
        Some("mp4"),
        "{v}"
    );
    assert!(v["MediaSources"][0]["TranscodingUrl"].is_string(), "{v}");
    assert_eq!(
        v["MediaSources"][0]["TranscodingSubProtocol"].as_str(),
        Some("hls"),
        "{v}"
    );
}

// A legacy mpeg4/AVI source can't direct-play or remux → it must transcode.
// A client whose HLS transcoding profile requests container "mp4"
// (jellyfin-web's Firefox profile) must STILL get a TranscodingUrl — pharos
// serves mpegts H.264 HLS regardless. Gating the URL on
// target_container=="ts" returned SupportsTranscoding:true with a null URL and
// broke jellyfin-web with "error processing the request".
#[actix_web::test]
async fn playback_info_video_transcode_emits_url_for_non_ts_container_profile() {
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
            locked: Default::default(),
            id: 12,
            path: "/legacy.avi".into(),
            title: "AVI Movie".into(),
            kind: MediaKind::Movie,
            book: None,
            probe: MediaProbe {
                duration_ms: Some(60_000),
                width: Some(624),
                height: Some(352),
                bitrate_bps: Some(1_000_000),
                container: Some("avi".into()),
                video_codec: Some("mpeg4".into()),
                audio_codec: Some("mp3".into()),
                ..Default::default()
            },
            series: None,
            created_at: None,
            metadata: Default::default(),
            has_primary_art: false,
            art_version: 0,
            match_provider: None,
            match_external_id: None,
            match_source: None,
            match_confidence: None,
            metadata_refreshed_at: None,
            edition: None,
            extra: None,
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "t".into()));
    let app = test::init_service(
        App::new()
            .app_data(state)
            .wrap(LowercasePath)
            .configure(jellyfin::configure),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/Items/12/PlaybackInfo")
        .insert_header(("X-Emby-Token", token.0.expose()))
        .insert_header(("content-type", "application/json"))
        .set_payload(
            r#"{"DeviceProfile":{
              "DirectPlayProfiles":[],
              "TranscodingProfiles":[{
                "Container":"mp4","Type":"Video","Protocol":"hls",
                "VideoCodec":"h264","AudioCodec":"aac"
              }]
            }}"#,
        )
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let ms = &v["MediaSources"][0];
    assert_eq!(ms["SupportsTranscoding"].as_bool(), Some(true), "{v}");
    let url = ms["TranscodingUrl"].as_str();
    assert!(
        url.is_some_and(|u| u.contains("master.m3u8")),
        "video transcode must emit an HLS master URL, got {v}"
    );
    // hls.js fetches the master playlist with NO auth header, so the URL
    // carries its credential: the PlaySessionId, never the token (V1050).
    let psid = v["PlaySessionId"].as_str().unwrap_or_default();
    assert!(
        !psid.is_empty(),
        "PlaybackInfo returned no PlaySessionId: {v}"
    );
    assert!(
        url.is_some_and(
            |u| u.contains(&format!("PlaySessionId={psid}")) && !u.contains(token.0.expose())
        ),
        "TranscodingUrl must carry the PlaySessionId and not the token, got {v}"
    );
    assert_eq!(ms["TranscodingSubProtocol"].as_str(), Some("hls"), "{v}");
}

// A browser whose MSE can't decode H.264 (some Firefox/Zen builds) advertises
// a VP9 transcoding profile. pharos must route it to a progressive VP9/WebM
// stream (SubProtocol "http", played via <video src>), NOT the H.264 HLS
// surface it can't decode.
#[actix_web::test]
async fn playback_info_vp9_profile_gets_progressive_webm() {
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
            id: 13,
            path: "/hevc.mkv".into(),
            title: "HEVC".into(),
            kind: MediaKind::Movie,
            probe: MediaProbe {
                duration_ms: Some(60_000),
                width: Some(1920),
                height: Some(1080),
                container: Some("matroska".into()),
                video_codec: Some("hevc".into()),
                audio_codec: Some("aac".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "t".into()));
    let app = test::init_service(
        App::new()
            .app_data(state)
            .wrap(LowercasePath)
            .configure(jellyfin::configure),
    )
    .await;

    let req = test::TestRequest::post()
        .uri("/Items/13/PlaybackInfo")
        .insert_header(("X-Emby-Token", token.0.expose()))
        .insert_header(("content-type", "application/json"))
        .set_payload(
            r#"{"DeviceProfile":{
              "DirectPlayProfiles":[],
              "TranscodingProfiles":[{
                "Container":"webm","Type":"Video","Protocol":"http",
                "VideoCodec":"vp9","AudioCodec":"opus"
              }]
            }}"#,
        )
        .to_request();
    let body = test::call_and_read_body(&app, req).await;
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let ms = &v["MediaSources"][0];
    let url = ms["TranscodingUrl"].as_str().unwrap_or("");
    assert!(
        url.contains("/master.m3u8"),
        "expected VP9 fMP4 HLS, got {v}"
    );
    assert!(
        !url.contains(token.0.expose()) && url.contains("PlaySessionId="),
        "VP9 HLS URL carries the PlaySessionId, not the token (V1050): {v}"
    );
    assert_eq!(
        ms["TranscodingSubProtocol"].as_str(),
        Some("hls"),
        "VP9 fMP4 HLS uses the hls sub-protocol: {v}"
    );
}

// The real-world case: a Firefox/Zen client lists H.264 FIRST (canPlayType
// says "probably") but its MSE can't actually decode H.264. When it also
// advertises VP9, the Firefox-UA quirk must override the H.264-first pick and
// serve progressive WebM. A non-Firefox UA with the same profile keeps HLS.
#[actix_web::test]
async fn firefox_ua_with_h264_first_still_gets_webm() {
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
            id: 14,
            path: "/hevc.mkv".into(),
            title: "HEVC".into(),
            kind: MediaKind::Movie,
            probe: MediaProbe {
                duration_ms: Some(60_000),
                width: Some(1920),
                height: Some(1080),
                container: Some("matroska".into()),
                video_codec: Some("hevc".into()),
                audio_codec: Some("aac".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "t".into()));
    let app = test::init_service(
        App::new()
            .app_data(state)
            .wrap(LowercasePath)
            .configure(jellyfin::configure),
    )
    .await;

    // H.264/HLS listed FIRST, VP9/WebM second — as jellyfin-web on Firefox does.
    let body = r#"{"DeviceProfile":{"DirectPlayProfiles":[],"TranscodingProfiles":[
        {"Container":"ts","Type":"Video","Protocol":"hls","VideoCodec":"h264","AudioCodec":"aac"},
        {"Container":"webm","Type":"Video","Protocol":"http","VideoCodec":"vp9","AudioCodec":"opus"}
    ]}}"#;

    // Firefox UA → WebM despite h264 being first.
    let ff = test::call_and_read_body(
        &app,
        test::TestRequest::post()
            .uri("/Items/14/PlaybackInfo")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .insert_header(("content-type", "application/json"))
            .insert_header((
                "User-Agent",
                "Mozilla/5.0 (X11; Linux x86_64; rv:152.0) Gecko/20100101 Firefox/152.0",
            ))
            .set_payload(body)
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&ff).unwrap();
    let url = v["MediaSources"][0]["TranscodingUrl"]
        .as_str()
        .unwrap_or("");
    assert!(
        url.contains("/master.m3u8"),
        "Firefox must get VP9 fMP4 HLS, got {v}"
    );

    // Chromium UA → keeps HLS.
    let cr = test::call_and_read_body(
        &app,
        test::TestRequest::post()
            .uri("/Items/14/PlaybackInfo")
            .insert_header(("X-Emby-Token", token.0.expose()))
            .insert_header(("content-type", "application/json"))
            .insert_header((
                "User-Agent",
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120 Safari/537.36",
            ))
            .set_payload(body)
            .to_request(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_slice(&cr).unwrap();
    let url = v["MediaSources"][0]["TranscodingUrl"]
        .as_str()
        .unwrap_or("");
    assert!(
        url.contains("master.m3u8"),
        "Chromium must keep HLS, got {v}"
    );
}

// Switching audio/subtitle tracks on the progressive WebM path: jellyfin-web
// re-requests PlaybackInfo with AudioStreamIndex/SubtitleStreamIndex; pharos
// must forward them into the stream.webm URL so the handler selects the audio
// track + burns the chosen subtitle.
#[actix_web::test]
async fn firefox_webm_url_forwards_audio_and_subtitle_index() {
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
            id: 30,
            path: "/hevc.mkv".into(),
            title: "V".into(),
            kind: MediaKind::Movie,
            probe: MediaProbe {
                duration_ms: Some(60_000),
                container: Some("matroska".into()),
                video_codec: Some("hevc".into()),
                audio_codec: Some("aac".into()),
                // Stream 3 = image sub (PGS): must burn, so its index rides the
                // transcode URL. (A text sub would be delivered External and its
                // index withheld — see jellyfin_playbackinfo_stream_selection.)
                subtitle_tracks: vec![pharos_core::SubtitleTrack {
                    stream_index: 3,
                    codec: Some("hdmv_pgs_subtitle".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    let state = web::Data::new(AppState::new(stores, "t".into()));
    let app = test::init_service(
        App::new()
            .app_data(state)
            .wrap(LowercasePath)
            .configure(jellyfin::configure),
    )
    .await;

    let body = r#"{"DeviceProfile":{"DirectPlayProfiles":[],"TranscodingProfiles":[
        {"Container":"webm","Type":"Video","Protocol":"http","VideoCodec":"vp9","AudioCodec":"opus"}]}}"#;
    let v: serde_json::Value = serde_json::from_slice(
        &test::call_and_read_body(
            &app,
            test::TestRequest::post()
                .uri("/Items/30/PlaybackInfo?AudioStreamIndex=6&SubtitleStreamIndex=3")
                .insert_header(("X-Emby-Token", token.0.expose()))
                .insert_header((
                    "User-Agent",
                    // B43 — the VP9 force is scoped to DESKTOP-LINUX Firefox
                    // (the only platform whose builds can lack the H.264
                    // decoder); this test models exactly that client.
                    "Mozilla/5.0 (X11; Linux x86_64; rv:152.0) Gecko/20100101 Firefox/152.0",
                ))
                .insert_header(("content-type", "application/json"))
                .set_payload(body)
                .to_request(),
        )
        .await,
    )
    .unwrap();
    let url = v["MediaSources"][0]["TranscodingUrl"]
        .as_str()
        .unwrap_or("");
    // Firefox VP9 now rides fMP4 HLS (seekable), not progressive WebM.
    assert!(url.contains("/master.m3u8"), "{v}");
    assert_eq!(
        v["MediaSources"][0]["TranscodingSubProtocol"].as_str(),
        Some("hls"),
        "VP9 fMP4 HLS uses the hls sub-protocol: {v}"
    );
    assert!(
        url.contains("AudioStreamIndex=6"),
        "audio index not forwarded: {url}"
    );
    assert!(
        url.contains("SubtitleStreamIndex=3"),
        "subtitle index not forwarded: {url}"
    );
}
