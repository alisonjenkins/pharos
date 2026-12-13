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
    /// A current, trusted correction the route could not apply, so the
    /// track went out as it is: a burn with no script file to rewrite
    /// (FR-035).
    Unservable,
}

impl Outcome {
    pub const ALL: [Self; 10] = [
        Self::Applied,
        Self::Raw,
        Self::Ambiguous,
        Self::Off,
        Self::NotChecked,
        Self::Stale,
        Self::NoCorrection,
        Self::NotTrusted,
        Self::StoreError,
        Self::Unservable,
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
            Self::Unservable => "unservable",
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

/// What identifies one stored check: its time and a hash of what it
/// decided, so two checks stamped in the same second that store different
/// corrections still differ (spec 040 FR-034).
fn row_stamp(row: &SubtitleCheckRow) -> RowStamp {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
    };
    eat(row.verdict.as_deref().unwrap_or("").as_bytes());
    eat(row.pieces_json.as_deref().unwrap_or("").as_bytes());
    eat(&row.offset_ms.unwrap_or(0).to_le_bytes());
    eat(&row.ratio.unwrap_or(1.0).to_bits().to_le_bytes());
    RowStamp {
        text: format!("{}-{h:08x}", row.checked_at),
        pending: row.verdict.is_none(),
    }
}

/// [`row_stamp`]'s text, and whether the row holds no verdict yet (a retry
/// is waiting), which the timing state does not call checked.
struct RowStamp {
    text: String,
    pending: bool,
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
    let (found, key, _) = lookup_row(store, policy, item, stream_index, ask, false).await;
    (found, key)
}

/// [`lookup`], with the stamp of the current row it decided on, when it
/// reached one. `read_off` reads the row even when the policy serves nothing
/// (the result is still `Off`-free only if a row says otherwise), for the
/// timing state, which says "checked" about a row the policy leaves off.
async fn lookup_row<S: SubtitleCheckStore>(
    store: &S,
    policy: Policy,
    item: &MediaItem,
    stream_index: u32,
    ask: Ask<'_>,
    read_off: bool,
) -> (
    Result<Correction, Outcome>,
    Option<String>,
    Option<RowStamp>,
) {
    if ask.raw {
        return (Err(Outcome::Raw), None, None);
    }
    if policy == Policy::default() && !read_off {
        return (Err(Outcome::Off), None, None);
    }
    let candidates = candidates_for(item).await;
    let Some(c) = candidates.iter().find(|c| c.index == stream_index) else {
        return (Err(Outcome::NotChecked), None, None);
    };
    let key = source_key(c);
    if shares_key(&candidates, &key) {
        return (Err(Outcome::Ambiguous), Some(key), None);
    }
    if ask
        .read
        .is_some_and(|read| c.sidecar.as_deref() != Some(read))
    {
        return (Err(Outcome::Stale), Some(key), None);
    }
    let rows = match store.subtitle_checks(item.id).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(media.id = item.id, key, error = %e, "subtitle correction: check rows unreadable");
            return (Err(Outcome::StoreError), Some(key), None);
        }
    };
    // A row an older checker left is not this checker's verdict: the check
    // redoes it, and until then it says nothing about the track.
    let Some(row) = rows.into_iter().find(|r| r.source_key == key) else {
        return (Err(Outcome::NotChecked), Some(key), None);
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
        return (Err(Outcome::NotChecked), Some(key), None);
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
        return (Err(Outcome::Stale), Some(key), None);
    }
    (
        correction_of(&row, policy),
        Some(key),
        Some(row_stamp(&row)),
    )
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
    record(outcome, route);
    body
}

/// Counts one delivery's decision in
/// `pharos_subtitle_correction_total{outcome,route}`.
pub fn record(outcome: Outcome, route: &'static str) {
    metrics::counter!(
        "pharos_subtitle_correction_total",
        "outcome" => outcome.label(),
        "route" => route,
    )
    .increment(1);
}

/// The `route` label of a burned segment's decision (FR-035).
pub const BURN_ROUTE: &str = "burn";

/// What names a correction in a burned segment's cache key and its retimed
/// script's file (FR-035, V1568): equal for an equal ratio and pieces, and
/// different when a retime stores other ones.
pub fn stamp(fix: &Correction) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    eat(&fix.ratio().to_bits().to_le_bytes());
    for (from, offset) in fix.pieces() {
        eat(&from.to_le_bytes());
        eat(&offset.to_le_bytes());
    }
    h
}

/// Raised by one whenever a change to how subtitles are retimed should make
/// every player fetch every track again (spec 040 FR-034).
pub const TIMING_GENERATION: u32 = 1;

/// Where a text track stands with the subtitle check (FR-030).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timing {
    /// No check to show: none ran, or the track cannot be checked.
    Unchecked,
    /// The video is queued or being checked and the track has no current
    /// row yet.
    Checking,
    /// A current row with nothing to apply.
    Checked,
    /// A current row whose correction is served.
    Retimed,
}

impl Timing {
    /// The `state` label of `pharos_subtitle_timing_poll_total`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unchecked => "unchecked",
            Self::Checking => "checking",
            Self::Checked => "checked",
            Self::Retimed => "retimed",
        }
    }
}

/// One text track's timing state and generation (FR-030, FR-034).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackTiming {
    pub index: u32,
    pub state: Timing,
    /// `<TIMING_GENERATION>.<checked_at>-<hash>`: changes when the check
    /// redoes the track, stores another correction, or the code's generation
    /// is raised.
    pub generation: String,
}

/// The timing state of each of `item`'s text tracks, from the same lookup
/// that serves the correction, so the state says what is served. `checking`
/// is whether a check for the item is queued or running.
pub async fn timing_states<S: SubtitleCheckStore>(
    store: &S,
    policy: Policy,
    item: &MediaItem,
    checking: bool,
) -> Vec<TrackTiming> {
    let mut out = Vec::new();
    for c in candidates_for(item).await.iter().filter(|c| c.is_text()) {
        let (found, _, stamp) =
            lookup_row(store, policy, item, c.index, Ask::default(), true).await;
        // A row with no verdict is a retry waiting, not a result.
        let pending = stamp.as_ref().is_some_and(|s| s.pending);
        let state = match found {
            Ok(_) => Timing::Retimed,
            Err(Outcome::NoCorrection | Outcome::NotTrusted) if !pending => Timing::Checked,
            Err(_) if checking => Timing::Checking,
            Err(_) => Timing::Unchecked,
        };
        out.push(TrackTiming {
            index: c.index,
            state,
            generation: format!(
                "{TIMING_GENERATION}.{}",
                stamp.map_or_else(|| "0".into(), |s| s.text)
            ),
        });
    }
    out
}

/// Counts a track request whose `g` (the timing generation its URL carried)
/// is not the track's current one, as
/// `pharos_subtitle_timing_stale_request_total{route}` (spec 040 FR-034): a
/// player still holding an old fetch after a retime, which a generation
/// bump must have replaced. Logs the requested and current values. Returns
/// whether the request was stale; a request with no `g`, or for a track with
/// no timing state, is neither.
pub async fn note_generation<S: SubtitleCheckStore>(
    store: &S,
    policy: Policy,
    item: &MediaItem,
    stream_index: u32,
    requested: Option<&str>,
    route: &'static str,
) -> bool {
    let Some(requested) = requested else {
        return false;
    };
    let states = timing_states(store, policy, item, false).await;
    let Some(now) = states.iter().find(|t| t.index == stream_index) else {
        return false;
    };
    if now.generation == requested {
        return false;
    }
    metrics::counter!("pharos_subtitle_timing_stale_request_total", "route" => route).increment(1);
    tracing::info!(
        media.id = item.id,
        stream_index,
        route,
        requested,
        current = %now.generation,
        "subtitle requested under an old timing generation"
    );
    true
}

/// Counts one poll of an item's timing states in
/// `pharos_subtitle_timing_poll_total{state}` under the worst state it saw,
/// so a poll with a track still checking reads as checking (FR-031).
pub fn count_poll(states: impl IntoIterator<Item = Timing>) -> Timing {
    let seen: Vec<Timing> = states.into_iter().collect();
    let worst = [Timing::Checking, Timing::Retimed, Timing::Checked]
        .into_iter()
        .find(|w| seen.contains(w))
        .unwrap_or(Timing::Unchecked);
    metrics::counter!("pharos_subtitle_timing_poll_total", "state" => worst.label()).increment(1);
    worst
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

    #[test]
    fn a_poll_counts_under_the_worst_state_it_saw() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let snap = pharos_test_metrics::snapshotter(&rec);
        let _guard = metrics::set_default_local_recorder(&rec);
        use Timing::*;
        assert_eq!(count_poll([Retimed, Checking, Checked]), Checking);
        assert_eq!(count_poll([Checked, Retimed]), Retimed);
        assert_eq!(count_poll([Unchecked, Checked]), Checked);
        assert_eq!(count_poll([]), Unchecked);
        assert_eq!(count_poll([Retimed]), Retimed);
        let mut seen: Vec<(String, u64)> = snap
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, ..)| ck.key().name() == "pharos_subtitle_timing_poll_total")
            .map(|(ck, _, _, v)| {
                let DebugValue::Counter(c) = v else { panic!() };
                (ck.key().labels().map(|l| l.value().to_owned()).collect(), c)
            })
            .collect();
        seen.sort();
        assert_eq!(
            seen,
            [
                ("checked".to_owned(), 1),
                ("checking".to_owned(), 1),
                ("retimed".to_owned(), 2),
                ("unchecked".to_owned(), 1),
            ]
        );
    }

    #[tokio::test]
    async fn a_request_under_an_old_generation_is_counted_stale() {
        let rec = metrics_util::debugging::DebuggingRecorder::new();
        let snap = pharos_test_metrics::snapshotter(&rec);
        let _guard = metrics::set_default_local_recorder(&rec);
        let s = shelf(REF).await;
        let now = timing_states(&s.store, DEFAULT, &s.item, false).await;
        let (index, current) = (now[0].index, now[0].generation.clone());
        async fn note(s: &Shelf, index: u32, g: Option<&str>) -> bool {
            note_generation(&s.store, DEFAULT, &s.item, index, g, "vtt").await
        }
        assert!(!note(&s, index, None).await, "no g is no claim");
        assert!(
            !note(&s, index, Some(&current)).await,
            "the current generation"
        );
        assert!(note(&s, index, Some("0.0")).await, "an old generation");
        let stale: Vec<u64> = snap
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(ck, ..)| ck.key().name() == "pharos_subtitle_timing_stale_request_total")
            .map(|(.., v)| {
                let DebugValue::Counter(c) = v else { panic!() };
                c
            })
            .collect();
        assert_eq!(stale, [1]);
    }

    #[tokio::test]
    async fn each_text_track_says_where_its_check_stands() {
        let s = shelf(REF).await;
        let now = |checking| timing_states(&s.store, DEFAULT, &s.item, checking);
        let t = now(false).await;
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].state, Timing::Retimed);
        let retimed_generation = t[0].generation.clone();
        assert!(retimed_generation.starts_with(&format!("{TIMING_GENERATION}.0-")));
        // A speech correction the policy leaves off is checked, not retimed.
        let speech = shelf(SPEECH).await;
        let t = timing_states(&speech.store, DEFAULT, &speech.item, false).await;
        assert_eq!(t[0].state, Timing::Checked);
        // Nothing to move.
        let mut row = s.store.subtitle_checks(1).await.unwrap().remove(0);
        row.verdict = Some("fits".into());
        row.checked_at = 1_234;
        s.store.put_subtitle_check(row.clone()).await.unwrap();
        let t = now(false).await;
        assert_eq!(t[0].state, Timing::Checked);
        assert!(t[0]
            .generation
            .starts_with(&format!("{TIMING_GENERATION}.1234-")));
        // Another correction stored in the same second is another generation.
        assert_ne!(t[0].generation, retimed_generation);
        // An older checker's row says nothing: checking while a check runs.
        row.check_version = 1;
        s.store.put_subtitle_check(row).await.unwrap();
        assert_eq!(now(false).await[0].state, Timing::Unchecked);
        assert_eq!(now(true).await[0].state, Timing::Checking);
        // A retry waiting (no verdict yet) is no result.
        let mut waiting = s.store.subtitle_checks(1).await.unwrap().remove(0);
        waiting.check_version = crate::subtitle_check::CHECK_VERSION;
        waiting.verdict = None;
        s.store.put_subtitle_check(waiting.clone()).await.unwrap();
        assert_eq!(now(true).await[0].state, Timing::Checking);
        assert_eq!(now(false).await[0].state, Timing::Unchecked);
        waiting.check_version = 1;
        waiting.verdict = Some("fits".into());
        s.store.put_subtitle_check(waiting).await.unwrap();
        // The policy serving nothing at all shows nothing either.
        // A current row the policy leaves off is still checked, and a track
        // with no current row is unchecked.
        let off = timing_states(&s.store, Policy::default(), &s.item, false).await;
        assert_eq!(off[0].state, Timing::Unchecked);
        let mut current = s.store.subtitle_checks(1).await.unwrap().remove(0);
        current.check_version = crate::subtitle_check::CHECK_VERSION;
        s.store.put_subtitle_check(current).await.unwrap();
        let off = timing_states(&s.store, Policy::default(), &s.item, true).await;
        assert_eq!(off[0].state, Timing::Checked);
        assert!(off[0]
            .generation
            .starts_with(&format!("{TIMING_GENERATION}.1234-")));
        assert_eq!(
            [
                Timing::Unchecked,
                Timing::Checking,
                Timing::Checked,
                Timing::Retimed
            ]
            .map(Timing::label),
            ["unchecked", "checking", "checked", "retimed"]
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

    /// V1568: the stamp a burned segment is keyed by follows the correction.
    #[test]
    fn a_corrections_stamp_follows_its_pieces_and_ratio() {
        let fix = |ratio: f64, pieces: Vec<(i64, i64)>| Correction::new(ratio, pieces).unwrap();
        let base = stamp(&fix(1.0, vec![(0, 1500)]));
        assert_eq!(base, stamp(&fix(1.0, vec![(0, 1500)])));
        assert_ne!(base, stamp(&fix(1.0, vec![(0, 1600)])));
        assert_ne!(base, stamp(&fix(1.0, vec![(0, 1500), (60_000, 900)])));
        assert_ne!(base, stamp(&fix(1.001, vec![(0, 1500)])));
    }
}
