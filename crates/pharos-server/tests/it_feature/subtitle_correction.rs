//! Spec 040 FR-027 / V1552: the subtitle routes serve a track corrected by
//! its subtitle check when an in-sync embedded track placed it, and as it is
//! otherwise.

use actix_web::{test, web};
use pharos_core::{
    LibraryKind, LibraryStore as _, MediaItem, MediaKind, MediaProbe, MediaStore as _,
    SubtitleCheckRow, SubtitleCheckStore as _, SubtitleTrack,
};
use pharos_server::state::AppState;
use pharos_server::subtitle_correction::Policy;
use pharos_server::subtitle_styling::SubtitleCandidate;

use crate::common::{build_app, seed_rich, Fixture};

const ITEM: u64 = 311;
const VTT: &str =
    "WEBVTT\n\n00:01.000 --> 00:02.000\nCold open\n\n01:10.000 --> 01:12.000\nEpisode\n";

struct Rig {
    fx: Fixture,
    dir: tempfile::TempDir,
}

fn sig(path: &std::path::Path) -> (i64, u64) {
    let m = std::fs::metadata(path).unwrap();
    let secs = m
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    (i64::try_from(secs).unwrap(), m.len())
}

/// A film with an embedded PGS track at 3 and a `.vtt` sidecar at 4 (read
/// as it is, so no ffmpeg runs), checked `retimed` with `reason`.
async fn rig(reason: &str) -> Rig {
    let fx = seed_rich().await;
    let dir = tempfile::tempdir().unwrap();
    fx.state
        .stores
        .upsert_library(
            "Scratch",
            dir.path().to_str().unwrap(),
            LibraryKind::Movies,
            &"e".repeat(32),
        )
        .await
        .unwrap();
    let video = dir.path().join("Film.mkv");
    let sidecar = dir.path().join("Film.eng.vtt");
    std::fs::write(&video, b"x").unwrap();
    std::fs::write(&sidecar, VTT).unwrap();
    fx.state
        .stores
        .put(MediaItem {
            id: ITEM,
            path: video.clone(),
            title: "Film".into(),
            kind: MediaKind::Movie,
            probe: MediaProbe {
                subtitle_tracks: vec![SubtitleTrack {
                    stream_index: 3,
                    codec: Some("hdmv_pgs_subtitle".into()),
                    ..SubtitleTrack::default()
                }],
                ..MediaProbe::default()
            },
            ..MediaItem::default()
        })
        .await
        .unwrap();
    let key = pharos_server::subtitle_check::source_key(&SubtitleCandidate {
        index: 4,
        language: None,
        codec: None,
        hearing_impaired: false,
        is_default: false,
        forced: false,
        signs_only: false,
        sidecar: Some(sidecar.clone()),
    });
    let (source_mtime, source_size) = sig(&video);
    let (m, n) = sig(&sidecar);
    fx.state
        .stores
        .put_subtitle_check(SubtitleCheckRow {
            item_id: ITEM,
            source_key: key,
            source_mtime,
            source_size,
            sidecar_mtime: Some(m),
            sidecar_size: Some(n),
            check_version: pharos_server::subtitle_check::CHECK_VERSION,
            verdict: Some("retimed".into()),
            reason: reason.into(),
            offset_ms: None,
            ratio: Some(1.0),
            scores_json: None,
            attempts: 0,
            retry_at: None,
            checked_at: 0,
            pieces_json: Some(
                r#"[{"from_ms":1000,"offset_ms":0},{"from_ms":66000,"offset_ms":92400}]"#.into(),
            ),
        })
        .await
        .unwrap();
    Rig { fx, dir }
}

async fn get(rig: &Rig, policy: Policy, route: &str) -> (u16, String) {
    let state = web::Data::new(
        AppState::new(rig.fx.state.stores.clone(), "t".into()).with_subtitle_corrections(policy),
    );
    let app = test::init_service(build_app(state)).await;
    let req = test::TestRequest::get()
        .uri(&format!("/videos/{ITEM}/subtitles/4/{route}"))
        .insert_header(("X-Emby-Token", rig.fx.admin_token.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status().as_u16();
    (
        status,
        String::from_utf8(test::read_body(resp).await.to_vec()).unwrap(),
    )
}

const SERVED: Policy = Policy {
    reference: true,
    other: false,
};

/// Disarm check: without the `corrected` call in the WebVTT route, the
/// episode cue stays at 01:10 and this fails.
#[actix_web::test]
async fn a_track_an_in_sync_track_placed_is_served_corrected() {
    let rig =
        rig("pieces=2 ref=track:2 ratio=1.000000 [1.0s:+0.0s n=15 kept, 66.0s:+92.4s n=352]").await;
    let (status, body) = get(&rig, SERVED, "stream.vtt").await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("00:00:01.000 --> 00:00:02.000\nCold open"),
        "{body}"
    );
    assert!(
        body.contains("00:02:42.400 --> 00:02:44.400\nEpisode"),
        "{body}"
    );
    let (status, js) = get(&rig, SERVED, "stream.js").await;
    assert_eq!(status, 200, "{js}");
    assert!(js.contains("1624000000"), "162.4 s in ticks: {js}");
    let (_, raw) = get(&rig, SERVED, "stream.vtt?raw=1").await;
    assert_eq!(raw, VTT, "FR-012: ?raw=1 serves the track uncorrected");
    let (status, ass) = get(&rig, SERVED, "stream.ass").await;
    assert_eq!(status, 200, "{ass}");
    assert!(ass.contains("00:02:42.400 --> 00:02:44.400"), "{ass}");
}

#[actix_web::test]
async fn a_track_placed_only_by_speech_or_changed_since_is_served_as_it_is() {
    let speech =
        rig("pieces=2 ref=speech ratio=1.000000 [1.0s:+2.0s n=15, 66.0s:+92.4s n=352]").await;
    let (_, body) = get(&speech, SERVED, "stream.vtt").await;
    assert_eq!(body, VTT);

    let rig =
        rig("pieces=2 ref=track:2 ratio=1.000000 [1.0s:+0.0s n=15 kept, 66.0s:+92.4s n=352]").await;
    let (_, off) = get(&rig, Policy::default(), "stream.vtt").await;
    assert_eq!(off, VTT, "apply_reference off");
    let fixed = format!("{VTT}\n");
    std::fs::write(rig.dir.path().join("Film.eng.vtt"), &fixed).unwrap();
    let (_, body) = get(&rig, SERVED, "stream.vtt").await;
    assert_eq!(body, fixed, "the sidecar changed after the check");
}
