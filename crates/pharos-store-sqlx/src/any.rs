//! Runtime-dispatching store enum: lets one binary pick SQLite or
//! Postgres at runtime by URL scheme instead of at compile time via
//! Cargo feature. Every method delegates to the active variant.

use crate::postgres::PostgresStore;
use crate::query_metrics::timed;
use crate::sqlite::SqliteStore;
use crate::{RuntimeConfig, ServerConfigStore, StoreError};
use pharos_core::{
    AdminCensus, AuthError, AuthResult, AuthToken, Collection, CollectionCount, CollectionStore,
    DomainResult, EntityCounts, FailedLogins, Fingerprint, GenreCount, GenreStore, IssuedToken,
    ItemPerson, Library, LibraryKind, LibraryStore, MediaFacets, MediaId, MediaItem, MediaQuery,
    MediaStore, PersistedSyncGroup, PersistedTranscodeSession, Person, PersonCount, PersonDetails,
    PersonRef, PersonStore, PlaybackProgress, Playlist, PlaylistEntry, PlaylistStore,
    PreferenceStore, ReadPosition, ReadPositionStore, ReaderPasswordStore, ResolvedToken,
    ScanState, SearchQuery, SecretString, SeriesEpisodeRow, SeriesIdentityRow, SeriesIdentityStore,
    SeriesKeyUpdate, SeriesMatchCandidate, SeriesMetadata, SeriesMetadataStore, SeriesOverride,
    Studio, StudioCount, StudioStore, SyncGroupStore, Tag, TagCount, TagStore, TokenId,
    TokenRecord, TokenScope, TokenSelector, TokenStore, TranscodeSessionStore, UserDataStore,
    UserId, UserItemData, UserPolicy, UserRecord, UserStore,
};

#[derive(Clone)]
pub enum AnyStore {
    Sqlite(SqliteStore),
    Postgres(PostgresStore),
}

impl AnyStore {
    /// Dispatch by URL scheme: `postgres://` / `postgresql://` -> Postgres, else SQLite.
    pub async fn connect(url: &str) -> Result<Self, StoreError> {
        Self::connect_with(url, crate::PoolConfig::default()).await
    }

    /// [`connect`](Self::connect) with a pool of the given size.
    pub async fn connect_with(url: &str, sizing: crate::PoolConfig) -> Result<Self, StoreError> {
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            Ok(Self::Postgres(
                PostgresStore::connect_with(url, sizing).await?,
            ))
        } else {
            Ok(Self::Sqlite(SqliteStore::connect_with(url, sizing).await?))
        }
    }
}

// ---------------------------------------------------------------------
// ServerConfigStore
// ---------------------------------------------------------------------
impl ServerConfigStore for AnyStore {
    async fn load_or_create_server_id(&self) -> Result<String, StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.load_or_create_server_id().await,
            AnyStore::Postgres(p) => p.load_or_create_server_id().await,
        }
    }

    async fn load_or_create_secret(&self, name: &str, fresh: &[u8]) -> Result<Vec<u8>, StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.load_or_create_secret(name, fresh).await,
            AnyStore::Postgres(p) => p.load_or_create_secret(name, fresh).await,
        }
    }

    async fn load_runtime_config(&self) -> Result<RuntimeConfig, StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.load_runtime_config().await,
            AnyStore::Postgres(p) => p.load_runtime_config().await,
        }
    }

    async fn set_runtime_config(&self, cfg: &RuntimeConfig) -> Result<(), StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.set_runtime_config(cfg).await,
            AnyStore::Postgres(p) => p.set_runtime_config(cfg).await,
        }
    }

    async fn rename_library(&self, wire_id: &str, new_name: &str) -> Result<u64, StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.rename_library(wire_id, new_name).await,
            AnyStore::Postgres(p) => p.rename_library(wire_id, new_name).await,
        }
    }

    async fn load_named_config(&self, key: &str) -> Result<Option<String>, StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.load_named_config(key).await,
            AnyStore::Postgres(p) => p.load_named_config(key).await,
        }
    }

    async fn set_named_config(&self, key: &str, value: &str) -> Result<(), StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.set_named_config(key, value).await,
            AnyStore::Postgres(p) => p.set_named_config(key, value).await,
        }
    }

    async fn distinct_series_keys(&self) -> Result<Vec<(Option<String>, String)>, StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.distinct_series_keys().await,
            AnyStore::Postgres(p) => p.distinct_series_keys().await,
        }
    }

    async fn distinct_season_keys(&self) -> Result<Vec<(Option<String>, String, i64)>, StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.distinct_season_keys().await,
            AnyStore::Postgres(p) => p.distinct_season_keys().await,
        }
    }

    async fn distinct_artist_names(&self) -> Result<Vec<String>, StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.distinct_artist_names().await,
            AnyStore::Postgres(p) => p.distinct_artist_names().await,
        }
    }

    async fn distinct_album_names(&self) -> Result<Vec<String>, StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.distinct_album_names().await,
            AnyStore::Postgres(p) => p.distinct_album_names().await,
        }
    }

    async fn distinct_genre_fields(&self) -> Result<Vec<String>, StoreError> {
        match self {
            AnyStore::Sqlite(s) => s.distinct_genre_fields().await,
            AnyStore::Postgres(p) => p.distinct_genre_fields().await,
        }
    }
}

// ---------------------------------------------------------------------
// MediaStore
// ---------------------------------------------------------------------
impl MediaStore for AnyStore {
    async fn get(&self, id: MediaId) -> DomainResult<MediaItem> {
        timed("get_item", async {
            match self {
                AnyStore::Sqlite(s) => MediaStore::get(s, id).await,
                AnyStore::Postgres(p) => MediaStore::get(p, id).await,
            }
        })
        .await
    }

    async fn get_many(&self, ids: &[MediaId]) -> DomainResult<Vec<MediaItem>> {
        timed("get_items_by_ids", async {
            match self {
                AnyStore::Sqlite(s) => MediaStore::get_many(s, ids).await,
                AnyStore::Postgres(p) => MediaStore::get_many(p, ids).await,
            }
        })
        .await
    }

    async fn put(&self, item: MediaItem) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.put(item).await,
            AnyStore::Postgres(p) => p.put(item).await,
        }
    }

    async fn put_batch(&self, items: &[MediaItem]) -> DomainResult<()> {
        timed("put_batch", async {
            match self {
                AnyStore::Sqlite(s) => s.put_batch(items).await,
                AnyStore::Postgres(p) => p.put_batch(items).await,
            }
        })
        .await
    }

    async fn list(&self) -> DomainResult<Vec<MediaItem>> {
        timed("list", async {
            match self {
                AnyStore::Sqlite(s) => MediaStore::list(s).await,
                AnyStore::Postgres(p) => MediaStore::list(p).await,
            }
        })
        .await
    }

    async fn query(&self, q: &MediaQuery) -> DomainResult<(Vec<MediaItem>, u64)> {
        timed("query_items", async {
            match self {
                AnyStore::Sqlite(s) => s.query(q).await,
                AnyStore::Postgres(p) => p.query(q).await,
            }
        })
        .await
    }

    async fn query_shallow(&self, q: &MediaQuery) -> DomainResult<(Vec<MediaItem>, u64)> {
        timed("query_items_shallow", async {
            match self {
                AnyStore::Sqlite(s) => s.query_shallow(q).await,
                AnyStore::Postgres(p) => p.query_shallow(q).await,
            }
        })
        .await
    }

    async fn query_ids(&self, q: &MediaQuery) -> DomainResult<Vec<MediaId>> {
        timed("query_item_ids", async {
            match self {
                AnyStore::Sqlite(s) => s.query_ids(q).await,
                AnyStore::Postgres(p) => p.query_ids(q).await,
            }
        })
        .await
    }

    async fn search(&self, q: &SearchQuery) -> DomainResult<(Vec<MediaItem>, u64)> {
        timed("search_items", async {
            match self {
                AnyStore::Sqlite(s) => s.search(q).await,
                AnyStore::Postgres(p) => p.search(q).await,
            }
        })
        .await
    }

    async fn facets(
        &self,
        base: &MediaQuery,
        req: &pharos_core::FacetRequest,
    ) -> DomainResult<MediaFacets> {
        match self {
            AnyStore::Sqlite(s) => s.facets(base, req).await,
            AnyStore::Postgres(p) => p.facets(base, req).await,
        }
    }

    async fn id_at_path(&self, path: &std::path::Path) -> DomainResult<Option<MediaId>> {
        match self {
            AnyStore::Sqlite(s) => s.id_at_path(path).await,
            AnyStore::Postgres(p) => p.id_at_path(path).await,
        }
    }

    async fn scan_state(&self, id: MediaId) -> DomainResult<Option<ScanState>> {
        match self {
            AnyStore::Sqlite(s) => s.scan_state(id).await,
            AnyStore::Postgres(p) => p.scan_state(id).await,
        }
    }

    async fn alternate_sources(
        &self,
        id: MediaId,
    ) -> DomainResult<Vec<pharos_core::AlternateMediaSource>> {
        match self {
            AnyStore::Sqlite(s) => s.alternate_sources(id).await,
            AnyStore::Postgres(p) => p.alternate_sources(id).await,
        }
    }

    async fn put_audio_analysis(
        &self,
        id: MediaId,
        analysis: pharos_core::AudioAnalysis,
        signature: (i64, u64),
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.put_audio_analysis(id, analysis, signature).await,
            AnyStore::Postgres(p) => p.put_audio_analysis(id, analysis, signature).await,
        }
    }

    async fn put_picture_check(
        &self,
        id: MediaId,
        check: pharos_core::PictureCheck,
        signature: (i64, u64),
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.put_picture_check(id, check, signature).await,
            AnyStore::Postgres(p) => p.put_picture_check(id, check, signature).await,
        }
    }

    async fn begin_scan(&self, root: &std::path::Path) -> DomainResult<i64> {
        match self {
            AnyStore::Sqlite(s) => s.begin_scan(root).await,
            AnyStore::Postgres(p) => p.begin_scan(root).await,
        }
    }

    async fn mark_seen(
        &self,
        id: MediaId,
        scan_id: i64,
        mtime: i64,
        size: u64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.mark_seen(id, scan_id, mtime, size).await,
            AnyStore::Postgres(p) => p.mark_seen(id, scan_id, mtime, size).await,
        }
    }

    async fn mark_seen_batch(
        &self,
        items: &[(MediaId, i64, u64)],
        scan_id: i64,
    ) -> DomainResult<()> {
        timed("mark_seen_batch", async {
            match self {
                AnyStore::Sqlite(s) => s.mark_seen_batch(items, scan_id).await,
                AnyStore::Postgres(p) => p.mark_seen_batch(items, scan_id).await,
            }
        })
        .await
    }

    async fn mark_for_reprobe(&self, id: MediaId, scan_id: i64) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.mark_for_reprobe(id, scan_id).await,
            AnyStore::Postgres(p) => p.mark_for_reprobe(id, scan_id).await,
        }
    }

    async fn keep_seen(&self, id: MediaId, scan_id: i64) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.keep_seen(id, scan_id).await,
            AnyStore::Postgres(p) => p.keep_seen(id, scan_id).await,
        }
    }

    async fn sweep_would_abort(&self, scan_id: i64, root_prefix: &str) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.sweep_would_abort(scan_id, root_prefix).await,
            AnyStore::Postgres(p) => p.sweep_would_abort(scan_id, root_prefix).await,
        }
    }

    async fn sweep_unseen(&self, scan_id: i64, root_prefix: &str) -> DomainResult<Vec<MediaId>> {
        match self {
            AnyStore::Sqlite(s) => s.sweep_unseen(scan_id, root_prefix).await,
            AnyStore::Postgres(p) => p.sweep_unseen(scan_id, root_prefix).await,
        }
    }

    async fn finish_scan(
        &self,
        scan_id: i64,
        items_seen: i64,
        items_swept: i64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.finish_scan(scan_id, items_seen, items_swept).await,
            AnyStore::Postgres(p) => p.finish_scan(scan_id, items_seen, items_swept).await,
        }
    }

    async fn find_by_fp(&self, fp: Fingerprint) -> DomainResult<Option<MediaItem>> {
        match self {
            AnyStore::Sqlite(s) => s.find_by_fp(fp).await,
            AnyStore::Postgres(p) => p.find_by_fp(fp).await,
        }
    }

    async fn set_fingerprint(&self, id: MediaId, fp: Fingerprint) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.set_fingerprint(id, fp).await,
            AnyStore::Postgres(p) => p.set_fingerprint(id, fp).await,
        }
    }

    async fn mark_extra(
        &self,
        id: MediaId,
        was: &pharos_core::ListedRow,
        title: &str,
        extra: &pharos_core::ExtraOf,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.mark_extra(id, was, title, extra).await,
            AnyStore::Postgres(p) => p.mark_extra(id, was, title, extra).await,
        }
    }

    async fn rebind_path_if_extra_is(
        &self,
        id: MediaId,
        new_path: &std::path::Path,
        was: Option<&pharos_core::ExtraOf>,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.rebind_path_if_extra_is(id, new_path, was).await,
            AnyStore::Postgres(p) => p.rebind_path_if_extra_is(id, new_path, was).await,
        }
    }

    async fn rebind_path_for_reprobe(
        &self,
        id: MediaId,
        new_path: &std::path::Path,
        scan_id: i64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.rebind_path_for_reprobe(id, new_path, scan_id).await,
            AnyStore::Postgres(p) => p.rebind_path_for_reprobe(id, new_path, scan_id).await,
        }
    }

    async fn rebind_path(&self, id: MediaId, new_path: &std::path::Path) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.rebind_path(id, new_path).await,
            AnyStore::Postgres(p) => p.rebind_path(id, new_path).await,
        }
    }

    async fn annotations_left_out(&self, from: MediaId, into: &[MediaId]) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.annotations_left_out(from, into).await,
            AnyStore::Postgres(p) => p.annotations_left_out(from, into).await,
        }
    }

    async fn retire_folded_copy(
        &self,
        from: MediaId,
        into: &[(MediaId, pharos_core::FoldResume)],
    ) -> DomainResult<pharos_core::RetiredCopy> {
        match self {
            AnyStore::Sqlite(s) => s.retire_folded_copy(from, into).await,
            AnyStore::Postgres(p) => p.retire_folded_copy(from, into).await,
        }
    }

    async fn merge_user_data(
        &self,
        from: MediaId,
        into: MediaId,
        resume: pharos_core::FoldResume,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.merge_user_data(from, into, resume).await,
            AnyStore::Postgres(p) => p.merge_user_data(from, into, resume).await,
        }
    }

    async fn set_artwork(
        &self,
        item_id: MediaId,
        role: &str,
        source: &str,
        locator: &str,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.set_artwork(item_id, role, source, locator).await,
            AnyStore::Postgres(p) => p.set_artwork(item_id, role, source, locator).await,
        }
    }

    async fn bump_art_version(&self, item_id: MediaId) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.bump_art_version(item_id).await,
            AnyStore::Postgres(p) => p.bump_art_version(item_id).await,
        }
    }

    async fn artwork_for(&self, item_id: MediaId) -> DomainResult<Vec<(String, String, String)>> {
        timed("artwork_for", async {
            match self {
                AnyStore::Sqlite(s) => s.artwork_for(item_id).await,
                AnyStore::Postgres(p) => p.artwork_for(item_id).await,
            }
        })
        .await
    }

    async fn set_item_match(
        &self,
        item_id: MediaId,
        provider: &str,
        external_id: &str,
        source: &str,
        confidence: Option<f32>,
        refreshed_at: i64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => {
                s.set_item_match(
                    item_id,
                    provider,
                    external_id,
                    source,
                    confidence,
                    refreshed_at,
                )
                .await
            }
            AnyStore::Postgres(p) => {
                p.set_item_match(
                    item_id,
                    provider,
                    external_id,
                    source,
                    confidence,
                    refreshed_at,
                )
                .await
            }
        }
    }

    async fn items_needing_match(
        &self,
        limit: i64,
        ttl_cutoff: i64,
    ) -> DomainResult<Vec<MediaItem>> {
        match self {
            AnyStore::Sqlite(s) => s.items_needing_match(limit, ttl_cutoff).await,
            AnyStore::Postgres(p) => p.items_needing_match(limit, ttl_cutoff).await,
        }
    }

    async fn clear_provider_artwork(&self, provider: &str) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.clear_provider_artwork(provider).await,
            AnyStore::Postgres(p) => p.clear_provider_artwork(provider).await,
        }
    }

    async fn servable_artwork_page(
        &self,
        after: Option<(MediaId, String)>,
        limit: i64,
    ) -> DomainResult<Vec<pharos_core::ArtworkRow>> {
        match self {
            AnyStore::Sqlite(s) => s.servable_artwork_page(after, limit).await,
            AnyStore::Postgres(p) => p.servable_artwork_page(after, limit).await,
        }
    }

    async fn remove_dead_artwork(
        &self,
        item_id: MediaId,
        role: &str,
        readmit: bool,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.remove_dead_artwork(item_id, role, readmit).await,
            AnyStore::Postgres(p) => p.remove_dead_artwork(item_id, role, readmit).await,
        }
    }

    async fn audio_items_needing_art(
        &self,
        limit: i64,
        ttl_cutoff: i64,
        current_miss_marker: &str,
    ) -> DomainResult<Vec<MediaItem>> {
        match self {
            AnyStore::Sqlite(s) => {
                s.audio_items_needing_art(limit, ttl_cutoff, current_miss_marker)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.audio_items_needing_art(limit, ttl_cutoff, current_miss_marker)
                    .await
            }
        }
    }

    async fn item_entity_counts(&self, item_id: MediaId) -> DomainResult<EntityCounts> {
        match self {
            AnyStore::Sqlite(s) => s.item_entity_counts(item_id).await,
            AnyStore::Postgres(p) => p.item_entity_counts(item_id).await,
        }
    }
}

// ---------------------------------------------------------------------
// MediaSegmentStore (T86 / ADR-0018)
// ---------------------------------------------------------------------
impl pharos_core::MediaSegmentStore for AnyStore {
    async fn set_media_segments(
        &self,
        item_id: MediaId,
        segments: &[pharos_core::DetectedSegment],
        schema_version: i64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => {
                s.set_media_segments(item_id, segments, schema_version)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.set_media_segments(item_id, segments, schema_version)
                    .await
            }
        }
    }
    async fn media_segments_for(
        &self,
        item_id: MediaId,
    ) -> DomainResult<Vec<pharos_core::DetectedSegment>> {
        match self {
            AnyStore::Sqlite(s) => s.media_segments_for(item_id).await,
            AnyStore::Postgres(p) => p.media_segments_for(item_id).await,
        }
    }
    async fn set_episode_fingerprint(
        &self,
        item_id: MediaId,
        kind: pharos_core::FingerprintKind,
        points: &[u32],
        schema_version: i64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => {
                s.set_episode_fingerprint(item_id, kind, points, schema_version)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.set_episode_fingerprint(item_id, kind, points, schema_version)
                    .await
            }
        }
    }
    async fn episode_fingerprint_for(
        &self,
        item_id: MediaId,
        kind: pharos_core::FingerprintKind,
        schema_version: i64,
    ) -> DomainResult<Option<Vec<u32>>> {
        match self {
            AnyStore::Sqlite(s) => {
                s.episode_fingerprint_for(item_id, kind, schema_version)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.episode_fingerprint_for(item_id, kind, schema_version)
                    .await
            }
        }
    }
    async fn set_segment_scan(&self, item_id: MediaId, schema_version: i64) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.set_segment_scan(item_id, schema_version).await,
            AnyStore::Postgres(p) => p.set_segment_scan(item_id, schema_version).await,
        }
    }
    async fn segment_scan_version(&self, item_id: MediaId) -> DomainResult<Option<i64>> {
        match self {
            AnyStore::Sqlite(s) => s.segment_scan_version(item_id).await,
            AnyStore::Postgres(p) => p.segment_scan_version(item_id).await,
        }
    }
    async fn snapshot_media_segments(&self, label: &str) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.snapshot_media_segments(label).await,
            AnyStore::Postgres(p) => p.snapshot_media_segments(label).await,
        }
    }
}

// ---------------------------------------------------------------------
// GenreStore
// ---------------------------------------------------------------------
impl GenreStore for AnyStore {
    async fn upsert_genre(&self, name: &str) -> DomainResult<i64> {
        match self {
            AnyStore::Sqlite(s) => s.upsert_genre(name).await,
            AnyStore::Postgres(p) => p.upsert_genre(name).await,
        }
    }

    async fn link_item_genres(&self, item: MediaId, names: &[String]) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.link_item_genres(item, names).await,
            AnyStore::Postgres(p) => p.link_item_genres(item, names).await,
        }
    }

    async fn genres_with_counts(&self) -> DomainResult<Vec<GenreCount>> {
        match self {
            AnyStore::Sqlite(s) => s.genres_with_counts().await,
            AnyStore::Postgres(p) => p.genres_with_counts().await,
        }
    }

    async fn item_ids_for_genre(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        match self {
            AnyStore::Sqlite(s) => s.item_ids_for_genre(wire_id).await,
            AnyStore::Postgres(p) => p.item_ids_for_genre(wire_id).await,
        }
    }

    async fn item_genre_names(&self, item: MediaId) -> DomainResult<Vec<String>> {
        match self {
            AnyStore::Sqlite(s) => s.item_genre_names(item).await,
            AnyStore::Postgres(p) => p.item_genre_names(item).await,
        }
    }

    async fn backfill_genres(&self) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.backfill_genres().await,
            AnyStore::Postgres(p) => p.backfill_genres().await,
        }
    }
}

// ---------------------------------------------------------------------
// MetadataTranslationStore
// ---------------------------------------------------------------------
impl pharos_core::MetadataTranslationStore for AnyStore {
    async fn upsert_translations(
        &self,
        owner: &pharos_core::TranslationOwner,
        texts: &[pharos_core::LocalizedText],
        fetched_at: i64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.upsert_translations(owner, texts, fetched_at).await,
            AnyStore::Postgres(p) => p.upsert_translations(owner, texts, fetched_at).await,
        }
    }

    async fn translations_for(
        &self,
        owners: &[pharos_core::TranslationOwner],
        languages: &[String],
        with_original: bool,
    ) -> DomainResult<Vec<(pharos_core::TranslationOwner, pharos_core::LocalizedText)>> {
        match self {
            AnyStore::Sqlite(s) => s.translations_for(owners, languages, with_original).await,
            AnyStore::Postgres(p) => p.translations_for(owners, languages, with_original).await,
        }
    }

    async fn translation_gaps(
        &self,
        provider: &str,
        language: &str,
        missing_cutoff: i64,
        limit: i64,
    ) -> DomainResult<Vec<pharos_core::TranslationGap>> {
        match self {
            AnyStore::Sqlite(s) => {
                s.translation_gaps(provider, language, missing_cutoff, limit)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.translation_gaps(provider, language, missing_cutoff, limit)
                    .await
            }
        }
    }

    async fn delete_translations(
        &self,
        owner: &pharos_core::TranslationOwner,
    ) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.delete_translations(owner).await,
            AnyStore::Postgres(p) => p.delete_translations(owner).await,
        }
    }
}

// ---------------------------------------------------------------------
// MetadataEditStore
// ---------------------------------------------------------------------
impl pharos_core::MetadataEditStore for AnyStore {
    async fn edit_metadata(
        &self,
        target: &pharos_core::EditTarget,
        edit: &pharos_core::MetadataEdit,
    ) -> DomainResult<pharos_core::LockedFields> {
        match self {
            AnyStore::Sqlite(s) => s.edit_metadata(target, edit).await,
            AnyStore::Postgres(p) => p.edit_metadata(target, edit).await,
        }
    }

    async fn stored_sort_name(&self, id: pharos_core::MediaId) -> DomainResult<Option<String>> {
        match self {
            AnyStore::Sqlite(s) => s.stored_sort_name(id).await,
            AnyStore::Postgres(p) => p.stored_sort_name(id).await,
        }
    }
}

// ---------------------------------------------------------------------
// RatingsStore
// ---------------------------------------------------------------------
impl pharos_core::RatingsStore for AnyStore {
    async fn needing_ratings(
        &self,
        limit: i64,
        ttl_cutoff: i64,
    ) -> DomainResult<Vec<pharos_core::RatingsSubject>> {
        match self {
            AnyStore::Sqlite(s) => s.needing_ratings(limit, ttl_cutoff).await,
            AnyStore::Postgres(p) => p.needing_ratings(limit, ttl_cutoff).await,
        }
    }

    async fn set_ratings(
        &self,
        target: &pharos_core::RatingsTarget,
        ratings: pharos_core::ExternalRatings,
        fetched_at: i64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.set_ratings(target, ratings, fetched_at).await,
            AnyStore::Postgres(p) => p.set_ratings(target, ratings, fetched_at).await,
        }
    }
}

// ---------------------------------------------------------------------
// ReaderPasswordStore
// ---------------------------------------------------------------------
impl ReaderPasswordStore for AnyStore {
    async fn create_reader_password(
        &self,
        record: pharos_core::ReaderPasswordRecord,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.create_reader_password(record).await,
            AnyStore::Postgres(p) => p.create_reader_password(record).await,
        }
    }

    async fn reader_passwords_for(
        &self,
        user: UserId,
    ) -> DomainResult<Vec<pharos_core::ReaderPassword>> {
        match self {
            AnyStore::Sqlite(s) => s.reader_passwords_for(user).await,
            AnyStore::Postgres(p) => p.reader_passwords_for(user).await,
        }
    }

    async fn reader_password(
        &self,
        id: &pharos_core::ReaderPasswordId,
    ) -> DomainResult<Option<pharos_core::ReaderPasswordRecord>> {
        match self {
            AnyStore::Sqlite(s) => s.reader_password(id).await,
            AnyStore::Postgres(p) => p.reader_password(id).await,
        }
    }

    async fn revoke_reader_password(
        &self,
        user: UserId,
        id: &pharos_core::ReaderPasswordId,
        at: i64,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.revoke_reader_password(user, id, at).await,
            AnyStore::Postgres(p) => p.revoke_reader_password(user, id, at).await,
        }
    }

    async fn touch_reader_password(
        &self,
        id: &pharos_core::ReaderPasswordId,
        at: i64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.touch_reader_password(id, at).await,
            AnyStore::Postgres(p) => p.touch_reader_password(id, at).await,
        }
    }

    async fn prune_revoked_reader_passwords(&self, user: UserId, before: i64) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.prune_revoked_reader_passwords(user, before).await,
            AnyStore::Postgres(p) => p.prune_revoked_reader_passwords(user, before).await,
        }
    }
}

// ---------------------------------------------------------------------
// LyricsFlagStore
// ---------------------------------------------------------------------

impl pharos_core::LyricsFlagStore for AnyStore {
    async fn flag_lyrics(
        &self,
        item: MediaId,
        user: pharos_core::UserId,
        reason: pharos_core::LyricsFlagReason,
        at: i64,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.flag_lyrics(item, user, reason, at).await,
            AnyStore::Postgres(p) => p.flag_lyrics(item, user, reason, at).await,
        }
    }

    async fn lyrics_flags(&self) -> DomainResult<Vec<pharos_core::LyricsFlagRow>> {
        match self {
            AnyStore::Sqlite(s) => s.lyrics_flags().await,
            AnyStore::Postgres(p) => p.lyrics_flags().await,
        }
    }

    async fn clear_lyrics_flags(&self, item: MediaId) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.clear_lyrics_flags(item).await,
            AnyStore::Postgres(p) => p.clear_lyrics_flags(item).await,
        }
    }
}

// ---------------------------------------------------------------------
// GuestPassStore
// ---------------------------------------------------------------------
impl pharos_core::GuestPassStore for AnyStore {
    async fn insert_guest_pass(&self, record: pharos_core::GuestPassRecord) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.insert_guest_pass(record).await,
            AnyStore::Postgres(p) => p.insert_guest_pass(record).await,
        }
    }

    async fn guest_pass(
        &self,
        id: pharos_core::GuestPassId,
    ) -> DomainResult<Option<pharos_core::GuestPassRecord>> {
        match self {
            AnyStore::Sqlite(s) => s.guest_pass(id).await,
            AnyStore::Postgres(p) => p.guest_pass(id).await,
        }
    }

    async fn guest_passes_for_group(
        &self,
        group_id: &str,
    ) -> DomainResult<Vec<pharos_core::GuestPassRecord>> {
        match self {
            AnyStore::Sqlite(s) => s.guest_passes_for_group(group_id).await,
            AnyStore::Postgres(p) => p.guest_passes_for_group(group_id).await,
        }
    }

    async fn unrevoked_guest_passes(&self) -> DomainResult<Vec<pharos_core::GuestPassRecord>> {
        match self {
            AnyStore::Sqlite(s) => s.unrevoked_guest_passes().await,
            AnyStore::Postgres(p) => p.unrevoked_guest_passes().await,
        }
    }

    async fn count_guest_passes_minted_since(
        &self,
        minter: UserId,
        since: i64,
    ) -> DomainResult<u32> {
        match self {
            AnyStore::Sqlite(s) => s.count_guest_passes_minted_since(minter, since).await,
            AnyStore::Postgres(p) => p.count_guest_passes_minted_since(minter, since).await,
        }
    }

    async fn record_guest_pass_failure(
        &self,
        id: pharos_core::GuestPassId,
    ) -> DomainResult<Option<i32>> {
        match self {
            AnyStore::Sqlite(s) => s.record_guest_pass_failure(id).await,
            AnyStore::Postgres(p) => p.record_guest_pass_failure(id).await,
        }
    }

    async fn redeem_guest_pass(
        &self,
        id: pharos_core::GuestPassId,
        at: i64,
        device_id: &str,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.redeem_guest_pass(id, at, device_id).await,
            AnyStore::Postgres(p) => p.redeem_guest_pass(id, at, device_id).await,
        }
    }

    async fn revoke_guest_pass(
        &self,
        id: pharos_core::GuestPassId,
        at: i64,
        cause: &str,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.revoke_guest_pass(id, at, cause).await,
            AnyStore::Postgres(p) => p.revoke_guest_pass(id, at, cause).await,
        }
    }

    async fn prune_guest_passes(&self, before: i64) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.prune_guest_passes(before).await,
            AnyStore::Postgres(p) => p.prune_guest_passes(before).await,
        }
    }
}

// ---------------------------------------------------------------------
// SubtitleStylingStore
// ---------------------------------------------------------------------
impl pharos_core::SubtitleStylingStore for AnyStore {
    async fn put_subtitle_styling(&self, row: pharos_core::SubtitleStyling) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.put_subtitle_styling(row).await,
            AnyStore::Postgres(p) => p.put_subtitle_styling(row).await,
        }
    }

    async fn subtitle_styling(
        &self,
        item: MediaId,
    ) -> DomainResult<Option<pharos_core::SubtitleStyling>> {
        match self {
            AnyStore::Sqlite(s) => s.subtitle_styling(item).await,
            AnyStore::Postgres(p) => p.subtitle_styling(item).await,
        }
    }

    async fn subtitle_styling_index(&self) -> DomainResult<Vec<pharos_core::SubtitleStyling>> {
        match self {
            AnyStore::Sqlite(s) => s.subtitle_styling_index().await,
            AnyStore::Postgres(p) => p.subtitle_styling_index().await,
        }
    }

    async fn put_subtitle_signals(&self, row: pharos_core::SubtitleSignalsRow) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.put_subtitle_signals(row).await,
            AnyStore::Postgres(p) => p.put_subtitle_signals(row).await,
        }
    }

    async fn subtitle_signals(
        &self,
        item: MediaId,
    ) -> DomainResult<Option<pharos_core::SubtitleSignalsRow>> {
        match self {
            AnyStore::Sqlite(s) => s.subtitle_signals(item).await,
            AnyStore::Postgres(p) => p.subtitle_signals(item).await,
        }
    }
}

// ---------------------------------------------------------------------
// SubtitleCheckStore
// ---------------------------------------------------------------------
impl pharos_core::SubtitleCheckStore for AnyStore {
    async fn put_subtitle_check(&self, row: pharos_core::SubtitleCheckRow) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.put_subtitle_check(row).await,
            AnyStore::Postgres(p) => p.put_subtitle_check(row).await,
        }
    }

    async fn subtitle_checks(
        &self,
        item: MediaId,
    ) -> DomainResult<Vec<pharos_core::SubtitleCheckRow>> {
        match self {
            AnyStore::Sqlite(s) => s.subtitle_checks(item).await,
            AnyStore::Postgres(p) => p.subtitle_checks(item).await,
        }
    }

    async fn subtitle_check_index(&self) -> DomainResult<Vec<pharos_core::SubtitleCheckRow>> {
        match self {
            AnyStore::Sqlite(s) => s.subtitle_check_index().await,
            AnyStore::Postgres(p) => p.subtitle_check_index().await,
        }
    }
}

// ---------------------------------------------------------------------
// SeriesMetadataStore
// ---------------------------------------------------------------------
impl SeriesMetadataStore for AnyStore {
    async fn series_needing_match(
        &self,
        limit: i64,
        ttl_cutoff: i64,
    ) -> DomainResult<Vec<SeriesMatchCandidate>> {
        match self {
            AnyStore::Sqlite(s) => s.series_needing_match(limit, ttl_cutoff).await,
            AnyStore::Postgres(p) => p.series_needing_match(limit, ttl_cutoff).await,
        }
    }

    async fn readmit_searched_tv(&self) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.readmit_searched_tv().await,
            AnyStore::Postgres(p) => p.readmit_searched_tv().await,
        }
    }

    async fn upsert_series_metadata(&self, meta: SeriesMetadata) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.upsert_series_metadata(meta).await,
            AnyStore::Postgres(p) => p.upsert_series_metadata(meta).await,
        }
    }

    async fn series_metadata_by_keys(
        &self,
        keys: &[String],
    ) -> DomainResult<std::collections::HashMap<String, SeriesMetadata>> {
        match self {
            AnyStore::Sqlite(s) => s.series_metadata_by_keys(keys).await,
            AnyStore::Postgres(p) => p.series_metadata_by_keys(keys).await,
        }
    }
}

// ---------------------------------------------------------------------
// SeriesIdentityStore
// ---------------------------------------------------------------------
impl SeriesIdentityStore for AnyStore {
    async fn series_overrides(&self, folders: &[String]) -> DomainResult<Vec<SeriesOverride>> {
        match self {
            AnyStore::Sqlite(s) => s.series_overrides(folders).await,
            AnyStore::Postgres(p) => p.series_overrides(folders).await,
        }
    }

    async fn insert_series_override(&self, o: SeriesOverride) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.insert_series_override(o).await,
            AnyStore::Postgres(p) => p.insert_series_override(o).await,
        }
    }

    async fn series_identity_rows(
        &self,
        root_prefix: &str,
    ) -> DomainResult<Vec<SeriesIdentityRow>> {
        match self {
            AnyStore::Sqlite(s) => s.series_identity_rows(root_prefix).await,
            AnyStore::Postgres(p) => p.series_identity_rows(root_prefix).await,
        }
    }

    async fn set_series_keys(&self, updates: &[SeriesKeyUpdate]) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.set_series_keys(updates).await,
            AnyStore::Postgres(p) => p.set_series_keys(updates).await,
        }
    }

    async fn series_episodes(&self, series_key: &str) -> DomainResult<Vec<SeriesEpisodeRow>> {
        match self {
            AnyStore::Sqlite(s) => s.series_episodes(series_key).await,
            AnyStore::Postgres(p) => p.series_episodes(series_key).await,
        }
    }

    async fn series_premiere_years(
        &self,
        keys: &[String],
    ) -> DomainResult<std::collections::HashMap<String, u32>> {
        match self {
            AnyStore::Sqlite(s) => s.series_premiere_years(keys).await,
            AnyStore::Postgres(p) => p.series_premiere_years(keys).await,
        }
    }

    async fn ambiguous_series(
        &self,
        keys: &[String],
    ) -> DomainResult<std::collections::HashSet<String>> {
        match self {
            AnyStore::Sqlite(s) => s.ambiguous_series(keys).await,
            AnyStore::Postgres(p) => p.ambiguous_series(keys).await,
        }
    }

    async fn mark_series_reconcile(&self, series_key: &str, at: i64) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.mark_series_reconcile(series_key, at).await,
            AnyStore::Postgres(p) => p.mark_series_reconcile(series_key, at).await,
        }
    }

    async fn mark_reconcile_items(&self, ids: &[MediaId], at: i64) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.mark_reconcile_items(ids, at).await,
            AnyStore::Postgres(p) => p.mark_reconcile_items(ids, at).await,
        }
    }

    async fn mark_reconcile_paths(&self, paths: &[String], at: i64) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.mark_reconcile_paths(paths, at).await,
            AnyStore::Postgres(p) => p.mark_reconcile_paths(paths, at).await,
        }
    }

    async fn series_reconcile_pending(&self, limit: i64) -> DomainResult<Vec<(MediaId, i64)>> {
        match self {
            AnyStore::Sqlite(s) => s.series_reconcile_pending(limit).await,
            AnyStore::Postgres(p) => p.series_reconcile_pending(limit).await,
        }
    }

    async fn clear_series_reconcile(&self, id: MediaId, at: i64) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.clear_series_reconcile(id, at).await,
            AnyStore::Postgres(p) => p.clear_series_reconcile(id, at).await,
        }
    }

    async fn readmit_series(&self, keys: &[String]) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.readmit_series(keys).await,
            AnyStore::Postgres(p) => p.readmit_series(keys).await,
        }
    }

    async fn delete_provider_artwork(&self, id: MediaId) -> DomainResult<Vec<(String, String)>> {
        match self {
            AnyStore::Sqlite(s) => s.delete_provider_artwork(id).await,
            AnyStore::Postgres(p) => p.delete_provider_artwork(id).await,
        }
    }

    async fn all_series_overrides(&self) -> DomainResult<Vec<SeriesOverride>> {
        match self {
            AnyStore::Sqlite(s) => s.all_series_overrides().await,
            AnyStore::Postgres(p) => p.all_series_overrides().await,
        }
    }

    async fn replace_admin_override(&self, o: SeriesOverride) -> DomainResult<i64> {
        match self {
            AnyStore::Sqlite(s) => s.replace_admin_override(o).await,
            AnyStore::Postgres(p) => p.replace_admin_override(o).await,
        }
    }

    async fn delete_series_override(&self, id: i64) -> DomainResult<Option<SeriesOverride>> {
        match self {
            AnyStore::Sqlite(s) => s.delete_series_override(id).await,
            AnyStore::Postgres(p) => p.delete_series_override(id).await,
        }
    }

    async fn flagged_series_keys(&self) -> DomainResult<Vec<String>> {
        match self {
            AnyStore::Sqlite(s) => s.flagged_series_keys().await,
            AnyStore::Postgres(p) => p.flagged_series_keys().await,
        }
    }

    async fn clear_manual_matches(&self, ids: &[MediaId]) -> DomainResult<Vec<(MediaId, String)>> {
        match self {
            AnyStore::Sqlite(s) => s.clear_manual_matches(ids).await,
            AnyStore::Postgres(p) => p.clear_manual_matches(ids).await,
        }
    }
}

// ---------------------------------------------------------------------
// PersonStore
// ---------------------------------------------------------------------
impl PersonStore for AnyStore {
    async fn upsert_person(
        &self,
        name: &str,
        sort_name: Option<&str>,
        provider_ids: Option<&str>,
        thumb_url: Option<&str>,
    ) -> DomainResult<i64> {
        match self {
            AnyStore::Sqlite(s) => {
                s.upsert_person(name, sort_name, provider_ids, thumb_url)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.upsert_person(name, sort_name, provider_ids, thumb_url)
                    .await
            }
        }
    }

    async fn link_item_people(&self, item: MediaId, people: &[PersonRef]) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.link_item_people(item, people).await,
            AnyStore::Postgres(p) => p.link_item_people(item, people).await,
        }
    }

    async fn people_with_counts(&self) -> DomainResult<Vec<PersonCount>> {
        timed("people_with_counts", async {
            match self {
                AnyStore::Sqlite(s) => s.people_with_counts().await,
                AnyStore::Postgres(p) => p.people_with_counts().await,
            }
        })
        .await
    }

    async fn person_by_wire_id(&self, wire_id: &str) -> DomainResult<Option<Person>> {
        match self {
            AnyStore::Sqlite(s) => s.person_by_wire_id(wire_id).await,
            AnyStore::Postgres(p) => p.person_by_wire_id(wire_id).await,
        }
    }

    async fn people_needing_images(&self, limit: i64) -> DomainResult<Vec<Person>> {
        match self {
            AnyStore::Sqlite(s) => s.people_needing_images(limit).await,
            AnyStore::Postgres(p) => p.people_needing_images(limit).await,
        }
    }

    async fn item_ids_for_person(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        match self {
            AnyStore::Sqlite(s) => s.item_ids_for_person(wire_id).await,
            AnyStore::Postgres(p) => p.item_ids_for_person(wire_id).await,
        }
    }

    async fn people_for_item(&self, item: MediaId) -> DomainResult<Vec<ItemPerson>> {
        timed("people_for_item", async {
            match self {
                AnyStore::Sqlite(s) => s.people_for_item(item).await,
                AnyStore::Postgres(p) => p.people_for_item(item).await,
            }
        })
        .await
    }

    async fn actor_credits_for_items(
        &self,
        items: &[MediaId],
    ) -> DomainResult<Vec<(MediaId, ItemPerson)>> {
        match self {
            AnyStore::Sqlite(s) => s.actor_credits_for_items(items).await,
            AnyStore::Postgres(p) => p.actor_credits_for_items(items).await,
        }
    }

    async fn credits_for_person(&self, wire_id: &str) -> DomainResult<Vec<(MediaId, ItemPerson)>> {
        match self {
            AnyStore::Sqlite(s) => s.credits_for_person(wire_id).await,
            AnyStore::Postgres(p) => p.credits_for_person(wire_id).await,
        }
    }

    async fn actors_named(&self, words: &[String], limit: u32) -> DomainResult<Vec<Person>> {
        match self {
            AnyStore::Sqlite(s) => s.actors_named(words, limit).await,
            AnyStore::Postgres(p) => p.actors_named(words, limit).await,
        }
    }

    async fn person_details(&self, wire_id: &str) -> DomainResult<Option<PersonDetails>> {
        match self {
            AnyStore::Sqlite(s) => s.person_details(wire_id).await,
            AnyStore::Postgres(p) => p.person_details(wire_id).await,
        }
    }

    async fn put_person_details(&self, wire_id: &str, details: &PersonDetails) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.put_person_details(wire_id, details).await,
            AnyStore::Postgres(p) => p.put_person_details(wire_id, details).await,
        }
    }
}

// ---------------------------------------------------------------------
// StudioStore
// ---------------------------------------------------------------------
impl StudioStore for AnyStore {
    async fn upsert_studio(&self, name: &str) -> DomainResult<i64> {
        match self {
            AnyStore::Sqlite(s) => s.upsert_studio(name).await,
            AnyStore::Postgres(p) => p.upsert_studio(name).await,
        }
    }

    async fn link_item_studios(&self, item: MediaId, names: &[String]) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.link_item_studios(item, names).await,
            AnyStore::Postgres(p) => p.link_item_studios(item, names).await,
        }
    }

    async fn studios_with_counts(&self) -> DomainResult<Vec<StudioCount>> {
        timed("studios_with_counts", async {
            match self {
                AnyStore::Sqlite(s) => s.studios_with_counts().await,
                AnyStore::Postgres(p) => p.studios_with_counts().await,
            }
        })
        .await
    }

    async fn item_ids_for_studio(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        match self {
            AnyStore::Sqlite(s) => s.item_ids_for_studio(wire_id).await,
            AnyStore::Postgres(p) => p.item_ids_for_studio(wire_id).await,
        }
    }

    async fn studios_for_item(&self, item: MediaId) -> DomainResult<Vec<Studio>> {
        timed("studios_for_item", async {
            match self {
                AnyStore::Sqlite(s) => s.studios_for_item(item).await,
                AnyStore::Postgres(p) => p.studios_for_item(item).await,
            }
        })
        .await
    }
}

// ---------------------------------------------------------------------
// TagStore
// ---------------------------------------------------------------------
impl TagStore for AnyStore {
    async fn upsert_tag(&self, name: &str) -> DomainResult<i64> {
        match self {
            AnyStore::Sqlite(s) => s.upsert_tag(name).await,
            AnyStore::Postgres(p) => p.upsert_tag(name).await,
        }
    }

    async fn link_item_tags(&self, item: MediaId, names: &[String]) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.link_item_tags(item, names).await,
            AnyStore::Postgres(p) => p.link_item_tags(item, names).await,
        }
    }

    async fn add_item_tags(&self, item: MediaId, names: &[String]) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.add_item_tags(item, names).await,
            AnyStore::Postgres(p) => p.add_item_tags(item, names).await,
        }
    }

    async fn remove_item_tags(&self, item: MediaId, names: &[String]) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.remove_item_tags(item, names).await,
            AnyStore::Postgres(p) => p.remove_item_tags(item, names).await,
        }
    }

    async fn tags_with_counts(&self) -> DomainResult<Vec<TagCount>> {
        timed("tags_with_counts", async {
            match self {
                AnyStore::Sqlite(s) => s.tags_with_counts().await,
                AnyStore::Postgres(p) => p.tags_with_counts().await,
            }
        })
        .await
    }

    async fn item_ids_for_tag(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        match self {
            AnyStore::Sqlite(s) => s.item_ids_for_tag(wire_id).await,
            AnyStore::Postgres(p) => p.item_ids_for_tag(wire_id).await,
        }
    }

    async fn tags_for_item(&self, item: MediaId) -> DomainResult<Vec<Tag>> {
        timed("tags_for_item", async {
            match self {
                AnyStore::Sqlite(s) => s.tags_for_item(item).await,
                AnyStore::Postgres(p) => p.tags_for_item(item).await,
            }
        })
        .await
    }
}

// ---------------------------------------------------------------------
// CollectionStore
// ---------------------------------------------------------------------
impl CollectionStore for AnyStore {
    async fn upsert_collection(
        &self,
        name: &str,
        kind: Option<&str>,
        overview: Option<&str>,
    ) -> DomainResult<i64> {
        match self {
            AnyStore::Sqlite(s) => s.upsert_collection(name, kind, overview).await,
            AnyStore::Postgres(p) => p.upsert_collection(name, kind, overview).await,
        }
    }

    async fn link_item_collections(&self, item: MediaId, names: &[String]) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.link_item_collections(item, names).await,
            AnyStore::Postgres(p) => p.link_item_collections(item, names).await,
        }
    }

    async fn collections_with_counts(&self) -> DomainResult<Vec<CollectionCount>> {
        timed("collections_with_counts", async {
            match self {
                AnyStore::Sqlite(s) => s.collections_with_counts().await,
                AnyStore::Postgres(p) => p.collections_with_counts().await,
            }
        })
        .await
    }

    async fn collection_by_wire_id(&self, wire_id: &str) -> DomainResult<Option<Collection>> {
        match self {
            AnyStore::Sqlite(s) => s.collection_by_wire_id(wire_id).await,
            AnyStore::Postgres(p) => p.collection_by_wire_id(wire_id).await,
        }
    }

    async fn collection_items(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        match self {
            AnyStore::Sqlite(s) => s.collection_items(wire_id).await,
            AnyStore::Postgres(p) => p.collection_items(wire_id).await,
        }
    }

    async fn create_collection(
        &self,
        name: &str,
        item_ids: &[MediaId],
    ) -> DomainResult<Collection> {
        match self {
            AnyStore::Sqlite(s) => s.create_collection(name, item_ids).await,
            AnyStore::Postgres(p) => p.create_collection(name, item_ids).await,
        }
    }

    async fn add_collection_items(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
    ) -> DomainResult<Option<u64>> {
        match self {
            AnyStore::Sqlite(s) => s.add_collection_items(wire_id, item_ids).await,
            AnyStore::Postgres(p) => p.add_collection_items(wire_id, item_ids).await,
        }
    }

    async fn remove_collection_items(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
    ) -> DomainResult<Option<u64>> {
        match self {
            AnyStore::Sqlite(s) => s.remove_collection_items(wire_id, item_ids).await,
            AnyStore::Postgres(p) => p.remove_collection_items(wire_id, item_ids).await,
        }
    }
}

// ---------------------------------------------------------------------
// PlaylistStore
// ---------------------------------------------------------------------
impl PlaylistStore for AnyStore {
    async fn create_playlist(
        &self,
        name: &str,
        owner_user_id: Option<&str>,
        media_type: &str,
        item_ids: &[MediaId],
    ) -> DomainResult<Playlist> {
        match self {
            AnyStore::Sqlite(s) => {
                s.create_playlist(name, owner_user_id, media_type, item_ids)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.create_playlist(name, owner_user_id, media_type, item_ids)
                    .await
            }
        }
    }

    async fn playlist_by_wire_id(&self, wire_id: &str) -> DomainResult<Option<Playlist>> {
        match self {
            AnyStore::Sqlite(s) => s.playlist_by_wire_id(wire_id).await,
            AnyStore::Postgres(p) => p.playlist_by_wire_id(wire_id).await,
        }
    }

    async fn playlists_for_owner(
        &self,
        owner_user_id: Option<&str>,
    ) -> DomainResult<Vec<Playlist>> {
        match self {
            AnyStore::Sqlite(s) => s.playlists_for_owner(owner_user_id).await,
            AnyStore::Postgres(p) => p.playlists_for_owner(owner_user_id).await,
        }
    }

    async fn playlist_entries(&self, wire_id: &str) -> DomainResult<Vec<PlaylistEntry>> {
        match self {
            AnyStore::Sqlite(s) => s.playlist_entries(wire_id).await,
            AnyStore::Postgres(p) => p.playlist_entries(wire_id).await,
        }
    }

    async fn add_playlist_items(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
    ) -> DomainResult<Option<u64>> {
        match self {
            AnyStore::Sqlite(s) => s.add_playlist_items(wire_id, item_ids).await,
            AnyStore::Postgres(p) => p.add_playlist_items(wire_id, item_ids).await,
        }
    }

    async fn add_playlist_items_within(
        &self,
        wire_id: &str,
        item_ids: &[MediaId],
        cap: u64,
    ) -> DomainResult<Option<Result<u64, u64>>> {
        match self {
            AnyStore::Sqlite(s) => s.add_playlist_items_within(wire_id, item_ids, cap).await,
            AnyStore::Postgres(p) => p.add_playlist_items_within(wire_id, item_ids, cap).await,
        }
    }

    async fn remove_playlist_entries(
        &self,
        wire_id: &str,
        entry_ids: &[String],
    ) -> DomainResult<Option<u64>> {
        match self {
            AnyStore::Sqlite(s) => s.remove_playlist_entries(wire_id, entry_ids).await,
            AnyStore::Postgres(p) => p.remove_playlist_entries(wire_id, entry_ids).await,
        }
    }

    async fn move_playlist_entry(
        &self,
        wire_id: &str,
        entry_id: &str,
        new_index: usize,
    ) -> DomainResult<Option<bool>> {
        match self {
            AnyStore::Sqlite(s) => s.move_playlist_entry(wire_id, entry_id, new_index).await,
            AnyStore::Postgres(p) => p.move_playlist_entry(wire_id, entry_id, new_index).await,
        }
    }

    async fn delete_playlist(&self, wire_id: &str) -> DomainResult<Option<()>> {
        match self {
            AnyStore::Sqlite(s) => s.delete_playlist(wire_id).await,
            AnyStore::Postgres(p) => p.delete_playlist(wire_id).await,
        }
    }
}

// ---------------------------------------------------------------------
// LibraryStore
// ---------------------------------------------------------------------
impl LibraryStore for AnyStore {
    async fn upsert_library(
        &self,
        name: &str,
        root_path: &str,
        kind: LibraryKind,
        wire_id: &str,
    ) -> DomainResult<i64> {
        match self {
            AnyStore::Sqlite(s) => s.upsert_library(name, root_path, kind, wire_id).await,
            AnyStore::Postgres(p) => p.upsert_library(name, root_path, kind, wire_id).await,
        }
    }

    async fn libraries(&self) -> DomainResult<Vec<Library>> {
        match self {
            AnyStore::Sqlite(s) => s.libraries().await,
            AnyStore::Postgres(p) => p.libraries().await,
        }
    }

    async fn delete_library(&self, root_path: &str) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.delete_library(root_path).await,
            AnyStore::Postgres(p) => p.delete_library(root_path).await,
        }
    }

    async fn backfill_library_ids(&self) -> DomainResult<pharos_core::LibraryBackfill> {
        match self {
            AnyStore::Sqlite(s) => s.backfill_library_ids().await,
            AnyStore::Postgres(p) => p.backfill_library_ids().await,
        }
    }

    async fn item_ids_for_library(&self, wire_id: &str) -> DomainResult<Vec<MediaId>> {
        match self {
            AnyStore::Sqlite(s) => s.item_ids_for_library(wire_id).await,
            AnyStore::Postgres(p) => p.item_ids_for_library(wire_id).await,
        }
    }

    async fn library_has_items(&self, wire_id: &str) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.library_has_items(wire_id).await,
            AnyStore::Postgres(p) => p.library_has_items(wire_id).await,
        }
    }

    async fn library_wire_id_of(&self, item: MediaId) -> DomainResult<Option<String>> {
        match self {
            AnyStore::Sqlite(s) => s.library_wire_id_of(item).await,
            AnyStore::Postgres(p) => p.library_wire_id_of(item).await,
        }
    }
}

// ---------------------------------------------------------------------
// PreferenceStore
// ---------------------------------------------------------------------
impl PreferenceStore for AnyStore {
    async fn get_user_configuration(&self, user: UserId) -> DomainResult<Option<String>> {
        match self {
            AnyStore::Sqlite(s) => s.get_user_configuration(user).await,
            AnyStore::Postgres(p) => p.get_user_configuration(user).await,
        }
    }

    async fn set_user_configuration(&self, user: UserId, json: &str) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.set_user_configuration(user, json).await,
            AnyStore::Postgres(p) => p.set_user_configuration(user, json).await,
        }
    }

    async fn get_display_preferences(
        &self,
        user: UserId,
        dp_id: &str,
        client: &str,
    ) -> DomainResult<Option<String>> {
        match self {
            AnyStore::Sqlite(s) => s.get_display_preferences(user, dp_id, client).await,
            AnyStore::Postgres(p) => p.get_display_preferences(user, dp_id, client).await,
        }
    }

    async fn set_display_preferences(
        &self,
        user: UserId,
        dp_id: &str,
        client: &str,
        json: &str,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.set_display_preferences(user, dp_id, client, json).await,
            AnyStore::Postgres(p) => p.set_display_preferences(user, dp_id, client, json).await,
        }
    }
}

impl pharos_core::UserPrefStore for AnyStore {
    async fn get_user_pref(&self, user: UserId, key: &str) -> DomainResult<Option<Vec<u8>>> {
        match self {
            AnyStore::Sqlite(s) => pharos_core::UserPrefStore::get_user_pref(s, user, key).await,
            AnyStore::Postgres(p) => pharos_core::UserPrefStore::get_user_pref(p, user, key).await,
        }
    }

    async fn set_user_pref(&self, user: UserId, key: &str, value: &[u8]) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => {
                pharos_core::UserPrefStore::set_user_pref(s, user, key, value).await
            }
            AnyStore::Postgres(p) => {
                pharos_core::UserPrefStore::set_user_pref(p, user, key, value).await
            }
        }
    }

    async fn delete_user_pref(&self, user: UserId, key: &str) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => pharos_core::UserPrefStore::delete_user_pref(s, user, key).await,
            AnyStore::Postgres(p) => {
                pharos_core::UserPrefStore::delete_user_pref(p, user, key).await
            }
        }
    }

    async fn user_prefs_for_key(&self, key: &str) -> DomainResult<Vec<(UserId, Vec<u8>)>> {
        match self {
            AnyStore::Sqlite(s) => pharos_core::UserPrefStore::user_prefs_for_key(s, key).await,
            AnyStore::Postgres(p) => pharos_core::UserPrefStore::user_prefs_for_key(p, key).await,
        }
    }
}

// ---------------------------------------------------------------------
// TranscodeSessionStore
// ---------------------------------------------------------------------
impl TranscodeSessionStore for AnyStore {
    async fn upsert_transcode_session(
        &self,
        play_session_id: &str,
        session: &PersistedTranscodeSession,
        now_unix_secs: i64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => {
                s.upsert_transcode_session(play_session_id, session, now_unix_secs)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.upsert_transcode_session(play_session_id, session, now_unix_secs)
                    .await
            }
        }
    }

    async fn update_transcode_session_holder(
        &self,
        play_session_id: &str,
        holder: &pharos_core::SessionHolder,
        now_unix_secs: i64,
        epoch: Option<i64>,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => {
                s.update_transcode_session_holder(play_session_id, holder, now_unix_secs, epoch)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.update_transcode_session_holder(play_session_id, holder, now_unix_secs, epoch)
                    .await
            }
        }
    }

    async fn get_transcode_session(
        &self,
        play_session_id: &str,
        updated_since_unix_secs: i64,
    ) -> DomainResult<Option<PersistedTranscodeSession>> {
        match self {
            AnyStore::Sqlite(s) => {
                s.get_transcode_session(play_session_id, updated_since_unix_secs)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.get_transcode_session(play_session_id, updated_since_unix_secs)
                    .await
            }
        }
    }

    async fn remove_transcode_session(&self, play_session_id: &str) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.remove_transcode_session(play_session_id).await,
            AnyStore::Postgres(p) => p.remove_transcode_session(play_session_id).await,
        }
    }

    async fn trim_transcode_sessions_for_holder(
        &self,
        holder: UserId,
        except_play_session_id: &str,
        keep: usize,
        updated_since_unix_secs: i64,
    ) -> DomainResult<Vec<String>> {
        match self {
            AnyStore::Sqlite(s) => {
                s.trim_transcode_sessions_for_holder(
                    holder,
                    except_play_session_id,
                    keep,
                    updated_since_unix_secs,
                )
                .await
            }
            AnyStore::Postgres(p) => {
                p.trim_transcode_sessions_for_holder(
                    holder,
                    except_play_session_id,
                    keep,
                    updated_since_unix_secs,
                )
                .await
            }
        }
    }

    async fn prune_transcode_sessions(&self, cutoff_unix_secs: i64) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.prune_transcode_sessions(cutoff_unix_secs).await,
            AnyStore::Postgres(p) => p.prune_transcode_sessions(cutoff_unix_secs).await,
        }
    }

    async fn lease_transcode_session(
        &self,
        play_session_id: &str,
        source: &str,
        lease_until_unix_secs: i64,
    ) -> DomainResult<Option<i64>> {
        match self {
            AnyStore::Sqlite(s) => {
                s.lease_transcode_session(play_session_id, source, lease_until_unix_secs)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.lease_transcode_session(play_session_id, source, lease_until_unix_secs)
                    .await
            }
        }
    }

    async fn take_over_transcode_session(
        &self,
        play_session_id: &str,
        source: &str,
        holder: &pharos_core::SessionHolder,
        now_unix_secs: i64,
        updated_since_unix_secs: i64,
        lease_until_unix_secs: i64,
    ) -> DomainResult<Option<i64>> {
        match self {
            AnyStore::Sqlite(s) => {
                s.take_over_transcode_session(
                    play_session_id,
                    source,
                    holder,
                    now_unix_secs,
                    updated_since_unix_secs,
                    lease_until_unix_secs,
                )
                .await
            }
            AnyStore::Postgres(p) => {
                p.take_over_transcode_session(
                    play_session_id,
                    source,
                    holder,
                    now_unix_secs,
                    updated_since_unix_secs,
                    lease_until_unix_secs,
                )
                .await
            }
        }
    }

    async fn renew_transcode_session_lease(
        &self,
        play_session_id: &str,
        epoch: i64,
        lease_until_unix_secs: i64,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => {
                s.renew_transcode_session_lease(play_session_id, epoch, lease_until_unix_secs)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.renew_transcode_session_lease(play_session_id, epoch, lease_until_unix_secs)
                    .await
            }
        }
    }

    async fn release_transcode_session_lease(
        &self,
        play_session_id: &str,
        epoch: i64,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => {
                s.release_transcode_session_lease(play_session_id, epoch)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.release_transcode_session_lease(play_session_id, epoch)
                    .await
            }
        }
    }

    async fn transcode_session_grant(
        &self,
        play_session_id: &str,
    ) -> DomainResult<Option<pharos_core::SessionGrant>> {
        match self {
            AnyStore::Sqlite(s) => s.transcode_session_grant(play_session_id).await,
            AnyStore::Postgres(p) => p.transcode_session_grant(play_session_id).await,
        }
    }

    async fn remove_transcode_session_at(
        &self,
        play_session_id: &str,
        epoch: i64,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.remove_transcode_session_at(play_session_id, epoch).await,
            AnyStore::Postgres(p) => p.remove_transcode_session_at(play_session_id, epoch).await,
        }
    }

    async fn transcode_session_end(&self, play_session_id: &str) -> DomainResult<Option<i64>> {
        match self {
            AnyStore::Sqlite(s) => s.transcode_session_end(play_session_id).await,
            AnyStore::Postgres(p) => p.transcode_session_end(play_session_id).await,
        }
    }
}

// ---------------------------------------------------------------------
// SyncGroupStore
// ---------------------------------------------------------------------
impl SyncGroupStore for AnyStore {
    async fn upsert_sync_group(
        &self,
        group: &PersistedSyncGroup,
        now_unix_secs: i64,
    ) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.upsert_sync_group(group, now_unix_secs).await,
            AnyStore::Postgres(p) => p.upsert_sync_group(group, now_unix_secs).await,
        }
    }

    async fn get_sync_group(&self, group_id: &str) -> DomainResult<Option<PersistedSyncGroup>> {
        match self {
            AnyStore::Sqlite(s) => s.get_sync_group(group_id).await,
            AnyStore::Postgres(p) => p.get_sync_group(group_id).await,
        }
    }

    async fn list_sync_groups(&self) -> DomainResult<Vec<PersistedSyncGroup>> {
        match self {
            AnyStore::Sqlite(s) => s.list_sync_groups().await,
            AnyStore::Postgres(p) => p.list_sync_groups().await,
        }
    }

    async fn remove_sync_group(&self, group_id: &str) -> DomainResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.remove_sync_group(group_id).await,
            AnyStore::Postgres(p) => p.remove_sync_group(group_id).await,
        }
    }

    async fn prune_sync_groups(&self, cutoff_unix_secs: i64) -> DomainResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.prune_sync_groups(cutoff_unix_secs).await,
            AnyStore::Postgres(p) => p.prune_sync_groups(cutoff_unix_secs).await,
        }
    }
}

// ---------------------------------------------------------------------
// AnnotationStore
// ---------------------------------------------------------------------
use pharos_core::AnnotationStore;

impl AnnotationStore for AnyStore {
    async fn annotations(
        &self,
        user: UserId,
        item: MediaId,
    ) -> DomainResult<Vec<pharos_core::Annotation>> {
        match self {
            AnyStore::Sqlite(s) => s.annotations(user, item).await,
            AnyStore::Postgres(p) => p.annotations(user, item).await,
        }
    }

    async fn add_annotation(
        &self,
        user: UserId,
        item: MediaId,
        new: pharos_core::NewAnnotation,
        now_ms: i64,
        max_per_item: u32,
    ) -> DomainResult<pharos_core::AddedAnnotation> {
        match self {
            AnyStore::Sqlite(s) => {
                s.add_annotation(user, item, new, now_ms, max_per_item)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.add_annotation(user, item, new, now_ms, max_per_item)
                    .await
            }
        }
    }

    async fn edit_annotation_note(
        &self,
        user: UserId,
        id: u64,
        note: Option<String>,
        now_ms: i64,
        if_updated_at_ms: Option<i64>,
    ) -> DomainResult<Option<pharos_core::Annotation>> {
        match self {
            AnyStore::Sqlite(s) => {
                s.edit_annotation_note(user, id, note, now_ms, if_updated_at_ms)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.edit_annotation_note(user, id, note, now_ms, if_updated_at_ms)
                    .await
            }
        }
    }

    async fn annotation(
        &self,
        user: UserId,
        id: u64,
    ) -> DomainResult<Option<pharos_core::Annotation>> {
        match self {
            AnyStore::Sqlite(s) => s.annotation(user, id).await,
            AnyStore::Postgres(p) => p.annotation(user, id).await,
        }
    }

    async fn remove_annotation(
        &self,
        user: UserId,
        id: u64,
    ) -> DomainResult<Option<pharos_core::Annotation>> {
        match self {
            AnyStore::Sqlite(s) => s.remove_annotation(user, id).await,
            AnyStore::Postgres(p) => p.remove_annotation(user, id).await,
        }
    }
}

// ---------------------------------------------------------------------
// ReadPositionStore
// ---------------------------------------------------------------------
impl ReadPositionStore for AnyStore {
    async fn get_read_position(
        &self,
        user: UserId,
        item: MediaId,
    ) -> DomainResult<Option<ReadPosition>> {
        match self {
            AnyStore::Sqlite(s) => s.get_read_position(user, item).await,
            AnyStore::Postgres(p) => p.get_read_position(user, item).await,
        }
    }

    async fn read_positions_bulk(
        &self,
        user: UserId,
        items: &[MediaId],
    ) -> DomainResult<Vec<Option<ReadPosition>>> {
        match self {
            AnyStore::Sqlite(s) => s.read_positions_bulk(user, items).await,
            AnyStore::Postgres(p) => p.read_positions_bulk(user, items).await,
        }
    }

    async fn set_read_position(
        &self,
        user: UserId,
        item: MediaId,
        position: ReadPosition,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.set_read_position(user, item, position).await,
            AnyStore::Postgres(p) => p.set_read_position(user, item, position).await,
        }
    }

    async fn part_read_items(&self, user: UserId, limit: u32) -> DomainResult<Vec<MediaId>> {
        match self {
            AnyStore::Sqlite(s) => s.part_read_items(user, limit).await,
            AnyStore::Postgres(p) => p.part_read_items(user, limit).await,
        }
    }
}

// ---------------------------------------------------------------------
// UserDataStore
// ---------------------------------------------------------------------
impl UserDataStore for AnyStore {
    async fn get_user_data(&self, user: UserId, item: MediaId) -> DomainResult<UserItemData> {
        timed("get_user_data", async {
            match self {
                AnyStore::Sqlite(s) => s.get_user_data(user, item).await,
                AnyStore::Postgres(p) => p.get_user_data(user, item).await,
            }
        })
        .await
    }

    async fn record_playback_progress(
        &self,
        user: UserId,
        item: MediaId,
        progress: PlaybackProgress,
    ) -> DomainResult<UserItemData> {
        match self {
            AnyStore::Sqlite(s) => s.record_playback_progress(user, item, progress).await,
            AnyStore::Postgres(p) => p.record_playback_progress(user, item, progress).await,
        }
    }

    async fn record_playback_stop(
        &self,
        user: UserId,
        item: MediaId,
        stop: pharos_core::PlaybackStop,
    ) -> DomainResult<Option<UserItemData>> {
        match self {
            AnyStore::Sqlite(s) => s.record_playback_stop(user, item, stop).await,
            AnyStore::Postgres(p) => p.record_playback_stop(user, item, stop).await,
        }
    }

    async fn record_offline_play(
        &self,
        user: UserId,
        item: MediaId,
        play: pharos_core::OfflinePlay,
    ) -> DomainResult<pharos_core::OfflineWrite> {
        match self {
            AnyStore::Sqlite(s) => s.record_offline_play(user, item, play).await,
            AnyStore::Postgres(p) => p.record_offline_play(user, item, play).await,
        }
    }

    async fn offline_record_accepted(
        &self,
        user: UserId,
        item: MediaId,
        record_id: u64,
    ) -> DomainResult<bool> {
        match self {
            AnyStore::Sqlite(s) => s.offline_record_accepted(user, item, record_id).await,
            AnyStore::Postgres(p) => p.offline_record_accepted(user, item, record_id).await,
        }
    }

    async fn set_resume_position_if(
        &self,
        user: UserId,
        item: MediaId,
        position_ticks: u64,
        expect: pharos_core::ResumeMark,
    ) -> DomainResult<Option<UserItemData>> {
        match self {
            AnyStore::Sqlite(s) => {
                s.set_resume_position_if(user, item, position_ticks, expect)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.set_resume_position_if(user, item, position_ticks, expect)
                    .await
            }
        }
    }

    async fn set_user_data(
        &self,
        user: UserId,
        item: MediaId,
        data: UserItemData,
    ) -> DomainResult<()> {
        timed("set_user_data", async {
            match self {
                AnyStore::Sqlite(s) => s.set_user_data(user, item, data).await,
                AnyStore::Postgres(p) => p.set_user_data(user, item, data).await,
            }
        })
        .await
    }

    async fn user_data_bulk(
        &self,
        user: UserId,
        items: &[MediaId],
    ) -> DomainResult<Vec<UserItemData>> {
        timed("user_data_bulk", async {
            match self {
                AnyStore::Sqlite(s) => s.user_data_bulk(user, items).await,
                AnyStore::Postgres(p) => p.user_data_bulk(user, items).await,
            }
        })
        .await
    }

    async fn resumable_items(&self, user: UserId) -> DomainResult<Vec<MediaId>> {
        match self {
            AnyStore::Sqlite(s) => s.resumable_items(user).await,
            AnyStore::Postgres(p) => p.resumable_items(user).await,
        }
    }

    async fn started_items(
        &self,
        user: UserId,
        kind: pharos_core::MediaKind,
    ) -> DomainResult<Vec<(MediaId, UserItemData)>> {
        timed("started_items", async {
            match self {
                AnyStore::Sqlite(s) => s.started_items(user, kind).await,
                AnyStore::Postgres(p) => p.started_items(user, kind).await,
            }
        })
        .await
    }
}

// ---------------------------------------------------------------------
// UserStore
// ---------------------------------------------------------------------
impl UserStore for AnyStore {
    async fn create(&self, record: UserRecord) -> AuthResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.create(record).await,
            AnyStore::Postgres(p) => p.create(record).await,
        }
    }

    async fn lookup_by_name(&self, name: &str) -> AuthResult<UserRecord> {
        match self {
            AnyStore::Sqlite(s) => s.lookup_by_name(name).await,
            AnyStore::Postgres(p) => p.lookup_by_name(name).await,
        }
    }

    async fn lookup_by_name_ignore_case(&self, name: &str) -> AuthResult<Vec<UserRecord>> {
        match self {
            AnyStore::Sqlite(s) => s.lookup_by_name_ignore_case(name).await,
            AnyStore::Postgres(p) => p.lookup_by_name_ignore_case(name).await,
        }
    }

    async fn get(&self, id: UserId) -> AuthResult<UserRecord> {
        timed("get_user", async {
            match self {
                AnyStore::Sqlite(s) => UserStore::get(s, id).await,
                AnyStore::Postgres(p) => UserStore::get(p, id).await,
            }
        })
        .await
    }

    async fn list(&self) -> AuthResult<Vec<UserRecord>> {
        match self {
            AnyStore::Sqlite(s) => UserStore::list(s).await,
            AnyStore::Postgres(p) => UserStore::list(p).await,
        }
    }

    async fn delete(&self, id: UserId) -> AuthResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.delete(id).await,
            AnyStore::Postgres(p) => p.delete(id).await,
        }
    }

    async fn set_policy(&self, id: UserId, policy: UserPolicy) -> AuthResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.set_policy(id, policy).await,
            AnyStore::Postgres(p) => p.set_policy(id, policy).await,
        }
    }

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
        match self {
            AnyStore::Sqlite(s) => s.update_policy(id, logins, patch).await,
            AnyStore::Postgres(p) => p.update_policy(id, logins, patch).await,
        }
    }

    async fn delete_checked<F, E>(&self, id: UserId, check: F) -> Result<(), E>
    where
        F: FnOnce(&UserPolicy, AdminCensus) -> Result<(), E> + Send,
        E: From<AuthError> + Send,
    {
        match self {
            AnyStore::Sqlite(s) => s.delete_checked(id, check).await,
            AnyStore::Postgres(p) => p.delete_checked(id, check).await,
        }
    }

    async fn set_password(&self, id: UserId, password_hash: SecretString) -> AuthResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.set_password(id, password_hash).await,
            AnyStore::Postgres(p) => p.set_password(id, password_hash).await,
        }
    }

    async fn record_failed_login(&self, id: UserId) -> AuthResult<i32> {
        match self {
            AnyStore::Sqlite(s) => s.record_failed_login(id).await,
            AnyStore::Postgres(p) => p.record_failed_login(id).await,
        }
    }

    async fn reset_failed_logins(&self, id: UserId) -> AuthResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.reset_failed_logins(id).await,
            AnyStore::Postgres(p) => p.reset_failed_logins(id).await,
        }
    }

    async fn disable_user(&self, id: UserId) -> AuthResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.disable_user(id).await,
            AnyStore::Postgres(p) => p.disable_user(id).await,
        }
    }
}

// ---------------------------------------------------------------------
// TokenStore
// ---------------------------------------------------------------------
impl TokenStore for AnyStore {
    async fn issue(&self, user_id: UserId, device_id: &str) -> AuthResult<AuthToken> {
        match self {
            AnyStore::Sqlite(s) => s.issue(user_id, device_id).await,
            AnyStore::Postgres(p) => p.issue(user_id, device_id).await,
        }
    }

    async fn issue_with_ttl(
        &self,
        user_id: UserId,
        device_id: &str,
        ttl_secs: i64,
        scope: TokenScope,
    ) -> AuthResult<IssuedToken> {
        match self {
            AnyStore::Sqlite(s) => s.issue_with_ttl(user_id, device_id, ttl_secs, scope).await,
            AnyStore::Postgres(p) => p.issue_with_ttl(user_id, device_id, ttl_secs, scope).await,
        }
    }

    async fn issue_child_with_ttl(
        &self,
        user_id: UserId,
        device_id: &str,
        ttl_secs: i64,
        scope: TokenScope,
        parent: &TokenId,
    ) -> AuthResult<IssuedToken> {
        match self {
            AnyStore::Sqlite(s) => {
                s.issue_child_with_ttl(user_id, device_id, ttl_secs, scope, parent)
                    .await
            }
            AnyStore::Postgres(p) => {
                p.issue_child_with_ttl(user_id, device_id, ttl_secs, scope, parent)
                    .await
            }
        }
    }

    async fn count_live_children(
        &self,
        user: UserId,
        selector: TokenSelector<'_>,
    ) -> AuthResult<u64> {
        match self {
            AnyStore::Sqlite(s) => s.count_live_children(user, selector).await,
            AnyStore::Postgres(p) => p.count_live_children(user, selector).await,
        }
    }

    async fn revoke_by_id(&self, id: &TokenId) -> AuthResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.revoke_by_id(id).await,
            AnyStore::Postgres(p) => p.revoke_by_id(id).await,
        }
    }

    async fn resolve_scoped(&self, token: &str) -> AuthResult<ResolvedToken> {
        timed("resolve_scoped", async {
            match self {
                AnyStore::Sqlite(s) => s.resolve_scoped(token).await,
                AnyStore::Postgres(p) => p.resolve_scoped(token).await,
            }
        })
        .await
    }

    fn token_id(&self, token: &str) -> String {
        match self {
            AnyStore::Sqlite(s) => s.token_id(token),
            AnyStore::Postgres(p) => p.token_id(token),
        }
    }

    async fn resolve_token_id(&self, id: &str) -> AuthResult<UserId> {
        match self {
            AnyStore::Sqlite(s) => s.resolve_token_id(id).await,
            AnyStore::Postgres(p) => p.resolve_token_id(id).await,
        }
    }

    async fn resolve_scoped_token_id(&self, id: &str) -> AuthResult<ResolvedToken> {
        match self {
            AnyStore::Sqlite(s) => s.resolve_scoped_token_id(id).await,
            AnyStore::Postgres(p) => p.resolve_scoped_token_id(id).await,
        }
    }

    async fn device_for_token(&self, token: &str) -> AuthResult<Option<String>> {
        match self {
            AnyStore::Sqlite(s) => s.device_for_token(token).await,
            AnyStore::Postgres(p) => p.device_for_token(token).await,
        }
    }

    async fn session_device_for_token(&self, token: &str) -> AuthResult<Option<String>> {
        match self {
            AnyStore::Sqlite(s) => s.session_device_for_token(token).await,
            AnyStore::Postgres(p) => p.session_device_for_token(token).await,
        }
    }

    async fn revoke(&self, token: &str) -> AuthResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.revoke(token).await,
            AnyStore::Postgres(p) => p.revoke(token).await,
        }
    }

    async fn tokens_for(&self, user: UserId) -> AuthResult<Vec<TokenRecord>> {
        match self {
            AnyStore::Sqlite(s) => s.tokens_for(user).await,
            AnyStore::Postgres(p) => p.tokens_for(user).await,
        }
    }

    async fn revoke_tokens_by_device(
        &self,
        user: UserId,
        device_id: &str,
    ) -> AuthResult<pharos_core::Revoked> {
        match self {
            AnyStore::Sqlite(s) => s.revoke_tokens_by_device(user, device_id).await,
            AnyStore::Postgres(p) => p.revoke_tokens_by_device(user, device_id).await,
        }
    }

    async fn revoke_device_for(
        &self,
        user: UserId,
        device_id: &str,
        caller: &str,
    ) -> AuthResult<pharos_core::Revoked> {
        match self {
            AnyStore::Sqlite(s) => s.revoke_device_for(user, device_id, caller).await,
            AnyStore::Postgres(p) => p.revoke_device_for(user, device_id, caller).await,
        }
    }

    async fn revoke_sessions_except(
        &self,
        user: UserId,
        keep: Option<pharos_core::Keep<'_>>,
    ) -> AuthResult<pharos_core::Revoked> {
        match self {
            AnyStore::Sqlite(s) => s.revoke_sessions_except(user, keep).await,
            AnyStore::Postgres(p) => p.revoke_sessions_except(user, keep).await,
        }
    }

    async fn count_sessions_excluding_device(
        &self,
        user: UserId,
        device_id: &str,
    ) -> AuthResult<u32> {
        match self {
            AnyStore::Sqlite(s) => s.count_sessions_excluding_device(user, device_id).await,
            AnyStore::Postgres(p) => p.count_sessions_excluding_device(user, device_id).await,
        }
    }

    async fn set_token_client(&self, token: &str, client: &str) -> AuthResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.set_token_client(token, client).await,
            AnyStore::Postgres(p) => p.set_token_client(token, client).await,
        }
    }

    async fn touch_token(&self, token: &str, at_unix_secs: i64) -> AuthResult<()> {
        match self {
            AnyStore::Sqlite(s) => s.touch_token(token, at_unix_secs).await,
            AnyStore::Postgres(p) => p.touch_token(token, at_unix_secs).await,
        }
    }

    async fn sessions_for(&self, user: UserId) -> AuthResult<Vec<pharos_core::SessionRecord>> {
        match self {
            AnyStore::Sqlite(s) => s.sessions_for(user).await,
            AnyStore::Postgres(p) => p.sessions_for(user).await,
        }
    }
}
