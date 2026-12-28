//! Spec 051 FR-405: `Library.languages` lists the audio, subtitle and
//! description languages the caller's libraries hold, one per language however it was
//! spelt, by name, in the form the language settings store; a tag outside
//! the language table is left out, and a library the user cannot see adds
//! nothing.

use pharos_api::pharos_capnp::languages_result;
use pharos_core::{
    AlternateMediaSource, AudioTrack, LocalizedText, MediaItem, MediaKind, MediaProbe,
    MetadataTranslationStore, SubtitleTrack, TranslationOwner, UserPolicy,
};

use crate::common::Fixture;
use crate::telemetry::{connect, counter, session_for};

const IN_A: u64 = 7301;
const IN_B: u64 = 7302;

fn audio(lang: &str) -> AudioTrack {
    AudioTrack {
        codec: Some("aac".into()),
        language: Some(lang.into()),
        ..Default::default()
    }
}

fn subtitle(lang: &str) -> SubtitleTrack {
    SubtitleTrack {
        stream_index: 3,
        language: Some(lang.into()),
        codec: Some("subrip".into()),
        ..Default::default()
    }
}

/// A film in each library: Library A's in German (tagged both `ger` and
/// `deu`), Dutch and an undetermined track; Library B's in Korean.
async fn seed(fx: &Fixture) {
    for (id, path, audios, subs) in [
        (
            IN_A,
            "/libA/Film A (2001).mkv",
            vec![audio("ger"), audio("und"), audio("nld")],
            vec![subtitle("deu"), subtitle("fre")],
        ),
        (IN_B, "/libB/Film B (2002).mkv", vec![audio("kor")], vec![]),
    ] {
        pharos_core::MediaStore::put(
            &fx.state.stores,
            MediaItem {
                id,
                path: path.into(),
                title: "Film".into(),
                kind: MediaKind::Movie,
                probe: MediaProbe {
                    audio_tracks: audios,
                    subtitle_tracks: subs,
                    // Another edition of Library A's film, the only file with
                    // Polish audio and Turkish subtitles.
                    alternate_sources: if id == IN_A {
                        vec![AlternateMediaSource {
                            id: "extended".into(),
                            path: "/libA/Film A (2001) - Extended.mkv".into(),
                            probe: Some(Box::new(MediaProbe {
                                audio_tracks: vec![audio("pol"), audio("deu")],
                                subtitle_tracks: vec![subtitle("tr")],
                                ..Default::default()
                            })),
                            ..Default::default()
                        }]
                    } else {
                        vec![]
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    // Descriptions only: Greek and a recorded Swedish miss in Library A,
    // Turkish in Library B. No track is in any of them.
    let text = |language: &str, overview: Option<&str>| LocalizedText {
        language: language.into(),
        overview: overview.map(Into::into),
        ..Default::default()
    };
    for (id, texts) in [
        (IN_A, vec![text("ell", Some("Words.")), text("swe", None)]),
        (IN_B, vec![text("tur", Some("Words."))]),
    ] {
        MetadataTranslationStore::upsert_translations(
            &fx.state.stores,
            &TranslationOwner::Item(id),
            &texts,
            1_000,
        )
        .await
        .unwrap();
    }
    pharos_core::LibraryStore::backfill_library_ids(&fx.state.stores)
        .await
        .unwrap();
}

/// (audio, subtitle, description) as `code:name` lists.
type Lists = (Vec<String>, Vec<String>, Vec<String>);

fn lists(r: languages_result::Reader<'_>) -> Lists {
    let languages_result::Languages(l) = r.which().unwrap() else {
        panic!("languages refused");
    };
    let l = l.unwrap();
    let read = |list: capnp::struct_list::Reader<'_, pharos_api::pharos_capnp::language::Owned>| {
        list.iter()
            .map(|e| {
                format!(
                    "{}:{}",
                    e.get_code().unwrap().to_str().unwrap(),
                    e.get_name().unwrap().to_str().unwrap()
                )
            })
            .collect::<Vec<_>>()
    };
    (
        read(l.get_audio().unwrap()),
        read(l.get_subtitle().unwrap()),
        read(l.get_description().unwrap()),
    )
}

/// V1585: every language held, named and in the settings' form; `und`
/// left out, `ger` and `deu` one entry. Counted once.
#[actix_web::test]
async fn the_library_languages_are_listed_by_name() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = pharos_test_metrics::snapshotter(&recorder);
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let got = tokio::task::LocalSet::new()
        .run_until(async {
            let client = connect(&fx);
            let s = session_for(&client, &fx.user_token).await;
            let library = s.library_request().send().pipeline.get_library();
            let reply = library.languages_request().send().promise.await.unwrap();
            lists(reply.get().unwrap().get_result().unwrap())
        })
        .await;
    assert_eq!(
        got.0,
        ["nld:Dutch", "deu:German", "kor:Korean", "pol:Polish"],
        "audio: {got:?}"
    );
    assert_eq!(
        got.1,
        ["fra:French", "deu:German", "tur:Turkish"],
        "subtitle: {got:?}"
    );
    assert_eq!(got.2, ["ell:Greek", "tur:Turkish"], "description: {got:?}");
    assert_eq!(
        counter(
            &snapshotter,
            "pharos_library_languages_total",
            &[("outcome", "listed")]
        ),
        1
    );
}

/// A library the user cannot see adds none of its languages. Disarm check:
/// without `apply_policy_scope` in `services::languages`, Korean is listed.
#[actix_web::test]
async fn a_hidden_library_adds_no_languages() {
    let fx = crate::common::seed_rich().await;
    seed(&fx).await;
    let mut user = pharos_server::services::auth::user_for_token(&fx.state.stores, &fx.user_token)
        .await
        .unwrap();
    user.policy = UserPolicy {
        enable_all_folders: false,
        enabled_folders: vec![fx.lib_a_wire.clone()],
        ..user.policy
    };
    let held = pharos_server::services::languages::languages(&fx.state, &user)
        .await
        .unwrap();
    let audio: Vec<&str> = held.audio.iter().map(|l| l.code.as_str()).collect();
    assert_eq!(audio, ["nld", "deu", "pol"]);
    let description: Vec<&str> = held.description.iter().map(|l| l.code.as_str()).collect();
    assert_eq!(description, ["ell"]);
}
