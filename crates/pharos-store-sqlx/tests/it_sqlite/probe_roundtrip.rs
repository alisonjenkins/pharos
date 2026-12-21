//! MediaItem round-trip property test. `put → get` must preserve
//! every persisted field exactly (modulo server-stamped
//! `created_at`).
//!
//! Why proptest the round-trip: hand-crafted unit tests cover the
//! happy path. A regression in `subtitle_tracks_json` JSON encoding
//! (eg. dropping `is_default`), an off-by-one on `frame_rate_mille`
//! integer scaling, or a None-vs-Some(0) confusion on an optional
//! numeric column survives single-fixture tests but fails the moment
//! a real probe lands a value the fixture didn't exercise. Generating
//! arbitrary MediaProbe shapes catches the bugs the fixture missed.

#![cfg(feature = "sqlite")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use pharos_core::{
    AlternateMediaSource, MediaItem, MediaKind, MediaProbe, MediaStore, SeriesInfo, SubtitleTrack,
    Video3DFormat,
};
use pharos_store_sqlx::sqlite::SqliteStore;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

fn arb_video_3d_format() -> impl Strategy<Value = Option<Video3DFormat>> {
    prop_oneof![
        Just(None),
        Just(Some(Video3DFormat::HalfSideBySide)),
        Just(Some(Video3DFormat::FullSideBySide)),
        Just(Some(Video3DFormat::FullTopAndBottom)),
        Just(Some(Video3DFormat::HalfTopAndBottom)),
        Just(Some(Video3DFormat::Mvc)),
    ]
}

fn arb_kind() -> impl Strategy<Value = MediaKind> {
    prop_oneof![
        Just(MediaKind::Movie),
        Just(MediaKind::Episode),
        Just(MediaKind::Audio),
    ]
}

fn arb_subtitle_track() -> impl Strategy<Value = SubtitleTrack> {
    (
        any::<u32>(),
        proptest::option::of("[a-z]{2,3}"),
        proptest::option::of("[a-z]{3,8}"),
        proptest::option::of("[A-Za-z0-9 ]{0,32}"),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(idx, lang, codec, title, dflt, forced)| SubtitleTrack {
            stream_index: idx,
            language: lang,
            codec,
            title,
            is_default: dflt,
            is_forced: forced,
            is_hearing_impaired: false,
        })
}

fn arb_probe() -> impl Strategy<Value = MediaProbe> {
    // u64 fields cap at i64::MAX because the SQLite store binds them
    // as i64. Documented constraint: bytes / ms / bps over 9.2 EB /
    // 290M years / 9.2 Ebps round-trip as None. Real probe values
    // are nowhere near.
    let big = 0u64..(i64::MAX as u64);
    (
        proptest::option::of(big.clone()),
        proptest::option::of(big.clone()),
        proptest::option::of("[a-z]{3,8}"),
        proptest::option::of(big),
        proptest::option::of("[a-z0-9]{3,8}"),
        proptest::option::of("[a-z0-9]{3,8}"),
        proptest::option::of(any::<u32>()),
        proptest::option::of(any::<u32>()),
        proptest::option::of(any::<u32>()),
        proptest::option::of(any::<u32>()),
        proptest::option::of(any::<u32>()),
        proptest::collection::vec(arb_subtitle_track(), 0..4),
    )
        .prop_flat_map(|t| {
            (
                Just(t),
                proptest::option::of("[A-Za-z0-9 ]{0,24}"),
                proptest::option::of("[A-Za-z0-9 ]{0,24}"),
                proptest::option::of("[A-Za-z0-9 ]{0,24}"),
                proptest::option::of("[A-Za-z0-9 ]{0,24}"),
                // track / disc / year — the audio-tag columns must survive
                // the store round-trip like every other probe field.
                proptest::option::of(1u32..999),
                proptest::option::of(1u32..99),
                proptest::option::of(1900u32..2999),
                // B90 embedded descriptive tags — must round-trip too.
                proptest::option::of("[A-Za-z0-9 ]{0,40}"),
                proptest::option::of("[A-Za-z0-9-]{0,8}"),
                proptest::option::of("[A-Za-z0-9 ]{0,24}"),
                (
                    proptest::option::of("[0-9]{4}-[0-9]{2}-[0-9]{2}"),
                    arb_video_3d_format(),
                ),
            )
        })
        .prop_map(
            |(
                (size, dur, container, br, vc, ac, w, h, fr, ch, sr, subs),
                artist,
                album,
                album_artist,
                genre,
                track_number,
                disc_number,
                year,
                synopsis,
                content_rating,
                network,
                (release_date, video_3d_format),
            )| MediaProbe {
                size_bytes: size,
                duration_ms: dur,
                container,
                bitrate_bps: br,
                video_codec: vc,
                video_profile: None,
                video_level: None,
                pixel_format: None,
                color_primaries: None,
                color_transfer: None,
                color_space: None,
                audio_codec: ac,
                width: w,
                height: h,
                frame_rate_mille: fr,
                audio_channels: ch,
                sample_rate: sr,
                subtitle_tracks: subs,
                audio_tracks: Vec::new(),
                attachments: Vec::new(),
                // `title` is scan-transient (not a persisted column); it
                // always reloads as None, so the roundtrip fixes it here.
                title: None,
                artist,
                album,
                album_artist,
                genre,
                track_number,
                disc_number,
                year,
                synopsis,
                content_rating,
                network,
                release_date,
                chapters: Vec::new(),
                alternate_sources: Vec::new(),
                video_3d_format,
                // Not written by `put`; the sweep owns it (V385).
                audio_analysis: None,
                picture_check: None,
                has_embedded_cover: false,
            },
        )
}

fn arb_series() -> impl Strategy<Value = Option<SeriesInfo>> {
    proptest::option::of(
        (
            "[A-Za-z0-9 ]{1,32}",
            proptest::option::of(any::<u32>()),
            proptest::option::of(any::<u32>()),
        )
            .prop_map(|(name, season, ep)| SeriesInfo {
                series_name: name,
                season_number: season,
                episode_number: ep,
                ..Default::default()
            }),
    )
}

fn arb_item() -> impl Strategy<Value = MediaItem> {
    (
        1u64..1_000_000_u64,
        "[A-Za-z0-9_/-]{1,64}",
        "[A-Za-z0-9 .'-]{1,48}",
        arb_kind(),
        arb_probe(),
        arb_series(),
    )
        .prop_map(|(id, path, title, kind, probe, series)| MediaItem {
            locked: Default::default(),
            id,
            path: format!("/m/{path}.bin").into(),
            title,
            kind,
            book: None,
            probe,
            series,
            // `created_at = None` so the store backfills — compared
            // out below.
            created_at: None,
            // Descriptive metadata round-trip is covered by dedicated
            // fixtures in sqlite_store.rs; the probe proptest keeps it
            // at default.
            metadata: Default::default(),
            // `put` never persists this (it's maintained by `set_artwork`), so
            // it round-trips as the column default; keep the pre-put value
            // false to match the fetched row.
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
}

/// Strip server-stamped fields the store generates on insert so the
/// pre-put item compares equal to the post-get item.
fn strip_volatile(mut item: MediaItem) -> MediaItem {
    item.created_at = None;
    item
}

#[test]
fn arbitrary_media_item_roundtrips_through_sqlite() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // P47 — `PROPTEST_CASES` env override. Local default 16 since
    // each case spins up a fresh in-memory sqlite + full migration.
    let cases: u32 = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(16);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        max_shrink_iters: cases.saturating_mul(2).min(64),
        ..ProptestConfig::default()
    });

    runner
        .run(&arb_item(), |item| {
            let res: Result<(), TestCaseError> = runtime.block_on(async {
                let s = SqliteStore::connect("sqlite::memory:").await.unwrap();
                s.put(item.clone()).await.unwrap();
                let back = s.get(item.id).await.unwrap();
                let expected = strip_volatile(item.clone());
                let actual = strip_volatile(back);
                prop_assert_eq!(actual, expected);
                Ok(())
            });
            res
        })
        .unwrap();
}

#[test]
fn alternate_sources_survive_a_reload() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let s = SqliteStore::connect("sqlite::memory:").await.unwrap();
        let alt = AlternateMediaSource {
            id: "directors-cut".into(),
            path: "/m/Film (2020)/Film (2020) - Director's Cut.mkv".into(),
            container: Some("matroska".into()),
            video_codec: Some("hevc".into()),
            audio_codec: Some("eac3".into()),
            bitrate_bps: Some(8_000_000),
            size_bytes: Some(4_000_000_000),
            duration_ms: Some(7_500_000),
            name: Some("Director's Cut".into()),
            video_3d_format: None,
            probe: Some(Box::new(MediaProbe {
                duration_ms: Some(7_500_000),
                width: Some(3840),
                ..MediaProbe::default()
            })),
            part: None,
        };
        let item = MediaItem {
            id: 7,
            path: "/m/Film (2020)/Film (2020).mkv".into(),
            title: "Film".into(),
            kind: MediaKind::Movie,
            probe: MediaProbe {
                alternate_sources: vec![alt.clone()],
                ..MediaProbe::default()
            },
            ..MediaItem::default()
        };
        s.put(item).await.unwrap();
        let back = s.get(7).await.unwrap();
        assert_eq!(back.probe.alternate_sources, vec![alt]);
    });
}
