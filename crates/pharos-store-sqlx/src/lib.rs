//! sqlx-backed `MediaStore` impls. Features select backend:
//! - `sqlite` (default): in-process SQLite via `sqlx::Sqlite`.
//! - `postgres`: server-side Postgres via `sqlx::Postgres` (stub — full impl pending).

#[cfg(feature = "sqlite")]
pub mod sqlite;

#[cfg(feature = "sqlite")]
mod sqlite_put;

#[cfg(feature = "postgres")]
mod postgres_put;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod put_batch;

// Spec 024 — the audio analysis columns and when a stored result still holds.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod audio_analysis_row;

// The picture check columns, same shape.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod picture_check_row;

#[cfg(feature = "sqlite")]
mod auth_sqlite;

#[cfg(feature = "sqlite")]
mod read_position_sqlite;

#[cfg(feature = "sqlite")]
mod annotation_sqlite;

#[cfg(feature = "postgres")]
mod annotation_postgres;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod annotation_row;

#[cfg(feature = "sqlite")]
mod user_data_sqlite;

#[cfg(feature = "sqlite")]
mod preferences_sqlite;

#[cfg(feature = "sqlite")]
mod transcode_session_sqlite;

#[cfg(feature = "sqlite")]
mod sync_group_sqlite;

mod pool_metrics;
#[cfg(all(feature = "sqlite", feature = "postgres"))]
mod query_metrics;

#[cfg(feature = "postgres")]
pub mod postgres;

#[cfg(feature = "postgres")]
pub mod pg_sync_bus;

#[cfg(feature = "postgres")]
pub use pg_sync_bus::PgSyncBus;

#[cfg(all(feature = "sqlite", feature = "postgres"))]
pub mod any;

#[cfg(all(feature = "sqlite", feature = "postgres"))]
pub mod migrate;

// Server-wide config / identity persistence trait, shared by both
// backends (not a pharos-core domain trait — see module docs).
pub mod server_config;
pub use server_config::ServerConfigStore;

// Singleton background-work leadership (advisory lock under Postgres).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub mod bg_lock;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use bg_lock::{BgLeadership, GroupOwnership};

// JSON adapter for MediaProbe.subtitle_tracks persistence — kept
// outside the feature gates so both backends use it.
pub mod attachment_json;
pub mod subtitle_track_json;

// JSON adapter for MediaProbe.alternate_sources (edition files grouped
// under one item). Same pattern as chapters.
pub mod alternate_source_json;

// JSON adapter for MediaProbe.chapters persistence (T54 phase 4
// / T57 phase 2). Same pattern as subtitle_tracks.
pub mod chapter_json;

// JSON adapter for MediaProbe.audio_tracks (P16). Same pattern.
pub mod audio_track_json;

// How a language filter maps onto media_item_languages (migration 0056).
mod language_index;

// JSON adapter for MediaMetadata.provider_ids (LIB-C9). Same pattern.
pub mod provider_ids_json;

/// Shared `series_metadata` row shape (T9-series), used by both store backends.
pub(crate) mod series_meta_row;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod ratings;

/// Admin metadata edits and their field locks (ADR-0097).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod metadata_edit;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod lyrics_flag;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod subtitle_check;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod subtitle_styling;

/// E-reader passwords for the OPDS catalogue (045, ADR-0128).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod guest_pass;
mod reader_password;

/// Per-language provider text for shows and episodes (ADR-0062).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod translations;

/// How many accepted offline record ids each user's item keeps
/// (`offline_record_history`): a retry of any of them is a repeat. A device
/// holds one record per item until it is answered, so this many covers
/// every device a user plays an item on between one device's send and its
/// retry (ADR-0167).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const OFFLINE_RECORD_HISTORY: i64 = 32;

/// An offline record's id as stored in `user_data.offline_record_id`: the
/// same 64 bits as a signed integer, `None` for 0 (no id sent).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn offline_record_id(id: u64) -> Option<i64> {
    (id != 0).then(|| i64::from_ne_bytes(id.to_ne_bytes()))
}

// JSON adapter for the Vec<String> metadata columns —
// production_locations + trailers (T67). Same pattern.
pub mod string_list_json;

// LIB-B1 — backend-agnostic SQL builder for MediaStore::query(). Shared by
// both backends (only the placeholder token + null-limit token differ).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod media_query;

/// The columns `MediaStore::query_shallow` leaves empty: per-stream JSON
/// and long text, the bulk of a row's bytes and decode time.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
const SHALLOW_OMITTED: &[&str] = &[
    "subtitle_tracks_json",
    "attachments_json",
    "chapters_json",
    "audio_tracks_json",
    "alternate_sources_json",
    "trailers_json",
    "production_locations_json",
    "provider_ids",
    "overview",
    "tagline",
    "synopsis",
];

/// `columns`, a comma list of media columns, with each of
/// [`SHALLOW_OMITTED`] selected as `NULL` under its own name.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn shallow_columns(columns: &str) -> String {
    columns
        .split(',')
        .map(str::trim)
        .map(|c| {
            if SHALLOW_OMITTED.contains(&c) {
                format!("NULL AS {c}")
            } else {
                c.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A `transcode_sessions` row as both backends select it.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) type TranscodeSessionRow = (i64, String, String, String, Option<String>, Option<String>);

/// A selected [`TranscodeSessionRow`] as the domain record. A holder needs
/// both columns and a parseable user id; anything less is no holder.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn session_from_row(
    (media_id, decision_json, source_probe_json, burn_subtitle_indices_json, user_id, token_id): TranscodeSessionRow,
) -> pharos_core::PersistedTranscodeSession {
    let holder = user_id
        .and_then(|u| uuid::Uuid::parse_str(&u).ok())
        .zip(token_id)
        .map(|(user_id, token_id)| pharos_core::SessionHolder {
            user_id: pharos_core::UserId(user_id),
            token_id,
        });
    pharos_core::PersistedTranscodeSession {
        media_id: media_id as u64,
        decision_json,
        source_probe_json,
        burn_subtitle_indices_json,
        holder,
    }
}

// Session-token hashing + lifetime, shared by both backends' TokenStore.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod auth_token {
    use sha2::{Digest, Sha256};

    /// Default session-token lifetime: 90 days. Tokens are stored hashed
    /// with `created_at + this` as `expires_at`; `resolve` rejects any
    /// token past its expiry. Long enough that TV / mobile clients aren't
    /// forced to re-log frequently, short enough to bound a leaked token.
    pub(crate) const TTL_SECS: i64 = 90 * 24 * 60 * 60;

    /// Hash a raw session token for at-rest storage / lookup. Tokens are
    /// 122-bit random UUIDv4s, so a single SHA-256 (not a slow password
    /// KDF) is sufficient — there is nothing to brute-force. Returns
    /// lowercase hex.
    pub(crate) fn hash(token: &str) -> String {
        let digest = Sha256::digest(token.as_bytes());
        let mut out = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// One `auth_tokens` row as [`fold_sessions`] reads it:
    /// `(device_id, client, created_at, last_used_at)`, newest first.
    pub(crate) type SessionRow = (String, Option<String>, i64, Option<i64>);

    /// Folds a user's live session rows, newest first, into one
    /// [`pharos_core::SessionRecord`] per device: the newest token names the
    /// app (else the newest that recorded one) and the sign-in time, the latest use of any of them is the last use.
    /// Most recently used (else signed in) first; both backends share it so
    /// they answer alike.
    pub(crate) fn fold_sessions(rows: Vec<SessionRow>) -> Vec<pharos_core::SessionRecord> {
        let mut out: Vec<pharos_core::SessionRecord> = Vec::new();
        for (device_id, client, created_at, last_used) in rows {
            if let Some(d) = out.iter_mut().find(|d| d.device_id == device_id) {
                d.last_used_unix_secs = d.last_used_unix_secs.max(last_used);
                // Two tokens issued in one second sort either way: an app
                // recorded on either names the device.
                if d.client.is_none() {
                    d.client = client;
                }
                continue;
            }
            out.push(pharos_core::SessionRecord {
                device_id,
                client,
                signed_in_at_unix_secs: created_at,
                last_used_unix_secs: last_used,
            });
        }
        // Ties (one second's resolution) break by device id, so the order
        // never rests on the rows' own.
        out.sort_by(|a, b| {
            let at = |d: &pharos_core::SessionRecord| {
                d.last_used_unix_secs.unwrap_or(d.signed_in_at_unix_secs)
            };
            at(b)
                .cmp(&at(a))
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        out
    }

    /// One row a revoke's delete returned: a [`SessionRow`] and whether it
    /// was a live session (1) or not (0: an API key, a child, a restricted
    /// or expired token), decided in the `RETURNING` clause against the
    /// same rules as `sessions_for`.
    pub(crate) type RevokedRow = (String, Option<String>, i64, Option<i64>, i32);

    /// What a revoke removed, from its returned rows (in any order).
    pub(crate) fn fold_revoked(mut rows: Vec<RevokedRow>) -> pharos_core::Revoked {
        let total = rows.len() as u64;
        rows.sort_by_key(|r| std::cmp::Reverse(r.2));
        let sessions = fold_sessions(
            rows.into_iter()
                .filter(|r| r.4 == 1)
                .map(|(d, c, at, used, _)| (d, c, at, used))
                .collect(),
        );
        pharos_core::Revoked {
            rows: total,
            sessions,
        }
    }

    /// The longest app label stored; the sign-in path already bounds it,
    /// this is the store's own guard.
    pub(crate) const CLIENT_MAX_CHARS: usize = 64;

    pub(crate) fn clamp_client(client: &str) -> String {
        client.chars().take(CLIENT_MAX_CHARS).collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn hash_is_stable_hex_and_not_the_input() {
            let h = hash("abc123");
            assert_eq!(h.len(), 64); // SHA-256 = 32 bytes = 64 hex chars
            assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
            assert_ne!(h, "abc123");
            assert_eq!(h, hash("abc123")); // deterministic
            assert_ne!(h, hash("abc124")); // sensitive to input
        }

        #[test]
        fn sessions_fold_per_device_with_the_latest_use() {
            let rows = vec![
                ("tv".to_string(), Some("TV".to_string()), 300, None),
                (
                    "web".to_string(),
                    Some("Firefox".to_string()),
                    200,
                    Some(250),
                ),
                ("web".to_string(), Some("old".to_string()), 100, Some(900)),
            ];
            let out = fold_sessions(rows);
            assert_eq!(out.len(), 2);
            assert_eq!(out[0].device_id, "web", "used at 900 comes first");
            assert_eq!(
                out[0].client.as_deref(),
                Some("Firefox"),
                "newest token names it"
            );
            assert_eq!(out[0].signed_in_at_unix_secs, 200);
            assert_eq!(out[0].last_used_unix_secs, Some(900));
            assert_eq!(out[1].device_id, "tv");
            assert_eq!(out[1].last_used_unix_secs, None);
        }

        #[test]
        fn a_client_label_is_clamped() {
            assert_eq!(
                clamp_client(&"x".repeat(200)).chars().count(),
                CLIENT_MAX_CHARS
            );
        }
    }
}

/// LIB-A3 — build a root-scoped, path-boundary-safe SQL `LIKE` pattern for
/// the scan sweep. Matches only items strictly *under* `root` (i.e. paths
/// beginning `root` + path separator), never a sibling whose name merely
/// shares a string prefix (`/media/movies` must not match
/// `/media/movies-4k`). `%`/`_`/`\` in the root are escaped, so the query
/// MUST use `ESCAPE '\'`. The trailing `root/` is appended after escaping.
pub(crate) fn root_like_pattern(root: &str) -> String {
    let base = root.strip_suffix('/').unwrap_or(root);
    let mut out = String::with_capacity(base.len() + 2);
    for c in base.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push_str("/%");
    out
}

/// Civil year (UTC) of a Unix timestamp in seconds (Howard Hinnant's
/// `civil_from_days`).
pub fn unix_year(secs: i64) -> Option<u32> {
    let z = secs.div_euclid(86_400).checked_add(719_468)?;
    let era = if z >= 0 { z } else { z.checked_sub(146_096)? } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    u32::try_from(year).ok()
}

#[cfg(test)]
mod unix_year_tests {
    use super::unix_year;

    #[test]
    fn converts_unix_seconds_to_utc_civil_year() {
        assert_eq!(unix_year(0), Some(1970));
        assert_eq!(unix_year(1_078_876_800), Some(2004));
        assert_eq!(unix_year(867_715_200), Some(1997));
        assert_eq!(unix_year(-1), Some(1969));
        assert_eq!(unix_year(-214_704_000), Some(1963));
    }
}

/// Pass attempts before the `sort_name` backfill gives up until the next start.
pub(crate) const SORT_NAME_BACKFILL_ATTEMPTS: u32 = 5;

/// Delay before the first retry of the `sort_name` backfill; doubles each time.
pub(crate) const SORT_NAME_BACKFILL_BACKOFF: std::time::Duration =
    std::time::Duration::from_secs(2);

/// Run one backfill `pass` until it succeeds, retrying transient failures
/// (a busy database, a statement timeout) with doubling backoff. A pass is
/// idempotent and resumes where the last stopped, so retrying is safe. On
/// persistent failure it logs a warning and returns `None` rather than
/// failing: queries fall back to `title_fold` for the unfilled rows.
pub(crate) async fn run_sort_name_backfill<F, Fut>(
    attempts: u32,
    first_delay: std::time::Duration,
    mut pass: F,
) -> Option<u64>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<u64, sqlx::Error>>,
{
    let mut delay = first_delay;
    for attempt in 1..=attempts {
        match pass().await {
            Ok(filled) => return Some(filled),
            Err(error) if attempt >= attempts => {
                tracing::warn!(%error, attempts, "sort_name backfill gave up; unfilled rows sort by title_fold until the next start");
                return None;
            }
            Err(error) => {
                tracing::warn!(%error, attempt, retry_in = ?delay, "sort_name backfill failed, retrying");
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2);
            }
        }
    }
    None
}

/// One `UPDATE` of the library backfill: the library, its own LIKE pattern
/// and the patterns of every library nested under it, which keep their own
/// rows. Shortest root first so a nested root's own step always follows the
/// step of the root that contains it (B174).
pub(crate) struct BackfillStep {
    pub(crate) library_id: i64,
    pub(crate) like: String,
    pub(crate) nested_likes: Vec<String>,
}

pub(crate) fn backfill_plan(libs: &[pharos_core::Library]) -> Vec<BackfillStep> {
    let mut libs: Vec<&pharos_core::Library> = libs.iter().collect();
    libs.sort_by_key(|l| l.root_path.len());
    libs.iter()
        .map(|lib| {
            let base = lib.root_path.strip_suffix('/').unwrap_or(&lib.root_path);
            let inside = format!("{base}/");
            let nested_likes = libs
                .iter()
                .filter(|o| {
                    o.root_path.len() > lib.root_path.len() && o.root_path.starts_with(&inside)
                })
                .map(|o| root_like_pattern(&o.root_path))
                .collect();
            BackfillStep {
                library_id: lib.id,
                like: root_like_pattern(&lib.root_path),
                nested_likes,
            }
        })
        .collect()
}

/// SQL for one [`BackfillStep`]: only rows whose value would change are
/// written, and rows a nested library owns are left to that library's step.
/// `placeholder(n)` renders the n-th (1-based) bind; `distinct` is the
/// dialect's null-safe inequality. Binds, in order: library id, own pattern,
/// then each nested pattern.
pub(crate) fn backfill_sql(
    step: &BackfillStep,
    placeholder: impl Fn(usize) -> String,
    distinct: &str,
) -> String {
    let mut sql = format!(
        "UPDATE media_items SET library_id = {id} \
         WHERE path LIKE {like} ESCAPE '\\' AND library_id {distinct} {id}",
        id = placeholder(1),
        like = placeholder(2),
    );
    for i in 0..step.nested_likes.len() {
        sql.push_str(&format!(
            " AND path NOT LIKE {} ESCAPE '\\'",
            placeholder(3 + i)
        ));
    }
    sql
}

/// B98 — mark-and-sweep blast-radius guard. A scan deletes every row under a
/// root that it didn't observe this pass; if the media mount briefly
/// under-reports a directory (an NFS export returning a short/empty listing
/// with *no* error, so the walk's `walk_errors == 0` guard doesn't fire), a
/// huge swathe of still-present files looks deleted and the sweep wipes the
/// library. These bound how much one sweep may remove: the deletion must be
/// BOTH a large fraction of the root AND a large absolute count before it's
/// treated as suspicious and skipped. A genuine bulk delete (a removed series)
/// is a small slice; a mount glitch is a cliff. Deletion is merely delayed —
/// a later clean scan reconciles real removals.
pub(crate) const SWEEP_MAX_DELETE_FRACTION: f64 = 0.25;
/// Below this many candidate deletions the fraction cap does not apply, so
/// small libraries / tests can still prune normally (deleting 3 of 5 is fine;
/// deleting 8192 of 13972 is not).
pub(crate) const SWEEP_GUARD_MIN_DELETIONS: u64 = 100;

/// V1587 — a folded copy whose marks do not all fit under the per-item cap
/// on an item it folds into is kept as its own item, nothing changed.
pub(crate) fn kept_over_cap(from: i64, into: &[i64], left_out: u64) -> pharos_core::RetiredCopy {
    tracing::warn!(
        from,
        ?into,
        left_out,
        cap = pharos_core::ANNOTATIONS_PER_ITEM,
        "fold: a copy's annotations do not fit on the item it folds into; the copy stays its own item"
    );
    pharos_core::RetiredCopy::Kept { left_out }
}

/// Decide whether a sweep that would delete `unseen` of `total` rows under a
/// root is safe to apply. `true` = abort (too big; likely a partial listing).
/// Shared by every store's `sweep_unseen` so sqlite and postgres agree.
pub(crate) fn sweep_exceeds_guard(unseen: u64, total: u64) -> bool {
    unseen >= SWEEP_GUARD_MIN_DELETIONS
        && total > 0
        && (unseen as f64) > (total as f64) * SWEEP_MAX_DELETE_FRACTION
}

#[cfg(test)]
mod sweep_guard_tests {
    use super::sweep_exceeds_guard;

    #[test]
    fn small_deletes_are_always_allowed() {
        // Below the absolute floor, even a 100%-of-root delete is allowed.
        assert!(!sweep_exceeds_guard(3, 5));
        assert!(!sweep_exceeds_guard(99, 99));
    }

    #[test]
    fn large_fraction_over_floor_is_blocked() {
        // The B98 incident: 8192 of 13972 (~59%).
        assert!(sweep_exceeds_guard(8192, 13972));
        // Exactly at the fraction boundary is allowed; just over is blocked.
        assert!(!sweep_exceeds_guard(250, 1000));
        assert!(sweep_exceeds_guard(251, 1000));
    }

    #[test]
    fn large_absolute_but_small_fraction_is_allowed() {
        // 150 of 10000 (1.5%) — a real bulk delete, well under the cap.
        assert!(!sweep_exceeds_guard(150, 10_000));
    }
}

#[cfg(test)]
mod sort_name_backfill_retry_tests {
    use super::run_sort_name_backfill;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    const TICK: Duration = Duration::from_millis(1);

    #[tokio::test]
    async fn retries_a_transient_failure_then_reports_the_rows() {
        let calls = AtomicU32::new(0);
        let out = run_sort_name_backfill(5, TICK, || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 2 {
                    Err(sqlx::Error::PoolTimedOut)
                } else {
                    Ok(42)
                }
            }
        })
        .await;
        assert_eq!(out, Some(42));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn gives_up_without_panicking_on_a_persistent_failure() {
        let calls = AtomicU32::new(0);
        let out = run_sort_name_backfill(3, TICK, || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(sqlx::Error::PoolTimedOut) }
        })
        .await;
        assert_eq!(out, None);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}

#[cfg(test)]
mod root_like_tests {
    #![allow(clippy::unwrap_used)]
    use super::root_like_pattern;

    #[test]
    fn boundary_excludes_sibling_prefix() {
        // The classic bug: sweeping /media/movies must not match
        // /media/movies-4k. The pattern ends in "/%", so the separator is
        // mandatory.
        assert_eq!(root_like_pattern("/media/movies"), "/media/movies/%");
        assert_eq!(root_like_pattern("/media/movies/"), "/media/movies/%");
    }

    #[test]
    fn escapes_like_wildcards_in_root() {
        assert_eq!(root_like_pattern("/m_edia/50%off"), "/m\\_edia/50\\%off/%");
    }
}

/// Size of the connection pool a store opens.
///
/// Every request holds a connection for each query it runs, so a pool smaller
/// than the number of concurrent requests queues them; a request that cannot
/// get one within `acquire_timeout` fails instead of waiting forever. The
/// defaults are the sizes the stores used before they were configurable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolConfig {
    pub max_connections: u32,
    pub acquire_timeout: std::time::Duration,
}

impl PoolConfig {
    /// Matches `sqlx`'s own default, so leaving it unset changes nothing.
    pub const DEFAULT_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
    pub const DEFAULT_MAX_CONNECTIONS: u32 = 8;
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_connections: Self::DEFAULT_MAX_CONNECTIONS,
            acquire_timeout: Self::DEFAULT_ACQUIRE_TIMEOUT,
        }
    }
}

/// T-fix-RC1 — single-row mutable branding/config snapshot persisted
/// in the `runtime_config` table by both sqlite + postgres backends.
/// None for any field means "no override; fall back to config.toml".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeConfig {
    pub server_name: Option<String>,
    pub login_disclaimer: Option<String>,
    pub custom_css: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlx: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("migrate: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("parse: {0}")]
    Parse(String),
}

impl From<StoreError> for pharos_core::DomainError {
    fn from(e: StoreError) -> Self {
        pharos_core::DomainError::Backend(e.to_string())
    }
}
