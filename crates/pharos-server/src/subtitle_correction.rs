//! Spec 040 FR-027: a subtitle check's correction applied as a track is
//! served. Only a `retimed` row that is current for the files on disk is
//! applied, and only from a source the policy trusts: a timing check against
//! an in-sync embedded track (`[subtitle_check].apply_reference`, on by
//! default), or speech and aligner corrections (`[subtitle_check].apply`,
//! off until calibrated, FR-014).

use crate::subtitle_check::{
    is_current_version, not_current_reason, source_key, ACCEPTED_VERSIONS,
};
use crate::subtitle_styling::{candidates_for, signature};
use pharos_core::{MediaItem, SubtitleCheckRow, SubtitleCheckStore};
use pharos_subs::check::serve::Correction;

/// Which corrections are served.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// Timing checks against an in-sync embedded track.
    pub reference: bool,
    /// Everything else: speech-map timing checks and aligner verdicts.
    pub other: bool,
}

/// What a delivery asks for and what it read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ask<'a> {
    /// FR-012 `?raw=1`: the track as it is, uncorrected.
    pub raw: bool,
    /// The sidecar file the route read, when it read one. The row must be
    /// this file's: a sidecar added or removed between the read and the
    /// lookup moves the indices.
    pub read: Option<&'a std::path::Path>,
    /// The signature (mtime, size) of the sidecar a derived body was made
    /// from, such as the styled track's source: the row must be for a file
    /// with that signature.
    pub made_from: Option<(i64, u64)>,
}

/// How a delivery decided, the `outcome` label of
/// `pharos_subtitle_correction_total`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The track was served corrected.
    Applied,
    /// The client asked for the track as it is (`?raw=1`).
    Raw,
    /// Two of the item's sidecars share the track's key (the same file name
    /// in two folders), so the row cannot be told apart.
    Ambiguous,
    /// The policy serves no corrections at all.
    Off,
    /// No current check row for this track.
    NotChecked,
    /// The row was made for other files (the video or sidecar changed).
    Stale,
    /// Checked, and nothing to move (fits, unknown, wrong video, ...).
    NoCorrection,
    /// A correction the policy does not serve (its source is not trusted).
    NotTrusted,
    /// The check rows could not be read.
    StoreError,
}

impl Outcome {
    pub const ALL: [Self; 9] = [
        Self::Applied,
        Self::Raw,
        Self::Ambiguous,
        Self::Off,
        Self::NotChecked,
        Self::Stale,
        Self::NoCorrection,
        Self::NotTrusted,
        Self::StoreError,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Raw => "raw",
            Self::Ambiguous => "ambiguous",
            Self::Off => "off",
            Self::NotChecked => "not_checked",
            Self::Stale => "stale",
            Self::NoCorrection => "no_correction",
            Self::NotTrusted => "not_trusted",
            Self::StoreError => "store_error",
        }
    }
}

/// A timing check against an embedded track names it in its reason
/// (`pieces=2 ref=track:2 ...`, FR-025).
fn against_reference_track(row: &SubtitleCheckRow) -> bool {
    row.reason
        .split_whitespace()
        .any(|w| w.starts_with("ref=track:"))
}

/// The pieces stored with a row (FR-026), `None` when absent or malformed.
fn stored_pieces(json: &str) -> Option<Vec<(i64, i64)>> {
    let v: Vec<serde_json::Value> = serde_json::from_str(json).ok()?;
    v.iter()
        .map(|p| Some((p.get("from_ms")?.as_i64()?, p.get("offset_ms")?.as_i64()?)))
        .collect()
}

/// The correction a current row asks for, if the policy serves it.
pub fn correction_of(row: &SubtitleCheckRow, policy: Policy) -> Result<Correction, Outcome> {
    if row.verdict.as_deref() != Some("retimed") {
        return Err(Outcome::NoCorrection);
    }
    let trusted = if against_reference_track(row) {
        policy.reference
    } else {
        policy.other
    };
    if !trusted {
        return Err(Outcome::NotTrusted);
    }
    let pieces = match (row.pieces_json.as_deref(), row.offset_ms) {
        (Some(json), _) => stored_pieces(json).ok_or(Outcome::NoCorrection)?,
        (None, Some(offset)) => vec![(0, offset)],
        (None, None) => return Err(Outcome::NoCorrection),
    };
    Correction::new(row.ratio.unwrap_or(1.0), pieces).ok_or(Outcome::NoCorrection)
}

/// Whether more than one of the item's tracks has `key`: the key hashes a
/// sidecar's file name only, so the same name in two folders collides.
fn shares_key(candidates: &[crate::subtitle_styling::SubtitleCandidate], key: &str) -> bool {
    candidates.iter().filter(|c| source_key(c) == key).count() > 1
}

/// What a delivery of `stream_index` should apply, with the row's key when
/// one was found.
pub async fn lookup<S: SubtitleCheckStore>(
    store: &S,
    policy: Policy,
    item: &MediaItem,
    stream_index: u32,
    ask: Ask<'_>,
) -> (Result<Correction, Outcome>, Option<String>) {
    if ask.raw {
        return (Err(Outcome::Raw), None);
    }
    if policy == Policy::default() {
        return (Err(Outcome::Off), None);
    }
    let candidates = candidates_for(item).await;
    let Some(c) = candidates.iter().find(|c| c.index == stream_index) else {
        return (Err(Outcome::NotChecked), None);
    };
    let key = source_key(c);
    if shares_key(&candidates, &key) {
        return (Err(Outcome::Ambiguous), Some(key));
    }
    if ask
        .read
        .is_some_and(|read| c.sidecar.as_deref() != Some(read))
    {
        return (Err(Outcome::Stale), Some(key));
    }
    let rows = match store.subtitle_checks(item.id).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(media.id = item.id, key, error = %e, "subtitle correction: check rows unreadable");
            return (Err(Outcome::StoreError), Some(key));
        }
    };
    // A row an older checker left is not this checker's verdict: the check
    // redoes it, and until then it says nothing about the track.
    let Some(row) = rows.into_iter().find(|r| r.source_key == key) else {
        return (Err(Outcome::NotChecked), Some(key));
    };
    if !is_current_version(&row) {
        tracing::info!(
            media.id = item.id,
            key,
            check_version = row.check_version,
            accepted_versions = ?ACCEPTED_VERSIONS,
            reason = not_current_reason(&row),
            stored_reason = row.reason,
            verdict = row.verdict.as_deref().unwrap_or(""),
            "subtitle correction: row is not current, not used"
        );
        return (Err(Outcome::NotChecked), Some(key));
    }
    let video = signature(&item.path).await;
    let sidecar = match c.sidecar.as_deref() {
        Some(p) => signature(p).await,
        None => None,
    };
    let stored = row.sidecar_mtime.zip(row.sidecar_size);
    let current = video == Some((row.source_mtime, row.source_size))
        && sidecar == stored
        && ask.made_from.is_none_or(|from| stored == Some(from));
    if !current {
        return (Err(Outcome::Stale), Some(key));
    }
    (correction_of(&row, policy), Some(key))
}

/// The body to serve for `stream_index`: corrected when a current, trusted
/// correction exists, else as it was. Counts every decision under
/// `pharos_subtitle_correction_total{outcome,route}` and logs each applied
/// correction with its pieces.
pub async fn correct<S: SubtitleCheckStore>(
    store: &S,
    policy: Policy,
    item: &MediaItem,
    stream_index: u32,
    route: &'static str,
    ask: Ask<'_>,
    body: Vec<u8>,
) -> Vec<u8> {
    let (found, key) = lookup(store, policy, item, stream_index, ask).await;
    let (body, outcome) = match found {
        Ok(fix) => {
            let (out, format) = fix.apply(&body);
            tracing::info!(
                media.id = item.id,
                stream_index,
                key = key.as_deref().unwrap_or(""),
                route,
                format = ?format,
                ratio = fix.ratio(),
                pieces = ?fix.pieces(),
                "subtitle correction applied"
            );
            (out, Outcome::Applied)
        }
        Err(outcome) => {
            tracing::debug!(
                media.id = item.id,
                stream_index,
                key = key.as_deref().unwrap_or(""),
                route,
                outcome = outcome.label(),
                "subtitle served as it is"
            );
            (body, outcome)
        }
    };
    metrics::counter!(
        "pharos_subtitle_correction_total",
        "outcome" => outcome.label(),
        "route" => route,
    )
    .increment(1);
    body
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn row(verdict: &str, reason: &str) -> SubtitleCheckRow {
        SubtitleCheckRow {
            item_id: 1,
            source_key: "sidecar:0".into(),
            source_mtime: 1,
            source_size: 2,
            sidecar_mtime: None,
            sidecar_size: None,
            check_version: 3,
            verdict: Some(verdict.into()),
            reason: reason.into(),
            offset_ms: None,
            ratio: Some(1.0),
            scores_json: None,
            attempts: 0,
            retry_at: None,
            checked_at: 0,
            pieces_json: Some(
                r#"[{"from_ms":1200,"offset_ms":0},{"from_ms":66000,"offset_ms":92400}]"#.into(),
            ),
        }
    }

    const REF: &str =
        "pieces=2 ref=track:2 ratio=1.000000 [1.2s:+0.0s n=15 kept, 66.0s:+92.4s n=352]";
    const SPEECH: &str = "pieces=2 ref=speech ratio=1.000000 [1.2s:+2.0s n=15, 66.0s:+92.4s n=352]";
    const DEFAULT: Policy = Policy {
        reference: true,
        other: false,
    };

    #[test]
    fn a_timing_check_against_an_in_sync_track_is_served_by_default() {
        let fix = correction_of(&row("retimed", REF), DEFAULT).unwrap();
        assert_eq!(fix.pieces(), [(1_200, 0), (66_000, 92_400)]);
        assert_eq!(fix.cue(66_000, 67_000), (158_400, 159_400));
    }

    #[test]
    fn speech_and_aligner_corrections_wait_for_apply() {
        assert_eq!(
            correction_of(&row("retimed", SPEECH), DEFAULT),
            Err(Outcome::NotTrusted)
        );
        let mut aligner = row("retimed", "median=0.9 offset=+3000ms");
        aligner.pieces_json = None;
        aligner.offset_ms = Some(3_000);
        assert_eq!(correction_of(&aligner, DEFAULT), Err(Outcome::NotTrusted));
        let all = Policy {
            reference: true,
            other: true,
        };
        assert_eq!(correction_of(&aligner, all).unwrap().pieces(), [(0, 3_000)]);
        assert!(correction_of(&row("retimed", SPEECH), all).is_ok());
        let none = Policy {
            reference: false,
            other: true,
        };
        assert_eq!(
            correction_of(&row("retimed", REF), none),
            Err(Outcome::NotTrusted)
        );
    }

    #[test]
    fn rows_with_nothing_to_move_serve_the_track_as_it_is() {
        for v in ["fits", "unknown", "wrong_video", "segmented"] {
            assert_eq!(
                correction_of(&row(v, REF), DEFAULT),
                Err(Outcome::NoCorrection),
                "{v}"
            );
        }
        let mut broken = row("retimed", REF);
        broken.pieces_json = Some("[{\"from_ms\":\"x\"}]".into());
        assert_eq!(correction_of(&broken, DEFAULT), Err(Outcome::NoCorrection));
        broken.pieces_json = Some(r#"[{"from_ms":0,"offset_ms":0}]"#.into());
        assert_eq!(correction_of(&broken, DEFAULT), Err(Outcome::NoCorrection));
    }

    use metrics_util::debugging::DebugValue;
    use pharos_core::{MediaProbe, MediaStore as _};
    use pharos_store_sqlx::sqlite::SqliteStore;
    use tempfile::TempDir;

    const SRT: &str = "1\n00:00:01,000 --> 00:00:02,000\nCold open\n\n2\n00:01:10,000 --> 00:01:12,000\nEpisode\n";

    struct Shelf {
        dir: TempDir,
        store: SqliteStore,
        item: MediaItem,
        index: u32,
    }

    /// A film with an `.en.srt` sidecar, checked `retimed` against
    /// `reason`'s reference for the files as they are now.
    async fn shelf(reason: &str) -> Shelf {
        let dir = TempDir::new().unwrap();
        let store = SqliteStore::connect("sqlite::memory:").await.unwrap();
        let path = dir.path().join("film.mkv");
        std::fs::write(&path, b"video").unwrap();
        std::fs::write(dir.path().join("film.en.srt"), SRT).unwrap();
        let item = MediaItem {
            id: 1,
            path: path.clone(),
            title: "film".into(),
            probe: MediaProbe::default(),
            ..MediaItem::default()
        };
        store.put(item.clone()).await.unwrap();
        let c = candidates_for(&item).await.into_iter().next().unwrap();
        let video = signature(&path).await.unwrap();
        let sidecar = signature(c.sidecar.as_deref().unwrap()).await.unwrap();
        let mut r = row("retimed", reason);
        r.source_key = source_key(&c);
        (r.source_mtime, r.source_size) = video;
        (r.sidecar_mtime, r.sidecar_size) = (Some(sidecar.0), Some(sidecar.1));
        store.put_subtitle_check(r).await.unwrap();
        Shelf {
            dir,
            store,
            item,
            index: c.index,
        }
    }

    async fn served(s: &Shelf, policy: Policy) -> String {
        let body = correct(
            &s.store,
            policy,
            &s.item,
            s.index,
            "vtt",
            Ask::default(),
            SRT.as_bytes().to_vec(),
        )
        .await;
        String::from_utf8(body).unwrap()
    }

    fn outcomes(snap: &pharos_test_metrics::CumulativeSnapshotter) -> Vec<(String, u64)> {
        let mut out: Vec<(String, u64)> = snap
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, ..)| ck.key().name() == "pharos_subtitle_correction_total")
            .map(|(ck, _, _, v)| {
                let DebugValue::Counter(c) = v else { panic!() };
                let labels: Vec<String> = ck.key().labels().map(|l| l.value().to_owned()).collect();
                (labels.join(","), c)
            })
            .collect();
        out.sort();
        out
    }

    /// Disarm check: with `correct` returning the body unchanged, the first
    /// assertion fails; without the counter, the last one does.
    #[tokio::test]
    async fn a_current_trusted_correction_is_served_and_counted() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let snap = pharos_test_metrics::snapshotter(&rec);
        let _guard = metrics::set_default_local_recorder(&rec);
        let s = shelf(REF).await;
        let out = served(&s, DEFAULT).await;
        assert!(
            out.contains("00:00:01,000 --> 00:00:02,000\nCold open"),
            "{out}"
        );
        assert!(
            out.contains("00:02:42,400 --> 00:02:44,400\nEpisode"),
            "{out}"
        );
        assert_eq!(served(&s, Policy::default()).await, SRT, "off");
        assert_eq!(
            outcomes(&snap),
            [("applied,vtt".to_owned(), 1), ("off,vtt".to_owned(), 1)]
        );
    }

    #[tokio::test]
    async fn untrusted_stale_or_unchecked_tracks_are_served_as_they_are() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let snap = pharos_test_metrics::snapshotter(&rec);
        let _guard = metrics::set_default_local_recorder(&rec);
        let speech = shelf(SPEECH).await;
        assert_eq!(served(&speech, DEFAULT).await, SRT);
        let s = shelf(REF).await;
        let other = correct(
            &s.store,
            DEFAULT,
            &s.item,
            s.index + 7,
            "js",
            Ask::default(),
            SRT.into(),
        )
        .await;
        assert_eq!(other, SRT.as_bytes());
        let raw = Ask {
            raw: true,
            ..Ask::default()
        };
        let asked = correct(&s.store, DEFAULT, &s.item, s.index, "srt", raw, SRT.into()).await;
        assert_eq!(asked, SRT.as_bytes(), "?raw=1");
        // The route read another file than the row's (indices moved).
        let elsewhere = s.dir.path().join("film.fr.srt");
        let moved = Ask {
            read: Some(&elsewhere),
            ..Ask::default()
        };
        let read = correct(
            &s.store,
            DEFAULT,
            &s.item,
            s.index,
            "ass",
            moved,
            SRT.into(),
        )
        .await;
        assert_eq!(read, SRT.as_bytes());
        // A styled body made from another file than the row's.
        let other = Ask {
            made_from: Some((1, 1)),
            ..Ask::default()
        };
        let styled = correct(
            &s.store,
            DEFAULT,
            &s.item,
            s.index,
            "styled",
            other,
            SRT.into(),
        )
        .await;
        assert_eq!(styled, SRT.as_bytes());
        // Someone fixed the sidecar by hand after the check.
        std::fs::write(s.dir.path().join("film.en.srt"), format!("{SRT}\n")).unwrap();
        assert_eq!(served(&s, DEFAULT).await, SRT);
        assert_eq!(
            outcomes(&snap),
            [
                ("not_checked,js".to_owned(), 1),
                ("not_trusted,vtt".to_owned(), 1),
                ("raw,srt".to_owned(), 1),
                ("stale,ass".to_owned(), 1),
                ("stale,styled".to_owned(), 1),
                ("stale,vtt".to_owned(), 1),
            ]
        );
    }

    #[tokio::test]
    async fn a_row_from_an_older_checker_is_not_a_verdict() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let snap = pharos_test_metrics::snapshotter(&rec);
        let _guard = metrics::set_default_local_recorder(&rec);
        let s = shelf(REF).await;
        let mut old = s.store.subtitle_checks(1).await.unwrap().remove(0);
        old.check_version = 1;
        old.verdict = Some("fits".into());
        old.reason = "median=0.90".into();
        s.store.put_subtitle_check(old.clone()).await.unwrap();
        let buf = LogBuf::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let _logs = tracing::subscriber::set_default(sub);
        assert_eq!(served(&s, DEFAULT).await, SRT);
        let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let line = log
            .lines()
            .find(|l| l.contains("row is not current"))
            .unwrap_or_else(|| panic!("no rejection line in {log}"));
        for want in [
            "check_version=1",
            "accepted_versions=[3, 2]",
            "reason=\"older_version\"",
            "verdict=\"fits\"",
            "stored_reason=\"median=0.90\"",
        ] {
            assert!(line.contains(want), "missing {want} in {line}");
        }
        // A kept version the gate ended is rejected too, and says which gate.
        old.check_version = 2;
        old.verdict = Some("unknown".into());
        old.reason = "language_mismatch:en/ja".into();
        s.store.put_subtitle_check(old).await.unwrap();
        assert_eq!(served(&s, DEFAULT).await, SRT);
        let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let line = log
            .lines()
            .rfind(|l| l.contains("row is not current"))
            .unwrap();
        for want in [
            "check_version=2",
            "reason=\"stopped_at_gate\"",
            "stored_reason=\"language_mismatch:en/ja\"",
        ] {
            assert!(line.contains(want), "missing {want} in {line}");
        }
        assert_eq!(outcomes(&snap), [("not_checked,vtt".to_owned(), 2)]);
    }

    #[derive(Clone, Default)]
    struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> LogBuf {
            self.clone()
        }
    }

    #[test]
    fn the_same_sidecar_name_in_two_folders_is_ambiguous() {
        let at = |index: u32, path: &str| crate::subtitle_styling::SubtitleCandidate {
            index,
            language: None,
            codec: None,
            hearing_impaired: false,
            is_default: false,
            forced: false,
            signs_only: false,
            sidecar: Some(path.into()),
        };
        let two = [
            at(4, "/m/Subs/film/English.srt"),
            at(5, "/m/Subtitles/film/English.srt"),
        ];
        assert!(shares_key(&two, &source_key(&two[0])));
        let apart = [
            at(4, "/m/Subs/film/English.srt"),
            at(5, "/m/Subs/film/French.srt"),
        ];
        assert!(!shares_key(&apart, &source_key(&apart[0])));
    }

    #[test]
    fn outcome_labels_are_distinct() {
        let mut labels: Vec<&str> = Outcome::ALL.iter().map(|o| o.label()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), Outcome::ALL.len());
    }
}
