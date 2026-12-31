//! Places played from a download while the server could not be told, sent
//! once it can (spec 051 FR-101–FR-103, ADR-0167). The device dates each
//! record; the server keeps one only when it is newer than the item's last
//! play it holds, so an evening watched online after the flight is not undone
//! by the older offline record (V1569).

use pharos_core::{
    DomainError, MediaItem, MediaKind, MediaStore, OfflinePlay, OfflineWrite, User, UserDataStore,
    UserItemData,
};

use crate::services::library::DetailError;
use crate::services::play_state::{announce, finished};
use crate::state::AppState;
use crate::sync_recovery::now_unix_secs;

/// What became of one offline record. The `label()` strings are a dashboard
/// contract for `pharos_offline_progress_total{outcome}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Stored as the item's resume point.
    Kept,
    /// Stored as a finished play: marked played, resume point cleared.
    Finished,
    /// The server holds a play as new or newer: nothing stored.
    Older,
    /// The server already stored this very record (the same record id): a
    /// retry whose first answer was lost. Nothing stored.
    Repeat,
    /// Not finished and under the minimum resume point (ADR-0114): nothing
    /// stored, as a live stop there would store nothing.
    BelowMinimum,
    /// The item is gone or hidden from this user, or is a book (whose place is
    /// `setReadPosition`'s): nothing stored, and the device drops the record.
    Refused,
    /// The store could not be read or written: nothing stored, the device
    /// sends the record again later.
    StoreError,
}

impl Verdict {
    pub const ALL: [Verdict; 7] = [
        Verdict::Kept,
        Verdict::Finished,
        Verdict::Older,
        Verdict::Repeat,
        Verdict::BelowMinimum,
        Verdict::Refused,
        Verdict::StoreError,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Verdict::Kept => "kept",
            Verdict::Finished => "finished",
            Verdict::Older => "older",
            Verdict::Repeat => "repeat",
            Verdict::BelowMinimum => "below_minimum",
            Verdict::Refused => "refused",
            Verdict::StoreError => "store_error",
        }
    }

    fn record(self) {
        metrics::counter!("pharos_offline_progress_total", "outcome" => self.label()).increment(1);
    }
}

/// One record as the device sent it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    pub item: u64,
    pub position_ms: u64,
    /// The device saw the end.
    pub finished: bool,
    /// When it was played, unix ms on the device's clock; 0 means now.
    pub at_ms: i64,
    /// The device's id for the record, the same on every send of it; 0 when
    /// it sent none (a client older than schema 62).
    pub record_id: u64,
}

/// Why a record has no stored state to answer with.
#[derive(Debug)]
pub enum RecordError {
    /// The item is a book: its place goes through `setReadPosition`.
    Book,
    Item(DetailError),
}

/// The unix second a record was played: 0 or less means now, and a time
/// ahead of `now_secs` counts as now so a fast clock cannot outrank every
/// later play (the same rule as `user_data::read_time_secs`).
pub fn played_at_secs(at_ms: i64, now_secs: i64) -> i64 {
    crate::services::user_data::read_time_secs(at_ms, now_secs)
}

/// Whether [`played_at_secs`] put the record at now (no time, or one ahead of
/// `now_secs`): then a retry of the same record lands at a later now, so the
/// time alone cannot tell it from a new play.
pub fn moved_to_now(at_ms: i64, now_secs: i64) -> bool {
    at_ms <= 0 || at_ms / 1000 > now_secs
}

/// What `record` does to `data`, held at `data.last_played_at`: the verdict,
/// and the state to store when it is `Kept` or `Finished`. Pure, so the
/// newer-wins rule is tested without a store (V1569). The store applies the
/// same comparison again in its write, so a play stored meanwhile wins.
///
/// `at_moved` is [`moved_to_now`]: a finished record without an id, put at
/// now over a row that is already finished, may be the retry of one the
/// server stored whose answer was lost, so it counts no second play (it is
/// `Older`). A record with an id (`has_id`) is told from its retry by the id
/// in the store's write instead, so a second watch counts.
pub fn decide(
    data: UserItemData,
    position_ticks: u64,
    is_finished: bool,
    below_minimum: bool,
    at_secs: i64,
    at_moved: bool,
    has_id: bool,
) -> (Verdict, Option<UserItemData>) {
    if data.last_played_at >= at_secs {
        return (Verdict::Older, None);
    }
    if is_finished && at_moved && !has_id && data.played && data.last_played_position_ticks == 0 {
        return (Verdict::Older, None);
    }
    if !is_finished && below_minimum {
        return (Verdict::BelowMinimum, None);
    }
    let mut next = data;
    next.last_played_at = at_secs;
    if is_finished {
        next.played = true;
        next.play_count = next.play_count.saturating_add(1);
        next.last_played_position_ticks = 0;
        (Verdict::Finished, Some(next))
    } else {
        next.last_played_position_ticks = position_ticks;
        (Verdict::Kept, Some(next))
    }
}

/// Stores `record` for `user` when it is newer than the item's last play the
/// server holds, and announces the new state so every connected client moves
/// its rails. Answers the verdict and the state as it now stands. Every
/// record is logged with its item, both times and the verdict (FR-102).
pub async fn record(
    state: &AppState,
    user: &User,
    record: Record,
) -> Result<(Verdict, UserItemData), RecordError> {
    let refuse = |error: RecordError, reason: &str| {
        Verdict::Refused.record();
        tracing::info!(
            media.id = record.item,
            user.id = %user.id.0,
            position_ms = record.position_ms,
            sent_at_ms = record.at_ms,
            record_id = record.record_id,
            verdict = Verdict::Refused.label(),
            reason,
            "offline progress refused, nothing stored"
        );
        error
    };
    if let Err(hidden) =
        crate::services::access::check_item(state, user, record.item, "offline_progress").await
    {
        let reason = hidden.label();
        if matches!(hidden, crate::services::access::ItemHidden::Unavailable(_)) {
            // The policy could not be read: not a refusal, the device retries.
            Verdict::StoreError.record();
            tracing::warn!(
                media.id = record.item,
                user.id = %user.id.0,
                sent_at_ms = record.at_ms,
                record_id = record.record_id,
                verdict = Verdict::StoreError.label(),
                step = "access check",
                "offline progress not stored"
            );
            return Err(RecordError::Item(DetailError::Hidden(hidden)));
        }
        return Err(refuse(
            RecordError::Item(DetailError::Hidden(hidden)),
            reason,
        ));
    }
    let item: MediaItem = match state.stores.get(record.item).await {
        Ok(item) => item,
        Err(DomainError::NotFound(_)) => {
            return Err(refuse(
                RecordError::Item(DetailError::NotFound),
                "not_found",
            ));
        }
        Err(e) => return Err(store_error(record, user, "item read", e)),
    };
    if item.kind == MediaKind::Book {
        return Err(refuse(RecordError::Book, "book"));
    }
    let runtime = item.probe.run_time_ticks().unwrap_or(0);
    let position = record.position_ms.saturating_mul(10_000);
    let is_finished = record.finished
        || finished(
            runtime,
            position,
            state.played_threshold_pct,
            state.is_audiobook(&item),
        );
    let below = state
        .min_resume
        .below(item.kind, runtime, position)
        .is_some();
    let now_secs = now_unix_secs();
    let at_secs = played_at_secs(record.at_ms, now_secs);
    let at_moved = moved_to_now(record.at_ms, now_secs);

    let write_guard = state.user_data_writes.lock(user.id, record.item).await;
    let held = state
        .stores
        .get_user_data(user.id, record.item)
        .await
        .map_err(|e| store_error(record, user, "user data read", e))?;
    let (mut verdict, next) = decide(
        held,
        position,
        is_finished,
        below,
        at_secs,
        at_moved,
        record.record_id != 0,
    );
    // The write compares again: another replica may have stored a newer
    // play since the read above, and that play wins (V1569).
    let mut lost_race = false;
    let now = match next {
        Some(_) => {
            let play = OfflinePlay {
                position_ticks: position,
                finished: is_finished,
                at: at_secs,
                at_moved,
                record_id: record.record_id,
            };
            match state
                .stores
                .record_offline_play(user.id, record.item, play)
                .await
                .map_err(|e| store_error(record, user, "user data write", e))?
            {
                OfflineWrite::Stored(stored) => Some(stored),
                OfflineWrite::NotNewer => {
                    verdict = Verdict::Older;
                    lost_race = true;
                    None
                }
                OfflineWrite::Repeat => {
                    verdict = Verdict::Repeat;
                    lost_race = true;
                    None
                }
            }
        }
        // Not newer, with an id: a retry of an accepted record carries the
        // same time, so the time alone would call it older. The store's
        // accepted ids tell it, and nothing is written (CR #1638).
        // So too a record under the minimum: an accepted one whose retry
        // the minimum now refuses (a server restarted with a higher one).
        None if matches!(verdict, Verdict::Older | Verdict::BelowMinimum)
            && record.record_id != 0 =>
        {
            if state
                .stores
                .offline_record_accepted(user.id, record.item, record.record_id)
                .await
                .map_err(|e| store_error(record, user, "record id read", e))?
            {
                verdict = Verdict::Repeat;
            }
            None
        }
        None => None,
    };
    let stored = now.is_some();
    let now = match now {
        Some(now) => now,
        None if lost_race => state
            .stores
            .get_user_data(user.id, record.item)
            .await
            .map_err(|e| store_error(record, user, "user data read", e))?,
        None => held,
    };
    drop(write_guard);
    verdict.record();
    tracing::info!(
        media.id = record.item,
        user.id = %user.id.0,
        position_ms = record.position_ms,
        device_finished = record.finished,
        finished = is_finished,
        sent_at = at_secs,
        sent_at_ms = record.at_ms,
        record_id = record.record_id,
        held_at = held.last_played_at,
        at_moved,
        lost_race,
        verdict = verdict.label(),
        "offline progress"
    );
    if stored {
        announce(state, user, record.item, now, runtime);
    }
    Ok((verdict, now))
}

fn store_error(record: Record, user: &User, step: &'static str, e: DomainError) -> RecordError {
    Verdict::StoreError.record();
    tracing::warn!(
        media.id = record.item,
        user.id = %user.id.0,
        sent_at_ms = record.at_ms,
        record_id = record.record_id,
        verdict = Verdict::StoreError.label(),
        step,
        error = %e,
        "offline progress not stored"
    );
    RecordError::Item(DetailError::Store(e))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;

    const S: u64 = pharos_core::time::TICKS_PER_SECOND;

    fn held(at: i64, ticks: u64) -> UserItemData {
        UserItemData {
            last_played_at: at,
            last_played_position_ticks: ticks,
            ..UserItemData::default()
        }
    }

    #[test]
    fn labels_are_distinct() {
        let mut labels: Vec<_> = Verdict::ALL.iter().map(|v| v.label()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), Verdict::ALL.len());
    }

    #[test]
    fn a_record_put_at_now_is_told_apart() {
        assert!(moved_to_now(0, 1_000));
        assert!(moved_to_now(-5, 1_000));
        assert!(moved_to_now(1_001_000, 1_000), "a fast device clock");
        assert!(!moved_to_now(1_000_999, 1_000));
        assert!(!moved_to_now(400_000, 1_000));
        assert_eq!(played_at_secs(1_060_000, 1_000), 1_000);
    }

    #[test]
    fn a_second_watch_with_an_id_counts_and_its_retry_is_the_stores_to_refuse() {
        let (_, first) = decide(held(100, 40 * S), 0, true, true, 1_000, true, true);
        let first = first.expect("stored");
        // Finished again, put at now over a finished row: with an id it is a
        // new play (the store refuses a retry by the id it keeps).
        let (verdict, next) = decide(first, 0, true, true, 1_005, true, true);
        assert_eq!(verdict, Verdict::Finished);
        assert_eq!(next.expect("stored").play_count, 2);
    }

    #[test]
    fn a_retried_finish_put_at_now_counts_one_play() {
        // A fast device clock: stored at server second 1000, the answer lost.
        let (verdict, first) = decide(held(100, 40 * S), 0, true, true, 1_000, true, false);
        assert_eq!(verdict, Verdict::Finished);
        let first = first.expect("stored");
        // The retry lands at 1005, after the 1000 it stored: not a second play.
        let (verdict, next) = decide(first, 0, true, true, 1_005, true, false);
        assert_eq!(verdict, Verdict::Older);
        assert!(next.is_none());
        // A dated record over a finished row is a play watched again.
        assert_eq!(
            decide(first, 0, true, true, 1_005, false, false).0,
            Verdict::Finished
        );
        // A place that is not finished is the same on every retry.
        assert_eq!(
            decide(first, 600 * S, false, false, 1_005, true, false).0,
            Verdict::Kept
        );
    }

    #[test]
    fn a_newer_record_moves_the_resume_point() {
        let (verdict, next) = decide(held(100, 5 * S), 600 * S, false, false, 200, false, false);
        assert_eq!(verdict, Verdict::Kept);
        let next = next.expect("stored");
        assert_eq!(next.last_played_position_ticks, 600 * S);
        assert_eq!(next.last_played_at, 200);
        assert!(!next.played);
    }

    #[test]
    fn an_older_record_never_undoes_a_later_play() {
        // Watched online at 300 after the flight's record at 200 (V1569).
        let (verdict, next) = decide(held(300, 900 * S), 600 * S, false, false, 200, false, false);
        assert_eq!(verdict, Verdict::Older);
        assert!(next.is_none());
        // The same second counts as held: the server's play stands.
        assert_eq!(
            decide(held(200, 0), 600 * S, true, false, 200, false, false).0,
            Verdict::Older
        );
    }

    #[test]
    fn a_finished_record_marks_played_and_clears_the_point() {
        let mut was = held(100, 40 * S);
        was.play_count = 2;
        let (verdict, next) = decide(was, 0, true, true, 200, false, false);
        assert_eq!(verdict, Verdict::Finished);
        let next = next.expect("stored");
        assert!(next.played);
        assert_eq!(next.play_count, 3);
        assert_eq!(next.last_played_position_ticks, 0);
    }

    #[test]
    fn a_peek_under_the_minimum_stores_nothing() {
        let (verdict, next) = decide(held(100, 900 * S), 20 * S, false, true, 200, false, false);
        assert_eq!(verdict, Verdict::BelowMinimum);
        assert!(next.is_none());
    }

    #[test]
    fn a_time_ahead_of_the_server_counts_as_now() {
        assert_eq!(played_at_secs(9_000_000, 1_000), 1_000);
        assert_eq!(played_at_secs(0, 1_000), 1_000);
        assert_eq!(played_at_secs(500_000, 1_000), 500);
    }
}
