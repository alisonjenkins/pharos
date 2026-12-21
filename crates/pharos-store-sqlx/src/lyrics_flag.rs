//! `LyricsFlagStore` for both backends (spec 051 FR-303, migration 0084).
//! One row per `(item, user, reason)`; the admin list joins the song's title
//! and the flagging user's name.

use pharos_core::{DomainError, DomainResult, LyricsFlagReason, LyricsFlagRow, MediaId, UserId};
use uuid::Uuid;

const INSERT: &str = "INSERT INTO lyrics_flags (item_id, user_id, reason, flagged_at) \
     VALUES ($1, $2, $3, $4) ON CONFLICT (item_id, user_id, reason) DO NOTHING";

const LIST: &str = "SELECT f.item_id, m.title, f.user_id, u.name, f.reason, f.flagged_at \
     FROM lyrics_flags f \
     JOIN media_items m ON m.id = f.item_id \
     JOIN users u ON u.id = f.user_id \
     ORDER BY f.flagged_at DESC, f.item_id, f.reason, u.name";

const CLEAR: &str = "DELETE FROM lyrics_flags WHERE item_id = $1";

type Row = (i64, String, Vec<u8>, String, String, i64);

fn backend(e: sqlx::Error) -> DomainError {
    DomainError::Backend(e.to_string())
}

fn item_key(item: MediaId) -> DomainResult<i64> {
    i64::try_from(item).map_err(|e| DomainError::Backend(format!("lyrics_flags item_id: {e}")))
}

fn from_row(r: Row) -> DomainResult<LyricsFlagRow> {
    let bad = |what: &str, e: String| DomainError::Backend(format!("lyrics_flags {what}: {e}"));
    Ok(LyricsFlagRow {
        item_id: MediaId::try_from(r.0).map_err(|e| bad("item_id", e.to_string()))?,
        item_name: r.1,
        user_id: UserId(Uuid::from_slice(&r.2).map_err(|e| bad("user_id", e.to_string()))?),
        user_name: r.3,
        reason: LyricsFlagReason::from_label(&r.4)
            .ok_or_else(|| bad("reason", format!("unknown {:?}", r.4)))?,
        flagged_at: r.5,
    })
}

macro_rules! impl_store {
    ($store:ty) => {
        impl pharos_core::LyricsFlagStore for $store {
            async fn flag_lyrics(
                &self,
                item: MediaId,
                user: UserId,
                reason: LyricsFlagReason,
                at: i64,
            ) -> DomainResult<bool> {
                let done = sqlx::query(INSERT)
                    .bind(item_key(item)?)
                    .bind(user.0.as_bytes().to_vec())
                    .bind(reason.label())
                    .bind(at)
                    .execute(self.pool())
                    .await
                    .map_err(backend)?;
                Ok(done.rows_affected() > 0)
            }

            async fn lyrics_flags(&self) -> DomainResult<Vec<LyricsFlagRow>> {
                let rows: Vec<Row> = sqlx::query_as(LIST)
                    .fetch_all(self.pool())
                    .await
                    .map_err(backend)?;
                rows.into_iter().map(from_row).collect()
            }

            async fn clear_lyrics_flags(&self, item: MediaId) -> DomainResult<u64> {
                let done = sqlx::query(CLEAR)
                    .bind(item_key(item)?)
                    .execute(self.pool())
                    .await
                    .map_err(backend)?;
                Ok(done.rows_affected())
            }
        }
    };
}

#[cfg(feature = "sqlite")]
impl_store!(crate::sqlite::SqliteStore);

#[cfg(feature = "postgres")]
impl_store!(crate::postgres::PostgresStore);
