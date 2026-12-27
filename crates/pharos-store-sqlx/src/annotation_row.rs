//! An `annotations` row (spec 051), shared by both stores so the decoding
//! cannot drift between them.

use pharos_core::{Annotation, AnnotationKind, DomainError, DomainResult};

/// The columns every annotation query selects, in [`AnnotationRow`]'s order.
pub(crate) const COLUMNS: &str =
    "id, item_id, kind, locator, position_ms, end_locator, quote, note, created_at, updated_at";

#[derive(sqlx::FromRow)]
pub(crate) struct AnnotationRow {
    id: i64,
    item_id: i64,
    kind: String,
    locator: String,
    position_ms: Option<i64>,
    end_locator: Option<String>,
    quote: Option<String>,
    note: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl AnnotationRow {
    pub(crate) fn into_annotation(self) -> DomainResult<Annotation> {
        let unsigned = |v: i64, what: &str| {
            u64::try_from(v)
                .map_err(|e| DomainError::Backend(format!("annotation {what} {v} negative: {e}")))
        };
        let kind = AnnotationKind::parse(&self.kind).ok_or_else(|| {
            DomainError::Backend(format!(
                "annotation {} has unknown kind {:?}",
                self.id, self.kind
            ))
        })?;
        Ok(Annotation {
            id: unsigned(self.id, "id")?,
            item: unsigned(self.item_id, "item id")?,
            kind,
            locator: self.locator,
            position_ms: self
                .position_ms
                .map(|p| unsigned(p, "position"))
                .transpose()?,
            end_locator: self.end_locator,
            quote: self.quote,
            note: self.note,
            created_at_ms: self.created_at,
            updated_at_ms: self.updated_at,
        })
    }
}
