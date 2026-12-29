//! `UserStore` + `TokenStore` impls for `SqliteStore`.

use crate::sqlite::SqliteStore;
use pharos_core::{
    AdminCensus, AuthError, AuthResult, AuthToken, FailedLogins, IssuedToken, Keep, ResolvedToken,
    SecretString, TokenId, TokenScope, TokenSelector, TokenStore, UserId, UserPolicy, UserRecord,
    UserStore,
};
use uuid::Uuid;

fn now_unix_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn map_sqlx<E: std::fmt::Display>(e: E) -> AuthError {
    AuthError::Backend(e.to_string())
}

/// A `users` row as fetched by the user-store queries:
/// `(id_bytes, name, password_hash, admin, policy_json)`.
type UserRow = (Vec<u8>, String, String, i64, Option<String>);

/// Serialize the extended policy fields to the `policy_json` column. The
/// `admin` column stays the authoritative fast-path flag (indexed, read by the
/// last-admin guard), so the JSON is the store for everything else.
pub(crate) fn policy_to_json(policy: &UserPolicy) -> String {
    serde_json::to_string(policy).unwrap_or_else(|_| "{}".to_string())
}

/// Rebuild a [`UserPolicy`] from the `admin` column + optional `policy_json`.
/// A NULL / malformed blob (pre-migration rows, or a user created before the
/// field set grew) yields a permissive [`UserPolicy::default`]; the `admin`
/// column always wins so the two never disagree.
pub(crate) fn policy_from_parts(admin: i64, json: Option<&str>) -> UserPolicy {
    let mut policy = json
        .and_then(|s| serde_json::from_str::<UserPolicy>(s).ok())
        .unwrap_or_default();
    policy.admin = admin != 0;
    policy
}

/// Count the enabled admins among `(admin, policy_json)` rows already
/// narrowed to admins other than the account being written (V1603). Shared
/// by both backends.
pub(crate) fn census_from_rows(rows: &[(i64, Option<String>)]) -> AdminCensus {
    AdminCensus {
        other_enabled_admins: rows
            .iter()
            .filter(|(admin, json)| policy_from_parts(*admin, json.as_deref()).is_enabled_admin())
            .count(),
    }
}

/// The [`AdminCensus`] for a write to `id`, read inside `tx` (which holds
/// the database write lock, so no other write changes it before commit).
async fn admin_census(tx: &mut sqlx::SqliteConnection, id_bytes: &[u8]) -> AuthResult<AdminCensus> {
    let rows: Vec<(i64, Option<String>)> =
        sqlx::query_as("SELECT admin, policy_json FROM users WHERE admin <> 0 AND id <> ?")
            .bind(id_bytes.to_vec())
            .fetch_all(tx)
            .await
            .map_err(map_sqlx)?;
    Ok(census_from_rows(&rows))
}

impl UserStore for SqliteStore {
    #[tracing::instrument(skip(self, record), fields(user.name = %record.name))]
    async fn create(&self, record: UserRecord) -> AuthResult<()> {
        let id_bytes = record.id.0.as_bytes().to_vec();
        let admin: i64 = if record.policy.admin { 1 } else { 0 };
        let policy_json = policy_to_json(&record.policy);
        let res = sqlx::query(
            "INSERT INTO users (id, name, password_hash, admin, policy_json) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id_bytes)
        .bind(&record.name)
        .bind(record.password_hash.expose())
        .bind(admin)
        .bind(policy_json)
        .execute(self.pool())
        .await;
        match res {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(e)) if e.message().contains("UNIQUE") => {
                Err(AuthError::Conflict)
            }
            Err(e) => Err(map_sqlx(e)),
        }
    }

    #[tracing::instrument(skip(self), fields(user.name = %name))]
    async fn lookup_by_name(&self, name: &str) -> AuthResult<UserRecord> {
        let row: Option<UserRow> = sqlx::query_as(
            "SELECT id, name, password_hash, admin, policy_json FROM users WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(self.pool())
        .await
        .map_err(map_sqlx)?;
        row.map(record_from_row)
            .transpose()?
            .ok_or(AuthError::UserNotFound)
    }

    #[tracing::instrument(skip(self), fields(user.name = %name))]
    async fn lookup_by_name_ignore_case(&self, name: &str) -> AuthResult<Vec<UserRecord>> {
        let rows: Vec<UserRow> = sqlx::query_as(
            "SELECT id, name, password_hash, admin, policy_json FROM users \
             WHERE LOWER(name) = LOWER(?) ORDER BY (name = ?) DESC, name",
        )
        .bind(name)
        .bind(name)
        .fetch_all(self.pool())
        .await
        .map_err(map_sqlx)?;
        rows.into_iter().map(record_from_row).collect()
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn get(&self, id: UserId) -> AuthResult<UserRecord> {
        let id_bytes = id.0.as_bytes().to_vec();
        let row: Option<UserRow> = sqlx::query_as(
            "SELECT id, name, password_hash, admin, policy_json FROM users WHERE id = ?",
        )
        .bind(id_bytes)
        .fetch_optional(self.pool())
        .await
        .map_err(map_sqlx)?;
        row.map(record_from_row)
            .transpose()?
            .ok_or(AuthError::UserNotFound)
    }

    #[tracing::instrument(skip(self))]
    async fn list(&self) -> AuthResult<Vec<UserRecord>> {
        let rows: Vec<UserRow> = sqlx::query_as(
            "SELECT id, name, password_hash, admin, policy_json FROM users \
             ORDER BY name COLLATE NOCASE",
        )
        .fetch_all(self.pool())
        .await
        .map_err(map_sqlx)?;
        rows.into_iter().map(record_from_row).collect()
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn delete(&self, id: UserId) -> AuthResult<()> {
        let id_bytes = id.0.as_bytes().to_vec();
        // Cascades drop auth_tokens + user_data via FK; user_data
        // has ON DELETE CASCADE (migration 0004), auth_tokens has it
        // on the user_id column (migration 0002).
        let res = sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(id_bytes)
            .execute(self.pool())
            .await
            .map_err(map_sqlx)?;
        if res.rows_affected() == 0 {
            return Err(AuthError::UserNotFound);
        }
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn set_policy(&self, id: UserId, policy: UserPolicy) -> AuthResult<()> {
        let id_bytes = id.0.as_bytes().to_vec();
        let admin: i64 = if policy.admin { 1 } else { 0 };
        let policy_json = policy_to_json(&policy);
        let res = sqlx::query("UPDATE users SET admin = ?, policy_json = ? WHERE id = ?")
            .bind(admin)
            .bind(policy_json)
            .bind(id_bytes)
            .execute(self.pool())
            .await
            .map_err(map_sqlx)?;
        if res.rows_affected() == 0 {
            return Err(AuthError::UserNotFound);
        }
        Ok(())
    }

    #[tracing::instrument(skip(self, patch), fields(user.id = %id))]
    async fn update_policy<F, E>(
        &self,
        id: UserId,
        logins: FailedLogins,
        patch: F,
    ) -> Result<UserPolicy, E>
    where
        F: FnOnce(UserPolicy, AdminCensus) -> Result<UserPolicy, E> + Send,
        E: From<AuthError> + Send,
    {
        let id_bytes = id.0.as_bytes().to_vec();
        // IMMEDIATE takes the database write lock before the read, so no
        // other writer (another patch, `disable_user`) commits between the
        // read and the write; they wait on busy_timeout instead (V1603). A
        // deferred transaction would read first and could not upgrade. The
        // lock is database-wide, so it also holds the admin census still.
        let mut tx = self
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(map_sqlx)?;
        let row: Option<(i64, Option<String>)> =
            sqlx::query_as("SELECT admin, policy_json FROM users WHERE id = ?")
                .bind(id_bytes.clone())
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx)?;
        let (admin, json) = row.ok_or(AuthError::UserNotFound)?;
        let census = admin_census(&mut tx, &id_bytes).await?;
        let policy = patch(policy_from_parts(admin, json.as_deref()), census)?;
        // One UPDATE carries the policy and, when asked, the clean count
        // (V577): they commit together.
        sqlx::query(
            "UPDATE users SET admin = ?, policy_json = ?, failed_login_attempts = \
             CASE WHEN ? THEN 0 ELSE failed_login_attempts END WHERE id = ?",
        )
        .bind(i64::from(policy.admin))
        .bind(policy_to_json(&policy))
        .bind(logins == FailedLogins::Reset)
        .bind(id_bytes)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(policy)
    }

    #[tracing::instrument(skip(self, check), fields(user.id = %id))]
    async fn delete_checked<F, E>(&self, id: UserId, check: F) -> Result<(), E>
    where
        F: FnOnce(&UserPolicy, AdminCensus) -> Result<(), E> + Send,
        E: From<AuthError> + Send,
    {
        let id_bytes = id.0.as_bytes().to_vec();
        // Same database write lock as `update_policy` (V1603).
        let mut tx = self
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(map_sqlx)?;
        let row: Option<(i64, Option<String>)> =
            sqlx::query_as("SELECT admin, policy_json FROM users WHERE id = ?")
                .bind(id_bytes.clone())
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx)?;
        let (admin, json) = row.ok_or(AuthError::UserNotFound)?;
        let census = admin_census(&mut tx, &id_bytes).await?;
        check(&policy_from_parts(admin, json.as_deref()), census)?;
        // Cascades as in `delete`.
        sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(id_bytes)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(())
    }

    async fn set_password(
        &self,
        id: UserId,
        password_hash: pharos_core::SecretString,
    ) -> AuthResult<()> {
        let id_bytes = id.0.as_bytes().to_vec();
        let res = sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
            .bind(password_hash.expose())
            .bind(id_bytes)
            .execute(self.pool())
            .await
            .map_err(map_sqlx)?;
        if res.rows_affected() == 0 {
            return Err(AuthError::UserNotFound);
        }
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn record_failed_login(&self, id: UserId) -> AuthResult<i32> {
        let row: Option<(i64,)> = sqlx::query_as(
            "UPDATE users SET failed_login_attempts = failed_login_attempts + 1 \
             WHERE id = ? RETURNING failed_login_attempts",
        )
        .bind(id.0.as_bytes().to_vec())
        .fetch_optional(self.pool())
        .await
        .map_err(map_sqlx)?;
        let (n,) = row.ok_or(AuthError::UserNotFound)?;
        Ok(i32::try_from(n).unwrap_or(i32::MAX))
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn reset_failed_logins(&self, id: UserId) -> AuthResult<()> {
        let res = sqlx::query("UPDATE users SET failed_login_attempts = 0 WHERE id = ?")
            .bind(id.0.as_bytes().to_vec())
            .execute(self.pool())
            .await
            .map_err(map_sqlx)?;
        if res.rows_affected() == 0 {
            return Err(AuthError::UserNotFound);
        }
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn disable_user(&self, id: UserId) -> AuthResult<()> {
        // A NULL or malformed blob reads as the default policy, so it is
        // rewritten as `{}` before the flag is set. One autocommit UPDATE
        // takes the database write lock, so it already serialises with the
        // `BEGIN IMMEDIATE` census of `update_policy` / `delete_checked`
        // (V1603): it commits wholly before their read or after their commit.
        let res = sqlx::query(
            "UPDATE users SET policy_json = json_set(\
             CASE WHEN json_valid(policy_json) THEN policy_json ELSE '{}' END, \
             '$.is_disabled', json('true')) WHERE id = ?",
        )
        .bind(id.0.as_bytes().to_vec())
        .execute(self.pool())
        .await
        .map_err(map_sqlx)?;
        if res.rows_affected() == 0 {
            return Err(AuthError::UserNotFound);
        }
        Ok(())
    }
}

fn record_from_row(row: UserRow) -> AuthResult<UserRecord> {
    let uuid =
        Uuid::from_slice(&row.0).map_err(|e| AuthError::Backend(format!("bad uuid: {e}")))?;
    Ok(UserRecord {
        id: UserId(uuid),
        name: row.1,
        password_hash: SecretString::new(row.2),
        policy: policy_from_parts(row.3, row.4.as_deref()),
    })
}

impl SqliteStore {
    /// The user holding the live token whose hash is `hash`. Uninstrumented:
    /// `resolve` and `resolve_token_id` each count as one store call.
    async fn user_for_token_hash(&self, hash: &str) -> AuthResult<UserId> {
        // Look up by hash and reject expired tokens (expires_at NULL = never).
        let row: Option<(Vec<u8>,)> = sqlx::query_as(
            "SELECT user_id FROM auth_tokens \
             WHERE token_hash = ? AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(hash)
        .bind(now_unix_secs())
        .fetch_optional(self.pool())
        .await
        .map_err(map_sqlx)?;
        let (bytes,) = row.ok_or(AuthError::InvalidToken)?;
        let uuid =
            Uuid::from_slice(&bytes).map_err(|e| AuthError::Backend(format!("bad uuid: {e}")))?;
        Ok(UserId(uuid))
    }
}

impl SqliteStore {
    /// The one insert behind every issue; `parent_hash` is the token whose
    /// revoke must take this one with it (`None` for a token of its own).
    async fn insert_token(
        &self,
        user_id: UserId,
        device_id: &str,
        ttl_secs: i64,
        scope: TokenScope,
        parent_hash: Option<&str>,
    ) -> AuthResult<IssuedToken> {
        // The raw token is returned to the client but never stored — only
        // its SHA-256 hash is persisted (a DB leak must not yield usable
        // tokens). `expires_at` bounds the token's lifetime.
        let token = Uuid::new_v4().simple().to_string();
        let id = crate::auth_token::hash(&token);
        let now = now_unix_secs();
        let user_bytes = user_id.0.as_bytes().to_vec();
        let requested_expiry = now.saturating_add(ttl_secs);
        // A child is inserted from its parent's row, so a missing or expired
        // parent inserts nothing, and the child never outlives the parent.
        let row: Option<(i64,)> = match parent_hash {
            Some(parent) => {
                sqlx::query_as(
                    "INSERT INTO auth_tokens (token_hash, user_id, device_id, created_at, expires_at, scope, parent_hash) \
                 SELECT ?1, ?2, ?3, ?4, \
                        CASE WHEN p.expires_at IS NULL OR p.expires_at > ?5 THEN ?5 ELSE p.expires_at END, \
                        ?6, p.token_hash \
                 FROM auth_tokens p \
                 WHERE p.token_hash = ?7 AND p.user_id = ?2 AND (p.expires_at IS NULL OR p.expires_at > ?4) \
                 RETURNING expires_at",
                )
                .bind(&id)
                .bind(user_bytes)
                .bind(device_id)
                .bind(now)
                .bind(requested_expiry)
                .bind(scope.to_stored())
                .bind(parent)
                .fetch_optional(self.pool())
                .await
            }
            None => {
                sqlx::query_as(
                    "INSERT INTO auth_tokens (token_hash, user_id, device_id, created_at, expires_at, scope) \
                 VALUES (?, ?, ?, ?, ?, ?) RETURNING expires_at",
                )
                .bind(&id)
                .bind(user_bytes)
                .bind(device_id)
                .bind(now)
                .bind(requested_expiry)
                .bind(scope.to_stored())
                .fetch_optional(self.pool())
                .await
            }
        }
        .map_err(map_sqlx)?;
        let (expires_at,) = row.ok_or(AuthError::InvalidToken)?;
        Ok(IssuedToken {
            id: TokenId(id),
            secret: AuthToken(SecretString::new(token)),
            expires_at,
        })
    }

    /// Live (unexpired) children of the tokens `selector` names, for the
    /// revoke metric. The removal is the `parent_hash` cascade, not this.
    async fn count_children(&self, user: UserId, selector: TokenSelector<'_>) -> AuthResult<u64> {
        let user_bytes = user.0.as_bytes().to_vec();
        let now = now_unix_secs();
        let query = match selector {
            TokenSelector::Token(token) => sqlx::query_as::<_, (i64,)>(
                "SELECT COUNT(*) FROM auth_tokens c JOIN auth_tokens p ON c.parent_hash = p.token_hash WHERE p.user_id = ?1 AND (c.expires_at IS NULL OR c.expires_at > ?2) AND p.token_hash = ?3",
            )
            .bind(user_bytes)
            .bind(now)
            .bind(crate::auth_token::hash(token)),
            TokenSelector::Device(device_id) => sqlx::query_as::<_, (i64,)>(
                // The descendants of the device's sessions (parentless), however
                // nested, as the delete's cascade takes them: never the
                // children of a child that carries the label.
                "WITH RECURSIVE fam(h) AS ( \
                   SELECT token_hash FROM auth_tokens WHERE user_id = ?1 AND device_id = ?3 AND parent_hash IS NULL \
                   UNION SELECT t.token_hash FROM auth_tokens t JOIN fam ON t.parent_hash = fam.h) \
                 SELECT COUNT(*) FROM auth_tokens c WHERE c.parent_hash IS NOT NULL \
                 AND c.token_hash IN (SELECT h FROM fam) AND (c.expires_at IS NULL OR c.expires_at > ?2)",
            )
            .bind(user_bytes)
            .bind(now)
            .bind(device_id.to_owned()),
            // The kept session's whole family (however nested) is left out,
            // as the delete leaves it.
            TokenSelector::AllExcept(keep) => sqlx::query_as::<_, (i64,)>(
                "WITH RECURSIVE up(h, parent) AS ( \
                   SELECT token_hash, parent_hash FROM auth_tokens WHERE token_hash = CAST(?4 AS TEXT) AND user_id = ?1 AND (expires_at IS NULL OR expires_at > ?2) \
                   UNION SELECT t.token_hash, t.parent_hash FROM auth_tokens t JOIN up ON t.token_hash = up.parent WHERE t.expires_at IS NULL OR t.expires_at > ?2), \
                 root(h) AS (SELECT h FROM up WHERE parent IS NULL), \
                 fam(h) AS (SELECT h FROM root UNION SELECT t.token_hash FROM auth_tokens t JOIN fam ON t.parent_hash = fam.h), \
                 kept(h) AS (SELECT h FROM fam WHERE ?5 = 1 UNION SELECT h FROM up WHERE ?5 = 0) \
                 SELECT COUNT(*) FROM auth_tokens c JOIN auth_tokens p ON c.parent_hash = p.token_hash WHERE p.user_id = ?1 AND (c.expires_at IS NULL OR c.expires_at > ?2) AND substr(p.device_id, 1, length(?3)) <> ?3 \
                 AND c.token_hash NOT IN (SELECT h FROM kept) AND (?5 = 0 OR EXISTS (SELECT 1 FROM root))",
            )
            .bind(user_bytes)
            .bind(now)
            .bind(pharos_core::API_KEY_DEVICE_PREFIX)
            .bind(keep.map(|k| crate::auth_token::hash(k.token())))
            .bind(keep.is_some_and(Keep::revokes_nothing_if_gone)),
        };
        let (n,) = query.fetch_one(self.pool()).await.map_err(map_sqlx)?;
        Ok(u64::try_from(n).unwrap_or(0))
    }
}

impl TokenStore for SqliteStore {
    async fn issue(&self, user_id: UserId, device_id: &str) -> AuthResult<AuthToken> {
        Ok(self
            .issue_with_ttl(
                user_id,
                device_id,
                crate::auth_token::TTL_SECS,
                TokenScope::Full,
            )
            .await?
            .secret)
    }

    #[tracing::instrument(skip(self), fields(user.id = %user_id, device = %device_id))]
    async fn issue_with_ttl(
        &self,
        user_id: UserId,
        device_id: &str,
        ttl_secs: i64,
        scope: TokenScope,
    ) -> AuthResult<IssuedToken> {
        self.insert_token(user_id, device_id, ttl_secs, scope, None)
            .await
    }

    #[tracing::instrument(skip(self, parent), fields(user.id = %user_id, device = %device_id))]
    async fn issue_child_with_ttl(
        &self,
        user_id: UserId,
        device_id: &str,
        ttl_secs: i64,
        scope: TokenScope,
        parent: &TokenId,
    ) -> AuthResult<IssuedToken> {
        self.insert_token(user_id, device_id, ttl_secs, scope, Some(&parent.0))
            .await
    }

    #[tracing::instrument(skip(self, selector), fields(user.id = %user.0.simple()))]
    async fn count_live_children(
        &self,
        user: UserId,
        selector: TokenSelector<'_>,
    ) -> AuthResult<u64> {
        self.count_children(user, selector).await
    }

    #[tracing::instrument(skip(self))]
    async fn revoke_by_id(&self, id: &TokenId) -> AuthResult<()> {
        sqlx::query("DELETE FROM auth_tokens WHERE token_hash = ?")
            .bind(&id.0)
            .execute(self.pool())
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    #[tracing::instrument(skip(self, token))]
    async fn resolve_scoped(&self, token: &str) -> AuthResult<ResolvedToken> {
        // Look up by hash and reject expired tokens (expires_at NULL = never).
        let row: Option<(Vec<u8>, Option<String>)> = sqlx::query_as(
            "SELECT user_id, scope FROM auth_tokens \
             WHERE token_hash = ? AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(crate::auth_token::hash(token))
        .bind(now_unix_secs())
        .fetch_optional(self.pool())
        .await
        .map_err(map_sqlx)?;
        let (bytes, scope) = row.ok_or(AuthError::InvalidToken)?;
        let uuid =
            Uuid::from_slice(&bytes).map_err(|e| AuthError::Backend(format!("bad uuid: {e}")))?;
        Ok(ResolvedToken {
            user: UserId(uuid),
            scope: TokenScope::from_stored(scope.as_deref())?,
        })
    }

    fn token_id(&self, token: &str) -> String {
        crate::auth_token::hash(token)
    }

    #[tracing::instrument(skip(self, id))]
    async fn resolve_token_id(&self, id: &str) -> AuthResult<UserId> {
        self.user_for_token_hash(id).await
    }

    #[tracing::instrument(skip(self, id))]
    async fn resolve_scoped_token_id(&self, id: &str) -> AuthResult<ResolvedToken> {
        let row: Option<(Vec<u8>, Option<String>)> = sqlx::query_as(
            "SELECT user_id, scope FROM auth_tokens \
             WHERE token_hash = ? AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(id)
        .bind(now_unix_secs())
        .fetch_optional(self.pool())
        .await
        .map_err(map_sqlx)?;
        let (bytes, scope) = row.ok_or(AuthError::InvalidToken)?;
        let uuid =
            Uuid::from_slice(&bytes).map_err(|e| AuthError::Backend(format!("bad uuid: {e}")))?;
        Ok(ResolvedToken {
            user: UserId(uuid),
            scope: TokenScope::from_stored(scope.as_deref())?,
        })
    }

    #[tracing::instrument(skip(self, token))]
    async fn device_for_token(&self, token: &str) -> AuthResult<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT device_id FROM auth_tokens \
             WHERE token_hash = ? AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(crate::auth_token::hash(token))
        .bind(now_unix_secs())
        .fetch_optional(self.pool())
        .await
        .map_err(map_sqlx)?;
        Ok(row.map(|(device_id,)| device_id))
    }

    #[tracing::instrument(skip(self, token))]
    async fn session_device_for_token(&self, token: &str) -> AuthResult<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as(
            "WITH RECURSIVE chain(device_id, parent) AS ( \
               SELECT device_id, parent_hash FROM auth_tokens \
                 WHERE token_hash = ?1 AND (expires_at IS NULL OR expires_at > ?2) \
               UNION SELECT t.device_id, t.parent_hash FROM auth_tokens t \
                 JOIN chain ON t.token_hash = chain.parent \
             ) SELECT device_id FROM chain WHERE parent IS NULL",
        )
        .bind(crate::auth_token::hash(token))
        .bind(now_unix_secs())
        .fetch_optional(self.pool())
        .await
        .map_err(map_sqlx)?;
        Ok(row.map(|(device_id,)| device_id))
    }

    #[tracing::instrument(skip(self, token))]
    async fn revoke(&self, token: &str) -> AuthResult<()> {
        sqlx::query("DELETE FROM auth_tokens WHERE token_hash = ?")
            .bind(crate::auth_token::hash(token))
            .execute(self.pool())
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple()))]
    async fn tokens_for(&self, user: UserId) -> AuthResult<Vec<pharos_core::TokenRecord>> {
        let user_bytes = user.0.as_bytes().to_vec();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT device_id, created_at FROM auth_tokens WHERE user_id = ?
             ORDER BY created_at DESC",
        )
        .bind(user_bytes)
        .fetch_all(self.pool())
        .await
        .map_err(map_sqlx)?;
        Ok(rows
            .into_iter()
            .map(
                |(device_id, issued_at_unix_secs)| pharos_core::TokenRecord {
                    device_id,
                    issued_at_unix_secs,
                },
            )
            .collect())
    }

    /// T58 phase 3 — revoke every token belonging to `user` whose
    /// `device_id` matches the supplied value. Returns what the delete
    /// removed: its rows, so the handler can 404 on a stale id, and the
    /// live sessions among them.
    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple()))]
    async fn revoke_tokens_by_device(
        &self,
        user: UserId,
        device_id: &str,
    ) -> AuthResult<pharos_core::Revoked> {
        let user_bytes = user.0.as_bytes().to_vec();
        let rows: Vec<crate::auth_token::RevokedRow> = sqlx::query_as(
            "DELETE FROM auth_tokens WHERE user_id = ?1 AND device_id = ?2 AND parent_hash IS NULL RETURNING device_id, client, created_at, last_used_at, \
            CASE WHEN scope IS NULL AND parent_hash IS NULL \
            AND (expires_at IS NULL OR expires_at > ?3) \
            AND substr(device_id, 1, length(?4)) <> ?4 \
            THEN 1 ELSE 0 END",
        )
            .bind(user_bytes)
            .bind(device_id)
            .bind(now_unix_secs())
            .bind(pharos_core::API_KEY_DEVICE_PREFIX)
            .fetch_all(self.pool())
            .await
            .map_err(map_sqlx)?;
        Ok(crate::auth_token::fold_revoked(rows))
    }

    #[tracing::instrument(skip(self, caller), fields(user.id = %user.0.simple()))]
    async fn revoke_device_for(
        &self,
        user: UserId,
        device_id: &str,
        caller: &str,
    ) -> AuthResult<pharos_core::Revoked> {
        let user_bytes = user.0.as_bytes().to_vec();
        // The caller's session: up the chain from its token, which must be
        // live, to the parentless ancestor, whose device must differ.
        let rows: Vec<crate::auth_token::RevokedRow> = sqlx::query_as(
            "WITH RECURSIVE up(h, parent, dev) AS ( \
               SELECT token_hash, parent_hash, device_id FROM auth_tokens \
                 WHERE token_hash = CAST(?5 AS TEXT) AND user_id = ?1 AND (expires_at IS NULL OR expires_at > ?3) \
               UNION SELECT t.token_hash, t.parent_hash, t.device_id FROM auth_tokens t JOIN up ON t.token_hash = up.parent) \
             DELETE FROM auth_tokens WHERE user_id = ?1 AND device_id = ?2 AND parent_hash IS NULL \
             AND EXISTS (SELECT 1 FROM up WHERE parent IS NULL AND dev <> ?2) \
             RETURNING device_id, client, created_at, last_used_at, \
            CASE WHEN scope IS NULL AND parent_hash IS NULL \
            AND (expires_at IS NULL OR expires_at > ?3) \
            AND substr(device_id, 1, length(?4)) <> ?4 \
            THEN 1 ELSE 0 END",
        )
            .bind(user_bytes)
            .bind(device_id)
            .bind(now_unix_secs())
            .bind(pharos_core::API_KEY_DEVICE_PREFIX)
            .bind(crate::auth_token::hash(caller))
            .fetch_all(self.pool())
            .await
            .map_err(map_sqlx)?;
        Ok(crate::auth_token::fold_revoked(rows))
    }

    /// Revoke all of `user`'s session tokens but `keep` (a password change
    /// keeps the caller's own session) and `keep`'s children (its media
    /// and manage tokens). API keys are left alone.
    #[tracing::instrument(skip(self, keep), fields(user.id = %user.0.simple()))]
    async fn revoke_sessions_except(
        &self,
        user: UserId,
        keep: Option<Keep<'_>>,
    ) -> AuthResult<pharos_core::Revoked> {
        let user_bytes = user.0.as_bytes().to_vec();
        // An exact, case-sensitive prefix match: SQLite's LIKE ignores ASCII
        // case and Postgres's does not, so LIKE would split the backends.
        let api_key_prefix = pharos_core::API_KEY_DEVICE_PREFIX;
        let rows: Vec<crate::auth_token::RevokedRow> = match keep {
            Some(keep) => {
                // The kept session is found up the chain from `keep`, and
                // its family down from there, in this one statement.
                sqlx::query_as(
                    "WITH RECURSIVE up(h, parent) AS ( \
                       SELECT token_hash, parent_hash FROM auth_tokens WHERE token_hash = CAST(?3 AS TEXT) AND user_id = ?1 AND (expires_at IS NULL OR expires_at > ?4) \
                       UNION SELECT t.token_hash, t.parent_hash FROM auth_tokens t JOIN up ON t.token_hash = up.parent WHERE t.expires_at IS NULL OR t.expires_at > ?4), \
                     root(h) AS (SELECT h FROM up WHERE parent IS NULL), \
                     fam(h) AS (SELECT h FROM root UNION SELECT t.token_hash FROM auth_tokens t JOIN fam ON t.parent_hash = fam.h), \
                 kept(h) AS (SELECT h FROM fam WHERE ?5 = 1 UNION SELECT h FROM up WHERE ?5 = 0) \
                     DELETE FROM auth_tokens WHERE user_id = ?1 \
                     AND substr(device_id, 1, length(?2)) <> ?2 \
                     AND token_hash NOT IN (SELECT h FROM kept) \
                     AND (?5 = 0 OR EXISTS (SELECT 1 FROM root)) \
                     RETURNING device_id, client, created_at, last_used_at, \
                    CASE WHEN scope IS NULL AND parent_hash IS NULL \
                    AND (expires_at IS NULL OR expires_at > ?4) \
                    AND substr(device_id, 1, length(?2)) <> ?2 \
                    AND device_id IS NOT (SELECT k.device_id FROM auth_tokens k WHERE k.token_hash IN (SELECT h FROM root)) \
                    THEN 1 ELSE 0 END",
                )
                    .bind(user_bytes)
                    .bind(api_key_prefix)
                    .bind(crate::auth_token::hash(keep.token()))
                    .bind(now_unix_secs())
                    .bind(keep.revokes_nothing_if_gone())
                    .fetch_all(self.pool())
                    .await
            }
            None => {
                sqlx::query_as(
                    "DELETE FROM auth_tokens WHERE user_id = ?1 \
                     AND substr(device_id, 1, length(?2)) <> ?2 RETURNING device_id, client, created_at, last_used_at, \
                    CASE WHEN scope IS NULL AND parent_hash IS NULL \
                    AND (expires_at IS NULL OR expires_at > ?3) \
                    AND substr(device_id, 1, length(?2)) <> ?2 \
                    THEN 1 ELSE 0 END",
                )
                    .bind(user_bytes)
                    .bind(api_key_prefix)
                    .bind(now_unix_secs())
                    .fetch_all(self.pool())
                    .await
            }
        }
        .map_err(map_sqlx)?;
        Ok(crate::auth_token::fold_revoked(rows))
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple()))]
    async fn count_sessions_excluding_device(
        &self,
        user: UserId,
        device_id: &str,
    ) -> AuthResult<u32> {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(DISTINCT device_id) FROM auth_tokens \
             WHERE user_id = ?1 AND (((scope IS NULL OR scope = ?2) AND parent_hash IS NULL) \
                  OR (scope LIKE 'guest:%' AND parent_hash IS NOT NULL)) \
             AND (expires_at IS NULL OR expires_at > ?3) \
             AND substr(device_id, 1, length(?4)) <> ?4 AND device_id <> ?5",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(TokenScope::Full.to_stored())
        .bind(now_unix_secs())
        .bind(pharos_core::API_KEY_DEVICE_PREFIX)
        .bind(device_id)
        .fetch_one(self.pool())
        .await
        .map_err(map_sqlx)?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    #[tracing::instrument(skip(self, token))]
    async fn set_token_client(&self, token: &str, client: &str) -> AuthResult<()> {
        sqlx::query("UPDATE auth_tokens SET client = ?1 WHERE token_hash = ?2")
            .bind(crate::auth_token::clamp_client(client))
            .bind(crate::auth_token::hash(token))
            .execute(self.pool())
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    #[tracing::instrument(skip(self, token))]
    async fn touch_token(&self, token: &str, at_unix_secs: i64) -> AuthResult<()> {
        sqlx::query(
            "UPDATE auth_tokens SET last_used_at = ?1 \
             WHERE token_hash IN (WITH RECURSIVE chain(h) AS ( \
                 SELECT CAST(?2 AS TEXT) UNION SELECT t.parent_hash FROM auth_tokens t \
                   JOIN chain ON t.token_hash = chain.h WHERE t.parent_hash IS NOT NULL \
               ) SELECT h FROM chain) \
             AND (last_used_at IS NULL OR last_used_at < ?1)",
        )
        .bind(at_unix_secs)
        .bind(crate::auth_token::hash(token))
        .execute(self.pool())
        .await
        .map_err(map_sqlx)?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple()))]
    async fn sessions_for(&self, user: UserId) -> AuthResult<Vec<pharos_core::SessionRecord>> {
        let rows: Vec<crate::auth_token::SessionRow> = sqlx::query_as(
            "SELECT device_id, client, created_at, last_used_at FROM auth_tokens \
             WHERE user_id = ?1 AND (scope IS NULL OR scope = ?2) AND parent_hash IS NULL \
             AND (expires_at IS NULL OR expires_at > ?3) \
             AND substr(device_id, 1, length(?4)) <> ?4 \
             ORDER BY created_at DESC",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(TokenScope::Full.to_stored())
        .bind(now_unix_secs())
        .bind(pharos_core::API_KEY_DEVICE_PREFIX)
        .fetch_all(self.pool())
        .await
        .map_err(map_sqlx)?;
        Ok(crate::auth_token::fold_sessions(rows))
    }
}
