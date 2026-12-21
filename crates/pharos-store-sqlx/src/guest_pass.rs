//! `GuestPassStore` for both backends (051 FR-902, ADR-0173, migration 0088).
//! The secret is never stored: `secret_hash` is its SHA-256, hashed by the
//! server.

use pharos_core::{DomainError, DomainResult, GuestPassId, GuestPassRecord, UserId};

macro_rules! select {
    ($where:literal) => {
        concat!(
            "SELECT id, group_id, minter_id, secret_hash, name, created_at, expires_at, ",
            "redeemed_at, device_id, failed_attempts, revoked_at, revoke_cause, root_token ",
            "FROM guest_passes ",
            $where
        )
    };
}

const GET: &str = select!("WHERE id = $1");
const FOR_GROUP: &str =
    select!("WHERE group_id = $1 AND revoked_at IS NULL ORDER BY created_at, id");
const UNREVOKED: &str = select!("WHERE revoked_at IS NULL ORDER BY created_at, id");

const INSERT: &str = "INSERT INTO guest_passes \
       (id, group_id, minter_id, secret_hash, name, created_at, expires_at, redeemed_at, \
        device_id, failed_attempts, revoked_at, revoke_cause, root_token) \
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)";

const COUNT_MINTED: &str =
    "SELECT COUNT(*) FROM guest_passes WHERE minter_id = $1 AND created_at >= $2";

const FAIL: &str = "UPDATE guest_passes SET failed_attempts = failed_attempts + 1 \
     WHERE id = $1 RETURNING failed_attempts";

const REDEEM: &str = "UPDATE guest_passes SET redeemed_at = $2, device_id = $3 \
     WHERE id = $1 AND redeemed_at IS NULL AND revoked_at IS NULL";

const REVOKE: &str = "UPDATE guest_passes SET revoked_at = $2, revoke_cause = $3 \
     WHERE id = $1 AND revoked_at IS NULL";

const PRUNE: &str = "DELETE FROM guest_passes WHERE created_at < $1";

type Row = (
    String,
    String,
    Vec<u8>,
    String,
    String,
    i64,
    i64,
    Option<i64>,
    Option<String>,
    i32,
    Option<i64>,
    Option<String>,
    String,
);

fn backend(e: sqlx::Error) -> DomainError {
    DomainError::Backend(e.to_string())
}

fn from_row(r: Row) -> DomainResult<GuestPassRecord> {
    let id = GuestPassId::parse(&r.0).ok_or_else(|| {
        DomainError::Backend(format!("guest_passes.id {:?} is not a pass id", r.0))
    })?;
    let minter = uuid::Uuid::from_slice(&r.2)
        .map_err(|e| DomainError::Backend(format!("guest_passes.minter_id: {e}")))?;
    Ok(GuestPassRecord {
        id,
        group_id: r.1,
        minter: UserId(minter),
        secret_hash: r.3,
        name: r.4,
        created_at: r.5,
        expires_at: r.6,
        redeemed_at: r.7,
        device_id: r.8,
        failed_attempts: r.9,
        revoked_at: r.10,
        revoke_cause: r.11,
        root_token: r.12,
    })
}

fn user_key(user: UserId) -> Vec<u8> {
    user.0.as_bytes().to_vec()
}

macro_rules! impl_store {
    ($store:ty) => {
        impl pharos_core::GuestPassStore for $store {
            #[tracing::instrument(skip(self, record), fields(pass = %record.id, group = %record.group_id))]
            async fn insert_guest_pass(&self, record: GuestPassRecord) -> DomainResult<()> {
                sqlx::query(INSERT)
                    .bind(record.id.to_string())
                    .bind(record.group_id)
                    .bind(user_key(record.minter))
                    .bind(record.secret_hash)
                    .bind(record.name)
                    .bind(record.created_at)
                    .bind(record.expires_at)
                    .bind(record.redeemed_at)
                    .bind(record.device_id)
                    .bind(record.failed_attempts)
                    .bind(record.revoked_at)
                    .bind(record.revoke_cause)
                    .bind(record.root_token)
                    .execute(self.pool())
                    .await
                    .map_err(backend)?;
                Ok(())
            }

            #[tracing::instrument(skip(self), fields(pass = %id))]
            async fn guest_pass(&self, id: GuestPassId) -> DomainResult<Option<GuestPassRecord>> {
                let row: Option<Row> = sqlx::query_as(GET)
                    .bind(id.to_string())
                    .fetch_optional(self.pool())
                    .await
                    .map_err(backend)?;
                row.map(from_row).transpose()
            }

            #[tracing::instrument(skip(self))]
            async fn guest_passes_for_group(
                &self,
                group_id: &str,
            ) -> DomainResult<Vec<GuestPassRecord>> {
                let rows: Vec<Row> = sqlx::query_as(FOR_GROUP)
                    .bind(group_id.to_owned())
                    .fetch_all(self.pool())
                    .await
                    .map_err(backend)?;
                rows.into_iter().map(from_row).collect()
            }

            #[tracing::instrument(skip(self))]
            async fn unrevoked_guest_passes(&self) -> DomainResult<Vec<GuestPassRecord>> {
                let rows: Vec<Row> = sqlx::query_as(UNREVOKED)
                    .fetch_all(self.pool())
                    .await
                    .map_err(backend)?;
                rows.into_iter().map(from_row).collect()
            }

            #[tracing::instrument(skip(self), fields(user.id = %minter.0))]
            async fn count_guest_passes_minted_since(
                &self,
                minter: UserId,
                since: i64,
            ) -> DomainResult<u32> {
                let (n,): (i64,) = sqlx::query_as(COUNT_MINTED)
                    .bind(user_key(minter))
                    .bind(since)
                    .fetch_one(self.pool())
                    .await
                    .map_err(backend)?;
                Ok(u32::try_from(n).unwrap_or(u32::MAX))
            }

            #[tracing::instrument(skip(self), fields(pass = %id))]
            async fn record_guest_pass_failure(&self, id: GuestPassId) -> DomainResult<Option<i32>> {
                let row: Option<(i32,)> = sqlx::query_as(FAIL)
                    .bind(id.to_string())
                    .fetch_optional(self.pool())
                    .await
                    .map_err(backend)?;
                Ok(row.map(|(n,)| n))
            }

            #[tracing::instrument(skip(self), fields(pass = %id))]
            async fn redeem_guest_pass(
                &self,
                id: GuestPassId,
                at: i64,
                device_id: &str,
            ) -> DomainResult<bool> {
                let done = sqlx::query(REDEEM)
                    .bind(id.to_string())
                    .bind(at)
                    .bind(device_id.to_owned())
                    .execute(self.pool())
                    .await
                    .map_err(backend)?;
                Ok(done.rows_affected() == 1)
            }

            #[tracing::instrument(skip(self), fields(pass = %id))]
            async fn revoke_guest_pass(
                &self,
                id: GuestPassId,
                at: i64,
                cause: &str,
            ) -> DomainResult<bool> {
                let done = sqlx::query(REVOKE)
                    .bind(id.to_string())
                    .bind(at)
                    .bind(cause.to_owned())
                    .execute(self.pool())
                    .await
                    .map_err(backend)?;
                Ok(done.rows_affected() == 1)
            }

            #[tracing::instrument(skip(self))]
            async fn prune_guest_passes(&self, before: i64) -> DomainResult<u64> {
                let done = sqlx::query(PRUNE)
                    .bind(before)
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
