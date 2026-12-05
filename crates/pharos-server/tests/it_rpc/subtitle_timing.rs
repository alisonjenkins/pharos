//! Spec 040 FR-030 to FR-034: the native detail and `Library.subtitleTiming`
//! say where each text track's subtitle check stands.

use pharos_api::pharos_capnp::{detail_result, session, timing_result, TimingState};
use pharos_core::{SubtitleCheckRow, SubtitleCheckStore as _, SubtitleStylingStore as _};
use pharos_server::subtitle_correction::{Policy, TIMING_GENERATION};
use pharos_server::subtitle_styling::OnDemand;

use crate::common::Fixture;
use crate::styled_track::{seed, signature, styling_row};

const POLICY: Policy = Policy {
    reference: true,
    other: false,
};

fn state_name(s: TimingState) -> &'static str {
    match s {
        TimingState::Unchecked => "unchecked",
        TimingState::Checking => "checking",
        TimingState::Checked => "checked",
        TimingState::Retimed => "retimed",
    }
}

/// `(index, state, generation)` of every subtitle track in the detail.
async fn in_detail(session: &session::Client, id: u64) -> Vec<(u32, &'static str, String)> {
    let library = session.library_request().send().pipeline.get_library();
    let mut req = library.detail_request();
    req.get().init_ctx();
    req.get().init_id().set_real(id);
    let reply = req.send().promise.await.expect("detail");
    let detail_result::Detail(d) = reply.get().unwrap().get_result().unwrap().which().unwrap()
    else {
        panic!("detail refused");
    };
    d.unwrap()
        .get_subtitle_tracks()
        .unwrap()
        .iter()
        .map(|t| {
            let timing = t.get_timing().unwrap();
            (
                t.get_index(),
                state_name(timing.get_state().unwrap()),
                timing
                    .get_generation()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect()
}

/// `(index, state, generation)` from the poll call.
async fn polled(session: &session::Client, id: u64) -> Vec<(u32, &'static str, String)> {
    let library = session.library_request().send().pipeline.get_library();
    let mut req = library.subtitle_timing_request();
    req.get().init_ctx();
    req.get().init_id().set_real(id);
    let reply = req.send().promise.await.expect("subtitleTiming");
    let timing_result::Tracks(tracks) = reply.get().unwrap().get_result().unwrap().which().unwrap()
    else {
        panic!("subtitleTiming refused");
    };
    tracks
        .unwrap()
        .iter()
        .map(|t| {
            let timing = t.get_timing().unwrap();
            (
                t.get_index(),
                state_name(timing.get_state().unwrap()),
                timing
                    .get_generation()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect()
}

fn row_for(
    item: &pharos_core::MediaItem,
    verdict: &str,
    reason: &str,
    checked_at: i64,
) -> SubtitleCheckRow {
    let (source_mtime, source_size) = signature(&item.path);
    SubtitleCheckRow {
        item_id: item.id,
        source_key: "stream:2".into(),
        source_mtime,
        source_size,
        sidecar_mtime: None,
        sidecar_size: None,
        check_version: pharos_server::subtitle_check::CHECK_VERSION,
        verdict: Some(verdict.into()),
        reason: reason.into(),
        offset_ms: None,
        ratio: Some(1.0),
        scores_json: None,
        attempts: 0,
        retry_at: None,
        checked_at,
        pieces_json: Some(
            r#"[{"from_ms":1200,"offset_ms":0},{"from_ms":66000,"offset_ms":92400}]"#.into(),
        ),
    }
}

async fn serve(fx_queue: OnDemand) -> (actix_test::TestServer, Fixture) {
    let fx = crate::common::seed_rich_with(|s| {
        s.with_subtitle_corrections(POLICY)
            .with_subtitle_check(fx_queue)
    })
    .await;
    crate::revocation::serve_fixture(fx)
}

#[actix_web::test]
async fn a_track_says_checking_then_retimed_then_checked() {
    let queue = OnDemand::tracked();
    let (server, fx) = serve(queue.clone()).await;
    let (client, _closed) = crate::revocation::connect(&server).await;
    let session = crate::revocation::signed_in(&client, &fx.user_token).await;
    let (_dir, item) = seed(&fx, 501).await;

    // Opening the video queues its check; with no row yet the text tracks
    // are checking and carry the code's generation with no check time.
    let gen0 = format!("{TIMING_GENERATION}.0");
    let opened = in_detail(&session, 501).await;
    assert!(queue.is_active(501));
    assert_eq!(
        opened,
        [(2, "checking", gen0.clone()), (3, "checking", gen0.clone())]
    );
    assert_eq!(polled(&session, 501).await, opened, "the poll agrees");

    // The embedded track's check lands, retimed by a reference track.
    let reason = "pieces=2 ref=track:9 ratio=1.000000 [1.2s:+0.0s n=15 kept, 66.0s:+92.4s n=352]";
    fx.state
        .stores
        .put_subtitle_check(row_for(&item, "retimed", reason, 1_700_000_000))
        .await
        .unwrap();
    let landed = polled(&session, 501).await;
    let gen1 = landed[0].2.clone();
    assert!(
        gen1.starts_with(&format!("{TIMING_GENERATION}.1700000000-")),
        "{gen1}"
    );
    assert_eq!(
        landed,
        [(2, "retimed", gen1.clone()), (3, "checking", gen0.clone())]
    );

    // The styled track reports its source's state under its own index.
    fx.state
        .stores
        .put_subtitle_styling(styling_row(&item, 2, None))
        .await
        .unwrap();
    let with_styled = polled(&session, 501).await;
    assert_eq!(with_styled.last(), Some(&(4, "retimed", gen1.clone())));

    // The check redone with nothing to move changes the generation.
    fx.state
        .stores
        .put_subtitle_check(row_for(&item, "fits", "median=0.90", 1_700_000_500))
        .await
        .unwrap();
    let redone = polled(&session, 501).await[0].clone();
    assert_eq!((redone.0, redone.1), (2, "checked"));
    assert!(redone
        .2
        .starts_with(&format!("{TIMING_GENERATION}.1700000500-")));
    assert_ne!(redone.2, gen1);

    // Once the job ends the video, nothing is checking any more.
    // (the job took the request off the queue before it ran).
    assert_eq!(queue.pop(), Some(501));
    queue.finish(501);
    assert_eq!(polled(&session, 501).await[1], (3, "unchecked", gen0));
}
