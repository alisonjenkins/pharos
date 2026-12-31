//! Postgres backend mirroring the sqlite store (T39).
//!
//! Schema lives under `migrations/postgres/`. The trait surface is
//! identical to `SqliteStore` — handlers swap by changing the
//! `state::Stores` type alias and the `[database].url` scheme. Phase 1
//! does not run an integration suite here (real postgres + dockerized
//! CI lands with T37 phase 2); the impl is exercised by `cargo build
//! --features postgres` in CI.
//!
//! Differences from sqlite worth flagging:
//! - Numeric primary keys are `BIGINT` (i64) instead of sqlite
//!   `INTEGER`; `u64 → i64` conversion uses `try_from` (overflow
//!   reported as `DomainError::Backend`).
//! - `users.id` is `BYTEA` for the 16-byte UUID — same as sqlite's
//!   `BLOB`.
//! - `ON CONFLICT` upsert syntax matches sqlite's; postgres supports
//!   both (`ON CONFLICT (col) DO UPDATE`).

use crate::StoreError;
use pharos_core::{
    AdminCensus, AuthError, AuthResult, AuthToken, Collection, CollectionCount, CollectionStore,
    DomainError, DomainResult, EntityCounts, ExternalRatings, FailedLogins, Fingerprint, Genre,
    GenreCount, GenreStore, IssuedToken, ItemPerson, Keep, Library, LibraryKind, LibraryStore,
    MediaId, MediaItem, MediaKind, MediaMetadata, MediaProbe, MediaQuery, MediaStore,
    OverrideSource, PersistedSyncGroup, PersistedTranscodeSession, Person, PersonCount,
    PersonDetails, PersonKind, PersonRef, PersonStore, PlaybackProgress, Playlist, PlaylistEntry,
    PlaylistStore, PreferenceStore, ReadPosition, ReadPositionStore, ResolvedToken, ScanState,
    SecretString, SeriesEpisodeRow, SeriesIdentityRow, SeriesIdentityStore, SeriesInfo,
    SeriesKeyUpdate, SeriesMatchCandidate, SeriesMetadata, SeriesMetadataStore, SeriesOverride,
    Studio, StudioCount, StudioStore, SyncGroupStore, Tag, TagCount, TagStore, TokenId, TokenScope,
    TokenSelector, TokenStore, TranscodeSessionStore, UserDataStore, UserId, UserItemData,
    UserPolicy, UserRecord, UserStore,
};

const MEDIA_COLUMNS: &str = "id, path, title, kind, size_bytes, duration_ms, container, \
    bitrate_bps, video_codec, audio_codec, width, height, frame_rate_mille, \
    audio_channels, sample_rate, series_name, season_number, episode_number, \
    subtitle_tracks_json, attachments_json, artist, album, album_artist, genre, created_at, chapters_json, \
    video_profile, video_level, pixel_format, color_primaries, color_transfer, color_space, \
    audio_tracks_json, community_rating, critic_rating, official_rating, production_year, \
    premiere_date, overview, tagline, provider_ids, production_locations_json, trailers_json, \
    series_folder, series_year, series_key, track_number, disc_number, release_year, \
    synopsis, content_rating, network, release_date, has_primary_art, \
    match_provider, match_external_id, match_source, match_confidence, metadata_refreshed_at, \
    original_language, art_version, \
    book_format, book_page_count, book_author, book_publisher, book_series, \
    book_series_index, book_isbn, alternate_sources_json, video_3d_format, \
    extra_type, extra_owner, extra_owner_stem, \
    imdb_rating, rt_tomatometer, \
    bpm_mille, tempo_source, energy_mille, audio_analysis_version, \
    audio_analysis_mtime, audio_analysis_size, file_mtime, file_size_seen, \
    picture_check_version, picture_x, picture_y, picture_w, picture_h, \
    picture_check_mtime, picture_check_size, locked_fields";
use futures_util::TryStreamExt;
use sqlx::PgPool;
use std::str::FromStr;
use uuid::Uuid;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/postgres");

/// Rows per transaction in [`backfill_sort_names`]: small enough that row
/// locks are released between batches on a large library.
const SORT_NAME_BACKFILL_BATCH: i64 = 500;

/// Rows between progress log lines (a multiple of the batch size).
const SORT_NAME_BACKFILL_PROGRESS_EVERY: u64 = 5_000;

/// Fill `media_items.sort_name` for rows that predate migration 0054.
/// Keyset-paged on `id` and idempotent (`sort_name IS NULL`), so a crash
/// mid-way or a second run just continues. Returns the rows it filled.
pub(crate) async fn backfill_sort_names(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let mut after = -1_i64;
    let mut filled = 0_u64;
    loop {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, title FROM media_items \
             WHERE sort_name IS NULL AND id > $1 ORDER BY id LIMIT $2",
        )
        .bind(after)
        .bind(SORT_NAME_BACKFILL_BATCH)
        .fetch_all(pool)
        .await?;
        let Some(last) = rows.last().map(|(id, _)| *id) else {
            return Ok(filled);
        };
        let mut tx = pool.begin().await?;
        for (id, title) in &rows {
            sqlx::query(
                "UPDATE media_items SET sort_name = $1 WHERE id = $2 AND sort_name IS NULL",
            )
            .bind(pharos_core::sort_name(title))
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        filled = filled.saturating_add(u64::try_from(rows.len()).unwrap_or(0));
        after = last;
        if filled.is_multiple_of(SORT_NAME_BACKFILL_PROGRESS_EVERY) {
            tracing::info!(rows = filled, "sort_name backfill progress");
        }
    }
}

/// V1588 — fill `media_items.book_author_fold` for books that predate
/// migration 0087, in batches. Keyset-paged on `id` and idempotent
/// (`book_author_fold IS NULL`), like [`backfill_sort_names`]. Until it has
/// run, those rows match an author word by ASCII `LOWER(book_author)`.
pub(crate) async fn backfill_author_folds(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let mut after = -1_i64;
    let mut filled = 0_u64;
    loop {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, book_author FROM media_items \
             WHERE book_author IS NOT NULL AND book_author_fold IS NULL AND id > $1 \
             ORDER BY id LIMIT $2",
        )
        .bind(after)
        .bind(SORT_NAME_BACKFILL_BATCH)
        .fetch_all(pool)
        .await?;
        let Some(last) = rows.last().map(|(id, _)| *id) else {
            return Ok(filled);
        };
        let mut tx = pool.begin().await?;
        for (id, author) in &rows {
            let folded = fold_author_read(&mut tx, *id, author).await?;
            filled = filled.saturating_add(folded);
        }
        tx.commit().await?;
        after = last;
    }
}

/// Writes the fold of `author`, the author read for book `id`, only while
/// the row still has that author and no fold: a put since the read may have
/// changed or cleared the author (and written its own fold), and a fold of
/// the author read would then be stale. Answers the rows written (0 or 1).
pub(crate) async fn fold_author_read(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: i64,
    author: &str,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE media_items SET book_author_fold = $1 \
         WHERE id = $2 AND book_author_fold IS NULL AND book_author = $3",
    )
    .bind(author.to_lowercase())
    .bind(id)
    .bind(author)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// LIB-B4 — `MEDIA_COLUMNS` with each column qualified by a table alias,
/// for the search join (so the FromRow still maps the plain column names).
fn media_columns_prefixed_pg(alias: &str) -> String {
    MEDIA_COLUMNS
        .split(',')
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .map(|c| format!("{alias}.{c} AS {c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Clone)]
pub struct PostgresStore {
    pool: PgPool,
}

fn map_sqlx<E: std::fmt::Display>(e: E) -> AuthError {
    AuthError::Backend(e.to_string())
}

/// A `users` row as fetched by the user-store queries:
/// `(id_bytes, name, password_hash, admin, policy_json)`. Postgres stores
/// `admin` as `int4`, so the discriminant is `i32` (vs sqlite's `i64`).
type PgUserRow = (Vec<u8>, String, String, i32, Option<String>);

fn media_id_i64(id: MediaId) -> DomainResult<i64> {
    i64::try_from(id).map_err(|e| DomainError::Backend(format!("id overflow: {e}")))
}

fn now_unix_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl PostgresStore {
    /// `MediaStore::query`, selecting `columns`.
    async fn query_selecting(
        &self,
        q: &MediaQuery,
        columns: &str,
    ) -> DomainResult<(Vec<MediaItem>, u64)> {
        use crate::media_query::{self, Param};
        let user = media_query::user_data_user(q);
        let join_active = media_query::needs_user_data_join(q);
        // Postgres uses `$N`. When the user-data join is present its user id
        // binds as `$1`, so every builder placeholder is offset by one.
        let offset = usize::from(join_active);
        let built = media_query::build(q, |n| format!("${}", n + offset), "ALL");
        let join = if join_active {
            "LEFT JOIN user_data ud ON ud.item_id = media_items.id AND ud.user_id = $1"
        } else {
            ""
        };
        let where_clause = if built.where_sql.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", built.where_sql)
        };
        let limit_clause = built.limit_sql;
        let sql = format!(
            "SELECT {columns}, COUNT(*) OVER () AS total_count \
             FROM media_items {join} {where_clause} ORDER BY {} {limit_clause}",
            built.order_sql,
        );
        let mut query = sqlx::query_as::<_, QueryRow>(sqlx::AssertSqlSafe(sql));
        if let Some(uid) = user {
            query = query.bind(uid.0.as_bytes().to_vec());
        }
        for p in &built.params {
            query = match p {
                Param::Text(s) => query.bind(s.clone()),
                Param::Int(i) => query.bind(*i),
            };
        }
        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let total = match rows.first() {
            Some(r) => u64::try_from(r.total_count.max(0)).unwrap_or(0),
            None => self.query_count(q).await?,
        };
        let items = rows
            .into_iter()
            .map(|r| r.media.into_domain())
            .collect::<DomainResult<Vec<_>>>()?;
        Ok((items, total))
    }

    /// Open a pool and run migrations to latest; see [`PostgresStore::connect`]
    /// for the variant that also starts the `sort_name` backfill.
    pub async fn connect_without_backfill(url: &str) -> Result<Self, StoreError> {
        Self::connect_without_backfill_with(url, crate::PoolConfig::default()).await
    }

    /// [`connect_without_backfill`](Self::connect_without_backfill) with a
    /// pool of the given size.
    pub async fn connect_without_backfill_with(
        url: &str,
        sizing: crate::PoolConfig,
    ) -> Result<Self, StoreError> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(sizing.max_connections)
            .acquire_timeout(sizing.acquire_timeout)
            .connect(url)
            .await?;
        MIGRATOR.run(&pool).await?;
        crate::pool_metrics::spawn_pool_sampler("postgres", pool.clone());
        Ok(Self { pool })
    }

    /// Connect, migrate, and start filling `media_items.sort_name` for rows
    /// that predate migration 0054 in the background, so startup never waits
    /// on it. Unfilled rows sort by `title_fold` in the meantime.
    pub async fn connect(url: &str) -> Result<Self, StoreError> {
        Self::connect_with(url, crate::PoolConfig::default()).await
    }

    /// [`connect`](Self::connect) with a pool of the given size.
    pub async fn connect_with(url: &str, sizing: crate::PoolConfig) -> Result<Self, StoreError> {
        let store = Self::connect_without_backfill_with(url, sizing).await?;
        store.spawn_sort_name_backfill();
        Ok(store)
    }

    /// The task ends when the backfill finishes, gives up, or the pool closes;
    /// nothing awaits it because a missed run is harmless (see `connect`).
    fn spawn_sort_name_backfill(&self) {
        let pool = self.pool.clone();
        tokio::spawn(async move {
            let filled = crate::run_sort_name_backfill(
                crate::SORT_NAME_BACKFILL_ATTEMPTS,
                crate::SORT_NAME_BACKFILL_BACKOFF,
                || backfill_sort_names(&pool),
            )
            .await;
            if let Some(rows) = filled.filter(|n| *n > 0) {
                tracing::info!(rows, "backfilled media_items.sort_name");
            }
            match backfill_author_folds(&pool).await {
                Ok(0) => {}
                Ok(rows) => tracing::info!(rows, "backfilled media_items.book_author_fold"),
                Err(error) => tracing::warn!(
                    %error,
                    "book_author_fold backfill failed; those books match an author by ASCII LOWER until the next start"
                ),
            }
        });
    }

    /// Fill `sort_name` for every row still NULL, in batches. Idempotent;
    /// returns the rows filled by this call.
    pub async fn backfill_sort_names(&self) -> Result<u64, StoreError> {
        Ok(backfill_sort_names(&self.pool).await?)
    }

    /// Fill `book_author_fold` for every book still NULL (V1588). Idempotent;
    /// returns the rows filled by this call.
    pub async fn backfill_author_folds(&self) -> Result<u64, StoreError> {
        Ok(backfill_author_folds(&self.pool).await?)
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// LIB-B1 — total matching rows for `q` BEFORE LIMIT/OFFSET, the
    /// empty-page fallback for `query()`. Mirrors
    /// `SqliteStore::query_count`.
    async fn query_count(&self, q: &pharos_core::MediaQuery) -> DomainResult<u64> {
        use crate::media_query::{self, Param};
        let mut counting = q.clone();
        counting.limit = None;
        counting.start_index = 0;
        counting.sort = Vec::new();
        let user = media_query::user_data_user(&counting);
        let join_active = media_query::needs_user_data_join(&counting);
        let offset = usize::from(join_active);
        let built = media_query::build(&counting, |n| format!("${}", n + offset), "ALL");
        let join = if join_active {
            "LEFT JOIN user_data ud ON ud.item_id = media_items.id AND ud.user_id = $1"
        } else {
            ""
        };
        let where_clause = if built.where_sql.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", built.where_sql)
        };
        let sql = format!("SELECT COUNT(*) FROM media_items {join} {where_clause}");
        let mut query = sqlx::query_as::<_, (i64,)>(sqlx::AssertSqlSafe(sql));
        if let Some(uid) = user {
            query = query.bind(uid.0.as_bytes().to_vec());
        }
        for p in &built.params {
            query = match p {
                Param::Text(s) => query.bind(s.clone()),
                Param::Int(i) => query.bind(*i),
            };
        }
        let (count,) = query
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(u64::try_from(count.max(0)).unwrap_or(0))
    }

    /// LIB-B4 — the FTS (`search_tsv @@ to_tsquery`) ∪ substring
    /// `hit(rid, score)` subquery shared by the postgres search page +
    /// total. `score` is `ts_rank` for FTS hits (HIGHER = better; ORDER BY
    /// score DESC) and `-1` for substring-only hits so the ranked FTS hits
    /// sort first. Placeholders: `$1` = tsquery text, `$2` = LIKE needle
    /// (reused for title + overview). `MAX(score)` keeps a row's best arm.
    fn search_hit_subquery_pg() -> &'static str {
        "SELECT rid, MAX(score) AS score FROM ( \
             SELECT m1.id AS rid, ts_rank(m1.search_tsv, to_tsquery('simple', $1)) AS score \
             FROM media_items m1 WHERE m1.search_tsv @@ to_tsquery('simple', $1) \
             UNION ALL \
             SELECT m2.id AS rid, -1::real AS score FROM media_items m2 \
             WHERE (LOWER(m2.title) LIKE $2 OR LOWER(COALESCE(m2.overview, '')) LIKE $2) \
         ) hits GROUP BY rid"
    }

    /// LIB-B4 — one ranked page of postgres search hits.
    async fn search_page_pg(
        &self,
        tsquery: &str,
        needle: &str,
        kinds: &[MediaKind],
        limit: i64,
        offset: i64,
    ) -> DomainResult<Vec<MediaItem>> {
        // $1 tsquery, $2 needle are consumed by the hit subquery; kinds
        // start at $3, then limit/offset.
        let mut next = 3usize;
        let kind_clause = if kinds.is_empty() {
            String::new()
        } else {
            let holes: Vec<String> = kinds
                .iter()
                .map(|_| {
                    let p = format!("${next}");
                    next += 1;
                    p
                })
                .collect();
            format!("AND m.kind IN ({})", holes.join(", "))
        };
        let limit_ph = format!("${next}");
        next += 1;
        let offset_ph = format!("${next}");
        let sql = format!(
            "SELECT {cols} FROM ({hit}) hit \
             JOIN media_items m ON m.id = hit.rid \
             WHERE m.extra_type IS NULL {kind_clause} \
             ORDER BY hit.score DESC, m.id ASC LIMIT {limit_ph} OFFSET {offset_ph}",
            cols = media_columns_prefixed_pg("m"),
            hit = Self::search_hit_subquery_pg(),
        );
        let mut query = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql))
            .bind(tsquery)
            .bind(needle);
        for k in kinds {
            query = query.bind(k.as_str());
        }
        query = query.bind(limit).bind(offset);
        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        rows.into_iter().map(MediaRow::into_domain).collect()
    }

    /// LIB-B4 — total distinct postgres search hits BEFORE limit/offset.
    async fn search_total_pg(
        &self,
        tsquery: &str,
        needle: &str,
        kinds: &[MediaKind],
    ) -> DomainResult<u64> {
        let mut next = 3usize;
        let kind_clause = if kinds.is_empty() {
            String::new()
        } else {
            let holes: Vec<String> = kinds
                .iter()
                .map(|_| {
                    let p = format!("${next}");
                    next += 1;
                    p
                })
                .collect();
            format!("AND m.kind IN ({})", holes.join(", "))
        };
        let sql = format!(
            "SELECT COUNT(*) FROM ({hit}) hit \
             JOIN media_items m ON m.id = hit.rid WHERE m.extra_type IS NULL {kind_clause}",
            hit = Self::search_hit_subquery_pg(),
        );
        let mut query = sqlx::query_as::<_, (i64,)>(sqlx::AssertSqlSafe(sql))
            .bind(tsquery)
            .bind(needle);
        for k in kinds {
            query = query.bind(k.as_str());
        }
        let (count,) = query
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(u64::try_from(count.max(0)).unwrap_or(0))
    }

    /// LIB-B5 — aggregate facet counts over the base query's WHERE scope
    /// (postgres mirror of `SqliteStore::facets_impl`).
    async fn facets_impl(
        &self,
        base: &pharos_core::MediaQuery,
        req: &pharos_core::FacetRequest,
    ) -> DomainResult<pharos_core::MediaFacets> {
        use crate::media_query::{self, Param};
        use pharos_core::{FacetValue, MediaFacets};
        let mut out = MediaFacets::default();
        if !req.is_any() {
            return Ok(out);
        }
        let mut scope = base.clone();
        scope.sort = Vec::new();
        scope.limit = None;
        scope.start_index = 0;
        let user = media_query::user_data_user(&scope);
        let join_active = media_query::needs_user_data_join(&scope);
        // The user-data join binds $1; the base builder placeholders start at
        // $2 (offset by one). Each facet statement appends NO further params,
        // so the builder offset is the only adjustment.
        let base_offset = usize::from(join_active);
        let built = media_query::build(&scope, |n| format!("${}", n + base_offset), "ALL");
        let join = if join_active {
            "LEFT JOIN user_data ud ON ud.item_id = media_items.id AND ud.user_id = $1"
        } else {
            ""
        };
        let where_clause = if built.where_sql.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", built.where_sql)
        };
        let matched = format!("SELECT media_items.id FROM media_items {join} {where_clause}");

        async fn run_facet(
            pool: &PgPool,
            sql: &str,
            user: Option<UserId>,
            params: &[Param],
        ) -> DomainResult<Vec<FacetValue>> {
            let mut q = sqlx::query_as::<_, (String, String, i64)>(sqlx::AssertSqlSafe(sql));
            if let Some(uid) = user {
                q = q.bind(uid.0.as_bytes().to_vec());
            }
            for p in params {
                q = match p {
                    Param::Text(s) => q.bind(s.clone()),
                    Param::Int(i) => q.bind(*i),
                };
            }
            let rows = q
                .fetch_all(pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
            Ok(rows
                .into_iter()
                .map(|(value, wire_id, c)| FacetValue {
                    value,
                    wire_id,
                    count: c.max(0) as u32,
                })
                .collect())
        }

        let entity_facets: &[(bool, &str, &str)] = &[
            (req.genres, "item_genres", "genre_id"),
            (req.studios, "item_studios", "studio_id"),
            (req.tags, "item_tags", "tag_id"),
            (req.people, "item_people", "person_id"),
        ];
        let entity_tables: &[&str] = &["genres", "studios", "tags", "people"];
        for (idx, (want, join_tbl, join_col)) in entity_facets.iter().enumerate() {
            if !*want {
                continue;
            }
            let entity = entity_tables[idx];
            let sql = format!(
                "SELECT e.name, e.wire_id, COUNT(DISTINCT j.item_id) AS c \
                 FROM {entity} e JOIN {join_tbl} j ON j.{join_col} = e.id \
                 WHERE j.item_id IN ({matched}) \
                 GROUP BY e.id, e.name, e.wire_id \
                 ORDER BY c DESC, e.name ASC"
            );
            let vals = run_facet(&self.pool, &sql, user, &built.params).await?;
            match entity {
                "genres" => out.genres = vals,
                "studios" => out.studios = vals,
                "tags" => out.tags = vals,
                "people" => out.people = vals,
                _ => {}
            }
        }

        if req.years {
            let sql = format!(
                "SELECT production_year::text, production_year::text, COUNT(*) AS c \
                 FROM media_items WHERE production_year IS NOT NULL \
                 AND id IN ({matched}) GROUP BY production_year \
                 ORDER BY production_year DESC"
            );
            out.years = run_facet(&self.pool, &sql, user, &built.params).await?;
        }
        if req.official_ratings {
            let sql = format!(
                "SELECT official_rating, official_rating, COUNT(*) AS c \
                 FROM media_items WHERE official_rating IS NOT NULL AND official_rating <> '' \
                 AND id IN ({matched}) GROUP BY official_rating \
                 ORDER BY c DESC, official_rating ASC"
            );
            out.official_ratings = run_facet(&self.pool, &sql, user, &built.params).await?;
        }
        for (want, kind, slot) in [
            (req.audio_languages, crate::language_index::AUDIO, 0),
            (req.subtitle_languages, crate::language_index::SUBTITLE, 1),
        ] {
            if !want {
                continue;
            }
            // The rows hold canonical tags, one per item and language, so
            // the count is items carrying the language.
            let sql = format!(
                "SELECT lang, lang, COUNT(*) FROM media_item_languages \
                 WHERE kind = '{kind}' AND item_id IN ({matched}) \
                 GROUP BY lang ORDER BY COUNT(*) DESC, lang ASC"
            );
            let vals = run_facet(&self.pool, &sql, user, &built.params).await?;
            if slot == 0 {
                out.audio_languages = vals;
            } else {
                out.subtitle_languages = vals;
            }
        }
        if req.description_languages {
            let sql = crate::translations::description_languages_sql(&matched);
            out.description_languages = run_facet(&self.pool, &sql, user, &built.params).await?;
        }
        if req.edition_languages {
            for kind in [
                crate::language_index::AUDIO,
                crate::language_index::SUBTITLE,
            ] {
                // Grouped files keep their tracks inside the item's blob, not in
                // `media_item_languages`; few items have any, so it is read here.
                let sql = format!(
                    "SELECT l, l, COUNT(DISTINCT m.id) FROM media_items m \
                     CROSS JOIN LATERAL json_array_elements(m.alternate_sources_json::json) s \
                     CROSS JOIN LATERAL media_item_language_tags( \
                       (s -> 'probe' -> '{kind}_tracks')::text) l \
                     WHERE m.alternate_sources_json <> '[]' AND m.id IN ({matched}) \
                     GROUP BY l ORDER BY COUNT(DISTINCT m.id) DESC, l ASC"
                );
                let vals = run_facet(&self.pool, &sql, user, &built.params).await?;
                if kind == crate::language_index::AUDIO {
                    out.edition_audio_languages = vals;
                } else {
                    out.edition_subtitle_languages = vals;
                }
            }
        }
        Ok(out)
    }
}

impl crate::ServerConfigStore for PostgresStore {
    /// Read or initialise this server's stable identity UUID. Mirrors
    /// `SqliteStore::load_or_create_server_id` (T35).
    async fn load_or_create_server_id(&self) -> Result<String, StoreError> {
        if let Some((id,)) =
            sqlx::query_as::<_, (String,)>("SELECT server_id FROM system_identity WHERE id = 1")
                .fetch_optional(&self.pool)
                .await?
        {
            return Ok(id);
        }
        let new_id = Uuid::new_v4().simple().to_string();
        let now = now_unix_secs();
        match sqlx::query(
            "INSERT INTO system_identity (id, server_id, created_at) VALUES (1, $1, $2)",
        )
        .bind(&new_id)
        .bind(now)
        .execute(&self.pool)
        .await
        {
            Ok(_) => Ok(new_id),
            Err(sqlx::Error::Database(_)) => {
                let (id,) = sqlx::query_as::<_, (String,)>(
                    "SELECT server_id FROM system_identity WHERE id = 1",
                )
                .fetch_one(&self.pool)
                .await?;
                Ok(id)
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn load_or_create_secret(&self, name: &str, fresh: &[u8]) -> Result<Vec<u8>, StoreError> {
        let now = now_unix_secs();
        sqlx::query(
            "INSERT INTO server_secrets (name, value, created_at) VALUES ($1, $2, $3) ON CONFLICT (name) DO NOTHING",
        )
        .bind(name)
        .bind(fresh)
        .bind(now)
        .execute(&self.pool)
        .await?;
        let (value,) =
            sqlx::query_as::<_, (Vec<u8>,)>("SELECT value FROM server_secrets WHERE name = $1")
                .bind(name)
                .fetch_one(&self.pool)
                .await?;
        Ok(value)
    }

    async fn load_runtime_config(&self) -> Result<crate::RuntimeConfig, StoreError> {
        let row = sqlx::query_as::<_, (Option<String>, Option<String>, Option<String>)>(
            "SELECT server_name, login_disclaimer, custom_css FROM runtime_config WHERE id = 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some((s, l, c)) => crate::RuntimeConfig {
                server_name: s,
                login_disclaimer: l,
                custom_css: c,
            },
            None => crate::RuntimeConfig::default(),
        })
    }

    async fn set_runtime_config(&self, cfg: &crate::RuntimeConfig) -> Result<(), StoreError> {
        let now = now_unix_secs();
        sqlx::query(
            "INSERT INTO runtime_config (id, server_name, login_disclaimer, custom_css, updated_at)
             VALUES (1, $1, $2, $3, $4)
             ON CONFLICT (id) DO UPDATE SET
                 server_name = EXCLUDED.server_name,
                 login_disclaimer = EXCLUDED.login_disclaimer,
                 custom_css = EXCLUDED.custom_css,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(&cfg.server_name)
        .bind(&cfg.login_disclaimer)
        .bind(&cfg.custom_css)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// T69 — rename a library by `wire_id` in place (see the sqlite twin).
    async fn rename_library(&self, wire_id: &str, new_name: &str) -> Result<u64, StoreError> {
        let res = sqlx::query("UPDATE libraries SET name = $1 WHERE wire_id = $2")
            .bind(new_name)
            .bind(wire_id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    /// T72 — read a persisted named-configuration section blob by key (see
    /// the sqlite twin). `None` when the section has never been written.
    async fn load_named_config(&self, key: &str) -> Result<Option<String>, StoreError> {
        let row = sqlx::query_as::<_, (String,)>("SELECT value FROM named_config WHERE key = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(v,)| v))
    }

    /// T72 — upsert a named-configuration section blob (see the sqlite twin).
    async fn set_named_config(&self, key: &str, value: &str) -> Result<(), StoreError> {
        let now = now_unix_secs();
        sqlx::query(
            "INSERT INTO named_config (key, value, updated_at)
             VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET
                 value = EXCLUDED.value,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(key)
        .bind(value)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// LIB-B2 — distinct `(series_folder, series_name)` keys (see the sqlite
    /// twin). Used by the API to resolve a `?ParentId=<series synth id>`.
    #[tracing::instrument(skip(self))]
    async fn distinct_series_keys(&self) -> Result<Vec<(Option<String>, String)>, StoreError> {
        let rows = sqlx::query_as::<_, (Option<String>, String)>(
            "SELECT DISTINCT CASE WHEN series_folder IS NULL THEN NULL \
             ELSE COALESCE(series_key, series_folder) END, series_name FROM media_items \
             WHERE series_name IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// LIB-B2 — distinct `(series_folder, series_name, season_number)` keys.
    #[tracing::instrument(skip(self))]
    async fn distinct_season_keys(&self) -> Result<Vec<(Option<String>, String, i64)>, StoreError> {
        // season_number is INTEGER (INT4) in the postgres schema — decoding
        // it as i64 aborts the whole query ("mismatched types … INT4"),
        // which 500'd every /Items?ParentId=<season> (B19). Decode i32,
        // widen after.
        let rows = sqlx::query_as::<_, (Option<String>, String, i32)>(
            "SELECT DISTINCT CASE WHEN series_folder IS NULL THEN NULL \
             ELSE COALESCE(series_key, series_folder) END, series_name, season_number \
             FROM media_items \
             WHERE series_name IS NOT NULL AND season_number IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(f, n, sn)| (f, n, i64::from(sn)))
            .collect())
    }

    /// LIB-B2 — distinct non-empty artist + album_artist names.
    #[tracing::instrument(skip(self))]
    async fn distinct_artist_names(&self) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query_as::<_, (String,)>(
            "SELECT DISTINCT artist AS n FROM media_items WHERE artist IS NOT NULL AND artist <> '' \
             UNION SELECT DISTINCT album_artist FROM media_items \
             WHERE album_artist IS NOT NULL AND album_artist <> ''",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(n,)| n).collect())
    }

    /// LIB-B2 — distinct non-empty album names.
    #[tracing::instrument(skip(self))]
    async fn distinct_album_names(&self) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query_as::<_, (String,)>(
            "SELECT DISTINCT album FROM media_items WHERE album IS NOT NULL AND album <> ''",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(n,)| n).collect())
    }

    /// LIB-B2 — distinct raw `genre` probe strings (legacy ParentId=genre
    /// fallback; see the sqlite twin).
    #[tracing::instrument(skip(self))]
    async fn distinct_genre_fields(&self) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query_as::<_, (String,)>(
            "SELECT DISTINCT genre FROM media_items WHERE genre IS NOT NULL AND genre <> ''",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(n,)| n).collect())
    }
}

impl PostgresStore {
    async fn put_rows_in_tx(&self, rows: &[&MediaItem]) -> DomainResult<()> {
        use crate::postgres_put::{bind_item, upsert_sql, MAX_ROWS_PER_STATEMENT};
        let backend = |e: sqlx::Error| DomainError::Backend(e.to_string());
        let mut tx = self.pool.begin().await.map_err(backend)?;
        for chunk in rows.chunks(MAX_ROWS_PER_STATEMENT) {
            let mut q = sqlx::query(sqlx::AssertSqlSafe(upsert_sql(chunk.len())));
            for item in chunk {
                q = bind_item(q, item)?;
            }
            q.execute(&mut *tx).await.map_err(backend)?;
        }
        tx.commit().await.map_err(backend)
    }
}

/// A media id as PostgreSQL stores it.
fn fold_id(m: MediaId) -> DomainResult<i64> {
    i64::try_from(m).map_err(|e| DomainError::Backend(format!("id overflow: {e}")))
}

fn map_backend(e: sqlx::Error) -> DomainError {
    DomainError::Backend(e.to_string())
}

/// The folded copy's annotations not yet on `into`, numbered per user, oldest
/// first, with the count each user already holds there (V1587). A row is
/// skipped where its origin is already on the item (as itself or as a copy)
/// or the very same one (every field but its id and updated time) is there,
/// while two marks that differ only in their end, quote or note both carry.
const FOLD_CARRIED: &str = "SELECT a.user_id AS user_id, a.kind AS kind, a.locator AS locator, \
     a.position_ms AS position_ms, a.end_locator AS end_locator, a.quote AS quote, \
     a.note AS note, a.created_at AS created_at, a.updated_at AS updated_at, \
     COALESCE(a.origin_id, a.id) AS origin, \
     ROW_NUMBER() OVER (PARTITION BY a.user_id ORDER BY a.created_at, a.id) AS rn, \
     (SELECT COUNT(*) FROM annotations c WHERE c.user_id = a.user_id \
     AND c.item_id = $2) AS held \
     FROM annotations a \
     WHERE a.item_id = $1 AND EXISTS (SELECT 1 FROM media_items WHERE id = $2) \
     AND NOT EXISTS (SELECT 1 FROM annotations b WHERE b.user_id = a.user_id \
     AND b.item_id = $2 AND (b.id = COALESCE(a.origin_id, a.id) \
     OR b.origin_id = COALESCE(a.origin_id, a.id) \
     OR (b.kind = a.kind AND b.locator = a.locator \
     AND b.position_ms IS NOT DISTINCT FROM a.position_ms \
     AND b.end_locator IS NOT DISTINCT FROM a.end_locator AND b.quote IS NOT DISTINCT FROM a.quote \
     AND b.note IS NOT DISTINCT FROM a.note AND b.created_at = a.created_at)))";

/// How many of `from`'s annotations would not fit on `into`.
async fn fold_left_out(conn: &mut sqlx::PgConnection, from: i64, into: i64) -> DomainResult<u64> {
    let left_out: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM ({FOLD_CARRIED}) s WHERE s.rn > $3 - s.held"
    )))
    .bind(from)
    .bind(into)
    .bind(i64::from(pharos_core::ANNOTATIONS_PER_ITEM))
    .fetch_one(&mut *conn)
    .await
    .map_err(map_backend)?;
    Ok(u64::try_from(left_out).unwrap_or(0))
}

/// A note edited on the copy since an earlier copy of it reaches that copy
/// on `into` (V1587). Run before the room is counted: a refreshed note can
/// make a mark match one there, or stop matching.
async fn refresh_copied_notes(
    conn: &mut sqlx::PgConnection,
    from: i64,
    into: i64,
) -> DomainResult<()> {
    sqlx::query(
        "UPDATE annotations SET note = a.note, updated_at = a.updated_at FROM annotations a \
         WHERE annotations.item_id = $2 AND a.item_id = $1 \
         AND annotations.user_id = a.user_id \
         AND annotations.origin_id = COALESCE(a.origin_id, a.id) \
         AND a.updated_at > annotations.updated_at",
    )
    .bind(from)
    .bind(into)
    .execute(&mut *conn)
    .await
    .map_err(map_backend)?;
    Ok(())
}

/// Copies `from`'s annotations onto `into` (V1587): a note edited on the
/// copy since an earlier copy reaches it, and each new one records the
/// annotation it came from (`origin_id`). The room is counted in the insert's
/// own statement, so on the very rows it takes as they stand then (a note
/// refreshed or edited since an earlier count can make a mark that matched
/// one there distinct), and nothing is inserted when any would not fit: the
/// count left out is answered, for the caller to roll back.
async fn carry_annotations(
    conn: &mut sqlx::PgConnection,
    from: i64,
    into: i64,
) -> DomainResult<u64> {
    refresh_copied_notes(conn, from, into).await?;
    let left_out: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH s AS ({FOLD_CARRIED}), \
         over AS (SELECT COUNT(*) AS n FROM s WHERE s.rn > $3 - s.held), \
         copied AS (INSERT INTO annotations (user_id, item_id, kind, locator, position_ms, \
         end_locator, quote, note, created_at, updated_at, origin_id) \
         SELECT s.user_id, $2, s.kind, s.locator, s.position_ms, s.end_locator, \
         s.quote, s.note, s.created_at, s.updated_at, s.origin \
         FROM s WHERE (SELECT n FROM over) = 0 RETURNING 1) \
         SELECT n FROM over"
    )))
    .bind(from)
    .bind(into)
    .bind(i64::from(pharos_core::ANNOTATIONS_PER_ITEM))
    .fetch_one(&mut *conn)
    .await
    .map_err(map_backend)?;
    Ok(u64::try_from(left_out).unwrap_or(0))
}

/// Each viewer's played, play count, favourite and resume state, and with
/// [`pharos_core::FoldResume::Carry`] the reading place, of `from` merged onto
/// `into`, keeping the furthest (see [`MediaStore::merge_user_data`]).
async fn merge_user_state(
    conn: &mut sqlx::PgConnection,
    from: i64,
    into: i64,
    resume: pharos_core::FoldResume,
) -> DomainResult<()> {
    sqlx::query(
        "INSERT INTO user_data (user_id, item_id, played, play_count, \
         last_played_position_ticks, is_favorite, last_played_at) \
         SELECT user_id, $2, played, play_count, \
         CASE WHEN $3::boolean THEN last_played_position_ticks ELSE 0 END, \
         is_favorite, CASE WHEN $3::boolean THEN last_played_at ELSE 0 END FROM user_data \
         WHERE item_id = $1 AND EXISTS (SELECT 1 FROM media_items WHERE id = $2) \
         ON CONFLICT (user_id, item_id) DO UPDATE SET \
         played = GREATEST(user_data.played, excluded.played), \
         play_count = GREATEST(user_data.play_count, excluded.play_count), \
         is_favorite = GREATEST(user_data.is_favorite, excluded.is_favorite), \
         last_played_position_ticks = CASE \
         WHEN $3::boolean AND excluded.last_played_at > user_data.last_played_at \
         THEN excluded.last_played_position_ticks \
         ELSE user_data.last_played_position_ticks END, \
         last_played_at = CASE WHEN $3::boolean \
         THEN GREATEST(user_data.last_played_at, excluded.last_played_at) \
         ELSE user_data.last_played_at END",
    )
    .bind(from)
    .bind(into)
    .bind(resume == pharos_core::FoldResume::Carry)
    .execute(&mut *conn)
    .await
    .map_err(|e| DomainError::Backend(e.to_string()))?;
    // V1391 — a book's reading place carries with its resume point: the
    // newer save wins. A locator names its format (`epub1:`, `pdf1:`), so
    // one saved in another format opens at the start rather than misplaced.
    if resume == pharos_core::FoldResume::Carry {
        sqlx::query(
            "INSERT INTO read_positions (user_id, item_id, locator, fraction, updated_at) \
             SELECT user_id, $2, locator, fraction, updated_at FROM read_positions \
             WHERE item_id = $1 AND EXISTS (SELECT 1 FROM media_items WHERE id = $2) \
             ON CONFLICT (user_id, item_id) DO UPDATE SET \
             locator = excluded.locator, fraction = excluded.fraction, \
             updated_at = excluded.updated_at \
             WHERE excluded.updated_at > read_positions.updated_at",
        )
        .bind(from)
        .bind(into)
        .execute(&mut *conn)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
    }
    Ok(())
}

impl PostgresStore {
    /// B98 — the rows under a root (as its `LIKE` pattern) that a sweep for
    /// `scan_id` would delete, and all its rows.
    async fn sweep_counts(&self, scan_id: i64, like: &str) -> DomainResult<(u64, u64)> {
        let (unseen, total): (i64, i64) = sqlx::query_as(
            "SELECT \
               COUNT(*) FILTER (WHERE last_seen_scan_id IS NULL OR last_seen_scan_id != $1), \
               COUNT(*) \
             FROM media_items WHERE path LIKE $2 ESCAPE '\\'",
        )
        .bind(scan_id)
        .bind(like)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok((unseen.max(0) as u64, total.max(0) as u64))
    }
}

impl MediaStore for PostgresStore {
    #[tracing::instrument(skip(self), fields(media.id = %id))]
    async fn get(&self, id: MediaId) -> DomainResult<MediaItem> {
        let id_i64 = media_id_i64(id)?;
        let sql = format!("SELECT {MEDIA_COLUMNS} FROM media_items WHERE id = $1");
        let row = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql))
            .bind(id_i64)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        match row {
            Some(r) => r.into_domain(),
            None => Err(DomainError::NotFound(id)),
        }
    }

    #[tracing::instrument(skip(self, ids), fields(count = ids.len()))]
    async fn get_many(&self, ids: &[MediaId]) -> DomainResult<Vec<MediaItem>> {
        let ids_i64 = ids
            .iter()
            .map(|id| media_id_i64(*id))
            .collect::<DomainResult<Vec<i64>>>()?;
        let sql = format!("SELECT {MEDIA_COLUMNS} FROM media_items WHERE id = ANY($1)");
        let rows = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql))
            .bind(ids_i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let mut by_id: std::collections::HashMap<MediaId, MediaItem> =
            std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            let item = row.into_domain()?;
            by_id.insert(item.id, item);
        }
        Ok(ids.iter().filter_map(|id| by_id.get(id).cloned()).collect())
    }

    #[tracing::instrument(skip(self, item), fields(media.id = %item.id, media.kind = item.kind.as_str()))]
    async fn put(&self, item: MediaItem) -> DomainResult<()> {
        let sql = crate::postgres_put::upsert_sql(1);
        crate::postgres_put::bind_item(sqlx::query(sqlx::AssertSqlSafe(sql)), &item)?
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    /// One transaction (one commit, one WAL flush) for the whole batch instead
    /// of an autocommit per item. If any statement fails the transaction rolls
    /// back and the items are written one at a time, so a single bad row is
    /// reported by id and does not cost its neighbours.
    #[tracing::instrument(skip(self, items), fields(batch.len = items.len()))]
    async fn put_batch(&self, items: &[MediaItem]) -> DomainResult<()> {
        let rows = crate::put_batch::rows_for_batch(items);
        match rows.as_slice() {
            [] => return Ok(()),
            [one] => return self.put((*one).clone()).await,
            _ => {}
        }
        match self.put_rows_in_tx(&rows).await {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(
                    batch.len = rows.len(),
                    error = %e,
                    "put_batch: transaction failed; retrying item by item"
                );
                crate::put_batch::put_each(self, &rows).await
            }
        }
    }

    #[tracing::instrument(skip(self))]
    async fn list(&self) -> DomainResult<Vec<MediaItem>> {
        let sql = format!("SELECT {MEDIA_COLUMNS} FROM media_items ORDER BY id");
        // Map each row as it arrives so the raw `MediaRow` buffer for the whole
        // library is never resident next to the finished items.
        let mut rows = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql)).fetch(&self.pool);
        let mut items = Vec::new();
        while let Some(row) = rows
            .try_next()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?
        {
            items.push(row.into_domain()?);
        }
        Ok(items)
    }

    #[tracing::instrument(skip(self, q))]
    async fn query(&self, q: &MediaQuery) -> DomainResult<(Vec<MediaItem>, u64)> {
        self.query_selecting(q, MEDIA_COLUMNS).await
    }

    #[tracing::instrument(skip(self, q))]
    async fn query_shallow(&self, q: &MediaQuery) -> DomainResult<(Vec<MediaItem>, u64)> {
        static COLUMNS: std::sync::LazyLock<String> =
            std::sync::LazyLock::new(|| crate::shallow_columns(MEDIA_COLUMNS));
        self.query_selecting(q, &COLUMNS).await
    }

    #[tracing::instrument(skip(self, q))]
    async fn query_ids(&self, q: &MediaQuery) -> DomainResult<Vec<MediaId>> {
        use crate::media_query::{self, Param};
        let user = media_query::user_data_user(q);
        let join_active = media_query::needs_user_data_join(q);
        let offset = usize::from(join_active);
        let built = media_query::build(q, |n| format!("${}", n + offset), "ALL");
        let join = if join_active {
            "LEFT JOIN user_data ud ON ud.item_id = media_items.id AND ud.user_id = $1"
        } else {
            ""
        };
        let where_clause = if built.where_sql.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", built.where_sql)
        };
        let sql = format!(
            "SELECT media_items.id FROM media_items {join} {where_clause} ORDER BY {} {}",
            built.order_sql, built.limit_sql,
        );
        let mut query = sqlx::query_as::<_, (i64,)>(sqlx::AssertSqlSafe(sql));
        if let Some(uid) = user {
            query = query.bind(uid.0.as_bytes().to_vec());
        }
        for p in &built.params {
            query = match p {
                Param::Text(s) => query.bind(s.clone()),
                Param::Int(i) => query.bind(*i),
            };
        }
        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows.into_iter().map(|(id,)| id as MediaId).collect())
    }

    #[tracing::instrument(skip(self, q))]
    async fn search(&self, q: &pharos_core::SearchQuery) -> DomainResult<(Vec<MediaItem>, u64)> {
        let tokens = pharos_core::search_tokens(&q.term);
        if tokens.is_empty() {
            return Ok((Vec::new(), 0));
        }
        // to_tsquery('simple', $1) input: prefix-marked, AND-joined tokens.
        // Tokens are alphanumeric-only (search_tokens), so no tsquery
        // operator can leak; bound as a single parameter, never interpolated.
        let tsquery = tokens
            .iter()
            .map(|t| format!("{t}:*"))
            .collect::<Vec<_>>()
            .join(" & ");
        let needle = format!(
            "%{}%",
            crate::media_query::like_escape(&q.term.trim().to_lowercase())
        );
        let limit = i64::from(q.limit.max(1));
        let offset = i64::from(q.offset);
        let total = self.search_total_pg(&tsquery, &needle, &q.kinds).await?;
        let rows = self
            .search_page_pg(&tsquery, &needle, &q.kinds, limit, offset)
            .await?;
        Ok((rows, total))
    }

    #[tracing::instrument(skip(self, base, req))]
    async fn facets(
        &self,
        base: &pharos_core::MediaQuery,
        req: &pharos_core::FacetRequest,
    ) -> DomainResult<pharos_core::MediaFacets> {
        self.facets_impl(base, req).await
    }

    #[tracing::instrument(skip(self), fields(media.path = %path.display()))]
    async fn id_at_path(&self, path: &std::path::Path) -> DomainResult<Option<MediaId>> {
        let id: Option<i64> = sqlx::query_scalar("SELECT id FROM media_items WHERE path = $1")
            .bind(path.to_string_lossy().as_ref())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        id.map(|id| {
            u64::try_from(id).map_err(|e| DomainError::Backend(format!("id negative: {e}")))
        })
        .transpose()
    }

    #[tracing::instrument(skip(self), fields(media.id = %id))]
    async fn scan_state(&self, id: MediaId) -> DomainResult<Option<ScanState>> {
        let id_i64 = media_id_i64(id)?;
        let row = sqlx::query_as::<_, (Option<i64>, Option<i64>, Option<i64>, Option<i64>, Option<i64>, bool, bool)>(
            "SELECT last_scanned, file_mtime, file_size_seen, last_seen_scan_id, probe_schema_version, \
             COALESCE(alternate_sources_json IS NOT NULL AND alternate_sources_json <> '[]', FALSE), \
             (extra_type IS NOT NULL) \
             FROM media_items WHERE id = $1",
        )
        .bind(id_i64)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(
            |(
                last_scanned,
                file_mtime,
                file_size,
                last_seen,
                schema_version,
                has_editions,
                is_extra,
            )| {
                ScanState {
                    last_scanned: last_scanned.unwrap_or(0),
                    file_mtime: file_mtime.unwrap_or(0),
                    file_size: file_size.and_then(|v| u64::try_from(v).ok()).unwrap_or(0),
                    last_seen_scan_id: last_seen.unwrap_or(0),
                    probe_schema_version: schema_version.unwrap_or(0),
                    has_editions,
                    is_extra,
                }
            },
        ))
    }

    #[tracing::instrument(skip(self), fields(media.id = %id))]
    async fn alternate_sources(
        &self,
        id: MediaId,
    ) -> DomainResult<Vec<pharos_core::AlternateMediaSource>> {
        let id_i64 = media_id_i64(id)?;
        let row = sqlx::query_as::<_, (Option<String>,)>(
            "SELECT alternate_sources_json FROM media_items WHERE id = $1",
        )
        .bind(id_i64)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(crate::alternate_source_json::decode(
            row.and_then(|(json,)| json).as_deref(),
        ))
    }

    /// Spec 024 — one `UPDATE` of the analysis columns; `put` never writes
    /// them (see the trait docs and V385).
    #[tracing::instrument(skip(self, analysis), fields(media.id = %id))]
    async fn put_audio_analysis(
        &self,
        id: MediaId,
        analysis: pharos_core::AudioAnalysis,
        signature: (i64, u64),
    ) -> DomainResult<()> {
        let id_i64 = media_id_i64(id)?;
        let size_i64 = i64::try_from(signature.1)
            .map_err(|e| DomainError::Backend(format!("size overflow: {e}")))?;
        sqlx::query(
            "UPDATE media_items SET bpm_mille = $1, tempo_source = $2, energy_mille = $3, \
             audio_analysis_version = $4, audio_analysis_mtime = $5, audio_analysis_size = $6 \
             WHERE id = $7",
        )
        .bind(analysis.bpm_mille.map(i64::from))
        .bind(analysis.tempo_source.map(pharos_core::TempoSource::label))
        .bind(analysis.energy_mille.map(i64::from))
        .bind(i64::from(analysis.version))
        .bind(signature.0)
        .bind(size_i64)
        .bind(id_i64)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    /// One `UPDATE` of the picture check columns; `put` never writes them.
    #[tracing::instrument(skip(self, check), fields(media.id = %id))]
    async fn put_picture_check(
        &self,
        id: MediaId,
        check: pharos_core::PictureCheck,
        signature: (i64, u64),
    ) -> DomainResult<()> {
        let id_i64 = media_id_i64(id)?;
        let size_i64 = i64::try_from(signature.1)
            .map_err(|e| DomainError::Backend(format!("size overflow: {e}")))?;
        sqlx::query(
            "UPDATE media_items SET picture_check_version = $1, picture_x = $2, picture_y = $3, \
             picture_w = $4, picture_h = $5, picture_check_mtime = $6, picture_check_size = $7 \
             WHERE id = $8",
        )
        .bind(i64::from(check.version))
        .bind(check.area.map(|a| i64::from(a.x)))
        .bind(check.area.map(|a| i64::from(a.y)))
        .bind(check.area.map(|a| i64::from(a.width)))
        .bind(check.area.map(|a| i64::from(a.height)))
        .bind(signature.0)
        .bind(size_i64)
        .bind(id_i64)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    async fn begin_scan(&self, root: &std::path::Path) -> DomainResult<i64> {
        let root_str = root.to_str();
        let now = now_unix_secs();
        let row = sqlx::query_as::<_, (i64,)>(
            "INSERT INTO scan_runs (root, started_at) VALUES ($1, $2) RETURNING id",
        )
        .bind(root_str)
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.0)
    }

    #[tracing::instrument(skip(self), fields(media.id = %id, scan.id = scan_id))]
    async fn mark_seen(
        &self,
        id: MediaId,
        scan_id: i64,
        mtime: i64,
        size: u64,
    ) -> DomainResult<()> {
        let id_i64 = media_id_i64(id)?;
        let size_i64 =
            i64::try_from(size).map_err(|e| DomainError::Backend(format!("size overflow: {e}")))?;
        let now = now_unix_secs();
        // Stamp the schema version of the pipeline that produced this row —
        // book parser for books, prober for everything else (see the sqlite
        // mark_seen for why it is chosen in SQL).
        sqlx::query(
            "UPDATE media_items SET file_mtime = $1, file_size_seen = $2, \
             last_scanned = $3, last_seen_scan_id = $4, \
             probe_schema_version = CASE WHEN kind = 'book' THEN $5 ELSE $6 END \
             WHERE id = $7",
        )
        .bind(mtime)
        .bind(size_i64)
        .bind(now)
        .bind(scan_id)
        .bind(pharos_core::BOOK_SCHEMA_VERSION)
        .bind(pharos_core::PROBE_SCHEMA_VERSION)
        .bind(id_i64)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    /// T117 — the scan's bulk write path, as ONE statement.
    ///
    /// The default trait implementation loops `mark_seen`, and each of those is
    /// an autocommit `UPDATE`: a 13k-file scan was 13k transactions and 13k WAL
    /// flushes. Postgres shares `dm-0` with the segment cache on this
    /// deployment, so that write amplification is paid by PLAYBACK — measured
    /// 2026-08-16, a `hit_path=fast` read of an already-present segment took
    /// 23712 ms while the device sat at 97% `io_time`, and
    /// `pharos_segment_cache_read_seconds` ran p50 0 s / p90 4.29 s over 6906
    /// reads. The sqlite store has batched this since it was written; postgres
    /// silently inherited the slow default.
    ///
    /// `UNNEST` rather than a loop inside a transaction: one round trip, one
    /// plan, one commit. The arrays are positional, so all three must be the
    /// same length — they are built from one iteration of `items` below.
    ///
    /// V10/B98 note: `sweep_unseen` deletes on `last_seen_scan_id`, so a mark
    /// that is not committed reads as UNSEEN. This is safe because the sweep
    /// runs only after the walk completes, and the scanner flushes its final
    /// batch before then; a crash mid-scan skips the sweep entirely rather than
    /// sweeping against a partial set. The batch size therefore bounds only how
    /// much work a crash discards, never how much it can wrongly delete.
    async fn mark_for_reprobe(&self, id: MediaId, scan_id: i64) -> DomainResult<bool> {
        let id =
            i64::try_from(id).map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        // Version 0 is older than any pipeline's, so the next pass reads the
        // file again even with its signature unchanged (V1607).
        let done = sqlx::query(
            "UPDATE media_items SET last_seen_scan_id = $1, probe_schema_version = 0 WHERE id = $2",
        )
        .bind(scan_id)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(done.rows_affected() > 0)
    }

    async fn keep_seen(&self, id: MediaId, scan_id: i64) -> DomainResult<bool> {
        let id =
            i64::try_from(id).map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        let done = sqlx::query("UPDATE media_items SET last_seen_scan_id = $1 WHERE id = $2")
            .bind(scan_id)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(done.rows_affected() > 0)
    }

    #[tracing::instrument(skip(self, items), fields(scan.id = scan_id, rows = items.len()))]
    async fn mark_seen_batch(
        &self,
        items: &[(MediaId, i64, u64)],
        scan_id: i64,
    ) -> DomainResult<()> {
        if items.is_empty() {
            return Ok(());
        }
        let mut ids = Vec::with_capacity(items.len());
        let mut mtimes = Vec::with_capacity(items.len());
        let mut sizes = Vec::with_capacity(items.len());
        for &(id, mtime, size) in items {
            ids.push(media_id_i64(id)?);
            mtimes.push(mtime);
            sizes.push(
                i64::try_from(size)
                    .map_err(|e| DomainError::Backend(format!("size overflow: {e}")))?,
            );
        }
        let now = now_unix_secs();
        sqlx::query(
            "UPDATE media_items AS m SET \
               file_mtime = v.mtime, \
               file_size_seen = v.size, \
               last_scanned = $1, \
               last_seen_scan_id = $2, \
               probe_schema_version = CASE WHEN m.kind = 'book' THEN $3 ELSE $4 END \
             FROM UNNEST($5::bigint[], $6::bigint[], $7::bigint[]) \
               AS v(id, mtime, size) \
             WHERE m.id = v.id",
        )
        .bind(now)
        .bind(scan_id)
        .bind(pharos_core::BOOK_SCHEMA_VERSION)
        .bind(pharos_core::PROBE_SCHEMA_VERSION)
        .bind(&ids)
        .bind(&mtimes)
        .bind(&sizes)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(scan.id = scan_id))]
    async fn sweep_unseen(&self, scan_id: i64, root_prefix: &str) -> DomainResult<Vec<MediaId>> {
        // Root-scoped, single atomic DELETE (V10). Path-separator boundary so a
        // sibling root sharing a string prefix is never swept; wildcards escaped.
        let like = crate::root_like_pattern(root_prefix);
        // B98 — blast-radius guard. Count the candidates (and the root total)
        // before deleting; if a partial mount listing makes the sweep look
        // catastrophic, skip it rather than wipe the library.
        let (unseen, total) = self.sweep_counts(scan_id, &like).await?;
        if crate::sweep_exceeds_guard(unseen, total) {
            tracing::warn!(
                scan_id,
                unseen,
                total,
                root_prefix,
                "sweep ABORTED (B98 guard): would delete {unseen}/{total} rows under this root \
                 (> {:.0}% cap) — a mount likely under-reported the tree; skipping to protect the \
                 library. A later complete scan reconciles genuine deletions.",
                crate::SWEEP_MAX_DELETE_FRACTION * 100.0,
            );
            return Ok(Vec::new());
        }
        let rows = sqlx::query_as::<_, (i64,)>(
            "DELETE FROM media_items \
             WHERE (last_seen_scan_id IS NULL OR last_seen_scan_id != $1) \
               AND path LIKE $2 ESCAPE '\\' \
             RETURNING id",
        )
        .bind(scan_id)
        .bind(like)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        if !rows.is_empty() {
            // ADR-0062 rows of the swept items: reads skip them already, so
            // a failure here only leaves dead rows and must not fail the
            // sweep that has already deleted the items.
            if let Err(e) = sqlx::query(crate::translations::DELETE_ORPHAN_ITEM_ROWS)
                .execute(&self.pool)
                .await
            {
                tracing::warn!(error = %e, scan_id, "could not clear swept items' translation rows");
            }
        }
        rows.into_iter()
            .map(|(id,)| {
                u64::try_from(id).map_err(|e| DomainError::Backend(format!("id negative: {e}")))
            })
            .collect()
    }

    async fn sweep_would_abort(&self, scan_id: i64, root_prefix: &str) -> DomainResult<bool> {
        let (unseen, total) = self
            .sweep_counts(scan_id, &crate::root_like_pattern(root_prefix))
            .await?;
        Ok(crate::sweep_exceeds_guard(unseen, total))
    }

    #[tracing::instrument(skip(self), fields(scan.id = scan_id))]
    async fn finish_scan(
        &self,
        scan_id: i64,
        items_seen: i64,
        items_swept: i64,
    ) -> DomainResult<()> {
        let now = now_unix_secs();
        sqlx::query(
            "UPDATE scan_runs SET finished_at = $1, items_seen = $2, items_swept = $3 \
             WHERE id = $4",
        )
        .bind(now)
        .bind(items_seen)
        .bind(items_swept)
        .bind(scan_id)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self, fp))]
    async fn find_by_fp(&self, fp: Fingerprint) -> DomainResult<Option<MediaItem>> {
        // Raw 8 bytes bound as BYTEA; first match by ascending id.
        let sql = format!(
            "SELECT {MEDIA_COLUMNS} FROM media_items \
             WHERE fingerprint = $1 ORDER BY id LIMIT 1"
        );
        let row = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql))
            .bind(fp.as_slice())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        row.map(MediaRow::into_domain).transpose()
    }

    #[tracing::instrument(skip(self, fp), fields(media.id = %id))]
    async fn set_fingerprint(&self, id: MediaId, fp: Fingerprint) -> DomainResult<()> {
        let id_i64 = media_id_i64(id)?;
        sqlx::query("UPDATE media_items SET fingerprint = $1 WHERE id = $2")
            .bind(fp.as_slice())
            .bind(id_i64)
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn mark_extra(
        &self,
        id: MediaId,
        was: &pharos_core::ListedRow,
        title: &str,
        extra: &pharos_core::ExtraOf,
    ) -> DomainResult<bool> {
        let (path, was_kind, was_extra) = (&was.path, was.kind, was.extra.as_ref());
        if was_extra == Some(extra)
            || !matches!(
                was_kind,
                pharos_core::MediaKind::Movie | pharos_core::MediaKind::Episode
            )
        {
            return Ok(false);
        }
        let id_i64 = media_id_i64(id)?;
        // Only the columns that make the row an extra; a locked title stays.
        // The guard is the row as the caller read it (path, kind,
        // classification, title and, when read, its scan stamp), so any
        // newer write wins, a scan that confirmed the row since included, and
        // a repeat is a no-op (V1607).
        let done = sqlx::query(
            "UPDATE media_items SET kind = $1, \
             series_name = NULL, season_number = NULL, episode_number = NULL, \
             series_folder = NULL, series_year = NULL, series_key = NULL, \
             title = CASE WHEN (locked_fields & 1) <> 0 THEN title ELSE $2 END, \
             title_fold = CASE WHEN (locked_fields & 1) <> 0 THEN title_fold ELSE $3 END, \
             sort_name = CASE WHEN (locked_fields & 3) <> 0 THEN sort_name ELSE $4 END, \
             extra_type = $5, extra_owner = $6, extra_owner_stem = $7 \
             WHERE id = $8 AND path = $9 AND kind = $10 \
             AND extra_type IS NOT DISTINCT FROM $11 AND extra_owner IS NOT DISTINCT FROM $12 \
             AND extra_owner_stem IS NOT DISTINCT FROM $13 AND title = $14 \
             AND ($15 = FALSE OR (COALESCE(last_seen_scan_id, 0) = $16 \
             AND COALESCE(last_scanned, 0) = $17 AND probe_schema_version = $18))",
        )
        .bind(pharos_core::MediaKind::Movie.as_str())
        .bind(title)
        .bind(title.to_lowercase())
        .bind(pharos_core::sort_name(title))
        .bind(extra.kind.as_str())
        .bind(&extra.owner_folder)
        .bind(extra.owner_stem.as_deref())
        .bind(id_i64)
        .bind(path.to_string_lossy().as_ref())
        .bind(was_kind.as_str())
        .bind(was_extra.map(|x| x.kind.as_str()))
        .bind(was_extra.map(|x| x.owner_folder.as_str()))
        .bind(was_extra.and_then(|x| x.owner_stem.as_deref()))
        .bind(&was.title)
        .bind(was.seen.is_some())
        .bind(was.seen.map_or(0, |s| s.last_seen_scan_id))
        .bind(was.seen.map_or(0, |s| s.last_scanned))
        .bind(was.seen.map_or(0, |s| s.probe_schema_version))
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(done.rows_affected() > 0)
    }

    async fn rebind_path_if_extra_is(
        &self,
        id: MediaId,
        new_path: &std::path::Path,
        was: Option<&pharos_core::ExtraOf>,
    ) -> DomainResult<bool> {
        let id =
            i64::try_from(id).map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        let done = sqlx::query(
            "UPDATE media_items SET path = $1 WHERE id = $2 \
             AND extra_type IS NOT DISTINCT FROM $3 AND extra_owner IS NOT DISTINCT FROM $4 \
             AND extra_owner_stem IS NOT DISTINCT FROM $5",
        )
        .bind(new_path.to_string_lossy().as_ref())
        .bind(id)
        .bind(was.map(|x| x.kind.as_str()))
        .bind(was.map(|x| x.owner_folder.as_str()))
        .bind(was.and_then(|x| x.owner_stem.as_deref()))
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        if done.rows_affected() > 0 {
            return Ok(true);
        }
        // No row at all is no conflict (the rebind is a no-op then too).
        let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM media_items WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(exists.is_none())
    }

    #[tracing::instrument(skip(self), fields(media.id = %id, media.path = %new_path.display()))]
    async fn rebind_path_for_reprobe(
        &self,
        id: MediaId,
        new_path: &std::path::Path,
        scan_id: i64,
    ) -> DomainResult<()> {
        let id =
            i64::try_from(id).map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        sqlx::query(
            "UPDATE media_items SET path = $1, last_seen_scan_id = $2, probe_schema_version = 0 \
             WHERE id = $3",
        )
        .bind(new_path.to_string_lossy().as_ref())
        .bind(scan_id)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(media.id = %id, media.path = %new_path.display()))]
    async fn rebind_path(&self, id: MediaId, new_path: &std::path::Path) -> DomainResult<()> {
        let id_i64 = media_id_i64(id)?;
        // UPDATE-only: keeps the id (and every user_data FK) intact, just
        // repoints the path of a moved/renamed file. Zero rows when absent.
        sqlx::query("UPDATE media_items SET path = $1 WHERE id = $2")
            .bind(new_path.to_string_lossy().as_ref())
            .bind(id_i64)
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(media.from = %from, media.into = %into, resume = ?resume))]
    async fn merge_user_data(
        &self,
        from: MediaId,
        into: MediaId,
        resume: pharos_core::FoldResume,
    ) -> DomainResult<()> {
        let (from, into) = (media_id_i64(from)?, media_id_i64(into)?);
        let mut conn = self.pool.acquire().await.map_err(map_backend)?;
        merge_user_state(&mut conn, from, into, resume).await
    }

    async fn annotations_left_out(&self, from: MediaId, into: &[MediaId]) -> DomainResult<u64> {
        let from = fold_id(from)?;
        // Counted as the retire counts: after the note refresh, which is then
        // rolled back.
        let mut tx = self.pool.begin().await.map_err(map_backend)?;
        let mut left_out = 0;
        for &into in into {
            let into = fold_id(into)?;
            refresh_copied_notes(&mut tx, from, into).await?;
            left_out += fold_left_out(&mut tx, from, into).await?;
        }
        tx.rollback().await.map_err(map_backend)?;
        Ok(left_out)
    }

    async fn retire_folded_copy(
        &self,
        from: MediaId,
        into: &[(MediaId, pharos_core::FoldResume)],
    ) -> DomainResult<pharos_core::RetiredCopy> {
        let merges = into
            .iter()
            .map(|&(i, r)| Ok((fold_id(i)?, r)))
            .collect::<DomainResult<Vec<(i64, pharos_core::FoldResume)>>>()?;
        let into_ids: Vec<MediaId> = into
            .iter()
            .filter(|(_, r)| *r == pharos_core::FoldResume::Carry)
            .map(|(i, _)| *i)
            .collect();
        let from = fold_id(from)?;
        let into = into_ids
            .iter()
            .map(|&i| fold_id(i))
            .collect::<DomainResult<Vec<i64>>>()?;
        let mut tx = self.pool.begin().await.map_err(map_backend)?;
        // The copy's row, locked for update, holds off every add on it (an
        // add's foreign-key check takes a share lock on the row) until this
        // commits, when the add finds no item. Its annotations, locked too,
        // hold off edits and deletes. So the set of users and marks read next
        // is the set carried, and nothing lands on the copy before it goes.
        let held: Option<i64> =
            sqlx::query_scalar("SELECT id FROM media_items WHERE id = $1 FOR UPDATE")
                .bind(from)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_backend)?;
        if held.is_none() {
            tx.rollback().await.map_err(map_backend)?;
            return Ok(pharos_core::RetiredCopy::Retired);
        }
        sqlx::query("SELECT id FROM annotations WHERE item_id = $1 FOR UPDATE")
            .bind(from)
            .execute(&mut *tx)
            .await
            .map_err(map_backend)?;
        // Each destination user's add lock, in one sorted order so two folds
        // cannot deadlock: a fold and an add count and insert as one step.
        let users: Vec<Vec<u8>> =
            sqlx::query_scalar("SELECT DISTINCT user_id FROM annotations WHERE item_id = $1")
                .bind(from)
                .fetch_all(&mut *tx)
                .await
                .map_err(map_backend)?;
        let mut locks: Vec<i32> = users
            .iter()
            .filter_map(|b| uuid::Uuid::from_slice(b).ok())
            .flat_map(|u| {
                into_ids
                    .iter()
                    .map(move |&i| crate::annotation_postgres::add_lock_objid(UserId(u), i))
            })
            .collect();
        locks.sort_unstable();
        locks.dedup();
        for objid in locks {
            sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
                .bind(crate::annotation_postgres::ADD_LOCK_CLASS)
                .bind(objid)
                .execute(&mut *tx)
                .await
                .map_err(map_backend)?;
        }
        // The room is counted in the carry, after the note refresh: a count
        // taken before it could refuse a copy that fits, or pass one that
        // does not.
        for &(to, resume) in &merges {
            merge_user_state(&mut tx, from, to, resume).await?;
        }
        for &to in &into {
            let left_out = carry_annotations(&mut tx, from, to).await?;
            if left_out > 0 {
                tx.rollback().await.map_err(map_backend)?;
                return Ok(crate::kept_over_cap(from, &into, left_out));
            }
        }
        sqlx::query("DELETE FROM media_items WHERE id = $1")
            .bind(from)
            .execute(&mut *tx)
            .await
            .map_err(map_backend)?;
        // Only the copy's own rows, and in the same transaction: an item
        // indexed again under the same id after the commit keeps its rows.
        // The sweep keeps the table-wide orphan cleanup, which a retire per
        // copy would repeat for every copy.
        sqlx::query(crate::translations::DELETE_ITEM_ROWS)
            .bind(from.to_string())
            .execute(&mut *tx)
            .await
            .map_err(map_backend)?;
        tx.commit().await.map_err(map_backend)?;
        Ok(pharos_core::RetiredCopy::Retired)
    }

    #[tracing::instrument(skip(self, locator), fields(media.id = %item_id, artwork.role = %role))]
    async fn set_artwork(
        &self,
        item_id: MediaId,
        role: &str,
        source: &str,
        locator: &str,
    ) -> DomainResult<()> {
        let id_i64 = media_id_i64(item_id)?;
        // One row per (item, role): a re-scan that discovers the same/winning
        // sidecar overwrites the locator + source rather than duplicating.
        sqlx::query(
            "INSERT INTO artwork (item_id, role, source, locator) VALUES ($1, $2, $3, $4) \
             ON CONFLICT(item_id, role) DO UPDATE SET source = excluded.source, \
                locator = excluded.locator",
        )
        .bind(id_i64)
        .bind(role)
        .bind(source)
        .bind(locator)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        // Keep the denormalized `has_primary_art` flag (read back into the
        // MediaItem, consulted by `image_tags_for`) in lock-step with the
        // artwork table — its only writer. A Primary write sets the flag to
        // whether the winning source is one the image route can actually serve
        // as an on-disk file — a local sidecar OR a downloaded `tmdb`/`tvdb`
        // cache entry (Task 8); a `url` Primary (not yet downloaded) is not
        // item-servable, so it clears the flag. Non-Primary roles never touch
        // it.
        if role.eq_ignore_ascii_case("Primary") {
            let servable = pharos_core::artwork_source_advertises_primary(source);
            sqlx::query("UPDATE media_items SET has_primary_art = $1 WHERE id = $2")
                .bind(servable)
                .bind(id_i64)
                .execute(&self.pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
        }
        Ok(())
    }

    async fn bump_art_version(&self, item_id: MediaId) -> DomainResult<()> {
        let id_i64 = i64::try_from(item_id)
            .map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        sqlx::query("UPDATE media_items SET art_version = art_version + 1 WHERE id = $1")
            .bind(id_i64)
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(media.id = %item_id))]
    async fn artwork_for(&self, item_id: MediaId) -> DomainResult<Vec<(String, String, String)>> {
        let id_i64 = media_id_i64(item_id)?;
        let rows = sqlx::query_as::<_, (String, String, String)>(
            "SELECT role, source, locator FROM artwork WHERE item_id = $1 ORDER BY role",
        )
        .bind(id_i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows)
    }

    #[tracing::instrument(skip(self, provider, external_id, source), fields(media.id = %item_id))]
    async fn set_item_match(
        &self,
        item_id: MediaId,
        provider: &str,
        external_id: &str,
        source: &str,
        confidence: Option<f32>,
        refreshed_at: i64,
    ) -> DomainResult<()> {
        let id_i64 = media_id_i64(item_id)?;
        sqlx::query(
            "UPDATE media_items SET match_provider = $1, match_external_id = $2, \
             match_source = $3, match_confidence = $4, metadata_refreshed_at = $5 WHERE id = $6",
        )
        .bind(provider)
        .bind(external_id)
        .bind(source)
        .bind(confidence)
        .bind(refreshed_at)
        .bind(id_i64)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    async fn items_needing_match(
        &self,
        limit: i64,
        ttl_cutoff: i64,
    ) -> DomainResult<Vec<MediaItem>> {
        let sql = format!(
            "SELECT {MEDIA_COLUMNS} FROM media_items \
             WHERE extra_type IS NULL \
               AND (match_source IS NULL OR match_source IN ('search','none','nfo_id')) \
               AND (metadata_refreshed_at IS NULL OR metadata_refreshed_at < $1) \
               AND (kind = 'movie' \
                    OR (kind = 'episode' AND EXISTS (SELECT 1 FROM series_metadata sm \
                        WHERE sm.series_key = COALESCE(media_items.series_key, \
                            media_items.series_folder, media_items.series_name) \
                          AND sm.match_source IS NOT NULL))) \
             ORDER BY id ASC LIMIT $2"
        );
        let rows = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql))
            .bind(ttl_cutoff)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        rows.into_iter().map(MediaRow::into_domain).collect()
    }

    async fn audio_items_needing_art(
        &self,
        limit: i64,
        ttl_cutoff: i64,
        current_miss_marker: &str,
    ) -> DomainResult<Vec<MediaItem>> {
        let sql = format!(
            "SELECT {MEDIA_COLUMNS} FROM media_items \
             WHERE kind = 'audio' \
               AND has_primary_art = FALSE \
               AND (match_source IS NULL OR match_source IN ('search','none')) \
               AND (metadata_refreshed_at IS NULL OR metadata_refreshed_at < $1 \
                    OR (match_source = 'none' \
                        AND (match_external_id IS NULL OR match_external_id <> $2))) \
             ORDER BY id ASC LIMIT $3"
        );
        let rows = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql))
            .bind(ttl_cutoff)
            .bind(current_miss_marker)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        rows.into_iter().map(MediaRow::into_domain).collect()
    }

    async fn clear_provider_artwork(&self, provider: &str) -> DomainResult<u64> {
        // Reset the items FIRST: once the artwork rows are gone there is no
        // way to find which items had them.
        let affected = sqlx::query(
            "UPDATE media_items SET has_primary_art = FALSE, match_source = NULL, \
                match_external_id = NULL, metadata_refreshed_at = NULL \
             WHERE id IN (SELECT item_id FROM artwork WHERE source = $1)",
        )
        .bind(provider)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?
        .rows_affected();
        sqlx::query("DELETE FROM artwork WHERE source = $1")
            .bind(provider)
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(affected)
    }

    async fn servable_artwork_page(
        &self,
        after: Option<(MediaId, String)>,
        limit: i64,
    ) -> DomainResult<Vec<pharos_core::ArtworkRow>> {
        // LOWER() matches artwork_source_is_item_servable's case-insensitive test.
        let rows = match after {
            None => {
                sqlx::query_as::<_, (i64, String, String, String)>(
                    "SELECT item_id, role, source, locator FROM artwork \
                     WHERE LOWER(source) IN ('local','tmdb','tvdb','musicbrainz') \
                     ORDER BY item_id, role LIMIT $1",
                )
                .bind(limit)
                .fetch_all(&self.pool)
                .await
            }
            Some((after_id, after_role)) => {
                let after_i64 = media_id_i64(after_id)?;
                sqlx::query_as::<_, (i64, String, String, String)>(
                    "SELECT item_id, role, source, locator FROM artwork \
                     WHERE LOWER(source) IN ('local','tmdb','tvdb','musicbrainz') \
                       AND (item_id, role) > ($1, $2) \
                     ORDER BY item_id, role LIMIT $3",
                )
                .bind(after_i64)
                .bind(after_role)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
            }
        }
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        rows.into_iter()
            .map(|(item_id, role, source, locator)| {
                Ok(pharos_core::ArtworkRow {
                    item_id: u64::try_from(item_id)
                        .map_err(|e| DomainError::Backend(format!("id negative: {e}")))?,
                    role,
                    source,
                    locator,
                })
            })
            .collect()
    }

    #[tracing::instrument(skip(self), fields(media.id = %item_id, artwork.role = %role))]
    async fn remove_dead_artwork(
        &self,
        item_id: MediaId,
        role: &str,
        readmit: bool,
    ) -> DomainResult<()> {
        let id_i64 = media_id_i64(item_id)?;
        // One transaction: the artwork row, the Primary flag, the art version
        // and the re-admission either all land or none do.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        sqlx::query("DELETE FROM artwork WHERE item_id = $1 AND role = $2")
            .bind(id_i64)
            .bind(role)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        if role.eq_ignore_ascii_case("Primary") {
            sqlx::query("UPDATE media_items SET has_primary_art = FALSE WHERE id = $1")
                .bind(id_i64)
                .execute(&mut *tx)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
        }
        sqlx::query("UPDATE media_items SET art_version = art_version + 1 WHERE id = $1")
            .bind(id_i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        if readmit {
            // A manual match is the user's explicit pick: never re-admit it.
            sqlx::query(
                "UPDATE media_items SET metadata_refreshed_at = NULL WHERE id = $1 \
                   AND (match_source IS NULL OR match_source <> 'manual')",
            )
            .bind(id_i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(media.id = %item_id))]
    async fn item_entity_counts(&self, item_id: MediaId) -> DomainResult<EntityCounts> {
        let id_i64 = media_id_i64(item_id)?;
        let (genres,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM item_genres WHERE item_id = $1")
                .bind(id_i64)
                .fetch_one(&self.pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
        let (people,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM item_people WHERE item_id = $1")
                .bind(id_i64)
                .fetch_one(&self.pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
        let (studios,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM item_studios WHERE item_id = $1")
                .bind(id_i64)
                .fetch_one(&self.pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(EntityCounts {
            genres: genres.max(0) as u32,
            people: people.max(0) as u32,
            studios: studios.max(0) as u32,
        })
    }
}

impl pharos_core::MediaSegmentStore for PostgresStore {
    async fn set_media_segments(
        &self,
        item_id: MediaId,
        segments: &[pharos_core::DetectedSegment],
        schema_version: i64,
    ) -> DomainResult<()> {
        let id = i64::try_from(item_id)
            .map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        sqlx::query("DELETE FROM media_segments WHERE item_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        for seg in segments {
            sqlx::query(
                "INSERT INTO media_segments (item_id, kind, start_ms, end_ms, detector, \
                    confidence, schema_version) VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(id)
            .bind(seg.kind.as_str())
            .bind(seg.start_ms as i64)
            .bind(seg.end_ms as i64)
            .bind(&seg.detector)
            .bind(seg.confidence as f64)
            .bind(schema_version)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn media_segments_for(
        &self,
        item_id: MediaId,
    ) -> DomainResult<Vec<pharos_core::DetectedSegment>> {
        let id = i64::try_from(item_id)
            .map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        let rows = sqlx::query_as::<_, (String, i64, i64, String, f64)>(
            "SELECT kind, start_ms, end_ms, detector, confidence FROM media_segments \
             WHERE item_id = $1 ORDER BY start_ms",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .filter_map(|(k, s, e, det, c)| {
                pharos_core::MediaSegmentKind::from_str(&k).map(|kind| {
                    pharos_core::DetectedSegment {
                        kind,
                        start_ms: s.max(0) as u64,
                        end_ms: e.max(0) as u64,
                        detector: det,
                        confidence: c as f32,
                    }
                })
            })
            .collect())
    }

    async fn set_episode_fingerprint(
        &self,
        item_id: MediaId,
        kind: pharos_core::FingerprintKind,
        points: &[u32],
        schema_version: i64,
    ) -> DomainResult<()> {
        let id = i64::try_from(item_id)
            .map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        let bytes: Vec<u8> = points.iter().flat_map(|p| p.to_le_bytes()).collect();
        sqlx::query(
            "INSERT INTO episode_fingerprints (item_id, kind, points, schema_version) \
             VALUES ($1, $2, $3, $4) ON CONFLICT (item_id, kind) DO UPDATE SET \
                points = EXCLUDED.points, schema_version = EXCLUDED.schema_version",
        )
        .bind(id)
        .bind(kind.as_str())
        .bind(bytes)
        .bind(schema_version)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn episode_fingerprint_for(
        &self,
        item_id: MediaId,
        kind: pharos_core::FingerprintKind,
        schema_version: i64,
    ) -> DomainResult<Option<Vec<u32>>> {
        let id = i64::try_from(item_id)
            .map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        let row = sqlx::query_as::<_, (Vec<u8>,)>(
            "SELECT points FROM episode_fingerprints WHERE item_id = $1 AND kind = $2 \
             AND schema_version = $3",
        )
        .bind(id)
        .bind(kind.as_str())
        .bind(schema_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(|(bytes,)| {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect()
        }))
    }

    async fn set_segment_scan(&self, item_id: MediaId, schema_version: i64) -> DomainResult<()> {
        let id = i64::try_from(item_id)
            .map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        sqlx::query(
            "INSERT INTO media_segment_scans (item_id, schema_version) VALUES ($1, $2) \
             ON CONFLICT (item_id) DO UPDATE SET schema_version = EXCLUDED.schema_version",
        )
        .bind(id)
        .bind(schema_version)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn segment_scan_version(&self, item_id: MediaId) -> DomainResult<Option<i64>> {
        let id = i64::try_from(item_id)
            .map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        let row = sqlx::query_as::<_, (i64,)>(
            "SELECT schema_version FROM media_segment_scans WHERE item_id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(|(v,)| v))
    }

    async fn snapshot_media_segments(&self, label: &str) -> DomainResult<u64> {
        let existing = sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM media_segments_snapshot WHERE label = $1",
        )
        .bind(label)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        if existing.0 > 0 {
            return Ok(0);
        }
        let res = sqlx::query(
            "INSERT INTO media_segments_snapshot \
             (label, item_id, kind, start_ms, end_ms, detector, confidence, schema_version) \
             SELECT $1, item_id, kind, start_ms, end_ms, detector, confidence, schema_version \
             FROM media_segments",
        )
        .bind(label)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(res.rows_affected())
    }
}

impl GenreStore for PostgresStore {
    #[tracing::instrument(skip(self))]
    async fn upsert_genre(&self, name: &str) -> DomainResult<i64> {
        let wire_id = pharos_core::genre_wire_id(name);
        sqlx::query(
            "INSERT INTO genres (name, wire_id) VALUES ($1, $2) ON CONFLICT(name) DO NOTHING",
        )
        .bind(name)
        .bind(&wire_id)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        // genres.id is INTEGER (i32) on postgres; widen to i64 for the
        // core signature (the join column item_id is BIGINT).
        let (id,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM genres WHERE name = $1")
            .bind(name)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(id as i64)
    }

    #[tracing::instrument(skip(self, names), fields(media.id = %item))]
    async fn link_item_genres(&self, item: MediaId, names: &[String]) -> DomainResult<()> {
        self.write_item_genres(item, names, true).await
    }

    #[tracing::instrument(skip(self))]
    async fn genres_with_counts(&self) -> DomainResult<Vec<GenreCount>> {
        let rows = sqlx::query_as::<_, (i32, String, String, i64)>(
            "SELECT g.id, g.name, g.wire_id, COUNT(ig.item_id) \
             FROM genres g LEFT JOIN item_genres ig ON ig.genre_id = g.id AND NOT EXISTS (SELECT 1 FROM media_items x WHERE x.id = ig.item_id AND x.extra_type IS NOT NULL) \
             GROUP BY g.id, g.name, g.wire_id ORDER BY g.name",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(id, name, wire_id, count)| GenreCount {
                genre: Genre {
                    id: id as i64,
                    name,
                    wire_id,
                },
                item_count: count.max(0) as u32,
            })
            .collect())
    }

    #[tracing::instrument(skip(self))]
    async fn item_ids_for_genre(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        let rows = sqlx::query_as::<_, (i64,)>(
            "SELECT ig.item_id FROM item_genres ig \
             JOIN genres g ON g.id = ig.genre_id \
             WHERE g.wire_id = $1 AND NOT EXISTS (SELECT 1 FROM media_items x WHERE x.id = ig.item_id AND x.extra_type IS NOT NULL) ORDER BY ig.item_id",
        )
        .bind(wire_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows.into_iter().map(|(id,)| id as MediaId).collect())
    }

    #[tracing::instrument(skip(self), fields(media.id = %item))]
    async fn item_genre_names(&self, item: MediaId) -> DomainResult<Vec<String>> {
        let rows = sqlx::query_as::<_, (String,)>(
            "SELECT g.name FROM item_genres ig JOIN genres g ON g.id = ig.genre_id \
             WHERE ig.item_id = $1 ORDER BY g.name",
        )
        .bind(media_id_i64(item)?)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows.into_iter().map(|(n,)| n).collect())
    }

    #[tracing::instrument(skip(self))]
    async fn backfill_genres(&self) -> DomainResult<u64> {
        let rows = sqlx::query_as::<_, (i64, Option<String>)>(
            "SELECT id, genre FROM media_items WHERE genre IS NOT NULL AND genre <> ''",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        for (id, genre) in rows {
            let Some(raw) = genre else { continue };
            let names = pharos_core::split_genre_field(&raw);
            if names.is_empty() {
                continue;
            }
            let mid = id as MediaId;
            self.link_item_genres(mid, &names).await?;
        }
        let (total,) = sqlx::query_as::<_, (i64,)>("SELECT COUNT(*) FROM item_genres")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(total.max(0) as u64)
    }
}

impl PersonStore for PostgresStore {
    #[tracing::instrument(skip(self))]
    async fn upsert_person(
        &self,
        name: &str,
        sort_name: Option<&str>,
        provider_ids: Option<&str>,
        thumb_url: Option<&str>,
    ) -> DomainResult<i64> {
        let wire_id = pharos_core::person_wire_id(name);
        sqlx::query(
            "INSERT INTO people (name, sort_name, wire_id, provider_ids, thumb_url) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT(name) DO UPDATE SET \
                 sort_name    = COALESCE(excluded.sort_name, people.sort_name), \
                 provider_ids = COALESCE(excluded.provider_ids, people.provider_ids), \
                 thumb_url    = COALESCE(excluded.thumb_url, people.thumb_url)",
        )
        .bind(name)
        .bind(sort_name)
        .bind(&wire_id)
        .bind(provider_ids)
        .bind(thumb_url)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        // people.id is INTEGER (i32) on postgres; widen to i64 for the
        // core signature (the join column item_id is BIGINT).
        let (id,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM people WHERE name = $1")
            .bind(name)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(id as i64)
    }

    #[tracing::instrument(skip(self, people), fields(media.id = %item))]
    async fn link_item_people(&self, item: MediaId, people: &[PersonRef]) -> DomainResult<()> {
        let item_i64 = media_id_i64(item)?;
        let mut wanted: Vec<&PersonRef> = Vec::new();
        for p in people {
            if p.name.trim().is_empty() {
                continue;
            }
            let role = p.role.as_deref().unwrap_or("").trim();
            let dup = wanted.iter().any(|w| {
                w.name.trim() == p.name.trim() && w.role.as_deref().unwrap_or("").trim() == role
            });
            if !dup {
                wanted.push(p);
            }
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        sqlx::query("DELETE FROM item_people WHERE item_id = $1")
            .bind(item_i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        for p in &wanted {
            let name = p.name.trim();
            let wire_id = pharos_core::person_wire_id(name);
            sqlx::query(
                "INSERT INTO people (name, sort_name, wire_id, provider_ids, thumb_url) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT(name) DO UPDATE SET \
                     provider_ids = COALESCE(excluded.provider_ids, people.provider_ids), \
                     thumb_url    = COALESCE(excluded.thumb_url, people.thumb_url)",
            )
            .bind(name)
            .bind(Option::<&str>::None)
            .bind(&wire_id)
            .bind(p.provider_ids.as_deref())
            .bind(p.thumb.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            let (pid,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM people WHERE name = $1")
                .bind(name)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
            let role = p.role.as_deref().unwrap_or("").trim();
            let sort_order = p.sort_order.map(|n| n as i32);
            sqlx::query(
                "INSERT INTO item_people \
                     (item_id, person_id, role, character, person_kind, sort_order) \
                 VALUES ($1, $2, $3, $4, $5, $6) \
                 ON CONFLICT(item_id, person_id, role) DO NOTHING",
            )
            .bind(item_i64)
            .bind(pid)
            .bind(role)
            .bind(p.character.as_deref())
            .bind(p.kind.as_str())
            .bind(sort_order)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    async fn people_with_counts(&self) -> DomainResult<Vec<PersonCount>> {
        let rows = sqlx::query_as::<
            _,
            (
                i32,
                String,
                Option<String>,
                String,
                Option<String>,
                Option<String>,
                i64,
            ),
        >(
            "SELECT p.id, p.name, p.sort_name, p.wire_id, p.provider_ids, p.thumb_url, \
                    COUNT(ip.item_id) \
             FROM people p LEFT JOIN item_people ip ON ip.person_id = p.id AND NOT EXISTS (SELECT 1 FROM media_items x WHERE x.id = ip.item_id AND x.extra_type IS NOT NULL) \
             GROUP BY p.id, p.name, p.sort_name, p.wire_id, p.provider_ids, p.thumb_url \
             ORDER BY COALESCE(p.sort_name, p.name)",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(id, name, sort_name, wire_id, provider_ids, thumb_url, count)| PersonCount {
                    person: Person {
                        id: id as i64,
                        name,
                        sort_name,
                        wire_id,
                        provider_ids,
                        thumb_url,
                    },
                    item_count: count.max(0) as u32,
                },
            )
            .collect())
    }

    #[tracing::instrument(skip(self))]
    async fn person_by_wire_id(&self, wire_id: &str) -> DomainResult<Option<Person>> {
        let row = sqlx::query_as::<
            _,
            (
                i32,
                String,
                Option<String>,
                String,
                Option<String>,
                Option<String>,
            ),
        >(
            "SELECT id, name, sort_name, wire_id, provider_ids, thumb_url \
             FROM people WHERE wire_id = $1 LIMIT 1",
        )
        .bind(wire_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(
            |(id, name, sort_name, wire_id, provider_ids, thumb_url)| Person {
                id: id as i64,
                name,
                sort_name,
                wire_id,
                provider_ids,
                thumb_url,
            },
        ))
    }

    #[tracing::instrument(skip(self))]
    async fn people_needing_images(&self, limit: i64) -> DomainResult<Vec<Person>> {
        let rows = sqlx::query_as::<
            _,
            (
                i32,
                String,
                Option<String>,
                String,
                Option<String>,
                Option<String>,
            ),
        >(
            "SELECT id, name, sort_name, wire_id, provider_ids, thumb_url \
             FROM people \
             WHERE thumb_url IS NULL \
                OR (thumb_url NOT LIKE 'http://%' AND thumb_url NOT LIKE 'https://%') \
             ORDER BY id DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(id, name, sort_name, wire_id, provider_ids, thumb_url)| Person {
                    id: id as i64,
                    name,
                    sort_name,
                    wire_id,
                    provider_ids,
                    thumb_url,
                },
            )
            .collect())
    }

    #[tracing::instrument(skip(self))]
    async fn item_ids_for_person(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        let rows = sqlx::query_as::<_, (i64,)>(
            "SELECT DISTINCT ip.item_id FROM item_people ip \
             JOIN people p ON p.id = ip.person_id \
             WHERE p.wire_id = $1 AND NOT EXISTS (SELECT 1 FROM media_items x WHERE x.id = ip.item_id AND x.extra_type IS NOT NULL) ORDER BY ip.item_id",
        )
        .bind(wire_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows.into_iter().map(|(id,)| id as MediaId).collect())
    }

    #[tracing::instrument(skip(self))]
    async fn people_for_item(&self, item: MediaId) -> DomainResult<Vec<ItemPerson>> {
        let item_i64 = media_id_i64(item)?;
        let rows = sqlx::query_as::<
            _,
            (
                String,
                String,
                String,
                Option<String>,
                String,
                Option<i32>,
                Option<String>,
            ),
        >(
            "SELECT p.name, p.wire_id, ip.role, ip.character, ip.person_kind, ip.sort_order, \
                 p.thumb_url \
             FROM item_people ip JOIN people p ON p.id = ip.person_id \
             WHERE ip.item_id = $1 \
             ORDER BY ip.sort_order IS NULL, ip.sort_order, p.name",
        )
        .bind(item_i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(name, wire_id, role, character, kind, sort_order, thumb_url)| ItemPerson {
                    name,
                    wire_id,
                    role: Some(role).filter(|r| !r.is_empty()),
                    character,
                    kind: PersonKind::parse(&kind),
                    sort_order: sort_order.map(|n| n.max(0) as u32),
                    thumb_url,
                },
            )
            .collect())
    }

    #[tracing::instrument(skip(self, items), fields(items = items.len()))]
    async fn actor_credits_for_items(
        &self,
        items: &[MediaId],
    ) -> DomainResult<Vec<(MediaId, ItemPerson)>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<i64> = items
            .iter()
            .map(|id| media_id_i64(*id))
            .collect::<DomainResult<_>>()?;
        let rows = sqlx::query_as::<
            _,
            (
                i64,
                String,
                String,
                String,
                Option<String>,
                Option<i32>,
                Option<String>,
            ),
        >(
            "SELECT ip.item_id, p.name, p.wire_id, ip.role, ip.character, ip.sort_order, \
                 p.thumb_url \
             FROM item_people ip JOIN people p ON p.id = ip.person_id \
             WHERE ip.item_id = ANY($1) AND ip.person_kind = 'Actor'",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(item, name, wire_id, role, character, sort_order, thumb_url)| {
                    (
                        item.max(0) as MediaId,
                        ItemPerson {
                            name,
                            wire_id,
                            role: Some(role).filter(|r| !r.is_empty()),
                            character,
                            kind: PersonKind::Actor,
                            sort_order: sort_order.map(|n| n.max(0) as u32),
                            thumb_url,
                        },
                    )
                },
            )
            .collect())
    }

    #[tracing::instrument(skip(self))]
    async fn credits_for_person(&self, wire_id: &str) -> DomainResult<Vec<(MediaId, ItemPerson)>> {
        let rows = sqlx::query_as::<
            _,
            (
                i64,
                String,
                String,
                String,
                Option<String>,
                String,
                Option<i32>,
                Option<String>,
            ),
        >(
            "SELECT ip.item_id, p.name, p.wire_id, ip.role, ip.character, ip.person_kind, \
                 ip.sort_order, p.thumb_url \
             FROM item_people ip JOIN people p ON p.id = ip.person_id \
             WHERE p.wire_id = $1 AND NOT EXISTS (SELECT 1 FROM media_items x WHERE x.id = ip.item_id AND x.extra_type IS NOT NULL) \
             ORDER BY ip.item_id, ip.role",
        )
        .bind(wire_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(item, name, wire_id, role, character, kind, sort_order, thumb_url)| {
                    (
                        item.max(0) as MediaId,
                        ItemPerson {
                            name,
                            wire_id,
                            role: Some(role).filter(|r| !r.is_empty()),
                            character,
                            kind: PersonKind::parse(&kind),
                            sort_order: sort_order.map(|n| n.max(0) as u32),
                            thumb_url,
                        },
                    )
                },
            )
            .collect())
    }

    #[tracing::instrument(skip(self))]
    async fn actors_named(&self, words: &[String], limit: u32) -> DomainResult<Vec<Person>> {
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let clauses: Vec<String> = (1..=words.len())
            .map(|n| format!("LOWER(p.name) LIKE ${n} ESCAPE '\\'"))
            .collect();
        // Only placeholders are interpolated; every word is bound.
        let sql = format!(
            "SELECT p.id, p.name, p.sort_name, p.wire_id, p.provider_ids, p.thumb_url \
             FROM people p \
             WHERE {} AND EXISTS (SELECT 1 FROM item_people ip \
                 WHERE ip.person_id = p.id AND ip.person_kind IN ('Actor', 'GuestStar') AND NOT EXISTS (SELECT 1 FROM media_items x WHERE x.id = ip.item_id AND x.extra_type IS NOT NULL)) \
             ORDER BY LENGTH(p.name), p.name LIMIT ${}",
            clauses.join(" AND "),
            words.len() + 1,
        );
        let mut query = sqlx::query_as::<
            _,
            (
                i32,
                String,
                Option<String>,
                String,
                Option<String>,
                Option<String>,
            ),
        >(sqlx::AssertSqlSafe(sql));
        for word in words {
            query = query.bind(format!(
                "%{}%",
                crate::media_query::like_escape(&crate::media_query::ascii_needle(
                    &word.to_lowercase()
                ))
            ));
        }
        let rows = query
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(id, name, sort_name, wire_id, provider_ids, thumb_url)| Person {
                    id: i64::from(id),
                    name,
                    sort_name,
                    wire_id,
                    provider_ids,
                    thumb_url,
                },
            )
            .collect())
    }

    async fn person_details(&self, wire_id: &str) -> DomainResult<Option<PersonDetails>> {
        let row = sqlx::query_as::<
            _,
            (
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                i64,
            ),
        >(
            "SELECT biography, birth_date, death_date, birth_place, imdb_id, wikidata_id, \
                 fetched_at \
             FROM person_details WHERE wire_id = $1",
        )
        .bind(wire_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(
            |(biography, birth_date, death_date, birth_place, imdb_id, wikidata_id, fetched_at)| {
                PersonDetails {
                    biography,
                    birth_date,
                    death_date,
                    birth_place,
                    imdb_id,
                    wikidata_id,
                    fetched_at,
                }
            },
        ))
    }

    #[tracing::instrument(skip(self, details))]
    async fn put_person_details(&self, wire_id: &str, details: &PersonDetails) -> DomainResult<()> {
        sqlx::query(
            "INSERT INTO person_details \
                 (wire_id, biography, birth_date, death_date, birth_place, imdb_id, wikidata_id, \
                  fetched_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT (wire_id) DO UPDATE SET biography = excluded.biography, \
                 birth_date = excluded.birth_date, death_date = excluded.death_date, \
                 birth_place = excluded.birth_place, imdb_id = excluded.imdb_id, \
                 wikidata_id = excluded.wikidata_id, fetched_at = excluded.fetched_at",
        )
        .bind(wire_id)
        .bind(details.biography.as_deref())
        .bind(details.birth_date.as_deref())
        .bind(details.death_date.as_deref())
        .bind(details.birth_place.as_deref())
        .bind(details.imdb_id.as_deref())
        .bind(details.wikidata_id.as_deref())
        .bind(details.fetched_at)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }
}

impl StudioStore for PostgresStore {
    #[tracing::instrument(skip(self))]
    async fn upsert_studio(&self, name: &str) -> DomainResult<i64> {
        let wire_id = pharos_core::studio_wire_id(name);
        sqlx::query(
            "INSERT INTO studios (name, wire_id) VALUES ($1, $2) ON CONFLICT(name) DO NOTHING",
        )
        .bind(name)
        .bind(&wire_id)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        // studios.id is INTEGER (i32) on postgres; widen to i64 for the
        // core signature (the join column item_id is BIGINT).
        let (id,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM studios WHERE name = $1")
            .bind(name)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(id as i64)
    }

    #[tracing::instrument(skip(self, names), fields(media.id = %item))]
    async fn link_item_studios(&self, item: MediaId, names: &[String]) -> DomainResult<()> {
        let item_i64 = media_id_i64(item)?;
        let mut wanted: Vec<String> = Vec::new();
        for n in names {
            let t = n.trim();
            if !t.is_empty() && !wanted.iter().any(|w| w == t) {
                wanted.push(t.to_string());
            }
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        sqlx::query("DELETE FROM item_studios WHERE item_id = $1")
            .bind(item_i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        for name in &wanted {
            let wire_id = pharos_core::studio_wire_id(name);
            sqlx::query(
                "INSERT INTO studios (name, wire_id) VALUES ($1, $2) ON CONFLICT(name) DO NOTHING",
            )
            .bind(name)
            .bind(&wire_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            let (sid,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM studios WHERE name = $1")
                .bind(name)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
            sqlx::query(
                "INSERT INTO item_studios (item_id, studio_id) VALUES ($1, $2) \
                 ON CONFLICT(item_id, studio_id) DO NOTHING",
            )
            .bind(item_i64)
            .bind(sid)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    async fn studios_with_counts(&self) -> DomainResult<Vec<StudioCount>> {
        let rows = sqlx::query_as::<_, (i32, String, String, i64)>(
            "SELECT s.id, s.name, s.wire_id, COUNT(is_.item_id) \
             FROM studios s LEFT JOIN item_studios is_ ON is_.studio_id = s.id AND NOT EXISTS (SELECT 1 FROM media_items x WHERE x.id = is_.item_id AND x.extra_type IS NOT NULL) \
             GROUP BY s.id, s.name, s.wire_id ORDER BY s.name",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(id, name, wire_id, count)| StudioCount {
                studio: Studio {
                    id: id as i64,
                    name,
                    wire_id,
                },
                item_count: count.max(0) as u32,
            })
            .collect())
    }

    #[tracing::instrument(skip(self))]
    async fn item_ids_for_studio(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        let rows = sqlx::query_as::<_, (i64,)>(
            "SELECT is_.item_id FROM item_studios is_ \
             JOIN studios s ON s.id = is_.studio_id \
             WHERE s.wire_id = $1 AND NOT EXISTS (SELECT 1 FROM media_items x WHERE x.id = is_.item_id AND x.extra_type IS NOT NULL) ORDER BY is_.item_id",
        )
        .bind(wire_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows.into_iter().map(|(id,)| id as MediaId).collect())
    }

    #[tracing::instrument(skip(self))]
    async fn studios_for_item(&self, item: MediaId) -> DomainResult<Vec<Studio>> {
        let item_i64 = media_id_i64(item)?;
        let rows = sqlx::query_as::<_, (i32, String, String)>(
            "SELECT s.id, s.name, s.wire_id FROM item_studios is_ \
             JOIN studios s ON s.id = is_.studio_id \
             WHERE is_.item_id = $1 ORDER BY s.name",
        )
        .bind(item_i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(id, name, wire_id)| Studio {
                id: id as i64,
                name,
                wire_id,
            })
            .collect())
    }
}

impl TagStore for PostgresStore {
    #[tracing::instrument(skip(self))]
    async fn upsert_tag(&self, name: &str) -> DomainResult<i64> {
        let wire_id = pharos_core::tag_wire_id(name);
        sqlx::query(
            "INSERT INTO tags (name, wire_id) VALUES ($1, $2) ON CONFLICT(name) DO NOTHING",
        )
        .bind(name)
        .bind(&wire_id)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        // tags.id is INTEGER (i32) on postgres; widen to i64 for the core
        // signature (the join column item_id is BIGINT).
        let (id,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM tags WHERE name = $1")
            .bind(name)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(id as i64)
    }

    #[tracing::instrument(skip(self, names), fields(media.id = %item))]
    async fn link_item_tags(&self, item: MediaId, names: &[String]) -> DomainResult<()> {
        let item_i64 = media_id_i64(item)?;
        let mut wanted: Vec<String> = Vec::new();
        for n in names {
            let t = n.trim();
            if !t.is_empty() && !wanted.iter().any(|w| w == t) {
                wanted.push(t.to_string());
            }
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        sqlx::query("DELETE FROM item_tags WHERE item_id = $1")
            .bind(item_i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        for name in &wanted {
            let wire_id = pharos_core::tag_wire_id(name);
            sqlx::query(
                "INSERT INTO tags (name, wire_id) VALUES ($1, $2) ON CONFLICT(name) DO NOTHING",
            )
            .bind(name)
            .bind(&wire_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            let (tid,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM tags WHERE name = $1")
                .bind(name)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
            sqlx::query(
                "INSERT INTO item_tags (item_id, tag_id) VALUES ($1, $2) \
                 ON CONFLICT(item_id, tag_id) DO NOTHING",
            )
            .bind(item_i64)
            .bind(tid)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self, names), fields(media.id = %item))]
    async fn add_item_tags(&self, item: MediaId, names: &[String]) -> DomainResult<u64> {
        let item_i64 = media_id_i64(item)?;
        let mut wanted: Vec<String> = Vec::new();
        for n in names {
            let t = n.trim();
            if !t.is_empty() && !wanted.iter().any(|w| w == t) {
                wanted.push(t.to_string());
            }
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let mut added = 0u64;
        for name in &wanted {
            let wire_id = pharos_core::tag_wire_id(name);
            sqlx::query(
                "INSERT INTO tags (name, wire_id) VALUES ($1, $2) ON CONFLICT(name) DO NOTHING",
            )
            .bind(name)
            .bind(&wire_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            let (tid,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM tags WHERE name = $1")
                .bind(name)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
            let res = sqlx::query(
                "INSERT INTO item_tags (item_id, tag_id) VALUES ($1, $2) \
                 ON CONFLICT(item_id, tag_id) DO NOTHING",
            )
            .bind(item_i64)
            .bind(tid)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            added += res.rows_affected();
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(added)
    }

    #[tracing::instrument(skip(self, names), fields(media.id = %item))]
    async fn remove_item_tags(&self, item: MediaId, names: &[String]) -> DomainResult<u64> {
        let item_i64 = media_id_i64(item)?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let mut removed = 0u64;
        for name in names {
            let t = name.trim();
            if t.is_empty() {
                continue;
            }
            let res = sqlx::query(
                "DELETE FROM item_tags WHERE item_id = $1 \
                 AND tag_id = (SELECT id FROM tags WHERE name = $2)",
            )
            .bind(item_i64)
            .bind(t)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            removed += res.rows_affected();
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(removed)
    }

    #[tracing::instrument(skip(self))]
    async fn tags_with_counts(&self) -> DomainResult<Vec<TagCount>> {
        let rows = sqlx::query_as::<_, (i32, String, String, i64)>(
            "SELECT t.id, t.name, t.wire_id, COUNT(it.item_id) \
             FROM tags t LEFT JOIN item_tags it ON it.tag_id = t.id AND NOT EXISTS (SELECT 1 FROM media_items x WHERE x.id = it.item_id AND x.extra_type IS NOT NULL) \
             GROUP BY t.id, t.name, t.wire_id ORDER BY t.name",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(id, name, wire_id, count)| TagCount {
                tag: Tag {
                    id: id as i64,
                    name,
                    wire_id,
                },
                item_count: count.max(0) as u32,
            })
            .collect())
    }

    #[tracing::instrument(skip(self))]
    async fn item_ids_for_tag(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        let rows = sqlx::query_as::<_, (i64,)>(
            "SELECT it.item_id FROM item_tags it \
             JOIN tags t ON t.id = it.tag_id \
             WHERE t.wire_id = $1 AND NOT EXISTS (SELECT 1 FROM media_items x WHERE x.id = it.item_id AND x.extra_type IS NOT NULL) ORDER BY it.item_id",
        )
        .bind(wire_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows.into_iter().map(|(id,)| id as MediaId).collect())
    }

    #[tracing::instrument(skip(self))]
    async fn tags_for_item(&self, item: MediaId) -> DomainResult<Vec<Tag>> {
        let item_i64 = media_id_i64(item)?;
        let rows = sqlx::query_as::<_, (i32, String, String)>(
            "SELECT t.id, t.name, t.wire_id FROM item_tags it \
             JOIN tags t ON t.id = it.tag_id \
             WHERE it.item_id = $1 ORDER BY t.name",
        )
        .bind(item_i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(id, name, wire_id)| Tag {
                id: id as i64,
                name,
                wire_id,
            })
            .collect())
    }
}

impl CollectionStore for PostgresStore {
    #[tracing::instrument(skip(self))]
    async fn upsert_collection(
        &self,
        name: &str,
        kind: Option<&str>,
        overview: Option<&str>,
    ) -> DomainResult<i64> {
        let wire_id = pharos_core::collection_wire_id(name);
        sqlx::query(
            "INSERT INTO collections (name, wire_id, kind, overview) \
             VALUES ($1, $2, COALESCE($3, 'boxset'), $4) \
             ON CONFLICT(name) DO UPDATE SET \
                 kind     = COALESCE(excluded.kind, collections.kind), \
                 overview = COALESCE(excluded.overview, collections.overview)",
        )
        .bind(name)
        .bind(&wire_id)
        .bind(kind)
        .bind(overview)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        // collections.id is INTEGER (i32) on postgres; widen for the core
        // signature (the join column item_id is BIGINT).
        let (id,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM collections WHERE name = $1")
            .bind(name)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(id as i64)
    }

    #[tracing::instrument(skip(self, names), fields(media.id = %item))]
    async fn link_item_collections(&self, item: MediaId, names: &[String]) -> DomainResult<()> {
        let item_i64 = media_id_i64(item)?;
        let mut wanted: Vec<String> = Vec::new();
        for n in names {
            let t = n.trim();
            if !t.is_empty() && !wanted.iter().any(|w| w == t) {
                wanted.push(t.to_string());
            }
        }
        if wanted.is_empty() {
            return Ok(());
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        for name in &wanted {
            let wire_id = pharos_core::collection_wire_id(name);
            sqlx::query(
                "INSERT INTO collections (name, wire_id, kind) VALUES ($1, $2, 'boxset') \
                 ON CONFLICT(name) DO NOTHING",
            )
            .bind(name)
            .bind(&wire_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            let (cid,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM collections WHERE name = $1")
                .bind(name)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
            let (next_order,) = sqlx::query_as::<_, (i32,)>(
                "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM collection_items \
                 WHERE collection_id = $1",
            )
            .bind(cid)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            sqlx::query(
                "INSERT INTO collection_items (collection_id, item_id, sort_order) \
                 VALUES ($1, $2, $3) ON CONFLICT(collection_id, item_id) DO NOTHING",
            )
            .bind(cid)
            .bind(item_i64)
            .bind(next_order)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    async fn collections_with_counts(&self) -> DomainResult<Vec<CollectionCount>> {
        let rows = sqlx::query_as::<_, (i32, String, String, String, Option<String>, i64)>(
            "SELECT c.id, c.name, c.wire_id, c.kind, c.overview, COUNT(ci.item_id) \
             FROM collections c LEFT JOIN collection_items ci ON ci.collection_id = c.id \
             GROUP BY c.id, c.name, c.wire_id, c.kind, c.overview ORDER BY c.name",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(id, name, wire_id, kind, overview, count)| CollectionCount {
                    collection: Collection {
                        id: id as i64,
                        name,
                        wire_id,
                        kind,
                        overview,
                    },
                    item_count: count.max(0) as u32,
                },
            )
            .collect())
    }

    #[tracing::instrument(skip(self))]
    async fn collection_by_wire_id(&self, wire_id: &str) -> DomainResult<Option<Collection>> {
        let row = sqlx::query_as::<_, (i32, String, String, String, Option<String>)>(
            "SELECT id, name, wire_id, kind, overview FROM collections WHERE wire_id = $1 LIMIT 1",
        )
        .bind(wire_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(|(id, name, wire_id, kind, overview)| Collection {
            id: id as i64,
            name,
            wire_id,
            kind,
            overview,
        }))
    }

    #[tracing::instrument(skip(self))]
    async fn collection_items(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        let rows = sqlx::query_as::<_, (i64,)>(
            "SELECT ci.item_id FROM collection_items ci \
             JOIN collections c ON c.id = ci.collection_id \
             WHERE c.wire_id = $1 ORDER BY ci.sort_order, ci.item_id",
        )
        .bind(wire_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows.into_iter().map(|(id,)| id as MediaId).collect())
    }

    #[tracing::instrument(skip(self, item_ids))]
    async fn create_collection(
        &self,
        name: &str,
        item_ids: &[MediaId],
    ) -> DomainResult<Collection> {
        let wire_id = pharos_core::collection_wire_id(name);
        self.upsert_collection(name, None, None).await?;
        if !item_ids.is_empty() {
            self.add_collection_items(&wire_id, item_ids).await?;
        }
        self.collection_by_wire_id(&wire_id)
            .await?
            .ok_or_else(|| DomainError::Backend("collection vanished after create".into()))
    }

    #[tracing::instrument(skip(self, item_ids))]
    async fn add_collection_items(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
    ) -> DomainResult<Option<u64>> {
        let Some((cid,)) =
            sqlx::query_as::<_, (i32,)>("SELECT id FROM collections WHERE wire_id = $1")
                .bind(wire_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?
        else {
            return Ok(None);
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let (mut next_order,) = sqlx::query_as::<_, (i32,)>(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM collection_items WHERE collection_id = $1",
        )
        .bind(cid)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        let mut added = 0u64;
        let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
        for item in item_ids {
            let item_i64 = media_id_i64(*item)?;
            if !seen.insert(item_i64) {
                continue;
            }
            let res = sqlx::query(
                "INSERT INTO collection_items (collection_id, item_id, sort_order) \
                 VALUES ($1, $2, $3) ON CONFLICT(collection_id, item_id) DO NOTHING",
            )
            .bind(cid)
            .bind(item_i64)
            .bind(next_order)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            if res.rows_affected() > 0 {
                added += 1;
                next_order += 1;
            }
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(Some(added))
    }

    #[tracing::instrument(skip(self, item_ids))]
    async fn remove_collection_items(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
    ) -> DomainResult<Option<u64>> {
        let Some((cid,)) =
            sqlx::query_as::<_, (i32,)>("SELECT id FROM collections WHERE wire_id = $1")
                .bind(wire_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?
        else {
            return Ok(None);
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let mut removed = 0u64;
        for item in item_ids {
            let item_i64 = media_id_i64(*item)?;
            let res = sqlx::query(
                "DELETE FROM collection_items WHERE collection_id = $1 AND item_id = $2",
            )
            .bind(cid)
            .bind(item_i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            removed += res.rows_affected();
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(Some(removed))
    }
}

impl PlaylistStore for PostgresStore {
    #[tracing::instrument(skip(self, item_ids))]
    async fn create_playlist(
        &self,
        name: &str,
        owner_user_id: Option<&str>,
        media_type: &str,
        item_ids: &[MediaId],
    ) -> DomainResult<Playlist> {
        let wire_id = uuid::Uuid::new_v4().simple().to_string();
        let now = now_unix_secs();
        sqlx::query(
            "INSERT INTO playlists (wire_id, name, owner_user_id, media_type, created_at) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&wire_id)
        .bind(name)
        .bind(owner_user_id)
        .bind(media_type)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        if !item_ids.is_empty() {
            self.add_playlist_items(&wire_id, item_ids).await?;
        }
        self.playlist_by_wire_id(&wire_id)
            .await?
            .ok_or_else(|| DomainError::Backend("playlist vanished after create".into()))
    }

    #[tracing::instrument(skip(self))]
    async fn playlist_by_wire_id(&self, wire_id: &str) -> DomainResult<Option<Playlist>> {
        let row = sqlx::query_as::<_, (i64, String, String, Option<String>, String)>(
            "SELECT id, wire_id, name, owner_user_id, media_type FROM playlists \
             WHERE wire_id = $1 LIMIT 1",
        )
        .bind(wire_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(
            row.map(|(id, wire_id, name, owner_user_id, media_type)| Playlist {
                id,
                wire_id,
                name,
                owner_user_id,
                media_type,
            }),
        )
    }

    #[tracing::instrument(skip(self))]
    async fn playlists_for_owner(
        &self,
        owner_user_id: Option<&str>,
    ) -> DomainResult<Vec<Playlist>> {
        let rows = sqlx::query_as::<_, (i64, String, String, Option<String>, String)>(
            "SELECT id, wire_id, name, owner_user_id, media_type FROM playlists \
             WHERE owner_user_id IS NULL OR owner_user_id = $1 ORDER BY name",
        )
        .bind(owner_user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(id, wire_id, name, owner_user_id, media_type)| Playlist {
                id,
                wire_id,
                name,
                owner_user_id,
                media_type,
            })
            .collect())
    }

    #[tracing::instrument(skip(self))]
    async fn playlist_entries(&self, wire_id: &str) -> DomainResult<Vec<PlaylistEntry>> {
        let rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT pi.entry_id, pi.item_id FROM playlist_items pi \
             JOIN playlists p ON p.id = pi.playlist_id \
             WHERE p.wire_id = $1 ORDER BY pi.sort_order, pi.entry_id",
        )
        .bind(wire_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(entry_id, item_id)| PlaylistEntry {
                entry_id,
                item_id: item_id as MediaId,
            })
            .collect())
    }

    #[tracing::instrument(skip(self, item_ids))]
    async fn add_playlist_items(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
    ) -> DomainResult<Option<u64>> {
        Ok(self
            .add_playlist_items_within(wire_id, item_ids, u64::MAX)
            .await?
            .map(|r| r.unwrap_or(0)))
    }

    #[tracing::instrument(skip(self, item_ids))]
    async fn add_playlist_items_within(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
        cap: u64,
    ) -> DomainResult<Option<Result<u64, u64>>> {
        let backend = |e: sqlx::Error| DomainError::Backend(e.to_string());
        let mut tx = self.pool.begin().await.map_err(backend)?;
        let Some((pid,)) =
            sqlx::query_as::<_, (i64,)>("SELECT id FROM playlists WHERE wire_id = $1 FOR UPDATE")
                .bind(wire_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(backend)?
        else {
            return Ok(None);
        };
        let (held, mut next_order) = sqlx::query_as::<_, (i64, i64)>(
            "SELECT COUNT(*), COALESCE(MAX(sort_order), -1) + 1 FROM playlist_items WHERE playlist_id = $1",
        )
        .bind(pid)
        .fetch_one(&mut *tx)
        .await
        .map_err(backend)?;
        let held = u64::try_from(held).unwrap_or(0);
        if held.saturating_add(item_ids.len() as u64) > cap {
            return Ok(Some(Err(held)));
        }
        let mut added = 0u64;
        for item in item_ids {
            let item_i64 = i64::try_from(*item)
                .map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
            // Each add is a fresh entry — a playlist may hold an item twice.
            let entry_id = uuid::Uuid::new_v4().simple().to_string();
            sqlx::query(
                "INSERT INTO playlist_items (playlist_id, entry_id, item_id, sort_order) \
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(pid)
            .bind(&entry_id)
            .bind(item_i64)
            .bind(next_order)
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
            added += 1;
            next_order += 1;
        }
        tx.commit().await.map_err(backend)?;
        Ok(Some(Ok(added)))
    }

    #[tracing::instrument(skip(self, entry_ids))]
    async fn remove_playlist_entries(
        &self,
        wire_id: &str,
        entry_ids: &[String],
    ) -> DomainResult<Option<u64>> {
        let Some((pid,)) =
            sqlx::query_as::<_, (i64,)>("SELECT id FROM playlists WHERE wire_id = $1")
                .bind(wire_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?
        else {
            return Ok(None);
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let mut removed = 0u64;
        for entry_id in entry_ids {
            let res =
                sqlx::query("DELETE FROM playlist_items WHERE playlist_id = $1 AND entry_id = $2")
                    .bind(pid)
                    .bind(entry_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| DomainError::Backend(e.to_string()))?;
            removed += res.rows_affected();
        }
        repack_playlist_order_pg(&mut tx, pid).await?;
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(Some(removed))
    }

    #[tracing::instrument(skip(self))]
    async fn move_playlist_entry(
        &self,
        wire_id: &str,
        entry_id: &str,
        new_index: usize,
    ) -> DomainResult<Option<bool>> {
        let Some((pid,)) =
            sqlx::query_as::<_, (i64,)>("SELECT id FROM playlists WHERE wire_id = $1")
                .bind(wire_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?
        else {
            return Ok(None);
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let ordered: Vec<String> = sqlx::query_as::<_, (String,)>(
            "SELECT entry_id FROM playlist_items WHERE playlist_id = $1 ORDER BY sort_order, entry_id",
        )
        .bind(pid)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?
        .into_iter()
        .map(|(e,)| e)
        .collect();
        let Some(cur) = ordered.iter().position(|e| e == entry_id) else {
            return Ok(Some(false));
        };
        let mut reordered = ordered.clone();
        let moved = reordered.remove(cur);
        let target = new_index.min(reordered.len());
        reordered.insert(target, moved);
        for (idx, e) in reordered.iter().enumerate() {
            sqlx::query(
                "UPDATE playlist_items SET sort_order = $1 WHERE playlist_id = $2 AND entry_id = $3",
            )
            .bind(idx as i64)
            .bind(pid)
            .bind(e)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(Some(true))
    }

    #[tracing::instrument(skip(self))]
    async fn delete_playlist(&self, wire_id: &str) -> DomainResult<Option<()>> {
        let res = sqlx::query("DELETE FROM playlists WHERE wire_id = $1")
            .bind(wire_id)
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        if res.rows_affected() == 0 {
            Ok(None)
        } else {
            Ok(Some(()))
        }
    }
}

/// Re-pack a playlist's `sort_order` to contiguous 0..n (postgres twin of
/// the sqlite `repack_playlist_order`).
async fn repack_playlist_order_pg(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    playlist_id: i64,
) -> DomainResult<()> {
    let ordered: Vec<String> = sqlx::query_as::<_, (String,)>(
        "SELECT entry_id FROM playlist_items WHERE playlist_id = $1 ORDER BY sort_order, entry_id",
    )
    .bind(playlist_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| DomainError::Backend(e.to_string()))?
    .into_iter()
    .map(|(e,)| e)
    .collect();
    for (idx, e) in ordered.iter().enumerate() {
        sqlx::query(
            "UPDATE playlist_items SET sort_order = $1 WHERE playlist_id = $2 AND entry_id = $3",
        )
        .bind(idx as i64)
        .bind(playlist_id)
        .bind(e)
        .execute(&mut **tx)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
    }
    Ok(())
}

impl LibraryStore for PostgresStore {
    #[tracing::instrument(skip(self))]
    async fn upsert_library(
        &self,
        name: &str,
        root_path: &str,
        kind: LibraryKind,
        wire_id: &str,
    ) -> DomainResult<i64> {
        let now = now_unix_secs();
        sqlx::query(
            "INSERT INTO libraries (name, root_path, kind, wire_id, created_at) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT(root_path) DO UPDATE SET name = excluded.name, \
                kind = excluded.kind, wire_id = excluded.wire_id",
        )
        .bind(name)
        .bind(root_path)
        .bind(kind.collection_type())
        .bind(wire_id)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        // libraries.id is INTEGER (i32) on postgres; widen to i64.
        let (id,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM libraries WHERE root_path = $1")
            .bind(root_path)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(id as i64)
    }

    #[tracing::instrument(skip(self))]
    async fn delete_library(&self, root_path: &str) -> DomainResult<()> {
        sqlx::query("DELETE FROM libraries WHERE root_path = $1")
            .bind(root_path)
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    async fn libraries(&self) -> DomainResult<Vec<Library>> {
        let rows = sqlx::query_as::<_, (i32, String, String, String, String)>(
            "SELECT id, name, root_path, kind, wire_id FROM libraries ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|(id, name, root_path, kind, wire_id)| Library {
                id: id as i64,
                name,
                root_path,
                kind: LibraryKind::parse(&kind),
                wire_id,
            })
            .collect())
    }

    #[tracing::instrument(skip(self))]
    async fn backfill_library_ids(&self) -> DomainResult<pharos_core::LibraryBackfill> {
        // Shortest root first, and a nested root's rows are excluded from
        // the containing root's step, so each row is written by exactly the
        // library that keeps it and a repeat run writes nothing (B174, B221).
        let libs = self.libraries().await?;
        let mut changed: u64 = 0;
        for step in crate::backfill_plan(&libs) {
            let sql = crate::backfill_sql(&step, |n| format!("${n}"), "IS DISTINCT FROM");
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(step.library_id as i32)
                .bind(&step.like);
            for nested in &step.nested_likes {
                q = q.bind(nested);
            }
            changed += q
                .execute(&self.pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?
                .rows_affected();
        }
        let (count,) = sqlx::query_as::<_, (i64,)>(
            "SELECT COUNT(*) FROM media_items WHERE library_id IS NOT NULL",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(pharos_core::LibraryBackfill {
            assigned: count.max(0) as u64,
            changed,
        })
    }

    #[tracing::instrument(skip(self))]
    async fn item_ids_for_library(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        let rows = sqlx::query_as::<_, (i64,)>(
            "SELECT m.id FROM media_items m \
             JOIN libraries l ON l.id = m.library_id \
             WHERE l.wire_id = $1 ORDER BY m.id",
        )
        .bind(wire_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows.into_iter().map(|(id,)| id as MediaId).collect())
    }

    #[tracing::instrument(skip(self))]
    async fn library_has_items(&self, wire_id: &str) -> DomainResult<bool> {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM media_items m \
             JOIN libraries l ON l.id = m.library_id \
             WHERE l.wire_id = $1)",
        )
        .bind(wire_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))
    }

    async fn library_wire_id_of(&self, item: MediaId) -> DomainResult<Option<String>> {
        sqlx::query_scalar::<_, String>(
            "SELECT l.wire_id FROM media_items m \
             JOIN libraries l ON l.id = m.library_id \
             WHERE m.id = $1",
        )
        .bind(item as i64)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))
    }
}

/// Key of the transaction-scoped advisory lock that every guarded user
/// write (`update_policy`, `delete_checked`, and the lockout's
/// `disable_user`) takes before it reads, so the
/// admin census each one counts cannot change until it commits (V1603). A
/// row lock on the target alone lets two admins demote themselves at once:
/// each sees the other still an admin. Arbitrary but fixed: ASCII "phadmins".
pub const ADMIN_LOCK_KEY: i64 = 0x7068_6164_6d69_6e73;

async fn lock_admins(tx: &mut sqlx::PgConnection) -> AuthResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ADMIN_LOCK_KEY)
        .execute(tx)
        .await
        .map_err(map_sqlx)?;
    Ok(())
}

/// The [`AdminCensus`] for a write to `id`, read under [`lock_admins`].
async fn pg_admin_census(tx: &mut sqlx::PgConnection, id_bytes: &[u8]) -> AuthResult<AdminCensus> {
    let rows: Vec<(i32, Option<String>)> =
        sqlx::query_as("SELECT admin, policy_json FROM users WHERE admin <> 0 AND id <> $1")
            .bind(id_bytes.to_vec())
            .fetch_all(tx)
            .await
            .map_err(map_sqlx)?;
    let rows: Vec<(i64, Option<String>)> =
        rows.into_iter().map(|(a, j)| (i64::from(a), j)).collect();
    Ok(crate::auth_sqlite::census_from_rows(&rows))
}

impl UserStore for PostgresStore {
    #[tracing::instrument(skip(self, record), fields(user.name = %record.name))]
    async fn create(&self, record: UserRecord) -> AuthResult<()> {
        let id_bytes = record.id.0.as_bytes().to_vec();
        let admin: i32 = if record.policy.admin { 1 } else { 0 };
        let policy_json = crate::auth_sqlite::policy_to_json(&record.policy);
        let res = sqlx::query(
            "INSERT INTO users (id, name, password_hash, admin, policy_json) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(id_bytes)
        .bind(&record.name)
        .bind(record.password_hash.expose())
        .bind(admin)
        .bind(policy_json)
        .execute(&self.pool)
        .await;
        match res {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(e)) if e.constraint().is_some() => Err(AuthError::Conflict),
            Err(e) => Err(map_sqlx(e)),
        }
    }

    #[tracing::instrument(skip(self), fields(user.name = %name))]
    async fn lookup_by_name(&self, name: &str) -> AuthResult<UserRecord> {
        let row: Option<PgUserRow> = sqlx::query_as(
            "SELECT id, name, password_hash, admin, policy_json FROM users WHERE name = $1",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        row.map(record_from_row)
            .transpose()?
            .ok_or(AuthError::UserNotFound)
    }

    #[tracing::instrument(skip(self), fields(user.name = %name))]
    async fn lookup_by_name_ignore_case(&self, name: &str) -> AuthResult<Vec<UserRecord>> {
        let rows: Vec<PgUserRow> = sqlx::query_as(
            "SELECT id, name, password_hash, admin, policy_json FROM users \
             WHERE LOWER(name) = LOWER($1) ORDER BY (name = $1) DESC, name",
        )
        .bind(name)
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        rows.into_iter().map(record_from_row).collect()
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn get(&self, id: UserId) -> AuthResult<UserRecord> {
        let id_bytes = id.0.as_bytes().to_vec();
        let row: Option<PgUserRow> = sqlx::query_as(
            "SELECT id, name, password_hash, admin, policy_json FROM users WHERE id = $1",
        )
        .bind(id_bytes)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        row.map(record_from_row)
            .transpose()?
            .ok_or(AuthError::UserNotFound)
    }

    #[tracing::instrument(skip(self))]
    async fn list(&self) -> AuthResult<Vec<UserRecord>> {
        let rows: Vec<PgUserRow> = sqlx::query_as(
            "SELECT id, name, password_hash, admin, policy_json FROM users ORDER BY LOWER(name)",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        rows.into_iter().map(record_from_row).collect()
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn delete(&self, id: UserId) -> AuthResult<()> {
        let id_bytes = id.0.as_bytes().to_vec();
        let res = sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(id_bytes)
            .execute(&self.pool)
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
        let admin: i32 = if policy.admin { 1 } else { 0 };
        let policy_json = crate::auth_sqlite::policy_to_json(&policy);
        let res = sqlx::query("UPDATE users SET admin = $1, policy_json = $2 WHERE id = $3")
            .bind(admin)
            .bind(policy_json)
            .bind(id_bytes)
            .execute(&self.pool)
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
        // FOR UPDATE holds the row until commit: another replica's patch
        // blocks on the SELECT, and `disable_user`'s UPDATE blocks then
        // applies to the row this commits, so neither is lost (V1603).
        // The admin lock comes first: it serialises every guarded user write
        // so the census below cannot go stale before commit.
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        lock_admins(&mut tx).await?;
        let row: Option<(i32, Option<String>)> =
            sqlx::query_as("SELECT admin, policy_json FROM users WHERE id = $1 FOR UPDATE")
                .bind(id_bytes.clone())
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx)?;
        let (admin, json) = row.ok_or(AuthError::UserNotFound)?;
        let census = pg_admin_census(&mut tx, &id_bytes).await?;
        let policy = patch(
            crate::auth_sqlite::policy_from_parts(i64::from(admin), json.as_deref()),
            census,
        )?;
        // One UPDATE carries the policy and, when asked, the clean count
        // (V577): they commit together.
        sqlx::query(
            "UPDATE users SET admin = $1, policy_json = $2, failed_login_attempts = \
             CASE WHEN $3 THEN 0 ELSE failed_login_attempts END WHERE id = $4",
        )
        .bind(i32::from(policy.admin))
        .bind(crate::auth_sqlite::policy_to_json(&policy))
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
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        lock_admins(&mut tx).await?;
        let row: Option<(i32, Option<String>)> =
            sqlx::query_as("SELECT admin, policy_json FROM users WHERE id = $1 FOR UPDATE")
                .bind(id_bytes.clone())
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_sqlx)?;
        let (admin, json) = row.ok_or(AuthError::UserNotFound)?;
        let census = pg_admin_census(&mut tx, &id_bytes).await?;
        check(
            &crate::auth_sqlite::policy_from_parts(i64::from(admin), json.as_deref()),
            census,
        )?;
        sqlx::query("DELETE FROM users WHERE id = $1")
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
        let res = sqlx::query("UPDATE users SET password_hash = $1 WHERE id = $2")
            .bind(password_hash.expose())
            .bind(id_bytes)
            .execute(&self.pool)
            .await
            .map_err(map_sqlx)?;
        if res.rows_affected() == 0 {
            return Err(AuthError::UserNotFound);
        }
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn record_failed_login(&self, id: UserId) -> AuthResult<i32> {
        let row: Option<(i32,)> = sqlx::query_as(
            "UPDATE users SET failed_login_attempts = failed_login_attempts + 1 \
             WHERE id = $1 RETURNING failed_login_attempts",
        )
        .bind(id.0.as_bytes().to_vec())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        let (n,) = row.ok_or(AuthError::UserNotFound)?;
        Ok(n)
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn reset_failed_logins(&self, id: UserId) -> AuthResult<()> {
        let res = sqlx::query("UPDATE users SET failed_login_attempts = 0 WHERE id = $1")
            .bind(id.0.as_bytes().to_vec())
            .execute(&self.pool)
            .await
            .map_err(map_sqlx)?;
        if res.rows_affected() == 0 {
            return Err(AuthError::UserNotFound);
        }
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %id))]
    async fn disable_user(&self, id: UserId) -> AuthResult<()> {
        // Under the admin lock, like every guarded write: a disable changes
        // the enabled-admin census, so it must not commit between another
        // write's census read and its commit (V1603). Without it a demotion
        // of admin A and the lockout of admin B could both pass on a census
        // that still counted the other.
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        lock_admins(&mut tx).await?;
        let res = sqlx::query(
            "UPDATE users SET policy_json = \
             (COALESCE(NULLIF(policy_json, '')::jsonb, '{}'::jsonb) \
              || '{\"is_disabled\": true}'::jsonb)::text WHERE id = $1",
        )
        .bind(id.0.as_bytes().to_vec())
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        if res.rows_affected() == 0 {
            return Err(AuthError::UserNotFound);
        }
        tx.commit().await.map_err(map_sqlx)?;
        Ok(())
    }
}

impl PostgresStore {
    /// Replace `item`'s genre links with `names` (trimmed, blanks and repeats
    /// dropped). With `respect_lock`, an item whose Genres an admin locked is
    /// left alone (spec 043 FR-012): every writer but the admin edit passes
    /// `true`. The lock is read in the same transaction as the write.
    pub(crate) async fn write_item_genres(
        &self,
        item: MediaId,
        names: &[String],
        respect_lock: bool,
    ) -> DomainResult<()> {
        let backend = |e: sqlx::Error| DomainError::Backend(e.to_string());
        let item_i64 = media_id_i64(item)?;
        let mut wanted: Vec<String> = Vec::new();
        for n in names {
            let t = n.trim();
            if !t.is_empty() && !wanted.iter().any(|w| w == t) {
                wanted.push(t.to_string());
            }
        }
        let mut tx = self.pool.begin().await.map_err(backend)?;
        if respect_lock {
            let locked: Option<i64> =
                sqlx::query_scalar("SELECT locked_fields FROM media_items WHERE id = $1")
                    .bind(item_i64)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(backend)?;
            if locked.is_some_and(|bits| {
                pharos_core::LockedFields::from_bits(bits)
                    .contains(pharos_core::EditableField::Genres)
            }) {
                tracing::debug!(
                    media.id = item,
                    kept_out = ?wanted,
                    "genres locked by an admin edit; not relinked"
                );
                return Ok(());
            }
        }
        // Replace this item's links wholesale so a rescan that dropped a
        // genre doesn't leave a stale join row.
        sqlx::query("DELETE FROM item_genres WHERE item_id = $1")
            .bind(item_i64)
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        for name in &wanted {
            let wire_id = pharos_core::genre_wire_id(name);
            sqlx::query(
                "INSERT INTO genres (name, wire_id) VALUES ($1, $2) ON CONFLICT(name) DO NOTHING",
            )
            .bind(name)
            .bind(&wire_id)
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
            let (gid,) = sqlx::query_as::<_, (i32,)>("SELECT id FROM genres WHERE name = $1")
                .bind(name)
                .fetch_one(&mut *tx)
                .await
                .map_err(backend)?;
            sqlx::query(
                "INSERT INTO item_genres (item_id, genre_id) VALUES ($1, $2) \
                 ON CONFLICT(item_id, genre_id) DO NOTHING",
            )
            .bind(item_i64)
            .bind(gid)
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        }
        tx.commit().await.map_err(backend)?;
        Ok(())
    }
}

impl PostgresStore {
    /// The user holding the live token whose hash is `hash`. Uninstrumented:
    /// `resolve` and `resolve_token_id` each count as one store call.
    async fn user_for_token_hash(&self, hash: &str) -> AuthResult<UserId> {
        // Look up by hash and reject expired tokens (expires_at NULL = never).
        let row: Option<(Vec<u8>,)> = sqlx::query_as(
            "SELECT user_id FROM auth_tokens \
             WHERE token_hash = $1 AND (expires_at IS NULL OR expires_at > $2)",
        )
        .bind(hash)
        .bind(now_unix_secs())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        let (bytes,) = row.ok_or(AuthError::InvalidToken)?;
        let uuid =
            Uuid::from_slice(&bytes).map_err(|e| AuthError::Backend(format!("bad uuid: {e}")))?;
        Ok(UserId(uuid))
    }
}

impl PostgresStore {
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
                 SELECT $1::text, $2::bytea, $3::text, $4::bigint, LEAST($5::bigint, p.expires_at), $6::text, p.token_hash \
                 FROM auth_tokens p \
                 WHERE p.token_hash = $7 AND p.user_id = $2::bytea AND (p.expires_at IS NULL OR p.expires_at > $4::bigint) \
                 RETURNING expires_at",
                )
                .bind(&id)
                .bind(user_bytes)
                .bind(device_id)
                .bind(now)
                .bind(requested_expiry)
                .bind(scope.to_stored())
                .bind(parent)
                .fetch_optional(&self.pool)
                .await
            }
            None => {
                sqlx::query_as(
                    "INSERT INTO auth_tokens (token_hash, user_id, device_id, created_at, expires_at, scope) \
                 VALUES ($1, $2, $3, $4, $5, $6) RETURNING expires_at",
                )
                .bind(&id)
                .bind(user_bytes)
                .bind(device_id)
                .bind(now)
                .bind(requested_expiry)
                .bind(scope.to_stored())
                .fetch_optional(&self.pool)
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
                "SELECT COUNT(*) FROM auth_tokens c JOIN auth_tokens p ON c.parent_hash = p.token_hash WHERE p.user_id = $1 AND (c.expires_at IS NULL OR c.expires_at > $2) AND p.token_hash = $3",
            )
            .bind(user_bytes)
            .bind(now)
            .bind(crate::auth_token::hash(token)),
            TokenSelector::Device(device_id) => sqlx::query_as::<_, (i64,)>(
                // The descendants of the device's sessions (parentless), however
                // nested, as the delete's cascade takes them: never the
                // children of a child that carries the label.
                "WITH RECURSIVE fam(h) AS ( \
                   SELECT token_hash FROM auth_tokens WHERE user_id = $1 AND device_id = $3 AND parent_hash IS NULL \
                   UNION SELECT t.token_hash FROM auth_tokens t JOIN fam ON t.parent_hash = fam.h) \
                 SELECT COUNT(*) FROM auth_tokens c WHERE c.parent_hash IS NOT NULL \
                 AND c.token_hash IN (SELECT h FROM fam) AND (c.expires_at IS NULL OR c.expires_at > $2)",
            )
            .bind(user_bytes)
            .bind(now)
            .bind(device_id.to_owned()),
            // The kept session's whole family (however nested) is left out,
            // as the delete leaves it.
            TokenSelector::AllExcept(keep) => sqlx::query_as::<_, (i64,)>(
                "WITH RECURSIVE up(h, parent) AS ( \
                   SELECT token_hash, parent_hash FROM auth_tokens WHERE token_hash = CAST($4 AS TEXT) AND user_id = $1 AND (expires_at IS NULL OR expires_at > $2) \
                   UNION SELECT t.token_hash, t.parent_hash FROM auth_tokens t JOIN up ON t.token_hash = up.parent WHERE t.expires_at IS NULL OR t.expires_at > $2), \
                 root(h) AS (SELECT h FROM up WHERE parent IS NULL), \
                 fam(h) AS (SELECT h FROM root UNION SELECT t.token_hash FROM auth_tokens t JOIN fam ON t.parent_hash = fam.h), \
                 kept(h) AS (SELECT h FROM fam WHERE $5 UNION SELECT h FROM up WHERE NOT $5) \
                 SELECT COUNT(*) FROM auth_tokens c JOIN auth_tokens p ON c.parent_hash = p.token_hash WHERE p.user_id = $1 AND (c.expires_at IS NULL OR c.expires_at > $2) AND substr(p.device_id, 1, length($3)) <> $3 \
                 AND c.token_hash NOT IN (SELECT h FROM kept) AND ($5 = FALSE OR EXISTS (SELECT 1 FROM root))",
            )
            .bind(user_bytes)
            .bind(now)
            .bind(pharos_core::API_KEY_DEVICE_PREFIX)
            .bind(keep.map(|k| crate::auth_token::hash(k.token())))
            .bind(keep.is_some_and(Keep::revokes_nothing_if_gone)),
        };
        let (n,) = query.fetch_one(&self.pool).await.map_err(map_sqlx)?;
        Ok(u64::try_from(n).unwrap_or(0))
    }
}

impl TokenStore for PostgresStore {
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
        sqlx::query("DELETE FROM auth_tokens WHERE token_hash = $1")
            .bind(&id.0)
            .execute(&self.pool)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    #[tracing::instrument(skip(self, token))]
    async fn resolve_scoped(&self, token: &str) -> AuthResult<ResolvedToken> {
        // Look up by hash and reject expired tokens (expires_at NULL = never).
        let row: Option<(Vec<u8>, Option<String>)> = sqlx::query_as(
            "SELECT user_id, scope FROM auth_tokens \
             WHERE token_hash = $1 AND (expires_at IS NULL OR expires_at > $2)",
        )
        .bind(crate::auth_token::hash(token))
        .bind(now_unix_secs())
        .fetch_optional(&self.pool)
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
             WHERE token_hash = $1 AND (expires_at IS NULL OR expires_at > $2)",
        )
        .bind(id)
        .bind(now_unix_secs())
        .fetch_optional(&self.pool)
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
             WHERE token_hash = $1 AND (expires_at IS NULL OR expires_at > $2)",
        )
        .bind(crate::auth_token::hash(token))
        .bind(now_unix_secs())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(row.map(|(device_id,)| device_id))
    }

    #[tracing::instrument(skip(self, token))]
    async fn session_device_for_token(&self, token: &str) -> AuthResult<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as(
            "WITH RECURSIVE chain(device_id, parent) AS ( \
               SELECT device_id, parent_hash FROM auth_tokens \
                 WHERE token_hash = $1 AND (expires_at IS NULL OR expires_at > $2) \
               UNION SELECT t.device_id, t.parent_hash FROM auth_tokens t \
                 JOIN chain ON t.token_hash = chain.parent \
             ) SELECT device_id FROM chain WHERE parent IS NULL",
        )
        .bind(crate::auth_token::hash(token))
        .bind(now_unix_secs())
        .fetch_optional(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(row.map(|(device_id,)| device_id))
    }

    #[tracing::instrument(skip(self, token))]
    async fn revoke(&self, token: &str) -> AuthResult<()> {
        sqlx::query("DELETE FROM auth_tokens WHERE token_hash = $1")
            .bind(crate::auth_token::hash(token))
            .execute(&self.pool)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple()))]
    async fn tokens_for(&self, user: UserId) -> AuthResult<Vec<pharos_core::TokenRecord>> {
        let user_bytes = user.0.as_bytes().to_vec();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT device_id, created_at FROM auth_tokens WHERE user_id = $1
             ORDER BY created_at DESC",
        )
        .bind(user_bytes)
        .fetch_all(&self.pool)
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
    /// `device_id` matches the supplied value (mirrors the sqlite twin).
    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple()))]
    async fn revoke_tokens_by_device(
        &self,
        user: UserId,
        device_id: &str,
    ) -> AuthResult<pharos_core::Revoked> {
        let user_bytes = user.0.as_bytes().to_vec();
        let rows: Vec<crate::auth_token::RevokedRow> = sqlx::query_as(
            "DELETE FROM auth_tokens WHERE user_id = $1 AND device_id = $2 AND parent_hash IS NULL RETURNING device_id, client, created_at, last_used_at, \
            CASE WHEN scope IS NULL AND parent_hash IS NULL \
            AND (expires_at IS NULL OR expires_at > $3) \
            AND substr(device_id, 1, length($4)) <> $4 \
            THEN 1 ELSE 0 END",
        )
            .bind(user_bytes)
            .bind(device_id)
            .bind(now_unix_secs())
            .bind(pharos_core::API_KEY_DEVICE_PREFIX)
            .fetch_all(&self.pool)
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
                 WHERE token_hash = CAST($5 AS TEXT) AND user_id = $1 AND (expires_at IS NULL OR expires_at > $3) \
               UNION SELECT t.token_hash, t.parent_hash, t.device_id FROM auth_tokens t JOIN up ON t.token_hash = up.parent) \
             DELETE FROM auth_tokens WHERE user_id = $1 AND device_id = $2 AND parent_hash IS NULL \
             AND EXISTS (SELECT 1 FROM up WHERE parent IS NULL AND dev <> $2) \
             RETURNING device_id, client, created_at, last_used_at, \
            CASE WHEN scope IS NULL AND parent_hash IS NULL \
            AND (expires_at IS NULL OR expires_at > $3) \
            AND substr(device_id, 1, length($4)) <> $4 \
            THEN 1 ELSE 0 END",
        )
            .bind(user_bytes)
            .bind(device_id)
            .bind(now_unix_secs())
            .bind(pharos_core::API_KEY_DEVICE_PREFIX)
            .bind(crate::auth_token::hash(caller))
            .fetch_all(&self.pool)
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
                       SELECT token_hash, parent_hash FROM auth_tokens WHERE token_hash = CAST($3 AS TEXT) AND user_id = $1 AND (expires_at IS NULL OR expires_at > $4) \
                       UNION SELECT t.token_hash, t.parent_hash FROM auth_tokens t JOIN up ON t.token_hash = up.parent WHERE t.expires_at IS NULL OR t.expires_at > $4), \
                     root(h) AS (SELECT h FROM up WHERE parent IS NULL), \
                     fam(h) AS (SELECT h FROM root UNION SELECT t.token_hash FROM auth_tokens t JOIN fam ON t.parent_hash = fam.h), \
                 kept(h) AS (SELECT h FROM fam WHERE $5 UNION SELECT h FROM up WHERE NOT $5) \
                     DELETE FROM auth_tokens WHERE user_id = $1 \
                     AND substr(device_id, 1, length($2)) <> $2 \
                     AND token_hash NOT IN (SELECT h FROM kept) \
                     AND ($5 = FALSE OR EXISTS (SELECT 1 FROM root)) \
                     RETURNING device_id, client, created_at, last_used_at, \
                    CASE WHEN scope IS NULL AND parent_hash IS NULL \
                    AND (expires_at IS NULL OR expires_at > $4) \
                    AND substr(device_id, 1, length($2)) <> $2 \
                    AND device_id IS DISTINCT FROM (SELECT k.device_id FROM auth_tokens k WHERE k.token_hash IN (SELECT h FROM root)) \
                    THEN 1 ELSE 0 END",
                )
                    .bind(user_bytes)
                    .bind(api_key_prefix)
                    .bind(crate::auth_token::hash(keep.token()))
                    .bind(now_unix_secs())
                    .bind(keep.revokes_nothing_if_gone())
                    .fetch_all(&self.pool)
                    .await
            }
            None => {
                sqlx::query_as(
                    "DELETE FROM auth_tokens WHERE user_id = $1 \
                     AND substr(device_id, 1, length($2)) <> $2 RETURNING device_id, client, created_at, last_used_at, \
                    CASE WHEN scope IS NULL AND parent_hash IS NULL \
                    AND (expires_at IS NULL OR expires_at > $3) \
                    AND substr(device_id, 1, length($2)) <> $2 \
                    THEN 1 ELSE 0 END",
                )
                    .bind(user_bytes)
                    .bind(api_key_prefix)
                    .bind(now_unix_secs())
                    .fetch_all(&self.pool)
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
             WHERE user_id = $1 AND (((scope IS NULL OR scope = $2) AND parent_hash IS NULL) \
                  OR (scope LIKE 'guest:%' AND parent_hash IS NOT NULL)) \
             AND (expires_at IS NULL OR expires_at > $3) \
             AND substr(device_id, 1, length($4)) <> $4 AND device_id <> $5",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(TokenScope::Full.to_stored())
        .bind(now_unix_secs())
        .bind(pharos_core::API_KEY_DEVICE_PREFIX)
        .bind(device_id)
        .fetch_one(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    #[tracing::instrument(skip(self, token))]
    async fn set_token_client(&self, token: &str, client: &str) -> AuthResult<()> {
        sqlx::query("UPDATE auth_tokens SET client = $1 WHERE token_hash = $2")
            .bind(crate::auth_token::clamp_client(client))
            .bind(crate::auth_token::hash(token))
            .execute(&self.pool)
            .await
            .map_err(map_sqlx)?;
        Ok(())
    }

    #[tracing::instrument(skip(self, token))]
    async fn touch_token(&self, token: &str, at_unix_secs: i64) -> AuthResult<()> {
        sqlx::query(
            "UPDATE auth_tokens SET last_used_at = $1 \
             WHERE token_hash IN (WITH RECURSIVE chain(h) AS ( \
                 SELECT CAST($2 AS TEXT) UNION SELECT t.parent_hash FROM auth_tokens t \
                   JOIN chain ON t.token_hash = chain.h WHERE t.parent_hash IS NOT NULL \
               ) SELECT h FROM chain) \
             AND (last_used_at IS NULL OR last_used_at < $1)",
        )
        .bind(at_unix_secs)
        .bind(crate::auth_token::hash(token))
        .execute(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple()))]
    async fn sessions_for(&self, user: UserId) -> AuthResult<Vec<pharos_core::SessionRecord>> {
        let rows: Vec<crate::auth_token::SessionRow> = sqlx::query_as(
            "SELECT device_id, client, created_at, last_used_at FROM auth_tokens \
             WHERE user_id = $1 AND (scope IS NULL OR scope = $2) AND parent_hash IS NULL \
             AND (expires_at IS NULL OR expires_at > $3) \
             AND substr(device_id, 1, length($4)) <> $4 \
             ORDER BY created_at DESC",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(TokenScope::Full.to_stored())
        .bind(now_unix_secs())
        .bind(pharos_core::API_KEY_DEVICE_PREFIX)
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)?;
        Ok(crate::auth_token::fold_sessions(rows))
    }
}

/// Namespace (`classid`) of the per user and item advisory lock an offline
/// play's write holds (`"OFFL"`): two-int advisory locks are their own lock
/// space, and this class differs from every other one this store takes
/// (`bg_lock`'s `"SYNC"`, and the high word of its single-key lock).
const OFFLINE_LOCK_CLASS: i32 = 0x4F46_464C;

/// Stable 32-bit FNV-1a of a user and item, the offline lock's `objid`. A
/// collision only makes two items' offline writes take turns.
fn offline_lock_objid(user: &[u8], item: i64) -> i32 {
    offline_hash(user, item)
}

/// The `(classid, objid)` of the advisory lock an offline play's write for
/// `user` and `item` holds, for a test that holds it from another
/// connection to show the write waits for it.
#[doc(hidden)]
pub fn offline_play_lock(user: UserId, item: MediaId) -> DomainResult<(i32, i32)> {
    let item = media_id_i64(item)?;
    Ok((OFFLINE_LOCK_CLASS, offline_hash(user.0.as_bytes(), item)))
}

fn offline_hash(user: &[u8], item: i64) -> i32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in user.iter().chain(item.to_le_bytes().iter()) {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    i32::from_ne_bytes(hash.to_ne_bytes())
}

impl UserDataStore for PostgresStore {
    #[tracing::instrument(skip(self), fields(user.id = %user.0, media.id = %item))]
    async fn get_user_data(&self, user: UserId, item: MediaId) -> DomainResult<UserItemData> {
        let id_bytes = user.0.as_bytes().to_vec();
        let item_i64 = media_id_i64(item)?;
        let row: Option<PgUserDataRow> = sqlx::query_as(
            "SELECT played, play_count, last_played_position_ticks, is_favorite, last_played_at,
                    audio_stream_index, subtitle_stream_index
             FROM user_data WHERE user_id = $1 AND item_id = $2",
        )
        .bind(id_bytes)
        .bind(item_i64)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(row_to_user_data).unwrap_or_default())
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
        let row: Option<PgUserDataRow> = sqlx::query_as(
            "INSERT INTO user_data
               (user_id, item_id, played, play_count, last_played_position_ticks,
                is_favorite, last_played_at, audio_stream_index, subtitle_stream_index)
             VALUES ($1, $2, 0, 0, $3, 0, $4, $5, $6)
             ON CONFLICT (user_id, item_id) DO UPDATE SET
               last_played_position_ticks = EXCLUDED.last_played_position_ticks,
               last_played_at = EXCLUDED.last_played_at,
               audio_stream_index =
                 COALESCE(EXCLUDED.audio_stream_index, user_data.audio_stream_index),
               subtitle_stream_index =
                 COALESCE(EXCLUDED.subtitle_stream_index, user_data.subtitle_stream_index)
             WHERE CASE WHEN $7
                     THEN user_data.last_played_at < EXCLUDED.last_played_at
                     ELSE user_data.last_played_at <= EXCLUDED.last_played_at + $8
                   END
             RETURNING played, play_count, last_played_position_ticks, is_favorite,
                       last_played_at, audio_stream_index, subtitle_stream_index",
        )
        .bind(id_bytes)
        .bind(item_i64)
        .bind(pos_i64)
        .bind(progress.at)
        .bind(progress.audio_stream_index)
        .bind(progress.subtitle_stream_index)
        .bind(progress.only_if_newer)
        .bind(pharos_core::LIVE_WRITE_SKEW_SECS)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        match row {
            Some(row) => Ok(row_to_user_data(row)),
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
        let row: Option<PgUserDataRow> = sqlx::query_as(
            "INSERT INTO user_data
               (user_id, item_id, played, play_count, last_played_position_ticks,
                is_favorite, last_played_at, audio_stream_index, subtitle_stream_index)
             VALUES ($1, $2, $3, $3, $4, 0, $5, $6, $7)
             ON CONFLICT (user_id, item_id) DO UPDATE SET
               played = GREATEST(user_data.played, EXCLUDED.played),
               play_count = user_data.play_count + EXCLUDED.play_count,
               last_played_position_ticks = EXCLUDED.last_played_position_ticks,
               last_played_at = EXCLUDED.last_played_at,
               audio_stream_index =
                 COALESCE(EXCLUDED.audio_stream_index, user_data.audio_stream_index),
               subtitle_stream_index =
                 COALESCE(EXCLUDED.subtitle_stream_index, user_data.subtitle_stream_index)
             WHERE user_data.last_played_at <= EXCLUDED.last_played_at + $8
             RETURNING played, play_count, last_played_position_ticks, is_favorite,
                       last_played_at, audio_stream_index, subtitle_stream_index",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(media_id_i64(item)?)
        .bind(i32::from(stop.finished))
        .bind(pos_i64)
        .bind(stop.at)
        .bind(stop.audio_stream_index)
        .bind(stop.subtitle_stream_index)
        .bind(pharos_core::LIVE_WRITE_SKEW_SECS)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(row_to_user_data))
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
        let finished = i32::from(play.finished);
        let record_id = crate::offline_record_id(play.record_id);
        let backend = |e: sqlx::Error| DomainError::Backend(e.to_string());
        let mut tx = self.pool.begin().await.map_err(backend)?;
        // One write per user and item at a time, held to the commit: the
        // history's `seq` is then taken in the order the records are
        // accepted, so the prune below keeps the newest 32 accepted ids
        // (CR #1638). Any replica takes the same lock.
        sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
            .bind(OFFLINE_LOCK_CLASS)
            .bind(offline_lock_objid(&id_bytes, item_i64))
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        // A record with an id is told from its retry by the ids this item
        // accepted, the newest OFFLINE_RECORD_HISTORY of them, so a retry
        // is refused even after another record wrote the row (ADR-0167).
        // Taken first, in the same transaction as the write: a retry racing
        // on another replica waits on the key, then finds it taken.
        if let Some(id) = record_id {
            let taken = sqlx::query(
                "INSERT INTO offline_record_history (user_id, item_id, record_id)
                 VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
            )
            .bind(id_bytes.clone())
            .bind(item_i64)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(backend)?
            .rows_affected();
            if taken == 0 {
                tx.rollback().await.map_err(backend)?;
                return Ok(pharos_core::OfflineWrite::Repeat);
            }
        }
        // The inserted row is the play on its own: played and a count of 1
        // when finished. On conflict those columns carry the increment. A
        // record without an id falls back to the moved-time guard.
        let row: Option<PgUserDataRow> = sqlx::query_as(
            "INSERT INTO user_data
               (user_id, item_id, played, play_count, last_played_position_ticks,
                is_favorite, last_played_at, audio_stream_index, subtitle_stream_index,
                offline_record_id)
             VALUES ($1, $2, $3, $3, $4, 0, $5, NULL, NULL, $7)
             ON CONFLICT (user_id, item_id) DO UPDATE SET
               played = GREATEST(user_data.played, EXCLUDED.played),
               play_count = user_data.play_count + EXCLUDED.play_count,
               last_played_position_ticks = EXCLUDED.last_played_position_ticks,
               last_played_at = EXCLUDED.last_played_at,
               offline_record_id = EXCLUDED.offline_record_id
             WHERE user_data.last_played_at < EXCLUDED.last_played_at
               AND (EXCLUDED.offline_record_id IS NULL
                    OR user_data.offline_record_id IS DISTINCT FROM EXCLUDED.offline_record_id)
               AND NOT ($6 AND user_data.played = 1
                        AND user_data.last_played_position_ticks = 0)
             RETURNING played, play_count, last_played_position_ticks, is_favorite,
                       last_played_at, audio_stream_index, subtitle_stream_index",
        )
        .bind(id_bytes.clone())
        .bind(item_i64)
        .bind(finished)
        .bind(pos_i64)
        .bind(play.at)
        .bind(play.finished && play.at_moved && record_id.is_none())
        .bind(record_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(backend)?;
        let Some(row) = row else {
            // Not newer: nothing stored, and the id is not kept as accepted.
            tx.rollback().await.map_err(backend)?;
            return Ok(pharos_core::OfflineWrite::NotNewer);
        };
        if record_id.is_some() {
            sqlx::query(
                "DELETE FROM offline_record_history
                 WHERE user_id = $1 AND item_id = $2 AND seq NOT IN (
                   SELECT seq FROM offline_record_history
                   WHERE user_id = $1 AND item_id = $2
                   ORDER BY seq DESC LIMIT $3)",
            )
            .bind(id_bytes)
            .bind(item_i64)
            .bind(crate::OFFLINE_RECORD_HISTORY)
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        }
        tx.commit().await.map_err(backend)?;
        Ok(pharos_core::OfflineWrite::Stored(row_to_user_data(row)))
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
        let found: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM offline_record_history
             WHERE user_id = $1 AND item_id = $2 AND record_id = $3",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(media_id_i64(item)?)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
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
        let row: Option<PgUserDataRow> = sqlx::query_as(
            "UPDATE user_data SET last_played_position_ticks = $1
             WHERE user_id = $2 AND item_id = $3
               AND last_played_position_ticks = $4 AND last_played_at = $5
               AND played = $6 AND play_count = $7
             RETURNING played, play_count, last_played_position_ticks, is_favorite,
                       last_played_at, audio_stream_index, subtitle_stream_index",
        )
        .bind(ticks(position_ticks)?)
        .bind(user.0.as_bytes().to_vec())
        .bind(media_id_i64(item)?)
        .bind(ticks(expect.position_ticks)?)
        .bind(expect.last_played_at)
        .bind(i32::from(expect.played))
        .bind(i64::from(expect.play_count))
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(row_to_user_data))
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
        let played: i32 = if data.played { 1 } else { 0 };
        let fav: i32 = if data.is_favorite { 1 } else { 0 };
        let pos_i64 = i64::try_from(data.last_played_position_ticks)
            .map_err(|e| DomainError::Backend(format!("position overflow: {e}")))?;
        let pc_i32 = i32::try_from(data.play_count)
            .map_err(|e| DomainError::Backend(format!("play_count overflow: {e}")))?;
        sqlx::query(
            "INSERT INTO user_data
               (user_id, item_id, played, play_count, last_played_position_ticks,
                is_favorite, last_played_at, audio_stream_index, subtitle_stream_index)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (user_id, item_id) DO UPDATE SET
               played = EXCLUDED.played,
               play_count = EXCLUDED.play_count,
               last_played_position_ticks = EXCLUDED.last_played_position_ticks,
               is_favorite = EXCLUDED.is_favorite,
               last_played_at = EXCLUDED.last_played_at,
               -- A write that carries no selection must not erase one already
               -- recorded: progress reports arrive far more often than track
               -- changes, and most of them know nothing about tracks.
               audio_stream_index =
                 COALESCE(EXCLUDED.audio_stream_index, user_data.audio_stream_index),
               subtitle_stream_index =
                 COALESCE(EXCLUDED.subtitle_stream_index, user_data.subtitle_stream_index)",
        )
        .bind(id_bytes)
        .bind(item_i64)
        .bind(played)
        .bind(pc_i32)
        .bind(pos_i64)
        .bind(fav)
        .bind(data.last_played_at)
        .bind(data.audio_stream_index)
        .bind(data.subtitle_stream_index)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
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
        // Postgres supports `= ANY($2)` with an array binding —
        // cleaner than the sqlite per-?-placeholder trick.
        let ids_i64: Vec<i64> = items
            .iter()
            .map(|id| media_id_i64(*id))
            .collect::<DomainResult<_>>()?;
        let rows: Vec<PgUserDataRowWithId> = sqlx::query_as(
            "SELECT item_id, played, play_count, last_played_position_ticks,
                    is_favorite, last_played_at, audio_stream_index, subtitle_stream_index
             FROM user_data
             WHERE user_id = $1 AND item_id = ANY($2)",
        )
        .bind(id_bytes)
        .bind(&ids_i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        let mut by_id: std::collections::HashMap<i64, UserItemData> =
            std::collections::HashMap::with_capacity(rows.len());
        for (id, played, pc, pos, fav, lp, ai, si) in rows {
            by_id.insert(id, row_to_user_data((played, pc, pos, fav, lp, ai, si)));
        }
        Ok(ids_i64
            .iter()
            .map(|id| by_id.get(id).copied().unwrap_or_default())
            .collect())
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0))]
    async fn resumable_items(&self, user: UserId) -> DomainResult<Vec<MediaId>> {
        let id_bytes = user.0.as_bytes().to_vec();
        let rows: Vec<(i64,)> = sqlx::query_as(
            "SELECT item_id FROM user_data
             WHERE user_id = $1 AND last_played_position_ticks > 0 AND played = 0
             ORDER BY last_played_at DESC",
        )
        .bind(id_bytes)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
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
        let rows: Vec<PgUserDataRowWithId> = sqlx::query_as(
            "SELECT u.item_id, u.played, u.play_count, u.last_played_position_ticks,
                    u.is_favorite, u.last_played_at, u.audio_stream_index, u.subtitle_stream_index
             FROM user_data u JOIN media_items m ON m.id = u.item_id
             WHERE u.user_id = $1 AND m.kind = $2 AND m.extra_type IS NULL
               AND (u.played <> 0 OR u.last_played_position_ticks > 0)
             ORDER BY u.last_played_at DESC, u.item_id DESC",
        )
        .bind(id_bytes)
        .bind(kind.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        rows.into_iter()
            .map(|(id, played, pc, pos, fav, lp, ai, si)| {
                let id = u64::try_from(id)
                    .map_err(|e| DomainError::Backend(format!("id negative: {e}")))?;
                Ok((id, row_to_user_data((played, pc, pos, fav, lp, ai, si))))
            })
            .collect()
    }
}

impl ReadPositionStore for PostgresStore {
    #[tracing::instrument(skip(self), fields(user.id = %user.0, media.id = %item))]
    async fn get_read_position(
        &self,
        user: UserId,
        item: MediaId,
    ) -> DomainResult<Option<ReadPosition>> {
        let row: Option<(String, f32, i64)> = sqlx::query_as(
            "SELECT locator, fraction, updated_at FROM read_positions
             WHERE user_id = $1 AND item_id = $2",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(media_id_i64(item)?)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(|(locator, fraction, updated_at)| ReadPosition {
            locator,
            fraction,
            updated_at,
        }))
    }

    #[tracing::instrument(skip(self, items), fields(user.id = %user.0, count = items.len()))]
    async fn read_positions_bulk(
        &self,
        user: UserId,
        items: &[MediaId],
    ) -> DomainResult<Vec<Option<ReadPosition>>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let ids_i64: Vec<i64> = items
            .iter()
            .map(|id| media_id_i64(*id))
            .collect::<DomainResult<_>>()?;
        let rows: Vec<(i64, String, f32, i64)> = sqlx::query_as(
            "SELECT item_id, locator, fraction, updated_at FROM read_positions
             WHERE user_id = $1 AND item_id = ANY($2)",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(&ids_i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        let mut by_id: std::collections::HashMap<i64, ReadPosition> = rows
            .into_iter()
            .map(|(id, locator, fraction, updated_at)| {
                (
                    id,
                    ReadPosition {
                        locator,
                        fraction,
                        updated_at,
                    },
                )
            })
            .collect();
        Ok(ids_i64.iter().map(|id| by_id.remove(id)).collect())
    }

    #[tracing::instrument(skip(self, position), fields(user.id = %user.0, media.id = %item))]
    async fn set_read_position(
        &self,
        user: UserId,
        item: MediaId,
        position: ReadPosition,
    ) -> DomainResult<bool> {
        let done = sqlx::query(
            "INSERT INTO read_positions (user_id, item_id, locator, fraction, updated_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (user_id, item_id) DO UPDATE SET
               locator = EXCLUDED.locator,
               fraction = EXCLUDED.fraction,
               updated_at = EXCLUDED.updated_at
             WHERE EXCLUDED.updated_at >= read_positions.updated_at",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(media_id_i64(item)?)
        .bind(position.locator)
        .bind(position.fraction)
        .bind(position.updated_at)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(done.rows_affected() > 0)
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0, limit))]
    async fn part_read_items(&self, user: UserId, limit: u32) -> DomainResult<Vec<MediaId>> {
        let rows: Vec<(i64,)> = sqlx::query_as(
            "SELECT r.item_id FROM read_positions r
             LEFT JOIN user_data d ON d.user_id = r.user_id AND d.item_id = r.item_id
             WHERE r.user_id = $1 AND r.fraction > 0 AND COALESCE(d.played, 0) = 0
             ORDER BY r.updated_at DESC
             LIMIT $2",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        rows.into_iter()
            .map(|(id,)| {
                u64::try_from(id).map_err(|e| DomainError::Backend(format!("id negative: {e}")))
            })
            .collect()
    }
}

/// LIB-B1 — page row: flattened [`MediaRow`] + the window count total.
#[derive(sqlx::FromRow)]
struct QueryRow {
    #[sqlx(flatten)]
    media: MediaRow,
    total_count: i64,
}

#[derive(sqlx::FromRow)]
struct MediaRow {
    id: i64,
    path: String,
    title: String,
    kind: String,
    size_bytes: Option<i64>,
    duration_ms: Option<i64>,
    container: Option<String>,
    bitrate_bps: Option<i64>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    frame_rate_mille: Option<i32>,
    audio_channels: Option<i32>,
    sample_rate: Option<i32>,
    series_name: Option<String>,
    season_number: Option<i32>,
    episode_number: Option<i32>,
    subtitle_tracks_json: Option<String>,
    attachments_json: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    album_artist: Option<String>,
    genre: Option<String>,
    created_at: Option<i64>,
    chapters_json: Option<String>,
    video_profile: Option<String>,
    video_level: Option<i32>,
    pixel_format: Option<String>,
    color_primaries: Option<String>,
    color_transfer: Option<String>,
    color_space: Option<String>,
    audio_tracks_json: Option<String>,
    community_rating: Option<f32>,
    critic_rating: Option<f32>,
    official_rating: Option<String>,
    production_year: Option<i32>,
    premiere_date: Option<i64>,
    overview: Option<String>,
    tagline: Option<String>,
    provider_ids: Option<String>,
    production_locations_json: Option<String>,
    trailers_json: Option<String>,
    series_folder: Option<String>,
    series_year: Option<i32>,
    series_key: Option<String>,
    track_number: Option<i32>,
    disc_number: Option<i32>,
    release_year: Option<i32>,
    synopsis: Option<String>,
    content_rating: Option<String>,
    network: Option<String>,
    release_date: Option<String>,
    has_primary_art: bool,
    art_version: i64,
    // 004-books — NULL `book_format` is exactly "this item is not a book", so
    // the whole `BookMeta` hangs off that one column being present.
    book_format: Option<String>,
    book_page_count: Option<i64>,
    book_author: Option<String>,
    book_publisher: Option<String>,
    book_series: Option<String>,
    book_series_index: Option<i64>,
    book_isbn: Option<String>,
    extra_type: Option<String>,
    extra_owner: Option<String>,
    extra_owner_stem: Option<String>,
    alternate_sources_json: Option<String>,
    video_3d_format: Option<String>,
    imdb_rating: Option<f32>,
    rt_tomatometer: Option<i64>,
    match_provider: Option<String>,
    match_external_id: Option<String>,
    match_source: Option<String>,
    match_confidence: Option<f32>,
    metadata_refreshed_at: Option<i64>,
    original_language: Option<String>,
    // Spec 024 — audio analysis, and the scan signature it is checked against.
    bpm_mille: Option<i64>,
    tempo_source: Option<String>,
    energy_mille: Option<i64>,
    audio_analysis_version: Option<i64>,
    audio_analysis_mtime: Option<i64>,
    audio_analysis_size: Option<i64>,
    file_mtime: Option<i64>,
    file_size_seen: Option<i64>,
    // Picture check (black bars), checked against the scan signature above.
    picture_check_version: Option<i64>,
    picture_x: Option<i64>,
    picture_y: Option<i64>,
    picture_w: Option<i64>,
    picture_h: Option<i64>,
    picture_check_mtime: Option<i64>,
    picture_check_size: Option<i64>,
    /// ADR-0097 admin lock mask. Defaulted so a hand-written column list
    /// that predates it still decodes.
    #[sqlx(default)]
    locked_fields: i64,
}

impl SeriesMetadataStore for PostgresStore {
    async fn series_needing_match(
        &self,
        limit: i64,
        ttl_cutoff: i64,
    ) -> DomainResult<Vec<SeriesMatchCandidate>> {
        // Distinct shows from their episodes' SeriesInfo, LEFT-JOINed against
        // series_metadata so never-matched / TTL-expired rows qualify and
        // `manual` overrides are excluded. Mirrors the sqlite query.
        //
        // media_items.series_year is INT4; cast the aggregate to bigint so the
        // Option<i64> decode holds (sqlx-postgres is strict — INT4≠INT8 — and
        // sqlite, being loose, accepts either).
        let rows: Vec<(String, String, Option<i64>)> = sqlx::query_as(
            "SELECT s.series_key, s.series_name, s.series_year \
             FROM ( \
               SELECT COALESCE(series_key, series_folder, series_name) AS series_key, \
                      MIN(series_name) AS series_name, MAX(series_year)::bigint AS series_year \
               FROM media_items \
               WHERE extra_type IS NULL AND kind = 'episode' AND series_name IS NOT NULL AND series_name <> '' \
                 AND (match_source IS NULL OR match_source <> 'course') \
               GROUP BY COALESCE(series_key, series_folder, series_name) \
             ) s \
             LEFT JOIN series_metadata sm ON sm.series_key = s.series_key \
             WHERE (sm.match_source IS NULL OR sm.match_source IN ('search','none')) \
               AND (sm.metadata_refreshed_at IS NULL OR sm.metadata_refreshed_at < $1) \
             ORDER BY s.series_key ASC LIMIT $2",
        )
        .bind(ttl_cutoff)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(series_key, series_name, series_year)| SeriesMatchCandidate {
                    series_key,
                    series_name,
                    series_year: series_year.and_then(|y| u32::try_from(y).ok()),
                },
            )
            .collect())
    }

    async fn readmit_searched_tv(&self) -> DomainResult<u64> {
        let shows = sqlx::query(
            "UPDATE series_metadata SET metadata_refreshed_at = NULL \
             WHERE match_source IN ('search', 'none')",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?
        .rows_affected();
        let episodes = sqlx::query(
            "UPDATE media_items SET metadata_refreshed_at = NULL \
             WHERE kind = 'episode' AND match_source IN ('search', 'none')",
        )
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?
        .rows_affected();
        Ok(shows + episodes)
    }

    async fn upsert_series_metadata(&self, meta: SeriesMetadata) -> DomainResult<()> {
        let genres = crate::string_list_json::encode(&meta.genres).unwrap_or_else(|| "[]".into());
        let studios = crate::string_list_json::encode(&meta.studios).unwrap_or_else(|| "[]".into());
        let provider_ids =
            crate::provider_ids_json::encode(&meta.provider_ids).unwrap_or_else(|| "{}".into());
        sqlx::query(
            "INSERT INTO series_metadata (series_key, series_name, match_provider, \
                 match_external_id, match_source, match_confidence, metadata_refreshed_at, \
                 overview, community_rating, premiere_date, official_rating, genres, studios, \
                 provider_ids, poster_locator, backdrop_locator, original_language, \
                 match_flag, match_runner_up_id, match_runner_up_score) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20) \
             ON CONFLICT(series_key) DO UPDATE SET \
                 series_name = excluded.series_name, \
                 match_provider = excluded.match_provider, \
                 match_external_id = excluded.match_external_id, \
                 match_source = excluded.match_source, \
                 match_confidence = excluded.match_confidence, \
                 metadata_refreshed_at = excluded.metadata_refreshed_at, \
                 overview = CASE WHEN (series_metadata.locked_fields & 4) <> 0 \
                     THEN series_metadata.overview ELSE excluded.overview END, \
                 community_rating = CASE WHEN (series_metadata.locked_fields & 128) <> 0 \
                     THEN series_metadata.community_rating ELSE excluded.community_rating END, \
                 premiere_date = CASE WHEN (series_metadata.locked_fields & 32) <> 0 \
                     THEN series_metadata.premiere_date ELSE excluded.premiere_date END, \
                 official_rating = CASE WHEN (series_metadata.locked_fields & 64) <> 0 \
                     THEN series_metadata.official_rating ELSE excluded.official_rating END, \
                 genres = CASE WHEN (series_metadata.locked_fields & 512) <> 0 \
                     THEN series_metadata.genres ELSE excluded.genres END, \
                 studios = excluded.studios, \
                 provider_ids = excluded.provider_ids, \
                 poster_locator = excluded.poster_locator, \
                 backdrop_locator = excluded.backdrop_locator, \
                 original_language = excluded.original_language, \
                 match_flag = excluded.match_flag, \
                 match_runner_up_id = excluded.match_runner_up_id, \
                 match_runner_up_score = excluded.match_runner_up_score",
        )
        .bind(&meta.series_key)
        .bind(&meta.series_name)
        .bind(&meta.match_provider)
        .bind(&meta.match_external_id)
        .bind(&meta.match_source)
        .bind(meta.match_confidence)
        .bind(meta.metadata_refreshed_at)
        .bind(&meta.overview)
        .bind(meta.community_rating)
        .bind(meta.premiere_date)
        .bind(&meta.official_rating)
        .bind(genres)
        .bind(studios)
        .bind(provider_ids)
        .bind(&meta.poster_locator)
        .bind(&meta.backdrop_locator)
        .bind(&meta.original_language)
        .bind(&meta.match_flag)
        .bind(&meta.match_runner_up_id)
        .bind(meta.match_runner_up_score)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn series_metadata_by_keys(
        &self,
        keys: &[String],
    ) -> DomainResult<std::collections::HashMap<String, SeriesMetadata>> {
        if keys.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        // Postgres `= ANY($1)` with a TEXT[] binding — no per-placeholder trick.
        let cols = crate::series_meta_row::SERIES_META_COLUMNS;
        let sql = format!("SELECT {cols} FROM series_metadata WHERE series_key = ANY($1)");
        let keys_vec: Vec<String> = keys.to_vec();
        let rows =
            sqlx::query_as::<_, crate::series_meta_row::SeriesMetaRow>(sqlx::AssertSqlSafe(sql))
                .bind(&keys_vec)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let m: SeriesMetadata = r.into();
                (m.series_key.clone(), m)
            })
            .collect())
    }
}

/// A `series_overrides` row as postgres decodes it (`target_year` is INT4).
type OverrideRow = (
    i64,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<i32>,
    String,
    Option<String>,
    i64,
);

/// `(path, series_folder, series_key, series_year)` of one episode row.
type IdentityRow = (String, Option<String>, Option<String>, Option<i32>);

/// `(id, path, season, episode, premiere_date, match_source, match_provider,
/// match_external_id)` of one episode row.
type EpisodeEvidenceRow = (
    i64,
    String,
    String,
    Option<i32>,
    Option<i32>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn override_of(row: OverrideRow) -> Option<SeriesOverride> {
    let (
        id,
        series_folder,
        path,
        target_key,
        target_name,
        target_year,
        source,
        created_by,
        created_at,
    ) = row;
    Some(SeriesOverride {
        id,
        series_folder,
        path,
        target_key,
        target_name,
        target_year: target_year.and_then(|y| u32::try_from(y).ok()),
        source: OverrideSource::parse(&source)?,
        created_by,
        created_at,
    })
}

const OVERRIDE_COLUMNS: &str = "id, series_folder, path, target_key, target_name, target_year, \
     source, created_by, created_at";

impl SeriesIdentityStore for PostgresStore {
    #[tracing::instrument(skip(self))]
    async fn all_series_overrides(&self) -> DomainResult<Vec<SeriesOverride>> {
        let rows: Vec<OverrideRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {OVERRIDE_COLUMNS} FROM series_overrides ORDER BY created_at DESC, id DESC"
        )))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows.into_iter().filter_map(override_of).collect())
    }

    #[tracing::instrument(skip(self, o), fields(folder = %o.series_folder, target = %o.target_key))]
    async fn replace_admin_override(&self, o: SeriesOverride) -> DomainResult<i64> {
        let backend = |e: sqlx::Error| DomainError::Backend(e.to_string());
        let target_year = o
            .target_year
            .map(|y| {
                i32::try_from(y).map_err(|e| DomainError::Backend(format!("year overflow: {e}")))
            })
            .transpose()?;
        let mut tx = self.pool.begin().await.map_err(backend)?;
        sqlx::query(
            "DELETE FROM series_overrides \
             WHERE source = 'admin' AND series_folder = $1 AND path IS NOT DISTINCT FROM $2",
        )
        .bind(&o.series_folder)
        .bind(&o.path)
        .execute(&mut *tx)
        .await
        .map_err(backend)?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO series_overrides \
                 (series_folder, path, target_key, target_name, target_year, source, created_by, \
                  created_at) \
             VALUES ($1, $2, $3, $4, $5, 'admin', $6, $7) RETURNING id",
        )
        .bind(&o.series_folder)
        .bind(&o.path)
        .bind(&o.target_key)
        .bind(&o.target_name)
        .bind(target_year)
        .bind(&o.created_by)
        .bind(o.created_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        Ok(id)
    }

    #[tracing::instrument(skip(self))]
    async fn delete_series_override(&self, id: i64) -> DomainResult<Option<SeriesOverride>> {
        let row: Option<OverrideRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "DELETE FROM series_overrides WHERE id = $1 RETURNING {OVERRIDE_COLUMNS}"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.and_then(override_of))
    }

    #[tracing::instrument(skip(self))]
    async fn flagged_series_keys(&self) -> DomainResult<Vec<String>> {
        sqlx::query_scalar(
            "SELECT series_key FROM series_metadata WHERE match_flag = 'ambiguous' \
             ORDER BY series_key",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))
    }

    #[tracing::instrument(skip(self, ids), fields(ids = ids.len()))]
    async fn clear_manual_matches(&self, ids: &[MediaId]) -> DomainResult<Vec<(MediaId, String)>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let backend = |e: sqlx::Error| DomainError::Backend(e.to_string());
        let ids: Vec<i64> = ids
            .iter()
            .map(|&id| media_id_i64(id))
            .collect::<DomainResult<_>>()?;
        let mut tx = self.pool.begin().await.map_err(backend)?;
        let cleared: Vec<(i64, Option<String>)> = sqlx::query_as(
            "SELECT id, match_external_id FROM media_items \
             WHERE id = ANY($1) AND match_source = 'manual' ORDER BY id FOR UPDATE",
        )
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(backend)?;
        let manual: Vec<i64> = cleared.iter().map(|(id, _)| *id).collect();
        sqlx::query(
            "UPDATE media_items SET match_source = NULL, match_provider = NULL, \
                 match_external_id = NULL, match_confidence = NULL \
             WHERE id = ANY($1)",
        )
        .bind(&manual)
        .execute(&mut *tx)
        .await
        .map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        cleared
            .into_iter()
            .map(|(id, ext)| {
                let id = MediaId::try_from(id)
                    .map_err(|e| DomainError::Backend(format!("id out of range: {e}")))?;
                Ok((id, ext.unwrap_or_default()))
            })
            .collect()
    }

    #[tracing::instrument(skip(self, folders), fields(folders = folders.len()))]
    async fn series_overrides(&self, folders: &[String]) -> DomainResult<Vec<SeriesOverride>> {
        if folders.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<OverrideRow> = sqlx::query_as(
            "SELECT id, series_folder, path, target_key, target_name, target_year, source, \
                    created_by, created_at \
             FROM series_overrides WHERE series_folder = ANY($1) ORDER BY id",
        )
        .bind(folders)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .filter_map(
                |(
                    id,
                    series_folder,
                    path,
                    target_key,
                    target_name,
                    target_year,
                    source,
                    created_by,
                    created_at,
                )| {
                    Some(SeriesOverride {
                        id,
                        series_folder,
                        path,
                        target_key,
                        target_name,
                        target_year: target_year.and_then(|y| u32::try_from(y).ok()),
                        source: OverrideSource::parse(&source)?,
                        created_by,
                        created_at,
                    })
                },
            )
            .collect())
    }

    #[tracing::instrument(skip(self, o), fields(folder = %o.series_folder, target = %o.target_key))]
    async fn insert_series_override(&self, o: SeriesOverride) -> DomainResult<bool> {
        let target_year = o
            .target_year
            .map(|y| {
                i32::try_from(y).map_err(|e| DomainError::Backend(format!("year overflow: {e}")))
            })
            .transpose()?;
        let res = sqlx::query(
            "INSERT INTO series_overrides \
                 (series_folder, path, target_key, target_name, target_year, source, created_by, \
                  created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT DO NOTHING",
        )
        .bind(&o.series_folder)
        .bind(&o.path)
        .bind(&o.target_key)
        .bind(&o.target_name)
        .bind(target_year)
        .bind(o.source.as_str())
        .bind(&o.created_by)
        .bind(o.created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(res.rows_affected() == 1)
    }

    #[tracing::instrument(skip(self))]
    async fn series_identity_rows(
        &self,
        root_prefix: &str,
    ) -> DomainResult<Vec<SeriesIdentityRow>> {
        let like = crate::root_like_pattern(root_prefix);
        let rows: Vec<IdentityRow> = sqlx::query_as(
            "SELECT path, series_folder, series_key, series_year \
             FROM media_items \
             WHERE kind = 'episode' AND series_name IS NOT NULL AND path LIKE $1 ESCAPE '\\'",
        )
        .bind(like)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(path, series_folder, series_key, series_year)| SeriesIdentityRow {
                    path,
                    series_folder,
                    series_key,
                    series_year: series_year.and_then(|y| u32::try_from(y).ok()),
                },
            )
            .collect())
    }

    #[tracing::instrument(skip(self, updates), fields(updates = updates.len()))]
    async fn set_series_keys(&self, updates: &[SeriesKeyUpdate]) -> DomainResult<u64> {
        if updates.is_empty() {
            return Ok(0);
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let mut changed = 0_u64;
        for u in updates {
            let year = u
                .series_year
                .map(|y| {
                    i32::try_from(y)
                        .map_err(|e| DomainError::Backend(format!("year overflow: {e}")))
                })
                .transpose()?;
            let res = sqlx::query(
                "UPDATE media_items SET series_key = $1, series_year = $2 \
                 WHERE path = $3 AND (series_key IS DISTINCT FROM $1 OR series_year IS DISTINCT FROM $2)",
            )
            .bind(&u.series_key)
            .bind(year)
            .bind(&u.path)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
            changed = changed.saturating_add(res.rows_affected());
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(changed)
    }

    async fn series_episodes(&self, series_key: &str) -> DomainResult<Vec<SeriesEpisodeRow>> {
        let rows: Vec<EpisodeEvidenceRow> = sqlx::query_as(
            "SELECT id, path, title, season_number, episode_number, premiere_date, \
                    match_source, match_provider, match_external_id FROM media_items \
             WHERE kind = 'episode' AND COALESCE(series_key, series_folder, series_name) = $1",
        )
        .bind(series_key)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        let num = |n: Option<i32>| n.and_then(|n| u32::try_from(n).ok());
        rows.into_iter()
            .map(|r| {
                Ok(SeriesEpisodeRow {
                    id: u64::try_from(r.0)
                        .map_err(|e| DomainError::Backend(format!("id negative: {e}")))?,
                    path: r.1,
                    title: r.2,
                    season: num(r.3),
                    episode: num(r.4),
                    premiere_date: r.5,
                    match_source: r.6,
                    match_provider: r.7,
                    match_external_id: r.8,
                })
            })
            .collect()
    }

    #[tracing::instrument(skip(self, keys), fields(keys = keys.len()))]
    async fn series_premiere_years(
        &self,
        keys: &[String],
    ) -> DomainResult<std::collections::HashMap<String, u32>> {
        if keys.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT series_key, premiere_date FROM series_metadata \
             WHERE series_key = ANY($1) AND premiere_date IS NOT NULL",
        )
        .bind(keys)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .filter_map(|(k, secs)| Some((k, crate::unix_year(secs)?)))
            .collect())
    }

    async fn ambiguous_series(
        &self,
        keys: &[String],
    ) -> DomainResult<std::collections::HashSet<String>> {
        if keys.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT series_key FROM series_metadata \
             WHERE series_key = ANY($1) AND match_flag = 'ambiguous'",
        )
        .bind(keys)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows.into_iter().collect())
    }

    #[tracing::instrument(skip(self))]
    async fn mark_series_reconcile(&self, series_key: &str, at: i64) -> DomainResult<u64> {
        let res = sqlx::query(
            "UPDATE media_items SET series_reconcile_pending = $1 \
             WHERE kind = 'episode' \
               AND COALESCE(series_key, series_folder, series_name) = $2 \
               AND (match_source IS NULL OR match_source <> 'manual')",
        )
        .bind(at)
        .bind(series_key)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(res.rows_affected())
    }

    #[tracing::instrument(skip(self, ids), fields(ids = ids.len()))]
    async fn mark_reconcile_items(&self, ids: &[MediaId], at: i64) -> DomainResult<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let ids_i64: Vec<i64> = ids
            .iter()
            .map(|&id| {
                i64::try_from(id).map_err(|e| DomainError::Backend(format!("id overflow: {e}")))
            })
            .collect::<DomainResult<_>>()?;
        let res = sqlx::query(
            "UPDATE media_items SET series_reconcile_pending = $1 \
             WHERE kind = 'episode' AND id = ANY($2) \
               AND (match_source IS NULL OR match_source <> 'manual')",
        )
        .bind(at)
        .bind(&ids_i64)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(res.rows_affected())
    }

    async fn mark_reconcile_paths(&self, paths: &[String], at: i64) -> DomainResult<u64> {
        if paths.is_empty() {
            return Ok(0);
        }
        let res = sqlx::query(
            "UPDATE media_items SET series_reconcile_pending = $1 \
             WHERE kind = 'episode' AND path = ANY($2) \
               AND (match_source IS NULL OR match_source <> 'manual')",
        )
        .bind(at)
        .bind(paths)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(res.rows_affected())
    }

    async fn series_reconcile_pending(&self, limit: i64) -> DomainResult<Vec<(MediaId, i64)>> {
        let rows: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id, series_reconcile_pending FROM media_items \
             WHERE series_reconcile_pending IS NOT NULL \
             ORDER BY series_reconcile_pending, id LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        rows.into_iter()
            .map(|(id, mark)| {
                let id = u64::try_from(id)
                    .map_err(|e| DomainError::Backend(format!("id negative: {e}")))?;
                Ok((id, mark))
            })
            .collect()
    }

    async fn clear_series_reconcile(&self, id: MediaId, at: i64) -> DomainResult<bool> {
        let id_i64 =
            i64::try_from(id).map_err(|e| DomainError::Backend(format!("id overflow: {e}")))?;
        let res = sqlx::query(
            "UPDATE media_items SET series_reconcile_pending = NULL \
             WHERE id = $1 AND series_reconcile_pending = $2",
        )
        .bind(id_i64)
        .bind(at)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(res.rows_affected() == 1)
    }

    #[tracing::instrument(skip(self, keys), fields(keys = keys.len()))]
    async fn readmit_series(&self, keys: &[String]) -> DomainResult<u64> {
        if keys.is_empty() {
            return Ok(0);
        }
        let res = sqlx::query(
            "UPDATE series_metadata SET metadata_refreshed_at = NULL \
             WHERE series_key = ANY($1) AND match_source IN ('search', 'none')",
        )
        .bind(keys)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(res.rows_affected())
    }

    async fn delete_provider_artwork(&self, id: MediaId) -> DomainResult<Vec<(String, String)>> {
        let id_i64 = media_id_i64(id)?;
        sqlx::query_as::<_, (String, String)>(
            "DELETE FROM artwork WHERE item_id = $1 AND source <> 'local' RETURNING role, locator",
        )
        .bind(id_i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))
    }
}

impl MediaRow {
    fn into_domain(self) -> DomainResult<MediaItem> {
        let id = u64::try_from(self.id)
            .map_err(|e| DomainError::Backend(format!("id negative: {e}")))?;
        let kind = MediaKind::from_str(&self.kind)?;
        let probe = MediaProbe {
            size_bytes: self.size_bytes.and_then(|v| u64::try_from(v).ok()),
            duration_ms: self.duration_ms.and_then(|v| u64::try_from(v).ok()),
            container: self.container,
            bitrate_bps: self.bitrate_bps.and_then(|v| u64::try_from(v).ok()),
            video_codec: self.video_codec,
            video_profile: self.video_profile,
            video_level: self.video_level.and_then(|v| u32::try_from(v).ok()),
            pixel_format: self.pixel_format,
            color_primaries: self.color_primaries,
            color_transfer: self.color_transfer,
            color_space: self.color_space,
            audio_codec: self.audio_codec,
            width: self.width.and_then(|v| u32::try_from(v).ok()),
            height: self.height.and_then(|v| u32::try_from(v).ok()),
            frame_rate_mille: self.frame_rate_mille.and_then(|v| u32::try_from(v).ok()),
            audio_channels: self.audio_channels.and_then(|v| u32::try_from(v).ok()),
            sample_rate: self.sample_rate.and_then(|v| u32::try_from(v).ok()),
            subtitle_tracks: crate::subtitle_track_json::decode(
                self.subtitle_tracks_json.as_deref(),
            ),
            audio_tracks: crate::audio_track_json::decode(self.audio_tracks_json.as_deref()),
            attachments: crate::attachment_json::decode(self.attachments_json.as_deref()),
            // Scan-transient: the embedded track title is folded into the
            // `media_items.title` column, not stored on the probe. See the
            // sqlite store's `into_domain` for the rationale.
            title: None,
            artist: self.artist,
            album: self.album,
            album_artist: self.album_artist,
            genre: self.genre,
            track_number: self.track_number.and_then(|v| u32::try_from(v).ok()),
            disc_number: self.disc_number.and_then(|v| u32::try_from(v).ok()),
            year: self.release_year.and_then(|v| u32::try_from(v).ok()),
            synopsis: self.synopsis,
            content_rating: self.content_rating,
            network: self.network,
            release_date: self.release_date,
            chapters: crate::chapter_json::decode(self.chapters_json.as_deref()),
            alternate_sources: crate::alternate_source_json::decode(
                self.alternate_sources_json.as_deref(),
            ),
            video_3d_format: self
                .video_3d_format
                .as_deref()
                .and_then(pharos_core::Video3DFormat::from_wire_name),
            audio_analysis: crate::audio_analysis_row::decode(
                crate::audio_analysis_row::AnalysisColumns {
                    bpm_mille: self.bpm_mille,
                    tempo_source: self.tempo_source.as_deref(),
                    energy_mille: self.energy_mille,
                    version: self.audio_analysis_version,
                    analysed_mtime: self.audio_analysis_mtime,
                    analysed_size: self.audio_analysis_size,
                    file_mtime: self.file_mtime,
                    file_size: self.file_size_seen,
                },
            ),
            picture_check: crate::picture_check_row::decode(
                crate::picture_check_row::PictureColumns {
                    version: self.picture_check_version,
                    x: self.picture_x,
                    y: self.picture_y,
                    width: self.picture_w,
                    height: self.picture_h,
                    checked_mtime: self.picture_check_mtime,
                    checked_size: self.picture_check_size,
                    file_mtime: self.file_mtime,
                    file_size: self.file_size_seen,
                },
            ),
            // Not a column: the artwork row is the record (B1437).
            has_embedded_cover: false,
        };
        let series = self.series_name.map(|name| SeriesInfo {
            series_name: name,
            season_number: self.season_number.and_then(|v| u32::try_from(v).ok()),
            episode_number: self.episode_number.and_then(|v| u32::try_from(v).ok()),
            series_folder: self.series_folder,
            series_year: self.series_year.and_then(|v| u32::try_from(v).ok()),
            series_key: self.series_key,
        });
        let metadata = MediaMetadata {
            community_rating: self.community_rating,
            critic_rating: self.critic_rating,
            official_rating: self.official_rating,
            production_year: self.production_year.and_then(|v| u32::try_from(v).ok()),
            premiere_date: self.premiere_date,
            overview: self.overview,
            tagline: self.tagline,
            provider_ids: crate::provider_ids_json::decode(self.provider_ids.as_deref()),
            production_locations: crate::string_list_json::decode(
                self.production_locations_json.as_deref(),
            ),
            trailers: crate::string_list_json::decode(self.trailers_json.as_deref()),
            original_language: self.original_language.clone(),
            ratings: ExternalRatings {
                imdb: self.imdb_rating,
                tomatometer: self.rt_tomatometer.and_then(|v| u16::try_from(v).ok()),
            },
        };
        Ok(MediaItem {
            id,
            path: self.path.into(),
            title: self.title,
            kind,
            // 004-books — assembled only when `book_format` is present. An
            // unrecognised token yields `None` for the WHOLE BookMeta rather
            // than silently defaulting to Epub: a row written by a newer version
            // is better read as "not a book I understand" than as the wrong
            // format (see BookFormat::parse).
            book: self
                .book_format
                .as_deref()
                .and_then(pharos_core::BookFormat::parse)
                .map(|format| pharos_core::BookMeta {
                    format,
                    page_count: self.book_page_count.map(|v| v as u32),
                    author: self.book_author,
                    publisher: self.book_publisher,
                    series_name: self.book_series,
                    series_index: self.book_series_index.map(|v| v as u32),
                    isbn: self.book_isbn,
                }),
            // FR-906 — an unknown `extra_type` token reads as "not an extra"
            // rather than guessing a kind (a newer writer's row).
            extra: match (
                self.extra_type
                    .as_deref()
                    .and_then(pharos_core::ExtraKind::parse),
                self.extra_owner,
            ) {
                (Some(kind), Some(owner_folder)) => Some(pharos_core::ExtraOf {
                    kind,
                    owner_folder,
                    owner_stem: self.extra_owner_stem,
                }),
                _ => None,
            },
            probe,
            series,
            created_at: self.created_at,
            metadata,
            has_primary_art: self.has_primary_art,
            art_version: self.art_version,
            match_provider: self.match_provider,
            match_external_id: self.match_external_id,
            match_source: self.match_source,
            match_confidence: self.match_confidence,
            metadata_refreshed_at: self.metadata_refreshed_at,
            edition: None,
            locked: pharos_core::LockedFields::from_bits(self.locked_fields),
        })
    }
}

impl PreferenceStore for PostgresStore {
    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple()))]
    async fn get_user_configuration(&self, user: UserId) -> DomainResult<Option<String>> {
        let id_bytes = user.0.as_bytes().to_vec();
        let row: Option<(String,)> =
            sqlx::query_as("SELECT config FROM user_configuration WHERE user_id = $1")
                .bind(id_bytes)
                .fetch_optional(self.pool())
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(|(s,)| s))
    }

    #[tracing::instrument(skip(self, json), fields(user.id = %user.0.simple(), bytes = json.len()))]
    async fn set_user_configuration(&self, user: UserId, json: &str) -> DomainResult<()> {
        let id_bytes = user.0.as_bytes().to_vec();
        sqlx::query(
            "INSERT INTO user_configuration (user_id, config, updated_at)
             VALUES ($1, $2, $3)
             ON CONFLICT (user_id) DO UPDATE SET config = EXCLUDED.config,
                                                 updated_at = EXCLUDED.updated_at",
        )
        .bind(id_bytes)
        .bind(json)
        .bind(now_unix_secs())
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple(), dp_id = %dp_id, client = %client))]
    async fn get_display_preferences(
        &self,
        user: UserId,
        dp_id: &str,
        client: &str,
    ) -> DomainResult<Option<String>> {
        let id_bytes = user.0.as_bytes().to_vec();
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT prefs FROM display_preferences \
             WHERE user_id = $1 AND dp_id = $2 AND client = $3",
        )
        .bind(id_bytes)
        .bind(dp_id)
        .bind(client)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(|(s,)| s))
    }

    #[tracing::instrument(skip(self, json), fields(user.id = %user.0.simple(), dp_id = %dp_id, client = %client))]
    async fn set_display_preferences(
        &self,
        user: UserId,
        dp_id: &str,
        client: &str,
        json: &str,
    ) -> DomainResult<()> {
        let id_bytes = user.0.as_bytes().to_vec();
        sqlx::query(
            "INSERT INTO display_preferences (user_id, dp_id, client, prefs, updated_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (user_id, dp_id, client) DO UPDATE SET prefs = EXCLUDED.prefs,
                                                                updated_at = EXCLUDED.updated_at",
        )
        .bind(id_bytes)
        .bind(dp_id)
        .bind(client)
        .bind(json)
        .bind(now_unix_secs())
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }
}

impl pharos_core::UserPrefStore for PostgresStore {
    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple()))]
    async fn get_user_pref(&self, user: UserId, key: &str) -> DomainResult<Option<Vec<u8>>> {
        let row: Option<(Vec<u8>,)> =
            sqlx::query_as("SELECT value FROM user_prefs WHERE user_id = $1 AND key = $2")
                .bind(user.0.as_bytes().to_vec())
                .bind(key)
                .fetch_optional(self.pool())
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(|(v,)| v))
    }

    #[tracing::instrument(skip(self, value), fields(user.id = %user.0.simple(), bytes = value.len()))]
    async fn set_user_pref(&self, user: UserId, key: &str, value: &[u8]) -> DomainResult<()> {
        sqlx::query(
            "INSERT INTO user_prefs (user_id, key, value, updated_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (user_id, key) DO UPDATE SET value = EXCLUDED.value,
                                                     updated_at = EXCLUDED.updated_at",
        )
        .bind(user.0.as_bytes().to_vec())
        .bind(key)
        .bind(value)
        .bind(now_unix_secs())
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(user.id = %user.0.simple()))]
    async fn delete_user_pref(&self, user: UserId, key: &str) -> DomainResult<bool> {
        let done = sqlx::query("DELETE FROM user_prefs WHERE user_id = $1 AND key = $2")
            .bind(user.0.as_bytes().to_vec())
            .bind(key)
            .execute(self.pool())
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(done.rows_affected() > 0)
    }

    #[tracing::instrument(skip(self))]
    async fn user_prefs_for_key(&self, key: &str) -> DomainResult<Vec<(UserId, Vec<u8>)>> {
        let rows: Vec<(Vec<u8>, Vec<u8>)> =
            sqlx::query_as("SELECT user_id, value FROM user_prefs WHERE key = $1")
                .bind(key)
                .fetch_all(self.pool())
                .await
                .map_err(|e| DomainError::Backend(e.to_string()))?;
        rows.into_iter()
            .map(|(id, value)| {
                uuid::Uuid::from_slice(&id)
                    .map(|id| (UserId(id), value))
                    .map_err(|e| DomainError::Backend(format!("bad uuid: {e}")))
            })
            .collect()
    }
}

type SessionRow = crate::TranscodeSessionRow;

/// B1490: remembers the grant epoch of each claimed session a removal took
/// ([`TranscodeSessionStore::transcode_session_end`]), in the removal's own
/// transaction, so the record and the removal land together or not at all.
async fn record_ends(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ended: Vec<(String, i64)>,
) -> DomainResult<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    for (play_session_id, epoch) in ended {
        if epoch <= 0 {
            continue;
        }
        sqlx::query(
            "INSERT INTO transcode_session_ends (play_session_id, grant_epoch, ended_at) \
             VALUES ($1, $2, $3) \
             ON CONFLICT (play_session_id) DO UPDATE \
             SET grant_epoch = excluded.grant_epoch, ended_at = excluded.ended_at",
        )
        .bind(&play_session_id)
        .bind(epoch)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
    }
    Ok(())
}

impl TranscodeSessionStore for PostgresStore {
    #[tracing::instrument(skip(self, play_session_id, session), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn upsert_transcode_session(
        &self,
        play_session_id: &str,
        session: &PersistedTranscodeSession,
        now_unix_secs: i64,
    ) -> DomainResult<()> {
        let media_id = media_id_i64(session.media_id)?;
        sqlx::query(
            "INSERT INTO transcode_sessions \
             (play_session_id, media_id, decision_json, source_probe_json, \
              burn_subtitle_indices_json, holder_user_id, holder_token_id, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT (play_session_id) DO UPDATE SET \
               media_id = EXCLUDED.media_id, \
               decision_json = EXCLUDED.decision_json, \
               source_probe_json = EXCLUDED.source_probe_json, \
               burn_subtitle_indices_json = EXCLUDED.burn_subtitle_indices_json, \
               holder_user_id = EXCLUDED.holder_user_id, \
               holder_token_id = EXCLUDED.holder_token_id, \
               updated_at = EXCLUDED.updated_at",
        )
        .bind(play_session_id)
        .bind(media_id)
        .bind(&session.decision_json)
        .bind(&session.source_probe_json)
        .bind(&session.burn_subtitle_indices_json)
        .bind(
            session
                .holder
                .as_ref()
                .map(|h| h.user_id.0.simple().to_string()),
        )
        .bind(session.holder.as_ref().map(|h| h.token_id.as_str()))
        .bind(now_unix_secs)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self, play_session_id, holder), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn update_transcode_session_holder(
        &self,
        play_session_id: &str,
        holder: &pharos_core::SessionHolder,
        now_unix_secs: i64,
        epoch: Option<i64>,
    ) -> DomainResult<bool> {
        let done = sqlx::query(
            "UPDATE transcode_sessions \
             SET holder_user_id = $1, holder_token_id = $2, updated_at = $3 \
             WHERE play_session_id = $4 AND ($5::BIGINT IS NULL OR grant_epoch <= $5)",
        )
        .bind(holder.user_id.0.simple().to_string())
        .bind(holder.token_id.as_str())
        .bind(now_unix_secs)
        .bind(play_session_id)
        .bind(epoch)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(done.rows_affected() > 0)
    }

    #[tracing::instrument(skip(self, play_session_id), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn get_transcode_session(
        &self,
        play_session_id: &str,
        updated_since_unix_secs: i64,
    ) -> DomainResult<Option<PersistedTranscodeSession>> {
        let row: Option<SessionRow> = sqlx::query_as(
            "SELECT media_id, decision_json, source_probe_json, \
                    burn_subtitle_indices_json, holder_user_id, holder_token_id \
             FROM transcode_sessions WHERE play_session_id = $1 AND updated_at >= $2",
        )
        .bind(play_session_id)
        .bind(updated_since_unix_secs)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(crate::session_from_row))
    }

    #[tracing::instrument(skip(self, play_session_id), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn remove_transcode_session(&self, play_session_id: &str) -> DomainResult<()> {
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let ended: Option<i64> = sqlx::query_scalar(
            "DELETE FROM transcode_sessions WHERE play_session_id = $1 RETURNING grant_epoch",
        )
        .bind(play_session_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        record_ends(
            &mut tx,
            ended
                .map(|e| (play_session_id.to_owned(), e))
                .into_iter()
                .collect(),
        )
        .await?;
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))
    }

    #[tracing::instrument(skip(self))]
    async fn prune_transcode_sessions(&self, cutoff_unix_secs: i64) -> DomainResult<u64> {
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        // Old ends go first, so the ends recorded below for the rows this
        // prune removes stay for a stop that comes after it.
        sqlx::query("DELETE FROM transcode_session_ends WHERE ended_at < $1")
            .bind(cutoff_unix_secs)
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        // A claimed row the prune removes records its epoch like any other
        // removal (B1490), so a grant still holding it can tell its stop
        // from a row that was never its own.
        let removed: Vec<(String, i64)> = sqlx::query_as(
            "DELETE FROM transcode_sessions WHERE updated_at < $1 \
             RETURNING play_session_id, grant_epoch",
        )
        .bind(cutoff_unix_secs)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        let count = u64::try_from(removed.len())
            .map_err(|e| DomainError::Backend(format!("prune count overflow: {e}")))?;
        record_ends(&mut tx, removed).await?;
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(count)
    }

    #[tracing::instrument(skip(self, except_play_session_id))]
    async fn trim_transcode_sessions_for_holder(
        &self,
        holder: UserId,
        except_play_session_id: &str,
        keep: usize,
        updated_since_unix_secs: i64,
    ) -> DomainResult<Vec<String>> {
        let offset = i64::try_from(keep.saturating_sub(1))
            .map_err(|e| DomainError::Backend(format!("keep overflow: {e}")))?;
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let mut rows: Vec<(i64, String, i64)> = sqlx::query_as(
            "DELETE FROM transcode_sessions WHERE play_session_id IN ( \
               SELECT play_session_id FROM transcode_sessions \
               WHERE holder_user_id = $1 AND play_session_id <> $2 AND updated_at >= $3 \
               ORDER BY updated_at DESC, play_session_id DESC OFFSET $4) \
             RETURNING updated_at, play_session_id, grant_epoch",
        )
        .bind(holder.0.simple().to_string())
        .bind(except_play_session_id)
        .bind(updated_since_unix_secs)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        let ended = rows.iter().map(|(_, id, e)| (id.clone(), *e)).collect();
        record_ends(&mut tx, ended).await?;
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        rows.sort_unstable();
        Ok(rows.into_iter().map(|(_, id, _)| id).collect())
    }

    #[tracing::instrument(skip(self, play_session_id, source), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn lease_transcode_session(
        &self,
        play_session_id: &str,
        source: &str,
        lease_until_unix_secs: i64,
    ) -> DomainResult<Option<i64>> {
        sqlx::query_scalar(
            "UPDATE transcode_sessions \
             SET grant_epoch = 1, grant_lease_until = $1, grant_source = $2 \
             WHERE play_session_id = $3 AND grant_epoch = 0 \
             RETURNING grant_epoch",
        )
        .bind(lease_until_unix_secs)
        .bind(source)
        .bind(play_session_id)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))
    }

    #[tracing::instrument(skip(self, play_session_id, source, holder), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn take_over_transcode_session(
        &self,
        play_session_id: &str,
        source: &str,
        holder: &pharos_core::SessionHolder,
        now_unix_secs: i64,
        updated_since_unix_secs: i64,
        lease_until_unix_secs: i64,
    ) -> DomainResult<Option<i64>> {
        sqlx::query_scalar(
            "UPDATE transcode_sessions \
             SET grant_epoch = grant_epoch + 1, grant_lease_until = $1, \
                 holder_token_id = $2, updated_at = $3 \
             WHERE play_session_id = $4 AND grant_epoch > 0 AND grant_source = $5 \
               AND holder_user_id = $6 AND updated_at >= $7 \
               AND (grant_lease_until IS NULL OR grant_lease_until < $8) \
             RETURNING grant_epoch",
        )
        .bind(lease_until_unix_secs)
        .bind(holder.token_id.as_str())
        .bind(now_unix_secs)
        .bind(play_session_id)
        .bind(source)
        .bind(holder.user_id.0.simple().to_string())
        .bind(updated_since_unix_secs)
        .bind(now_unix_secs)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))
    }

    #[tracing::instrument(skip(self, play_session_id), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn renew_transcode_session_lease(
        &self,
        play_session_id: &str,
        epoch: i64,
        lease_until_unix_secs: i64,
    ) -> DomainResult<bool> {
        let done = sqlx::query(
            "UPDATE transcode_sessions SET grant_lease_until = $1 \
             WHERE play_session_id = $2 AND grant_epoch = $3 \
               AND grant_lease_until IS NOT NULL",
        )
        .bind(lease_until_unix_secs)
        .bind(play_session_id)
        .bind(epoch)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(done.rows_affected() > 0)
    }

    #[tracing::instrument(skip(self, play_session_id), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn release_transcode_session_lease(
        &self,
        play_session_id: &str,
        epoch: i64,
    ) -> DomainResult<bool> {
        let done = sqlx::query(
            "UPDATE transcode_sessions SET grant_lease_until = NULL \
             WHERE play_session_id = $1 AND grant_epoch = $2",
        )
        .bind(play_session_id)
        .bind(epoch)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(done.rows_affected() > 0)
    }

    #[tracing::instrument(skip(self, play_session_id), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn transcode_session_grant(
        &self,
        play_session_id: &str,
    ) -> DomainResult<Option<pharos_core::SessionGrant>> {
        let row: Option<(i64, Option<i64>, Option<String>)> = sqlx::query_as(
            "SELECT grant_epoch, grant_lease_until, grant_source FROM transcode_sessions WHERE play_session_id = $1",
        )
        .bind(play_session_id)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(
            |(epoch, lease_until_unix_secs, source)| pharos_core::SessionGrant {
                epoch,
                lease_until_unix_secs,
                source,
            },
        ))
    }

    #[tracing::instrument(skip(self, play_session_id), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn remove_transcode_session_at(
        &self,
        play_session_id: &str,
        epoch: i64,
    ) -> DomainResult<bool> {
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        let ended: Option<i64> = sqlx::query_scalar(
            "DELETE FROM transcode_sessions WHERE play_session_id = $1 AND grant_epoch <= $2 \
             RETURNING grant_epoch",
        )
        .bind(play_session_id)
        .bind(epoch)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        // The end is recorded at the stopping grant's own epoch, not the
        // row's: a grant whose first lease errored stops a row still at
        // epoch 0, and a retry after a lost reply must still find its end.
        record_ends(
            &mut tx,
            ended
                .map(|_| (play_session_id.to_owned(), epoch))
                .into_iter()
                .collect(),
        )
        .await?;
        tx.commit()
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(ended.is_some())
    }

    #[tracing::instrument(skip(self, play_session_id), fields(psid = %pharos_core::secret_prefix(play_session_id)))]
    async fn transcode_session_end(&self, play_session_id: &str) -> DomainResult<Option<i64>> {
        sqlx::query_scalar(
            "SELECT grant_epoch FROM transcode_session_ends WHERE play_session_id = $1",
        )
        .bind(play_session_id)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))
    }
}

impl SyncGroupStore for PostgresStore {
    #[tracing::instrument(skip(self, group), fields(group_id = %group.group_id))]
    async fn upsert_sync_group(
        &self,
        group: &PersistedSyncGroup,
        now_unix_secs: i64,
    ) -> DomainResult<()> {
        sqlx::query(
            "INSERT INTO sync_groups \
             (group_id, epoch_unix_ms, state_json, updated_at) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (group_id) DO UPDATE SET \
               epoch_unix_ms = EXCLUDED.epoch_unix_ms, \
               state_json = EXCLUDED.state_json, \
               updated_at = EXCLUDED.updated_at",
        )
        .bind(&group.group_id)
        .bind(group.epoch_unix_ms)
        .bind(&group.state_json)
        .bind(now_unix_secs)
        .execute(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(group_id = %group_id))]
    async fn get_sync_group(&self, group_id: &str) -> DomainResult<Option<PersistedSyncGroup>> {
        let row: Option<(i64, String, i64)> = sqlx::query_as(
            "SELECT epoch_unix_ms, state_json, updated_at \
             FROM sync_groups WHERE group_id = $1",
        )
        .bind(group_id)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(row.map(
            |(epoch_unix_ms, state_json, updated_at)| PersistedSyncGroup {
                group_id: group_id.to_string(),
                epoch_unix_ms,
                state_json,
                updated_at,
            },
        ))
    }

    #[tracing::instrument(skip(self))]
    async fn list_sync_groups(&self) -> DomainResult<Vec<PersistedSyncGroup>> {
        let rows: Vec<(String, i64, String, i64)> = sqlx::query_as(
            "SELECT group_id, epoch_unix_ms, state_json, updated_at FROM sync_groups \
             ORDER BY updated_at DESC, group_id ASC",
        )
        .fetch_all(self.pool())
        .await
        .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(
                |(group_id, epoch_unix_ms, state_json, updated_at)| PersistedSyncGroup {
                    group_id,
                    epoch_unix_ms,
                    state_json,
                    updated_at,
                },
            )
            .collect())
    }

    #[tracing::instrument(skip(self), fields(group_id = %group_id))]
    async fn remove_sync_group(&self, group_id: &str) -> DomainResult<()> {
        sqlx::query("DELETE FROM sync_groups WHERE group_id = $1")
            .bind(group_id)
            .execute(self.pool())
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    async fn prune_sync_groups(&self, cutoff_unix_secs: i64) -> DomainResult<u64> {
        let res = sqlx::query("DELETE FROM sync_groups WHERE updated_at < $1")
            .bind(cutoff_unix_secs)
            .execute(self.pool())
            .await
            .map_err(|e| DomainError::Backend(e.to_string()))?;
        Ok(res.rows_affected())
    }
}

fn record_from_row(row: PgUserRow) -> AuthResult<UserRecord> {
    let uuid =
        Uuid::from_slice(&row.0).map_err(|e| AuthError::Backend(format!("bad uuid: {e}")))?;
    Ok(UserRecord {
        id: UserId(uuid),
        name: row.1,
        password_hash: SecretString::new(row.2),
        policy: crate::auth_sqlite::policy_from_parts(row.3 as i64, row.4.as_deref()),
    })
}

/// One `user_data` row as SELECTed here: played, play_count, position ticks,
/// is_favorite, last_played_at, then the two nullable track selections.
type PgUserDataRow = (i32, i32, i64, i32, i64, Option<i32>, Option<i32>);
/// The same row with its `item_id` in front, for the bulk read.
type PgUserDataRowWithId = (i64, i32, i32, i64, i32, i64, Option<i32>, Option<i32>);

fn row_to_user_data(row: PgUserDataRow) -> UserItemData {
    let (played, pc, pos, fav, lp, audio, subtitle) = row;
    UserItemData {
        played: played != 0,
        play_count: u32::try_from(pc).unwrap_or(0),
        last_played_position_ticks: u64::try_from(pos).unwrap_or(0),
        is_favorite: fav != 0,
        last_played_at: lp,
        audio_stream_index: audio,
        subtitle_stream_index: subtitle,
    }
}
