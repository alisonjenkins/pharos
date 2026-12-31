//! `UserDataStore` impl for `SqliteStore` (T33).
//!
//! Schema: `migrations/sqlite/0004_user_data.sql`. One row per
//! `(user_id, item_id)`. Missing rows are reported as `UserItemData::default()`
//! so callers don't branch on existence.

use crate::sqlite::SqliteStore;
use pharos_core::{
    DomainError, DomainResult, MediaId, MediaKind, PlaybackProgress, UserDataStore, UserId,
    UserItemData,
};

fn map_err<E: std::fmt::Display>(e: E) -> DomainError {
    DomainError::Backend(e.to_string())
}

/// One `user_data` row as SELECTed here: played, play_count, position ticks,
/// is_favorite, last_played_at, then the two nullable track selections.
type UserDataRow = (i64, i64, i64, i64, i64, Option<i64>, Option<i64>);
/// The same row with its `item_id` in front, for the bulk read.
type UserDataRowWithId = (i64, i64, i64, i64, i64, i64, Option<i64>, Option<i64>);

fn media_id_i64(id: MediaId) -> DomainResult<i64> {
    i64::try_from(id).map_err(|e| DomainError::Backend(format!("id overflow: {e}")))
}

/// How many item ids one `user_data_bulk` query binds: under SQLite's
/// 32766 host-parameter cap with the user id (B1087).
const BULK_IDS_PER_QUERY: usize = 30_000;

impl UserDataStore for SqliteStore {
    #[tracing::instrument(skip(self), fields(user.id = %user.0, media.id = %item))]
    async fn get_user_data(&self, user: UserId, item: MediaId) -> DomainResult<UserItemData> {
        let id_bytes = user.0.as_bytes().to_vec();
        let item_i64 = media_id_i64(item)?;
        let row: Option<UserDataRow> = sqlx::query_as(
            "SELECT played, play_count, last_played_position_ticks, is_favorite, last_played_at,
                    audio_stream_index, subtitle_stream_index
             FROM user_data WHERE user_id = ? AND item_id = ?",
        )
        .bind(id_bytes)
        .bind(item_i64)
        .fetch_optional(self.pool())
        .await
        .map_err(map_err)?;
        Ok(row.map(row_to_data).unwrap_or_default())
    }

    #[tracing::instrument(skip(self, progress), fields(user.id = %user.0, media.id = %item))]
    async fn record_playback_progress(
        &self,
        user: UserId,
        item: MediaId,
        progress: PlaybackProgress,
    ) -> DomainResult<UserItemData> {
        let id_bytes = user.0.as_bytes().to_vec();
        let item_i64 = media_id_i64(item)?;
        let pos_i64 = i64::try_from(progress.position_ticks)
            .map_err(|e| DomainError::Backend(format!("position overflow: {e}")))?;
        let row: Option<UserDataRow> = sqlx::query_as(
            "INSERT INTO user_data
               (user_id, item_id, played, play_count, last_played_position_ticks,
                is_favorite, last_played_at, audio_stream_index, subtitle_stream_index)
             VALUES (?, ?, 0, 0, ?, 0, ?, ?, ?)
             ON CONFLICT(user_id, item_id) DO UPDATE SET
               last_played_position_ticks = excluded.last_played_position_ticks,
               last_played_at = excluded.last_played_at,
               audio_stream_index = COALESCE(excluded.audio_stream_index, user_data.audio_stream_index),
               subtitle_stream_index = COALESCE(excluded.subtitle_stream_index, user_data.subtitle_stream_index)
             WHERE CASE WHEN ? = 1
                     THEN user_data.last_played_at < excluded.last_played_at
                     ELSE user_data.last_played_at <= excluded.last_played_at + ?
                   END
             RETURNING played, play_count, last_played_position_ticks, is_favorite,
                       last_played_at, audio_stream_index, subtitle_stream_index",
        )
        .bind(id_bytes)
        .bind(item_i64)
        .bind(pos_i64)
        .bind(progress.at)
        .bind(progress.audio_stream_index.map(i64::from))
        .bind(progress.subtitle_stream_index.map(i64::from))
        .bind(i64::from(progress.only_if_newer))
        .bind(pharos_core::LIVE_WRITE_SKEW_SECS)
        .fetch_optional(self.pool())
        .await
        .map_err(map_err)?;
        match row {
            Some(row) => Ok(row_to_data(row)),
            // The stored row is newer than this report (it was held back and
            // a later write, e.g. a Stopped, got there first): keep the row.
            None => self.get_user_data(user, item).await,
        }
    }

    #[tracing::instrument(skip(self, stop), fields(user.id = %user.0, media.id = %item))]
    async fn record_playback_stop(
        &self,
        user: UserId,
        item: MediaId,
        stop: pharos_core::PlaybackStop,
    ) -> DomainResult<Option<UserItemData>> {
        let pos = if stop.finished {
            0
        } else {
            stop.position_ticks
        };
        let pos_i64 = i64::try_from(pos)
            .map_err(|e| DomainError::Backend(format!("position overflow: {e}")))?;
        // The inserted row is the stop on its own: played and a count of 1
        // when finished. On conflict those columns carry the increment.
        let row: Option<UserDataRow> = sqlx::query_as(
            "INSERT INTO user_data
               (user_id, item_id, played, play_count, last_played_position_ticks,
                is_favorite, last_played_at, audio_stream_index, subtitle_stream_index)
             VALUES (?, ?, ?, ?, ?, 0, ?, ?, ?)
             ON CONFLICT(user_id, item_id) DO UPDATE SET
               played = MAX(user_data.played, excluded.played),
               play_count = user_data.play_count + excluded.play_count,
               last_played_position_ticks = excluded.last_played_position_ticks,
               last_played_at = excluded.last_played_at,
               audio_stream_index = COALESCE(excluded.audio_stream_index, user_data.audio_stream_index),
               subtitle_stream_index = COALESCE(excluded.subtitle_stream_index, user_data.subtitle_stream_index)
             WHERE user_data.last_played_at <= excluded.last_played_at + ?
             RETURNING played, play_count, last_played_position_ticks, is_favorite,
                       last_played_at, audio_stream_index, subtitle_stream_index",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(media_id_i64(item)?)
        .bind(i64::from(stop.finished))
        .bind(i64::from(stop.finished))
        .bind(pos_i64)
        .bind(stop.at)
        .bind(stop.audio_stream_index.map(i64::from))
        .bind(stop.subtitle_stream_index.map(i64::from))
        .bind(pharos_core::LIVE_WRITE_SKEW_SECS)
        .fetch_optional(self.pool())
        .await
        .map_err(map_err)?;
        Ok(row.map(row_to_data))
    }

    #[tracing::instrument(skip(self, play), fields(user.id = %user.0, media.id = %item))]
    async fn record_offline_play(
        &self,
        user: UserId,
        item: MediaId,
        play: pharos_core::OfflinePlay,
    ) -> DomainResult<pharos_core::OfflineWrite> {
        let id_bytes = user.0.as_bytes().to_vec();
        let item_i64 = media_id_i64(item)?;
        let pos = if play.finished {
            0
        } else {
            play.position_ticks
        };
        let pos_i64 = i64::try_from(pos)
            .map_err(|e| DomainError::Backend(format!("position overflow: {e}")))?;
        let record_id = crate::offline_record_id(play.record_id);
        let mut tx = self.pool().begin().await.map_err(map_err)?;
        // A record with an id is told from its retry by the ids this item
        // accepted, the newest OFFLINE_RECORD_HISTORY of them, so a retry
        // is refused even after another record wrote the row (ADR-0167).
        // Taken first, in the same transaction as the write: a retry racing
        // on another replica finds it taken.
        if let Some(id) = record_id {
            let taken = sqlx::query(
                "INSERT INTO offline_record_history (user_id, item_id, record_id)
                 VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
            )
            .bind(id_bytes.clone())
            .bind(item_i64)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(map_err)?
            .rows_affected();
            if taken == 0 {
                tx.rollback().await.map_err(map_err)?;
                return Ok(pharos_core::OfflineWrite::Repeat);
            }
        }
        // The inserted row is the play on its own: played and a count of 1
        // when finished. On conflict those columns carry the increment. A
        // record without an id falls back to the moved-time guard.
        let row: Option<UserDataRow> = sqlx::query_as(
            "INSERT INTO user_data
               (user_id, item_id, played, play_count, last_played_position_ticks,
                is_favorite, last_played_at, audio_stream_index, subtitle_stream_index,
                offline_record_id)
             VALUES (?, ?, ?, ?, ?, 0, ?, NULL, NULL, ?)
             ON CONFLICT(user_id, item_id) DO UPDATE SET
               played = MAX(user_data.played, excluded.played),
               play_count = user_data.play_count + excluded.play_count,
               last_played_position_ticks = excluded.last_played_position_ticks,
               last_played_at = excluded.last_played_at,
               offline_record_id = excluded.offline_record_id
             WHERE user_data.last_played_at < excluded.last_played_at
               AND (excluded.offline_record_id IS NULL
                    OR user_data.offline_record_id IS NOT excluded.offline_record_id)
               AND NOT (? = 1 AND user_data.played = 1
                        AND user_data.last_played_position_ticks = 0)
             RETURNING played, play_count, last_played_position_ticks, is_favorite,
                       last_played_at, audio_stream_index, subtitle_stream_index",
        )
        .bind(id_bytes.clone())
        .bind(item_i64)
        .bind(i64::from(play.finished))
        .bind(i64::from(play.finished))
        .bind(pos_i64)
        .bind(play.at)
        .bind(record_id)
        .bind(i64::from(
            play.finished && play.at_moved && record_id.is_none(),
        ))
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_err)?;
        let Some(row) = row else {
            // Not newer: nothing stored, and the id is not kept as accepted.
            tx.rollback().await.map_err(map_err)?;
            return Ok(pharos_core::OfflineWrite::NotNewer);
        };
        if record_id.is_some() {
            sqlx::query(
                "DELETE FROM offline_record_history
                 WHERE user_id = ? AND item_id = ? AND rowid NOT IN (
                   SELECT rowid FROM offline_record_history
                   WHERE user_id = ? AND item_id = ?
                   ORDER BY rowid DESC LIMIT ?)",
            )
            .bind(id_bytes.clone())
            .bind(item_i64)
            .bind(id_bytes)
            .bind(item_i64)
            .bind(crate::OFFLINE_RECORD_HISTORY)
            .execute(&mut *tx)
            .await
            .map_err(map_err)?;
        }
        tx.commit().await.map_err(map_err)?;
        Ok(pharos_core::OfflineWrite::Stored(row_to_data(row)))
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0, media.id = %item))]
    async fn offline_record_accepted(
        &self,
        user: UserId,
        item: MediaId,
        record_id: u64,
    ) -> DomainResult<bool> {
        let Some(id) = crate::offline_record_id(record_id) else {
            return Ok(false);
        };
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM offline_record_history
             WHERE user_id = ? AND item_id = ? AND record_id = ?",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(media_id_i64(item)?)
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(map_err)?;
        Ok(found.is_some())
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0, media.id = %item))]
    async fn set_resume_position_if(
        &self,
        user: UserId,
        item: MediaId,
        position_ticks: u64,
        expect: pharos_core::ResumeMark,
    ) -> DomainResult<Option<UserItemData>> {
        let ticks = |t: u64| {
            i64::try_from(t).map_err(|e| DomainError::Backend(format!("position overflow: {e}")))
        };
        let row: Option<UserDataRow> = sqlx::query_as(
            "UPDATE user_data SET last_played_position_ticks = ?
             WHERE user_id = ? AND item_id = ?
               AND last_played_position_ticks = ? AND last_played_at = ?
               AND played = ? AND play_count = ?
             RETURNING played, play_count, last_played_position_ticks, is_favorite,
                       last_played_at, audio_stream_index, subtitle_stream_index",
        )
        .bind(ticks(position_ticks)?)
        .bind(user.0.as_bytes().to_vec())
        .bind(media_id_i64(item)?)
        .bind(ticks(expect.position_ticks)?)
        .bind(expect.last_played_at)
        .bind(i64::from(expect.played))
        .bind(i64::from(expect.play_count))
        .fetch_optional(self.pool())
        .await
        .map_err(map_err)?;
        Ok(row.map(row_to_data))
    }

    #[tracing::instrument(skip(self, data), fields(user.id = %user.0, media.id = %item))]
    async fn set_user_data(
        &self,
        user: UserId,
        item: MediaId,
        data: UserItemData,
    ) -> DomainResult<()> {
        let id_bytes = user.0.as_bytes().to_vec();
        let item_i64 = media_id_i64(item)?;
        let played: i64 = if data.played { 1 } else { 0 };
        let fav: i64 = if data.is_favorite { 1 } else { 0 };
        let pos_i64 = i64::try_from(data.last_played_position_ticks)
            .map_err(|e| DomainError::Backend(format!("position overflow: {e}")))?;
        let pc_i64 = i64::from(data.play_count);
        sqlx::query(
            "INSERT INTO user_data
               (user_id, item_id, played, play_count, last_played_position_ticks,
                is_favorite, last_played_at, audio_stream_index, subtitle_stream_index)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(user_id, item_id) DO UPDATE SET
               played = excluded.played,
               play_count = excluded.play_count,
               last_played_position_ticks = excluded.last_played_position_ticks,
               is_favorite = excluded.is_favorite,
               last_played_at = excluded.last_played_at,
               -- A write that carries no selection must not erase one already
               -- recorded: progress reports arrive far more often than track
               -- changes, and most of them know nothing about tracks.
               audio_stream_index = COALESCE(excluded.audio_stream_index, user_data.audio_stream_index),
               subtitle_stream_index = COALESCE(excluded.subtitle_stream_index, user_data.subtitle_stream_index)",
        )
        .bind(id_bytes)
        .bind(item_i64)
        .bind(played)
        .bind(pc_i64)
        .bind(pos_i64)
        .bind(fav)
        .bind(data.last_played_at)
        .bind(data.audio_stream_index.map(i64::from))
        .bind(data.subtitle_stream_index.map(i64::from))
        .execute(self.pool())
        .await
        .map_err(map_err)?;
        Ok(())
    }

    #[tracing::instrument(skip(self, items), fields(user.id = %user.0, count = items.len()))]
    async fn user_data_bulk(
        &self,
        user: UserId,
        items: &[MediaId],
    ) -> DomainResult<Vec<UserItemData>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let id_bytes = user.0.as_bytes().to_vec();
        let mut by_id: std::collections::HashMap<i64, UserItemData> =
            std::collections::HashMap::new();
        // SQLite caps host parameters at 32766 (B1087), and a whole music
        // library's tracks can pass that, so the ids go in chunks.
        for chunk in items.chunks(BULK_IDS_PER_QUERY) {
            // sqlx's macro `query!` can't bind a variadic IN — build the
            // placeholder list dynamically. Inputs are u64s, no SQL
            // injection risk.
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT item_id, played, play_count, last_played_position_ticks,
                        is_favorite, last_played_at, audio_stream_index, subtitle_stream_index
                 FROM user_data
                 WHERE user_id = ? AND item_id IN ({placeholders})"
            );
            let mut q = sqlx::query_as::<_, UserDataRowWithId>(sqlx::AssertSqlSafe(sql));
            q = q.bind(id_bytes.clone());
            for id in chunk {
                q = q.bind(media_id_i64(*id)?);
            }
            let rows = q.fetch_all(self.pool()).await.map_err(map_err)?;
            for (id, played, pc, pos, fav, lp, ai, si) in rows {
                by_id.insert(id, row_to_data((played, pc, pos, fav, lp, ai, si)));
            }
        }
        let mut out = Vec::with_capacity(items.len());
        for id in items {
            let key = media_id_i64(*id)?;
            out.push(by_id.get(&key).copied().unwrap_or_default());
        }
        Ok(out)
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0))]
    async fn resumable_items(&self, user: UserId) -> DomainResult<Vec<MediaId>> {
        let id_bytes = user.0.as_bytes().to_vec();
        let rows: Vec<(i64,)> = sqlx::query_as(
            "SELECT item_id FROM user_data
             WHERE user_id = ? AND last_played_position_ticks > 0 AND played = 0
             ORDER BY last_played_at DESC",
        )
        .bind(id_bytes)
        .fetch_all(self.pool())
        .await
        .map_err(map_err)?;
        rows.into_iter()
            .map(|(id,)| {
                u64::try_from(id).map_err(|e| DomainError::Backend(format!("id negative: {e}")))
            })
            .collect()
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0, kind = kind.as_str()))]
    async fn started_items(
        &self,
        user: UserId,
        kind: MediaKind,
    ) -> DomainResult<Vec<(MediaId, UserItemData)>> {
        let id_bytes = user.0.as_bytes().to_vec();
        let rows: Vec<UserDataRowWithId> = sqlx::query_as(
            "SELECT u.item_id, u.played, u.play_count, u.last_played_position_ticks,
                    u.is_favorite, u.last_played_at, u.audio_stream_index, u.subtitle_stream_index
             FROM user_data u JOIN media_items m ON m.id = u.item_id
             WHERE u.user_id = ? AND m.kind = ? AND m.extra_type IS NULL
               AND (u.played <> 0 OR u.last_played_position_ticks > 0)
             ORDER BY u.last_played_at DESC, u.item_id DESC",
        )
        .bind(id_bytes)
        .bind(kind.as_str())
        .fetch_all(self.pool())
        .await
        .map_err(map_err)?;
        rows.into_iter()
            .map(|(id, played, pc, pos, fav, lp, ai, si)| {
                let id = u64::try_from(id)
                    .map_err(|e| DomainError::Backend(format!("id negative: {e}")))?;
                Ok((id, row_to_data((played, pc, pos, fav, lp, ai, si))))
            })
            .collect()
    }
}

fn row_to_data(row: UserDataRow) -> UserItemData {
    let (played, pc, pos, fav, lp, audio, subtitle) = row;
    UserItemData {
        played: played != 0,
        play_count: u32::try_from(pc).unwrap_or(0),
        last_played_position_ticks: u64::try_from(pos).unwrap_or(0),
        is_favorite: fav != 0,
        last_played_at: lp,
        audio_stream_index: audio.and_then(|v| i32::try_from(v).ok()),
        subtitle_stream_index: subtitle.and_then(|v| i32::try_from(v).ok()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use pharos_core::{
        MediaItem, MediaKind, MediaStore, SecretString, UserPolicy, UserRecord, UserStore,
    };

    async fn fixture() -> (SqliteStore, UserId, MediaId) {
        let s = SqliteStore::connect("sqlite::memory:").await.unwrap();
        let uid = UserId::new();
        s.create(UserRecord {
            id: uid,
            name: "u".into(),
            password_hash: SecretString::new("h"),
            policy: UserPolicy::default(),
        })
        .await
        .unwrap();
        s.put(MediaItem {
            id: 7,
            path: "/m/x".into(),
            title: "x".into(),
            kind: MediaKind::Movie,
            ..Default::default()
        })
        .await
        .unwrap();
        (s, uid, 7)
    }

    #[tokio::test]
    async fn missing_row_reads_as_default() {
        let (s, uid, id) = fixture().await;
        let d = s.get_user_data(uid, id).await.unwrap();
        assert_eq!(d, UserItemData::default());
    }

    #[tokio::test]
    async fn set_then_get_roundtrips() {
        let (s, uid, id) = fixture().await;
        let data = UserItemData {
            played: true,
            play_count: 3,
            last_played_position_ticks: 12_345_000,
            is_favorite: true,
            last_played_at: 1_700_000_000,
            ..Default::default()
        };
        s.set_user_data(uid, id, data).await.unwrap();
        let back = s.get_user_data(uid, id).await.unwrap();
        assert_eq!(back, data);
    }

    #[tokio::test]
    async fn second_set_overwrites_not_duplicates() {
        let (s, uid, id) = fixture().await;
        let a = UserItemData {
            played: false,
            play_count: 1,
            last_played_position_ticks: 100,
            is_favorite: false,
            last_played_at: 1,
            ..Default::default()
        };
        s.set_user_data(uid, id, a).await.unwrap();
        let b = UserItemData {
            played: true,
            play_count: 2,
            last_played_position_ticks: 0,
            is_favorite: false,
            last_played_at: 2,
            ..Default::default()
        };
        s.set_user_data(uid, id, b).await.unwrap();
        let back = s.get_user_data(uid, id).await.unwrap();
        assert_eq!(back, b);
    }

    fn progress(position_ticks: u64, at: i64) -> PlaybackProgress {
        PlaybackProgress {
            position_ticks,
            at,
            audio_stream_index: None,
            subtitle_stream_index: None,
            only_if_newer: false,
        }
    }

    #[tokio::test]
    async fn progress_on_a_missing_row_creates_an_unplayed_one() {
        let (s, uid, id) = fixture().await;
        let got = s
            .record_playback_progress(uid, id, progress(500, 42))
            .await
            .unwrap();
        assert_eq!(got.last_played_position_ticks, 500);
        assert_eq!(got.last_played_at, 42);
        assert!(!got.played && !got.is_favorite);
        assert_eq!(got.play_count, 0);
        assert_eq!(s.get_user_data(uid, id).await.unwrap(), got);
    }

    #[tokio::test]
    async fn progress_leaves_played_count_and_favourite_alone() {
        let (s, uid, id) = fixture().await;
        s.set_user_data(
            uid,
            id,
            UserItemData {
                played: true,
                play_count: 4,
                last_played_position_ticks: 1,
                is_favorite: true,
                last_played_at: 1,
                audio_stream_index: Some(2),
                subtitle_stream_index: Some(-1),
            },
        )
        .await
        .unwrap();
        let got = s
            .record_playback_progress(uid, id, progress(900, 77))
            .await
            .unwrap();
        assert_eq!(
            got,
            UserItemData {
                played: true,
                play_count: 4,
                last_played_position_ticks: 900,
                is_favorite: true,
                last_played_at: 77,
                audio_stream_index: Some(2),
                subtitle_stream_index: Some(-1),
            },
            "only position and timestamp move; a report silent about tracks keeps them"
        );
    }

    #[tokio::test]
    async fn a_held_report_not_newer_than_the_stored_row_is_dropped() {
        let (s, uid, id) = fixture().await;
        let finished = UserItemData {
            played: true,
            play_count: 1,
            last_played_position_ticks: 0,
            last_played_at: 2_000,
            ..Default::default()
        };
        s.set_user_data(uid, id, finished).await.unwrap();
        let held = |position, at| PlaybackProgress {
            only_if_newer: true,
            ..progress(position, at)
        };
        let older = s
            .record_playback_progress(uid, id, held(9_000, 1_999))
            .await
            .unwrap();
        assert_eq!(older, finished, "a stale report returns the stored row");
        // The same second is not newer: a stop landing in the second the held
        // report was taken must still win.
        let same_second = s
            .record_playback_progress(uid, id, held(9_000, 2_000))
            .await
            .unwrap();
        assert_eq!(same_second, finished);
        assert_eq!(s.get_user_data(uid, id).await.unwrap(), finished);
        let newer = s
            .record_playback_progress(uid, id, held(9_000, 2_001))
            .await
            .unwrap();
        assert_eq!(newer.last_played_position_ticks, 9_000);
    }

    #[tokio::test]
    async fn a_live_report_is_applied_within_the_skew_and_never_over_a_newer_play() {
        let (s, uid, id) = fixture().await;
        let stored = UserItemData {
            last_played_position_ticks: 300,
            last_played_at: 5_000,
            ..Default::default()
        };
        s.set_user_data(uid, id, stored).await.unwrap();
        // Stamped further back than the replicas' clocks can differ: a play
        // stored after the report was taken (ADR-0167). Nothing written.
        let stalled = 5_000 - pharos_core::LIVE_WRITE_SKEW_SECS - 1;
        let got = s
            .record_playback_progress(uid, id, progress(900, stalled))
            .await
            .unwrap();
        assert_eq!(got, stored, "a stalled live report undid a newer play");
        // A replica whose clock is a little behind the one that wrote the row.
        let behind = 5_000 - pharos_core::LIVE_WRITE_SKEW_SECS;
        let got = s
            .record_playback_progress(uid, id, progress(700, behind))
            .await
            .unwrap();
        assert_eq!(got.last_played_position_ticks, 700);
        assert_eq!(got.last_played_at, behind);
    }

    #[tokio::test]
    async fn a_stop_adds_its_play_to_the_row_as_stored_and_never_undoes_a_newer_one() {
        let (s, uid, id) = fixture().await;
        let stop = |position_ticks, finished, at| pharos_core::PlaybackStop {
            position_ticks,
            finished,
            at,
            audio_stream_index: None,
            subtitle_stream_index: Some(4),
        };
        let first = s
            .record_playback_stop(uid, id, stop(800, false, 1_000))
            .await
            .unwrap()
            .expect("no row yet: the stop is the row");
        assert_eq!(
            (
                first.last_played_position_ticks,
                first.play_count,
                first.subtitle_stream_index
            ),
            (800, 0, Some(4))
        );
        // Stored meanwhile (another replica, an offline record): one play,
        // a favourite and a track. The finished stop adds to it.
        let meanwhile = UserItemData {
            played: true,
            play_count: 3,
            is_favorite: true,
            last_played_at: 1_010,
            audio_stream_index: Some(2),
            ..first
        };
        s.set_user_data(uid, id, meanwhile).await.unwrap();
        let done = s
            .record_playback_stop(uid, id, stop(9_000, true, 1_012))
            .await
            .unwrap()
            .expect("newer: written");
        assert_eq!(
            done,
            UserItemData {
                played: true,
                play_count: 4,
                last_played_position_ticks: 0,
                is_favorite: true,
                last_played_at: 1_012,
                audio_stream_index: Some(2),
                subtitle_stream_index: Some(4),
            }
        );
        let stalled = 1_012 - pharos_core::LIVE_WRITE_SKEW_SECS - 1;
        assert_eq!(
            s.record_playback_stop(uid, id, stop(500, false, stalled))
                .await
                .unwrap(),
            None,
            "a stop taken before the stored play undid it"
        );
        assert_eq!(s.get_user_data(uid, id).await.unwrap(), done);
    }

    #[tokio::test]
    async fn progress_that_names_tracks_replaces_them() {
        let (s, uid, id) = fixture().await;
        let got = s
            .record_playback_progress(
                uid,
                id,
                PlaybackProgress {
                    audio_stream_index: Some(3),
                    subtitle_stream_index: Some(5),
                    ..progress(1, 1)
                },
            )
            .await
            .unwrap();
        assert_eq!(got.audio_stream_index, Some(3));
        assert_eq!(got.subtitle_stream_index, Some(5));
    }

    #[tokio::test]
    async fn bulk_fetch_returns_defaults_for_missing() {
        let (s, uid, _) = fixture().await;
        // Add a second item to test mix of present + missing rows.
        s.put(MediaItem {
            id: 8,
            path: "/m/y".into(),
            title: "y".into(),
            kind: MediaKind::Movie,
            ..Default::default()
        })
        .await
        .unwrap();
        s.set_user_data(
            uid,
            7,
            UserItemData {
                played: true,
                play_count: 1,
                last_played_position_ticks: 0,
                is_favorite: false,
                last_played_at: 0,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let v = s.user_data_bulk(uid, &[7, 8, 9999]).await.unwrap();
        assert_eq!(v.len(), 3);
        assert!(v[0].played);
        assert_eq!(v[1], UserItemData::default());
        assert_eq!(v[2], UserItemData::default());
    }

    /// B1087: more ids than SQLite binds in one statement still read, each
    /// in its place. Disarm check: with one query for every id, this fails
    /// with "too many SQL variables".
    #[tokio::test]
    async fn user_data_bulk_reads_past_the_parameter_cap() {
        let (s, uid, _) = fixture().await;
        let mut ids: Vec<u64> = (100_000..140_000).collect();
        ids.push(7);
        s.set_user_data(
            uid,
            7,
            UserItemData {
                is_favorite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let v = s.user_data_bulk(uid, &ids).await.unwrap();
        assert_eq!(v.len(), ids.len());
        assert!(v[ids.len() - 1].is_favorite);
        assert!(v[..ids.len() - 1]
            .iter()
            .all(|d| *d == UserItemData::default()));
    }

    #[tokio::test]
    async fn resumable_items_filters_played_and_zero_position() {
        let (s, uid, _) = fixture().await;
        // 3 items: id=7 resumable, id=8 played (filtered out),
        // id=9 untouched.
        for id in [8u64, 9u64] {
            s.put(MediaItem {
                id,
                path: format!("/m/{id}").into(),
                title: format!("t-{id}"),
                kind: MediaKind::Movie,
                ..Default::default()
            })
            .await
            .unwrap();
        }
        s.set_user_data(
            uid,
            7,
            UserItemData {
                played: false,
                play_count: 0,
                last_played_position_ticks: 100,
                is_favorite: false,
                last_played_at: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        s.set_user_data(
            uid,
            8,
            UserItemData {
                played: true,
                play_count: 1,
                last_played_position_ticks: 200,
                is_favorite: false,
                last_played_at: 20,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let v = s.resumable_items(uid).await.unwrap();
        assert_eq!(v, vec![7]);
    }
}
