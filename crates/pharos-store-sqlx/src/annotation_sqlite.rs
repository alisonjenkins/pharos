//! `AnnotationStore` impl for `SqliteStore` (spec 051).
//!
//! Schema: `migrations/sqlite/0086_annotations.sql`. Every statement is
//! scoped by `user_id`, so an id another user owns reads as absent.

use crate::annotation_row::{AnnotationRow, COLUMNS};
use crate::sqlite::SqliteStore;
use pharos_core::{
    AddedAnnotation, Annotation, AnnotationStore, DomainError, DomainResult, MediaId,
    NewAnnotation, UserId,
};

fn map_err<E: std::fmt::Display>(e: E) -> DomainError {
    DomainError::Backend(e.to_string())
}

fn i64_of(id: u64, what: &str) -> DomainResult<i64> {
    i64::try_from(id).map_err(|e| DomainError::Backend(format!("{what} overflow: {e}")))
}

impl AnnotationStore for SqliteStore {
    #[tracing::instrument(skip(self), fields(user.id = %user.0, media.id = %item))]
    async fn annotations(&self, user: UserId, item: MediaId) -> DomainResult<Vec<Annotation>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM annotations WHERE user_id = ? AND item_id = ?
             ORDER BY created_at, id"
        );
        let rows: Vec<AnnotationRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(user.0.as_bytes().to_vec())
            .bind(i64_of(item, "item id")?)
            .fetch_all(self.pool())
            .await
            .map_err(map_err)?;
        rows.into_iter()
            .map(AnnotationRow::into_annotation)
            .collect()
    }

    #[tracing::instrument(skip(self, new), fields(user.id = %user.0, media.id = %item, kind = new.kind.as_str()))]
    async fn add_annotation(
        &self,
        user: UserId,
        item: MediaId,
        new: NewAnnotation,
        now_ms: i64,
        max_per_item: u32,
    ) -> DomainResult<AddedAnnotation> {
        let item_i64 = i64_of(item, "item id")?;
        let position = new.position_ms.map(|p| i64_of(p, "position")).transpose()?;
        let sql = format!(
            "INSERT INTO annotations (user_id, item_id, kind, locator, position_ms,
                end_locator, quote, note, created_at, updated_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9
             WHERE (SELECT COUNT(*) FROM annotations WHERE user_id = ?1 AND item_id = ?2) < ?10
             RETURNING {COLUMNS}"
        );
        let row: Option<AnnotationRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(user.0.as_bytes().to_vec())
            .bind(item_i64)
            .bind(new.kind.as_str())
            .bind(new.locator)
            .bind(position)
            .bind(new.end_locator)
            .bind(new.quote)
            .bind(new.note)
            .bind(now_ms)
            .bind(i64::from(max_per_item))
            .fetch_optional(self.pool())
            .await
            .map_err(|e| {
                // The item is gone (a scan retired the copy it was, V1587):
                // answered as a missing item, as on postgres.
                if e.as_database_error()
                    .is_some_and(|d| d.is_foreign_key_violation())
                {
                    DomainError::NotFound(item)
                } else {
                    map_err(e)
                }
            })?;
        if let Some(row) = row {
            return Ok(AddedAnnotation::Added(row.into_annotation()?));
        }
        let (held,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM annotations WHERE user_id = ? AND item_id = ?")
                .bind(user.0.as_bytes().to_vec())
                .bind(item_i64)
                .fetch_one(self.pool())
                .await
                .map_err(map_err)?;
        Ok(AddedAnnotation::Full {
            held: u64::try_from(held).unwrap_or(0),
        })
    }

    #[tracing::instrument(skip(self, note), fields(user.id = %user.0, annotation.id = id))]
    async fn edit_annotation_note(
        &self,
        user: UserId,
        id: u64,
        note: Option<String>,
        now_ms: i64,
        if_updated_at_ms: Option<i64>,
    ) -> DomainResult<Option<Annotation>> {
        let sql = format!(
            "UPDATE annotations SET note = ?, updated_at = MAX(?, updated_at + 1)
             WHERE id = ? AND user_id = ? AND (? IS NULL OR updated_at = ?) \
             RETURNING {COLUMNS}"
        );
        let row: Option<AnnotationRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(note)
            .bind(now_ms)
            .bind(i64_of(id, "annotation id")?)
            .bind(user.0.as_bytes().to_vec())
            .bind(if_updated_at_ms)
            .bind(if_updated_at_ms)
            .fetch_optional(self.pool())
            .await
            .map_err(map_err)?;
        row.map(AnnotationRow::into_annotation).transpose()
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0, annotation.id = id))]
    async fn annotation(&self, user: UserId, id: u64) -> DomainResult<Option<Annotation>> {
        let sql = format!("SELECT {COLUMNS} FROM annotations WHERE id = ? AND user_id = ?");
        let row: Option<AnnotationRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(i64_of(id, "annotation id")?)
            .bind(user.0.as_bytes().to_vec())
            .fetch_optional(self.pool())
            .await
            .map_err(map_err)?;
        row.map(AnnotationRow::into_annotation).transpose()
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0, annotation.id = id))]
    async fn remove_annotation(&self, user: UserId, id: u64) -> DomainResult<Option<Annotation>> {
        let sql =
            format!("DELETE FROM annotations WHERE id = ? AND user_id = ? RETURNING {COLUMNS}");
        let row: Option<AnnotationRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(i64_of(id, "annotation id")?)
            .bind(user.0.as_bytes().to_vec())
            .fetch_optional(self.pool())
            .await
            .map_err(map_err)?;
        row.map(AnnotationRow::into_annotation).transpose()
    }
}
